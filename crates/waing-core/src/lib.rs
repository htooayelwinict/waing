//! Session ownership and turn execution for embedded Waing applications.
//! Opening a session installs no workspace tools. The host supplies a driver.
pub mod compaction;
pub mod compaction_owner;
pub mod constraints;
pub mod context;
pub mod contracts;
pub mod generation;
pub mod r#loop;
#[doc(hidden)]
pub mod media;
pub use waing_ai::models;
pub mod runtime;
#[doc(hidden)]
pub mod shell_words;

pub use contracts::*;

pub struct Sdk(Owner);
impl Sdk {
    pub async fn open(config: Config) -> Result<Self, Error> {
        Owner::open(config).map(Self)
    }
    pub async fn session(&self, spec: SessionSpec) -> Result<Session, Error> {
        self.0
            .session_with_epoch(spec)
            .map(|(handle, epoch)| Session(handle, epoch))
    }
    /// Privileged in-process driver for deterministic observations, never sent to clients.
    pub fn owner(&self) -> Owner {
        self.0.clone()
    }
}
#[derive(Clone)]
pub struct Session(Handle, u64);
impl Session {
    pub async fn submit(&self, r: TurnRequest) -> Result<Receipt, Error> {
        self.0.submit(r)
    }
    pub async fn events(&self, c: Cursor) -> Result<EventStream, Error> {
        self.0.events(c)
    }
    pub async fn lookup(&self, id: OperationId) -> Result<OperationState, Error> {
        self.0.lookup(id)
    }
    pub fn token(&self, after: Cursor, expires: u64) -> Result<ResumeToken, Error> {
        self.0.token(after, expires)
    }
    pub async fn resume(&self, t: ResumeToken) -> Result<ResumeSnapshot, Error> {
        self.0.resume(t)
    }
    pub async fn decision(&self, id: DecisionId) -> Result<DecisionState, Error> {
        self.0.decision(id)
    }
    pub async fn decide(&self, d: Decision) -> Result<Receipt, Error> {
        self.0.decide(d)
    }
    pub async fn cancel(&self, id: OperationId) -> Result<Receipt, Error> {
        self.0.cancel(id)
    }
    pub async fn close(&self) -> Result<(), Error> {
        self.0.close()
    }
}
impl Sdk {
    pub fn local(config: Config) -> Result<Self, Error> {
        Owner::open(config).map(Self)
    }
    /// Keep receipts in a private directory owned by one process.
    pub fn persistent(dir: &std::path::Path, config: Config) -> Result<Self, Error> {
        Owner::open_persistent(dir, config).map(Self)
    }
    pub fn local_session(&self, spec: SessionSpec) -> Result<Session, Error> {
        self.0.session_with_epoch(spec).map(|(h, e)| Session(h, e))
    }
}
impl Session {
    /// Execute at this session's captured epoch, including after takeover.
    pub fn run(
        &self,
        driver: &runtime::Driver<'_>,
        request: TurnRequest,
    ) -> Result<Receipt, Error> {
        driver.run(&self.0, self.1, request, None)
    }
    pub fn run_notifying(
        &self,
        driver: &runtime::Driver<'_>,
        request: TurnRequest,
        started: &mut dyn FnMut(&Receipt),
    ) -> Result<Receipt, Error> {
        driver.run_notifying(&self.0, self.1, request, None, started)
    }
    /// A run whose events go to `observer` as they happen, on the calling
    /// thread (`runtime::Driver::run_observed`).
    pub fn run_observed(
        &self,
        driver: &runtime::Driver<'_>,
        request: TurnRequest,
        started: &mut dyn FnMut(&Receipt),
        observer: &(dyn Fn(&r#loop::LoopEvent) + Sync),
    ) -> Result<Receipt, Error> {
        driver.run_observed(&self.0, self.1, request, None, started, observer)
    }
    pub fn tool_lease(&self) -> Result<ToolLease, Error> {
        self.0.tool_lease(self.1)
    }
    /// The epoch this session executes at. A decision requested for one of
    /// its operations must name it.
    pub fn epoch(&self) -> u64 {
        self.1
    }
    pub fn automation_handle(&self) -> &Handle {
        &self.0
    }
}
