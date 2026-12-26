//! Single-attempt native transport for pinned first-party registry bindings.
use crate::{
    Message, Response, aws,
    registry::{Binding, Error},
    responses::{self as stream, Live, Stream},
    stream::Outcome,
    transport::{self, Limits, Verdict},
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};

/// Send a bound OpenAI Responses or US East Bedrock request. Only the
/// built-in routes are eligible. Custom adapters supply their own transport.
/// Return the result after framing, decoding and credential checks.
pub fn dispatch_registered(
    binding: &Binding,
    history: &[Message],
    tools: &[Value],
    max_tokens: u64,
    abort: &AtomicBool,
) -> Result<Response, Error> {
    dispatch_outcome(binding, history, tools, max_tokens, abort).map(|o| o.response)
}

/// Like [dispatch_registered], retaining the provider's optional token counts.
pub fn dispatch_outcome(
    binding: &Binding,
    history: &[Message],
    tools: &[Value],
    max_tokens: u64,
    abort: &AtomicBool,
) -> Result<Outcome, Error> {
    dispatch_outcome_via(
        binding,
        history,
        tools,
        max_tokens,
        abort,
        |request, body, abort, receive| transport::post(&request, body, abort, receive).0,
    )
}

/// A trusted host transport receives the authorized request and must deliver
/// only bytes from that destination. It must stop when the receiver declines.
pub fn dispatch_via(
    binding: &Binding,
    history: &[Message],
    tools: &[Value],
    max_tokens: u64,
    abort: &AtomicBool,
    post: impl FnOnce(transport::Request, &str, &AtomicBool, &mut dyn FnMut(&[u8]) -> bool) -> Verdict,
) -> Result<Response, Error> {
    dispatch_outcome_via(binding, history, tools, max_tokens, abort, post).map(|o| o.response)
}

/// Like [dispatch_via], returning measurements only after successful validation.
pub fn dispatch_outcome_via(
    binding: &Binding,
    history: &[Message],
    tools: &[Value],
    max_tokens: u64,
    abort: &AtomicBool,
    post: impl FnOnce(transport::Request, &str, &AtomicBool, &mut dyn FnMut(&[u8]) -> bool) -> Verdict,
) -> Result<Outcome, Error> {
    if offline() || binding.generation() != 0 {
        return Err(Error::Unsupported);
    }
    let aws = match (
        binding.scope().provider.as_str(),
        binding.selector(),
        binding.destination(),
    ) {
        (
            "amazon-bedrock",
            "bedrock-converse-stream",
            "https://bedrock-runtime.us-east-1.amazonaws.com",
        ) => true,
        ("openai", "openai-responses", "https://api.openai.com/v1") => false,
        _ => return Err(Error::Unsupported),
    };
    binding.with_request(history, tools, Some(max_tokens), abort, |body, auth| {
        let window = binding.metadata().context_window;
        if max_tokens > crate::projection::output_room(&body, window, aws).ok_or(Error::Invalid)? {
            return Err(Error::Invalid);
        }
        let body = body.to_string();
        let check = |verdict| match verdict {
            _ if abort.load(Ordering::Acquire) => Err(Error::Cancelled),
            Verdict::Answered => Ok(()),
            Verdict::Refused { status, .. } => Err(Error::Provider(status)),
            Verdict::Cancelled => Err(Error::Cancelled),
            _ => Err(Error::Transport),
        };
        let outcome = if aws {
            if offline() || !valid_bedrock("us-east-1", auth) {
                return Err(Error::Invalid);
            }
            let path = bedrock_path(binding.model()).ok_or(Error::Invalid)?;
            let request = bedrock_request(
                format!("{}/model/{path}/converse-stream", binding.destination()),
                auth,
            );
            let mut frames = aws::Frames::for_request(binding.model(), !tools.is_empty());
            check(post(request, &body, abort, &mut |bytes| {
                frames.push(bytes, abort)
            }))?;
            frames.finish_checked(&binding.scope().provider, binding.model(), abort)?
        } else {
            if !valid_openai(binding.model(), auth) {
                return Err(Error::Invalid);
            }
            let request =
                openai_request(format!("{}/responses", binding.destination()), auth, None);
            let mut native = Stream::keeping(false);
            let about = (
                binding.selector(),
                binding.scope().provider.as_str(),
                binding.model(),
            );
            let mut ignore_text = |_: &str| {};
            let mut ignore_event = |_: crate::StreamEvent<'_>| {};
            let mut live = Live::new(auth, abort, about, &mut ignore_text, &mut ignore_event);
            live.start();
            let mut size = 0usize;
            check(post(request, &body, abort, &mut |bytes| {
                size = size.saturating_add(bytes.len());
                size <= crate::stream::MAX && native.push(bytes, abort, &mut live)
            }))?;
            let mut events = vec!["start"];
            events.append(&mut native.events);
            let measured = native.measured;
            let response = native
                .finish(
                    binding.model(),
                    auth,
                    !tools.is_empty(),
                    &mut events,
                    &mut live,
                )
                .map_err(|_| Error::Transport)?;
            Outcome {
                response,
                measured,
                preview_gap: false,
            }
        };
        let response = &outcome.response;
        let fields = &response.message.fields;
        if fields.contains_key("error_message")
            || (tools.is_empty() && fields["stop_reason"] == "toolUse")
            || response.message.text().contains(auth)
            || stream::holds(&fields["content"], auth)
        {
            return Err(Error::Transport);
        }
        Ok(outcome)
    })
}

#[doc(hidden)]
pub fn offline() -> bool {
    std::env::var_os("WAING_OFFLINE").is_some_and(|v| v != "0" && !v.is_empty())
        || std::env::args_os()
            .take_while(|a| a != "--")
            .any(|a| a == "--offline")
}

#[doc(hidden)]
pub fn valid_header(s: &str, limit: usize) -> bool {
    !s.is_empty()
        && s.len() <= limit
        && s.bytes()
            .all(|c| c.is_ascii_graphic() && !matches!(c, b'"' | b'\\'))
}
/// Default request limits, also used by replay profiles. Native Responses opts
/// into idle timing in `post`.
#[doc(hidden)]
pub const LIMITS: Limits = Limits {
    connect: 10,
    stall: 0,
    total: 120,
    refusal: transport::REFUSAL,
};

#[doc(hidden)]
pub fn valid_bedrock(region: &str, bearer: &str) -> bool {
    !(region.len() > 63
        || region.split('-').any(|s| {
            s.is_empty()
                || !s
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        })
        || bearer == "dummy-test"
        || !valid_header(bearer, 16384))
}

#[doc(hidden)]
pub fn valid_openai(model: &str, bearer: &str) -> bool {
    !(model.is_empty()
        || model.len() > 128
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
        || bearer.is_empty()
        || bearer.len() > 4096
        || !bearer.bytes().all(|b| b.is_ascii_graphic()))
}
#[doc(hidden)]
pub fn bedrock_path(model: &str) -> Option<String> {
    if model.is_empty()
        || model.len() > 2048
        || model.split('/').any(|p| matches!(p, "" | "." | ".."))
        || !model
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_:/".contains(&b))
    {
        return None;
    }
    let path = model.replace(':', "%3A").replace('/', "%2F");
    Some(path)
}
#[doc(hidden)]
pub fn openai_request(url: String, bearer: &str, session: Option<&str>) -> transport::Request {
    transport::Request {
        url,
        headers: std::iter::once(format!("Authorization: Bearer {}", bearer))
            .chain(session.iter().flat_map(|id| {
                [
                    format!("x-client-request-id: {id}"),
                    format!("session_id: {id}"),
                ]
            }))
            .collect(),
        limits: LIMITS,
    }
}
#[doc(hidden)]
pub fn bedrock_request(url: String, bearer: &str) -> transport::Request {
    transport::Request {
        url,
        headers: vec![
            format!("Authorization: Bearer {}", bearer),
            "Accept: application/vnd.amazon.eventstream".into(),
        ],
        limits: Limits {
            connect: 10,
            stall: 120,
            total: 1800,
            refusal: transport::REFUSAL,
        },
    }
}
