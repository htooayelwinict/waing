//! Explicit embedding handoff for unattended owner schedule runs.
//!
//! A clock claim remains only a durable reservation. The owning host must call
//! this API with immutable, per-rule consent and a factory that creates a new
//! provider client for each occurrence. No credential, client, or approval is
//! kept in schedule storage or in the timer.
use super::{Host, Result, execution, fault, json, db, tables};
use crate::{session_adapter::EXECUTOR, supervisor::Supervisor};
use serde_json::Value;
use rusqlite::OptionalExtension;
use std::{path::Path, sync::{Arc, Mutex, MutexGuard}};
use waing_host::openai::OpenAi;

/// Immutable authority supplied by the embedding process for exactly one
/// rule revision, bot, owner chat, provider identity, and model.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Consent {
    pub bot: String,
    pub rule: String,
    pub revision: i64,
    pub session: String,
    /// Exact OpenAi::route() value, including model and transport.
    pub provider: String,
    pub model: String,
}

/// A trusted process keeps only a factory closure. It invokes the closure once
/// per accepted occurrence and drops the resulting client with that attempt.
/// This object is never stored in the Host or schedule tables.
#[derive(Clone)]
pub struct Runtime {
    provider: String,
    model: String,
    factory: Arc<dyn Fn() -> Result<OpenAi> + Send + Sync>,
    live: Arc<Mutex<bool>>,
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
        Ok(Self { provider, model, factory: Arc::new(factory), live: Arc::new(Mutex::new(true)) })
    }

    pub(crate) fn with_grant(mut self, live: Arc<Mutex<bool>>) -> Self {
        self.live = live;
        self
    }

    pub(super) fn admission(&self) -> Result<MutexGuard<'_, bool>> {
        let live = self.live.lock().map_err(|_| fault("admission_refused"))?;
        if !*live { return Err(fault("admission_refused")); }
        Ok(live)
    }

    fn matches(&self, consent: &Consent) -> bool {
        consent.provider == self.provider && consent.model == self.model
    }

    fn supervisor(&self, host: &Host) -> Result<Supervisor> {
        // The caller's factory is evaluated for this occurrence only. It is
        // never evaluated by a timer claim, before consent validation, or for
        // a reservation that has become stale.
        let client=(self.factory)()?;
        if client.route()!=self.provider || client.binding().0!=self.model {
            return Err(fault("admission_refused"));
        }
        Supervisor::openai(host,client.with_max_retries(0))
    }
}

fn valid_id(value: &str) -> bool {
    value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

fn request(host: &Host, run: i64, consent: &Consent) -> Result<Value> {
    if !valid_id(&consent.bot) || !valid_id(&consent.rule) || !valid_id(&consent.session)
        || consent.revision <= 0
    {
        return Err(fault("admission_refused"));
    }
    host.lifecycle(|transaction| {
        tables(transaction)?;
        let pinned: Option<(String, String, i64, bool)> = transaction.query_row(
            "SELECT r.bot,r.session,json_extract(r.snapshot,'$.revision'),h.canceled
             FROM owner_schedule_runs r JOIN owner_schedules o ON o.id=r.rule AND o.bot=r.bot
             JOIN histories h ON h.id=r.run AND h.rule=r.rule AND h.seq IS NULL
             WHERE r.run=? AND r.bot=? AND r.rule=? AND r.session=? AND r.kind='scheduled'
               AND json_extract(o.definition,'$.revision')=json_extract(r.snapshot,'$.revision')
               AND json_type(o.definition,'$.clock')='true' AND json_type(o.definition,'$.enabled')='true'
               AND NOT EXISTS(SELECT 1 FROM owner_schedule_execution x WHERE x.run=r.run)",
            rusqlite::params![run, consent.bot, consent.rule, consent.session],
            |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
        ).optional().map_err(db)?;
        let Some((bot,session,revision,canceled)) = pinned else {
            return Err(fault("admission_refused"));
        };
        if bot != consent.bot || session != consent.session || revision != consent.revision
            || canceled
        {
            return Err(fault("admission_refused"));
        }
        crate::store::require_enabled(transaction, &consent.bot)?;
        Ok(json!({"panel":"schedule-run","roster":host.roster_id,"botId":consent.bot,
            "sessionId":consent.session,"automationId":consent.rule,"runId":run.to_string(),
            "revision":consent.revision}))
    })
}

impl Host {
    /// Execute one previously reserved occurrence through the same signed,
    /// foreground schedule path. A timer cannot call this without consent and
    /// a caller-owned runtime factory. Replays retain the execution path's
    /// existing `owner_schedule_execution` deduplication.
    pub fn execute_reserved_owner_schedule(
        &self,
        run: i64,
        consent: &Consent,
        runtime: &Runtime,
        runner: &Path,
    ) -> Result<Value> {
        if !runtime.matches(consent) {
            return Err(fault("admission_refused"));
        }
        let slot = self.dispatch.reserve(&format!("schedule:{run}")).map_err(|_| fault("host_busy"))?;
        let request = request(self, run, consent)?;
        // Check the live bot and configured runtime before minting a client.
        self.check_bot_start(&consent.bot)?;
        if self.configured_bot_launch(&consent.bot)?.is_some_and(|launch| launch.agent != EXECUTOR) {
            return Err(fault("unsupported_agent"));
        }
        if !slot.current() { return Err(fault("admission_refused")); }
        let supervisor = runtime.supervisor(self)?;
        if !slot.current() { return Err(fault("admission_refused")); }
        // `execution::execute` repeats all immutable snapshot, chat generation,
        // cancellation, provider-admission and settlement checks after factory
        // evaluation and before it can send the model request.
        execution::execute_bound(&supervisor, &request, runner, Some((runtime, &slot)))
    }
}
