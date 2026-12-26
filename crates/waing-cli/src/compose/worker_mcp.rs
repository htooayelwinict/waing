//! A host handoff supplies a ceiling for one child. Never derive this from a
//! prompt, model arguments, a skill, or a raw "mcp" entry in allowedTools.
use super::{Asking, Bound, Family, Panel, PolicySource};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex, RwLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant};
use waing_host::{
    delegation::{Output, Request, Session, Status, Tool, tools::{Artifacts, BackendError, Finished, Job, ResultMode}},
    integrations::proxy::{Answer, Proxy},
    r#loop::ToolResult,
    policy::{self, Scope},
};

pub(crate) struct Worker {
    proxy: Mutex<Proxy>,
    parent: Arc<RwLock<Bound>>,
    policy: PolicySource,
    generation: Weak<()>,
    lease: waing_host::ToolLease,
    revoke: waing_host::integrations::Revocation,
    control: Option<Arc<Control>>,
}

fn denied() -> BackendError {
    BackendError::Session("Worker MCP unavailable".into())
}

/// This held caller uses the host admission rules, with host-assigned IDs.
/// The general subagent tools have no access to this queue or its grants.
pub(super) struct Admission(Mutex<Queue>);

struct Queue {
    session: Session,
    authority: Option<Arc<()>>,
    parent: Weak<()>,
}

impl Default for Admission {
    fn default() -> Self {
        Self(Mutex::new(Queue { session: Session::new(false), authority: None, parent: Weak::new() }))
    }
}

/// A turn owns the right to issue configured grants. Finishing an earlier
/// turn cannot retire its successor or release unfinished backend slots.
pub(super) struct WorkerTurn {
    workers: Arc<Admission>,
    authority: Weak<()>,
}

impl Drop for WorkerTurn {
    fn drop(&mut self) {
        if let Ok(mut state) = self.workers.0.lock()
            && state.authority.as_ref().is_some_and(|a| self.authority.ptr_eq(&Arc::downgrade(a)))
        {
            state.authority = None;
        }
    }
}

/// Python WorkerDispatch requires the configured coordinator. Merely offering
/// the MCP client does not make a session a delegator. Until both dispatchers
/// share a budget they cannot be enabled together.
pub(super) fn configured_offer(names: &[String], prompt: &str) -> bool {
    let has = |name: &str| names.iter().any(|n| n == name);
    has("mcp") && has("waing_worker") && !has("spawn_subagent")
        && !crate::features::subagents::rejects(prompt)
}

impl Panel {
    pub(super) fn begin_workers(&self, enabled: bool) -> Option<WorkerTurn> {
        // The lock order is the same as grant(). Never hold either across I/O.
        let current = self.current.read().ok()?;
        let mut state = self.workers.0.lock().ok()?;
        state.authority = None;
        let parent = current.as_ref().filter(|p| enabled && !p.lease.revoked());
        state.session.begin_turn(parent.is_some());
        state.parent = Arc::downgrade(&parent?.generation);
        let authority = Arc::new(());
        let turn = WorkerTurn { workers: self.workers.clone(), authority: Arc::downgrade(&authority) };
        state.authority = Some(authority);
        Some(turn)
    }
}

impl Admission {
    #[cfg(test)]
    pub(super) fn active(&self) -> usize {
        self.0.lock().unwrap().session.active()
    }

    fn admit(&self, job: &Job, control: &Control) -> Result<Job, BackendError> {
        let policy = job.policy.as_deref().ok_or_else(denied)?;
        let names = policy.tools.as_deref().ok_or_else(denied)?;
        let effects = policy.effects.as_deref().ok_or_else(denied)?;
        let declared: Vec<_> = crate::features::mcp::EFFECTS.iter().map(|e| e.name()).collect();
        // No typed capture or artifact publication is authorized by this handoff.
        if job.role != "worker" || policy.reviewer || job.seconds > policy.seconds
            || job.tools.len() != 1 || job.tools[0] != "mcp"
            || !names.contains(&job.tools[0]) || !policy.active.contains(&job.tools[0])
            || !declared.iter().all(|e| effects.iter().any(|name| name == *e))
            || job.submission.is_some() || policy.result != ResultMode::Final(None)
            || policy.artifacts != Artifacts::None
        {
            return Err(denied());
        }
        let tools: Vec<_> = names.iter().map(String::as_str).collect();
        let allowed: Vec<_> = effects.iter().map(String::as_str).collect();
        let parent = [Tool { name: "mcp", effects: &declared }];
        let mut request = Request::new(&job.id, &job.role, &job.goal);
        request.context = &job.context;
        request.seconds = job.seconds;
        request.role_seconds = policy.seconds;
        request.active = Some(&policy.active);
        request.tools = Some(&tools);
        request.effects = Some(&allowed);
        request.parent = &parent;
        if control.stopped() { return Err(denied()); }
        let mut state = self.0.lock().map_err(|_| denied())?;
        if control.authority.strong_count() == 0 { return Err(denied()); }
        state.session.spawn(request).map_err(|_| denied())?;
        let task = state.session.task(&job.id).ok_or_else(denied)?;
        Ok(Job {
            id: job.id.clone(), role: task.role.clone(), seconds: task.seconds,
            tools: task.tools.clone(), context: job.context.clone(), goal: job.goal.clone(),
            policy: job.policy.clone(), submission: None,
        })
    }

    fn stop(&self, id: &str, timeout: bool) {
        if let Ok(mut state) = self.0.lock() {
            if timeout { let _ = state.session.expire(id); } else { let _ = state.session.cancel(id); }
        }
    }

    fn finish(&self, id: &str, failed: bool) -> Result<(), BackendError> {
        let mut state = self.0.lock().map_err(|_| denied())?;
        let mut output = Output::new(id, "worker", "");
        output.failed = failed;
        state.session.finish(id, output).map_err(|_| denied())?;
        match state.session.observe(id).map_err(|_| denied())?.status {
            Status::Completed | Status::Failed => Ok(()),
            _ => Err(denied()),
        }
    }
}

struct Control {
    deadline: Instant,
    cancelled: AtomicBool,
    stop: Arc<dyn Fn() -> bool + Send + Sync>,
    lease: waing_host::ToolLease,
    generation: Weak<()>,
    authority: Weak<()>,
}

/// Unused admission authority ends with this call, even on early return.
struct Execution(Arc<Control>);
impl Drop for Execution {
    fn drop(&mut self) {
        self.0.cancelled.store(true, Ordering::SeqCst);
    }
}

impl Control {
    fn stopped(&self) -> bool {
        if self.cancelled.load(Ordering::SeqCst) { return true; }
        if Instant::now() >= self.deadline || (self.stop)()
            || self.lease.revoked() || self.generation.strong_count() == 0
            || self.authority.strong_count() == 0
        {
            self.cancelled.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }
}

/// An owned, single-use ceiling bound to the originating parent and task.
/// A child has access to the panel, never the parent's Asking guard.
pub(crate) struct Grant {
    generation: Weak<()>,
    task: String,
    servers: Value,
    control: Arc<Control>,
}

#[cfg(test)]
impl Grant {
    pub(super) fn retired(&self) -> bool {
        self.control.stopped()
    }
}

impl Asking {
    /// WP10b admission for a configured, already-approved worker job. The
    /// caller must own the running parent guard, not just a feature's Chat.
    /// No ordinary role file, prompt or subagent tool receives this handle.
    /// The cancellation check must be nonblocking, including on transport I/O.
    pub(super) fn run_configured_worker(
        &self,
        turn: &WorkerTurn,
        child: &super::Child,
        job: &Job,
        approved: &Value,
        stop: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Finished, BackendError> {
        if stop() || !(1..=300).contains(&job.seconds) {
            return Err(denied());
        }
        let grant = self.grant(&job.id, approved, job.seconds, Arc::new(stop)).ok_or_else(denied)?;
        let control = grant.control.clone();
        if !turn.authority.ptr_eq(&control.authority) || !Arc::ptr_eq(&self.panel.workers, &turn.workers) {
            return Err(denied());
        }
        let ask = self.panel.asker().ok_or_else(denied)?;
        let task = self.panel.workers.admit(job, &control)?;
        let _execution = Execution(control.clone());
        let admission = self.panel.workers.clone();
        // The decision is one-shot for this task and ceiling. Never expose
        // the goal or context to the approval log. Each actual call still
        // requires its own exact-call decision from the live panel.
        let intent = policy::fingerprint(&json!([task.id, task.role, task.goal, task.context,
            task.seconds, task.tools, task.policy.as_ref().map(|p| &p.context)]));
        let arguments = json!({"operation":"delegate","servers":approved,
            "task":task.id,"seconds":task.seconds,"intent":intent});
        let fingerprint = policy::fingerprint(&arguments);
        let call = json!({"name":"mcp","arguments":arguments});
        if control.stopped() || !matches!(ask(&call, &fingerprint, &task.id, true), Some(Scope::Once))
            || control.stopped() || !self.panel.asker().is_some_and(|current| Arc::ptr_eq(&ask, &current))
        {
            admission.finish(&task.id, true)?;
            return Err(denied());
        }
        let child = child.clone();
        let monitor = control.clone();
        let (done, result) = std::sync::mpsc::channel();
        let started = std::thread::Builder::new().name("waing-configured-worker".into()).spawn(move || {
            let halt = monitor.clone();
            let halted = move || halt.stopped();
            let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if halted() { return Err(denied()); }
                crate::features::subagents::run_job(&child, &task, Some(grant), &halted)
            })).unwrap_or_else(|_| Err(denied()));
            if monitor.stopped() {
                admission.stop(&task.id, Instant::now() >= monitor.deadline);
            }
            // Only the returning backend releases its slot, even if its caller
            // has already left on timeout or cancellation.
            let settled = admission.finish(&task.id, outcome.is_err());
            let _ = done.send(settled.and(outcome));
        });
        if started.is_err() {
            self.panel.workers.finish(&job.id, true)?;
            return Err(denied());
        }
        loop {
            if control.stopped() {
                self.panel.workers.stop(&job.id, Instant::now() >= control.deadline);
                return Err(denied());
            }
            let left = control.deadline.saturating_duration_since(Instant::now());
            match result.recv_timeout(left.min(Duration::from_millis(25))) {
                Ok(outcome) if !control.stopped() => return outcome,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                _ => return Err(denied()),
            }
        }
    }

    #[cfg(test)]
    pub(super) fn worker_grant(&self, task: &str, servers: &Value) -> Option<Grant> {
        self.grant(task, servers, 30, Arc::new(|| false))
    }

    fn grant(&self, task: &str, servers: &Value, seconds: u32,
        stop: Arc<dyn Fn() -> bool + Send + Sync>) -> Option<Grant> {
        let current = self.panel.current.read().ok()?;
        let panel = current.as_ref()?;
        if task.trim().is_empty() || panel.lease.revoked()
            || !self.generation.ptr_eq(&Arc::downgrade(&panel.generation))
            || !servers.as_object().is_some_and(|map| !map.is_empty())
        {
            return None;
        }
        let queue = self.panel.workers.0.lock().ok()?;
        if !queue.parent.ptr_eq(&self.generation) {
            return None;
        }
        let control = Arc::new(Control {
            deadline: Instant::now() + Duration::from_secs(seconds.into()),
            cancelled: AtomicBool::new(false),
            stop,
            generation: self.generation.clone(),
            lease: panel.lease.clone(),
            authority: Arc::downgrade(queue.authority.as_ref()?),
        });
        Some(Grant { generation: self.generation.clone(), task: task.to_owned(), servers: servers.clone(), control })
    }
}

fn active(parent: &RwLock<Bound>, policy: &PolicySource) -> bool {
    policy.current() && offered(parent)
}

// The transport checks this predicate during I/O. Never wait for a reload
// holding the parent write lock or read settings files on its I/O thread.
fn offered(parent: &RwLock<Bound>) -> bool {
    let Ok(bound) = parent.try_read() else {
        return false;
    };
    let Ok(offer) = bound.turn.try_read() else {
        return false;
    };
    offer
        .as_ref()
        .map_or(&bound.parent, |o| &o.names)
        .iter()
        .any(|name| name == "mcp")
}

impl Family {
    pub(super) fn admit_worker_mcp(&self, parent: &Proxy, task: &str, grant: Grant) -> Result<Worker, String> {
        if grant.task != task || grant.control.stopped() {
            return Err("Worker MCP unavailable".into());
        }
        let worker = self.export_worker(parent, &grant.servers, Some(grant.control))?;
        if !grant.generation.ptr_eq(&worker.generation) || !worker.current() {
            return Err("Worker MCP unavailable".into());
        }
        Ok(worker)
    }

    /// Only the parent host may supply the configured proxy and approved ceiling.
    #[cfg(test)]
    pub(super) fn worker_mcp(&self, parent: &Proxy, servers: &Value) -> Result<Worker, String> {
        self.export_worker(parent, servers, None)
    }

    fn export_worker(&self, parent: &Proxy, servers: &Value, control: Option<Arc<Control>>) -> Result<Worker, String> {
        if !active(&self.given, &self.policy_source) {
            return Err("Parent MCP unavailable".into());
        }
        let (generation, lease) = {
            let panel = self.panel.current.read().map_err(|_| "Parent MCP unavailable")?;
            let current = panel.as_ref().filter(|p| !p.lease.revoked()).ok_or("Parent MCP unavailable")?;
            (Arc::downgrade(&current.generation), current.lease.clone())
        };
        let request = json!({"servers":servers, "require_discovered":true});
        let (owner, session) = (generation.clone(), lease.clone());
        let offer = self.given.clone();
        let halt = control.clone();
        let proxy = parent.export_for_worker(&request)?
            .retire_when(move || owner.strong_count() == 0 || session.revoked() || !offered(&offer)
                || halt.as_ref().is_some_and(|c| c.stopped()));
        Ok(Worker {
            control,
            revoke: proxy.revocation(),
            proxy: Mutex::new(proxy),
            generation,
            lease,
            parent: self.given.clone(),
            policy: self.policy_source.clone(),
        })
    }
}

impl Worker {
    pub(super) fn current(&self) -> bool {
        if self.generation.strong_count() == 0 || self.lease.revoked()
            || self.control.as_ref().is_some_and(|c| c.stopped())
            || !active(&self.parent, &self.policy)
        {
            self.revoke.revoke();
        }
        !self.revoke.revoked()
    }

    pub(super) fn call(&self, args: &Value, abort: &AtomicBool) -> Answer {
        let mut proxy = self.proxy.lock().unwrap_or_else(|err| err.into_inner());
        if self.current() && !abort.load(Ordering::SeqCst) {
            let answer = proxy.call(args, abort);
            if self.current() && !abort.load(Ordering::SeqCst) {
                return answer;
            }
        }
        self.revoke.revoke();
        Answer {
            text: "Worker MCP permission expired".into(),
            blocks: None,
            is_error: true,
            details: None,
        }
    }

    pub(super) fn execute(
        &self,
        panel: &Panel,
        child: &str,
        call: &Value,
        abort: &AtomicBool,
    ) -> ToolResult {
        // Approval is per dispatch. Do not cache an answer across tasks or
        // servers. A closed panel or a replacement panel cancels the decision.
        let denied = || ToolResult::Error("Worker MCP approval unavailable".into());
        let Some(ask) = panel.asker() else {
            return denied();
        };
        let args = &call["arguments"];
        if !self.current()
            || abort.load(Ordering::SeqCst)
            || !matches!(
                ask(call, &policy::fingerprint(args), child, true),
                Some(Scope::Once)
            )
            || !panel
                .asker()
                .is_some_and(|current| Arc::ptr_eq(&current, &ask))
        {
            return denied();
        }
        let answer = self.call(args, abort);
        if answer.is_error || answer.blocks.is_some() {
            return ToolResult::Error(answer.text);
        }
        match answer.details {
            Some(details) => ToolResult::Detailed {
                text: answer.text,
                details,
                terminate: false,
            },
            None => ToolResult::Success {
                text: answer.text,
                terminate: false,
            },
        }
    }
}
