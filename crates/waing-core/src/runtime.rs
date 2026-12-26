//! Execute only from a durable admission. An interrupted effect is never retried.
pub use crate::constraints;
pub use waing_ai::stream::Measurements;
use crate::constraints::{Boundary, Guard};
use crate::{contracts::*, r#loop::*};
use serde_json::{Value, json};
use std::sync::{
    TryLockError,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

pub fn execute(
    handle: &Handle,
    epoch: u64,
    request: TurnRequest,
    context: Option<Value>,
    callbacks: &dyn Callbacks,
) -> Result<Receipt, Error> {
    execute_with_state(
        handle,
        epoch,
        request,
        context,
        &mut SessionState::new(callbacks),
    )
}
pub fn execute_with_state(
    handle: &Handle,
    epoch: u64,
    request: TurnRequest,
    context: Option<Value>,
    state: &mut SessionState<'_>,
) -> Result<Receipt, Error> {
    execute_notifying(handle, epoch, request, context, state, |_| {})
}
/// Signal durable ownership before waiting for a provider, retaining the executor guard.
pub fn execute_notifying(
    handle: &Handle,
    epoch: u64,
    request: TurnRequest,
    context: Option<Value>,
    state: &mut SessionState<'_>,
    started: impl FnOnce(&Receipt),
) -> Result<Receipt, Error> {
    execute_notifying_with_result(handle, epoch, request, context, state, started, false)
}

fn execute_notifying_with_result(
    handle: &Handle,
    epoch: u64,
    request: TurnRequest,
    context: Option<Value>,
    state: &mut SessionState<'_>,
    started: impl FnOnce(&Receipt),
    suppress_error_result: bool,
) -> Result<Receipt, Error> {
    let executor = handle.executor()?;
    let _guard = match executor.try_lock() {
        Ok(guard) => guard,
        // The lock holds no data, so an earlier panic cannot have damaged it.
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return Err(Error::Unavailable),
    };
    let lifetime = std::sync::Arc::new(());
    let receipt = handle.admit(request.clone(), context, Some((epoch, state, &lifetime)))?;
    #[cfg(test)]
    cut("accepted", 0);
    let id = &receipt.operation;
    if !handle.begin(epoch, id, state.abort.clone())? {
        return Ok(receipt);
    }
    #[cfg(test)]
    cut("running", 0);
    let claim = Claim { handle, epoch, id };
    started(&receipt);
    let outcome = match run_turn(state, request) {
        Ok(done) => done,
        Err(e) => {
            std::mem::forget(claim);
            handle.observe(epoch, id, Observation::Uncertain)?;
            return Err(e);
        }
    };
    let value = outcome
        .messages
        .last()
        .filter(|message| {
            !suppress_error_result
                || message.fields.get("stop_reason").and_then(Value::as_str) != Some("error")
        })
        .map(Message::text)
        .unwrap_or_default();
    // Tool events name their call by position. Ends say how the call finished.
    let tools: Vec<_> = outcome
        .events
        .iter()
        .map(|e| match (e.call, e.kind) {
            (Some(call), "tool_execution_end") => {
                json!({"call":call,"reason":e.reason,"terminate":e.terminate})
            }
            (Some(call), _) => json!({"call":call}),
            (None, _) => Value::Null,
        })
        .collect();
    let mut trace = json!({"transcript":outcome.messages,"events":outcome.events.iter().map(|e|e.kind).collect::<Vec<_>>(),
        "tools":tools,"cancelled":outcome.cancelled,"result":value});
    // Where this run replaced its context, so the chat file can repeat it.
    if !outcome.compactions.is_empty() {
        trace["compactions"] = outcome
            .compactions
            .iter()
            .map(|c| json!({"at":c.at,"firstKept":c.first_kept,"context":c.context,"summary":c.summary}))
            .collect();
    }
    // The transcript is the turn, exactly (WP-R1). Provider transport masking
    // applies before content reaches the transcript.
    std::mem::forget(claim);
    handle.settle(epoch, id, trace.to_string(), state)?;
    Ok(receipt)
}
/// Dropped only by a panic. The request may have been sent, so it is never repeated.
struct Claim<'a> {
    handle: &'a Handle,
    epoch: u64,
    id: &'a OperationId,
}
impl Drop for Claim<'_> {
    fn drop(&mut self) {
        let _ = self
            .handle
            .observe(self.epoch, self.id, Observation::Uncertain);
    }
}

/// Explicit offline fixture. It has no provider credentials or external tools.
#[derive(Default, Clone)]
pub struct Offline {
    calls: std::sync::Arc<AtomicUsize>,
    mid_cancel: bool,
    cancel_target: Option<(Handle, u64, OperationId)>,
    deny: bool,
    cancelled: bool,
}
impl Offline {
    pub fn scenario(name: &str) -> Result<Self, Error> {
        if !matches!(name, "allow" | "deny" | "cancel" | "mid_cancel") {
            return Err(Error::Invalid);
        }
        Ok(Self {
            deny: name == "deny",
            mid_cancel: name == "mid_cancel",
            cancelled: name == "cancel",
            ..Self::default()
        })
    }
    pub fn run(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
    ) -> Result<Receipt, Error> {
        let mut turn = self.clone();
        if self.mid_cancel {
            turn.cancel_target = Some((handle.clone(), epoch, request.operation.clone()));
        }
        let mut state = SessionState::new(&turn);
        state.abort.store(self.cancelled, Ordering::SeqCst);
        execute_with_state(handle, epoch, request, context, &mut state)
    }
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}
impl Callbacks for Offline {
    fn respond(&self, history: &[Message]) -> Response {
        let first = history.last().is_some_and(|m| m.role == "user");
        let content = if first {
            json!([{"type":"toolCall","name":"echo","id":"call_1","arguments":{}}])
        } else {
            json!([{"type":"text","text":"done"}])
        };
        Response {
            message: Message {
                role: "assistant".into(),
                fields: serde_json::Map::from_iter([
                    ("content".into(), content),
                    (
                        "stop_reason".into(),
                        if first { "toolUse" } else { "stop" }.into(),
                    ),
                ]),
            },
            events: vec!["start", "done"],
        }
    }
    fn authorize(&self, call: &Value) -> Result<(), String> {
        if !self.deny && call["name"] == "echo" {
            Ok(())
        } else {
            Err("denied".into())
        }
    }
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        self.execute_typed(call, &ToolExecution::new(abort), &mut |_| {})
    }
    fn execute_typed(
        &self,
        _call: &Value,
        execution: &ToolExecution<'_>,
        _update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.calls.fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        cut("callback", self.calls());
        if let Some((handle, epoch, id)) = &self.cancel_target {
            if handle.cancel_at(*epoch, id.clone()).is_err() || !execution.stop_if_cancelled() {
                return ToolResult::Error("Cancellation failed".into());
            }
            return ToolResult::Error("Operation aborted".into());
        }
        ToolResult::Success {
            text: "ok".into(),
            terminate: false,
        }
    }
}

#[test]
fn late_cancel_belongs_to_settling_operation() {
    use std::sync::Barrier;
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let h = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("fixture").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let prompt = |id| TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    };
    let driver = Offline::default();
    let mut state = SessionState::new(&driver);
    let id = h.submit(prompt("first")).unwrap().operation;
    assert!(h.begin(1, &id, state.abort.clone()).unwrap());
    let gate = Barrier::new(2);
    std::thread::scope(|scope| {
        let cancel = scope.spawn(|| {
            gate.wait();
            h.cancel(id.clone()).unwrap()
        });
        let outcome = run_turn(&mut state, prompt("first")).unwrap();
        gate.wait();
        cancel.join().unwrap();
        h.settle(
            1,
            &id,
            json!({"cancelled":outcome.cancelled}).to_string(),
            &state,
        )
        .unwrap();
    });
    let next = execute_with_state(&h, 1, prompt("second"), None, &mut state).unwrap();
    let cancelled = |id| {
        let OperationState::Terminal { result, .. } = h.lookup(id).unwrap() else {
            panic!()
        };
        serde_json::from_str::<Value>(&result).unwrap()["cancelled"]
            .as_bool()
            .unwrap()
    };
    assert_eq!((cancelled(id), cancelled(next.operation)), (true, false));
}
#[test]
fn cancellation_wins_before_claim() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let h = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("fixture").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let id = h
        .submit(TurnRequest {
            operation: OperationId::new("queued").unwrap(),
            turn: Turn::Steering("input".into()),
        })
        .unwrap()
        .operation;
    let gate = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let claim = scope.spawn(|| {
            gate.wait();
            h.begin(1, &id, Default::default())
        });
        h.cancel(id.clone()).unwrap();
        gate.wait();
        let decision = claim
            .join()
            .unwrap()
            .expect("claim must recognize completed cancellation");
        assert_eq!(h.events(Cursor(0)).unwrap().count(), 3);
        assert!(!decision);
    });
}

#[cfg(test)]
// The isolated executor-death child also runs callbacks on scoped worker threads.
static CUT: std::sync::OnceLock<String> = std::sync::OnceLock::new();
#[cfg(test)]
thread_local! {
    static AT_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}
#[cfg(test)]
fn cut(name: &str, calls: usize) {
    if name == "accepted"
        && let Some(change) = AT_ADMISSION.take()
    {
        change();
    }
    if CUT.get().map(String::as_str) == Some(name) {
        std::process::exit(73 + i32::try_from(calls).unwrap())
    }
}
#[test]
fn model_revision_must_survive_admission_before_any_provider_dispatch() {
    use crate::models::Model as Descriptor;
    use std::sync::Arc;
    #[derive(Default)]
    struct Probe(AtomicUsize);
    impl Model for Probe {
        fn respond(
            &self,
            history: &[Message],
            cancel: &AtomicBool,
            text: &mut dyn FnMut(&str),
        ) -> Response {
            self.0.fetch_add(1, Ordering::SeqCst);
            Model::respond(&LocalModel, history, cancel, text)
        }
    }
    impl Tools for Probe {
        fn authorize(&self, _: &Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            unreachable!()
        }
    }
    for changes in 0..=2 {
        let store = Owner::open(Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 1,
            required: vec![],
        })
        .unwrap();
        let handle = store
            .session(SessionSpec::Create(SessionKey {
                id: SessionId::new("admission").unwrap(),
                generation: 1,
            }))
            .unwrap();
        let initial = Descriptor {
            context_window: 1_000_000,
            ..Descriptor::new("test", "initial")
        };
        let replacement = Descriptor {
            context_window: 2000,
            ..Descriptor::new("test", "next")
        };
        let owner = Arc::new(crate::compaction_owner::Owner::new(
            initial.clone(),
            &LocalModel,
        ));
        let chat = Probe::default();
        let summary = Arc::new(Probe::default());
        let mut driver = Driver::new(&chat, &chat);
        driver.compaction = Some(&owner);
        let control = owner.clone();
        let client = summary.clone();
        AT_ADMISSION.set(Some(Box::new(move || {
            control.queue_model(replacement, client.clone());
            if changes > 0 {
                assert!(control.apply_pending_model());
            }
            if changes == 2 {
                control.queue_model(initial, client);
                assert!(control.apply_pending_model());
            }
        })));
        let request = TurnRequest {
            operation: OperationId::new("op-17").unwrap(),
            turn: Turn::Prompt {
                text: "hi".into(),
                images: vec![],
            },
        };
        let starts = AtomicUsize::new(0);
        for _ in 0..2 {
            driver
                .run_notifying(&handle, 1, request.clone(), None, |_| {
                    starts.fetch_add(1, Ordering::SeqCst);
                })
                .unwrap();
        }
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(chat.0.load(Ordering::SeqCst), usize::from(changes == 0));
        assert_eq!(summary.0.load(Ordering::SeqCst), 0);
        assert_eq!(owner.status().compressions, 0);
        assert_eq!(
            owner.status().trigger,
            if changes == 1 { 1700 } else { 500_000 }
        );
        let OperationState::Terminal { result, .. } = handle.lookup(request.operation).unwrap()
        else {
            panic!("the admission must settle");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["cancelled"],
            changes != 0
        );
    }
}
#[test]
fn executor_death() {
    let open = |dir: &std::path::Path, create: bool| {
        let owner = Owner::open_persistent(
            dir,
            Config {
                version: (1, 0),
                principal: "owner".into(),
                policy_revision: 1,
                required: vec![],
            },
        )
        .unwrap();
        let key = SessionKey {
            id: SessionId::new("fixture").unwrap(),
            generation: 1,
        };
        owner
            .session(if create {
                SessionSpec::Create(key)
            } else {
                SessionSpec::Resume(key)
            })
            .unwrap()
    };
    let request = || TurnRequest {
        operation: OperationId::new("op1").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    };
    if let Ok(point) = std::env::var("WAING_EXECUTOR_CUT") {
        let dir = std::path::PathBuf::from(std::env::var_os("WAING_EXECUTOR_ROOT").unwrap());
        let handle = open(&dir, true);
        CUT.set(point).unwrap();
        let fixture = Offline::default();
        fixture.run(&handle, 1, request(), None).unwrap();
        cut("settled", fixture.calls());
        panic!("did not reach {}", CUT.get().unwrap())
    }
    for (point, prior) in [
        ("accepted", 0),
        ("running", 0),
        ("callback", 1),
        ("settled", 1),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "runtime::executor_death"])
            .env("WAING_EXECUTOR_ROOT", dir.path())
            .env("WAING_EXECUTOR_CUT", point)
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73 + prior), "{point}");
        for attempt in 0..2 {
            let h = open(dir.path(), false);
            let fixture = Offline::default();
            let retry = fixture.run(&h, 1, request(), None);
            if matches!(point, "running" | "callback") {
                assert_eq!(retry, Err(Error::Unavailable));
                assert_eq!(
                    h.lookup(request().operation).unwrap(),
                    OperationState::Uncertain
                );
            } else {
                assert_eq!(retry.unwrap().cursor, Cursor(1));
                assert!(matches!(
                    h.lookup(request().operation).unwrap(),
                    OperationState::Terminal {
                        cursor: Cursor(3),
                        ..
                    }
                ));
            }
            assert_eq!(
                fixture.calls(),
                usize::from(point == "accepted" && attempt == 0)
            );
        }
    }
}

/// A provider gets only session history and the cancellation signal of this invocation.
/// Text is provisional until the returned stream passes the loop's terminal checks.
pub trait Model: Sync {
    /// A model selected by NextTurn on a compacting driver supplies its
    /// resolved window and its tool-free summarizer as a single binding.
    fn compaction_route(&self) -> Option<(crate::models::Model, std::sync::Arc<dyn Model + Send>)> {
        None
    }

    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response;
    /// One call with what the loop chose for it. A model that streams events
    /// or has a thinking level overrides this; the others answer as `respond`.
    fn stream(&self, call: Call<'_>) -> Response {
        self.respond(call.history, call.abort, call.text)
    }
    /// Mandatory instructions must stay separate from transcript messages.
    fn stream_constrained(&self, _call: Call<'_>, _instructions: &str) -> Response {
        constraints::refused(constraints::UNSUPPORTED)
    }
    /// Return counters from this call before normalizing the assistant message.
    /// Legacy models return None. Native models return Some even when the
    /// provider omitted individual counters. Instructions are mandatory.
    fn stream_measured(
        &self,
        call: Call<'_>,
        instructions: Option<&str>,
    ) -> (Response, Option<Measurements>) {
        let answer = match instructions {
            Some(rules) => self.stream_constrained(call, rules),
            None => self.stream(call),
        };
        (answer, None)
    }
    /// Providers supporting separate system and output limits may override this.
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        let text = match call.system {
            Some(system) => format!("{system}\n\n{}", call.prompt),
            None => call.prompt.to_owned(),
        };
        let input = Message {
            role: "user".into(),
            fields: serde_json::Map::from_iter([("content".into(), json!(text))]),
        };
        self.respond(&[input], call.cancel, &mut |_| {})
    }
    /// Cap the output tokens of every later request, after a provider said
    /// how many are free (`session_models.py:249-252`). `false`: this client
    /// sends no output limit it could lower.
    fn limit_output(&self, _tokens: u64) -> bool {
        false
    }
}

/// What the loop passes to one model call.
pub struct Call<'c> {
    pub history: &'c [Message],
    pub abort: &'c AtomicBool,
    /// Text as it arrives.
    pub text: &'c mut dyn FnMut(&str),
    /// The thinking level for this call. None: nothing was chosen, and the
    /// model keeps its own setting. "off": no reasoning.
    pub thinking: Option<&'c str>,
    /// Each stream event as it arrives, on the calling thread. The response's
    /// `events` are those that were not given this way.
    pub event: &'c mut dyn FnMut(StreamEvent<'_>),
}
/// What the reference's prepare_next_turn may change before the next model
/// call (agent_loop.py:240-251). A field left None keeps what is there.
#[derive(Default)]
pub struct NextTurn<'a> {
    pub model: Option<&'a dyn Model>,
    /// A thinking level. "off" turns reasoning off.
    pub thinking: Option<String>,
    /// A context that replaces the current one.
    pub context: Option<Vec<Message>>,
}
pub type PrepareNextTurn<'a> = dyn Fn(&[Message]) -> Option<NextTurn<'a>> + Sync + 'a;

/// Text a person sends while a turn runs: Python's steering and follow-up
/// queues (agent.py:39-80). Clone it to the thread that reads the input.
#[derive(Clone, Default)]
pub struct Inbox(std::sync::Arc<std::sync::Mutex<Queues>>);
#[derive(Default)]
struct Queues {
    steering: std::collections::VecDeque<String>,
    follow_up: std::collections::VecDeque<String>,
    terminal_open: Option<bool>,
    managed_owner: bool,
}

/// A boundary of the managed inbox's final selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalInboxRead {
    Before,
    Closed,
}

impl Inbox {
    /// Create the volatile, single-operation inbox used by an opted-in terminal.
    pub fn terminal() -> Self {
        Self(std::sync::Arc::new(std::sync::Mutex::new(Queues {
            terminal_open: Some(true),
            ..Queues::default()
        })))
    }

    fn queues(&self) -> std::sync::MutexGuard<'_, Queues> {
        // The lock protects admission, ownership, and the queues together.
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    /// Text for the next model call of the running turn.
    pub fn steer(&self, text: impl Into<String>) {
        let _ = self.try_steer(text.into());
    }
    /// Submit steering or return the original text if this terminal turn closed.
    pub fn try_steer(&self, text: String) -> Result<(), String> {
        let mut queues = self.queues();
        if queues.terminal_open == Some(false) {
            return Err(text);
        }
        queues.steering.push_back(text);
        Ok(())
    }
    /// Text for when the run would otherwise end.
    pub fn follow_up(&self, text: impl Into<String>) {
        let mut queues = self.queues();
        if queues.terminal_open != Some(false) {
            queues.follow_up.push_back(text.into());
        }
    }
    /// End terminal admission. Accepted messages remain available to the run
    /// or to the terminal after join.
    pub fn close(&self) {
        if let Some(open) = &mut self.queues().terminal_open {
            *open = false;
        }
    }
    fn claim_managed(&self) -> Result<Option<ManagedInboxLease<'_>>, Error> {
        let mut queues = self.queues();
        if queues.terminal_open.is_none() {
            return Ok(None);
        }
        if queues.managed_owner {
            return Err(Error::Unavailable);
        }
        queues.managed_owner = true;
        Ok(Some(ManagedInboxLease(self)))
    }
    pub(crate) fn reserve<R>(
        &self,
        close_if_empty: bool,
        select: impl FnOnce(usize, usize) -> Option<R>,
    ) -> Option<R> {
        let mut queues = self.queues();
        let selected = select(queues.steering.len(), queues.follow_up.len());
        if close_if_empty && selected.is_none() {
            queues.terminal_open = Some(false);
        }
        selected
    }
    pub(crate) fn acknowledge(&self, steering: bool) -> String {
        let mut queues = self.queues();
        let queue = if steering {
            &mut queues.steering
        } else {
            &mut queues.follow_up
        };
        queue.pop_front().expect("reserved terminal prefix")
    }
    pub fn is_empty(&self) -> bool {
        let queues = self.queues();
        queues.steering.is_empty() && queues.follow_up.is_empty()
    }
    /// What a turn reads at once: every text of one queue, or the oldest.
    fn take(&self, steering: bool, all: bool) -> Vec<String> {
        let mut queues = self.queues();
        let queue = if steering {
            &mut queues.steering
        } else {
            &mut queues.follow_up
        };
        let count = if all { queue.len() } else { queue.len().min(1) };
        queue.drain(..count).collect()
    }
    /// Take unread steering texts, then unread follow-ups.
    /// While a driver owns a managed inbox this returns two empty lists.
    /// After the driver returns, any undelivered texts can be drained.
    pub fn clear(&self) -> (Vec<String>, Vec<String>) {
        let mut queues = self.queues();
        if queues.managed_owner {
            return (Vec::new(), Vec::new());
        }
        (
            queues.steering.drain(..).collect(),
            queues.follow_up.drain(..).collect(),
        )
    }
}

// Closing admission can precede cancellation or settlement. The driver
// remains the only reader until it returns or unwinds.
struct ManagedInboxLease<'a>(&'a Inbox);
impl Drop for ManagedInboxLease<'_> {
    fn drop(&mut self) {
        let mut queues = self.0.queues();
        queues.terminal_open = Some(false);
        queues.managed_owner = false;
    }
}

#[doc(hidden)]
pub struct CloseTerminalInbox<'a>(pub Option<&'a Inbox>);
impl Drop for CloseTerminalInbox<'_> {
    fn drop(&mut self) {
        if let Some(inbox) = self.0 {
            inbox.close();
        }
    }
}

/// Construct a new authorization boundary per session generation.
pub trait Tools: Sync {
    /// Opaque workspace identity for host admission. Composite adapters
    /// must forward this for workspace tools. Never downgrade a revoked
    /// workspace to a personal toolset.
    fn workspace_identity(&self) -> Result<Option<[u8; 32]>, Error> {
        Ok(None)
    }

    /// Stateful services can refuse a foreign session before admission.
    /// Stateless tools do not retain grants between invocations.
    fn bind_session(&self, _session: &ToolContext<'_>) -> Result<(), Error> {
        Ok(())
    }

    fn authorize(&self, call: &Value) -> Result<(), String>;
    /// Brokers waiting for an answer can observe the same cancellation
    /// signal as the running turn. Existing synchronous checks need no signal.
    fn authorize_with_abort(&self, call: &Value, _abort: &AtomicBool) -> Result<(), String> {
        self.authorize(call)
    }
    fn authorize_typed(&self, call: &Value, abort: &AtomicBool) -> Result<(), AuthorizationError> {
        self.authorize_with_abort(call, abort).map_err(AuthorizationError::Blocked)
    }
    /// Drop only the one-shot authority for an approved but undispatched call.
    fn discard_authorization(&self, _call: &Value) {}
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult;
    fn sequential(&self, _: &Value) -> bool {
        false
    }
    /// Whether this call names a tool that is offered now. The first check
    /// of a call, after `Driver::active_tools`: an error is the result the
    /// model gets, with the reason `unknown_tool`. For a caller whose list
    /// changes from one turn to the next.
    fn offered(&self, _call: &Value) -> Result<(), String> {
        Ok(())
    }
    /// Reshape and coerce the arguments to the tool's schema, as the
    /// reference does before any hook, or say why they are invalid.
    /// A tool without a schema leaves them as they are.
    fn validate(&self, _call: &mut Value) -> Result<(), String> {
        Ok(())
    }
    /// Run the call. `update` takes each partial result the tool reports
    /// while it runs.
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
    /// Finalize the returned outcome on the coordinator before publication.
    fn after_tool_outcome(&self, _: &Value, outcome: ToolOutcome) -> ToolOutcome {
        outcome
    }
    /// Redact all final fields, including ones supplied by the finalizer.
    fn sanitize_tool_outcome(&self, outcome: ToolOutcome) -> ToolOutcome {
        outcome
    }
}

pub type StopHook<'a> = dyn Fn(&[Message]) -> bool + Sync + 'a;

enum TurnOutput<'a> {
    Transcript(Option<&'a (dyn Fn(&LoopEvent) + Sync)>),
    Reply,
}

/// Host authority for this invocation. Tools can retain a revocable
/// lease but cannot submit operations or inspect the session through it.
pub struct ToolContext<'a> {
    handle: &'a Handle,
    epoch: u64,
    scope: Option<&'a constraints::Scope>,
}

impl ToolContext<'_> {
    pub fn lease(&self) -> Result<ToolLease, Error> {
        match self.scope {
            Some(scope) => self
                .handle
                .constraint_lease(self.epoch, scope)
                .ok_or(Error::Revoked),
            None => self.handle.tool_lease(self.epoch),
        }
    }
    pub fn scope(&self) -> Option<&constraints::Scope> {
        self.scope
    }
}

/// Stateless configuration. The engine restores the durable conversation on every turn.
pub struct Driver<'a> {
    /// Supplied only by the trusted host, independently of chat history.
    pub constraints: Option<constraints::Binding<'a>>,
    pub model: &'a dyn Model,
    /// The chat's compaction owner. Without one, nothing compacts.
    pub compaction: Option<&'a crate::compaction_owner::Owner<'a>>,
    /// Runs after each turn that goes on, before the stop hook.
    pub prepare_next_turn: Option<&'a PrepareNextTurn<'a>>,
    /// The thinking level of the first model call.
    pub thinking: Option<&'a str>,
    pub should_stop: Option<&'a StopHook<'a>>,
    pub active_tools: Option<&'a [&'a str]>,
    pub tools: &'a dyn Tools,
    /// False keeps images from the model (the reference's
    /// `images.blockImages`, off by default).
    pub allow_images: bool,
    pub history: Vec<Message>,
    pub limit: Option<usize>,
    pub max_parallel_tools: usize,
    pub max_retries: usize,
    pub retry_delay_ms: u64,
    pub on_text: Option<&'a (dyn Fn(&str) + Sync)>,
    pub on_event: Option<&'a (dyn Fn(&LoopEvent) + Sync)>,
    /// Where text sent during the run arrives. None: nothing arrives.
    /// A managed inbox already owned by another driver returns `Error::Unavailable`.
    pub inbox: Option<&'a Inbox>,
    /// Observe the managed final selection outside its lock, without adding events.
    pub on_final_inbox_read: Option<&'a (dyn Fn(FinalInboxRead) + Sync)>,
    /// The queue modes: read every waiting text at once, or one (the default).
    pub steer_all: bool,
    pub follow_up_all: bool,
}
impl<'a> Driver<'a> {
    pub fn new(model: &'a dyn Model, tools: &'a dyn Tools) -> Self {
        Self {
            constraints: None,
            model,
            compaction: None,
            prepare_next_turn: None,
            thinking: None,
            should_stop: None,
            active_tools: None,
            tools,
            allow_images: true,
            history: vec![],
            limit: None,
            max_parallel_tools: 8,
            max_retries: 0,
            retry_delay_ms: 250,
            on_text: None,
            on_event: None,
            inbox: None,
            on_final_inbox_read: None,
            steer_all: false,
            follow_up_all: false,
        }
    }
    pub fn run(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
    ) -> Result<Receipt, Error> {
        self.run_notifying(handle, epoch, request, context, |_| {})
    }
    pub fn run_notifying(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
    ) -> Result<Receipt, Error> {
        self.run_with(
            handle,
            epoch,
            request,
            context,
            started,
            TurnOutput::Transcript(None),
        )
    }
    /// Preserve the transcript and omit failed assistant text from the reply in the receipt.
    pub fn run_notifying_for_reply(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
    ) -> Result<Receipt, Error> {
        self.run_with(handle, epoch, request, context, started, TurnOutput::Reply)
    }
    /// A run whose events go to `observer` as they happen: one call per
    /// event, one at a time and in order, on the calling thread. Tool worker
    /// threads never call it. It holds the loop while it runs. What it gets
    /// is the exact content. `on_event`, when set, is told first.
    pub fn run_observed(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
        observer: &(dyn Fn(&LoopEvent) + Sync),
    ) -> Result<Receipt, Error> {
        self.run_with(
            handle,
            epoch,
            request,
            context,
            started,
            TurnOutput::Transcript(Some(observer)),
        )
    }
    fn run_with(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
        output: TurnOutput<'_>,
    ) -> Result<Receipt, Error> {
        let (observer, suppress_error_result) = match output {
            TurnOutput::Transcript(observer) => (observer, false),
            TurnOutput::Reply => (None, true),
        };
        self.tools.bind_session(&ToolContext {
            handle,
            epoch,
            scope: self.constraints.map(|binding| binding.scope),
        })?;
        let lease = match self.inbox {
            Some(inbox) => inbox.claim_managed()?,
            None => None,
        };
        let managed_inbox = lease.as_ref().map(|lease| lease.0);
        let bound = Invocation {
            guard: self
                .constraints
                .map(|binding| Guard::new(binding, handle, epoch)),
            driver: self,
            legacy_inbox: self.inbox.filter(|_| managed_inbox.is_none()),
            observer,
            current: std::sync::Mutex::new(self.model),
            changed: AtomicBool::new(false),
            revision: self
                .compaction
                .map(|owner| std::sync::Mutex::new(owner.revision())),
            thinking: std::sync::Mutex::new(self.thinking.map(str::to_owned)),
            abort: Default::default(),
            started: self.compaction.map_or(0, |o| o.status().compressions),
            recovered: Default::default(),
            measured: Default::default(),
        };
        let mut state = SessionState::new(&bound);
        state.has_constraint_guard = bound.guard.is_some();
        state.managed_inbox = managed_inbox;
        state.on_final_inbox_read = self.on_final_inbox_read;
        state.abort = bound.abort.clone();
        state.history.clone_from(&self.history);
        state.limit = self.limit;
        state.max_parallel_tools = self.max_parallel_tools;
        state.max_retries = self.max_retries;
        state.retry_delay_ms = self.retry_delay_ms;
        state.steer_all = self.steer_all;
        state.follow_up_all = self.follow_up_all;
        execute_notifying_with_result(
            handle,
            epoch,
            request,
            context,
            &mut state,
            |receipt| {
                // Only a newly admitted run can replace the preceding run's
                // temporary route. Replays and competing writers cannot.
                if let (Some(owner), Some(revision)) = (self.compaction, &bound.revision) {
                    let expected = revision.lock().unwrap().clone();
                    match owner.begin_invocation(&expected) {
                        Some(active) => *revision.lock().unwrap() = active,
                        None => bound.abort.store(true, Ordering::SeqCst),
                    }
                }
                started(receipt);
            },
            suppress_error_result,
        )
    }
}
struct Invocation<'d, 'a> {
    guard: Option<Guard<'a>>,
    driver: &'d Driver<'a>,
    legacy_inbox: Option<&'a Inbox>,
    /// This run's own observer.
    observer: Option<&'d (dyn Fn(&LoopEvent) + Sync)>,
    current: std::sync::Mutex<&'a dyn Model>,
    changed: AtomicBool,
    revision: Option<std::sync::Mutex<std::sync::Arc<()>>>,
    thinking: std::sync::Mutex<Option<String>>,
    abort: std::sync::Arc<AtomicBool>,
    /// Compactions of the chat when this run began.
    started: u64,
    measured: std::sync::Mutex<Option<Measurements>>,
    /// What a recovery did in this run.
    recovered: std::sync::Mutex<Option<crate::compaction_owner::Recovered>>,
}
impl Invocation<'_, '_> {
    fn current_route(&self) -> bool {
        let (Some(owner), Some(revision)) = (self.driver.compaction, &self.revision) else {
            return true;
        };
        let current = std::sync::Arc::ptr_eq(&revision.lock().unwrap(), &owner.revision());
        if !current {
            self.abort.store(true, Ordering::SeqCst);
        }
        current
    }
}

impl Callbacks for Invocation<'_, '_> {
    fn respond(&self, history: &[Message]) -> Response {
        self.stream(history, &mut |_| {})
    }
    fn steering(&self, all: bool) -> Vec<String> {
        self.legacy_inbox
            .map(|inbox| inbox.take(true, all))
            .unwrap_or_default()
    }
    fn waiting(&self) -> bool {
        self.driver.inbox.is_some_and(|inbox| !inbox.is_empty())
    }
    fn follow_up(&self, all: bool) -> Vec<String> {
        self.legacy_inbox
            .map(|inbox| inbox.take(false, all))
            .unwrap_or_default()
    }
    fn stream(&self, history: &[Message], event: &mut dyn FnMut(StreamEvent<'_>)) -> Response {
        let model = *self.current.lock().unwrap();
        let converted;
        let input = if history
            .iter()
            .all(|m| matches!(m.role.as_str(), "user" | "assistant" | "toolResult"))
        {
            history
        } else {
            converted = crate::compaction::provider_history(history);
            &converted
        };
        let mut filtered;
        let input = if !self.driver.allow_images
            && input.iter().any(|m| {
                m.fields
                    .get("content")
                    .and_then(Value::as_array)
                    .is_some_and(|parts| parts.iter().any(|p| p["type"] == "image"))
            }) {
            filtered = input.to_vec();
            // agent_session_services.py:832-845: every image of a user or
            // tool result message, and placeholders in a row are one.
            let placeholder = json!({"type":"text","text":"Image reading is disabled."});
            for m in &mut filtered {
                if !matches!(m.role.as_str(), "user" | "toolResult") {
                    continue;
                }
                if let Some(parts) = m.fields.get_mut("content").and_then(Value::as_array_mut) {
                    let mut kept: Vec<Value> = Vec::with_capacity(parts.len());
                    for part in parts.drain(..) {
                        if part["type"] != "image" {
                            kept.push(part);
                        } else if kept.last().is_none_or(|last| {
                            last["type"] != "text" || last["text"] != placeholder["text"]
                        }) {
                            kept.push(placeholder.clone());
                        }
                    }
                    *parts = kept;
                }
            }
            &filtered[..]
        } else {
            input
        };
        let thinking = self.thinking.lock().unwrap().clone();
        let call = Call {
            history: input,
            abort: &self.abort,
            text: &mut |text| {
                if !self.abort.load(Ordering::SeqCst)
                    && let Some(observer) = self.driver.on_text
                {
                    observer(text)
                }
            },
            thinking: thinking.as_deref(),
            event,
        };
        let rules = match self.guard.as_ref().map(|g| g.check(Boundary::Send)) {
            Some(Err(reason)) => return constraints::refused(reason),
            Some(Ok(rules)) => rules,
            None => String::new(),
        };
        if !self.current_route() {
            return constraints::refused("Model binding changed before dispatch.");
        }
        let (answer, measured) =
            model.stream_measured(call, (!rules.is_empty()).then_some(rules.as_str()));
        *self.measured.lock().unwrap() = measured;
        answer
    }
    fn prepare_next_turn(&self, state: &mut SessionState) {
        let Some(next) = self
            .driver
            .prepare_next_turn
            .and_then(|prepare| prepare(&state.history))
        else {
            return;
        };
        if let Some(model) = next.model {
            *self.current.lock().unwrap() = model;
            self.changed.store(true, Ordering::SeqCst);
        }
        if let Some(level) = next.thinking {
            *self.thinking.lock().unwrap() = Some(level);
        }
        if let Some(context) = next.context {
            state.history = context;
        }
    }
    fn before_model_call(&self, history: &mut Vec<Message>) -> Option<usize> {
        let owner = self.driver.compaction?;
        if !self.current_route() {
            return None;
        }
        // Selection runs even after the last answer. Only change the budget
        // if another send is due, so final usage stays with its own model.
        if self.changed.swap(false, Ordering::SeqCst) {
            let model = *self.current.lock().unwrap();
            let Some((resolved, client)) = model.compaction_route() else {
                self.abort.store(true, Ordering::SeqCst);
                return None;
            };
            let revision = self.revision.as_ref()?;
            let expected = revision.lock().unwrap().clone();
            let Some(active) = owner.select_model(&expected, resolved, client) else {
                self.abort.store(true, Ordering::SeqCst);
                return None;
            };
            *revision.lock().unwrap() = active;
        }
        let done = owner.preflight_guarded(self.guard.as_ref(), history, &self.abort);
        self.current_route();
        done.map(|d| d.first_kept)
    }
    fn before_prompt(&self, history: &mut Vec<Message>) -> Option<usize> {
        let owner = self.driver.compaction?;
        Some(
            owner
                .failed_run_guarded(self.guard.as_ref(), history, &self.abort, false)?
                .first_kept,
        )
    }
    fn after_run(&self, history: &mut Vec<Message>) -> Option<usize> {
        if !self.current_route() {
            return None;
        }
        let recovered = *self.recovered.lock().unwrap_or_else(|e| e.into_inner());
        let owner = self.driver.compaction?;
        let measured = self.measured.lock().unwrap().take();
        let done = owner.after_run_guarded(
            self.guard.as_ref(),
            history,
            &self.abort,
            self.started,
            recovered,
            measured,
        )?;
        Some(done.first_kept)
    }
    fn recover(&self, history: &mut Vec<Message>) -> Option<Recovery> {
        if !self.current_route() {
            return None;
        }
        let model = *self.current.lock().unwrap();
        let done = self.driver.compaction?.recover_guarded(
            self.guard.as_ref(),
            history,
            &self.abort,
            &|tokens| model.limit_output(tokens),
        )?;
        *self.recovered.lock().unwrap_or_else(|e| e.into_inner()) = Some(done);
        Some(Recovery {
            again: done.again,
            context: done.context,
            first_kept: done.first_kept,
        })
    }
    fn should_stop_after_turn(&self, history: &[Message]) -> bool {
        self.driver.should_stop.is_some_and(|stop| stop(history))
    }
    fn observe(&self, e: &LoopEvent) {
        if let Some(observer) = self.driver.on_event {
            observer(e)
        }
        if let Some(observer) = self.observer {
            observer(e)
        }
    }
    fn observes(&self) -> bool {
        self.driver.on_event.is_some() || self.observer.is_some()
    }
    fn wait_retry(&self, ms: u64, abort: &AtomicBool) {
        let mut remaining = ms;
        while remaining > 0 && !abort.load(Ordering::SeqCst) {
            let step = remaining.min(25);
            std::thread::sleep(std::time::Duration::from_millis(step));
            remaining -= step;
        }
    }
    fn offered(&self, c: &Value) -> Result<(), String> {
        if let Some(names) = self.driver.active_tools {
            let name = c["name"].as_str().unwrap_or_default();
            if !names.contains(&name) {
                let mut reason = format!("Tool {name} not found");
                if !names.is_empty() {
                    reason.push_str(&format!(". Available tools: {}", names.join(", ")));
                }
                return Err(reason);
            }
        }
        self.driver.tools.offered(c)
    }
    fn validate(&self, c: &mut Value) -> Result<(), String> {
        self.driver.tools.validate(c)
    }
    fn authorize(&self, c: &Value) -> Result<(), String> {
        self.driver.tools.authorize_with_abort(c, &self.abort)
    }
    fn authorize_typed(&self, c: &Value) -> Result<(), AuthorizationError> {
        if let Some(guard) = &self.guard {
            guard
                .check(Boundary::Approval(c))
                .map_err(|reason| AuthorizationError::Blocked(reason.into()))?;
        }
        self.driver.tools.authorize_typed(c, &self.abort)
    }
    fn discard_authorization(&self, c: &Value) {
        self.driver.tools.discard_authorization(c);
    }
    fn execute(&self, c: &Value, abort: &AtomicBool) -> ToolResult {
        self.driver.tools.execute(c, abort)
    }
    fn execute_updating(
        &self,
        c: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.driver.tools.execute_updating(c, abort, update)
    }
    fn execute_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.driver.tools.execute_typed(call, execution, update)
    }
    fn execute_outcome(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolOutcome {
        self.execute_reporting(call, execution, &mut |text, _| update(text))
    }
    fn execute_reporting(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        report: &mut ToolReporter<'_>,
    ) -> ToolOutcome {
        if let Some(guard) = &self.guard
            && let Err(reason) = guard.check(Boundary::Execution(call))
        {
            return ToolResult::Error(reason.into()).into();
        }
        self.driver.tools.execute_reporting(call, execution, report)
    }
    fn after_tool_outcome(&self, call: &Value, outcome: ToolOutcome) -> ToolOutcome {
        self.driver.tools.after_tool_outcome(call, outcome)
    }
    fn sanitize_tool_outcome(&self, outcome: ToolOutcome) -> ToolOutcome {
        self.driver.tools.sanitize_tool_outcome(outcome)
    }
    fn sequential(&self, c: &Value) -> bool {
        self.driver.tools.sequential(c)
    }
}

/// Explicit offline model. Plain text echoes. Only a user message matching
/// `/tool NAME JSON_OBJECT` requests a single normal, policy-checked tool call.
/// Tool results are always rendered literally, even if they resemble commands.
pub struct LocalModel;
impl Model for LocalModel {
    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        let last = history.last();
        let text = last.map(Message::text).unwrap_or_default();
        let mut events = vec!["start"];
        let (reason, content) = if abort.load(Ordering::SeqCst) {
            ("aborted", json!([]))
        } else if last.is_some_and(|m| m.role == "user")
            && let Some(raw) = text.strip_prefix("/tool ")
        {
            let parsed = raw.split_once(' ').and_then(|(name, args)| {
                let args: Value = serde_json::from_str(args).ok()?;
                (args.is_object() && !name.is_empty() && !name.contains(char::is_whitespace))
                    .then_some((name, args))
            });
            if let Some((name, args)) = parsed {
                events.extend(["toolcall_start", "toolcall_delta", "toolcall_end"]);
                (
                    "toolUse",
                    json!([{"type":"toolCall","name":name,"id":format!("local_{}",history.len()),"arguments":args}]),
                )
            } else {
                (
                    "error",
                    json!([{"type":"text","text":"Expected /tool NAME JSON_OBJECT"}]),
                )
            }
        } else {
            emit(&text);
            events.extend(["text_start", "text_delta", "text_end"]);
            ("stop", json!([{"type":"text","text":text}]))
        };
        events.push(if matches!(reason, "aborted" | "error") {
            "error"
        } else {
            "done"
        });
        Response {
            message: Message {
                role: "assistant".into(),
                fields: serde_json::Map::from_iter([
                    ("content".into(), content),
                    ("stop_reason".into(), json!(reason)),
                ]),
            },
            events,
        }
    }
}
