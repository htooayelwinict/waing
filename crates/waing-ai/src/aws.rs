//! Framing shared by the SDK and standalone ConverseStream reader.
use crate::{
    Protocol, Response,
    stream::{Decoder, Outcome},
};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
// AWS EventStream uses the IEEE CRC-32 over the first eight bytes and again
// over the entire message preceding the final checksum (including prelude CRC).
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 == 1 {
                (crc >> 1) ^ 0xedb88320
            } else {
                crc >> 1
            };
        }
    }
    !crc
}

pub struct Frames {
    pending: Vec<u8>,
    size: usize,
    failed: bool,
    decoder: Decoder,
}

impl Default for Frames {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            size: 0,
            failed: false,
            decoder: Decoder::new(Protocol::Bedrock),
        }
    }
}
// A malformed event must not look like a complete turn with no visible output.
fn valid_delta(delta: &Value) -> bool {
    let Some(fields) = delta.as_object().filter(|fields| fields.len() == 1) else {
        return false;
    };
    if let Some(reasoning) = fields.get("reasoningContent") {
        return reasoning.as_object().is_some_and(|parts| {
            !parts.is_empty()
                && parts.iter().all(|(key, value)| {
                    matches!(key.as_str(), "text" | "signature" | "redactedContent")
                        && value.is_string()
                })
        });
    }
    delta["text"].is_string() || delta["toolUse"]["input"].is_string()
}

impl Frames {
    /// Enable model-specific handling before consuming the first stream fragment.
    pub fn for_request(model: &str, tools: bool) -> Self {
        let mut frames = Self::default();
        frames.decoder.nova_tool_text(model, tools);
        frames
    }

    pub fn finish(self, model: &str, abort: &AtomicBool) -> Option<Response> {
        self.finish_measured(model, abort).map(|o| o.response)
    }
    pub fn finish_measured(self, model: &str, abort: &AtomicBool) -> Option<Outcome> {
        self.finish_outcome("amazon-bedrock", model, abort)
    }
    pub(crate) fn finish_checked(
        self,
        provider: &str,
        model: &str,
        abort: &AtomicBool,
    ) -> Result<Outcome, crate::registry::Error> {
        use crate::registry::Error;
        let outcome = self
            .finish_outcome(provider, model, abort)
            .ok_or(Error::Transport)?;
        if abort.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        // Only the local decoder sets this field, after validating the terminal event.
        if outcome
            .response
            .message
            .fields
            .get("error_message")
            .and_then(Value::as_str)
            == Some(crate::stream::GENERATION_LIMIT)
        {
            return Err(Error::GenerationLimit);
        }
        Ok(outcome)
    }

    pub(crate) fn finish_outcome(
        self,
        provider: &str,
        model: &str,
        abort: &AtomicBool,
    ) -> Option<Outcome> {
        (!self.failed && self.pending.is_empty())
            .then(|| self.decoder.finish_outcome(provider, model, abort, None))
    }
    pub fn push(&mut self, chunk: &[u8], abort: &AtomicBool) -> bool {
        self.push_with(chunk, abort, &mut |_| {})
    }
    pub(crate) fn push_with(
        &mut self,
        chunk: &[u8],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> bool {
        if self.failed {
            return false;
        }
        self.failed = true;
        // Match the SDK decoder's entire turn limit, including AWS framing.
        self.size = self.size.saturating_add(chunk.len());
        if self.size > 16 * 1024 * 1024 || abort.load(Ordering::SeqCst) {
            return false;
        }
        self.pending.extend_from_slice(chunk);
        let mut rest = &self.pending[..];
        while rest.len() >= 12 {
            let word = |offset| u32::from_be_bytes(rest[offset..offset + 4].try_into().unwrap());
            let total = word(0) as usize;
            let headers = word(4) as usize;
            if crc32(&rest[..8]) != word(8)
                || headers > 128 * 1024
                || total < 16 + headers
                || total > 16 * 1024 * 1024
            {
                return false;
            }
            if rest.len() < total {
                break;
            }
            let end = total - 4;
            if crc32(&rest[..end]) != word(end) {
                return false;
            }
            let Some(name) = event_name(&rest[12..12 + headers]) else {
                return false;
            };
            let Ok(payload @ Value::Object(_)) =
                serde_json::from_slice::<Value>(&rest[12 + headers..end])
            else {
                return false;
            };
            if name == "contentBlockDelta" && !valid_delta(&payload["delta"]) {
                return false;
            }
            if name == "messageStop" && self.decoder.has_open_blocks() {
                return false;
            }
            // The shared decoder recognizes other providers' finish reasons.
            // Only these five spellings are successful on ConverseStream.
            if name == "messageStop"
                && !matches!(
                    payload["stopReason"].as_str(),
                    Some(
                        "end_turn"
                            | "stop_sequence"
                            | "max_tokens"
                            | "model_context_window_exceeded"
                            | "tool_use"
                    )
                )
            {
                return false;
            }
            // The shared reader consumes complete JSON envelopes. Re-encode
            // parsed values so newlines in a payload cannot create new events.
            let event = json!({(name):payload});
            let record = format!("data: {event}\n\n");
            if self.decoder.push(record.as_bytes(), abort, emit).is_err() {
                return false;
            }
            rest = &rest[total..];
        }
        self.pending.drain(..self.pending.len() - rest.len());
        self.failed = false;
        true
    }
}

/// ConverseStream sends string pseudo-headers. Refuse exceptions, duplicated
/// names and malformed values before inspecting the body.
fn event_name(mut h: &[u8]) -> Option<&str> {
    let mut headers = std::collections::BTreeMap::new();
    while !h.is_empty() {
        let (&len, rest) = h.split_first()?;
        let (key, rest) = rest.split_at_checked(len as usize)?;
        let [7, hi, lo, rest @ ..] = rest else {
            return None;
        };
        let (value, next) = rest.split_at_checked(u16::from_be_bytes([*hi, *lo]) as usize)?;
        let key = std::str::from_utf8(key).ok()?;
        let value = std::str::from_utf8(value).ok()?;
        if key.is_empty() || headers.insert(key, value).is_some() {
            return None;
        }
        h = next;
    }
    if headers.get(":message-type") != Some(&"event")
        || headers.get(":content-type") != Some(&"application/json")
    {
        return None;
    }
    headers.get(":event-type").copied()
}

#[test]
fn aws_turn_limit_includes_framing() {
    let mut full = Frames {
        size: 16 * 1024 * 1024 - 1,
        ..Frames::default()
    };
    assert!(!full.push(&[0, 0], &AtomicBool::new(false)));
}
