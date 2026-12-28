//! In-memory model of one parent session. The caller supplies the turn policy,
//! role ceilings and a cooperative backend for bounded execution.
use std::collections::{BTreeMap, BTreeSet};

#[cfg(feature = "coding")]
mod result;
#[cfg(feature = "coding")]
pub use result::Submission;
pub mod tools;

const SPAWNS_PER_TURN: usize = 3;
const MAX_THREADS: usize = 3;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Closed,
    DuplicateId,
    DuplicateSpawn,
    TurnLimit,
    Capacity,
    Unknown,
    Invalid,
    Depth,
    Timeout,
    Disabled,
    UnregisteredBackend,
}
pub struct Tool<'a> {
    pub name: &'a str,
    pub effects: &'a [&'a str],
}
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct Trace {
    pub args: String,
    pub result: String,
}
pub struct Preview {
    pub status: Status,
    pub summary: String,
    pub trace: Vec<Trace>,
    pub trace_count: usize,
}
#[derive(Clone, Copy)]
pub enum Budget {
    Short,
    Medium,
    Long,
}
pub enum Section {
    Summary,
    FinalResponse,
}
pub struct Page {
    pub text: String,
    pub next: Option<usize>,
    pub total: usize,
}
#[derive(serde::Serialize, serde::Deserialize)]
pub struct Output {
    pub trace: Vec<Trace>,
    pub response: String,
    pub failed: bool,
    pub backend: String,
    pub role: String,
    pub id: String,
    pub summary: String,
}
impl Output {
    pub fn new(id: &str, role: &str, summary: &str) -> Self {
        Self {
            trace: vec![],
            response: String::new(),
            failed: false,
            backend: "internal".into(),
            role: role.into(),
            id: id.into(),
            summary: summary.into(),
        }
    }
}
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum Status {
    Running,
    Completed,
    Failed,
    Cancelled,
    Timeout,
}
pub struct Task {
    busy: bool,
    remaining: u32,
    status: Status,
    output: Option<Output>,
    pub role: String,
    pub seconds: u32,
    pub tools: Vec<String>,
}
#[derive(Clone, Copy)]
pub struct Request<'a> {
    pub context: &'a str,
    pub depth: u32,
    pub seconds: u32,
    pub role_seconds: u32,
    pub parent: &'a [Tool<'a>],
    pub tools: Option<&'a [&'a str]>,
    pub effects: Option<&'a [&'a str]>,
    pub id: &'a str,
    pub role: &'a str,
    pub goal: &'a str,
    pub backend: &'a str,
    /// A role definition can only narrow the active parent grant. An
    /// empty active list gives no tools, even if the role omits its list.
    pub active: Option<&'a [String]>,
}
impl<'a> Request<'a> {
    fn allowed_tools(&self) -> Vec<String> {
        let mut tools = Vec::new();
        // subagent_roles.py:109-136 preserves the active parent's order.
        let mut consider = |tool: &Tool<'_>| {
            if matches!(
                tool.name,
                "spawn_subagent"
                    | "wait_subagent"
                    | "list_subagents"
                    | "get_subagent_result"
                    | "expand_subagent_result"
                    | "cancel_subagent"
            ) || tool.effects.is_empty()
            {
                return;
            }
            if self.tools.is_some_and(|names| !names.contains(&tool.name))
                || self
                    .effects
                    .is_some_and(|allowed| tool.effects.iter().any(|e| !allowed.contains(e)))
            {
                return;
            }
            if !tools.iter().any(|name| name == tool.name) {
                tools.push(tool.name.to_owned());
            }
        };
        if let Some(active) = self.active {
            for name in active {
                if let Some(tool) = self.parent.iter().find(|tool| tool.name == name) {
                    consider(tool);
                }
            }
        } else {
            self.parent.iter().for_each(consider);
        }
        tools
    }

    pub fn new(id: &'a str, role: &'a str, goal: &'a str) -> Self {
        Self {
            context: "",
            depth: 1,
            seconds: 300,
            role_seconds: 1800,
            parent: &[],
            tools: None,
            effects: None,
            id,
            role,
            goal,
            backend: "internal",
            active: None,
        }
    }
}

pub struct Observation {
    pub timed_out: bool,
    pub status: Status,
}
/// Task identities and terminal results are scoped to this parent.
pub struct Session {
    closed: bool,
    stops: Vec<(String, Status)>,
    enabled: bool,
    signatures: BTreeSet<(String, String, String)>,
    tasks: BTreeMap<String, Task>,
}
impl Session {
    pub fn new(enabled: bool) -> Self {
        Self {
            closed: false,
            stops: Vec::new(),
            enabled,
            signatures: BTreeSet::new(),
            tasks: BTreeMap::new(),
        }
    }
    pub fn task(&self, id: &str) -> Option<&Task> {
        self.tasks.get(id)
    }
    pub fn active(&self) -> usize {
        self.tasks.values().filter(|t| t.busy).count()
    }
    /// Reset only the turn budget. Unfinished backends still hold their slots.
    pub fn begin_turn(&mut self, enabled: bool) {
        self.enabled = enabled;
        self.signatures.clear();
    }
    pub fn preview(&self, id: &str) -> Result<Preview, Error> {
        let task = self.task(id).ok_or(Error::Unknown)?;
        let output = task.output.as_ref().ok_or(Error::Unavailable)?;
        Ok(Preview {
            summary: bounded(output.summary.trim(), 1000, 18, "\n... [truncated]"),
            status: task.status,
            trace: output.trace[output.trace.len().saturating_sub(3)..]
                .iter()
                .map(|entry| Trace {
                    args: preview_text(&entry.args, 80),
                    result: preview_text(&entry.result, 120),
                })
                .collect(),
            trace_count: output.trace.len(),
        })
    }
    /// Offsets count Unicode scalar values, as in the Python reference.
    pub fn expand(
        &self,
        id: &str,
        section: Section,
        budget: Budget,
        offset: usize,
    ) -> Result<Page, Error> {
        let output = self
            .task(id)
            .ok_or(Error::Unknown)?
            .output
            .as_ref()
            .ok_or(Error::Unavailable)?;
        let source = match section {
            Section::FinalResponse if !output.response.is_empty() => &output.response,
            _ => &output.summary,
        }
        .trim();
        let limit = match budget {
            Budget::Short => 1200,
            Budget::Medium => 6000,
            Budget::Long => 12000,
        };
        let total = source.chars().count();
        let end = offset.saturating_add(limit);
        Ok(Page {
            text: source.chars().skip(offset).take(limit).collect(),
            next: (end < total).then_some(end),
            total,
        })
    }
    pub fn stops(&self) -> &[(String, Status)] {
        &self.stops
    }
    /// Observe a zero-duration wait without advancing simulated time.
    pub fn observe(&self, id: &str) -> Result<Observation, Error> {
        let status = self.task(id).ok_or(Error::Unknown)?.status;
        Ok(Observation {
            status,
            timed_out: status == Status::Running,
        })
    }
    /// Poll once, forwarding a parent abort to a still-running child.
    pub fn wait(&mut self, id: &str, abort: bool) -> Result<Status, Error> {
        if abort {
            return self.cancel(id);
        }
        Ok(self.observe(id)?.status)
    }
    /// Advance execution deadlines by this many simulated seconds.
    pub fn advance(&mut self, seconds: u32) {
        for (id, task) in &mut self.tasks {
            if task.status == Status::Running {
                task.remaining = task.remaining.saturating_sub(seconds);
                if task.remaining == 0 {
                    task.settle(id, Status::Timeout, &mut self.stops);
                }
            }
        }
    }
    pub fn shutdown(&mut self) {
        self.closed = true;
        for (id, task) in &mut self.tasks {
            task.settle(id, Status::Cancelled, &mut self.stops);
        }
    }
    pub fn cancel(&mut self, id: &str) -> Result<Status, Error> {
        let task = self.tasks.get_mut(id).ok_or(Error::Unknown)?;
        task.settle(id, Status::Cancelled, &mut self.stops);
        Ok(task.status)
    }
    /// The execution deadline passed in real time. A backend that is still
    /// running keeps its slot until it returns.
    pub fn expire(&mut self, id: &str) -> Result<Status, Error> {
        let task = self.tasks.get_mut(id).ok_or(Error::Unknown)?;
        task.settle(id, Status::Timeout, &mut self.stops);
        Ok(task.status)
    }
    /// Only a backend return releases capacity, even after cancellation.
    pub fn finish(&mut self, id: &str, output: Output) -> Result<(), Error> {
        let task = self.tasks.get_mut(id).ok_or(Error::Unknown)?;
        task.busy = false;
        if task.status == Status::Running {
            let mismatch = if output.id != id {
                Some(("task_id", &output.id))
            } else if output.backend != "internal" {
                Some(("backend", &output.backend))
            } else if output.role != task.role {
                Some(("role", &output.role))
            } else {
                None
            };
            if let Some((field, value)) = mismatch {
                task.output = Some(Output::new(
                    id,
                    &task.role,
                    &format!(
                        "Subagent backend failed: Subagent backend returned mismatched {field}: {value}"
                    ),
                ));
                task.settle(id, Status::Failed, &mut self.stops);
            } else {
                let status = if output.failed {
                    Status::Failed
                } else {
                    Status::Completed
                };
                task.output = Some(output);
                task.settle(id, status, &mut self.stops);
            }
        }
        Ok(())
    }
    fn admission(&self, req: Request<'_>) -> Result<(String, (String, String, String)), Error> {
        if self.closed {
            return Err(Error::Closed);
        }
        if !self.enabled {
            return Err(Error::Disabled);
        }
        if req.backend != "internal" {
            return Err(Error::UnregisteredBackend);
        }
        let role = req
            .role
            .split(|c: char| c.is_whitespace() || matches!(c, '_' | '-'))
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("-");
        if !identifier(req.id) || !identifier(&role) || req.goal.trim().is_empty() {
            return Err(Error::Invalid);
        }
        if req.depth != 1 {
            return Err(Error::Depth);
        }
        if !(1..=300).contains(&req.seconds) || req.role_seconds == 0 {
            return Err(Error::Timeout);
        }
        let normalize = |s: &str| {
            s.split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_lowercase()
        };
        let signature = (
            role.to_lowercase(),
            normalize(req.goal),
            normalize(req.context),
        );
        if self.signatures.contains(&signature) {
            return Err(Error::DuplicateSpawn);
        }
        if self.signatures.len() >= SPAWNS_PER_TURN {
            return Err(Error::TurnLimit);
        }
        Ok((role, signature))
    }

    pub fn spawn(&mut self, req: Request<'_>) -> Result<(), Error> {
        let (role, signature) = self.admission(req)?;
        if self.tasks.contains_key(req.id) {
            return Err(Error::DuplicateId);
        }
        if self.active() >= MAX_THREADS {
            return Err(Error::Capacity);
        }
        self.signatures.insert(signature);
        let seconds = req.seconds.min(req.role_seconds);
        let tools = req.allowed_tools();
        self.tasks.insert(
            req.id.into(),
            Task {
                busy: true,
                remaining: seconds,
                status: Status::Running,
                output: None,
                role,
                seconds,
                tools,
            },
        );
        Ok(())
    }
}
fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
}
impl Task {
    fn settle(&mut self, id: &str, status: Status, stops: &mut Vec<(String, Status)>) {
        if self.status == Status::Running {
            if matches!(status, Status::Cancelled | Status::Timeout) {
                self.output = Some(Output::new(
                    id,
                    &self.role,
                    if status == Status::Cancelled {
                        "Subagent cancelled."
                    } else {
                        "Subagent timed out."
                    },
                ));
            }
            self.status = status;
            stops.push((id.into(), status));
        }
    }
}
fn bounded(text: &str, limit: usize, reserve: usize, suffix: &str) -> String {
    if text.chars().nth(limit).is_none() {
        return text.into();
    }
    let start: String = text.chars().take(limit - reserve).collect();
    start.trim_end().to_owned() + suffix
}
fn preview_text(text: &str, limit: usize) -> String {
    bounded(text.replace('\n', " ").trim(), limit, 3, "...")
}

/// Untrusted model arguments, separate from the parent's admission policy.
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ModelArgs {
    role: String,
    goal: String,
    backend: Option<String>,
    timeout_seconds: Option<u32>,
    #[serde(default)]
    context_pack: String,
    #[serde(default = "default_wait")]
    pub wait: bool,
}
fn default_wait() -> bool {
    true
}

impl ModelArgs {
    pub fn request<'a>(&'a self, id: &'a str) -> Request<'a> {
        let mut request = Request::new(id, &self.role, &self.goal);
        request.context = &self.context_pack;
        if let Some(backend) = &self.backend {
            request.backend = backend;
        }
        if let Some(seconds) = self.timeout_seconds {
            request.seconds = seconds;
        }
        request
    }
}

impl Session {
    /// Admit serially under the existing role and turn budgets, then join in
    /// request order. Backends must poll stop during blocking operations.
    pub fn run_batch(
        &mut self,
        jobs: &[Request],
        abort: &std::sync::atomic::AtomicBool,
        backend: impl Fn(&str, &Task, &dyn Fn() -> bool) -> Output + Sync,
    ) -> Vec<Result<Status, Error>> {
        use std::{
            sync::atomic::Ordering,
            time::{Duration, Instant},
        };
        let mut results = Vec::with_capacity(jobs.len());
        let mut accepted = Vec::new();
        for (index, &request) in jobs.iter().enumerate() {
            if abort.load(Ordering::SeqCst) {
                results.push(Ok(Status::Cancelled));
                continue;
            }
            results.push(self.spawn(request).map(|()| {
                accepted.push((index, request.id));
                Status::Running
            }));
        }
        let session = &*self;
        let backend = &backend;
        let settled = std::thread::scope(|scope| {
            let mut threads = Vec::new();
            for (index, id) in accepted {
                let task = &session.tasks[id];
                let worker = std::thread::Builder::new().spawn_scoped(scope, move || {
                    let start = Instant::now();
                    let expired = || start.elapsed() >= Duration::from_secs(task.seconds.into());
                    let stop = || abort.load(Ordering::SeqCst) || expired();
                    if stop() {
                        return (None, Status::Cancelled);
                    }
                    let output = backend(id, task, &stop);
                    let status = if abort.load(Ordering::SeqCst) {
                        Status::Cancelled
                    } else if expired() {
                        Status::Timeout
                    } else {
                        Status::Completed
                    };
                    (Some(output), status)
                });
                threads.push((index, id, worker));
            }
            threads
                .into_iter()
                .map(|(i, id, worker)| {
                    let result = worker
                        .ok()
                        .and_then(|handle| handle.join().ok())
                        .unwrap_or((None, Status::Failed));
                    (i, id, result)
                })
                .collect::<Vec<_>>()
        });
        for (index, id, (output, status)) in settled {
            let task = self.tasks.get_mut(id).expect("admitted task");
            if matches!(status, Status::Timeout | Status::Cancelled) {
                task.settle(id, status, &mut self.stops);
            }
            let output = output.unwrap_or_else(|| {
                let mut failed = Output::new(id, &task.role, "Subagent execution failed");
                failed.failed = true;
                failed
            });
            results[index] = self
                .finish(id, output)
                .and_then(|_| self.observe(id).map(|r| r.status));
        }
        results
    }

    /// Immutable, parent-scoped result transport in a host-owned private DB.
    pub fn archive(&self, db: &rusqlite::Connection, parent: &str, id: &str) -> Result<(), Error> {
        if parent.trim().is_empty() {
            return Err(Error::Invalid);
        }
        let output = self
            .task(id)
            .ok_or(Error::Unknown)?
            .output
            .as_ref()
            .ok_or(Error::Unavailable)?;
        let bytes = serde_json::to_vec(output).map_err(|_| Error::Invalid)?;
        if bytes.len() > 1 << 20 {
            return Err(Error::Capacity);
        }
        db.execute_batch("CREATE TABLE IF NOT EXISTS delegation_results(parent TEXT NOT NULL,id TEXT NOT NULL,payload BLOB NOT NULL,PRIMARY KEY(parent,id))").map_err(|_|Error::Unavailable)?;
        let added = db
            .execute(
                "INSERT OR IGNORE INTO delegation_results VALUES(?,?,?)",
                rusqlite::params![parent, id, bytes],
            )
            .map_err(|_| Error::Unavailable)?;
        if added==0 && !db.query_row("SELECT EXISTS(SELECT 1 FROM delegation_results WHERE parent=? AND id=? AND payload=?)",rusqlite::params![parent,id,bytes],|r|r.get::<_,bool>(0)).map_err(|_|Error::Unavailable)?{return Err(Error::DuplicateId)}
        Ok(())
    }
    pub fn restore_result(
        db: &rusqlite::Connection,
        parent: &str,
        id: &str,
    ) -> Result<Output, Error> {
        let bytes:Vec<u8>=db.query_row("SELECT payload FROM delegation_results WHERE parent=? AND id=? AND length(payload)<=1048576",rusqlite::params![parent,id],|r|r.get(0)).map_err(|_|Error::Unknown)?;
        let output: Output = serde_json::from_slice(&bytes).map_err(|_| Error::Invalid)?;
        if output.id != id || output.backend != "internal" || !identifier(&output.role) {
            return Err(Error::Invalid);
        }
        Ok(output)
    }
}
