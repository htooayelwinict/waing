//! The six subagent tools a parent model calls, over one parent [`Session`].
//!
//! Ported from the Python reference: tool names, schemas and descriptions from
//! `waing/coding_agent/session_types.py:167-220` and
//! `session_subagents.py:218-305`; argument checks and result wording from
//! `session_subagents.py:307-498` and `subagent_trace.py`; the supervisor's
//! wait, cancel and deadline behaviour from `subagents.py:722-1075`.
//!
//! Nothing here is active on its own. The application decides when the tools
//! are offered and supplies the child session as a [`Backend`].
//!
//! Deliberate differences from the reference, each because this build has no
//! such thing yet:
//! - A tool result is text only; the reference's `details` object is not
//!   produced (`session_subagents.py:560`).
//! - An unvalidated role definition is refused. The application supplies
//!   the validated policy and a child-scoped submission tool for typed jobs.
//! - Task ids are `subagent-<n>`, counted per parent, where the reference
//!   draws twelve random hex digits (`subagents.py:75`).
//! - A running child is always reported as `running`; the reference says
//!   `queued` until its pool thread starts.
//! - Only the `internal` backend exists.
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use serde_json::{Value, json};

use super::{Error, Output, Request, Session, Status, Tool, Trace};
use crate::r#loop::ToolResult;

/// The tools a child may be given, in the reference's order
/// (`subagents.py:50`).
pub const CHILD_TOOLS: [&str; 9] = [
    "read", "grep", "find", "ls", "bash", "process", "edit", "write", "tmux",
];

/// What the application knows of the role a spawn names
/// (`session_subagents.py:79-122`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Role {
    /// Neither a skill nor a role definition has this name: an untyped child
    /// with the default tools.
    Plain,
    /// A skill has this name and allows these tools.
    Skill(Vec<String>),
    /// A reserved name without a usable definition must never run plain.
    Definition,
    Rejected(String),
    Validated(Box<RolePolicy>),
}

/// Frozen at admission. The active parent list and the optional role
/// ceiling are distinct: omitting the ceiling cannot restore an inactive tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RolePolicy {
    pub active: Vec<String>,
    pub tools: Option<Vec<String>>,
    pub effects: Option<Vec<String>>,
    pub seconds: u32,
    pub context: String,
    pub reviewer: bool,
    pub artifacts: Artifacts,
    #[cfg(feature = "coding")]
    pub result: ResultMode,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Artifacts {
    None,
    Declared,
    DeclaredAndTrace,
}

#[cfg(feature = "coding")]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResultMode {
    Final(Option<crate::validation::ResultSchema>),
    Tool(crate::validation::ResultSchema),
}

pub const NAMES: [&str; 6] = [
    "spawn_subagent",
    "wait_subagent",
    "list_subagents",
    "get_subagent_result",
    "expand_subagent_result",
    "cancel_subagent",
];
/// Python's limits (`session_types.py:105-111`).
const SECONDS_DEFAULT: u32 = 300;
const SECONDS_MAX: u32 = 300;
const SPAWNS_PER_TURN: usize = 3;
const VISIBLE_SUMMARY: usize = 320;

/// One child to run.
pub struct Job {
    #[cfg(feature = "coding")]
    pub submission: Option<Arc<super::Submission>>,
    pub policy: Option<Box<RolePolicy>>,
    pub id: String,
    pub role: String,
    pub goal: String,
    pub context: String,
    /// The parent's tools this child may use.
    pub tools: Vec<String>,
    pub seconds: u32,
}

/// One tool call a child made.
#[derive(Clone, Default)]
pub struct Entry {
    pub call_id: String,
    pub tool: String,
    pub status: String,
    pub args: String,
    pub result: String,
}

/// What a child that ran to its end returns.
#[derive(Default)]
pub struct Finished {
    pub text: String,
    pub trace: Vec<Entry>,
}

/// Failed selection has its own parent-visible result in
/// session_subagents.py:575-587. A provider's error text cannot select it.
#[derive(Debug)]
pub enum BackendError {
    ModelUnavailable,
    Session(String),
}

impl From<String> for BackendError {
    fn from(reason: String) -> Self {
        Self::Session(reason)
    }
}

impl Job {
    pub fn model_role(&self) -> &'static str {
        if self.policy.as_ref().map_or(self.role == "reviewer", |p| p.reviewer) {
            "reviewer"
        } else {
            "worker"
        }
    }
}

/// Session-owned publication of validated declarations. The host replaces
/// paths in the visible text, never in the validated structured output.
#[derive(Default)]
pub struct Publication {
    pub summary: String,
    pub response: String,
    pub artifacts: Vec<String>,
    pub errors: Vec<String>,
    pub trace: Vec<Entry>,
}

impl Publication {
    /// subagent_trace.py:106–118. Only the last three bounded previews,
    /// never the child transcript or submitted envelope.
    pub fn trace_json(&self) -> String {
        let tail = &self.trace[self.trace.len().saturating_sub(3)..];
        let rows = tail
            .iter()
            .map(|entry| {
                json!({
                    "toolCallId":entry.call_id,
                    "toolName":entry.tool,
                    "status":if entry.status == "completed" {"ok"} else {&entry.status},
                    "argsPreview":preview(&entry.args,80),
                    "resultPreview":preview(&entry.result,120),
                    "elapsedMs":0,
                })
            })
            .collect();
        render(&Value::Array(rows))
    }
}

struct Settled {
    public: Publication,
    structured: Option<Value>,
    failed: bool,
}

impl Settled {
    #[cfg(not(feature = "coding"))]
    fn new(_: &Job, finished: Finished) -> Self {
        Self {
            public: Publication {
                summary: finished.text.clone(),
                response: finished.text,
                trace: finished.trace,
                ..Default::default()
            },
            structured: None,
            failed: false,
        }
    }

    #[cfg(feature = "coding")]
    fn new(job: &Job, finished: Finished) -> Self {
        let mut public = Publication {
            trace: finished.trace,
            ..Default::default()
        };
        let mut structured = None;
        let mut failed = false;
        match super::result::settle(job, &finished.text) {
            Ok(Some(value)) => {
                public.summary = value.summary;
                public.response = value.response;
                public.artifacts = value.artifacts;
                structured = Some(value.output);
            }
            Ok(None) => {
                public.summary.clone_from(&finished.text);
                public.response = finished.text;
            }
            Err(rejection) => {
                failed = true;
                public.summary = rejection.summary;
                if job.submission.is_none() {
                    public.response = finished.text;
                }
                public.errors.push(rejection.reason.into());
            }
        }
        Self {
            public,
            structured,
            failed,
        }
    }
}

/// Runs one child session to its end. It must look at `stop` during anything
/// that blocks, and return soon after it turns true.
pub trait Backend: Send + Sync + 'static {
    /// Hosts with a session registry publish once outside the supervisor lock.
    /// Standalone engine backends retain their own declaration semantics.
    fn publish(&self, _job: &Job, _result: &mut Publication, _stop: &dyn Fn() -> bool) {}

    fn run(&self, job: &Job, stop: &(dyn Fn() -> bool + Sync + 'static)) -> Result<Finished, BackendError>;
}

impl<F> Backend for F
where
    F: Fn(&Job, &(dyn Fn() -> bool + Sync + 'static)) -> Result<Finished, BackendError> + Send + Sync + 'static,
{
    fn run(&self, job: &Job, stop: &(dyn Fn() -> bool + Sync + 'static)) -> Result<Finished, BackendError> {
        self(job, stop)
    }
}

struct Record {
    structured: Option<Value>,
    artifacts: Vec<String>,
    goal: String,
    seconds: u32,
    deadline: Instant,
    errors: Vec<String>,
    trace: Vec<Entry>,
    stop: Arc<AtomicBool>,
}

struct State {
    session: Session,
    records: BTreeMap<String, Record>,
    /// Task ids in the order they were spawned.
    order: Vec<String>,
}

struct Shared {
    state: Mutex<State>,
    settled: Condvar,
}

impl Shared {
    /// A poisoned lock still holds consistent task state: every change to it
    /// is a single call into the session.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// The parent's subagents. Dropping it cancels every child still running.
pub struct Subagents {
    shared: Arc<Shared>,
    /// The parent's tools and their effects, from which a child's are chosen.
    parent: Vec<(String, Vec<String>)>,
}

impl Drop for Subagents {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl Subagents {
    pub fn new(enabled: bool, parent: Vec<(String, Vec<String>)>) -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    session: Session::new(enabled),
                    records: BTreeMap::new(),
                    order: Vec::new(),
                }),
                settled: Condvar::new(),
            }),
            parent,
        }
    }

    /// A person started a turn: the spawn budget starts again.
    pub fn begin_turn(&self, enabled: bool) {
        self.shared.lock().session.begin_turn(enabled);
    }

    /// Cancel every running child and refuse new ones.
    pub fn shutdown(&self) {
        let mut state = self.settle_due();
        let running: Vec<String> = state
            .order
            .iter()
            .filter(|id| status(&state.session, id) == Some(Status::Running))
            .cloned()
            .collect();
        state.session.shutdown();
        for id in running {
            if let Some(record) = state.records.get_mut(&id) {
                record.errors = vec!["Supervisor shutdown.".into()];
                record.stop.store(true, Ordering::SeqCst);
            }
        }
        drop(state);
        self.shared.settled.notify_all();
    }

    /// Children whose backend has not returned yet.
    pub fn active(&self) -> usize {
        self.shared.lock().session.active()
    }

    /// Whether the arguments of this call are acceptable, without running it.
    pub fn check(call: &Value) -> Result<(), String> {
        parse(call).map(|_| ())
    }

    /// Run one of the six tools. `abort` is the parent turn's cancellation.
    /// Every role is an untyped child's.
    pub fn execute(
        &self,
        call: &Value,
        backend: &Arc<dyn Backend>,
        abort: &AtomicBool,
    ) -> ToolResult {
        self.execute_as(call, backend, abort, &|_| Role::Plain)
    }

    /// Run one of the six tools; `role` says what the application knows of
    /// the role a spawn names. Turn checks precede resolution. No lock
    /// is held across the callback, which may read bounded context files.
    pub fn execute_as(
        &self,
        call: &Value,
        backend: &Arc<dyn Backend>,
        abort: &AtomicBool,
        role: &dyn Fn(&str) -> Role,
    ) -> ToolResult {
        let done = |text: String| ToolResult::Success {
            text,
            terminate: false,
        };
        let call = match parse(call) {
            Ok(call) => call,
            Err(why) => return ToolResult::Error(why),
        };
        match call {
            Call::Spawn(spawn) => match self.spawn(spawn, backend, abort, role) {
                Ok(text) => done(text),
                Err(why) => ToolResult::Error(why),
            },
            Call::Wait { id, timeout } => {
                if !self.known(&id) {
                    return ToolResult::Error(format!("'Unknown subagent task: {id}'"));
                }
                done(match self.wait(&id, timeout, abort) {
                    Some(text) => text,
                    None => format!(
                        "Subagent {id}\nstatus: running\nterminal: false\nsummary: still running"
                    ),
                })
            }
            Call::List => {
                let state = self.settle_due();
                if state.order.is_empty() {
                    return done("No subagents have been spawned in this session.".into());
                }
                let mut lines = vec!["Subagents:".to_owned()];
                for id in &state.order {
                    let (Some(task), Some(record)) = (state.session.task(id), state.records.get(id))
                    else {
                        continue;
                    };
                    lines.push(format!(
                        "- {id} [internal] {}: {} - {}",
                        task.role,
                        word(task.status),
                        record.goal
                    ));
                }
                done(lines.join("\n"))
            }
            Call::Result { id } => {
                let state = self.settle_due();
                done(result(&state, &id)
                    .unwrap_or_else(|| format!("No result is available for subagent {id}.")))
            }
            Call::Expand {
                id,
                section,
                budget,
                offset,
            } => {
                let state = self.settle_due();
                done(expansion(&state, &id, &section, budget, offset)
                    .unwrap_or_else(|| format!("No result is available for subagent {id}.")))
            }
            Call::Cancel { id, reason } => {
                let mut state = self.settle_due();
                let Some(now) = status(&state.session, &id) else {
                    return ToolResult::Error(format!("'Unknown subagent task: {id}'"));
                };
                if now != Status::Running {
                    return done(format!(
                        "Cancel skipped: subagent {id} is already {}. No cancellation is needed. \
                         Use the existing subagent result and do not retry cancel_subagent for this task.",
                        word(now)
                    ));
                }
                cancel(&mut state, &id, &reason);
                let text = result(&state, &id).unwrap_or_default();
                drop(state);
                self.shared.settled.notify_all();
                done(text)
            }
        }
    }

    fn known(&self, id: &str) -> bool {
        self.shared.lock().session.task(id).is_some()
    }

    /// Lock the state, first ending every child whose deadline has passed.
    fn settle_due(&self) -> MutexGuard<'_, State> {
        let mut state = self.shared.lock();
        expire_due(&mut state);
        state
    }

    fn spawn(
        &self,
        spawn: Spawn,
        backend: &Arc<dyn Backend>,
        abort: &AtomicBool,
        role: &dyn Fn(&str) -> Role,
    ) -> Result<String, String> {
        // Check before role I/O, then check again during atomic admission:
        // a concurrent spawn may have consumed the last slot in between.
        let mut check = Request::new("pending", &spawn.role, &spawn.goal);
        check.context = &spawn.context;
        check.seconds = spawn.seconds;
        check.backend = &spawn.backend;
        let initial = self.settle_due().session.admission(check);
        let known = match initial {
            Ok(_) => role(&spawn.role),
            Err(_) => Role::Plain,
        };
        let effects: Vec<Vec<&str>> = self
            .parent
            .iter()
            .map(|(_, effects)| effects.iter().map(String::as_str).collect())
            .collect();
        let parent: Vec<Tool<'_>> = self
            .parent
            .iter()
            .zip(&effects)
            .map(|((name, _), effects)| Tool { name, effects })
            .collect();
        let mut state = self.settle_due();
        let id = format!("subagent-{}", state.order.len() + 1);
        let mut request = Request::new(&id, &spawn.role, &spawn.goal);
        request.context = &spawn.context;
        request.seconds = spawn.seconds;
        request.backend = &spawn.backend;
        request.parent = &parent;
        let admission = initial.and_then(|_| {
            let (tools, grants);
            let mut request = request;
            match &known {
                Role::Definition | Role::Rejected(_) => return Err(Error::Unavailable),
                Role::Validated(policy) => {
                    fn names(list: &Vec<String>) -> Vec<&str> {
                        list.iter().map(String::as_str).collect()
                    }
                    tools = policy.tools.as_ref().map(names);
                    grants = policy.effects.as_ref().map(names);
                    request.active = Some(&policy.active);
                    request.tools = tools.as_deref();
                    // subagent_roles.py:115-130 defaults to TOOL_EFFECT_ORDER,
                    // not an unrestricted ceiling. An explicit [] stays empty.
                    request.effects = Some(grants.as_deref().unwrap_or(&[
                        "read", "write", "execute", "network",
                    ]));
                    request.role_seconds = policy.seconds;
                }
                _ => {}
            }
            state.session.spawn(request)
        });
        match admission {
            Ok(()) => (),
            Err(Error::DuplicateSpawn) => {
                return Ok(
                    "Subagent spawn blocked: this same role and goal already ran in this turn. \
                     Use the existing child result, summarize the blocker, or ask the user before retrying."
                        .into(),
                );
            }
            Err(Error::TurnLimit) => {
                return Ok(format!(
                    "Subagent spawn blocked: already spawned {SPAWNS_PER_TURN} subagents in this turn. \
                     Summarize the existing child results and ask the user before launching another wave."
                ));
            }
            Err(Error::Closed) => return Err("Subagent supervisor has been shut down".into()),
            Err(Error::Disabled) => return Err("Subagents are disabled for this turn".into()),
            Err(Error::UnregisteredBackend) => {
                return Err(format!(
                    "No subagent backend registered for '{}'",
                    spawn.backend
                ));
            }
            Err(Error::Capacity) => return Err("Subagent thread limit reached (3)".into()),
            Err(Error::Invalid) => {
                return Err(format!("Unsupported subagent role: {}", spawn.role));
            }
            Err(Error::Timeout) => return Err("timeoutSeconds must be positive".into()),
            // The nearest wording of the reference is for a definition asked
            // for by name and not found (`session_subagents.py:106`).
            Err(Error::Unavailable) => {
                if let Role::Rejected(reason) = known {
                    return Err(reason);
                }
                return Err(format!(
                    "Unsupported agent role definition: \"{}\"",
                    spawn.role
                ));
            }
            Err(_) => return Err("Subagent could not be started".into()),
        }
        let Some(task) = state.session.task(&id) else {
            return Err("Subagent could not be started".into());
        };
        let job = Job {
            id: id.clone(),
            role: task.role.clone(),
            goal: spawn.goal.clone(),
            context: match &known {
                Role::Validated(policy) => [policy.context.trim(), spawn.context.trim()]
                    .into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>()
                    .join("\n\n").chars().take(65536).collect(),
                _ => spawn.context.clone(),
            },
            tools: match &known {
                Role::Validated(_) => task.tools.clone(),
                // A skill's own list, in its order, when it is not empty and
                // names child tools only (`session_subagents.py:86-91`); of
                // it, what this parent can give.
                Role::Skill(names)
                    if !names.is_empty()
                        && names.iter().all(|name| CHILD_TOOLS.contains(&name.as_str())) =>
                {
                    let mut tools: Vec<String> = Vec::new();
                    for name in names {
                        if task.tools.contains(name) && !tools.contains(name) {
                            tools.push(name.clone());
                        }
                    }
                    tools
                }
                // The reference's child tools in its order, of which this
                // parent has some (`subagents.py:50-60`).
                _ => CHILD_TOOLS
                    .iter()
                    .filter(|name| task.tools.iter().any(|have| have == *name))
                    .map(|name| (*name).to_owned())
                    .collect(),
            },
            seconds: task.seconds,
            #[cfg(feature = "coding")]
            submission: match &known {
                Role::Validated(policy) => super::Submission::new(&id, policy).map(Arc::new),
                _ => None,
            },
            policy: match known {
                Role::Validated(policy) => Some(policy),
                _ => None,
            },
        };
        let deadline = Instant::now() + Duration::from_secs(job.seconds.into());
        let stop = Arc::new(AtomicBool::new(false));
        state.records.insert(
            id.clone(),
            Record {
                structured: None,
                artifacts: Vec::new(),
                goal: spawn.goal.clone(),
                seconds: job.seconds,
                deadline,
                errors: Vec::new(),
                trace: Vec::new(),
                stop: stop.clone(),
            },
        );
        state.order.push(id.clone());
        let role = job.role.clone();
        drop(state);
        let (shared, backend) = (self.shared.clone(), backend.clone());
        let started = std::thread::Builder::new()
            .name(format!("waing-{id}"))
            .spawn(move || {
                // Owns what it reads: the backend may hand it to a child session.
                let halted = move || stop.load(Ordering::SeqCst) || Instant::now() >= deadline;
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if halted() {
                        return Err(BackendError::Session("Subagent settled before its internal session could start.".into()));
                    }
                    let finished = backend.run(&job, &halted)?;
                    let mut settled = Settled::new(&job, finished);
                    if job.policy.as_ref().is_some_and(|p| p.artifacts != Artifacts::None) && !halted() {
                        backend.publish(&job, &mut settled.public, &halted);
                    }
                    Ok(settled)
                }))
                .unwrap_or_else(|_| Err(BackendError::Session("the child session stopped unexpectedly".into())));
                let mut state = shared.lock();
                expire_due(&mut state);
                finish(&mut state, &job, outcome);
                drop(state);
                shared.settled.notify_all();
            });
        if started.is_err() {
            let mut state = self.shared.lock();
            let job = Job {
                #[cfg(feature = "coding")]
                submission: None,
                policy: None,
                id: id.clone(),
                role,
                goal: String::new(),
                context: String::new(),
                tools: Vec::new(),
                seconds: 0,
            };
            finish(
                &mut state,
                &job,
                Err(BackendError::Session("the child session could not be started".into())),
            );
        }
        if !spawn.wait {
            let state = self.shared.lock();
            let role = state.session.task(&id).map_or("", |t| t.role.as_str());
            return Ok(format!(
                "Spawned subagent {id}\nrole: {role}\nstatus: queued\nsummary: waiting for result"
            ));
        }
        // The reference waits one second past the child's own deadline, by
        // which time the deadline has settled it.
        let window = Duration::from_secs(u64::from(spawn.seconds.min(SECONDS_MAX)) + 1);
        self.wait(&id, Some(window), abort).ok_or_else(|| {
            format!("Subagent {id} did not settle within its execution window")
        })
    }

    /// The child's result once it has one, or `None` when `timeout` passes
    /// first. A timeout never cancels the child; the parent's abort does.
    fn wait(&self, id: &str, timeout: Option<Duration>, abort: &AtomicBool) -> Option<String> {
        let started = Instant::now();
        let mut state = self.shared.lock();
        loop {
            expire_due(&mut state);
            if let Some(text) = result(&state, id) {
                return Some(text);
            }
            if abort.load(Ordering::SeqCst) {
                cancel(&mut state, id, "Cancelled by parent abort.");
                let text = result(&state, id);
                drop(state);
                self.shared.settled.notify_all();
                return text;
            }
            let step = match timeout {
                None => Duration::from_millis(50),
                Some(timeout) => {
                    let left = timeout.checked_sub(started.elapsed())?;
                    if left.is_zero() {
                        return None;
                    }
                    left.min(Duration::from_millis(50))
                }
            };
            state = self
                .shared
                .settled
                .wait_timeout(state, step)
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
}

fn status(session: &Session, id: &str) -> Option<Status> {
    session.task(id).map(|task| task.status)
}

fn word(status: Status) -> &'static str {
    match status {
        Status::Running => "running",
        Status::Completed => "completed",
        Status::Failed => "failed",
        Status::Cancelled => "cancelled",
        Status::Timeout => "timeout",
    }
}

/// End every running child whose execution deadline has passed.
fn expire_due(state: &mut State) {
    let now = Instant::now();
    let State {
        session, records, ..
    } = state;
    for (id, record) in records.iter_mut() {
        if now >= record.deadline && status(session, id) == Some(Status::Running) {
            let _ = session.expire(id);
            record.errors = vec![format!(
                "Execution deadline reached after {}s",
                record.seconds
            )];
            record.stop.store(true, Ordering::SeqCst);
        }
    }
}

fn cancel(state: &mut State, id: &str, reason: &str) {
    if status(&state.session, id) != Some(Status::Running) {
        return;
    }
    let _ = state.session.cancel(id);
    if let Some(record) = state.records.get_mut(id) {
        record.errors = if reason.is_empty() {
            Vec::new()
        } else {
            vec![reason.to_owned()]
        };
        record.stop.store(true, Ordering::SeqCst);
    }
}

/// The backend returned: free its slot, and keep its answer unless the child
/// was cancelled or timed out first.
fn finish(
    state: &mut State,
    job: &Job,
    outcome: Result<Settled, BackendError>,
) {
    let running = status(&state.session, &job.id) == Some(Status::Running);
    let mut output = Output::new(&job.id, &job.role, "");
    match outcome {
        Ok(settled) => {
            let public = settled.public;
            output.summary = public.summary;
            output.response = public.response;
            output.failed = settled.failed;
            output.trace = public.trace.iter().map(|entry| Trace {
                args: entry.args.clone(),
                result: entry.result.clone(),
            }).collect();
            if running && let Some(record) = state.records.get_mut(&job.id) {
                record.trace = public.trace;
                record.structured = settled.structured;
                record.artifacts = public.artifacts;
                record.errors = public.errors;
            }
        }
        Err(failure) => {
            output.failed = true;
            let error = match failure {
                BackendError::ModelUnavailable => {
                    let role = job.model_role();
                    output.summary = format!("No text-capable model is available for the {role} role.");
                    format!("model role unavailable: {role}")
                }
                BackendError::Session(why) => {
                    output.summary = format!("Subagent backend failed: {why}");
                    output.summary.clone()
                }
            };
            if running && let Some(record) = state.records.get_mut(&job.id) {
                record.errors = vec![error];
            }
        }
    }
    let _ = state.session.finish(&job.id, output);
}

/// The reference's `_truncate_subagent_text`.
fn truncate(text: &str, limit: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.into();
    }
    let kept: String = text.chars().take(limit.saturating_sub(18)).collect();
    kept.trim_end().to_owned() + "\n... [truncated]"
}

/// The reference's `_truncate_preview`.
fn preview(text: &str, limit: usize) -> String {
    let text = text.replace('\n', " ");
    let text = text.trim();
    if text.chars().count() <= limit {
        return text.into();
    }
    let kept: String = text.chars().take(limit.saturating_sub(3)).collect();
    kept.trim_end().to_owned() + "..."
}

/// A settled child as the parent model reads it
/// (`subagent_trace.py:624`), or `None` while it runs or is unknown.
fn result(state: &State, id: &str) -> Option<String> {
    let task = state.session.task(id)?;
    let output = task.output.as_ref()?;
    if task.status == Status::Running {
        return None;
    }
    let summary = truncate(&output.summary, VISIBLE_SUMMARY);
    let mut lines = vec![
        format!("Subagent {id}"),
        format!("role: {}", task.role),
        "backend: internal".to_owned(),
        format!("status: {}", word(task.status)),
        format!("summary: {}", if summary.is_empty() { "none" } else { &summary }),
    ];
    let errors = state.records.get(id).map_or(&[][..], |r| &r.errors[..]);
    if task.status != Status::Completed && !errors.is_empty() {
        lines.push(format!("error: {}", truncate(&errors.join("; "), 180)));
    }
    Some(lines.join("\n").trim().to_owned())
}

fn trace_line(entry: &Entry) -> String {
    let or = |text: &str, other: &str| {
        if text.is_empty() { other.to_owned() } else { text.to_owned() }
    };
    let mut parts = vec![or(&entry.tool, "tool"), or(&entry.status, "unknown")];
    let args = preview(entry.args.trim(), 80);
    let result = preview(entry.result.trim(), 120);
    if !args.is_empty() {
        parts.push(args);
    }
    if !result.is_empty() {
        parts.push(format!("=> {result}"));
    }
    parts.join(" ")
}

/// One section of a settled child's result (`subagent_trace.py:185`).
fn source(state: &State, id: &str, section: &str) -> Option<String> {
    let task = state.session.task(id)?;
    let output = task.output.as_ref()?;
    let record = state.records.get(id)?;
    let summary = output.summary.trim();
    Some(match section {
        "final_response" if !output.response.is_empty() => output.response.trim().to_owned(),
        "summary" | "findings" | "final_response" => summary.to_owned(),
        "output" => record.structured.as_ref().map_or_else(|| "null".to_owned(), render),
        "tool_trace" if record.trace.is_empty() => "No child tool trace is available.".to_owned(),
        "tool_trace" => record
            .trace
            .iter()
            .map(trace_line)
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned(),
        "files" if !record.artifacts.is_empty() => format!("artifacts:\n- {}", record.artifacts.join("\n- ")),
        "files" => "No child file or artifact metadata is available.".to_owned(),
        "errors" if record.errors.join("\n").trim().is_empty() => {
            "No child errors are available.".to_owned()
        }
        "errors" => record.errors.join("\n").trim().to_owned(),
        _ => {
            let mut parts = vec![
                format!("taskId: {id}"),
                format!("role: {}", task.role),
                "backend: internal".to_owned(),
                format!("status: {}", word(task.status)),
                String::new(),
                "summary:".to_owned(),
                if summary.is_empty() { "(none)" } else { summary }.to_owned(),
            ];
            let response = output.response.trim();
            if !response.is_empty() && response != summary {
                parts.extend([String::new(), "finalResponse:".into(), response.into()]);
            }
            if !record.artifacts.is_empty() {
                parts.extend([String::new(), "files:".into(), source(state, id, "files")?]);
            }
            if !record.errors.is_empty() {
                parts.extend([
                    String::new(),
                    "errors:".into(),
                    record.errors.join("\n").trim().to_owned(),
                ]);
            }
            if record.structured.as_ref().is_some_and(|v| !v.is_null()) {
                parts.extend([String::new(), "output:".into(), source(state, id, "output")?]);
            }
            if !record.trace.is_empty() {
                parts.extend([
                    String::new(),
                    "toolTrace:".into(),
                    source(state, id, "tool_trace")?,
                ]);
            }
            parts.join("\n").trim().to_owned()
        }
    })
}

/// One page of a section (`subagent_trace.py:237-290`). Offsets and sizes
/// count characters, as in the reference.
fn expansion(state: &State, id: &str, section: &str, budget: usize, offset: usize) -> Option<String> {
    let task = state.session.task(id)?;
    if task.status == Status::Running {
        return None;
    }
    let source = source(state, id, section)?;
    let total = source.chars().count();
    let text: String = source.chars().skip(offset).take(budget).collect();
    let end = offset.saturating_add(budget);
    let mut lines = vec![
        format!("Subagent {id} expansion"),
        format!("role: {}", task.role),
        "backend: internal".to_owned(),
        format!("status: {}", word(task.status)),
        format!("section: {section}"),
        format!("offset: {offset}"),
        String::new(),
        if text.is_empty() { "(empty)".to_owned() } else { text },
    ];
    if offset < total && end < total {
        lines.extend([
            String::new(),
            format!("... [truncated; call expand_subagent_result with offset={end}]"),
        ]);
    }
    Some(lines.join("\n").trim().to_owned())
}

struct Spawn {
    role: String,
    goal: String,
    backend: String,
    context: String,
    seconds: u32,
    wait: bool,
}

enum Call {
    Spawn(Spawn),
    Wait { id: String, timeout: Option<Duration> },
    List,
    Result { id: String },
    Expand { id: String, section: String, budget: usize, offset: usize },
    Cancel { id: String, reason: String },
}

/// The reference's `^[A-Za-z0-9._-]+$`.
fn identifier(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// The reference's argument checks, with its error wording.
fn parse(call: &Value) -> Result<Call, String> {
    let name = call["name"].as_str().unwrap_or_default();
    let args = call["arguments"]
        .as_object()
        .ok_or("tool arguments must be an object")?;
    let only = |allowed: &[&str]| {
        let mut unexpected: Vec<&str> = args
            .keys()
            .map(String::as_str)
            .filter(|key| !allowed.contains(key))
            .collect();
        unexpected.sort_unstable();
        if unexpected.is_empty() {
            Ok(())
        } else {
            Err(format!("Unsupported argument(s): {}", unexpected.join(", ")))
        }
    };
    let required = |key: &str| {
        args.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
            .ok_or(format!("{key} is required"))
    };
    let task = || {
        let id = args
            .get("taskId")
            .or_else(|| args.get("task_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .ok_or("taskId is required")?;
        if !identifier(id) {
            return Err(format!("Unsupported subagent task id: {id}"));
        }
        Ok(id.to_owned())
    };
    let present = |key: &str| args.get(key).filter(|value| !value.is_null());
    Ok(match name {
        "spawn_subagent" => {
            only(&["role", "goal", "backend", "wait", "timeoutSeconds", "contextPack"])?;
            let role = required("role")?;
            let goal = required("goal")?;
            // The reference's `normalize_agent_role`, then its identifier check.
            let role = role
                .split(|c: char| c.is_whitespace() || c == '_' || c == '-')
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join("-");
            if role.is_empty() {
                return Err("Subagent role is required".into());
            }
            if !identifier(&role) {
                return Err(format!("Unsupported subagent role: {role}"));
            }
            let wait = match args.get("wait") {
                None => true,
                Some(Value::Bool(wait)) => *wait,
                Some(_) => return Err("wait must be a boolean".into()),
            };
            let seconds = match present("timeoutSeconds") {
                None => SECONDS_DEFAULT,
                Some(value) => {
                    let Some(seconds) = value.as_i64().filter(|_| !value.is_f64()) else {
                        if value.as_u64().is_some() {
                            return Err(format!("timeoutSeconds must be <= {SECONDS_MAX}"));
                        }
                        return Err("timeoutSeconds must be a positive integer".into());
                    };
                    if seconds <= 0 {
                        return Err("timeoutSeconds must be positive".into());
                    }
                    if seconds > i64::from(SECONDS_MAX) {
                        return Err(format!("timeoutSeconds must be <= {SECONDS_MAX}"));
                    }
                    seconds as u32
                }
            };
            // The reference takes `str(value or "internal")`.
            let backend = match args.get("backend") {
                None | Some(Value::Null | Value::Bool(false)) => "internal".to_owned(),
                Some(Value::String(name)) if name.is_empty() => "internal".to_owned(),
                Some(Value::String(name)) => name.clone(),
                Some(other) => other.to_string(),
            };
            if !identifier(&backend) {
                return Err(format!("Unsupported subagent backend: {backend}"));
            }
            // The reference takes `str(value or "")`.
            let context = match args.get("contextPack") {
                None | Some(Value::Null | Value::Bool(false)) => String::new(),
                Some(Value::String(text)) => text.clone(),
                Some(other) => other.to_string(),
            };
            Call::Spawn(Spawn {
                role,
                goal,
                backend,
                context,
                seconds,
                wait,
            })
        }
        "wait_subagent" => {
            let id = task()?;
            let timeout = match present("timeoutSeconds").or_else(|| present("timeout_seconds")) {
                None => None,
                Some(value) => {
                    let seconds = value
                        .as_f64()
                        .filter(|_| value.is_number())
                        .ok_or("timeoutSeconds must be a number")?;
                    if !seconds.is_finite() || seconds < 0.0 {
                        return Err("timeout must be non-negative and finite".into());
                    }
                    // Longer than any child can run; avoids overflow.
                    Some(Duration::from_secs_f64(seconds.min(86_400.0)))
                }
            };
            Call::Wait { id, timeout }
        }
        "list_subagents" => Call::List,
        "get_subagent_result" => Call::Result { id: task()? },
        "expand_subagent_result" => {
            only(&["taskId", "section", "budget", "offset"])?;
            let id = task()?;
            let word = |key: &str, default: &str| match args.get(key) {
                None | Some(Value::Null | Value::Bool(false)) => default.to_owned(),
                Some(Value::String(text)) if text.is_empty() => default.to_owned(),
                Some(Value::Number(n)) if n.as_f64() == Some(0.0) => default.to_owned(),
                Some(Value::String(text)) => text.trim().to_lowercase(),
                Some(other) => other.to_string().trim().to_lowercase(),
            };
            let section = word("section", "summary").replace('-', "_");
            if !matches!(
                section.as_str(),
                "summary"
                    | "final_response"
                    | "output"
                    | "tool_trace"
                    | "files"
                    | "errors"
                    | "findings"
                    | "all"
            ) {
                return Err(format!("Unsupported subagent expansion section: {section}"));
            }
            let budget = word("budget", "medium");
            let budget = match budget.as_str() {
                "short" => 1200,
                "medium" => 6000,
                "long" => 12000,
                _ => return Err(format!("Unsupported subagent expansion budget: {budget}")),
            };
            let offset = match args.get("offset") {
                None => 0,
                Some(value) => value
                    .as_u64()
                    .filter(|_| !value.is_f64())
                    .and_then(|n| usize::try_from(n).ok())
                    .ok_or("offset must be a non-negative integer")?,
            };
            Call::Expand {
                id,
                section,
                budget,
                offset,
            }
        }
        "cancel_subagent" => {
            let id = task()?;
            let reason = match args.get("reason") {
                None => "Cancelled by user.".to_owned(),
                Some(Value::String(text)) if text.is_empty() => "Cancelled by user.".to_owned(),
                Some(Value::String(text)) => text.clone(),
                Some(_) => return Err("reason must be a string".into()),
            };
            Call::Cancel { id, reason }
        }
        other => return Err(format!("Unknown subagent tool: {other}")),
    })
}

/// What the parent model is told about each tool: its definition, the line
/// under "Available tools:" and its guidelines, in the reference's order.
pub fn definitions() -> Vec<(Value, &'static str, &'static [&'static str])> {
    let task = json!({
        "type": "object",
        "properties": {
            "taskId": {"type": "string", "description": "Subagent task id."},
            "timeoutSeconds": {
                "type": "number",
                "description": "Optional non-destructive observation timeout in seconds; expiry never cancels the child.",
            },
        },
        "required": ["taskId"],
        "additionalProperties": false,
    });
    vec![
        (
            json!({
                "name": "spawn_subagent",
                "description": "Spawn a delegated child coding agent for a bounded task. Returns child task id, role, status, summary, and lifecycle-visible result details. Choose this when you need the answer back within this turn and the work is bounded, such as searching, reading or reviewing: it costs no Git worktree and no separate terminal. Use handoff instead when the user will carry the work on themselves, and coordination_run instead for parallel file changes that must be reviewed before they land. When the user delegates a file, directory, report, or repo area, pass the user-provided target to the child without using parent tools to read, find, list, grep, or resolve that target first.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "role": {"type": "string", "description": "Short child-agent role name, e.g. reviewer or researcher."},
                        "goal": {
                            "type": "string",
                            "description": "Bounded coding objective for the child agent, including workspace artifacts when needed.",
                        },
                        "backend": {"type": "string", "description": "Subagent backend to use. Defaults to internal."},
                        "wait": {"type": "boolean", "description": "Wait for the child result before returning. Defaults to true."},
                        "timeoutSeconds": {
                            "type": "integer",
                            "description": "Hard child execution limit in seconds, measured from spawn (maximum 300).",
                        },
                        "contextPack": {"type": "string", "description": "Optional context to include in the child prompt."},
                    },
                    "required": ["role", "goal"],
                    "additionalProperties": false,
                },
            }),
            "Delegate bounded review, research, or implementation tasks to child subagents.",
            &[
                "Pass the user's exact delegated path or name directly to the child; do not inspect or resolve that target first with parent tools.",
                "Spawn independent children together with wait=false; collect every result and verify child evidence before finalizing.",
            ],
        ),
        (
            json!({
                "name": "wait_subagent",
                "description": "Observe an existing subagent task for a terminal result. A bounded observation timeout reports that the child is still running and never cancels it.",
                "parameters": task.clone(),
            }),
            "Wait for a delegated child task by task id.",
            &[],
        ),
        (
            json!({
                "name": "list_subagents",
                "description": "List delegated subagents and their current statuses.",
                "parameters": {"type": "object", "properties": {}, "additionalProperties": false},
            }),
            "Inspect active and completed child subagents.",
            &[],
        ),
        (
            json!({
                "name": "get_subagent_result",
                "description": "Return a completed subagent result if one is available.",
                "parameters": task,
            }),
            "Fetch a child subagent result by task id without blocking indefinitely.",
            &[],
        ),
        (
            json!({
                "name": "expand_subagent_result",
                "description": "Return a bounded, paged expansion from a completed child result pack without rereading the child-scoped files in the parent.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "taskId": {"type": "string", "description": "Completed child subagent task id."},
                        "section": {
                            "type": "string",
                            "description": "Child-owned section to expand: summary, final_response, tool_trace, files, errors, findings, or all.",
                        },
                        "budget": {"type": "string", "description": "Expansion budget: short, medium, or long. Defaults to medium."},
                        "offset": {"type": "integer", "description": "Character offset for paging long child output. Defaults to 0."},
                    },
                    "required": ["taskId"],
                    "additionalProperties": false,
                },
            }),
            "Expand a completed child result through the subagent boundary when its public summary is truncated.",
            &[
                "Use expand_subagent_result when a child summary is truncated or too short and more child-owned detail is needed.",
                "Prefer expand_subagent_result over parent read/bash/grep/find calls for files that were assigned to the child.",
                "Use the smallest useful section and budget; page with offset when the expansion is still truncated.",
            ],
        ),
        (
            json!({
                "name": "cancel_subagent",
                "description": "Cancel a delegated subagent task by task id.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "taskId": {"type": "string", "description": "Subagent task id."},
                        "reason": {"type": "string", "description": "Optional cancellation reason."},
                    },
                    "required": ["taskId"],
                    "additionalProperties": false,
                },
            }),
            "Cancel a child subagent that is no longer needed.",
            &[],
        ),
    ]
}

/// Python json.dumps(..., ensure_ascii=False, sort_keys=True) uses spaces.
fn render(value: &Value) -> String {
    fn encode(value: &Value) -> String {
        match value {
            Value::Object(map) => format!(
                "{{{}}}",
                map.iter()
                    .map(|(k, v)| format!("{}: {}", serde_json::to_string(k).unwrap(), encode(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Array(a) => format!("[{}]", a.iter().map(encode).collect::<Vec<_>>().join(", ")),
            _ => serde_json::to_string(value).unwrap(),
        }
    }
    encode(&crate::contracts::sorted(value))
}
