//! Private services used by the Waing applications.
/// Product version shared by the native launcher and its sibling helpers.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
#[cfg(feature = "coding")]
pub mod artifacts;
pub use waing_core::compaction;
pub use waing_core::compaction_owner;
pub use waing_core::context;
pub use waing_core::generation;
pub mod contracts;
pub mod coordination;
pub mod orchestration;
pub mod credentials;
#[cfg(feature = "google-account")]
pub mod google_account;
pub mod delegation;
pub use waing_core::r#loop;
#[doc(hidden)]
pub use waing_core::media;
/// Configured remote connectors use the Unix transport. The standalone
/// typed protocol in waing_connectors::mcp has no such requirement.
#[cfg(all(feature = "mcp", unix))]
pub mod mcp;
#[cfg(all(feature = "mcp", not(unix)))]
compile_error!("waing-host's configured MCP adapter requires Unix. For the portable typed API use waing-connectors directly.");
#[cfg(feature = "local-mcp")]
pub use waing_code::integrations;
pub mod models;
pub use waing_core::runtime;
#[cfg(feature = "extensions")]
pub use waing_extensions as plugins;

// Keep the existing application surface by default. Provider-only consumers
// can opt out of the complete workspace toolchain.
#[cfg(feature = "coding")]
pub use waing_code::{
    automation, cli, config, extensions, files, interactive, language, package_api,
    policy, processes, resources, terminal, validation,
};

mod branch_navigation;
pub use branch_navigation::{BranchPreparationError, BranchSummaryOptions};
pub use contracts::*;

pub struct Sdk(waing_core::Sdk);
impl Sdk {
    pub async fn open(config: Config) -> Result<Self, Error> {
        waing_core::Sdk::open(config).await.map(Self)
    }
    pub async fn session(&self, spec: SessionSpec) -> Result<Session, Error> {
        self.0.session(spec).await.map(Session)
    }
    /// Privileged in-process driver for deterministic observations, never sent to clients.
    pub fn owner(&self) -> Owner {
        self.0.owner()
    }
}
#[derive(Clone)]
pub struct Session(waing_core::Session);
impl Session {
    /// Borrow the same session, preserving operation identity and owner epoch.
    pub fn as_core(&self) -> &waing_core::Session {
        &self.0
    }

    pub async fn submit(&self, r: TurnRequest) -> Result<Receipt, Error> {
        self.0.submit(r).await
    }
    pub async fn events(&self, c: Cursor) -> Result<EventStream, Error> {
        self.0.events(c).await
    }
    pub async fn lookup(&self, id: OperationId) -> Result<OperationState, Error> {
        self.0.lookup(id).await
    }
    pub fn token(&self, after: Cursor, expires: u64) -> Result<ResumeToken, Error> {
        self.0.token(after, expires)
    }
    pub async fn resume(&self, t: ResumeToken) -> Result<ResumeSnapshot, Error> {
        self.0.resume(t).await
    }
    pub async fn decision(&self, id: DecisionId) -> Result<DecisionState, Error> {
        self.0.decision(id).await
    }
    pub async fn decide(&self, d: Decision) -> Result<Receipt, Error> {
        self.0.decide(d).await
    }
    pub async fn cancel(&self, id: OperationId) -> Result<Receipt, Error> {
        self.0.cancel(id).await
    }
    pub async fn close(&self) -> Result<(), Error> {
        self.0.close().await
    }
}
pub mod openai;
pub use waing_ai::registry;

/// Independent provider routes backed by the shipped catalog.
pub fn provider_registry() -> registry::Models {
    registry::Models::with_catalog(models::catalog())
}
impl Session {
    /// Blocking native turn. Call from a worker when driving an async UI.
    pub fn execute_openai(
        &self,
        provider: &openai::OpenAi,
        request: TurnRequest,
    ) -> Result<Receipt, Error> {
        provider.run(self.automation_handle(), self.epoch(), request, None)
    }
}

impl runtime::Model for openai::OpenAi {
    fn compaction_route(&self) -> Option<(models::Model, std::sync::Arc<dyn runtime::Model + Send>)> {
        Some((self.summary_model(), std::sync::Arc::new(self.clone())))
    }

    fn stream_constrained(&self, call: runtime::Call<'_>, instructions: &str) -> r#loop::Response {
        self.constrained(call, instructions).0
    }
    fn respond(
        &self,
        history: &[Message],
        abort: &std::sync::atomic::AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> r#loop::Response {
        openai::OpenAi::respond(self, history, abort, emit)
    }
    /// The events are told while the call runs, as the reference tells them;
    /// a level the loop chose for this call replaces the client's own.
    fn stream(&self, call: runtime::Call<'_>) -> r#loop::Response {
        self.stream_measured(call, None).0
    }
    fn stream_measured(
        &self,
        call: runtime::Call<'_>,
        instructions: Option<&str>,
    ) -> (r#loop::Response, Option<runtime::Measurements>) {
        if let Some(rules) = instructions {
            return self.constrained(call, rules);
        }
        let runtime::Call {
            history,
            abort,
            text,
            thinking,
            event,
        } = call;
        match thinking {
            Some(level) => {
                self.clone()
                    .with_thinking(level)
                    .answer(history, abort, text, Some(event))
            }
            None => self.answer(history, abort, text, Some(event)),
        }
    }

    fn summarize(&self, call: &crate::compaction::Call<'_>) -> r#loop::Response {
        self.answer_summary(call)
    }
}

impl Sdk {
    pub fn local(config: Config) -> Result<Self, Error> {
        waing_core::Sdk::local(config).map(Self)
    }
    /// Keep receipts in a private directory owned by one process.
    pub fn persistent(dir: &std::path::Path, config: Config) -> Result<Self, Error> {
        waing_core::Sdk::persistent(dir, config).map(Self)
    }
    pub fn local_session(&self, spec: SessionSpec) -> Result<Session, Error> {
        self.0.local_session(spec).map(Session)
    }
}
impl Session {
    /// Execute at this session's captured epoch, including after takeover.
    pub fn run(
        &self,
        driver: &runtime::Driver<'_>,
        request: TurnRequest,
    ) -> Result<Receipt, Error> {
        self.0.run(driver, request)
    }
    pub fn run_notifying(
        &self,
        driver: &runtime::Driver<'_>,
        request: TurnRequest,
        started: &mut dyn FnMut(&Receipt),
    ) -> Result<Receipt, Error> {
        self.0.run_notifying(driver, request, started)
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
        self.0.run_observed(driver, request, started, observer)
    }
    pub fn tool_lease(&self) -> Result<ToolLease, Error> {
        self.0.tool_lease()
    }
    /// The epoch this session executes at. A decision requested for one of
    /// its operations must name it.
    pub fn epoch(&self) -> u64 {
        self.0.epoch()
    }
    pub fn automation_handle(&self) -> &Handle {
        self.0.automation_handle()
    }
}
#[cfg(feature = "coding")]
pub mod tools;
#[cfg(not(feature = "coding"))]
#[path = "tools/embedded.rs"]
pub mod tools;
