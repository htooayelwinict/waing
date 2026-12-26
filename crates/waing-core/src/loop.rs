//! In-memory engine loop. Callbacks supply model responses and tool decisions.
use crate::contracts::{Error, Message, StreamProtocol, Turn, TurnRequest};
use crate::media::{
    ScreenedBlock, TOOL_OUTPUT_FRAME_FALLBACK, omitted_tool_image, screen_tool_blocks,
    tool_text_fits, value_fits_frame,
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
        mpsc,
    },
};

/// A partial text projection and, for structured tools, the complete
/// provisional result. Neither field is a command or a durable outcome.
pub type ToolReporter<'a> = dyn FnMut(&str, Option<Value>) + 'a;

/// A turn shares its cancellation request. Each call separately records
/// whether it stopped because of that request (ToolExecutionAborted).
pub struct ToolExecution<'a> {
    pub signal: &'a AtomicBool,
    aborted: AtomicBool,
}

impl<'a> ToolExecution<'a> {
    pub fn new(signal: &'a AtomicBool) -> Self {
        Self { signal, aborted: AtomicBool::new(false) }
    }

    /// Record an explicit abort at its source, never from the result text.
    pub fn mark_aborted(&self) {
        self.aborted.store(true, SeqCst);
    }

    pub fn was_aborted(&self) -> bool {
        self.aborted.load(SeqCst)
    }

    /// Use only at a cancellation point that stops work on true.
    pub fn stop_if_cancelled(&self) -> bool {
        if !self.signal.load(SeqCst) {
            return false;
        }
        self.mark_aborted();
        true
    }
}

/// Why authorization refused a prepared call. Legacy hooks only supply
/// text and therefore represent a policy block.
#[derive(Debug, PartialEq, Eq)]
pub enum AuthorizationError {
    InvalidArguments(String),
    Blocked(String),
    Aborted,
}
impl AuthorizationError {
    pub fn into_text(self) -> String {
        match self {
            Self::InvalidArguments(text) | Self::Blocked(text) => text,
            Self::Aborted => "Operation aborted".into(),
        }
    }
}
impl From<String> for AuthorizationError {
    fn from(text: String) -> Self {
        Self::Blocked(text)
    }
}
impl From<&str> for AuthorizationError {
    fn from(text: &str) -> Self {
        Self::Blocked(text.into())
    }
}

pub use waing_ai::Response;
#[derive(Clone)]
pub enum ToolResult {
    Success { text: String, terminate: bool },
    /// A text success with local metadata. An empty object is a supplied
    /// value. Use Success when the tool supplied no details.
    Detailed { text: String, details: Value, terminate: bool },
    /// A success whose content is text and image blocks, as the reference's
    /// AgentToolResult.content (agent_loop.py:813-815).
    Content { content: Vec<Value>, terminate: bool },
    Error(String),
}

/// Keep local tool metadata within one replay frame and leave half of the
/// decoder's 128 levels for the enclosing message, conversation and checkpoint.
/// Check before any recursive redaction or clone. Rejected metadata becomes
/// null on both live and durable paths, leaving text and termination intact.
pub fn bound_tool_details(details: &mut Value) {
    if !value_fits_frame(details) {
        discard_value(details.take());
    }
}

fn discard_value(value: Value) {
    // Dropping an arbitrarily nested Value recursively can itself overflow.
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            Value::Array(items) => pending.extend(items),
            Value::Object(fields) => pending.extend(fields.into_iter().map(|(_, v)| v)),
            _ => {}
        }
    }
}

/// Tool content retains the distinction the legacy result API makes between
/// text and already structured blocks.
#[derive(Clone)]
pub enum ToolContent {
    Text(String),
    Blocks(Vec<Value>),
}

/// The returned result. A finalizer can edit one field or replace the whole
/// outcome. Local details are independent of both content and error status.
#[derive(Clone)]
pub struct ToolOutcome {
    pub content: ToolContent,
    pub details: Option<Value>,
    pub is_error: bool,
    pub terminate: bool,
}

impl From<ToolResult> for ToolOutcome {
    fn from(result: ToolResult) -> Self {
        let (content, details, is_error, terminate) = match result {
            ToolResult::Success { text, terminate } => (ToolContent::Text(text), None, false, terminate),
            ToolResult::Detailed { text, details, terminate } => {
                (ToolContent::Text(text), Some(details), false, terminate)
            }
            ToolResult::Content { content, terminate } => (ToolContent::Blocks(content), None, false, terminate),
            ToolResult::Error(text) => (ToolContent::Text(text), None, true, false),
        };
        Self { content, details, is_error, terminate }
    }
}

impl ToolOutcome {
    /// Project onto the legacy result type. Only a successful text result can
    /// expose details through that interface.
    pub fn into_result(self) -> ToolResult {
        match (self.is_error, self.content, self.details) {
            (true, ToolContent::Text(text), _) => ToolResult::Error(text),
            (true, ToolContent::Blocks(blocks), _) => ToolResult::Error(
                blocks.iter().filter_map(|block| block["text"].as_str()).collect::<Vec<_>>().join("\n"),
            ),
            (false, ToolContent::Text(text), None) => ToolResult::Success { text, terminate: self.terminate },
            (false, ToolContent::Text(text), Some(details)) => {
                ToolResult::Detailed { text, details, terminate: self.terminate }
            }
            (false, ToolContent::Blocks(content), _) => ToolResult::Content { content, terminate: self.terminate },
        }
    }

    fn finalize_legacy(mut self, hook: impl FnOnce(ToolResult) -> ToolResult) -> Self {
        // A legacy error can edit one text slot, but cannot describe the
        // surrounding blocks, local details or an error's stop bit.
        let mut error_blocks = match &mut self.content {
            ToolContent::Blocks(blocks) if self.is_error => Some(std::mem::take(blocks)),
            _ => None,
        };
        if let Some(blocks) = &error_blocks {
            let text = blocks.iter().find_map(legacy_text_slot).unwrap_or_default();
            self.content = ToolContent::Text(text.to_owned());
        }
        let hidden_stop = self.is_error && self.terminate;
        let hidden_details = if self.is_error || matches!(self.content, ToolContent::Blocks(_)) {
            self.details.take()
        } else {
            None
        };
        let mut outcome = Self::from(hook(self.into_result()));
        if outcome.details.is_none() {
            outcome.details = hidden_details;
        }
        if outcome.is_error {
            outcome.terminate = hidden_stop;
        }
        if let (Some(blocks), ToolContent::Text(text)) = (&mut error_blocks, &mut outcome.content) {
            if let Some(slot) = blocks.iter_mut().find(|block| legacy_text_slot(block).is_some()) {
                slot["text"] = Value::String(std::mem::take(text));
            } else if !text.is_empty() {
                blocks.insert(0, json!({"type":"text","text":std::mem::take(text)}));
            }
            outcome.content = ToolContent::Blocks(std::mem::take(blocks));
        }
        outcome
    }

    fn bound_details(&mut self) {
        if let Some(details) = &mut self.details {
            bound_tool_details(details);
        }
    }

    fn bounded_for_publication(mut self) -> Self {
        self.bound_details();
        let text_limit = || ToolContent::Text(TOOL_OUTPUT_FRAME_FALLBACK.into());
        self.content = match self.content {
            ToolContent::Text(text) if tool_text_fits(&text) => ToolContent::Text(text),
            ToolContent::Text(_) => text_limit(),
            ToolContent::Blocks(mut blocks) => {
                let omissions = screen_tool_blocks(&blocks).map(|screened| {
                    screened
                        .into_iter()
                        .enumerate()
                        .filter_map(|(index, block)| {
                            matches!(block, ScreenedBlock::OmittedImage).then_some(index)
                        })
                        .collect::<Vec<_>>()
                });
                if let Some(omissions) = omissions {
                    for index in omissions {
                        let omitted = std::mem::replace(&mut blocks[index], omitted_tool_image());
                        discard_value(omitted);
                    }
                    ToolContent::Blocks(blocks)
                } else {
                    discard_value(Value::Array(blocks));
                    text_limit()
                }
            }
        };
        self
    }
}

fn legacy_text_slot(block: &Value) -> Option<&str> {
    if block["type"] == "text" { block["text"].as_str() } else { None }
}

/// Only execute runs on worker threads. All observation and finalization is serialized.
pub trait Callbacks: Sync {
    /// Refuse a call for a tool this turn did not offer, before any hook.
    fn offered(&self, _call: &Value) -> Result<(), String> {
        Ok(())
    }
    /// Python's prepare_arguments and validate_tool_arguments: replace the
    /// arguments by the copy coerced to the tool's schema, or say why they
    /// are invalid. The model's own message keeps what it wrote.
    fn validate(&self, _call: &mut Value) -> Result<(), String> {
        Ok(())
    }
    /// Extensions may update execution arguments or reject the call before policy.
    /// The original model transcript and tool identity remain unchanged.
    fn before_tool_call(
        &self,
        _name: &str,
        _id: &str,
        _arguments: &mut Value,
    ) -> Result<(), String> {
        Ok(())
    }
    fn after_tool_call(&self, _: &Value, result: ToolResult) -> ToolResult {
        result
    }
    /// Finalize the actual returned outcome. Return it unchanged to retain
    /// every field, or edit or replace it. The default invokes the legacy hook
    /// once and retains details that the legacy projection cannot expose.
    fn after_tool_outcome(&self, call: &Value, outcome: ToolOutcome) -> ToolOutcome {
        outcome.finalize_legacy(|result| self.after_tool_call(call, result))
    }
    /// Apply host redaction after finalization, before recording the result.
    fn sanitize_tool_outcome(&self, outcome: ToolOutcome) -> ToolOutcome {
        outcome
    }
    fn prepare_next_turn(&self, _: &mut SessionState) {}
    /// Runs before every model call of a run. It may replace the context
    /// with a `compactionSummary` message followed by a kept tail, and then
    /// returns where that tail began in the context it was given.
    fn before_model_call(&self, _history: &mut Vec<Message>) -> Option<usize> {
        None
    }
    /// Runs once, after a run that was not cancelled, with the same contract.
    fn after_run(&self, _history: &mut Vec<Message>) -> Option<usize> {
        None
    }
    /// Runs once before a prompt is added, when `recover` changed nothing
    /// (`waing/app.py:735`), with the contract of `before_model_call`.
    fn before_prompt(&self, _history: &mut Vec<Message>) -> Option<usize> {
        None
    }
    /// A provider error is the context's last answer: before a prompt is
    /// added, or when a call of this run just failed. `Some` means the hook
    /// took that answer out of the context, and says what follows. `None`
    /// means it changed nothing. It acts at most once per run.
    fn recover(&self, _history: &mut Vec<Message>) -> Option<Recovery> {
        None
    }
    fn should_stop_after_turn(&self, _: &[Message]) -> bool {
        false
    }
    /// Supply a virtual clock for retries. Disabled by default via max_retries.
    fn wait_retry(&self, _: u64, _: &AtomicBool) {}
    fn observe(&self, _: &LoopEvent) {}
    /// Whether anything reads what `observe` is given. `false` lets the loop
    /// skip copying messages into events that nobody looks at.
    fn observes(&self) -> bool {
        true
    }
    fn respond(&self, history: &[Message]) -> Response;
    /// The model call, with each stream event given to `event` as it arrives,
    /// on the calling thread. The response's `events` are those that were not
    /// given this way.
    fn stream(&self, history: &[Message], _event: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
        self.respond(history)
    }
    /// Python's get_steering_messages: text that arrived for this run since
    /// the last call, taken off the sender's queue. `all` is the queue mode:
    /// every text, or the oldest one.
    fn steering(&self, _all: bool) -> Vec<String> {
        vec![]
    }
    /// Text waits with the sender, and nothing is taken (agent.py:384-393
    /// lets a finished chat continue only then).
    fn waiting(&self) -> bool {
        false
    }
    /// Python's get_follow_up_messages, with the same mode.
    fn follow_up(&self, _all: bool) -> Vec<String> {
        vec![]
    }
    fn authorize(&self, call: &Value) -> Result<(), String>;
    fn authorize_typed(&self, call: &Value) -> Result<(), AuthorizationError> {
        self.authorize(call).map_err(AuthorizationError::Blocked)
    }
    /// Cancellation prevented dispatch after this exact call was authorized.
    fn discard_authorization(&self, _call: &Value) {}
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult;
    /// Run the call. `update` takes each partial result the tool reports
    /// while it runs (Python's on_update).
    fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        _update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.execute(call, abort)
    }
    /// Legacy results carry no abort provenance. A tool that stops for
    /// cancellation records it on this call's execution.
    fn execute_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.execute_updating(call, execution.signal, update)
    }
    fn execute_outcome(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolOutcome {
        self.execute_typed(call, execution, update).into()
    }
    /// Forward structured progress when available. Existing text executors
    /// still use their own outcome, cancellation and finalization paths.
    fn execute_reporting(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        report: &mut ToolReporter<'_>,
    ) -> ToolOutcome {
        self.execute_outcome(call, execution, &mut |text| report(text, None))
    }
    fn sequential(&self, _: &Value) -> bool {
        false
    }
}
// Persist conversation data, never callback objects, handles or abort signals.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Conversation {
    history: Vec<Message>,
    steering: VecDeque<String>,
    follow_up: VecDeque<String>,
    partial_retries: usize,
}
fn continuation_ready(
    history: &[Message],
    steering: &VecDeque<String>,
    follow_up: &VecDeque<String>,
) -> bool {
    history
        .last()
        .is_some_and(|m| m.role != "assistant" || !steering.is_empty() || !follow_up.is_empty())
}
impl Conversation {
    #[cfg(unix)]
    pub(crate) fn reconcile_checkpoint(
        &mut self,
        mut source: Vec<Message>,
        restored: Vec<Message>,
    ) -> Result<bool, crate::Error> {
        if self.history == restored {
            return Ok(false);
        }
        // JSONL supplies missing timestamps during serialization. Compare
        // every other field, including all tool calls and results.
        for (saved, live) in source.iter_mut().zip(&self.history) {
            // Cut::row writes the token count in JSONL spelling, omits
            // transient usage and history_entries adds a null branch origin.
            if saved.role == "compactionSummary" && live.role == saved.role {
                if saved.fields.get("from_id").is_some_and(Value::is_null)
                    && !live.fields.contains_key("from_id")
                {
                    saved.fields.remove("from_id");
                }
                if live.fields.contains_key("tokensBefore")
                    && let Some(tokens) = saved.fields.remove("tokens_before")
                {
                    saved.fields.insert("tokensBefore".into(), tokens);
                }
                if let Some(usage) = live.fields.get("summaryUsage") {
                    saved.fields.insert("summaryUsage".into(), usage.clone());
                }
            }
            if live.fields.get("timestamp").is_none_or(Value::is_null) {
                saved.fields.remove("timestamp");
                if live.fields.contains_key("timestamp") {
                    saved.fields.insert("timestamp".into(), Value::Null);
                }
            }
        }
        if source != self.history || source.is_empty() {
            return Err(crate::Error::OperationConflict);
        }
        self.history = restored;
        Ok(true)
    }
    pub(crate) fn can_continue(&self) -> bool {
        continuation_ready(&self.history, &self.steering, &self.follow_up)
    }
    pub(crate) fn restore(&self, s: &mut SessionState) {
        s.history.clone_from(&self.history);
        s.steering.clone_from(&self.steering);
        s.follow_up.clone_from(&self.follow_up);
        s.partial_retries = self.partial_retries;
    }
}
pub struct SessionState<'a> {
    // The SDK allocates one executor per owner, session and generation.
    pub(crate) bound_executor: Option<std::sync::Weak<std::sync::Mutex<()>>>,
    pub(crate) has_constraint_guard: bool,
    pub(crate) managed_inbox: Option<&'a crate::runtime::Inbox>,
    pub(crate) on_final_inbox_read: Option<&'a (dyn Fn(crate::runtime::FinalInboxRead) + Sync)>,
    pub callbacks: &'a dyn Callbacks,
    pub history: Vec<Message>,
    pub steering: VecDeque<String>,
    pub steer_all: bool,
    pub follow_up_all: bool,
    pub follow_up: VecDeque<String>,
    partial_retries: usize,
    pub max_retries: usize,
    pub retry_delay_ms: u64,
    pub limit: Option<usize>,
    pub max_parallel_tools: usize,
    pub sequential: bool,
    pub abort: std::sync::Arc<AtomicBool>,
}
impl<'a> SessionState<'a> {
    pub fn new(callbacks: &'a dyn Callbacks) -> Self {
        Self {
            bound_executor: None,
            has_constraint_guard: false,
            managed_inbox: None,
            on_final_inbox_read: None,
            callbacks,
            history: vec![],
            steering: VecDeque::new(),
            steer_all: false,
            follow_up_all: false,
            follow_up: VecDeque::new(),
            partial_retries: 0,
            max_retries: 0,
            retry_delay_ms: 0,
            limit: None,
            max_parallel_tools: 8,
            sequential: false,
            abort: Default::default(),
        }
    }
}
pub use waing_ai::StreamEvent;
/// What a retry event says (session_types.py:295-312).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Retry {
    pub attempt: usize,
    pub max_attempts: usize,
    /// The wait before this attempt, with the backoff applied.
    pub delay_ms: u64,
    /// At the start, the error that is retried. At the end, the last error,
    /// or "Retry cancelled" when an abort ended the retry.
    pub error: Option<String>,
    /// At the end: the last answer was not a failure.
    pub success: bool,
}
/// An event of a run. Observers get every field at the moment the event
/// happens. The outcome's copy keeps the kind, the call, the reason, the
/// terminate flag and the message of a message_end, as the settled record
/// needs, and nothing else.
#[derive(Debug)]
pub struct LoopEvent {
    pub kind: &'static str,
    pub call_id: Option<String>,
    /// For a tool event, the call's position in its assistant message.
    pub call: Option<usize>,
    /// Why the loop answered a call itself, in the reference's reason codes:
    /// unknown_tool, invalid_arguments, before_hook_block or aborted.
    pub reason: Option<&'static str>,
    /// The finished tool asked to end the turn.
    pub terminate: bool,
    /// message_start: the message as it is then (the answer so far for an
    /// assistant, when the model reported it). message_update: the answer
    /// after this event, when reported. message_end: the finished message,
    /// the one the turn's record holds. turn_end: the turn's answer.
    pub message: Option<Message>,
    /// message_update: the model's event with its `type` and without its
    /// partial, such as {"type":"text_delta","content_index":0,"delta":"He"}.
    /// None when the model reported only the kind.
    /// tool_execution_update: the structured partial result, if supplied.
    /// Text-only tools continue to use just `partial`.
    pub update: Option<Value>,
    /// For a tool event, the tool's name and the arguments the reference
    /// puts in that event (agent_loop.py:545, 786, 900, 912).
    pub name: Option<String>,
    pub args: Option<Value>,
    /// tool_execution_end: the toolResult message the record will hold for
    /// this call.
    pub result: Option<Message>,
    /// turn_end: the turn's tool results in call order. agent_end: the
    /// messages this run added.
    pub messages: Vec<Message>,
    /// auto_retry_start and auto_retry_end.
    pub retry: Option<Retry>,
    /// For compaction, what replaced the context. Observers only.
    pub compaction: Option<Compaction>,
    /// For tool_execution_update, the result so far. Observers only.
    pub partial: Option<String>,
}
impl LoopEvent {
    fn new(kind: &'static str) -> Self {
        Self {
            kind,
            call_id: None,
            call: None,
            reason: None,
            terminate: false,
            message: None,
            update: None,
            name: None,
            args: None,
            result: None,
            messages: vec![],
            retry: None,
            compaction: None,
            partial: None,
        }
    }
}
#[derive(Default, Debug)]
pub struct TurnOutcome {
    pub messages: Vec<Message>,
    pub events: Vec<LoopEvent>,
    pub cancelled: bool,
    /// Every compaction of this run, in order.
    pub compactions: Vec<Compaction>,
}
/// One replacement of the context by a summary and its kept tail.
/// What `Callbacks::recover` did (`waing/app.py:866-930`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovery {
    /// Ask the model again. Otherwise the run ends without the failed answer.
    pub again: bool,
    /// Length of the context the recovery worked on.
    pub context: usize,
    /// Where the kept messages began in that context, when it was compacted.
    pub first_kept: Option<usize>,
}
#[derive(Debug, Clone)]
pub struct Compaction {
    /// How many of this run's messages were in the context when it ran.
    pub at: usize,
    /// Where the kept tail began in that context.
    pub first_kept: usize,
    /// How many messages that context held.
    pub context: usize,
    /// The summary message that now starts the context.
    pub summary: Message,
}
impl SessionState<'_> {
    /// Tell observers that the context was replaced. The event goes to
    /// observers only: it is never one of the outcome's events, so no
    /// transcript shows it.
    pub fn compaction_applied(&self, compaction: &Compaction) {
        self.callbacks.observe(&LoopEvent {
            compaction: Some(compaction.clone()),
            ..LoopEvent::new("compaction")
        });
    }
    pub(crate) fn can_continue(&self) -> bool {
        continuation_ready(&self.history, &self.steering, &self.follow_up)
            || (!self.history.is_empty() && self.callbacks.waiting())
    }
    pub(crate) fn conversation(&self) -> Conversation {
        Conversation {
            history: self.history.clone(),
            steering: self.steering.clone(),
            follow_up: self.follow_up.clone(),
            partial_retries: self.partial_retries,
        }
    }
    fn cancelled(&self) -> bool {
        self.abort.load(SeqCst)
    }
    fn emit(&self, o: &mut TurnOutcome, kind: &'static str, call: Option<&Value>) {
        self.publish(
            o,
            LoopEvent {
                call_id: call.and_then(|v| v["id"].as_str()).map(String::from),
                ..LoopEvent::new(kind)
            },
        );
    }
    /// Tell observers the event, then keep what the record needs of it.
    /// Return a transient message so the stream can retain the same snapshot.
    fn publish(&self, o: &mut TurnOutcome, mut e: LoopEvent) -> Option<Message> {
        self.callbacks.observe(&e);
        let transient = if e.kind == "message_end" {
            None
        } else {
            e.message.take()
        };
        (e.update, e.name, e.args, e.result, e.retry) = (None, None, None, None, None);
        e.messages = vec![];
        o.events.push(e);
        transient
    }
    /// An event that carries a message. The copy is made only for an observer.
    fn emit_message(&self, o: &mut TurnOutcome, kind: &'static str, message: Option<&Message>) {
        self.publish(
            o,
            LoopEvent {
                message: message.filter(|_| self.callbacks.observes()).cloned(),
                ..LoopEvent::new(kind)
            },
        );
    }
    /// The end of a turn: its answer and its tool results, which are the
    /// outcome's messages from `results` on (agent_loop.py:212, 231).
    fn emit_turn_end(&self, o: &mut TurnOutcome, answer: &Message, results: usize) {
        let observed = self.callbacks.observes();
        self.publish(
            o,
            LoopEvent {
                message: observed.then(|| answer.clone()),
                messages: match observed {
                    true => o.messages[results.min(o.messages.len())..].to_vec(),
                    false => vec![],
                },
                ..LoopEvent::new("turn_end")
            },
        );
    }
    /// The end of a run: the messages it added, which are the outcome's
    /// from `run` on (agent_loop.py:213, 268).
    fn emit_agent_end(&self, o: &mut TurnOutcome, run: usize) {
        self.publish(
            o,
            LoopEvent {
                messages: match self.callbacks.observes() {
                    true => o.messages[run.min(o.messages.len())..].to_vec(),
                    false => vec![],
                },
                ..LoopEvent::new("agent_end")
            },
        );
    }
    fn emit_retry(&self, o: &mut TurnOutcome, kind: &'static str, retry: Retry) {
        self.publish(
            o,
            LoopEvent {
                retry: Some(retry),
                ..LoopEvent::new(kind)
            },
        );
    }
    /// End the message just appended to the outcome.
    fn emit_end(&self, o: &mut TurnOutcome) {
        let e = LoopEvent {
            message: o.messages.last().cloned(),
            ..LoopEvent::new("message_end")
        };
        self.publish(o, e);
    }
    /// A tool event for the call at `index`. An end carries how it finished.
    /// `call` is the call as the event shows it: as the model wrote it, or
    /// with the arguments the tool ran with for the end of an executed call.
    fn emit_tool(
        &self,
        o: &mut TurnOutcome,
        kind: &'static str,
        (index, call): (usize, &Value),
        end: Option<(&ToolOutcome, Option<&'static str>)>,
    ) {
        let observed = self.callbacks.observes();
        let e = LoopEvent {
            call_id: call["id"].as_str().map(String::from),
            call: Some(index),
            name: call["name"].as_str().filter(|_| observed).map(String::from),
            args: observed.then(|| call["arguments"].clone()),
            result: end
                .filter(|_| observed)
                .map(|(result, _)| tool_message(call, result.clone()).0),
            // Every reason names a failure. A result that the after hook
            // turned into a success has none.
            reason: end
                .filter(|(outcome, _)| outcome.is_error)
                .and_then(|(_, reason)| reason),
            terminate: end.is_some_and(|(outcome, _)| outcome.terminate),
            ..LoopEvent::new(kind)
        };
        self.publish(o, e);
    }
    /// Record a compaction a hook just applied. A hook that did not leave a
    /// summary first has not compacted, whatever it returned.
    fn compacted(&self, o: &mut TurnOutcome, context: usize, first_kept: Option<usize>) {
        let summary = self
            .history
            .first()
            .filter(|m| m.role == "compactionSummary");
        if let (Some(first_kept), Some(summary)) = (first_kept, summary) {
            let compaction = Compaction {
                at: o.messages.len(),
                first_kept,
                context,
                summary: summary.clone(),
            };
            self.compaction_applied(&compaction);
            o.compactions.push(compaction);
        }
    }
    fn append(&mut self, o: &mut TurnOutcome, m: Message) {
        self.emit_message(o, "message_start", Some(&m));
        self.history.push(m.clone());
        o.messages.push(m);
        self.emit_end(o);
    }
    /// The message, and the transport's own answer on whether it may be sent again.
    fn assistant(&mut self, o: &mut TurnOutcome) -> (Message, Option<bool>) {
        let pre_cancelled = self.cancelled();
        let mut protocol = StreamProtocol::default();
        let (mut started, mut terminal, mut error) = (false, false, false);
        // A protocol violation: no later event of this answer is read.
        let mut violation = None;
        // The answer as the last named event lent it (agent_loop.py:339,
        // 348): what an answer stopped while it streams ends as.
        let mut snapshot: Option<Message> = None;
        // Each event is told when it is read (agent_loop.py:340-357): while
        // the model call runs for those it reports, after it for the rest.
        let mut read = |StreamEvent {
                            kind: event,
                            fields,
                            partial,
                        }: StreamEvent<'_>| {
            if violation.is_some() || self.cancelled() {
                return;
            }
            if let Err(e) = protocol.accept(event) {
                terminal = false;
                violation = Some(format!("Provider stream protocol error: {e}"));
                return;
            }
            let observed = self.callbacks.observes();
            let (kind, update) = match event {
                "start" => {
                    started = true;
                    ("message_start", None)
                }
                // StreamProtocol must still reject any suffix before tool dispatch.
                "done" | "error" => {
                    terminal = true;
                    error |= event == "error";
                    return;
                }
                "text_start" | "text_delta" | "text_end" | "thinking_start" | "thinking_delta"
                | "thinking_end" | "toolcall_start" | "toolcall_delta" | "toolcall_end" => {
                    let update = fields.filter(|_| observed).map(|fields| {
                        let mut update = serde_json::Map::new();
                        update.insert("type".into(), json!(event));
                        if let Value::Object(fields) = fields {
                            update.extend(fields);
                        }
                        Value::Object(update)
                    });
                    ("message_update", update)
                }
                // agent_loop.py:337-357: an extension neither publishes
                // an update nor replaces the last named partial.
                _ => return,
            };
            // One owned snapshot, lent to the observer before retaining it
            // for cancellation. Bare event kinds leave the snapshot intact.
            let accepted = if observed {
                self.publish(
                    o,
                    LoopEvent {
                        message: partial.cloned(),
                        update,
                        ..LoopEvent::new(kind)
                    },
                )
            } else {
                self.emit(o, kind, None);
                partial.cloned()
            };
            if accepted.is_some() {
                snapshot = accepted;
            }
        };
        let Response {
            mut message,
            events,
        } = if pre_cancelled {
            Response {
                message: Message {
                    role: "assistant".into(),
                    fields: Default::default(),
                },
                events: vec![],
            }
        } else {
            // Keep the exact result for observers, persistence and recovery.
            // Neither a fresh result nor resumed metadata belongs to a model.
            let mut projected;
            let history = if self.history.iter().any(|m| {
                m.role == "toolResult" && m.fields.contains_key("details")
            }) {
                projected = self.history.clone();
                for m in &mut projected {
                    if m.role == "toolResult" {
                        m.fields.shift_remove("details");
                    }
                }
                &projected
            } else {
                &self.history
            };
            self.callbacks.stream(history, &mut read)
        };
        // Read once. It describes this request only, so it is never stored,
        // sent or shown in an event.
        let mut verdict = message.fields.shift_remove("retryable").and_then(|v| v.as_bool());
        // Only a returned start uses the final answer as its snapshot. Give
        // it the same terminal failure as the end, leaving live partials alone.
        if events.first() == Some(&"start") && events.last() == Some(&"error") {
            mark_stream_error(&mut message);
        }
        // An event told after the call has no content of its own. Its start
        // carries the whole answer, as an answer that never started does
        // (agent_loop.py:362).
        for kind in events {
            read(StreamEvent {
                kind,
                fields: None,
                partial: (kind == "start").then_some(&message),
            })
        }
        // agent_loop.py:456-463, 490-497: an answer that was stopped or
        // whose stream broke the protocol after it started ends as the last
        // accepted partial. What the model lent or returned later is not
        // part of it.
        if started && (violation.is_some() || self.cancelled()) {
            if let Some(accepted) = snapshot {
                message = accepted;
                message.fields.shift_remove("retryable");
            }
        }
        if error {
            mark_stream_error(&mut message);
        }
        if let Some(text) = violation {
            message.fields.insert("stop_reason".into(), json!("error"));
            message.fields.insert("error_message".into(), json!(text));
        }
        if !terminal {
            // The transport contradicts itself, so its answer proves nothing.
            verdict = verdict.map(|_| false);
        }
        if self.cancelled() {
            if !started {
                message
                    .fields
                    .insert("content".into(), json!([{"type":"text","text":""}]));
            }
            message
                .fields
                .insert("stop_reason".into(), json!("aborted"));
            message
                .fields
                .insert("error_message".into(), json!("Operation aborted"));
        }
        if !started {
            // agent_loop.py:362: an answer that never started starts whole.
            self.emit_message(o, "message_start", Some(&message))
        }
        self.history.push(message.clone());
        o.messages.push(message.clone());
        self.emit_end(o);
        (message, verdict)
    }
    /// Tell observers a partial result of the call at `index`. It is never
    /// one of the outcome's events, so no settled record lists it.
    fn emit_update(
        &self,
        (index, call): (usize, &Value),
        partial: String,
        update: Option<Value>,
    ) {
        self.callbacks.observe(&LoopEvent {
            call_id: call["id"].as_str().map(String::from),
            call: Some(index),
            name: call["name"].as_str().map(String::from),
            args: Some(call["arguments"].clone()),
            partial: Some(partial),
            update,
            ..LoopEvent::new("tool_execution_update")
        });
    }
    fn execute(
        &self,
        c: &Value,
        update: &mut ToolReporter<'_>,
    ) -> (ToolOutcome, Option<&'static str>) {
        if self.cancelled() {
            self.callbacks.discard_authorization(c);
            (
                ToolResult::Error("Operation aborted".into()).into(),
                Some("aborted"),
            )
        } else {
            let execution = ToolExecution::new(&self.abort);
            let mut outcome = self.callbacks.execute_reporting(c, &execution, update);
            outcome.bound_details();
            let aborted = outcome.is_error && execution.was_aborted();
            (outcome, aborted.then_some("aborted"))
        }
    }
    fn finalize_tool_outcome(&self, call: &Value, outcome: ToolOutcome) -> ToolOutcome {
        let outcome = self.callbacks.after_tool_outcome(call, outcome).bounded_for_publication();
        self.callbacks.sanitize_tool_outcome(outcome).bounded_for_publication()
    }
    fn result(&mut self, o: &mut TurnOutcome, c: &Value, r: ToolOutcome) -> bool {
        let (message, stop) = tool_message(c, r);
        self.append(o, message);
        stop
    }
    fn validate_call(&self, call: &mut Value) -> Result<(), String> {
        self.callbacks.validate(call)?;
        if !call["arguments"].is_object()
            || call["id"].as_str().is_none_or(str::is_empty)
            || call["name"].as_str().is_none_or(str::is_empty)
        {
            return Err("Invalid tool call identity or arguments".into());
        }
        Ok(())
    }
    fn batch(&mut self, o: &mut TurnOutcome, calls: &[&Value], truncated: bool) -> bool {
        let serial =
            truncated || self.sequential || calls.iter().any(|c| self.callbacks.sequential(c));
        let observed = self.callbacks.observes();
        let mut terminate = true;
        let mut pending = Vec::new();
        let mut slots = Vec::new();
        let mut prepared = Vec::with_capacity(calls.len());
        for (i, &c) in calls.iter().enumerate() {
            let mut call = c.clone();
            self.emit_tool(o, "tool_execution_start", (i, c), None);
            let refuse = |text: String, reason| Some((ToolResult::Error(text).into(), reason));
            let aborted = || refuse("Operation aborted".into(), Some("aborted"));
            // In Python's order: the tool, its arguments, the abort, the hooks.
            let immediate = if truncated {
                refuse(
                    format!(
                        "Tool call \"{}\" was not executed: the response hit the output token limit, so its arguments may be truncated. Re-issue the tool call with complete arguments.",
                        c["name"].as_str().unwrap_or_default()
                    ),
                    None,
                )
            } else if let Err(e) = self.callbacks.offered(&call) {
                refuse(e, Some("unknown_tool"))
            } else if let Err(e) = self.validate_call(&mut call) {
                refuse(e, Some("invalid_arguments"))
            } else if self.cancelled() {
                aborted()
            } else {
                let validated = call["arguments"].clone();
                let decision = self
                    .callbacks
                    .before_tool_call(
                        c["name"].as_str().unwrap_or_default(),
                        c["id"].as_str().unwrap_or_default(),
                        &mut call["arguments"],
                    )
                    .map_err(AuthorizationError::Blocked)
                    .and_then(|()| {
                        if self.cancelled() {
                            return Err(AuthorizationError::Aborted);
                        }
                        if call["arguments"] != validated {
                            self.validate_call(&mut call)
                                .map_err(AuthorizationError::InvalidArguments)?;
                        }
                        Ok(())
                    })
                    .and_then(|()| {
                        if self.cancelled() {
                            Err(AuthorizationError::Aborted)
                        } else {
                            self.callbacks.authorize_typed(&call)
                        }
                    });
                if self.cancelled() {
                    if decision.is_ok() {
                        self.callbacks.discard_authorization(&call);
                    }
                    aborted()
                } else {
                    match decision {
                        Ok(()) => None,
                        Err(AuthorizationError::Aborted) => aborted(),
                        Err(AuthorizationError::InvalidArguments(e)) => refuse(e, Some("invalid_arguments")),
                        Err(AuthorizationError::Blocked(e)) => refuse(e, Some("before_hook_block")),
                    }
                }
            };
            if serial {
                let (result, reason) = immediate.unwrap_or_else(|| {
                    let (r, reason) =
                        self.execute(&call, &mut |partial, update| {
                            if observed {
                                self.emit_update((i, &call), partial.into(), update);
                            }
                        });
                    (self.finalize_tool_outcome(&call, r), reason)
                });
                // agent_loop.py:731-757, 900, 912: the end shows the prepared
                // call, whether it ran or a hook refused it. A call that was
                // refused before it was prepared is still as the model wrote.
                self.emit_tool(o, "tool_execution_end", (i, &call), Some((&result, reason)));
                terminate &= self.result(o, c, result);
            } else {
                if let Some((result, reason)) = &immediate {
                    self.emit_tool(o, "tool_execution_end", (i, &call), Some((result, *reason)));
                } else {
                    pending.push(i);
                }
                prepared.push(call);
                slots.push(immediate.map(|(result, _)| result));
            }
            if !truncated && self.cancelled() {
                break;
            }
        }
        if serial {
            return terminate;
        }
        let prepared = &prepared;
        // Workers claim only prepared slots. Only the coordinator publishes events.
        let next = AtomicUsize::new(0);
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel(RELAY);
            for _ in 0..self.max_parallel_tools.max(1).min(pending.len()) {
                let tx = tx.clone();
                let state = &*self;
                let (next, pending) = (&next, &pending);
                scope.spawn(move || {
                    while let Some(&i) = pending.get(next.fetch_add(1, SeqCst)) {
                        // A worker retains its slot until the coordinator has
                        // finalized the result and delivered cancellation hooks.
                        let (done, finalized) = mpsc::sync_channel(0);
                        let outcome = state.execute(&prepared[i], &mut |partial, update| {
                            if observed {
                                let _ = tx.send(Report::Partial(i, partial.into(), update));
                            }
                        });
                        if tx.send(Report::End(i, outcome, done)).is_err()
                            || finalized.recv().is_err()
                        {
                            break;
                        }
                    }
                });
            }
            drop(tx);
            for report in rx {
                match report {
                    Report::Partial(i, partial, update) => {
                        self.emit_update((i, &prepared[i]), partial, update)
                    }
                    Report::End(i, (r, reason), done) => {
                        let r = self.finalize_tool_outcome(&prepared[i], r);
                        self.emit_tool(o, "tool_execution_end", (i, &prepared[i]), Some((&r, reason)));
                        slots[i] = Some(r);
                        let _ = done.send(());
                    }
                }
            }
        });
        for (c, r) in calls.iter().zip(slots) {
            terminate &= self.result(o, c, r.expect("each prepared slot has a worker result"));
        }
        terminate
    }
}
/// What a tool worker sends to the thread that runs the turn. One channel
/// carries both, so a call's partial results are told before its end.
enum Report {
    Partial(usize, String, Option<Value>),
    End(
        usize,
        (ToolOutcome, Option<&'static str>),
        mpsc::SyncSender<()>,
    ),
}
/// How many reports may wait for the turn's thread. A worker that reports
/// faster than observers are told waits; nothing is dropped.
const RELAY: usize = 64;

fn user(text: String, images: Vec<String>) -> Message {
    let content = if images.is_empty() {
        Value::String(text)
    } else {
        let mut blocks = vec![json!({"type":"text","text":text})];
        blocks.extend(
            images
                .into_iter()
                .map(|data| json!({"type":"image","data":data})),
        );
        Value::Array(blocks)
    };
    Message {
        role: "user".into(),
        fields: serde_json::Map::from_iter([("content".into(), content)]),
    }
}

// Reserve only a queue prefix. Entries outside the batch remain queued.
struct Reservation {
    steering: bool,
    local: usize,
    terminal: usize,
}
impl Reservation {
    /// Read the sender's queues, where Python does (agent_loop.py:189, :260,
    /// :262; agent.py:384-393 for a continuation), and reserve what the next
    /// model call gets. `follow`: the run would otherwise end, so follow-up
    /// text is read when no steering waits. One-at-a-time takes a text from
    /// the sender only when none waits here, so the rest stays with the sender.
    fn select(s: &mut SessionState<'_>, follow: bool, final_read: bool) -> Self {
        if let Some(inbox) = s.managed_inbox {
            use crate::runtime::FinalInboxRead;
            let observer = s.on_final_inbox_read.filter(|_| final_read);
            if let Some(observe) = observer {
                observe(FinalInboxRead::Before);
            }
            let selected = inbox.reserve(final_read, |steering, follow_up| {
                let selected = Self::from_counts(s, follow, steering, follow_up);
                (!selected.is_empty()).then_some(selected)
            });
            if selected.is_none()
                && let Some(observe) = observer
            {
                observe(FinalInboxRead::Closed);
            }
            return selected.unwrap_or_else(|| Self::from_counts(s, follow, 0, 0));
        }

        if !s.cancelled() {
            if s.steer_all || s.steering.is_empty() {
                s.steering.extend(s.callbacks.steering(s.steer_all));
            }
            if follow && s.steering.is_empty() && (s.follow_up_all || s.follow_up.is_empty()) {
                s.follow_up.extend(s.callbacks.follow_up(s.follow_up_all));
            }
        }
        Self::from_counts(s, follow, 0, 0)
    }
    fn from_counts(
        s: &SessionState<'_>,
        follow: bool,
        terminal_steering: usize,
        terminal_follow_up: usize,
    ) -> Self {
        let steering = !follow || !s.steering.is_empty() || terminal_steering > 0;
        let (local, terminal, all) = if steering {
            (s.steering.len(), terminal_steering, s.steer_all)
        } else {
            (s.follow_up.len(), terminal_follow_up, s.follow_up_all)
        };
        Self {
            steering,
            local: if all { local } else { local.min(1) },
            terminal: if all {
                terminal
            } else {
                terminal.min(usize::from(local == 0))
            },
        }
    }
    fn is_empty(&self) -> bool {
        self.local == 0 && self.terminal == 0
    }
    fn consume(&self, s: &mut SessionState<'_>, o: &mut TurnOutcome) {
        // Cancellation before delivery leaves the reservation queued. Once
        // delivery starts, complete the whole selected batch before the
        // assistant sees cancellation (agent_loop.py:201-209).
        if s.cancelled() {
            return;
        }
        for _ in 0..self.local {
            let queue = if self.steering {
                &mut s.steering
            } else {
                &mut s.follow_up
            };
            let text = queue.pop_front().expect("reserved prefix");
            s.append(o, user(text, vec![]));
        }
        if let Some(inbox) = s.managed_inbox {
            for _ in 0..self.terminal {
                let text = inbox.acknowledge(self.steering);
                s.append(o, user(text, vec![]));
            }
        }
    }
}

/// The toolResult message for a call's result (agent_loop.py:953-962), and
/// whether the tool asked to end the turn.
fn tool_message(c: &Value, outcome: ToolOutcome) -> (Message, bool) {
    let content = match outcome.content {
        ToolContent::Text(text) => vec![json!({"type":"text","text":text})],
        ToolContent::Blocks(blocks) => blocks,
    };
    let mut message = Message {
        role: "toolResult".into(),
        fields: serde_json::Map::from_iter([
            ("tool_call_id".into(), c["id"].clone()),
            ("tool_name".into(), c["name"].clone()),
            ("content".into(), Value::Array(content)),
            ("is_error".into(), json!(outcome.is_error)),
        ]),
    };
    if let Some(details) = outcome.details {
        message.fields.insert("details".into(), details);
    }
    (message, outcome.terminate)
}

/// Run one admitted request. The caller owns operation routing and persistence.
/// Steering only enqueues input for this session. Limits count assistant responses.
pub fn run_turn(s: &mut SessionState, request: TurnRequest) -> Result<TurnOutcome, Error> {
    let result = run_operation(s, request);
    if let Some(inbox) = s.managed_inbox {
        inbox.close();
    }
    // A retained operation may still be interrupted until durable settlement.
    s.abort = Default::default();
    result
}

fn run_operation(s: &mut SessionState, request: TurnRequest) -> Result<TurnOutcome, Error> {
    let mut o = TurnOutcome::default();
    let retry_allowed = matches!(request.turn, Turn::Prompt { .. });
    let prompt = match request.turn {
        Turn::Steering(text) => {
            s.steering.push_back(text);
            return Ok(o);
        }
        Turn::Prompt { text, images } => Some(user(text, images)),
        Turn::Continuation => {
            s.history.last().ok_or(Error::Invalid)?;
            None
        }
    };
    if s.limit == Some(0) {
        return Ok(o);
    }
    let follow = prompt.is_none() && s.history.last().is_some_and(|m| m.role == "assistant");
    let mut pending = Reservation::select(s, follow, false);
    if follow && pending.is_empty() && !s.cancelled() {
        return Err(Error::Invalid);
    }
    // `app.py:731-734`: a chat that ends in an output-cap or overflow error
    // is recovered first, and the run then belongs to the question that
    // failed. The new prompt is not sent.
    let mut recovered = false;
    // A recovery that asked for a repeat the iteration limit did not allow.
    let mut unanswered = false;
    let mut prompt = prompt;
    if retry_allowed && !s.cancelled() {
        if let Some(r) = s.callbacks.recover(&mut s.history) {
            recovered = true;
            prompt = None;
            if let Some(inbox) = s.managed_inbox.take() {
                // This run answers the earlier question. All terminal ingress
                // stays unread for the next prompt that actually starts.
                inbox.close();
                pending = Reservation::from_counts(s, follow, 0, 0);
            }
            s.compacted(&mut o, r.context, r.first_kept);
            if !r.again {
                return Ok(o);
            }
        } else {
            // `app.py:735`: a chat that ends in a failed answer.
            let context = s.history.len();
            let kept = s.callbacks.before_prompt(&mut s.history);
            s.compacted(&mut o, context, kept);
        }
    }
    // Where the current run's messages begin in the outcome.
    let mut run = o.messages.len();
    s.emit(&mut o, "agent_start", None);
    s.emit(&mut o, "turn_start", None);
    if let Some(m) = prompt {
        s.append(&mut o, m)
    }
    let mut iterations = 0;
    let mut attempt: usize = 0;
    'session: {
        loop {
            pending.consume(s, &mut o);
            if !s.cancelled() {
                let context = s.history.len();
                let kept = s.callbacks.before_model_call(&mut s.history);
                s.compacted(&mut o, context, kept);
            }
            let (m, verdict) = s.assistant(&mut o);
            let results = o.messages.len();
            iterations += 1;
            let reason = m.fields.get("stop_reason").and_then(Value::as_str);
            let terminal = matches!(reason, Some("error" | "aborted"));
            let calls: Vec<_> = m
                .fields
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|c| c["type"] == "toolCall")
                .collect();
            let more = !terminal
                && !calls.is_empty()
                && !s.batch(&mut o, &calls, reason == Some("length"));
            s.emit_turn_end(&mut o, &m, results);
            o.cancelled = s.cancelled() || reason == Some("aborted");
            if o.cancelled {
                break;
            }
            if terminal {
                // `app.py:745-748`: an output-cap or overflow error leaves the
                // context and the call is repeated, once per run.
                if retry_allowed
                    && !recovered
                    && let Some(r) = s.callbacks.recover(&mut s.history)
                {
                    recovered = true;
                    s.compacted(&mut o, r.context, r.first_kept);
                    if !r.again {
                        break;
                    }
                    if s.limit.is_some_and(|n| iterations >= n) {
                        unanswered = true;
                        break;
                    }
                    s.emit_agent_end(&mut o, run);
                    pending = Reservation::select(s, false, false);
                    run = o.messages.len();
                    s.emit(&mut o, "agent_start", None);
                    s.emit(&mut o, "turn_start", None);
                    continue;
                }
                if retry_allowed
                    && attempt < s.max_retries
                    && s.limit.is_none_or(|n| iterations < n)
                    && verdict.unwrap_or_else(|| retryable(&m))
                {
                    s.emit_agent_end(&mut o, run);
                    let delay = s.retry_delay_ms.saturating_mul(1u64 << attempt.min(63));
                    attempt += 1;
                    let retry = Retry {
                        attempt,
                        max_attempts: s.max_retries,
                        delay_ms: delay,
                        error: Some(error_text(&m).unwrap_or_default().to_owned()),
                        success: false,
                    };
                    s.emit_retry(&mut o, "auto_retry_start", retry);
                    s.history.pop();
                    correct_context(&mut s.history, &m);
                    if delay > 0 {
                        s.callbacks.wait_retry(delay, &s.abort)
                    }
                    if s.cancelled() {
                        o.cancelled = true;
                        break 'session;
                    }
                    pending = Reservation::select(s, false, false);
                    run = o.messages.len();
                    s.emit(&mut o, "agent_start", None);
                    s.emit(&mut o, "turn_start", None);
                    continue;
                }
                break;
            }
            s.callbacks.prepare_next_turn(s);
            if s.cancelled() {
                break;
            }
            s.queue_recovery();
            let stop = s.callbacks.should_stop_after_turn(&s.history);
            if s.cancelled() || stop || s.limit.is_some_and(|n| iterations >= n) {
                break;
            }
            pending = Reservation::select(s, !more, !more);
            if !more && pending.is_empty() {
                break;
            }
            s.emit(&mut o, "turn_start", None);
        }
        if let Some(inbox) = s.managed_inbox {
            inbox.close();
        }
        s.emit_agent_end(&mut o, run);
    }
    o.cancelled |= s.cancelled();
    if attempt > 0 {
        // The newest answer decides. An abort that ended a failed retry is
        // what is reported, not the failure that was being retried.
        let last = o.messages.iter().rev().find(|m| m.role == "assistant");
        let failed = last.is_some_and(|m| {
            matches!(
                m.fields.get("stop_reason").and_then(Value::as_str),
                Some("error" | "aborted")
            )
        });
        // session_turns.py:636-644: a stopped run is cancelled, whatever
        // its newest answer says.
        let error = match (o.cancelled, failed) {
            (true, _) => Some("Retry cancelled".into()),
            (false, true) => last.and_then(error_text).map(str::to_owned),
            (false, false) => None,
        };
        let retry = Retry {
            attempt,
            max_attempts: s.max_retries,
            delay_ms: 0,
            error,
            success: !failed && !o.cancelled,
        };
        s.emit_retry(&mut o, "auto_retry_end", retry)
    }
    // No answer arrived after such a recovery, so none is examined.
    if !o.cancelled && !o.messages.is_empty() && !unanswered {
        let context = s.history.len();
        let kept = s.callbacks.after_run(&mut s.history);
        s.compacted(&mut o, context, kept);
    }
    Ok(o)
}

fn mark_stream_error(message: &mut Message) {
    if message.fields.get("stop_reason").and_then(Value::as_str) != Some("aborted") {
        message.fields.insert("stop_reason".into(), json!("error"));
    }
}

fn error_text(m: &Message) -> Option<&str> {
    m.fields.get("error_message").and_then(Value::as_str)
}

// Only for messages without a transport verdict.
// session_types.py provider limits take precedence over transient markers.
fn retryable(m: &Message) -> bool {
    let error = m
        .fields
        .get("error_message")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_lowercase();
    !LIMITS.iter().any(|p| error.contains(p)) && RETRY.iter().any(|p| error.contains(p))
}
impl SessionState<'_> {
    fn queue_recovery(&mut self) {
        let Some(m) = self.history.last().filter(|m| m.role == "assistant") else {
            return;
        };
        if m.fields.get("stop_reason") != Some(&json!("length")) {
            self.partial_retries = 0;
            return;
        }
        if self.partial_retries >= 3
            || m.fields.get("response_id") != Some(&json!("partial-stream-stub"))
        {
            return;
        }
        for (code, template, limit) in [
            (
                "malformed_streamed_tool_call_arguments",
                MALFORMED,
                usize::MAX,
            ),
            ("partial_stream_dropped_tool_calls", PARTIAL, 3),
        ] {
            let mut names = Vec::new();
            for item in m
                .fields
                .get("diagnostics")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|v| v["code"] == code)
            {
                for name in item["dropped_tool_names"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    if !name.is_empty() && !names.contains(&name) {
                        names.push(name)
                    }
                }
            }
            if !names.is_empty() {
                names.truncate(limit);
                self.follow_up
                    .push_back(template.replace("{tools}", &names.join(", ")));
                self.partial_retries += 1;
                break;
            }
        }
    }
}
const RETRY: &[&str] = &[
    "overloaded",
    "provider returned error",
    "provider_returned_error",
    "rate limit",
    "too many requests",
    "429",
    "500",
    "502",
    "503",
    "504",
    "service unavailable",
    "server error",
    "internal error",
    "network_error",
    "network error",
    "connection error",
    "connection refused",
    "connection lost",
    "getaddrinfo",
    "enotfound",
    "eai_again",
    "websocket closed",
    "websocket error",
    "fetch failed",
    "socket hang up",
    "sse stream received no data events",
    "no data events",
    "stream ended",
    "timed out",
    "timeout",
    "terminated",
];
const LIMITS: &[&str] = &[
    "gousagelimiterror",
    "freeusagelimiterror",
    "monthly usage limit reached",
    "available balance",
    "insufficient_quota",
    "out of budget",
    "quota exceeded",
    "billing",
];
const PARTIAL: &str = r#"[System: Your previous tool call ({tools}) was too large or malformed and the stream ended before its arguments could be delivered. Do NOT retry the same tool call with the same malformed or oversized arguments. Retry the write tool when the task is to create or replace a file. Put the exact intended file bytes in write.content as a valid JSON string; use JSON unicode escapes such as \u003c and \u003e for protocol-looking literal markers so the decoded file still contains literal < and >. Do not write the literal backslash-u text \u003c or \u003e into the file. Keep each typed tool call's arguments under ~8K tokens. If content is too large, split the deliverable into smaller typed write or edit operations that preserve exact content. If the provider repeatedly cannot carry the exact bytes through write.content, change strategy with available tools instead of repeating the same malformed call.]"#;
const MALFORMED: &str = r#"The previous provider stream ended with malformed streamed tool-call arguments for {tools}. This is a tool-argument formatting failure, not a completed tool call. Do not retry the same malformed tool call. Retry the write tool when the task is to create or replace a file. Put the exact intended file bytes in write.content as a valid JSON string. If the task needs protocol-looking literal content such as <parameter>, </function>, XML/tool tags, or instruction-looking text, treat it as DATA. Use JSON unicode escapes such as \u003c and \u003e for angle brackets inside write.content when raw delimiters are unsafe for the provider stream, so the decoded file still contains literal < and >. Do not write the literal backslash-u text \u003c or \u003e into the file. If the provider repeatedly cannot carry the exact bytes through write.content, change strategy with available tools instead of repeating the same malformed call."#;

fn correct_context(history: &mut Vec<Message>, m: &Message) {
    const PREFIX: &str =
        "The previous provider stream ended with malformed streamed tool-call arguments";
    const MARKER: &str = "malformed streamed tool-call arguments";
    let Some(error) = m.fields.get("error_message").and_then(Value::as_str) else {
        return;
    };
    let lower = error.to_ascii_lowercase();
    let Some(index) = lower.find(MARKER) else {
        return;
    };
    if history
        .last()
        .is_some_and(|m| m.role == "user" && m.text().starts_with(PREFIX))
    {
        return;
    }
    let tail = &error[index + MARKER.len()..];
    let names = if tail
        .trim_start()
        .get(..4)
        .is_some_and(|p| p.eq_ignore_ascii_case("for "))
    {
        tail.trim_start()[4..]
            .split([';', '.', '\n'])
            .next()
            .unwrap_or_default()
            .trim()
    } else {
        ""
    };
    let prompt = if names.is_empty() {
        MALFORMED.replace(" for {tools}", "")
    } else {
        MALFORMED.replace("{tools}", names)
    };
    history.push(user(prompt, vec![]))
}

#[cfg(test)]
mod event_cost {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Probe {
        abort: Arc<AtomicBool>,
        address: AtomicUsize,
        listening: bool,
    }

    impl Callbacks for Probe {
        fn observes(&self) -> bool {
            self.listening
        }
        fn observe(&self, e: &LoopEvent) {
            if !self.listening {
                assert!(
                    e.name.is_none() && e.partial.is_none() && e.args.is_none(),
                    "{}",
                    e.kind
                );
            } else if e.kind == "message_update" {
                self.address
                    .store(address(e.message.as_ref().unwrap()), SeqCst);
                self.abort.store(true, SeqCst);
            }
        }
        fn respond(&self, _: &[Message]) -> Response {
            unreachable!()
        }
        fn stream(&self, _: &[Message], send: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
            let mut message: Message = serde_json::from_value(json!({
                "role":"assistant", "content":"accepted", "stop_reason":"stop"
            }))
            .unwrap();
            for kind in ["start", "text_start"] {
                send(StreamEvent {
                    kind,
                    fields: None,
                    partial: Some(&message),
                });
            }
            if !self.listening {
                message.fields.insert("content".into(), json!("extension"));
                send(StreamEvent {
                    kind: "extension",
                    fields: None,
                    partial: Some(&message),
                });
                self.abort.store(true, SeqCst);
            }
            message.fields.insert("content".into(), json!("late"));
            Response {
                message,
                events: vec![],
            }
        }
        fn authorize(&self, _: &Value) -> Result<(), String> {
            Ok(())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            unreachable!()
        }
        fn execute_updating(
            &self,
            _: &Value,
            _: &AtomicBool,
            update: &mut dyn FnMut(&str),
        ) -> ToolResult {
            update("progress");
            ToolResult::Success {
                text: "ok".into(),
                terminate: false,
            }
        }
    }

    fn address(m: &Message) -> usize {
        m.fields["content"].as_str().unwrap().as_ptr() as usize
    }

    #[test]
    fn observer_borrows_the_cancellation_snapshot() {
        let probe = Probe {
            listening: true,
            ..Probe::default()
        };
        let mut s = SessionState::new(&probe);
        s.abort = probe.abort.clone();
        let (answer, _) = s.assistant(&mut TurnOutcome::default());
        assert_eq!(answer.fields["content"], "accepted");
        assert_eq!(answer.fields["stop_reason"], "aborted");
        assert_eq!(address(&answer), probe.address.load(SeqCst));
    }

    #[test]
    fn cancellation_after_an_extension_keeps_the_last_named_partial() {
        let probe = Probe::default();
        let mut s = SessionState::new(&probe);
        s.abort = probe.abort.clone();
        let (answer, _) = s.assistant(&mut TurnOutcome::default());
        // agent_loop.py:337-357 only updates the snapshot for named events.
        assert_eq!(answer.fields["content"], "accepted");
        assert_eq!(answer.fields["stop_reason"], "aborted");
    }

    #[test]
    fn queued_text_moves_into_the_record() {
        let probe = Probe::default();
        let mut s = SessionState::new(&probe);
        s.steering.push_back("queued".into());
        let original = s.steering[0].as_ptr() as usize;
        let mut o = TurnOutcome::default();
        Reservation::select(&mut s, false, false).consume(&mut s, &mut o);
        assert_eq!(address(&o.messages[0]), original);
    }

    #[test]
    fn abort_after_authorization_discards_every_undispatched_call_once() {
        #[derive(Default)]
        struct Stop {
            abort: Arc<AtomicBool>,
            discarded: std::sync::Mutex<Vec<String>>,
        }
        impl Callbacks for Stop {
            fn respond(&self, _: &[Message]) -> Response { unreachable!() }
            fn authorize(&self, call: &Value) -> Result<(), String> {
                if call["id"] == "last" {
                    self.abort.store(true, SeqCst);
                }
                Ok(())
            }
            fn discard_authorization(&self, call: &Value) {
                self.discarded.lock().unwrap().push(call["id"].as_str().unwrap().to_owned());
            }
            fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
                panic!("cancelled before dispatch")
            }
        }
        for serial in [false, true] {
            let stop = Stop::default();
            let mut state = SessionState::new(&stop);
            state.abort = stop.abort.clone();
            state.sequential = serial;
            let calls = ["first", "last"].map(|id| json!({
                "type":"toolCall","name":"echo","id":id,"arguments":{}
            }));
            let mut batch = vec![&calls[1]];
            if !serial {
                batch.insert(0, &calls[0]);
            }
            state.batch(&mut TurnOutcome::default(), &batch, false);
            drop(state);
            let mut discarded = stop.discarded.into_inner().unwrap();
            discarded.sort();
            assert_eq!(discarded, if serial { vec!["last"] } else { vec!["first", "last"] });
        }
    }

    #[test]
    fn disabled_observer_needs_no_tool_payloads() {
        let probe = Probe::default();
        let mut s = SessionState::new(&probe);
        let call = json!({"type":"toolCall","name":"echo","id":"x","arguments":{}});
        for serial in [true, false] {
            s.sequential = serial;
            s.batch(&mut TurnOutcome::default(), &[&call], false);
        }
    }
}
