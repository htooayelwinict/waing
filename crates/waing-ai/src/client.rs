//! Synthetic loopback client. No profile, ambient credentials or endpoint override.
use crate::{
    Message, Protocol,
    prepare::{Target, prepare_for},
    registry::Error,
    stream::{Decoder, Outcome},
    transport::{self, Limits, Request, Verdict},
};
use serde_json::Value;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    mpsc::SyncSender,
};

const TOKEN: &str = "fixture-only";

/// Paths shared with the legacy SDK's synthetic server.
pub fn loopback_path(protocol: Protocol, model: &str) -> String {
    use Protocol::*;
    match protocol {
        Chat | Mistral => "/v1/chat/completions".into(),
        Responses => "/v1/responses".into(),
        Azure => format!("/openai/deployments/{model}/responses"),
        Codex => "/codex/responses".into(),
        Anthropic => "/v1/messages".into(),
        Google => format!("/v1beta/models/{model}:streamGenerateContent?alt=sse"),
        Vertex => {
            format!("/v1/publishers/google/models/{model}:streamGenerateContent?alt=sse")
        }
        Bedrock => format!("/model/{model}/converse-stream"),
    }
}

struct Preview<'a> {
    tx: Option<&'a SyncSender<String>>,
    pending: String,
    withheld: bool,
    gap: bool,
}
impl Preview<'_> {
    fn push(&mut self, text: &str) {
        if self.withheld {
            return;
        }
        self.pending.push_str(text);
        if self.pending.contains(TOKEN) {
            self.withheld = true;
            return;
        }
        // Hold a possible split credential until the next delta disambiguates it.
        let overlap = (1..TOKEN.len())
            .rev()
            .find(|&n| self.pending.ends_with(&TOKEN[..n]))
            .unwrap_or(0);
        let safe = self.pending.len() - overlap;
        if safe > 0 {
            let tail = self.pending.split_off(safe);
            let delta = std::mem::replace(&mut self.pending, tail);
            if let Some(tx) = self.tx {
                self.gap |= tx.try_send(delta).is_err();
            }
        }
    }
}

pub struct Loopback {
    target: Target,
    url: String,
}
impl Loopback {
    pub fn new(protocol: Protocol, model: &str, port: u16) -> Result<Self, Error> {
        if port == 0 {
            return Err(Error::Invalid);
        }
        if model.is_empty()
            || model == "."
            || model == ".."
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-:".contains(&b))
        {
            return Err(Error::Invalid);
        }
        if matches!(protocol, Protocol::Anthropic) {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            target: Target::new(protocol, "fixture", model),
            url: format!("http://127.0.0.1:{port}{}", loopback_path(protocol, model)),
        })
    }
    pub fn prepare(
        &self,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
    ) -> Result<String, Error> {
        prepare_for(&self.target, history, tools, limit)
            .map(|v| v.to_string())
            .map_err(|e| match e {
                crate::prepare::Error::Invalid => Error::Invalid,
                crate::prepare::Error::Unsupported => Error::Unsupported,
            })
    }
    pub fn send(
        &self,
        history: &[Message],
        tools: &[Value],
        limit: Option<u64>,
        abort: &AtomicBool,
        preview: Option<&SyncSender<String>>,
    ) -> Result<Outcome, Error> {
        if abort.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        let body = self.prepare(history, tools, limit)?;
        let mut request = Request {
            url: self.url.clone(),
            headers: vec![format!("Authorization: Bearer {TOKEN}")],
            limits: Limits {
                connect: 2,
                stall: 5,
                total: 15,
                refusal: transport::REFUSAL,
            },
        };
        let mut aws = (self.target.protocol == Protocol::Bedrock)
            .then(|| crate::aws::Frames::for_request(&self.target.model, !tools.is_empty()));
        if aws.is_some() {
            request
                .headers
                .push("Accept: application/vnd.amazon.eventstream".into());
        }
        let mut d = Decoder::new(self.target.protocol);
        let mut previews = Preview {
            tx: preview,
            pending: String::new(),
            withheld: false,
            gap: false,
        };
        let (verdict, _, _) = transport::post_told(
            &request,
            transport::Acceptance::for_protocol(self.target.protocol),
            &body,
            abort,
            &mut |part| {
                let mut emit = |text: &str| previews.push(text);
                let valid = match &mut aws {
                    Some(frames) => frames.push_with(part, abort, &mut emit),
                    None => d.push(part, abort, &mut emit).is_ok(),
                };
                valid && !previews.withheld
            },
        );
        match verdict {
            _ if abort.load(Ordering::Acquire) => return Err(Error::Cancelled),
            Verdict::Cancelled => return Err(Error::Cancelled),
            Verdict::Answered => {}
            Verdict::Refused { status, .. } => return Err(Error::Provider(status)),
            _ => return Err(Error::Transport),
        }
        let mut o = match aws {
            Some(frames) => {
                frames.finish_checked(&self.target.provider, &self.target.model, abort)?
            }
            None => d.finish_outcome(&self.target.provider, &self.target.model, abort, None),
        };
        if abort.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if o.response.events.last() != Some(&"done")
            || o.response.message.fields["content"]
                .to_string()
                .contains(TOKEN)
            || o.response.message.text().contains(TOKEN)
            || (tools.is_empty() && o.response.message.fields["stop_reason"] == "toolUse")
        {
            return Err(Error::Transport);
        }
        if let Some(tx) = preview
            && !previews.pending.is_empty()
        {
            previews.gap |= tx.try_send(previews.pending).is_err();
        }
        o.preview_gap = previews.gap;
        Ok(o)
    }
}
