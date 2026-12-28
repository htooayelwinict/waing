//! Explicit embedding handoff for approved background Look Around and Tidy.
//!
//! Memory timers do not own a model client. A caller supplies one immutable,
//! exact-rule consent and a factory that creates a short-lived client only
//! after the same preflight checks that the manual path repeats at dispatch.
use super::{Host, Result, current, fault, holds_credential, look_schema, look_setting, memory_schema, tidy_schema, tidy_setting};
use crate::store::require_enabled;
use serde_json::{Value, json};
use std::sync::Arc;
use waing_host::openai::OpenAi;

/// One caller-approved unattended memory operation. `rule` is an opaque rule
/// identifier owned by the embedding process; it is never inferred from a
/// clock tick or persisted as standing authority by this module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Consent {
    pub bot: String,
    pub rule: String,
    pub action: String,
    pub operation: String,
    pub revision: i64,
    pub provider: String,
    pub model: String,
}

/// The owning process retains the provider factory. The host retains neither
/// a client nor credentials between calls, and creates no active timer.
#[derive(Clone)]
pub struct Runtime {
    provider: String,
    model: String,
    factory: Arc<dyn Fn() -> Result<OpenAi> + Send + Sync>,
}

impl Runtime {
    pub fn new(
        provider: impl Into<String>,
        model: impl Into<String>,
        factory: impl Fn() -> Result<OpenAi> + Send + Sync + 'static,
    ) -> Result<Self> {
        let (provider, model) = (provider.into(), model.into());
        if provider.trim().is_empty() || model.trim().is_empty()
            || provider.len() > 256 || model.len() > 256
        {
            return Err(fault("invalid_request"));
        }
        Ok(Self { provider, model, factory: Arc::new(factory) })
    }

    fn matches(&self, consent: &Consent) -> bool {
        self.provider == consent.provider && self.model == consent.model
    }
}

fn id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn action(value: &str) -> bool {
    matches!(value, "lookAround.lookNow" | "tidyUp.now")
}

fn request(host: &Host, consent: &Consent) -> Result<Value> {
    if !id(&consent.bot) || !id(&consent.operation) || consent.rule.trim().is_empty()
        || consent.rule.len() > 256 || consent.revision < 0 || !action(&consent.action)
    {
        return Err(fault("admission_refused"));
    }
    host.lifecycle(|transaction| {
        require_enabled(transaction, &consent.bot)?;
        memory_schema(transaction)?;
        look_schema(transaction)?;
        tidy_schema(transaction)?;
        let (revision, notes) = current(transaction, &consent.bot)?;
        if revision != consent.revision || holds_credential(&super::split(&notes).0) {
            return Err(fault("admission_refused"));
        }
        // Do not construct a client for an operation whose feature was turned
        // off after consent. `manual::run` repeats these checks after client
        // construction and immediately before provider use.
        if consent.action == "lookAround.lookNow" && !look_setting(transaction, &consent.bot)?.0.on {
            return Err(fault("admission_refused"));
        }
        if consent.action == "tidyUp.now" && !tidy_setting(transaction, &consent.bot)?.0 {
            return Err(fault("admission_refused"));
        }
        Ok(json!({"panel":"memory-run","roster":host.roster_id,"botId":consent.bot,
            "op":consent.operation,"revision":consent.revision,"action":consent.action,"rule":consent.rule}))
    })
}

impl Host {
    /// Execute one approved Look Around or Tidy operation through the existing
    /// durable manual path. The call consumes no implicit authority: the exact
    /// action, operation, rule label, revision, provider and model must match.
    /// Existing `owner_memory_operations` binding and memory revision checks
    /// retain deduplication and reject replays that change any input.
    pub fn execute_background_memory(
        &self,
        consent: &Consent,
        runtime: &Runtime,
    ) -> Result<Value> {
        if !runtime.matches(consent) {
            return Err(fault("admission_refused"));
        }
        let request = request(self, consent)?;
        // A new factory result belongs to this occurrence only. It is passed
        // straight to `manual::handle`, which makes the durable claim before
        // its sole provider call and rechecks enabled/revision/run ownership.
        let client = (runtime.factory)()?;
        if client.route()!=consent.provider || client.binding().0!=consent.model {
            return Err(fault("admission_refused"));
        }
        super::manual::handle(self, &request, client)
    }
}
