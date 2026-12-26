//! Offline provider events. The transport supplies SSE or decoded Bedrock envelopes.
use crate::{Message, Protocol, Usage, signatures as prepare};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, HashSet},
    sync::atomic::{AtomicBool, Ordering},
};
mod families;
mod measurement;
pub use measurement::Measurements;

/// Settled response and its optional provider measurements.
pub struct Outcome {
    /// At least one provisional text update could not be delivered.
    pub preview_gap: bool,
    pub response: Response,
    pub measured: Measurements,
}

/// Final model snapshot and ordered provider event kinds from a fixed stream.
pub struct Response {
    pub message: Message,
    pub events: Vec<&'static str>,
}
/// Chat Completions gateways disagree on where reasoning text belongs.
pub const REASONING_FIELDS: [&str; 3] = ["reasoning_content", "reasoning", "reasoning_text"];

pub type Checked<T> = Result<T, &'static str>;
pub(crate) const GENERATION_LIMIT: &str =
    "Provider output token limit reached before producing user-visible text or a tool call";
const CANCELLED: &str = "Cancelled";
pub const INVALID: &str = "Invalid provider stream";
pub const MAX: usize = 16 * 1024 * 1024;
fn stop_reason(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "stop" | "STOP" | "end" | "end_turn" | "stop_sequence" | "pause_turn" | "completed" => {
            "stop"
        }
        "max_tokens"
        | "length"
        | "model_length"
        | "MAX_TOKENS"
        | "model_context_window_exceeded" => "length",
        "tool_use" | "tool_calls" | "function_call" => "toolUse",
        _ => return None,
    })
}
/// The reference's words for a stream that ended without its last event, by
/// family (`chat_stream.py:160`, `mistral_stream.py:253`, `responses_stream.py:479`,
/// `google_stream.py:245`, `bedrock_stream.py:233`).
/// Preserve the existing message for profiles outside the retry change.
pub fn truncated(p: Protocol) -> &'static str {
    use Protocol::*;
    match p {
        Chat => "Stream ended without finish_reason",
        Mistral => "Mistral stream ended before finish_reason",
        Responses | Azure | Codex => "Responses stream ended before a terminal response event",
        Anthropic => "Provider stream truncated",
        Google | Vertex => "Google stream ended before finishReason",
        Bedrock => "Bedrock stream ended before messageStop",
    }
}
/// Call IDs and tool names. The decoder and stored history share this rule, so a
/// call that was stored can always be sent again.
pub fn identifier(s: &str) -> bool {
    !s.trim().is_empty() && !s.chars().any(char::is_control)
}
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    Text,
    Thinking,
    Call,
}
/// One content block in the order the provider produced it.
struct Part {
    kind: Kind,
    /// Text, reasoning or the raw argument JSON.
    body: String,
    /// Byte offset and earliest output position for unpublished text.
    deferred_from: Option<(usize, u64)>,
    /// Opaque provider state that the next request must return unchanged.
    signature: String,
    redacted: bool,
    started: bool,
    ended: bool,
    id: String,
    name: String,
}
impl Part {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            body: String::new(),
            deferred_from: None,
            signature: String::new(),
            redacted: false,
            started: false,
            ended: false,
            id: String::new(),
            name: String::new(),
        }
    }
}
#[derive(Default)]
struct Turn {
    parts: Vec<Part>,
    // Nova Pro can put private tool reasoning in ordinary text deltas.
    nova_pending: Option<BTreeMap<usize, String>>,
    mistral_content_at: Option<usize>,
    /// Provider block index to position in `parts`.
    slots: BTreeMap<u64, usize>,
    open_blocks: HashSet<u64>,
    closed_blocks: HashSet<u64>,
    /// The stream ended a block that it never started.
    lost_block: bool,
    /// Encrypted reasoning that a gateway reports beside the call it belongs to.
    details: Vec<Value>,
    /// Finished Responses items by output index.
    items: BTreeMap<u64, Value>,
    /// Responses deltas can span more than one completed message.
    response_preview: String,
    confirmed_bytes: usize,
    defer_preview: bool,
    announced: BTreeMap<u64, Value>,
    usage: Usage,
    measured: Measurements,
    events: Vec<&'static str>,
    stop: Option<&'static str>,
    terminal: bool,
}
impl Turn {
    fn push(&mut self, kind: Kind) -> Checked<usize> {
        if self.parts.len() >= 1024 {
            return Err(INVALID);
        }
        self.parts.push(Part::new(kind));
        Ok(self.parts.len() - 1)
    }
    /// Continue the last block when it has this kind, otherwise start another.
    fn current(&mut self, kind: Kind) -> Checked<usize> {
        match self.parts.last() {
            Some(p) if p.kind == kind => Ok(self.parts.len() - 1),
            _ => self.push(kind),
        }
    }
    /// Chat Completions has one text and one reasoning field per message.
    fn only(&mut self, kind: Kind) -> Checked<usize> {
        match self.parts.iter().position(|p| p.kind == kind) {
            Some(at) => Ok(at),
            None => self.push(kind),
        }
    }
    fn slot(&mut self, index: u64, kind: Kind) -> Checked<usize> {
        if let Some(&at) = self.slots.get(&index) {
            return if self.parts[at].kind == kind {
                Ok(at)
            } else {
                Err(INVALID)
            };
        }
        let at = self.push(kind)?;
        self.slots.insert(index, at);
        Ok(at)
    }
    fn is_call(&self, index: u64) -> bool {
        self.slots
            .get(&index)
            .is_some_and(|&at| self.parts[at].kind == Kind::Call)
    }
    fn start(&mut self, at: usize) {
        let part = &mut self.parts[at];
        if !std::mem::replace(&mut part.started, true) {
            self.events.push(match part.kind {
                Kind::Text => "text_start",
                Kind::Thinking => "thinking_start",
                Kind::Call => "toolcall_start",
            });
        }
    }
    fn end(&mut self, at: usize) {
        if self.parts[at].started && !self.parts[at].ended {
            self.parts[at].ended = true;
            self.events.push(match self.parts[at].kind {
                Kind::Text => "text_end",
                Kind::Thinking => "thinking_end",
                Kind::Call => "toolcall_end",
            });
        }
    }
    fn close_previous(&mut self, next: Kind) {
        if let Some(at) = self.parts.len().checked_sub(1)
            && self.parts[at].kind != next
        {
            self.end(at);
        }
    }
    fn append(&mut self, at: usize, s: &str, emit: &mut dyn FnMut(&str)) {
        if s.is_empty() && self.parts[at].kind != Kind::Call {
            return;
        }
        self.start(at);
        self.parts[at].body.push_str(s);
        self.events.push(match self.parts[at].kind {
            Kind::Text => "text_delta",
            Kind::Thinking => "thinking_delta",
            Kind::Call => "toolcall_delta",
        });
        if self.parts[at].kind == Kind::Text {
            emit(s);
        }
    }
    /// Fill in call identity. A later fragment cannot change it.
    fn identify(&mut self, at: usize, id: Option<&str>, name: Option<&str>) -> Checked<()> {
        self.start(at);
        let part = &mut self.parts[at];
        for (field, value) in [(&mut part.id, id), (&mut part.name, name)] {
            if let Some(v) = value.filter(|s| !s.is_empty()) {
                if field.is_empty() {
                    field.push_str(v);
                } else if field != v {
                    return Err(INVALID);
                }
            }
        }
        Ok(())
    }
    fn stop(&mut self, reason: &str) -> Checked<()> {
        if self.stop.is_some() {
            return Err(INVALID);
        }
        self.stop = Some(stop_reason(reason).ok_or("Provider rejected response")?);
        Ok(())
    }
    fn finish(&mut self, p: Protocol, provider: &str) -> Checked<Value> {
        if !self.terminal {
            return Err(truncated(p));
        }
        if p == Protocol::Mistral {
            self.finish_mistral_content();
        }
        self.settle(provider);
        let mut reason = self.stop.ok_or(INVALID)?;
        let called = self.parts.iter().any(|p| p.kind == Kind::Call);
        let filled = |kind: Kind| {
            self.parts
                .iter()
                .any(|p| p.kind == kind && !p.body.trim().is_empty())
        };
        if reason == "length" && called {
            return Err("Incomplete provider tool call");
        }
        // Responses reports this limit in its terminal event and keeps the reasoning.
        let responses = matches!(p, Protocol::Responses | Protocol::Azure | Protocol::Codex);
        let reasoned = self
            .parts
            .iter()
            .any(|p| p.kind == Kind::Thinking && !p.signature.is_empty());
        if reason == "length" && !filled(Kind::Text) && !(responses && reasoned) {
            if p == Protocol::Chat {
                for at in 0..self.parts.len() {
                    self.end(at);
                }
            }
            return Err(GENERATION_LIMIT);
        }
        if !called && !filled(Kind::Text) && !filled(Kind::Thinking) && !(responses && reasoned) {
            return Err("Provider returned error: empty turn");
        }
        if self.lost_block {
            return Err("Provider returned error: stream lost a content block");
        }
        if reason == "toolUse" && !called {
            // Some gateways use this reason for an ordinary text answer.
            if p != Protocol::Chat {
                return Err(INVALID);
            }
            reason = "stop";
        }
        let mut blocks = vec![];
        let mut ids = HashSet::new();
        for at in 0..self.parts.len() {
            let part = &self.parts[at];
            if part.kind != Kind::Call && part.body.is_empty() && part.signature.is_empty() {
                continue;
            }
            self.start(at);
            let part = &self.parts[at];
            let (mut block, signature) = match part.kind {
                Kind::Text => (json!({"type":"text","text":part.body}), "text_signature"),
                Kind::Thinking => (
                    json!({"type":"thinking","thinking":part.body}),
                    "thinking_signature",
                ),
                Kind::Call => {
                    if !identifier(&part.id)
                        || !identifier(&part.name)
                        || !ids.insert(part.id.clone())
                    {
                        return Err(INVALID);
                    }
                    // A closed call without fragments takes no arguments.
                    let args = match part.body.as_str() {
                        "" => json!({}),
                        s => serde_json::from_str::<Value>(s)
                            .map_err(|_| "Incomplete provider tool call")?,
                    };
                    if !args.is_object() {
                        return Err(INVALID);
                    }
                    reason = "toolUse";
                    (
                        json!({"type":"toolCall","id":part.id,"name":part.name,"arguments":args}),
                        "thought_signature",
                    )
                }
            };
            if !part.signature.is_empty() {
                block[signature] = json!(part.signature);
            }
            if part.redacted {
                block["redacted"] = json!(true);
            }
            blocks.push(block);
            self.end(at);
        }
        Ok(json!({"content":blocks,"stop_reason":reason,"usage":self.usage}))
    }
}
/// Decode complete SSE records. Calls remain private until the terminal and suffix
/// have been checked, including when a tool argument spans many chunks.
pub fn decode<'a>(
    p: Protocol,
    provider: &str,
    model: &str,
    chunks: impl IntoIterator<Item = &'a [u8]>,
    abort: &AtomicBool,
    emit: &mut dyn FnMut(&str),
) -> Response {
    let mut decoder = Decoder::new(p);
    for chunk in chunks {
        if decoder.push(chunk, abort, emit).is_err() {
            break;
        }
    }
    decoder.finish(provider, model, abort, None)
}

/// The same frame parser backs fixture replay and each synchronous HTTP callback.
pub struct Decoder {
    protocol: Protocol,
    failure: Option<&'static str>,
    turn: Turn,
    line: Vec<u8>,
    data: Vec<u8>,
    size: usize,
    done: bool,
}
impl Decoder {
    pub fn new(protocol: Protocol) -> Self {
        Self {
            protocol,
            failure: None,
            turn: Turn::default(),
            line: Vec::new(),
            data: Vec::new(),
            size: 0,
            done: false,
        }
    }

    /// Live transports can require explicit block closure even when older
    /// replay records omit a final text block boundary.
    pub fn has_open_blocks(&self) -> bool {
        !self.turn.open_blocks.is_empty()
    }

    pub(crate) fn nova_tool_text(&mut self, model: &str, tools: bool) {
        if tools
            && matches!(
                model,
                "us.amazon.nova-pro-v1:0"
                    | "amazon.nova-pro-v1:0"
                    | "eu.amazon.nova-pro-v1:0"
                    | "apac.amazon.nova-pro-v1:0"
            )
        {
            self.turn.nova_pending = Some(BTreeMap::new());
        }
    }

    pub fn protocol(&self) -> Protocol {
        self.protocol
    }

    /// A failed chunk permanently invalidates this generation, even when a
    /// complete-looking tool call appeared in an earlier chunk.
    pub fn push(
        &mut self,
        chunk: &[u8],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Checked<()> {
        if let Some(error) = self.failure {
            return Err(error);
        }
        let result = self.consume(chunk, abort, emit);
        self.failure = result.err();
        result
    }

    fn consume(
        &mut self,
        chunk: &[u8],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Checked<()> {
        let p = self.protocol;
        self.size = self.size.saturating_add(chunk.len());
        if self.size > MAX {
            return Err("Response too large");
        }
        if abort.load(Ordering::SeqCst) {
            return Err(CANCELLED);
        }
        for &b in chunk {
            if b != b'\n' {
                self.line.push(b);
                continue;
            }
            let l = self.line.strip_suffix(b"\r").unwrap_or(&self.line);
            if let Some(value) = l.strip_prefix(b"data:") {
                self.data
                    .extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                self.data.push(b'\n');
            } else if l.is_empty() && !self.data.is_empty() {
                if self.done {
                    return Err(INVALID);
                }
                if abort.load(Ordering::SeqCst) {
                    return Err(CANCELLED);
                }
                if self.data == b"[DONE]\n" {
                    self.done = true;
                } else {
                    let v: Value = serde_json::from_slice(&self.data).map_err(|_| INVALID)?;
                    if !v.is_object() || !v["error"].is_null() {
                        return Err("Provider response failed");
                    }
                    self.turn.event(p, &v, emit)?;
                }
                self.data.clear();
            }
            self.line.clear();
        }
        Ok(())
    }
    /// Every record ended, or only the final marker lacks its blank line.
    fn closed(&self) -> bool {
        matches!(
            (self.data.as_slice(), self.line.as_slice()),
            (b"" | b"[DONE]\n", b"") | (b"", b"data: [DONE]" | b"data:[DONE]")
        )
    }
    pub fn finish(
        self,
        provider: &str,
        model: &str,
        abort: &AtomicBool,
        error: Option<&'static str>,
    ) -> Response {
        self.finish_outcome(provider, model, abort, error).response
    }

    pub fn finish_outcome(
        self,
        provider: &str,
        model: &str,
        abort: &AtomicBool,
        error: Option<&'static str>,
    ) -> Outcome {
        let p = self.protocol;
        let closed = self.closed();
        let mut turn = self.turn;
        turn.events.insert(0, "start");
        let aborted = self.failure == Some(CANCELLED) || abort.load(Ordering::SeqCst);
        let result = if aborted {
            Err(CANCELLED)
        } else if let Some(err) = self.failure.or(error) {
            Err(err)
        } else if !closed {
            Err(truncated(p))
        } else {
            turn.finish(p, provider)
        };
        let measured = if result.is_ok() {
            turn.measured
        } else {
            Measurements::default()
        };
        let mut fields = match result {
            Ok(v) => {
                turn.events.push("done");
                v
            }
            Err(e) => {
                turn.events.push("error");
                json!({"content":[],"stop_reason":if aborted{"aborted"}else{"error"},"error_message":e})
            }
        };
        fields["api"] = json!(p.api());
        fields["provider"] = json!(provider);
        fields["model"] = json!(model);
        Outcome {
            preview_gap: false,
            measured,
            response: Response {
                message: Message {
                    role: "assistant".into(),
                    fields: fields.as_object().unwrap().clone(),
                },
                events: turn.events,
            },
        }
    }
}

#[cfg(test)]
mod nova_tests {
    use super::*;

    fn run(chunks: &[&str], model: &str, tools: bool) -> Result<(String, String), &'static str> {
        blocks(&[chunks], model, tools)
    }
    fn blocks(
        blocks: &[&[&str]],
        model: &str,
        tools: bool,
    ) -> Result<(String, String), &'static str> {
        let mut d = Decoder::new(Protocol::Bedrock);
        d.nova_tool_text(model, tools);
        let abort = AtomicBool::new(false);
        let mut preview = String::new();
        let mut send = |v: Value| {
            d.push(format!("data: {v}\n\n").as_bytes(), &abort, &mut |s| {
                preview.push_str(s)
            })
        };
        send(json!({"messageStart":{"role":"assistant"}}))?;
        for (index, chunks) in blocks.iter().enumerate() {
            for text in *chunks {
                send(
                    json!({"contentBlockDelta":{"contentBlockIndex":index,"delta":{"text":text}}}),
                )?;
            }
            send(json!({"contentBlockStop":{"contentBlockIndex":index}}))?;
        }
        send(json!({"messageStop":{"stopReason":"end_turn"}}))?;
        let r = d.finish("amazon-bedrock", model, &abort, None);
        Ok((preview, r.message.text()))
    }
    const MODEL: &str = "us.amazon.nova-pro-v1:0";
    #[test]
    fn nova_cross_block_tags() {
        let (preview, answer) = blocks(
            &[&["<think"], &["ing>internal</think"], &["ing>visible"]],
            MODEL,
            true,
        )
        .unwrap();
        assert_eq!(preview, "visible");
        assert_eq!(answer, "visible");
    }
    #[test]
    fn nova_regional_routes() {
        for m in ["eu.amazon.nova-pro-v1:0", "apac.amazon.nova-pro-v1:0"] {
            assert_eq!(
                run(&["<thinking>internal</thinking>visible"], m, true).unwrap(),
                ("visible".into(), "visible".into())
            );
        }
    }

    #[test]
    fn nova_tool_text_keeps_only_visible_answer() {
        let s = "<thinking>internal</thinking>\n\nanswer<thinking>second</thinking>!";
        for i in 0..=s.len() {
            assert_eq!(
                run(&[&s[..i], &s[i..]], MODEL, true).unwrap(),
                ("answer!".into(), "answer!".into())
            );
        }
    }

    #[test]
    fn nova_tool_text_rejects_unclosed_tag() {
        assert!(run(&["<think", "ing>internal"], MODEL, true).is_err());
    }

    #[test]
    fn nova_tool_text_preserves_other_routes_and_plain_text() {
        let literal = "<thinking>example</thinking>";
        for (model, tools, s) in [
            (MODEL, false, literal),
            ("global.xai.grok-4.7", true, literal),
            (MODEL, true, "  abc < 3\n"),
        ] {
            assert_eq!(run(&[s], model, tools).unwrap(), (s.into(), s.into()));
        }
    }
}
