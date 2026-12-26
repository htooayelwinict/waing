//! The answer so far, told while the call runs: the reference's
//! AssistantMessageEvent (`waing/ai/types.py:206-291`). One mutable partial message, behind the guard that keeps an echoed credential from
//! every observer.
mod preview;
use super::*;
use crate::StreamEvent;
use crate::stream::Kind;
use std::collections::{HashMap, VecDeque};

/// One step of a content block, from a decoder. `at` orders the blocks.
pub(super) enum Signal<'a> {
    Start {
        at: u64,
        kind: Kind,
        id: &'a str,
        name: &'a str,
        arguments: &'a str,
    },
    ThinkingDelta {
        at: u64,
        text: &'a str,
    },
    /// The block as it is stored.
    End {
        at: u64,
        block: Value,
    },
}
/// The credential appeared in the answer.
pub(super) struct Leaked;

pub struct Live<'a> {
    key: &'a str,
    abort: &'a AtomicBool,
    partial: Message,
    /// The blocks of the partial, in order.
    order: Vec<(u64, Kind)>,
    /// Text that could be the start of the credential, across blocks: the
    /// text of every block is shown as one stream.
    held: String,
    /// Which blocks the held text belongs to, oldest first.
    owed: VecDeque<(u64, usize)>,
    /// The same guard for each block of reasoning or call arguments.
    guards: HashMap<u64, String>,
    // Ranges in the decoder's argument buffer. A possible key suffix delays
    // the entire delta so its bytes and preview are delivered together.
    pending: HashMap<u64, VecDeque<std::ops::Range<usize>>>,
    text: Option<&'a mut dyn FnMut(&str)>,
    event: Option<&'a mut dyn FnMut(StreamEvent<'_>)>,
}
/// What may be shown now of `held` with `text` added, or None once the
/// credential is in it. What stays held could still become the credential.
fn release(key: &str, held: &mut String, text: &str) -> Option<String> {
    held.push_str(text);
    if held.contains(key) {
        return None;
    }
    let keep = (1..key.len())
        .rev()
        .find(|&n| key.is_char_boundary(n) && held.ends_with(&key[..n]))
        .unwrap_or(0);
    let rest = held.split_off(held.len() - keep);
    Some(std::mem::replace(held, rest))
}
/// Whether a decoded key or string of a value holds the credential.
pub fn holds(v: &Value, key: &str) -> bool {
    match v {
        Value::String(s) => s.contains(key),
        Value::Array(items) => items.iter().any(|v| holds(v, key)),
        Value::Object(fields) => fields.iter().any(|(k, v)| k.contains(key) || holds(v, key)),
        _ => false,
    }
}
impl<'a> Live<'a> {
    /// `text` gets the answer's text as it may be shown; `event` each event.
    pub fn new(
        key: &'a str,
        abort: &'a AtomicBool,
        (api, provider, model): (&str, &str, &str),
        text: &'a mut dyn FnMut(&str),
        event: &'a mut dyn FnMut(StreamEvent<'_>),
    ) -> Self {
        // The reference's blank message (`_shared.py` `blank_assistant_message`).
        let fields = json!({"content":[],"api":api,"provider":provider,"model":model,"usage":Usage::default(),"stop_reason":"stop"});
        Self {
            key,
            abort,
            partial: Message {
                role: "assistant".into(),
                fields: fields.as_object().cloned().unwrap_or_default(),
            },
            order: vec![],
            held: String::new(),
            owed: VecDeque::new(),
            guards: HashMap::new(),
            pending: HashMap::new(),
            text: Some(text),
            event: Some(event),
        }
    }
    fn tell(&mut self, kind: &'static str, fields: Option<Value>) {
        if !self.abort.load(Ordering::SeqCst)
            && let Some(event) = self.event.as_mut()
        {
            event(StreamEvent {
                kind,
                fields,
                partial: Some(&self.partial),
            })
        }
    }
    /// The answer began.
    pub fn start(&mut self) {
        self.tell("start", None)
    }
    pub(super) fn record_id(&mut self, id: &str) -> Result<(), Leaked> {
        if id.contains(self.key) {
            return Err(Leaked);
        }
        self.partial.fields.insert("response_id".into(), json!(id));
        Ok(())
    }
    pub(super) fn check_value(&self, value: &Value) -> Result<(), Leaked> {
        if value.to_string().contains(self.key) || holds(value, self.key) {
            return Err(Leaked);
        }
        Ok(())
    }
    pub(super) fn response_id(&self) -> Option<&str> {
        self.partial.fields.get("response_id")?.as_str()
    }
    fn index(&self, at: u64) -> Option<usize> {
        self.order.iter().position(|(a, _)| *a == at)
    }
    fn block(&mut self, index: usize) -> Option<&mut Value> {
        self.partial.fields.get_mut("content")?.get_mut(index)
    }
    /// Check decoded values before exposing them to either callback.
    fn arguments(&mut self, at: u64, raw: &str) -> Result<(), Leaked> {
        let key = self.key;
        if let Some(index) = self.index(at)
            && let Some(block) = self.block(index)
            && let Some(args) = preview::preview(raw, &block["arguments"])
        {
            if holds(&args, key) {
                return Err(Leaked);
            }
            block["arguments"] = args;
        }
        Ok(())
    }
    pub(super) fn tool_delta(&mut self, at: u64, raw: &str, start: usize) -> Result<(), Leaked> {
        let held = self.guards.entry(at).or_default();
        release(self.key, held, &raw[start..]).ok_or(Leaked)?;
        let safe = raw.len() - held.len();
        self.pending
            .entry(at)
            .or_default()
            .push_back(start..raw.len());
        self.drain_tool(at, raw, safe)
    }

    pub(super) fn checked_arguments(&self, raw: &str) -> Result<Value, Leaked> {
        let args = preview::parse(raw);
        if raw.contains(self.key) || holds(&args, self.key) {
            return Err(Leaked);
        }
        Ok(args)
    }

    /// Check the entire replacement before releasing a held prefix. A done
    /// frame supplies a missing suffix, while item completion only ends the block.
    pub(super) fn complete_arguments(
        &mut self,
        at: u64,
        had: &str,
        whole: &str,
        emit_suffix: bool,
    ) -> Result<Value, Leaked> {
        let args = self.checked_arguments(whole)?;
        self.finish_deltas(at, had)?;
        if emit_suffix && !self.cancelled() {
            if let Some(index) = self.index(at)
                && let Some(block) = self.block(index)
            {
                block["arguments"] = args.clone();
            }
            if let Some(rest) = whole.strip_prefix(had).filter(|s| !s.is_empty()) {
                self.add(at, rest)?;
            }
        }
        Ok(args)
    }

    pub(super) fn finish_deltas(&mut self, at: u64, raw: &str) -> Result<(), Leaked> {
        self.guards.remove(&at);
        self.drain_tool(at, raw, raw.len())
    }

    fn drain_tool(&mut self, at: u64, raw: &str, safe: usize) -> Result<(), Leaked> {
        while !self.cancelled()
            && let Some(queue) = self.pending.get_mut(&at)
        {
            if !queue.front().is_some_and(|r| r.end <= safe) {
                break;
            }
            let Some(range) = queue.pop_front() else {
                break;
            };
            self.arguments(at, &raw[..range.end])?;
            self.add(at, &raw[range])?;
        }
        Ok(())
    }

    /// Exercise a Responses publication plan without lending any partials.
    pub(super) fn preflight<T>(&self, plan: impl FnOnce(&mut Live<'_>) -> T) -> T {
        plan(&mut Live {
            key: self.key,
            abort: self.abort,
            partial: self.partial.clone(),
            order: self.order.clone(),
            held: self.held.clone(),
            owed: self.owed.clone(),
            guards: self.guards.clone(),
            pending: self.pending.clone(),
            text: None,
            event: None,
        })
    }

    pub(super) fn cancelled(&self) -> bool {
        self.abort.load(Ordering::SeqCst)
    }

    /// A terminal-only Responses item follows the slots already displayed.
    /// Called during publication, after the last index-ordered start.
    pub(super) fn append(&mut self, at: u64, kind: Kind, block: &Value) -> Result<(), Leaked> {
        self.open(
            at,
            self.order.len(),
            kind,
            block["id"].as_str().unwrap_or(""),
            block["name"].as_str().unwrap_or(""),
            "",
        )
    }

    fn open(
        &mut self,
        at: u64,
        index: usize,
        kind: Kind,
        id: &str,
        name: &str,
        arguments: &str,
    ) -> Result<(), Leaked> {
        if self.index(at).is_some() {
            return Ok(());
        }
        if id.contains(self.key) || name.contains(self.key) {
            return Err(Leaked);
        }
        self.order.insert(index, (at, kind));
        let (block, told) = match kind {
            Kind::Text => (json!({"type":"text","text":""}), "text_start"),
            Kind::Thinking => (json!({"type":"thinking","thinking":""}), "thinking_start"),
            Kind::Call => (
                json!({"type":"toolCall","id":id,"name":name,"arguments":{}}),
                "toolcall_start",
            ),
        };
        if let Some(Value::Array(content)) = self.partial.fields.get_mut("content") {
            content.insert(index, block);
        }
        if kind == Kind::Call {
            self.arguments(at, arguments)?;
        }
        self.tell(told, Some(json!({"content_index":index})));
        Ok(())
    }

    pub(super) fn signal(&mut self, signal: Signal<'_>) -> Result<(), Leaked> {
        match signal {
            Signal::Start {
                at,
                kind,
                id,
                name,
                arguments,
            } => {
                let index = self.order.partition_point(|(a, _)| *a < at);
                self.open(at, index, kind, id, name, arguments)?;
            }
            Signal::ThinkingDelta { at, text } => {
                if self.index(at).is_some() {
                    let held = self.guards.entry(at).or_default();
                    let safe = release(self.key, held, text).ok_or(Leaked)?;
                    self.add(at, &safe)?;
                }
            }
            Signal::End { at, block } => {
                let Some(index) = self.index(at) else {
                    return Ok(());
                };
                // JSON escapes can spell the credential where the text does
                // not, and hide it where a decoded string holds it.
                self.check_value(&block)?;
                if self.order[index].1 == Kind::Thinking {
                    // What is held cannot grow into the credential any more.
                    let held = self.guards.remove(&at).unwrap_or_default();
                    self.add(at, &held)?;
                }
                if !self.cancelled() {
                    self.end(at, block)?;
                }
            }
        }
        Ok(())
    }
    pub(super) fn text_is_held(&self, at: u64) -> bool {
        self.owed.iter().any(|(slot, _)| *slot == at)
    }

    pub(super) fn text_delta(
        &mut self,
        at: u64,
        text: &str,
        released: impl FnMut(&mut Self, u64) -> Result<(), Leaked>,
    ) -> Result<(), Leaked> {
        match self.owed.back_mut() {
            Some((last, n)) if *last == at => *n += text.len(),
            _ => self.owed.push_back((at, text.len())),
        }
        let safe = release(self.key, &mut self.held, text).ok_or(Leaked)?;
        self.pay(&safe, released)
    }

    /// Release text in wire order and let the reader publish an eligible end
    /// as soon as the last held bytes for its slot have been delivered.
    fn pay(
        &mut self,
        safe: &str,
        mut released: impl FnMut(&mut Self, u64) -> Result<(), Leaked>,
    ) -> Result<(), Leaked> {
        let mut rest = safe;
        while !rest.is_empty() && !self.cancelled() {
            let Some((at, n)) = self.owed.front_mut() else {
                return Ok(());
            };
            let at = *at;
            let k = (*n).min(rest.len());
            *n -= k;
            let paid = *n == 0;
            if paid {
                self.owed.pop_front();
            }
            let (now, later) = rest.split_at(k);
            self.add(at, now)?;
            if paid && !self.cancelled() && !self.text_is_held(at) {
                released(self, at)?;
            }
            rest = later;
        }
        Ok(())
    }
    fn add(&mut self, at: u64, text: &str) -> Result<(), Leaked> {
        let Some(index) = self.index(at) else {
            return Ok(());
        };
        if (text.is_empty() && self.order[index].1 != Kind::Call)
            || self.abort.load(Ordering::SeqCst)
        {
            return Ok(());
        }
        let (field, told) = match self.order[index].1 {
            Kind::Text => ("text", "text_delta"),
            Kind::Thinking => ("thinking", "thinking_delta"),
            // The stream supplies parsed arguments separately.
            Kind::Call => ("", "toolcall_delta"),
        };
        if let Some(Value::String(s)) = self.block(index).and_then(|b| b.get_mut(field)) {
            s.push_str(text);
        }
        if field == "text" {
            self.check_text(index, text.len())?;
            if let Some(deliver) = self.text.as_mut() {
                deliver(text);
            }
        }
        self.tell(told, Some(json!({"content_index":index,"delta":text})));
        Ok(())
    }
    /// Item completion can replace a delta or supply text without any delta.
    /// In display order, only a match touching the edit can be new. Include
    /// up to one key on each side, even across intervening non-text blocks.
    fn check_text(&self, index: usize, changed: usize) -> Result<(), Leaked> {
        let blocks = self.partial.fields["content"].as_array().ok_or(Leaked)?;
        fn text(block: &Value) -> &[u8] {
            block["text"].as_str().unwrap_or("").as_bytes()
        }
        let current = text(&blocks[index]);
        let split = current.len().saturating_sub(changed);
        let (prefix, edit) = current.split_at(split);
        let mut bytes: Vec<u8> = prefix
            .iter()
            .rev()
            .chain(
                blocks[..index]
                    .iter()
                    .rev()
                    .flat_map(|b| text(b).iter().rev()),
            )
            .take(self.key.len())
            .copied()
            .collect();
        bytes.reverse();
        bytes.extend_from_slice(edit);
        bytes.extend(
            blocks[index + 1..]
                .iter()
                .flat_map(text)
                .take(self.key.len()),
        );
        if String::from_utf8_lossy(&bytes).contains(self.key) {
            return Err(Leaked);
        }
        Ok(())
    }
    fn end(&mut self, at: u64, block: Value) -> Result<(), Leaked> {
        let Some(index) = self.index(at) else {
            return Ok(());
        };
        let (told, fields) = match self.order[index].1 {
            Kind::Text => (
                "text_end",
                json!({"content_index":index,"content":block["text"]}),
            ),
            Kind::Thinking => (
                "thinking_end",
                json!({"content_index":index,"content":block["thinking"]}),
            ),
            Kind::Call => (
                "toolcall_end",
                json!({"content_index":index,"tool_call":block}),
            ),
        };
        if let Some(slot) = self.block(index) {
            *slot = block;
        }
        if self.order[index].1 == Kind::Text {
            self.check_text(index, usize::MAX)?;
        }
        self.tell(told, Some(fields));
        Ok(())
    }
    pub(super) fn flush_text(
        &mut self,
        released: impl FnMut(&mut Self, u64) -> Result<(), Leaked>,
    ) -> Result<(), Leaked> {
        let held = std::mem::take(&mut self.held);
        self.pay(&held, released)
    }
}
