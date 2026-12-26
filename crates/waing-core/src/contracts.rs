use serde::{Deserialize, Serialize};
use serde_json::Value;
pub const TITLE: &str = "Waing";
pub const CLI: &str = "waing";
pub use waing_ai::{Message, Usage};

#[derive(Default)]
pub struct StreamProtocol {
    started: bool,
    terminal: bool,
}
impl StreamProtocol {
    pub fn accept(&mut self, e: &str) -> Result<(), String> {
        if self.terminal {
            return Err("event emitted after terminal event".into());
        }
        match e {
            "start" if self.started => return Err("duplicate start event".into()),
            "start" => self.started = true,
            "done" | "error" => self.terminal = true,
            "text_start" | "text_delta" | "text_end" | "thinking_start" | "thinking_delta"
            | "thinking_end" | "toolcall_start" | "toolcall_delta" | "toolcall_end"
                if !self.started =>
            {
                return Err(format!("{e} event emitted before start event"));
            }
            _ => {}
        }
        Ok(())
    }
}

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};
#[path = "queued_cancel.rs"]
mod queued_cancel;
pub use queued_cancel::CancelRefusal;
#[path = "journal.rs"]
mod journal;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum GenerationStart {
    Create,
    Resume,
    Interrupted,
}
macro_rules! ids {
    ($($id:ident),*) => {
        $(
            #[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Serialize, Deserialize)]
            pub struct $id(String);

            impl $id {
                pub fn new(s: &str) -> Result<Self, Error> {
                    if s.is_empty() || s.len() > 128 || s.contains(char::from(0)) {
                        return Err(Error::Invalid);
                    }
                    Ok(Self(s.into()))
                }

                pub fn as_str(&self) -> &str {
                    &self.0
                }
            }
        )*
    };
}
ids!(SessionId, OperationId, DecisionId, SnapshotId);
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    Invalid,
    IncompatibleVersion,
    Unsupported,
    OperationConflict,
    Gap(SnapshotId),
    Revoked,
    Closing,
    Closed,
    Fenced,
    Expired,
    UnknownSession,
    UnknownOperation,
    UnknownDecision,
    AlreadyExists,
    FrameTooLarge,
    QueueFull,
    Unavailable,
}
#[derive(Clone, Debug, PartialEq, Eq, Ord, PartialOrd, Serialize, Deserialize)]
pub struct SessionKey {
    pub id: SessionId,
    pub generation: u64,
}
#[derive(Clone, Debug)]
pub enum SessionSpec {
    Create(SessionKey),
    Resume(SessionKey),
}
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Capability {
    Prompt,
    Continuation,
    Steering,
    Decisions,
    Cancel,
    Replay,
    Execution,
}
#[derive(Clone, Debug)]
pub struct Config {
    pub version: (u16, u16),
    pub principal: String,
    pub policy_revision: u64,
    pub required: Vec<Capability>,
}
#[derive(Clone, Debug, Serialize)]
pub enum Turn {
    Prompt { text: String, images: Vec<String> },
    Continuation,
    Steering(String),
}
#[derive(Clone, Debug, Serialize)]
pub struct TurnRequest {
    pub operation: OperationId,
    pub turn: Turn,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Default, Deserialize)]
pub struct Cursor(pub u64);
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub operation: OperationId,
    pub cursor: Cursor,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OperationState {
    Absent,
    Admitted(Receipt),
    Running,
    Terminal { result: String, cursor: Cursor },
    Uncertain,
}
#[derive(Clone, Debug)]
pub enum Observation {
    Running,
    Settled(String),
    Uncertain,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EventKind {
    Accepted,
    Running,
    Settled,
    Uncertain,
    CancelRequested,
    DecisionRequested,
    DecisionConsumed,
    DecisionRejected,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// A large terminal body is retrieved by operation and cursor via lookup.
    #[serde(default)]
    pub result_in_lookup: bool,
    pub cursor: Cursor,
    pub operation: OperationId,
    pub kind: EventKind,
    pub payload: String,
}
pub type EventStream = std::vec::IntoIter<Result<Event, Error>>;
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Decision {
    pub id: DecisionId,
    pub operation: OperationId,
    pub arguments_digest: [u8; 32],
    pub policy_revision: u64,
    pub allow: bool,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DecisionState {
    Pending,
    Consumed,
    Rejected,
    Expired,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeToken {
    key: SessionKey,
    after: Cursor,
    expires: u64,
    end: Cursor,
    epoch: u64,
    policy: u64,
    identity: Arc<()>,
    pending: Vec<DecisionId>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ResumeSnapshot {
    pub prefix: Vec<Event>,
    pub pending: Vec<DecisionId>,
    pub capabilities: Vec<Capability>,
    pub policy_revision: u64,
    pub next: Cursor,
    pub continuation: Option<ResumeToken>,
}

use sha2::{Digest, Sha256};
const CAPABILITIES: &[Capability] = &[
    Capability::Prompt,
    Capability::Continuation,
    Capability::Steering,
    Capability::Decisions,
    Capability::Cancel,
    Capability::Replay,
];
pub(crate) use waing_ai::media::FRAME;
const PAGE: usize = 64;
const MAX_PENDING: usize = 32;
/// The same value with the keys of every object sorted, so that a digest over
/// it does not depend on the order in which the value was built or received.
#[doc(hidden)]
pub fn sorted(value: &Value) -> Value {
    let mut value = value.clone();
    value.sort_all_objects();
    value
}
fn encoded(value: &impl Serialize) -> Result<Vec<u8>, Error> {
    let bytes = serde_json::to_vec(value).map_err(|_| Error::Invalid)?;
    if bytes.len() > FRAME {
        Err(Error::FrameTooLarge)
    } else {
        Ok(bytes)
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Operation {
    #[serde(skip)]
    abort: Option<Arc<std::sync::atomic::AtomicBool>>,
    context: Option<Value>,
    #[serde(default)]
    admitted_policy: Option<u64>,
    digest: [u8; 32],
    receipt: Receipt,
    state: OperationState,
    cancel: Option<Receipt>,
}
impl Operation {
    // The owner binds this timeline to a principal. Policy revisions cannot
    // be borrowed from a later admission, even for a pending decision.
    fn authorized(&self, policy: u64) -> bool {
        self.admitted_policy == Some(policy)
            && self.cancel.is_none()
            && matches!(
                self.state,
                OperationState::Admitted(_) | OperationState::Running
            )
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Approval {
    operation: OperationId,
    args: [u8; 32],
    epoch: u64,
    policy: u64,
    expires: u64,
    state: DecisionState,
    answer: Option<(Decision, Receipt)>,
}
impl Approval {
    fn status(&self, now: u64) -> DecisionState {
        if self.state == DecisionState::Pending && now >= self.expires {
            DecisionState::Expired
        } else {
            self.state
        }
    }
}
/// The native runner owns the whole turn. Transport identity stays in Operation.context.
#[derive(Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
struct AttemptManifest {
    engine: String,
    checkpoint: u32,
    conversation: u32,
}
impl AttemptManifest {
    fn native() -> Self {
        Self {
            engine: "waing-engine".into(),
            checkpoint: 2,
            conversation: 1,
        }
    }
}
#[derive(Default, Clone, Serialize, Deserialize)]
struct Timeline {
    #[serde(skip)]
    tool_lease: ToolLease,
    #[serde(skip)]
    executor: Arc<Mutex<()>>,
    // Only the executing stack owns the strong reference, including on
    // unwind. The database mutex serializes admission and confirmation.
    #[serde(skip)]
    unguarded_turn: std::sync::Weak<()>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    conversation: Option<crate::r#loop::Conversation>,
    #[serde(default)]
    ack: Cursor,
    events: Vec<Event>,
    operations: BTreeMap<OperationId, Operation>,
    // Missing on pre-manifest v1 checkpoints. Leave their existing history intact.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    manifests: BTreeMap<OperationId, AttemptManifest>,
    decisions: BTreeMap<DecisionId, Approval>,
    epoch: u64,
    closing: bool,
    closed: bool,
    base: Cursor,
    snapshot: Option<SnapshotId>,
}
/// Session-scoped signal. A stale generation cannot clear a revocation.
#[derive(Clone, Default)]
pub struct ToolLease(Arc<std::sync::atomic::AtomicBool>);
impl ToolLease {
    /// Matching keys in different owners or epochs never share authority.
    pub fn same_authority(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) && !self.revoked()
    }

    pub fn revoked(&self) -> bool {
        self.0.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn retire(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::SeqCst);
        *self = Self::default();
    }
}
impl Timeline {
    fn require_epoch(&self, epoch: u64) -> Result<(), Error> {
        if self.epoch != epoch {
            return Err(Error::Fenced);
        }
        Ok(())
    }

    fn requires_constraints(&self) -> bool {
        self.decisions.iter().any(|(id, decision)| {
            decision.state == DecisionState::Consumed && crate::constraints::is_confirmation(id)
        })
    }

    // The scope digest covers account, Bot, profile, branch and task as
    // well as the session identity. Check it under the same lock as the cut.
    fn confirmed_scope(
        &self,
        scope: &crate::constraints::Scope,
    ) -> Result<(&DecisionId, &Approval), Error> {
        let prefix = scope.confirmation_prefix().map_err(|_| Error::Invalid)?;
        let (latest, approval) = self
            .decisions
            .iter()
            .rev()
            .find(|(key, a)| {
                key.as_str()
                    .rsplit_once('-')
                    .is_some_and(|(p, _)| p == prefix)
                    && crate::constraints::is_confirmation(key)
                    && a.state == DecisionState::Consumed
            })
            .ok_or(Error::UnknownDecision)?;
        let (answer, receipt) = approval.answer.as_ref().ok_or(Error::Revoked)?;
        if approval.policy != scope.policy_revision
            || !answer.allow
            || &answer.id != latest
            || answer.arguments_digest != approval.args
            || answer.policy_revision != approval.policy
            || answer.operation != approval.operation
            || receipt.operation != approval.operation
        {
            return Err(Error::Revoked);
        }
        Ok((latest, approval))
    }

    fn validate_decision(
        &self,
        d: &Decision,
        a: &Approval,
        now: u64,
        policy: u64,
    ) -> Result<(), Error> {
        if a.status(now) == DecisionState::Expired {
            return Err(Error::Expired);
        }
        if a.state != DecisionState::Pending
            || !self
                .operations
                .get(&a.operation)
                .is_some_and(|op| op.authorized(policy))
            || d.operation != a.operation
            || d.arguments_digest != a.args
            || d.policy_revision != policy
            || policy != a.policy
            || a.epoch != self.epoch
        {
            return Err(Error::Revoked);
        }
        Ok(())
    }
    fn interrupt(&self, id: Option<&OperationId>) {
        for (op, record) in &self.operations {
            if id.is_none_or(|target| target == op)
                && let Some(signal) = &record.abort
            {
                signal.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
    }
    fn active(&self) -> Result<(), Error> {
        if self.closed {
            Err(Error::Closed)
        } else if self.closing {
            Err(Error::Closing)
        } else {
            Ok(())
        }
    }
    fn end(&self) -> Cursor {
        Cursor(self.base.0 + self.events.len() as u64)
    }
    fn append(
        &mut self,
        id: &OperationId,
        kind: EventKind,
        payload: String,
    ) -> Result<Receipt, Error> {
        let cursor = Cursor(self.end().0 + 1);
        let mut e = Event {
            result_in_lookup: false,
            cursor,
            operation: id.clone(),
            kind,
            payload,
        };
        // Reserve the brackets for a one-element replay page. The operation
        // and its terminal event are persisted together, including on overflow.
        if e.kind == EventKind::Settled
            && serde_json::to_vec(&e).map_err(|_| Error::Invalid)?.len() > FRAME - 2
        {
            e.result_in_lookup = true;
            e.payload = String::new();
        }
        encoded(&e)?;
        self.events.push(e);
        Ok(Receipt {
            operation: id.clone(),
            cursor,
        })
    }
    fn offset(&self, c: Cursor) -> Result<usize, Error> {
        if c < self.base {
            return Err(Error::Gap(self.snapshot.clone().ok_or(Error::Unavailable)?));
        }
        if c > self.end() {
            return Err(Error::Invalid);
        }
        Ok((c.0 - self.base.0) as usize)
    }
    fn page(&self, after: Cursor, end: Cursor) -> Result<Vec<Event>, Error> {
        let mut page = Vec::new();
        let mut size = 2;
        for e in self.events[self.offset(after)?..self.offset(end)?]
            .iter()
            .take(PAGE)
        {
            size += encoded(e)?.len() + usize::from(!page.is_empty());
            if size > FRAME {
                if page.is_empty() {
                    return Err(Error::FrameTooLarge);
                }
                break;
            }
            page.push(e.clone())
        }
        Ok(page)
    }
    fn pending(&self, now: u64) -> Vec<DecisionId> {
        self.decisions
            .iter()
            .filter(|(_, a)| a.status(now) == DecisionState::Pending)
            .map(|(id, _)| id.clone())
            .collect()
    }
    fn settle_unclaimed(&mut self, id: &OperationId) -> Result<(), Error> {
        let op = self.operations.get(id).ok_or(Error::UnknownOperation)?;
        let (OperationState::Admitted(receipt), Some(cancel)) = (&op.state, &op.cancel) else {
            return Ok(());
        };
        // Admitted is monotonic. Require matching durable identities too, and
        // never infer absence of dispatch from a compacted event suffix alone.
        if receipt != &op.receipt
            || &receipt.operation != id
            || &cancel.operation != id
            || cancel.cursor <= receipt.cursor
            || cancel.cursor > self.end()
            || self.events.iter().any(|e| {
                &e.operation == id
                    && matches!(
                        e.kind,
                        EventKind::Running | EventKind::Uncertain | EventKind::Settled
                    )
            })
        {
            return Err(Error::Unavailable);
        }
        let result = serde_json::json!({"transcript":[],"events":[],"cancelled":true,"result":""})
            .to_string();
        let cursor = self.append(id, EventKind::Settled, result.clone())?.cursor;
        self.reject_pending(Some(id));
        self.operations
            .get_mut(id)
            .ok_or(Error::UnknownOperation)?
            .state = OperationState::Terminal { result, cursor };
        Ok(())
    }
    fn interrupt_running(&mut self) -> Result<(), Error> {
        self.interrupt(None);
        let running: Vec<_> = self
            .operations
            .iter()
            .filter(|(_, op)| op.state == OperationState::Running)
            .map(|(id, _)| id.clone())
            .collect();
        for id in running {
            self.mark_uncertain(&id)?;
        }
        Ok(())
    }

    fn mark_uncertain(&mut self, id: &OperationId) -> Result<(), Error> {
        self.append(id, EventKind::Uncertain, String::new())?;
        self.reject_pending(Some(id));
        let op = self.operations.get_mut(id).ok_or(Error::UnknownOperation)?;
        op.state = OperationState::Uncertain;
        op.abort = None;
        Ok(())
    }

    fn reject_pending(&mut self, id: Option<&OperationId>) {
        for a in self
            .decisions
            .values_mut()
            .filter(|a| a.state == DecisionState::Pending && id.is_none_or(|id| id == &a.operation))
        {
            a.state = DecisionState::Rejected
        }
    }
}
struct Store {
    journal: Option<journal::Journal>,
    failed: bool,
    sessions: BTreeMap<SessionKey, Timeline>,
    now: u64,
    policy: u64,
    member: bool,
    principal: String,
    identity: Arc<()>,
}
impl Drop for Store {
    fn drop(&mut self) {
        self.revoke_tool_leases();
    }
}

impl Store {
    fn revoke_tool_leases(&self) {
        // Leases outlive the owner when a host retains a tool instance.
        for timeline in self.sessions.values() {
            timeline
                .tool_lease
                .0
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn timeline(&mut self, key: &SessionKey) -> Result<&mut Timeline, Error> {
        self.sessions.get_mut(key).ok_or(Error::UnknownSession)
    }
    fn authorize(&self) -> Result<(), Error> {
        if self.member {
            Ok(())
        } else {
            Err(Error::Revoked)
        }
    }
}
/// One deterministic authority per SDK instance. Persistence is optional. No autonomous execution.
#[derive(Clone)]
pub struct Owner(Arc<Mutex<Store>>);
impl Owner {
    fn lock(&self) -> Result<MutexGuard<'_, Store>, Error> {
        let db = self.0.lock().map_err(|_| Error::Unavailable)?;
        if db.failed {
            return Err(Error::Unavailable);
        }
        Ok(db)
    }
    pub fn open(config: Config) -> Result<Self, Error> {
        if config.version != (1, 0) {
            return Err(Error::IncompatibleVersion);
        }
        if config.principal.is_empty() {
            return Err(Error::Invalid);
        }
        if !config.required.iter().all(|c| CAPABILITIES.contains(c)) {
            return Err(Error::Unsupported);
        }
        Ok(Self(Arc::new(Mutex::new(Store {
            journal: None,
            failed: false,
            sessions: BTreeMap::new(),
            now: 0,
            policy: config.policy_revision,
            member: true,
            principal: config.principal,
            identity: Arc::new(()),
        }))))
    }
    pub fn session(&self, spec: SessionSpec) -> Result<Handle, Error> {
        self.session_with_epoch(spec).map(|(handle, _)| handle)
    }
    /// Capture the execution fence atomically with session authorization.
    pub fn session_with_epoch(&self, spec: SessionSpec) -> Result<(Handle, u64), Error> {
        let mut db = self.lock()?;
        db.authorize()?;
        let key = match spec {
            SessionSpec::Create(k) => {
                if db.sessions.contains_key(&k) {
                    return Err(Error::AlreadyExists);
                }
                if db
                    .sessions
                    .iter()
                    .any(|(key, t)| key.id == k.id && !t.closed)
                {
                    return Err(Error::Fenced);
                }
                db.sessions.insert(
                    k.clone(),
                    Timeline {
                        epoch: 1,
                        ..Default::default()
                    },
                );
                db.persist()?;
                k
            }
            SessionSpec::Resume(k) => {
                // A restarted owner must be able to drain and retry close.
                // Admission and dispatch still require an active timeline.
                if db.timeline(&k)?.closed {
                    return Err(Error::Closed);
                }
                k
            }
        };
        let epoch = db.timeline(&key)?.epoch;
        Ok((
            Handle {
                owner: self.clone(),
                key,
                epoch,
                runner: false,
            },
            epoch,
        ))
    }
    pub fn advance_to(&self, now: u64) -> Result<(), Error> {
        let mut db = self.lock()?;
        if now < db.now {
            return Err(Error::Invalid);
        }
        db.now = now;
        db.persist()
    }
    pub fn authority(&self, policy: u64, member: bool) -> Result<(), Error> {
        let mut db = self.lock()?;
        if policy < db.policy {
            return Err(Error::Invalid);
        }
        if policy != db.policy || !member {
            db.identity = Arc::new(());
            for t in db.sessions.values_mut() {
                t.tool_lease.retire();
                t.interrupt(None);
                t.reject_pending(None)
            }
        }
        db.policy = policy;
        db.member = member;
        db.persist()
    }
    pub fn takeover(&self, key: &SessionKey, epoch: u64) -> Result<(), Error> {
        let mut db = self.lock()?;
        let t = db.timeline(key)?;
        if epoch <= t.epoch {
            return Err(Error::Fenced);
        }
        t.interrupt_running()?;
        t.tool_lease.retire();
        t.epoch = epoch;
        t.reject_pending(None);
        db.persist()
    }
    pub fn compact(
        &self,
        key: &SessionKey,
        through: Cursor,
        snapshot: SnapshotId,
    ) -> Result<(), Error> {
        let mut db = self.lock()?;
        let t = db.timeline(key)?;
        let n = t.offset(through)?;
        t.events.drain(..n);
        t.base = through;
        t.snapshot = Some(snapshot);
        db.persist()
    }
    pub fn observe(
        &self,
        key: &SessionKey,
        epoch: u64,
        id: &OperationId,
        observation: Observation,
    ) -> Result<(), Error> {
        self.transition(key, epoch, id, observation, None, None)
            .map(|_| ())
    }
    fn transition(
        &self,
        key: &SessionKey,
        epoch: u64,
        id: &OperationId,
        observation: Observation,
        abort: Option<Arc<std::sync::atomic::AtomicBool>>,
        conversation: Option<crate::r#loop::Conversation>,
    ) -> Result<bool, Error> {
        let mut db = self.lock()?;
        let policy = db.policy;
        if matches!(observation, Observation::Running) {
            db.authorize()?;
        }
        let t = db.timeline(key)?;
        if epoch != t.epoch {
            return Err(Error::Fenced);
        }
        let op = t.operations.get(id).ok_or(Error::UnknownOperation)?;
        // Only an internal claim can replay a winning terminal outcome.
        // Test this under the lock that would register its operation signal.
        if abort.is_some() {
            match op.state {
                OperationState::Terminal { .. } => return Ok(false),
                OperationState::Admitted(_) => (),
                _ => return Err(Error::Unavailable),
            }
        } else if matches!(op.state, OperationState::Terminal { .. }) {
            return Err(Error::Invalid);
        }
        let state = match observation {
            Observation::Running => {
                t.active()?;
                if !matches!(op.state, OperationState::Admitted(_)) || op.cancel.is_some() {
                    return Err(Error::Invalid);
                }
                if !op.authorized(policy) {
                    return Err(Error::Revoked);
                }
                t.append(id, EventKind::Running, String::new())?;
                OperationState::Running
            }
            Observation::Settled(mut result) => {
                // Runtime traces and cancellation receipts linearize under this lock.
                // External observations carry opaque result strings.
                if conversation.is_some() && op.cancel.is_some() {
                    let mut trace: Value =
                        serde_json::from_str(&result).map_err(|_| Error::Invalid)?;
                    trace["cancelled"] = Value::Bool(true);
                    result = trace.to_string();
                }
                let r = t.append(id, EventKind::Settled, result.clone())?;
                t.reject_pending(Some(id));
                if conversation.is_some() {
                    t.conversation = conversation;
                }
                OperationState::Terminal {
                    result,
                    cursor: r.cursor,
                }
            }
            Observation::Uncertain => {
                t.mark_uncertain(id)?;
                return db.persist().map(|_| true);
            }
        };
        let op = t.operations.get_mut(id).ok_or(Error::UnknownOperation)?;
        op.abort = abort;
        op.state = state;
        db.persist().map(|_| true)
    }
    pub fn request_decision(
        &self,
        key: &SessionKey,
        epoch: u64,
        id: DecisionId,
        operation: OperationId,
        args: [u8; 32],
        expires: u64,
    ) -> Result<(), Error> {
        let mut db = self.lock()?;
        db.authorize()?;
        let policy = db.policy;
        let t = db.timeline(key)?;
        t.active()?;
        if epoch != t.epoch {
            return Err(Error::Fenced);
        }
        let op = t
            .operations
            .get(&operation)
            .ok_or(Error::UnknownOperation)?;
        if !op.authorized(policy) {
            return Err(Error::Revoked);
        }
        if t.decisions.contains_key(&id) {
            return Err(Error::AlreadyExists);
        }
        t.append(&operation, EventKind::DecisionRequested, id.0.clone())?;
        t.decisions.insert(
            id,
            Approval {
                operation,
                args,
                epoch,
                policy,
                expires,
                state: DecisionState::Pending,
                answer: None,
            },
        );
        db.persist()
    }
}
#[derive(Clone)]
pub struct Handle {
    owner: Owner,
    key: SessionKey,
    // Standalone submissions have no driver to supply an execution epoch.
    epoch: u64,
    runner: bool,
}

/// Receivers share the binding, but only the session owns its store.
pub struct ToolDispatch {
    owner: std::sync::Weak<Mutex<Store>>,
    key: SessionKey,
    epoch: u64,
    lease: ToolLease,
    in_flight: Arc<std::sync::atomic::AtomicUsize>,
}

/// A dispatched operation remains in flight until its transport returns.
/// Retirement prevents further claims and invalidates late replies.
#[must_use]
pub struct ToolClaim(Arc<std::sync::atomic::AtomicUsize>);

impl Drop for ToolClaim {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

impl ToolDispatch {
    pub fn in_flight(&self) -> usize {
        self.in_flight.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Claim at the transport boundary. This is the irreversible send decision.
    /// The caller consumes one queued operation and never retries a claimed send.
    pub fn claim(&self, deadline: std::time::Instant) -> Result<ToolClaim, Error> {
        let owner = Owner(self.owner.upgrade().ok_or(Error::Revoked)?);
        let mut db = owner.lock()?;
        db.authorize()?;
        let timeline = db.timeline(&self.key)?;
        timeline.active()?;
        if timeline.epoch != self.epoch || !timeline.tool_lease.same_authority(&self.lease) {
            return Err(Error::Revoked);
        }
        if std::time::Instant::now() >= deadline {
            return Err(Error::Unavailable);
        }
        // The same lock orders this transition with lease retirement. Only
        // the count survives the critical section, never the lock or owner.
        self.in_flight.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(ToolClaim(self.in_flight.clone()))
    }
}

impl Handle {
    pub(crate) fn verify_confirmation(
        &self,
        epoch: u64,
        candidate: &crate::constraints::Snapshot,
        expected_revision: Option<u64>,
    ) -> Result<(), Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let scope = &candidate.scope;
        if self.key != scope.session
            || db.principal != scope.principal
            || db.policy != scope.policy_revision
            || candidate.now < db.now
        {
            return Err(Error::Revoked);
        }
        let timeline = db.timeline(&self.key)?;
        timeline.active()?;
        if timeline.epoch != epoch {
            return Err(Error::Fenced);
        }
        // IDs end in a fixed-width revision. A late answer to an older
        // proposal must never supersede a newer confirmed decision.
        // External host policy is sufficient until the first journaled
        // confirmation. From then on every selected scope needs proof,
        // including an explicit empty set when no restriction applies.
        if expected_revision.is_none() && !timeline.requires_constraints() {
            return Ok(());
        }
        let (latest, approval) = timeline.confirmed_scope(scope)?;
        let revision = latest
            .as_str()
            .rsplit_once('-')
            .and_then(|(_, suffix)| suffix.parse().ok())
            .ok_or(Error::Invalid)?;
        let (id, digest) = candidate
            .confirmation(revision)
            .map_err(|_| Error::Revoked)?;
        if expected_revision.is_some_and(|expected| expected != revision)
            || latest != &id
            || approval.args != digest
        {
            return Err(Error::Revoked);
        }
        Ok(())
    }
    pub(crate) fn constraint_lease(
        &self,
        epoch: u64,
        scope: &crate::constraints::Scope,
    ) -> Option<ToolLease> {
        let db = self.owner.lock().ok()?;
        db.authorize().ok()?;
        let timeline = db.sessions.get(&self.key)?;
        timeline.active().ok()?;
        (self.key == scope.session
            && db.principal == scope.principal
            && db.policy == scope.policy_revision
            && timeline.epoch == epoch)
            .then(|| timeline.tool_lease.clone())
    }
    /// Match an external tool binding to the authenticated session without
    /// lending the adapter a strong reference to the session store.
    pub fn scoped_tool_lease(
        &self,
        epoch: u64,
        principal: &str,
        key: &SessionKey,
    ) -> Result<ToolLease, Error> {
        if key != &self.key || self.owner.lock()?.principal != principal {
            return Err(Error::Revoked);
        }
        self.tool_lease(epoch)
    }

    pub fn tool_lease(&self, epoch: u64) -> Result<ToolLease, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let t = db.timeline(&self.key)?;
        t.active()?;
        if t.epoch != epoch {
            return Err(Error::Fenced);
        }
        Ok(t.tool_lease.clone())
    }
    /// Bind transport admission to this generation without keeping the store open.
    pub fn tool_dispatch(&self, epoch: u64) -> Result<ToolDispatch, Error> {
        Ok(ToolDispatch {
            owner: Arc::downgrade(&self.owner.0),
            key: self.key.clone(),
            epoch,
            lease: self.tool_lease(epoch)?,
            in_flight: Arc::default(),
        })
    }

    pub(crate) fn executor(&self) -> Result<Arc<Mutex<()>>, Error> {
        Ok(self.owner.lock()?.timeline(&self.key)?.executor.clone())
    }
    pub(crate) fn settle(
        &self,
        epoch: u64,
        id: &OperationId,
        result: String,
        state: &crate::r#loop::SessionState,
    ) -> Result<(), Error> {
        self.owner
            .transition(
                &self.key,
                epoch,
                id,
                Observation::Settled(result),
                None,
                Some(state.conversation()),
            )
            .map(|_| ())
    }
    pub(crate) fn begin(
        &self,
        epoch: u64,
        id: &OperationId,
        signal: Arc<std::sync::atomic::AtomicBool>,
    ) -> Result<bool, Error> {
        self.owner.transition(
            &self.key,
            epoch,
            id,
            Observation::Running,
            Some(signal),
            None,
        )
    }
    pub(crate) fn observe(
        &self,
        epoch: u64,
        id: &OperationId,
        observation: Observation,
    ) -> Result<(), Error> {
        self.owner.observe(&self.key, epoch, id, observation)
    }
    /// Bind an authenticated runner exchange to its new owner. Other copies
    /// of the handle keep the epoch they captured before the attachment.
    pub fn attach_runner_epoch(&self, epoch: u64) -> Result<Self, Error> {
        if !self.runner {
            return Err(Error::Fenced);
        }
        self.attach_epoch(epoch)?;
        Ok(Self {
            epoch,
            ..self.clone()
        })
    }

    pub fn attach_epoch(&self, epoch: u64) -> Result<(), Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let t = db.timeline(&self.key)?;
        if epoch < t.epoch {
            return Err(Error::Fenced);
        }
        if epoch == t.epoch {
            return Ok(());
        }
        t.interrupt_running()?;
        t.tool_lease.retire();
        t.epoch = epoch;
        t.reject_pending(None);
        db.persist()
    }

    pub fn acknowledge(&self, epoch: u64, cursor: Cursor) -> Result<(), Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let t = db.timeline(&self.key)?;
        if epoch != t.epoch {
            return Err(Error::Fenced);
        }
        if cursor > t.end() {
            return Err(Error::Invalid);
        }
        if cursor <= t.ack {
            return Ok(());
        }
        t.ack = cursor;
        db.persist()
    }
    pub fn submit(&self, r: TurnRequest) -> Result<Receipt, Error> {
        self.submit_bound(r, None)
    }
    /// Bind the authenticated transport context to the operation in the same commit.
    pub fn submit_bound(&self, r: TurnRequest, context: Option<Value>) -> Result<Receipt, Error> {
        self.admit(r, context, None)
    }

    /// Check the caller's current identity under the same lock that admits
    /// the request. The scope is a precondition, never an authority grant.
    pub fn submit_scoped(
        &self,
        r: TurnRequest,
        scope: &crate::constraints::Scope,
    ) -> Result<Receipt, Error> {
        self.admit_checked(r, None, None, Some(scope))
    }

    pub(crate) fn admit(
        &self,
        r: TurnRequest,
        context: Option<Value>,
        execution: Option<(u64, &mut crate::r#loop::SessionState<'_>, &Arc<()>)>,
    ) -> Result<Receipt, Error> {
        self.admit_checked(r, context, execution, None)
    }

    fn admit_checked(
        &self,
        r: TurnRequest,
        context: Option<Value>,
        execution: Option<(u64, &mut crate::r#loop::SessionState<'_>, &Arc<()>)>,
        scope: Option<&crate::constraints::Scope>,
    ) -> Result<Receipt, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        if scope.is_some_and(|s| {
            self.key != s.session || db.principal != s.principal || db.policy != s.policy_revision
        }) {
            return Err(Error::Revoked);
        }
        let mut hash = Sha256::new();
        hash.update(encoded(&(&db.principal, db.policy, &self.key, &r))?);
        if let Some(binding) = &context {
            hash.update(encoded(&sorted(binding))?);
        }
        let digest: [u8; 32] = hash.finalize().into();
        let admitted_policy = Some(db.policy);
        let t = db.timeline(&self.key)?;
        t.active()?;
        let existing = t.operations.get(&r.operation);
        let can_continue = if let Some((epoch, state, lifetime)) = execution {
            if t.epoch != epoch {
                return Err(Error::Fenced);
            }
            let identity = Arc::downgrade(&t.executor);
            if state
                .bound_executor
                .as_ref()
                .is_some_and(|bound| !bound.ptr_eq(&identity))
            {
                return Err(Error::Fenced);
            }
            if existing.is_some_and(|op| op.digest != digest) {
                return Err(Error::OperationConflict);
            }
            if !state.has_constraint_guard {
                // Replay only the receipt, without restoring private history.
                if t.requires_constraints() {
                    return match existing {
                        Some(op) if matches!(op.state, OperationState::Terminal { .. }) => {
                            Ok(op.receipt.clone())
                        }
                        _ => Err(Error::Unavailable),
                    };
                }
                t.unguarded_turn = Arc::downgrade(lifetime);
            }
            state.bound_executor = Some(identity);
            if let Some(saved) = &t.conversation {
                saved.restore(state);
            }
            state.can_continue()
        } else {
            // Receipt replay survives takeover. Only new standalone admissions
            // need the epoch captured when this handle was opened.
            if existing.is_none() {
                t.require_epoch(self.epoch)?;
            }
            t.conversation
                .as_ref()
                .is_some_and(|saved| saved.can_continue())
        };
        if let Some(op) = existing {
            return if op.digest == digest {
                Ok(op.receipt.clone())
            } else {
                Err(Error::OperationConflict)
            };
        }
        if matches!(r.turn, Turn::Continuation) && !can_continue {
            return Err(Error::Invalid);
        }
        if t.operations
            .values()
            .filter(|op| !matches!(op.state, OperationState::Terminal { .. }))
            .take(MAX_PENDING)
            .count()
            == MAX_PENDING
        {
            return Err(Error::QueueFull);
        }
        let a = t.append(&r.operation, EventKind::Accepted, String::new())?;
        t.manifests
            .insert(r.operation.clone(), AttemptManifest::native());
        t.operations.insert(
            r.operation,
            Operation {
                abort: None,
                context,
                admitted_policy,
                digest,
                receipt: a.clone(),
                state: OperationState::Admitted(a.clone()),
                cancel: None,
            },
        );
        db.persist()?;
        Ok(a)
    }
    pub fn admission_context(&self, id: &OperationId) -> Result<Option<Value>, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        Ok(db
            .timeline(&self.key)?
            .operations
            .get(id)
            .ok_or(Error::UnknownOperation)?
            .context
            .clone())
    }
    pub fn lookup(&self, id: OperationId) -> Result<OperationState, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        Ok(db
            .timeline(&self.key)?
            .operations
            .get(&id)
            .map(|o| o.state.clone())
            .unwrap_or(OperationState::Absent))
    }
    /// Return a UTF-8 aligned portion of an immutable terminal result without
    /// copying the rest of the message. Offsets are bytes on the private wire.
    pub fn result_chunk(
        &self,
        id: &OperationId,
        cursor: Cursor,
        offset: usize,
    ) -> Result<(usize, String), Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let op = db
            .timeline(&self.key)?
            .operations
            .get(id)
            .ok_or(Error::UnknownOperation)?;
        let OperationState::Terminal {
            cursor: position,
            result,
        } = &op.state
        else {
            return Err(Error::Invalid);
        };
        if *position != cursor || !result.is_char_boundary(offset) {
            return Err(Error::Invalid);
        }
        let mut end = offset.saturating_add(128 * 1024).min(result.len());
        while !result.is_char_boundary(end) {
            end -= 1;
        }
        Ok((result.len(), result[offset..end].to_owned()))
    }
    pub fn events(&self, after: Cursor) -> Result<EventStream, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let t = db.timeline(&self.key)?;
        Ok(t.page(after, t.end())?
            .into_iter()
            .map(Ok)
            .collect::<Vec<_>>()
            .into_iter())
    }
    pub fn token(&self, after: Cursor, expires: u64) -> Result<ResumeToken, Error> {
        let db = self.owner.lock()?;
        db.authorize()?;
        let t = &db.sessions[&self.key];
        t.offset(after)?;
        Ok(ResumeToken {
            key: self.key.clone(),
            after,
            expires,
            identity: db.identity.clone(),
            epoch: t.epoch,
            policy: db.policy,
            end: t.end(),
            pending: t.pending(db.now),
        })
    }
    pub fn resume(&self, token: ResumeToken) -> Result<ResumeSnapshot, Error> {
        let db = self.owner.lock()?;
        db.authorize()?;
        let t = &db.sessions[&self.key];
        if token.policy != db.policy {
            return Err(Error::Revoked);
        }
        if token.key != self.key
            || !Arc::ptr_eq(&token.identity, &db.identity)
            || token.epoch != t.epoch
        {
            return Err(Error::Fenced);
        }
        if db.now >= token.expires {
            return Err(Error::Expired);
        }
        let prefix = t.page(token.after, token.end)?;
        if token.pending != t.pending(db.now) {
            return Err(Error::Fenced);
        }
        let next = prefix.last().map_or(token.after, |e| e.cursor);
        Ok(ResumeSnapshot {
            next,
            continuation: (next < token.end).then(|| ResumeToken {
                after: next,
                ..token.clone()
            }),
            prefix,
            pending: token.pending,
            capabilities: CAPABILITIES.to_vec(),
            policy_revision: db.policy,
        })
    }
    pub fn decision(&self, id: DecisionId) -> Result<DecisionState, Error> {
        let db = self.owner.lock()?;
        db.sessions[&self.key]
            .decisions
            .get(&id)
            .map(|a| a.status(db.now))
            .ok_or(Error::UnknownDecision)
    }
    #[doc(hidden)]
    pub fn check_pending(&self, d: &Decision) -> Result<(), Error> {
        let db = self.owner.lock()?;
        db.authorize()?;
        let t = db.sessions.get(&self.key).ok_or(Error::UnknownSession)?;
        t.active()?;
        let a = t.decisions.get(&d.id).ok_or(Error::UnknownDecision)?;
        t.require_epoch(self.epoch)?;
        t.validate_decision(d, a, db.now, db.policy)
    }
    pub fn decide(&self, d: Decision) -> Result<Receipt, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let now = db.now;
        let policy = db.policy;
        let t = db.timeline(&self.key)?;
        t.active()?;
        let a = t.decisions.get(&d.id).ok_or(Error::UnknownDecision)?;
        if let Some((original, r)) = &a.answer {
            return if original == &d {
                Ok(r.clone())
            } else {
                Err(Error::OperationConflict)
            };
        }
        t.require_epoch(self.epoch)?;
        t.validate_decision(&d, a, now, policy)?;
        // A guarded driver rechecks the decision at the next boundary.
        // An unguarded execution cannot pick up its first policy mid-turn.
        if d.allow
            && crate::constraints::is_confirmation(&d.id)
            && t.unguarded_turn.upgrade().is_some()
        {
            return Err(Error::Unavailable);
        }
        let kind = if d.allow {
            EventKind::DecisionConsumed
        } else {
            EventKind::DecisionRejected
        };
        let receipt = t.append(&d.operation, kind, d.id.0.clone())?;
        let a = t.decisions.get_mut(&d.id).ok_or(Error::UnknownDecision)?;
        a.state = if d.allow {
            DecisionState::Consumed
        } else {
            DecisionState::Rejected
        };
        a.answer = Some((d, receipt.clone()));
        db.persist()?;
        Ok(receipt)
    }
    pub fn cancel(&self, id: OperationId) -> Result<Receipt, Error> {
        self.cancel_at(self.epoch, id)
    }
    pub(crate) fn cancel_at(&self, epoch: u64, id: OperationId) -> Result<Receipt, Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let t = db.timeline(&self.key)?;
        let op = t.operations.get(&id).ok_or(Error::UnknownOperation)?;
        if let Some(r) = &op.cancel {
            return Ok(r.clone());
        }
        t.require_epoch(epoch)?;
        if matches!(op.state, OperationState::Terminal { .. }) {
            return Err(Error::Invalid);
        }
        let r = t.append(&id, EventKind::CancelRequested, String::new())?;
        t.interrupt(Some(&id));
        t.reject_pending(Some(&id));
        t.operations
            .get_mut(&id)
            .ok_or(Error::UnknownOperation)?
            .cancel = Some(r.clone());
        t.settle_unclaimed(&id)?;
        db.persist()?;
        Ok(r)
    }
    pub fn close(&self) -> Result<(), Error> {
        let mut db = self.owner.lock()?;
        db.authorize()?;
        let t = db.timeline(&self.key)?;
        t.require_epoch(self.epoch)?;
        t.tool_lease.retire();
        t.closing = true;
        t.reject_pending(None);
        if t.operations
            .values()
            .any(|op| !matches!(op.state, OperationState::Terminal { .. }))
        {
            db.persist()?;
            return Err(Error::Closing);
        }
        t.closed = true;
        db.persist()
    }
}
#[cfg(unix)]
pub mod evidence;
#[cfg(unix)]
mod reconcile;
#[cfg(unix)]
pub mod sessions;
pub mod values;

#[path = "rollback.rs"]
pub mod rollback;
