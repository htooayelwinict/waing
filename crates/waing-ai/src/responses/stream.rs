use super::*;
use crate::stream::Kind;
use live::{Leaked, Live, Signal};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::Instant,
};

mod publication;
use publication::{Preview, Publication, TextEnd};

const WITHHELD: &str = "OpenAI response withheld";
const INCONSISTENT_TEXT: &str = "Inconsistent OpenAI text";
const INCONSISTENT_CALL: &str = "Inconsistent OpenAI tool call";
const INVALID_CALL: &str = "Invalid OpenAI tool call";
const INCOMPLETE_CALL: &str = "Incomplete OpenAI tool call";

fn withheld(_: Leaked) -> String {
    WITHHELD.into()
}

fn item_id(item: &Value) -> Option<&str> {
    item["id"].as_str().filter(|s| !s.is_empty())
}

fn joined_call_id(call: &str, item: Option<&str>) -> String {
    match item {
        Some(item) => format!("{call}|{item}"),
        None => call.to_owned(),
    }
}

#[derive(Default)]
struct CallEvidence {
    id: Option<String>,
    name: Option<String>,
    arguments_done: Option<String>,
}

struct Slot {
    kind: Kind,
    id: Option<String>,
    added: bool,
    deltas: String,
    text: Option<TextSlot>,
    done: Option<Value>,
    block: Option<Value>,
    ended: bool,
    call: CallEvidence,
}

impl Slot {
    fn new(kind: Kind) -> Self {
        Self {
            kind,
            id: None,
            added: false,
            deltas: String::new(),
            text: (kind == Kind::Text).then(TextSlot::default),
            done: None,
            block: None,
            ended: false,
            call: CallEvidence::default(),
        }
    }

    fn observe(&mut self, item: &Value) -> Result<(), String> {
        if self.kind == Kind::Call {
            agree(&mut self.id, item.get("id"))?;
            for (recorded, field) in [
                (&mut self.call.id, "call_id"),
                (&mut self.call.name, "name"),
            ] {
                if let Some(value) = item.get(field) {
                    required_identity(item, field)?;
                    agree(recorded, Some(value))?;
                }
            }
        } else {
            if let Some(id) = item_id(item) {
                if self.id.as_deref().is_some_and(|earlier| earlier != id) {
                    return Err("Inconsistent OpenAI item".into());
                }
                self.id = Some(id.to_owned());
            }
        }
        Ok(())
    }

    fn item_id(&self) -> Option<&str> {
        match &self.text {
            Some(text) => text.context.id.as_deref(),
            None => self.id.as_deref(),
        }
    }

    fn start(&self, at: u64, raw: &str) -> Preview {
        let item = self.item_id();
        let id = match self.call.id.as_deref() {
            Some(call) => joined_call_id(call, item),
            None => item.unwrap_or("").to_owned(),
        };
        Preview::Start {
            at,
            kind: self.kind,
            id,
            name: self.call.name.clone().unwrap_or_default(),
            arguments: raw.to_owned(),
        }
    }
}

fn agree(recorded: &mut Option<String>, supplied: Option<&Value>) -> Result<(), String> {
    if let Some(value) = supplied {
        let value = value.as_str().ok_or(INVALID_CALL)?;
        if !value.is_empty() {
            if recorded.as_deref().is_some_and(|prior| prior != value) {
                return Err(INCONSISTENT_CALL.into());
            }
            *recorded = Some(value.to_owned());
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
struct TextContext {
    id: Option<String>,
    role: Option<String>,
    phase: Option<String>,
}

impl TextContext {
    fn read(item: &Value) -> Self {
        Self {
            id: item_id(item).map(str::to_owned),
            role: item["role"].as_str().map(str::to_owned),
            phase: item["phase"].as_str().map(str::to_owned),
        }
    }

    fn compatible(&self, other: &Self) -> bool {
        [
            (&self.id, &other.id),
            (&self.role, &other.role),
            (&self.phase, &other.phase),
        ]
        .iter()
        .all(|(left, right)| left.is_none() || right.is_none() || left == right)
    }

    fn merge(&mut self, other: &Self) -> Result<(), String> {
        if !self.compatible(other) {
            return Err(INCONSISTENT_TEXT.into());
        }
        for (field, value) in [
            (&mut self.id, &other.id),
            (&mut self.role, &other.role),
            (&mut self.phase, &other.phase),
        ] {
            if field.is_none() {
                field.clone_from(value);
            }
        }
        Ok(())
    }

    fn assistant(&self) -> bool {
        self.role.as_deref().is_none_or(|role| role == "assistant")
    }

    fn block(&self, text: &str) -> Value {
        let mut block = json!({"type":"text","text":text});
        if let Some(id) = self.id.as_deref().filter(|_| self.assistant()) {
            block["text_signature"] =
                json!(crate::signatures::sign_text(id, self.phase.as_deref()));
        }
        block
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum TextPart {
    Output,
    Refusal,
}

#[derive(Default, PartialEq, Eq, Hash)]
struct TextContent {
    text: String,
    // Byte lengths for consecutive runs of text or refusal in the rendering.
    runs: Vec<(TextPart, usize)>,
}

impl TextContent {
    fn read(item: &Value) -> Result<Self, String> {
        let parts = item["content"].as_array().ok_or("Invalid OpenAI content")?;
        let mut content = Self::default();
        for part in parts {
            let (kind, field) = match part["type"].as_str() {
                Some("output_text") => (TextPart::Output, "text"),
                Some("refusal") => (TextPart::Refusal, "refusal"),
                _ => return Err("Invalid OpenAI part".into()),
            };
            content.push(kind, part[field].as_str().ok_or("Invalid OpenAI text")?);
        }
        Ok(content)
    }

    fn push(&mut self, kind: TextPart, text: &str) {
        if text.is_empty() {
            return;
        }
        self.text.push_str(text);
        match self.runs.last_mut() {
            Some((last, bytes)) if *last == kind => *bytes += text.len(),
            _ => self.runs.push((kind, text.len())),
        }
    }

    fn with_fallback<'a>(&'a self, progress: &'a Self) -> &'a Self {
        if self.text.is_empty() { progress } else { self }
    }
}

struct TextItem {
    context: TextContext,
    content: TextContent,
}

impl TextItem {
    fn read(item: &Value) -> Result<Self, String> {
        Ok(Self {
            context: TextContext::read(item),
            content: TextContent::read(item)?,
        })
    }

    fn block(&self) -> Value {
        self.context.block(&self.content.text)
    }
}

#[derive(Default)]
enum TextCompletion {
    #[default]
    Pending,
    Checked(TextContent),
    Conflicted,
}

#[derive(Default)]
struct TextSlot {
    context: TextContext,
    streamed: TextContent,
    completion: TextCompletion,
}

impl TextSlot {
    fn delta(&mut self, part: TextPart, delta: &str) -> Result<(), String> {
        if !matches!(self.completion, TextCompletion::Pending) && !delta.is_empty() {
            return Err(INCONSISTENT_TEXT.into());
        }
        self.streamed.push(part, delta);
        Ok(())
    }

    fn complete(&mut self, projection: TextContent) {
        match &self.completion {
            TextCompletion::Pending => {
                if !self.streamed.text.is_empty()
                    && !projection.text.is_empty()
                    && projection != self.streamed
                {
                    // Keep collecting safe provisional progress. No end can
                    // publish for this conflicting slot, and seal rejects it.
                    self.completion = TextCompletion::Conflicted;
                    return;
                }
                self.completion = TextCompletion::Checked(projection);
            }
            TextCompletion::Checked(prior)
                if prior.with_fallback(&self.streamed)
                    != projection.with_fallback(&self.streamed) =>
            {
                self.completion = TextCompletion::Conflicted;
            }
            _ => (),
        }
    }

    fn echo_projection(&self) -> Option<&TextContent> {
        match &self.completion {
            TextCompletion::Checked(projection) => Some(projection),
            TextCompletion::Pending if !self.streamed.text.is_empty() => Some(&self.streamed),
            _ => None,
        }
    }

    fn supports_signed_echo(&self) -> bool {
        matches!(self.completion, TextCompletion::Pending) && self.context.assistant()
    }

    fn completed_text(&self) -> Option<&str> {
        match &self.completion {
            TextCompletion::Checked(projection) => {
                Some(&projection.with_fallback(&self.streamed).text)
            }
            _ => None,
        }
    }

    fn resolve(
        &self,
        terminal: Option<&TextItem>,
        published: Option<&Value>,
    ) -> Result<Option<Value>, String> {
        let mut context = self.context.clone();
        if let Some(item) = terminal {
            context.merge(&item.context)?;
        }
        match &self.completion {
            TextCompletion::Checked(projection) => {
                let content = projection.with_fallback(&self.streamed);
                if terminal.is_some_and(|item| {
                    item.content != *projection
                        && item.content.with_fallback(&self.streamed) != content
                }) {
                    return Err(INCONSISTENT_TEXT.into());
                }
                let block = published
                    .cloned()
                    .unwrap_or_else(|| context.block(&content.text));
                Ok(Some(block))
            }
            TextCompletion::Pending => {
                if let Some(item) = terminal {
                    if !self.streamed.text.is_empty() && item.content != self.streamed {
                        return Err(INCONSISTENT_TEXT.into());
                    }
                    Ok(Some(context.block(&item.content.text)))
                } else if self.streamed.text.is_empty() {
                    Ok(None)
                } else {
                    Err(INCONSISTENT_TEXT.into())
                }
            }
            TextCompletion::Conflicted => Err(INCONSISTENT_TEXT.into()),
        }
    }
}

/// Decode complete SSE records, never individual network chunks as UTF-8.
#[derive(Default)]
pub struct Stream {
    line: Vec<u8>,
    after_cr: bool,
    data: Vec<u8>,
    total: usize,
    pub(crate) measured: crate::stream::Measurements,
    pub events: Vec<&'static str>,
    phase: Phase,
    reasoning: bool,
    slots: BTreeMap<u64, Slot>,
    text_progress: bool,
    pending_call: bool,
    orphan_arguments: bool,
    publication: Publication,
    sse_idle: Option<SseIdle>,
}

#[derive(Default)]
enum Phase {
    #[default]
    Reading,
    Rejected(String),
    Terminal(Result<Value, String>),
}

struct SseIdle {
    timeout: Duration,
    last_alive: Instant,
    expired: bool,
}

// Unscoped text has no provider index and follows the scoped slots in Live.
const UNSCOPED: u64 = u64::MAX;

fn kind(item: &Value) -> Option<Kind> {
    match item["type"].as_str() {
        Some("message") => Some(Kind::Text),
        Some("reasoning") => Some(Kind::Thinking),
        Some("function_call") => Some(Kind::Call),
        _ => None,
    }
}

impl Stream {
    pub fn keeping(reasoning: bool) -> Self {
        Self {
            reasoning,
            ..Self::default()
        }
    }

    pub fn for_rpc(mut self) -> Self {
        self.publication = Publication::rpc();
        self
    }

    pub fn watch_sse_idle(&mut self, timeout: Duration) {
        self.sse_idle = Some(SseIdle {
            timeout,
            last_alive: Instant::now(),
            expired: false,
        });
    }

    pub fn received_terminal(&self) -> bool {
        matches!(self.phase, Phase::Terminal(_))
    }

    pub fn rejected_read_error(&self) -> Option<&str> {
        let Phase::Rejected(error) = &self.phase else {
            return None;
        };
        Some(if self.partial_suffix() {
            "Malformed OpenAI stream suffix"
        } else {
            error
        })
    }

    pub fn sse_idle_error(&self) -> Option<String> {
        let idle = self.sse_idle.as_ref().filter(|idle| idle.expired)?;
        Some(match &self.phase {
            Phase::Rejected(error) => error.clone(),
            _ => format!(
                "SSE stream received no data events or keep-alives for {} seconds",
                idle.timeout.as_secs()
            ),
        })
    }

    /// Decode and publish each complete update before reading the next.
    pub fn push(&mut self, bytes: &[u8], abort: &AtomicBool, live: &mut Live<'_>) -> bool {
        self.total = self.total.saturating_add(bytes.len());
        if self.total > 16 * 1024 * 1024 {
            return false;
        }
        for &byte in bytes {
            if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                continue;
            }
            if !matches!(byte, b'\r' | b'\n') {
                self.line.push(byte);
                continue;
            }
            self.after_cr = byte == b'\r';
            let line = &self.line;
            if !self.received_terminal()
                && let Some(idle) = &mut self.sse_idle
            {
                if !line.is_empty() {
                    idle.last_alive = Instant::now();
                } else if idle.last_alive.elapsed() > idle.timeout {
                    idle.expired = true;
                    return false;
                }
            }
            if let Some(value) = line.strip_prefix(b"data:") {
                self.data
                    .extend_from_slice(value.strip_prefix(b" ").unwrap_or(value));
                self.data.push(b'\n');
            } else if line.is_empty() && !self.data.is_empty() {
                if abort.load(Ordering::SeqCst) {
                    return false;
                }
                // Continue checking the delivered suffix without publishing it.
                // A prior rejection keeps its first diagnostic.
                match &self.phase {
                    Phase::Terminal(Ok(_)) => {
                        self.phase =
                            Phase::Terminal(Err("Unexpected OpenAI event after terminal".into()))
                    }
                    Phase::Terminal(Err(_)) | Phase::Rejected(_) => (),
                    Phase::Reading => {
                        let outcome = self.event(live).and_then(|update| {
                            let text_delta = match update.last() {
                                Some(Preview::TextDelta(_, delta)) => Some(!delta.is_empty()),
                                _ => None,
                            };
                            let outcome = self.publication.update(update, &self.slots, live);
                            if let Some(progress) = text_delta
                                && (outcome.is_ok() || live.cancelled())
                            {
                                self.events.push("text_delta");
                                self.text_progress |= progress;
                            }
                            outcome
                        });
                        if let Err(e) = outcome {
                            self.phase = Phase::Rejected(e);
                        }
                    }
                }
                self.data.clear();
            }
            self.line.clear();
        }
        true
    }
    fn item(
        &mut self,
        at: u64,
        item: &Value,
        done: bool,
        live: &Live<'_>,
        update: &mut Vec<Preview>,
    ) -> Result<(), String> {
        let Some(kind) = kind(item).filter(|kind| *kind != Kind::Thinking || self.reasoning) else {
            if self
                .slots
                .get(&at)
                .is_some_and(|slot| slot.kind == Kind::Call)
            {
                return Err(INCONSISTENT_CALL.into());
            }
            return Ok(());
        };
        let new = !self.slots.contains_key(&at);
        let slot = self.slots.entry(at).or_insert_with(|| Slot::new(kind));
        if slot.kind != kind
            || (kind == Kind::Call && (slot.done.is_some() || (!done && slot.added)))
        {
            return Err(if slot.kind == Kind::Call || kind == Kind::Call {
                INCONSISTENT_CALL
            } else {
                "Inconsistent OpenAI item"
            }
            .into());
        }
        if let Some(text) = &mut slot.text {
            live.check_value(item).map_err(withheld)?;
            text.context.merge(&TextContext::read(item))?;
            if done {
                text.complete(TextContent::read(item)?);
            }
            if new {
                update.push(Preview::Start {
                    at,
                    kind: Kind::Text,
                    id: text.context.id.clone().unwrap_or_default(),
                    name: String::new(),
                    arguments: String::new(),
                });
            }
            if done && !self.pending_call {
                update.push(Preview::TextEnd(at));
            }
            return Ok(());
        }
        slot.observe(item)?;
        let initial = if kind == Kind::Call && !done {
            if item["status"] != "in_progress" {
                check_status(item)?;
            }
            item.get("arguments")
                .map(|raw| raw.as_str().ok_or(INVALID_CALL))
                .transpose()?
                .unwrap_or("")
        } else {
            ""
        };
        if new {
            update.push(slot.start(at, initial));
        }
        if kind == Kind::Call {
            self.pending_call = true;
        }
        if !done {
            slot.added = true;
            slot.deltas.push_str(initial);
            return Ok(());
        }
        if slot.done.is_some() {
            return Ok(());
        }
        slot.done = Some(item.clone());
        if kind == Kind::Call {
            update.push(Preview::CallDone(at));
        }
        slot.block = match kind {
            Kind::Thinking => Some(thinking_block(item, &slot.deltas)),
            _ => None,
        };
        if !self.pending_call
            && let Some(block) = &slot.block
        {
            update.push(Preview::ThinkingEnd(at, block.clone()));
            slot.ended = true;
        }
        Ok(())
    }

    fn event(&mut self, live: &Live<'_>) -> Result<Vec<Preview>, String> {
        let mut update = Vec::new();
        let v: Value = serde_json::from_slice(&self.data).map_err(|_| "Invalid OpenAI event")?;
        let at = v["output_index"]
            .as_u64()
            .map(|index| {
                (index != UNSCOPED)
                    .then_some(index)
                    .ok_or("Invalid OpenAI output index")
            })
            .transpose()?;
        self.measured.record_responses(&v);
        match v["type"].as_str().ok_or("Invalid OpenAI event")? {
            "response.created" => {
                if let Some(id) = v["response"]["id"].as_str() {
                    update.push(Preview::ResponseId(id.to_owned()));
                }
            }
            event @ ("response.output_item.added" | "response.output_item.done") => {
                if let Some(at) = at {
                    self.item(
                        at,
                        &v["item"],
                        event == "response.output_item.done",
                        live,
                        &mut update,
                    )?;
                } else if kind(&v["item"]) == Some(Kind::Call) {
                    return Err(INCONSISTENT_CALL.into());
                }
            }
            event @ ("response.output_text.delta" | "response.refusal.delta") => {
                if !self.text_progress {
                    self.events.push("text_start");
                }
                let delta = v["delta"].as_str().ok_or("Invalid OpenAI delta")?;
                let at = at.unwrap_or(UNSCOPED);
                if at == UNSCOPED && delta.is_empty() {
                    self.events.push("text_delta");
                    return Ok(update);
                }
                let new = !self.slots.contains_key(&at);
                let slot = self
                    .slots
                    .entry(at)
                    .or_insert_with(|| Slot::new(Kind::Text));
                let text = slot.text.as_mut().ok_or(INCONSISTENT_TEXT)?;
                if at != UNSCOPED {
                    let id = v["item_id"].as_str().filter(|id| !id.is_empty());
                    text.context.merge(&TextContext {
                        id: id.map(str::to_owned),
                        ..TextContext::default()
                    })?;
                }
                let part = if event == "response.refusal.delta" {
                    TextPart::Refusal
                } else {
                    TextPart::Output
                };
                text.delta(part, delta)?;
                if new {
                    update.push(slot.start(at, ""));
                }
                update.push(Preview::TextDelta(at, delta.to_owned()));
            }
            event @ ("response.function_call_arguments.delta"
            | "response.function_call_arguments.done") => {
                let delta = event.ends_with(".delta");
                if delta {
                    self.events.push("toolcall_delta");
                }
                if let Some(at) = at {
                    let Some(slot) = self
                        .slots
                        .get_mut(&at)
                        .filter(|slot| slot.kind == Kind::Call)
                    else {
                        // Missing terminal framing still takes the usual
                        // truncation path. A terminal answer cannot confirm
                        // scoped argument evidence that never had a call.
                        self.orphan_arguments = true;
                        return Ok(update);
                    };
                    if slot.done.is_some() || slot.call.arguments_done.is_some() {
                        return Err(INCONSISTENT_CALL.into());
                    }
                    agree(&mut slot.id, v.get("item_id"))?;
                    if delta {
                        let value = v["delta"].as_str().ok_or(INVALID_CALL)?;
                        let start = slot.deltas.len();
                        slot.deltas.push_str(value);
                        update.push(Preview::ToolDelta(at, start..slot.deltas.len()));
                    } else {
                        let whole = v["arguments"].as_str().ok_or(INVALID_CALL)?;
                        slot.call.arguments_done = Some(whole.to_owned());
                        update.push(Preview::ArgumentsDone(at, slot.deltas.len()));
                    }
                }
            }
            event @ ("response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.reasoning_summary_part.done") => {
                let delta = if event.ends_with(".delta") {
                    self.events.push("thinking_delta");
                    v["delta"].as_str()
                } else {
                    Some("\n\n")
                };
                if let Some((at, slot)) = at
                    .and_then(|at| self.slots.get_mut(&at).map(|slot| (at, slot)))
                    .filter(|(_, slot)| slot.kind == Kind::Thinking)
                    && let Some(delta) = delta.filter(|s| !s.is_empty())
                {
                    slot.deltas.push_str(delta);
                    update.push(Preview::ThinkingDelta(at, delta.to_owned()));
                }
            }
            "response.completed" if v["response"]["status"] == "completed" => {
                self.phase = Phase::Terminal(Ok(v["response"].clone()))
            }
            "response.incomplete"
                if v["response"]["status"] == "incomplete"
                    && matches!(
                        v["response"]["incomplete_details"]["reason"].as_str(),
                        Some("max_output_tokens" | "max_tokens")
                    ) =>
            {
                self.phase = Phase::Terminal(Ok(v["response"].clone()))
            }
            "response.incomplete" => {
                self.phase = Phase::Terminal(Err("OpenAI response incomplete".into()))
            }
            "response.failed" | "response.completed" | "error" => {
                self.phase = Phase::Terminal(Err("OpenAI response failed".into()))
            }
            _ => (),
        }
        Ok(update)
    }

    fn partial_suffix(&self) -> bool {
        // A comment may straddle the last read. Its first byte identifies it
        // without a following delimiter, and it cannot change the terminal.
        let comment_after_terminal = self.received_terminal() && self.line.starts_with(b":");
        !self.data.is_empty() || (!self.line.is_empty() && !comment_after_terminal)
    }

    /// Expose counters only after the same validation as the legacy response.
    pub fn finish_measured(
        self,
        model: &str,
        bearer: &str,
        offered: bool,
        events: &mut Vec<&'static str>,
        live: &mut Live<'_>,
    ) -> Result<(Response, crate::stream::Measurements), String> {
        let measured = self.measured;
        self.finish(model, bearer, offered, events, live)
            .map(|answer| (answer, measured))
    }

    /// The returned message owns only checked blocks. Live ends still address
    /// the slots of the partial message at the time of publication.
    pub fn finish(
        self,
        model: &str,
        bearer: &str,
        offered: bool,
        events: &mut Vec<&'static str>,
        live: &mut Live<'_>,
    ) -> Result<Response, String> {
        if self.partial_suffix() {
            return Err("Malformed OpenAI stream suffix".into());
        }
        let r = match self.phase {
            Phase::Reading => return Err(crate::stream::truncated(Protocol::Responses).into()),
            Phase::Rejected(error) => return Err(error),
            Phase::Terminal(result) => result?,
        };
        if self.orphan_arguments {
            return Err(INCONSISTENT_CALL.into());
        }
        let output = match r.get("output") {
            Some(Value::Array(output)) => output.as_slice(),
            None => &[],
            _ => return Err("Invalid OpenAI output".into()),
        };
        if !offered
            && (self.pending_call || output.iter().any(|item| kind(item) == Some(Kind::Call)))
        {
            return Err("Unsupported OpenAI output".into());
        }
        let mut seal = Seal::new(&self.slots, output, self.reasoning, bearer)?;
        let mut content = Vec::new();
        let mut ends = BTreeMap::new();
        let mut guarded_ends = BTreeMap::new();
        let mut terminal_ends = Vec::new();
        // Terminal-only items go before the next match, after any unmatched
        // streamed slots in that gap. Their live slots are allocated later.
        let mut next = 0;
        for (&at, slot) in &self.slots {
            if at == UNSCOPED {
                continue;
            }
            let matched = seal.by_slot.get(&at).copied();
            if let Some(index) = matched {
                seal.fill_gap(&mut next, index, &mut content, &mut terminal_ends)?;
                next = next.max(index + 1);
            }
            let text_end = self.publication.text_end(at);
            if let Some(block) = seal.streamed(at, slot, matched, text_end)? {
                match text_end {
                    Some(TextEnd::Guarded) => {
                        guarded_ends.insert(at, block.clone());
                    }
                    Some(TextEnd::Published(_)) => (),
                    _ if !slot.ended => {
                        ends.insert(at, block.clone());
                    }
                    _ => (),
                }
                content.push(block);
            }
        }
        seal.fill_gap(&mut next, output.len(), &mut content, &mut terminal_ends)?;

        let text: String = content
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect();
        if text.contains(bearer) || r["id"].as_str().is_some_and(|id| id.contains(bearer)) {
            return Err(WITHHELD.into());
        }
        let called = content.iter().any(|block| block["type"] == "toolCall");
        if (called || seal.preview.is_some()) && r["status"] == "incomplete" {
            return Err(INCOMPLETE_CALL.into());
        }
        if let Some(preview) = seal.preview {
            return self.publication.close_incomplete(preview, live);
        }
        if text.is_empty() && !called && !content.iter().any(|block| block["type"] == "thinking") {
            return Err("OpenAI empty response".into());
        }
        let stop = if called {
            "toolUse"
        } else if r["status"] == "incomplete" {
            "length"
        } else {
            "stop"
        };
        let usage = usage(&r["usage"]);
        let message = serde_json::from_value(json!({
            "role":"assistant","content":content,"provider":"openai","api":"openai-responses",
            "model":model,"usage":usage,"response_id":r["id"].as_str().or_else(|| self.publication.response_id(live)),
            "stop_reason":stop
        })).map_err(|_| "Invalid OpenAI message")?;

        self.publication
            .finish(&self.slots, ends, guarded_ends, terminal_ends, live)?;
        if self.text_progress {
            events.push("text_end");
        }
        for _ in content_calls(&message) {
            events.extend(["toolcall_start", "toolcall_end"]);
        }
        events.push("done");
        Ok(Response {
            message,
            events: std::mem::take(events),
        })
    }
}

fn usage(u: &Value) -> Usage {
    let cached = u["input_tokens_details"]["cached_tokens"]
        .as_u64()
        .unwrap_or_default();
    let cache_write = u["input_tokens_details"]["cache_write_tokens"]
        .as_u64()
        .unwrap_or_default();
    Usage {
        cache_write,
        input: u["input_tokens"]
            .as_u64()
            .unwrap_or_default()
            .saturating_sub(cached)
            .saturating_sub(cache_write),
        cache_read: cached,
        output: u["output_tokens"].as_u64().unwrap_or_default(),
        reasoning: u["output_tokens_details"]["reasoning_tokens"]
            .as_u64()
            .unwrap_or_default(),
        total_tokens: u["total_tokens"].as_u64().unwrap_or_default(),
        ..Default::default()
    }
}

struct PreviewClose<'a> {
    at: u64,
    id: String,
    name: &'a str,
    raw: &'a str,
}

struct TerminalEnd {
    at: Option<u64>,
    kind: Kind,
    block: Value,
}

struct Seal<'a> {
    output: &'a [Value],
    unscoped: Option<&'a TextSlot>,
    by_slot: BTreeMap<u64, usize>,
    by_output: Vec<Option<u64>>,
    text: Vec<Option<TextItem>>,
    bearer: &'a str,
    preview: Option<PreviewClose<'a>>,
}

impl<'a> Seal<'a> {
    fn new(
        slots: &'a BTreeMap<u64, Slot>,
        output: &'a [Value],
        reasoning: bool,
        bearer: &'a str,
    ) -> Result<Self, String> {
        let mut item_ids = HashMap::new();
        let mut call_ids = HashMap::new();
        for (&at, slot) in slots {
            if let Some(id) = slot.item_id()
                && item_ids.insert(id, at).is_some()
            {
                return Err(INCONSISTENT_CALL.into());
            }
            if let Some(id) = slot.call.id.as_deref()
                && call_ids.insert(id, at).is_some()
            {
                return Err("Repeated OpenAI tool call".into());
            }
        }
        let mut seal = Self {
            output,
            unscoped: slots.get(&UNSCOPED).and_then(|slot| slot.text.as_ref()),
            by_slot: BTreeMap::new(),
            by_output: vec![None; output.len()],
            text: vec![],
            bearer,
            preview: None,
        };
        let mut terminal_calls = HashSet::new();
        let mut terminal_items = HashSet::new();
        let mut last_anchor = None;
        for (index, item) in output.iter().enumerate() {
            let kind = kind(item).ok_or("Unsupported OpenAI output")?;
            let text = (kind == Kind::Text)
                .then(|| TextItem::read(item))
                .transpose()?;
            let id = match &text {
                Some(text) => text.context.id.as_deref(),
                None => item_id(item),
            };
            if kind == Kind::Thinking && !reasoning {
                seal.text.push(None);
                continue;
            }
            if id.is_some_and(|id| !terminal_items.insert(id.to_owned())) {
                return Err(INCONSISTENT_CALL.into());
            }
            let by_item = id.and_then(|id| item_ids.get(id)).copied();
            let by_call = if kind == Kind::Call {
                let call_id = required_identity(item, "call_id")?;
                if !terminal_calls.insert(call_id) {
                    return Err("Repeated OpenAI tool call".into());
                }
                call_ids.get(call_id).copied()
            } else {
                None
            };
            if let (Some(a), Some(b)) = (by_item, by_call)
                && a != b
            {
                return Err(INCONSISTENT_CALL.into());
            }
            if let Some(at) = by_item.or(by_call) {
                if slots[&at].kind != kind || last_anchor.is_some_and(|last| at <= last) {
                    return Err(INCONSISTENT_CALL.into());
                }
                seal.claim(at, index);
                last_anchor = Some(at);
            }
            seal.text.push(text);
        }
        let mut text_occurrences = TextEchoes::default();
        let mut reasoning_occurrences: HashMap<Value, Vec<u64>> = HashMap::new();
        for (&at, slot) in slots {
            if at == UNSCOPED || slot.item_id().is_some() || seal.by_slot.contains_key(&at) {
                continue;
            }
            if let Some(text) = &slot.text {
                text_occurrences.record(at, text);
            } else if let Some(done) = &slot.done
                && let Some(projection) = reasoning_echo(done)
            {
                reasoning_occurrences
                    .entry(projection)
                    .or_default()
                    .push(at);
            }
        }
        // Look ahead to each stable anchor, then claim echoes in increasing
        // streamed order within the interval between anchors.
        let mut later = vec![None; output.len()];
        let mut upper = None;
        for (index, matched) in seal.by_output.iter().copied().enumerate().rev() {
            later[index] = upper;
            upper = matched.or(upper);
        }
        let mut lower = None;
        for (index, item) in output.iter().enumerate() {
            if let Some(at) = seal.by_output[index] {
                lower = Some(at);
                continue;
            }
            let upper = later[index];
            let matching = if let Some(text) = &seal.text[index] {
                text_occurrences.first(text, lower, upper)
            } else if item_id(item).is_none() {
                reasoning_echo(item)
                    .and_then(|projection| reasoning_occurrences.get(&projection))
                    .and_then(|indices| first_between(indices, lower, upper))
            } else {
                None
            };
            if let Some(at) = matching {
                seal.claim(at, index);
                lower = Some(at);
            }
        }
        if slots
            .iter()
            .any(|(at, slot)| slot.kind == Kind::Call && !seal.by_slot.contains_key(at))
        {
            return Err(INCONSISTENT_CALL.into());
        }
        if let Some(progress) = seal.unscoped {
            // Scoped claims have provider order and precedence. The loose
            // slot can close only against one remaining exact typed item.
            let mut matches = seal.text.iter().enumerate().filter(|(index, item)| {
                seal.by_output[*index].is_none()
                    && item
                        .as_ref()
                        .is_some_and(|item| item.content == progress.streamed)
            });
            let (index, _) = matches.next().ok_or(INCONSISTENT_TEXT)?;
            if matches.next().is_some() {
                return Err(INCONSISTENT_TEXT.into());
            }
            seal.claim(UNSCOPED, index);
        }
        Ok(seal)
    }

    fn claim(&mut self, at: u64, index: usize) {
        self.by_output[index] = Some(at);
        self.by_slot.insert(at, index);
    }

    fn fill_gap(
        &self,
        next: &mut usize,
        before: usize,
        content: &mut Vec<Value>,
        ends: &mut Vec<TerminalEnd>,
    ) -> Result<(), String> {
        for index in *next..before {
            let at = self.by_output[index];
            if at.is_some_and(|at| at != UNSCOPED) {
                continue;
            }
            let item = &self.output[index];
            let (kind, block) = match kind(item) {
                Some(Kind::Text) => {
                    let text = self.text[index].as_ref().ok_or(INCONSISTENT_TEXT)?;
                    let block = if at == Some(UNSCOPED) {
                        self.unscoped
                            .ok_or(INCONSISTENT_TEXT)?
                            .resolve(Some(text), None)?
                            .ok_or(INCONSISTENT_TEXT)?
                    } else {
                        text.block()
                    };
                    (Kind::Text, block)
                }
                Some(Kind::Call) => (Kind::Call, terminal_call(item, self.bearer)?),
                // The Python reference only publishes completed reasoning slots.
                Some(Kind::Thinking) => continue,
                None => return Err("Unsupported OpenAI output".into()),
            };
            self.check(&block, item)?;
            ends.push(TerminalEnd {
                at,
                kind,
                block: block.clone(),
            });
            content.push(block);
        }
        *next = (*next).max(before);
        Ok(())
    }

    fn streamed(
        &mut self,
        at: u64,
        slot: &Slot,
        matched: Option<usize>,
        text_end: Option<&TextEnd>,
    ) -> Result<Option<Value>, String> {
        let terminal = matched.map(|index| &self.output[index]);
        let block = match slot.kind {
            Kind::Call => {
                let item = terminal.ok_or(INCONSISTENT_CALL)?;
                match confirmed_call(at, slot, item, self.bearer)? {
                    Confirmed::Call(block) => Some(block),
                    Confirmed::Preview(preview) => {
                        if self.preview.replace(preview).is_some() {
                            return Err(INCOMPLETE_CALL.into());
                        }
                        None
                    }
                }
            }
            Kind::Text => slot.text.as_ref().ok_or(INCONSISTENT_TEXT)?.resolve(
                matched.and_then(|index| self.text[index].as_ref()),
                text_end.and_then(TextEnd::published),
            )?,
            Kind::Thinking => {
                if let (Some(done), Some(block)) = (&slot.done, &slot.block) {
                    let mut block = block.clone();
                    if let Some(item) = terminal
                        .filter(|item| item_id(done).is_some() && item_id(done) == item_id(item))
                        && !encrypted(done)
                        && encrypted(item)
                    {
                        let mut signed = done.clone();
                        signed["encrypted_content"] = item["encrypted_content"].clone();
                        if holds(&signed, self.bearer) || signed.to_string().contains(self.bearer) {
                            return Err(WITHHELD.into());
                        }
                        block["thinking_signature"] = json!(reasoning_signature(&signed, true));
                    }
                    Some(block)
                } else {
                    None
                }
            }
        };
        if let Some(block) = &block {
            if let Some(item) = slot.done.as_ref() {
                self.check(block, item)?;
            }
            if let Some(item) = terminal {
                self.check(block, item)?;
            }
        }
        Ok(block)
    }

    fn check(&self, block: &Value, item: &Value) -> Result<(), String> {
        if holds(block, self.bearer)
            || block.to_string().contains(self.bearer)
            || holds(item, self.bearer)
            || item.to_string().contains(self.bearer)
        {
            return Err(WITHHELD.into());
        }
        Ok(())
    }
}

/// Omissions are compatible with any value. Index each exact value and the
/// unrestricted lookup so repeated text cannot force repeated linear scans.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum ContextField<'a> {
    Any,
    Exact(Option<&'a str>),
}

impl<'a> ContextField<'a> {
    fn for_observation(value: Option<&'a str>) -> [Self; 2] {
        [Self::Any, Self::Exact(value)]
    }

    fn compatible_with(value: Option<&'a str>) -> impl Iterator<Item = Self> {
        match value {
            Some(value) => [Some(Self::Exact(Some(value))), Some(Self::Exact(None))],
            None => [Some(Self::Any), None],
        }
        .into_iter()
        .flatten()
    }
}

#[derive(PartialEq, Eq, Hash)]
struct TextEchoKey<'a> {
    projection: &'a TextContent,
    role: ContextField<'a>,
    phase: ContextField<'a>,
    signed: bool,
}

#[derive(Default)]
struct TextEchoes<'a> {
    by_key: HashMap<TextEchoKey<'a>, Vec<u64>>,
}

impl<'a> TextEchoes<'a> {
    fn record(&mut self, at: u64, text: &'a TextSlot) {
        let Some(projection) = text.echo_projection() else {
            return;
        };
        for role in ContextField::for_observation(text.context.role.as_deref()) {
            for phase in ContextField::for_observation(text.context.phase.as_deref()) {
                for signed in [false, true] {
                    if !signed || text.supports_signed_echo() {
                        self.by_key
                            .entry(TextEchoKey {
                                projection,
                                role,
                                phase,
                                signed,
                            })
                            .or_default()
                            .push(at);
                    }
                }
            }
        }
    }

    fn first(&self, item: &TextItem, lower: Option<u64>, upper: Option<u64>) -> Option<u64> {
        let signed = item.context.id.is_some();
        if signed && !item.context.assistant() {
            return None;
        }
        let role = if signed {
            Some("assistant")
        } else {
            item.context.role.as_deref()
        };
        let phase = item.context.phase.as_deref();
        ContextField::compatible_with(role)
            .flat_map(|role| ContextField::compatible_with(phase).map(move |phase| (role, phase)))
            .filter_map(|(role, phase)| {
                let indices = self.by_key.get(&TextEchoKey {
                    projection: &item.content,
                    role,
                    phase,
                    signed,
                })?;
                first_between(indices, lower, upper)
            })
            .min()
    }
}

fn first_between(indices: &[u64], lower: Option<u64>, upper: Option<u64>) -> Option<u64> {
    let start = indices.partition_point(|&at| lower.is_some_and(|lower| at <= lower));
    indices
        .get(start)
        .copied()
        .filter(|&at| upper.is_none_or(|upper| at < upper))
}

fn reasoning_echo(item: &Value) -> Option<Value> {
    if kind(item) != Some(Kind::Thinking) {
        return None;
    }
    let mut projection = item.clone();
    if let Some(fields) = projection.as_object_mut() {
        fields.shift_remove("encrypted_content");
    }
    Some(projection)
}

fn encrypted(item: &Value) -> bool {
    item["encrypted_content"]
        .as_str()
        .is_some_and(|value| !value.is_empty())
}

fn thinking_block(item: &Value, deltas: &str) -> Value {
    let whole = summary(item);
    let thinking = if whole.is_empty() { deltas } else { &whole };
    json!({"type":"thinking","thinking":thinking,"thinking_signature":reasoning_signature(item, false)})
}

// Python uses ordered, ASCII-escaped JSON and compacts it when backfilling.
fn reasoning_signature(item: &Value, compact: bool) -> String {
    fn write(value: &Value, out: &mut String, compact: bool) {
        let (comma, colon) = if compact { (",", ":") } else { (", ", ": ") };
        match value {
            Value::Object(fields) => {
                out.push('{');
                for (index, (key, value)) in fields.iter().enumerate() {
                    if index != 0 {
                        out.push_str(comma);
                    }
                    write(&json!(key), out, compact);
                    out.push_str(colon);
                    write(value, out, compact);
                }
                out.push('}');
            }
            Value::Array(items) => {
                out.push('[');
                for (index, value) in items.iter().enumerate() {
                    if index != 0 {
                        out.push_str(comma);
                    }
                    write(value, out, compact);
                }
                out.push(']');
            }
            Value::String(_) => {
                use std::fmt::Write as _;
                for c in value.to_string().chars() {
                    if c.is_ascii() && c != '\u{7f}' {
                        out.push(c);
                    } else {
                        for unit in c.encode_utf16(&mut [0; 2]) {
                            let _ = write!(out, "\\u{unit:04x}");
                        }
                    }
                }
            }
            Value::Number(n) if n.is_f64() => {
                use std::fmt::Write as _;
                let number = format!("{:?}", n.as_f64().expect("float"));
                if let Some((mantissa, exponent)) = number.split_once('e') {
                    let exponent: i32 = exponent.parse().expect("float exponent");
                    let _ = write!(out, "{mantissa}e{exponent:+03}");
                } else {
                    out.push_str(&number);
                }
            }
            _ => out.push_str(&value.to_string()),
        }
    }
    let mut signature = String::new();
    write(item, &mut signature, compact);
    signature
}

fn required_identity<'a>(item: &'a Value, field: &str) -> Result<&'a str, String> {
    item[field]
        .as_str()
        .filter(|value| !value.trim().is_empty() && !value.chars().any(char::is_control))
        .ok_or_else(|| INVALID_CALL.into())
}

struct FinalCall<'a> {
    call_id: &'a str,
    item_id: Option<&'a str>,
    name: &'a str,
    raw: &'a str,
}

impl<'a> FinalCall<'a> {
    fn read(item: &'a Value, bearer: &str) -> Result<Self, String> {
        check_status(item)?;
        let fields = Self {
            call_id: required_identity(item, "call_id")?,
            item_id: item_id(item),
            name: required_identity(item, "name")?,
            raw: item["arguments"].as_str().ok_or(INVALID_CALL)?,
        };
        if [
            fields.call_id,
            fields.item_id.unwrap_or(""),
            fields.name,
            fields.raw,
        ]
        .iter()
        .any(|field| field.contains(bearer))
        {
            return Err(WITHHELD.into());
        }
        if fields.call_id.contains('|')
            || item.get("id").is_some_and(|id| !id.is_string())
            || fields
                .item_id
                .is_some_and(|id| id.chars().any(char::is_control))
        {
            return Err(INVALID_CALL.into());
        }
        Ok(fields)
    }

    fn block(&self, id: String, arguments: Value) -> Value {
        json!({"type":"toolCall","id":id,"name":self.name,"arguments":arguments})
    }
}

fn check_status(item: &Value) -> Result<(), String> {
    if item
        .get("status")
        .is_some_and(|status| status != "completed")
    {
        return Err(INCOMPLETE_CALL.into());
    }
    Ok(())
}

enum Arguments {
    Object(Value),
    Truncated,
}

fn arguments(raw: &str, bearer: &str) -> Result<Arguments, String> {
    if raw.contains(bearer) {
        return Err(WITHHELD.into());
    }
    let parsed = if raw.is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(raw) {
            Ok(value) => value,
            Err(error) if error.is_eof() && raw.trim_start().starts_with('{') => {
                return Ok(Arguments::Truncated);
            }
            Err(_) => return Err(INCOMPLETE_CALL.into()),
        }
    };
    if !parsed.is_object() {
        return Err(INVALID_CALL.into());
    }
    if holds(&parsed, bearer) || parsed.to_string().contains(bearer) {
        return Err(WITHHELD.into());
    }
    Ok(Arguments::Object(parsed))
}

fn terminal_call(item: &Value, bearer: &str) -> Result<Value, String> {
    let call = FinalCall::read(item, bearer)?;
    let Arguments::Object(parsed) = arguments(call.raw, bearer)? else {
        return Err(INCOMPLETE_CALL.into());
    };
    Ok(call.block(joined_call_id(call.call_id, call.item_id), parsed))
}

enum Confirmed<'a> {
    Call(Value),
    Preview(PreviewClose<'a>),
}

fn confirmed_call<'a>(
    at: u64,
    slot: &Slot,
    item: &'a Value,
    bearer: &str,
) -> Result<Confirmed<'a>, String> {
    let call = FinalCall::read(item, bearer)?;
    if let Some(done) = &slot.done {
        check_status(done)?;
    }
    if slot.call.id.as_deref().is_some_and(|id| id != call.call_id)
        || slot
            .call
            .name
            .as_deref()
            .is_some_and(|name| name != call.name)
        || matches!((slot.id.as_deref(), call.item_id), (Some(a), Some(b)) if a != b)
    {
        return Err(INCONSISTENT_CALL.into());
    }
    let extra = call.item_id.or(slot.id.as_deref());
    let id = joined_call_id(call.call_id, extra);
    if extra.is_some_and(|id| id.chars().any(char::is_control)) {
        return Err(INVALID_CALL.into());
    }
    if id.contains(bearer) {
        return Err(WITHHELD.into());
    }
    let done_raw = slot
        .done
        .as_ref()
        .and_then(|done| done["arguments"].as_str());
    if slot
        .done
        .as_ref()
        .is_some_and(|done| done.get("arguments").is_some() && done_raw.is_none())
    {
        return Err(INVALID_CALL.into());
    }
    let arguments_done = slot.call.arguments_done.as_deref();
    let terminal = arguments(call.raw, bearer)?;
    let complete =
        [done_raw, arguments_done].map(|raw| raw.map(|raw| arguments(raw, bearer)).transpose());
    let [done, arguments_done_parsed] = complete;
    let (done, arguments_done_parsed) = (done?, arguments_done_parsed?);
    let Arguments::Object(terminal) = terminal else {
        // The original preview fixture supplies all three complete raw copies
        // with the same truncation and no contradictory scoped evidence.
        if slot.added
            && slot.call.id.as_deref() == Some(call.call_id)
            && slot.call.name.as_deref() == Some(call.name)
            && done_raw == Some(call.raw)
            && arguments_done == Some(call.raw)
            && slot.deltas == call.raw
        {
            return Ok(Confirmed::Preview(PreviewClose {
                at,
                id,
                name: call.name,
                raw: call.raw,
            }));
        }
        return Err(INCOMPLETE_CALL.into());
    };
    let mut kept = None;
    for copy in [done, arguments_done_parsed].into_iter().flatten() {
        match copy {
            Arguments::Object(value) if value == terminal => {
                if kept.is_none() {
                    kept = Some(value);
                }
            }
            _ => return Err(INCONSISTENT_CALL.into()),
        }
    }
    if !slot.deltas.is_empty() {
        let first_complete = arguments_done.or(done_raw);
        if !first_complete.unwrap_or(call.raw).starts_with(&slot.deltas)
            && !(first_complete.is_some()
                && matches!(arguments(&slot.deltas, bearer)?, Arguments::Object(value) if value == terminal))
        {
            return Err(INCONSISTENT_CALL.into());
        }
    }
    Ok(Confirmed::Call(call.block(id, kept.unwrap_or(terminal))))
}

fn content_calls(m: &Message) -> impl Iterator<Item = &Value> {
    m.fields
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "toolCall")
}
use live::holds;
/// The text of a reasoning item: its summary parts, a blank line between.
fn summary(item: &Value) -> String {
    let parts: Vec<&str> = item["summary"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|s| s["text"].as_str().filter(|s| !s.is_empty()))
        .collect();
    parts.join("\n\n")
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::StreamEvent;
    /// Push bytes, or finish, with a reader that only collects the text.
    fn with_live<T>(
        key: &str,
        abort: &AtomicBool,
        text: &mut dyn FnMut(&str),
        work: impl FnOnce(&mut Live<'_>) -> T,
    ) -> T {
        let mut nobody = |_: StreamEvent<'_>| {};
        let mut live = Live::new(
            key,
            abort,
            ("openai-responses", "openai", "model"),
            text,
            &mut nobody,
        );
        work(&mut live)
    }
    fn delta(s: &str) -> String {
        format!(
            "data: {}\n\n",
            json!({"type":"response.output_text.delta","delta":s})
        )
    }

    #[test]
    fn responses_idle_counts_comments_but_not_blank_lines() {
        let mut stream = Stream::default();
        let abort = AtomicBool::new(false);
        let mut output = String::new();
        let timeout = Duration::from_secs(60);
        stream.watch_sse_idle(timeout);
        with_live("dummy-test", &abort, &mut |s| output.push_str(s), |live| {
            assert!(stream.push(delta("first").as_bytes(), &abort, live));
            stream.sse_idle.as_mut().unwrap().last_alive =
                Instant::now() - timeout - Duration::from_secs(1);
            assert!(stream.push(b": keep-alive\r\n\r\n", &abort, live));
            stream.sse_idle.as_mut().unwrap().last_alive =
                Instant::now() - timeout - Duration::from_secs(1);
            assert!(!stream.push(b"\r\n", &abort, live));
        });
        assert_eq!(output, "first");
        assert_eq!(
            stream.sse_idle_error().as_deref(),
            Some("SSE stream received no data events or keep-alives for 60 seconds")
        );
    }

    #[test]
    fn responses_idle_handles_mixed_line_endings_across_reads() {
        let mut stream = Stream::default();
        let abort = AtomicBool::new(false);
        let mut output = String::new();
        let timeout = Duration::from_secs(60);
        stream.watch_sse_idle(timeout);
        with_live("dummy-test", &abort, &mut |s| output.push_str(s), |live| {
            assert!(stream.push(
                b"data: {\"type\":\"response.output_text.delta\",\r",
                &abort,
                live
            ));
            assert!(stream.push(b"\ndata: \"delta\":\"first\"}\r", &abort, live));
            assert!(stream.push(b"\r", &abort, live));
            stream.sse_idle.as_mut().unwrap().last_alive =
                Instant::now() - timeout - Duration::from_secs(1);
            assert!(stream.push(b": keep-alive\r", &abort, live));
            stream.sse_idle.as_mut().unwrap().last_alive =
                Instant::now() - timeout - Duration::from_secs(1);
            assert!(stream.push(b"\n", &abort, live));
            assert!(!stream.push(b"\r", &abort, live));
        });
        assert_eq!(output, "first");
        assert!(stream.sse_idle_error().is_some());
    }

    #[test]
    fn responses_terminal_checks_extra_events_without_an_sse_idle_cutoff() {
        let mut stream = Stream::default();
        let abort = AtomicBool::new(false);
        let timeout = Duration::from_secs(60);
        stream.watch_sse_idle(timeout);
        with_live("dummy-test", &abort, &mut |_| {}, |live| {
            assert!(stream.push(
                b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\r\r",
                &abort,
                live,
            ));
            stream.sse_idle.as_mut().unwrap().last_alive =
                Instant::now() - timeout - Duration::from_secs(1);
            assert!(stream.push(b"\rdata: {}\r\r", &abort, live));
            assert!(stream.received_terminal());
            assert!(stream.sse_idle_error().is_none());
            let failure = stream.finish("model", "dummy-test", false, &mut vec![], live);
            assert_eq!(
                failure.err().as_deref(),
                Some("Unexpected OpenAI event after terminal")
            );
        });
    }

    #[test]
    fn responses_terminal_accepts_a_split_crlf_and_an_observed_partial_comment() {
        let abort = AtomicBool::new(false);
        let mut stream = Stream::default();
        with_live("dummy-test", &abort, &mut |_| {}, |live| {
            let item = json!({"type":"message","id":"msg_terminal","role":"assistant",
                "status":"completed","content":[{"type":"output_text","text":"first"}]});
            let terminal = json!({"type":"response.completed","response":{"status":"completed",
                "output":[item]}});
            assert!(stream.push(format!("data: {terminal}\r").as_bytes(), &abort, live));
            assert!(!stream.received_terminal());
            stream.push(b"\n\r\n: partial comment", &abort, live);
            assert!(stream.received_terminal());
            let response = stream
                .finish("model", "dummy-test", false, &mut vec![], live)
                .unwrap();
            assert_eq!(response.message.fields["content"][0]["text"], "first");
        });
    }

    #[test]
    fn responses_terminal_rejects_conflicting_and_partial_suffixes_in_its_read() {
        let abort = AtomicBool::new(false);
        for (tail, diagnostic) in [
            (
                &b"data: {}\r\r"[..],
                "Unexpected OpenAI event after terminal",
            ),
            (&b"data: {"[..], "Malformed OpenAI stream suffix"),
            (&b"data: {}\n"[..], "Malformed OpenAI stream suffix"),
        ] {
            let mut stream = Stream::default();
            with_live("dummy-test", &abort, &mut |_| {}, |live| {
                stream.push(
                    b"data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[]}}\r",
                    &abort,
                    live,
                );
                let mut bytes = b"\n\r\n".to_vec();
                bytes.extend_from_slice(tail);
                stream.push(&bytes, &abort, live);
                let failure = stream.finish("model", "dummy-test", false, &mut vec![], live);
                assert_eq!(failure.err().as_deref(), Some(diagnostic));
            });
        }
    }

    /// `encode_text_signature` of the reference, byte for byte.
    #[test]
    fn a_text_signature_has_the_references_bytes() {
        use crate::signatures::sign_text;
        assert_eq!(
            sign_text("msg_1", Some("final_answer")),
            r#"{"v":1,"id":"msg_1","phase":"final_answer"}"#
        );
        assert_eq!(sign_text("msg_1", Some("other")), r#"{"v":1,"id":"msg_1"}"#);
        // json.dumps: quote, backslash and control characters escaped, and
        // anything outside ASCII as UTF-16 units.
        assert_eq!(
            sign_text("a\"\\\n\u{1}\u{7f}é😀", None),
            r#"{"v":1,"id":"a\"\\\n\u0001\u007f\u00e9\ud83d\ude00"}"#
        );
    }
    /// A credential may hold a backslash or a quote, which JSON text spells
    /// differently: every saved field is checked as the decoded string.
    #[test]
    fn a_credential_with_json_escapes_is_withheld_from_every_saved_field() {
        let marker = r#"sk\q"x"#;
        let answer = |output: Value, bearer: &str| {
            let mut stream = Stream::default();
            let frame = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":output}});
            let abort = AtomicBool::new(false);
            with_live(bearer, &abort, &mut |_| {}, |live| {
                stream.push(format!("data: {frame}\n\n").as_bytes(), &abort, live);
                stream.finish("model", bearer, true, &mut vec![], live)
            })
        };
        let call = |id: &str, item: &str, name: &str, arguments: Value| json!([{"type":"function_call","id":item,"call_id":id,"name":name,"arguments":arguments.to_string(),"status":"completed"}]);
        let message = |id: &str, text: &str| json!([{"type":"message","id":id,"content":[{"type":"output_text","text":text}]}]);
        let outputs = [
            message(marker, "ok"),
            message("msg_1", &format!("a {marker} b")),
            call(marker, "fc_1", "read", json!({})),
            call("call_1", marker, "read", json!({})),
            call("call_1", "fc_1", marker, json!({})),
            call("call_1", "fc_1", "read", json!({"path":marker})),
            call("call_1", "fc_1", "read", json!({"deep":[{marker:1}]})),
        ];
        for output in outputs {
            match answer(output.clone(), marker) {
                Err(e) => assert_eq!(e, "OpenAI response withheld", "{output}"),
                Ok(_) => panic!("kept: {output}"),
            }
            // The control: the same answer is kept for another credential.
            assert!(answer(output.clone(), "another-key").is_ok(), "{output}");
        }
    }
    /// The same rule for a reasoning item, which is saved only while the
    /// request asked for thinking: its summary and every nested string.
    #[test]
    fn a_credential_with_json_escapes_is_withheld_from_a_kept_reasoning_item() {
        let marker = r#"sk\q"x"#;
        let answer = |item: Value, bearer: &str| {
            let mut stream = Stream::keeping(true);
            let done = json!({"type":"response.output_item.done","output_index":0,"item":item});
            let message =
                json!({"type":"message","id":"m","content":[{"type":"output_text","text":"ok"}]});
            let last = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[item, message]}});
            let bytes = format!("data: {done}\n\ndata: {last}\n\n");
            let abort = AtomicBool::new(false);
            with_live(bearer, &abort, &mut |_| {}, |live| {
                stream.push(bytes.as_bytes(), &abort, live);
                stream.finish("model", bearer, true, &mut vec![], live)
            })
        };
        let items = [
            json!({"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":format!("a {marker} b")}]}),
            json!({"type":"reasoning","id":"rs","summary":[],"encrypted_content":marker}),
            json!({"type":"reasoning","id":"rs","summary":[],"extra":{"deep":[{marker:1}]}}),
        ];
        for item in items {
            match answer(item.clone(), marker) {
                Err(e) => assert_eq!(e, "OpenAI response withheld", "{item}"),
                Ok(_) => panic!("kept: {item}"),
            }
            let kept = answer(item.clone(), "another-key").unwrap();
            assert_eq!(
                kept.message.fields["content"][0]["type"], "thinking",
                "{item}"
            );
        }
    }
    #[test]
    fn cancellation_stops_inside_network_chunk() {
        let abort = AtomicBool::new(false);
        let mut stream = Stream::default();
        let mut n = 0;
        let bytes = delta("one") + &delta("two");
        let mut text = |_: &str| {
            n += 1;
            abort.store(true, Ordering::SeqCst);
        };
        with_live("another-key", &abort, &mut text, |live| {
            stream.push(bytes.as_bytes(), &abort, live)
        });
        assert_eq!(n, 1);
    }
}
