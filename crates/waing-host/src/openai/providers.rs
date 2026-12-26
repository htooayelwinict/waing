//! Offline provider protocol adapters. The transport owns TLS, authentication and
//! delivery. Bedrock input is the decoded ConverseStream envelope, not AWS frames.
use super::*;
use waing_ai::Protocol as ProviderProtocol;
use waing_ai::stream::{Checked, INVALID, MAX};
pub mod prepare;
mod target;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Protocol {
    Chat,
    Responses,
    Azure,
    Codex,
    Anthropic,
    Google,
    Vertex,
    Mistral,
    Bedrock,
}
impl Protocol {
    pub fn new(s: &str) -> Result<Self, Error> {
        ProviderProtocol::parse(s)
            .map(Self::from)
            .ok_or(Error::Unsupported)
    }
    /// The name the reference puts before a refusal from this API, if it names it
    /// (`waing/ai/providers/provider_errors.py`, `_format_provider_exception`).
    pub(crate) fn named(self) -> Option<&'static str> {
        match self {
            Self::Responses => Some("OpenAI"),
            Self::Azure => Some("Azure OpenAI"),
            _ => None,
        }
    }
    pub fn api(self) -> &'static str {
        ProviderProtocol::from(self).api()
    }
}

impl From<ProviderProtocol> for Protocol {
    fn from(protocol: ProviderProtocol) -> Self {
        match protocol {
            ProviderProtocol::Chat => Self::Chat,
            ProviderProtocol::Responses => Self::Responses,
            ProviderProtocol::Azure => Self::Azure,
            ProviderProtocol::Codex => Self::Codex,
            ProviderProtocol::Anthropic => Self::Anthropic,
            ProviderProtocol::Google => Self::Google,
            ProviderProtocol::Vertex => Self::Vertex,
            ProviderProtocol::Mistral => Self::Mistral,
            ProviderProtocol::Bedrock => Self::Bedrock,
        }
    }
}

impl From<Protocol> for ProviderProtocol {
    fn from(protocol: Protocol) -> Self {
        match protocol {
            Protocol::Chat => Self::Chat,
            Protocol::Responses => Self::Responses,
            Protocol::Azure => Self::Azure,
            Protocol::Codex => Self::Codex,
            Protocol::Anthropic => Self::Anthropic,
            Protocol::Google => Self::Google,
            Protocol::Vertex => Self::Vertex,
            Protocol::Mistral => Self::Mistral,
            Protocol::Bedrock => Self::Bedrock,
        }
    }
}

/// At most one pre-delivery recovery. Caller retains the original request.
pub fn recover(
    p: Protocol,
    body: &Value,
    status: u16,
    error: &str,
    retried: bool,
) -> Option<Value> {
    if retried {
        return None;
    }
    let mut next = body.clone();
    let map = next.as_object_mut()?;
    let error = error.to_lowercase();
    if status == 200
        && matches!(p, Protocol::Anthropic | Protocol::Chat)
        && error.starts_with("provider returned error: empty turn")
        && body["stream"] == true
    {
        map.shift_remove("stream_options");
        map.insert("stream".into(), Value::Bool(false));
        return Some(next);
    }
    if status != 400
        || ![
            "context length",
            "context_length_exceeded",
            "prompt is too long",
            "maximum context",
        ]
        .iter()
        .any(|s| error.contains(s))
    {
        return None;
    }
    let field = ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .into_iter()
        .find(|k| body[*k].is_u64())?;
    let current = body[field].as_u64()?;
    let number = |marker: &str| {
        error
            .split_once(marker)?
            .1
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse::<u64>()
            .ok()
    };
    let shrunk = match (
        number("maximum context length is "),
        number("requested about "),
    ) {
        (Some(limit), Some(requested)) => {
            u64::try_from(i128::from(current) + i128::from(limit) - i128::from(requested) - 2048)
                .ok()?
        }
        _ => current / 2,
    };
    if shrunk == 0 || shrunk >= current {
        return None;
    }
    next[field] = json!(shrunk);
    Some(next)
}

pub fn decode<'a>(
    p: Protocol,
    provider: &str,
    model: &str,
    chunks: impl IntoIterator<Item = &'a [u8]>,
    abort: &AtomicBool,
    emit: &mut dyn FnMut(&str),
) -> Response {
    waing_ai::decode(p.into(), provider, model, chunks, abort, emit)
}

#[derive(Default)]
pub(super) struct Decoder {
    inner: Option<waing_ai::stream::Decoder>,
    changed_protocol: bool,
}

impl Decoder {
    pub(super) fn push(
        &mut self,
        protocol: Protocol,
        chunk: &[u8],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Checked<()> {
        let inner = self
            .inner
            .get_or_insert_with(|| waing_ai::stream::Decoder::new(protocol.into()));
        if self.changed_protocol || inner.protocol() != protocol.into() {
            self.changed_protocol = true;
            return Err(INVALID);
        }
        inner.push(chunk, abort, emit)
    }

    pub(super) fn finish(
        self,
        protocol: Protocol,
        provider: &str,
        model: &str,
        abort: &AtomicBool,
        error: Option<&'static str>,
    ) -> Response {
        self.finish_outcome(protocol, provider, model, abort, error)
            .response
    }

    pub(super) fn finish_outcome(
        self,
        protocol: Protocol,
        provider: &str,
        model: &str,
        abort: &AtomicBool,
        error: Option<&'static str>,
    ) -> waing_ai::stream::Outcome {
        let inner = self
            .inner
            .unwrap_or_else(|| waing_ai::stream::Decoder::new(protocol.into()));
        let error = if self.changed_protocol || inner.protocol() != protocol.into() {
            Some(INVALID)
        } else {
            error
        };
        inner.finish_outcome(provider, model, abort, error)
    }
}

mod exchange;
pub use exchange::{Exchange, Reply};

#[test]
fn decoder_wrapper_preserves_failures() {
    let abort = AtomicBool::new(false);
    let wire =
        b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\n";
    for bytes in [wire.as_slice(), &[]] {
        let mut decoder = Decoder::default();
        if !bytes.is_empty() {
            decoder
                .push(Protocol::Chat, bytes, &abort, &mut |_| {})
                .unwrap();
        }
        let r = decoder.finish(Protocol::Chat, "p", "m", &abort, Some("broken transfer"));
        assert_eq!(r.message.fields["error_message"], "broken transfer");
        assert_eq!(r.message.fields["content"], json!([]));
    }
    let mut decoder = Decoder::default();
    decoder
        .push(Protocol::Chat, wire, &abort, &mut |_| {})
        .unwrap();
    assert!(
        decoder
            .push(Protocol::Google, b"", &abort, &mut |_| {})
            .is_err()
    );
    let r = decoder.finish(Protocol::Chat, "p", "m", &abort, None);
    assert_eq!(r.message.fields["stop_reason"], "error");
}
