//! The one owner of every compaction trigger. It ports Python's
//! `CompactionManager` (`waing/compaction/timing.py`),
//! `CompactionTransactionCoordinator`
//! (`waing/coding_agent/compaction_coordinator.py`) and the app's trigger
//! sequence (`waing/app.py`). A failed attempt never changes the history.
use crate::constraints::{Guard, SummaryModel, SummaryPermit};
use crate::{
    compaction::{self, Checkpoint, Entry, Failure, Mode, Summaries, rough},
    context::{self, Timing},
    contracts::Message,
    models::Model,
    runtime,
};
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex, MutexGuard,
    atomic::{AtomicBool, Ordering::SeqCst},
};

/// `SUMMARY_FAILURE_COOLDOWN_SECONDS` (`timing.py:15`).
const COOLDOWN_SECONDS: f64 = 600.0;
/// `DEFAULT_CONTEXT_LENGTH` (`app.py:65`), for a model that reports no window.
const FALLBACK_WINDOW: u64 = 32_000;
/// `max_overflow_attempts` (`timing.py:119`).
const OVERFLOW_ATTEMPTS: u32 = 3;

/// Monotonic seconds for the cooldown, wall-clock seconds for the saved
/// cooldown, and today's date for the summary prompt. Without `date` the
/// prompt carries the UTC date of `wall`.
pub struct Clock {
    pub monotonic: Box<dyn Fn() -> f64 + Send + Sync>,
    pub wall: Box<dyn Fn() -> f64 + Send + Sync>,
    pub date: Option<Box<dyn Fn() -> String + Send + Sync>>,
}
impl Default for Clock {
    fn default() -> Self {
        let start = std::time::Instant::now();
        Self {
            monotonic: Box::new(move || start.elapsed().as_secs_f64()),
            wall: Box::new(|| {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0.0, |d| d.as_secs_f64())
            }),
            date: None,
        }
    }
}
/// The civil date of a Unix time, in UTC.
fn utc_date(seconds: f64) -> String {
    let z = (seconds / 86_400.0).floor() as i64 + 719_468;
    let (era, day_of_era) = (z.div_euclid(146_097), z.rem_euclid(146_097));
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted + 2) / 5 + 1;
    let month = if shifted < 10 {
        shifted + 3
    } else {
        shifted - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Preflight,
    PostResponse,
    ErrorContext,
    Overflow,
    Manual,
}
impl Trigger {
    /// The name Python's ledger records.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Preflight => "preflight",
            Self::PostResponse => "post_response",
            Self::ErrorContext => "error_context",
            Self::Overflow => "overflow",
            Self::Manual => "manual",
        }
    }
}
/// One attempt, or one skip during a cooldown (`timing.py:53-67`).
#[derive(Clone, Debug, PartialEq)]
pub struct LedgerEntry {
    pub trigger: Trigger,
    pub tokens_before: u64,
    pub tokens_after: u64,
    pub compressed: bool,
    pub estimated_after: bool,
    pub summary_fallback: bool,
    pub summary_model_requested: Option<String>,
    pub summary_model_used: Option<String>,
    pub summary_model_fallback: bool,
    pub summary_model_error: Option<String>,
    pub stop_reason: Option<String>,
    pub first_kept_message_index: Option<usize>,
    pub error: Option<String>,
}
impl LedgerEntry {
    /// An attempt that changed nothing.
    fn unchanged(trigger: Trigger, tokens: u64, stop_reason: &str, error: Option<String>) -> Self {
        Self {
            trigger,
            tokens_before: tokens,
            tokens_after: tokens,
            compressed: false,
            estimated_after: false,
            summary_fallback: false,
            summary_model_requested: None,
            summary_model_used: None,
            summary_model_fallback: false,
            summary_model_error: None,
            stop_reason: Some(stop_reason.into()),
            first_kept_message_index: None,
            error,
        }
    }
}
/// The begin and end of an attempt (`compaction_adapter.py:38-52`).
#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Start {
        reason: &'static str,
    },
    End {
        reason: &'static str,
        compacted: bool,
        aborted: bool,
        will_retry: bool,
        error: Option<String>,
    },
}
/// What a compaction kept, for the caller that saves the chat.
#[derive(Clone, Debug, PartialEq)]
pub struct Compacted {
    /// Index, in the history before the change, of the first message kept
    /// after the summary.
    pub first_kept: usize,
}
/// What a recovery did with a failed answer (`app.py:866-930`). The failed
/// answer is retained when an interrupted recovery stops the run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Recovered {
    /// Ask the model again. Otherwise the run ends here.
    pub again: bool,
    /// Length of the context the recovery worked on: the history without the
    /// failed answer.
    pub context: usize,
    /// Set when the recovery compacted: see [`Compacted::first_kept`].
    pub first_kept: Option<usize>,
}
/// How one attempt differs from a threshold compaction.
#[derive(Clone, Copy, Default)]
struct Attempt {
    /// Clears an armed cooldown (`compressor.py:1699-1700`).
    force: bool,
    /// Summarise everything and keep no tail (`compressor.py:1746-1748`).
    whole: bool,
    /// The ledger marks the count after as an estimate (`timing.py:234`).
    estimated: bool,
}
// A provider can abort a partial summary without setting the caller's flag.
// Unlike an ordinary no-op, that outcome must never retry on a prior cut.
struct AttemptOutcome {
    done: Option<Compacted>,
    cancelled: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Status {
    /// Tokens at which a compaction starts.
    pub trigger: u64,
    /// A compaction ran and no provider has reported real usage since.
    pub awaiting: bool,
    pub compressions: u64,
    /// The chat is saved; see [`Owner::in_memory`].
    pub saved: bool,
    /// Compactions in a row that did not help (`_ineffective_compression_count`).
    /// At two, automatic compaction stops until real usage fits.
    pub strikes: u32,
}
struct Selection {
    model: Model,
    client: Option<Arc<dyn runtime::Model + Send>>,
}

struct State {
    active: Model,
    pending: Option<Selection>,
    // NextTurn overrides live for one invocation, just like its chat model.
    restore: Option<Selection>,
    selected: Option<Arc<dyn runtime::Model + Send>>,
    // Distinct even when switching back to a previously used client.
    revision: Arc<()>,
    trigger: u64,
    timing: Timing,
    /// Monotonic seconds; a summary failed and none is requested before this.
    cooldown_until: f64,
    /// Length of the history a compaction left (`compressor.py:1946-1949`).
    /// A history of that length holds nothing new to summarise.
    settled: Option<usize>,
    compressions: u64,
    ledger: Vec<LedgerEntry>,
    /// The output limit after an output-cap recovery (`session_models.py:249`).
    output_cap: Option<u64>,
    /// The `summaryCooldownUntil` already acted on: the one this owner wrote,
    /// or the one a reopened chat brought (`compressor.py:844-856`).
    cooldown_seen: f64,
    /// How Python holds the summary the last compaction wrote, in a chat that
    /// is not saved.
    written: Option<compaction::Written>,
}
type ProcessContext<'a> = dyn Fn(&[Message]) -> Vec<Value> + Sync + 'a;
pub struct Owner<'a> {
    processes: Option<&'a ProcessContext<'a>>,
    summarizer: &'a dyn runtime::Model,
    auxiliary: Option<(Model, &'a dyn runtime::Model)>,
    observer: Option<&'a (dyn Fn(&Event) + Sync)>,
    clock: Clock,
    /// The chat is saved (`compaction_adapter.py:87`). One that is not keeps
    /// its first messages in front of the summary.
    durable: bool,
    state: Mutex<State>,
}
fn identity(m: &Model) -> String {
    format!("{}/{}", m.provider, m.id)
}
/// `calculate_compaction_budget` for this pair of models (`app.py:1041-1066`).
fn trigger(active: &Model, auxiliary: Option<&Model>) -> u64 {
    let mut policy = context::Policy::new(active.context_window);
    policy.output = active.max_tokens;
    if let Some(m) = auxiliary {
        policy.summarizer = m.context_window;
        policy.summary_output = m.max_tokens;
    }
    policy.budget().map_or(u64::MAX, |b| b.trigger)
}
/// `calculate_prompt_tokens` (`waing/ai/context_estimate.py:38-45`).
fn prompt_tokens(answer: &Message) -> u64 {
    answer.fields.get("usage").map_or(0, |usage| {
        ["input", "cache_read", "cache_write"]
            .into_iter()
            .map(|key| usage[key].as_u64().unwrap_or_default())
            .fold(0, u64::saturating_add)
    })
}
fn stop_reason(m: &Message) -> Option<&str> {
    m.fields.get("stop_reason").and_then(Value::as_str)
}
fn describe(failure: &Failure) -> String {
    match failure {
        Failure::Unavailable(why) | Failure::Access(why) => why.clone(),
        Failure::Capacity => "the summary request does not fit the summary model".into(),
        Failure::Provider => "the summary model returned no usable summary".into(),
        Failure::Validation => "the summary failed validation".into(),
        Failure::Boundary | Failure::UnsafeBoundary => "no safe compaction boundary".into(),
        Failure::Cancelled => "Compaction cancelled".into(),
        Failure::InsufficientReduction => "nothing to compact".into(),
    }
}
impl<'a> Owner<'a> {
    /// `active` describes the chat's model. `summarizer` answers summary
    /// requests for that model: its client without tools or instructions.
    pub fn new(mut active: Model, summarizer: &'a dyn runtime::Model) -> Self {
        if active.context_window == 0 {
            active.context_window = FALLBACK_WINDOW;
        }
        let trigger = trigger(&active, None);
        Self {
            summarizer,
            auxiliary: None,
            observer: None,
            processes: None,
            clock: Clock::default(),
            durable: true,
            state: Mutex::new(State {
                active,
                pending: None,
                restore: None,
                selected: None,
                revision: Arc::new(()),
                trigger,
                timing: Timing::new(trigger, OVERFLOW_ATTEMPTS),
                cooldown_until: 0.0,
                settled: None,
                compressions: 0,
                ledger: vec![],
                output_cap: None,
                cooldown_seen: 0.0,
                written: None,
            }),
        }
    }
    /// Queue the resolved context window and tool-free summary client together.
    /// The host can replace a pending choice without invalidating an active call.
    pub fn queue_model(&self, model: Model, client: Arc<dyn runtime::Model + Send>) {
        let replaced = self.lock().pending.replace(Selection {
            model,
            client: Some(client),
        });
        drop(replaced);
    }

    /// Called at the boundary where the host makes its selection effective.
    /// Keep the auxiliary route, previous checkpoints and attempt accounting.
    pub fn apply_pending_model(&self) -> bool {
        let mut s = self.lock();
        let Some(selection) = s.pending.take() else {
            return false;
        };
        let superseded = s.restore.take();
        self.activate(s, selection);
        drop(superseded);
        true
    }

    /// Restore only if the route captured by this driver survived admission.
    /// An external switch supersedes even a scheduled restoration.
    pub(crate) fn begin_invocation(&self, expected: &Arc<()>) -> Option<Arc<()>> {
        let mut s = self.lock();
        if !Arc::ptr_eq(expected, &s.revision) {
            return None;
        }
        Some(match s.restore.take() {
            Some(base) => self.activate(s, base),
            None => s.revision.clone(),
        })
    }

    pub(crate) fn revision(&self) -> Arc<()> {
        self.lock().revision.clone()
    }

    pub(crate) fn select_model(
        &self,
        expected: &Arc<()>,
        model: Model,
        client: Arc<dyn runtime::Model + Send>,
    ) -> Option<Arc<()>> {
        let mut s = self.lock();
        if !Arc::ptr_eq(expected, &s.revision) {
            return None;
        }
        if s.restore.is_none() {
            s.restore = Some(Selection {
                model: s.active.clone(),
                client: s.selected.clone(),
            });
        }
        Some(self.activate(
            s,
            Selection {
                model,
                client: Some(client),
            },
        ))
    }

    fn activate(&self, mut s: MutexGuard<'_, State>, selection: Selection) -> Arc<()> {
        let Selection { mut model, client } = selection;
        if model.context_window == 0 {
            model.context_window = FALLBACK_WINDOW;
        }
        let threshold = trigger(&model, self.auxiliary.as_ref().map(|(m, _)| m));
        s.timing.recalibrate(threshold);
        s.trigger = threshold;
        s.output_cap = None;
        s.active = model;
        let revision = Arc::new(());
        s.revision = revision.clone();
        let previous = std::mem::replace(&mut s.selected, client);
        drop(s);
        drop(previous);
        revision
    }

    /// A dedicated summary model, tried first. The active model is the
    /// fallback (`compressor.py:1293-1334`).
    pub fn with_auxiliary(mut self, model: Model, client: &'a dyn runtime::Model) -> Self {
        {
            let state = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
            state.trigger = trigger(&state.active, Some(&model));
            state.timing = Timing::new(state.trigger, OVERFLOW_ATTEMPTS);
        }
        self.auxiliary = Some((model, client));
        self
    }
    /// Optional host lookup for saved checkpoints. It receives the original
    /// history and must only inspect processes belonging to this chat.
    pub fn with_process_context(mut self, resolve: &'a ProcessContext<'a>) -> Self {
        self.processes = Some(resolve);
        self
    }
    /// The begin and end of every attempt.
    pub fn with_events(mut self, observer: &'a (dyn Fn(&Event) + Sync)) -> Self {
        self.observer = Some(observer);
        self
    }
    /// For a chat that is not saved (`--no-session`): its first three
    /// messages are protected until the first compaction
    /// (`compressor.py:1068-1076`, `:1750`).
    pub fn in_memory(mut self) -> Self {
        self.durable = false;
        self
    }
    pub fn with_clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }
    pub fn status(&self) -> Status {
        let s = self.lock();
        Status {
            trigger: s.trigger,
            awaiting: s.timing.awaiting(),
            compressions: s.compressions,
            saved: self.durable,
            strikes: s.timing.strikes(),
        }
    }
    /// Every attempt and every skip during a cooldown, oldest first.
    pub fn ledger(&self) -> Vec<LedgerEntry> {
        self.lock().ledger.clone()
    }
    /// The state holds plain values, so a panic elsewhere cannot damage it.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn emit(&self, event: Event) {
        if let Some(observer) = self.observer {
            observer(&event)
        }
    }
    fn cooling(&self, s: &State) -> bool {
        (self.clock.monotonic)() < s.cooldown_until
    }
    /// `restore_summary_cooldown` (`compressor.py:844-856`): the newest
    /// summary of a chat says until when no summary is to be requested. Python
    /// reads it when the chat is opened (`session_persistence.py:135-141`);
    /// here the owner reads it when it first sees the chat, once per value.
    fn resume(&self, history: &[Message]) {
        let until = history
            .iter()
            .rev()
            .find(|m| m.role == "compactionSummary")
            .and_then(|m| m.fields.get("details")?.get("summaryCooldownUntil")?.as_f64())
            .unwrap_or(0.0);
        let mut s = self.lock();
        if until == s.cooldown_seen {
            return;
        }
        s.cooldown_seen = until;
        let remaining = until - (self.clock.wall)();
        if remaining > 0.0 {
            s.cooldown_until = (self.clock.monotonic)() + remaining;
        }
    }

    /// Before every model call (`timing.py:349-385`): the rough estimate
    /// decides, unless a compaction still waits for real usage.
    pub fn preflight(&self, history: &mut Vec<Message>, cancel: &AtomicBool) -> Option<Compacted> {
        self.preflight_guarded(None, history, cancel)
    }
    pub(crate) fn preflight_guarded(
        &self,
        guard: Option<&Guard<'_>>,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
    ) -> Option<Compacted> {
        self.resume(history);
        if cancel.load(SeqCst) || self.lock().timing.awaiting() {
            return None;
        }
        let tokens = rough(history);
        let revision = {
            let mut s = self.lock();
            let cooling = self.cooling(&s);
            if tokens >= s.trigger && cooling {
                let skipped = LedgerEntry::unchanged(Trigger::Preflight, tokens, "cooldown", None);
                s.ledger.push(skipped);
                return None;
            }
            if !s.timing.preflight(tokens, cooling) {
                return None;
            }
            s.revision.clone()
        };
        let options = Attempt {
            estimated: true,
            ..Attempt::default()
        };
        self.attempt(
            &revision,
            Trigger::Preflight,
            "threshold",
            history,
            cancel,
            options,
            guard,
        )
        .done
    }

    /// Once after a run (`app.py:851-856`, `timing.py:388-424`): the provider's
    /// real prompt tokens decide. An answer without usage counts as zero.
    pub fn post_response(
        &self,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
    ) -> Option<Compacted> {
        self.post_response_guarded(None, history, cancel, None)
    }
    pub(crate) fn post_response_guarded(
        &self,
        guard: Option<&Guard<'_>>,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        measured: Option<runtime::Measurements>,
    ) -> Option<Compacted> {
        self.resume(history);
        let answer = history.iter().rev().find(|m| m.role == "assistant")?;
        match stop_reason(answer) {
            // A provider error is not proof that the compacted request fit,
            // so the next preflight may compact again (`app.py:888-892`).
            Some("error") => {
                self.lock().timing.failed();
                return None;
            }
            Some("aborted") => return None,
            _ => {}
        }
        let real = match measured {
            None => prompt_tokens(answer),
            Some(usage) => match usage.prompt {
                Some(tokens) => tokens,
                None => {
                    // Reopen preflight without judging the previous cut by
                    // output, billing totals or cache counters alone.
                    let mut s = self.lock();
                    s.timing.failed();
                    s.timing.reset_overflow();
                    return None;
                }
            },
        };
        let revision = {
            let mut s = self.lock();
            let cooling = self.cooling(&s);
            let due = s.timing.response(real.min(i64::MAX as u64) as i64, cooling);
            // `compaction_coordinator.py:443-444`.
            s.timing.reset_overflow();
            if real >= s.trigger && cooling {
                let skipped = LedgerEntry::unchanged(Trigger::PostResponse, real, "cooldown", None);
                s.ledger.push(skipped);
                return None;
            }
            if !due || cancel.load(SeqCst) {
                return None;
            }
            s.revision.clone()
        };
        let options = Attempt {
            estimated: true,
            ..Attempt::default()
        };
        self.attempt(
            &revision,
            Trigger::PostResponse,
            "threshold",
            history,
            cancel,
            options,
            guard,
        )
        .done
    }

    /// A provider error ended a call (`app.py:731-734`, `:745-748`). An
    /// output-cap error lowers the output limit through `limit_output`, which
    /// says whether the client can; a context overflow forces a compaction, at
    /// most three times until an answer arrives. Either takes the failed answer
    /// out of the context. `None`: neither applies and nothing changed.
    pub fn recover(
        &self,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        limit_output: &dyn Fn(u64) -> bool,
    ) -> Option<Recovered> {
        self.recover_guarded(None, history, cancel, limit_output)
    }
    pub(crate) fn recover_guarded(
        &self,
        guard: Option<&Guard<'_>>,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        limit_output: &dyn Fn(u64) -> bool,
    ) -> Option<Recovered> {
        self.resume(history);
        let at = history.iter().rposition(|m| m.role == "assistant")?;
        if stop_reason(&history[at]) != Some("error") || cancel.load(SeqCst) {
            return None;
        }
        let error = history[at]
            .fields
            .get("error_message")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        // The answer can be asked for again only after a question.
        let open = |history: &[Message]| history.last().is_some_and(|m| m.role != "assistant");
        if let Some(available) = context::available_output(&error) {
            // `_recover_output_cap` (`app.py:908-930`): no compaction.
            let (current, revision) = {
                let s = self.lock();
                (
                    s.output_cap.unwrap_or(s.active.max_tokens),
                    s.revision.clone(),
                )
            };
            let available = available.max(1);
            // The client is asked while the owner is free to answer it.
            if current > 0 && available >= current || !limit_output(available) {
                return None;
            }
            let mut s = self.lock();
            if cancel.load(SeqCst) || !Arc::ptr_eq(&revision, &s.revision) {
                return None;
            }
            s.output_cap = Some(available);
            s.timing.reset_overflow();
            drop(s);
            history.remove(at);
            return Some(Recovered {
                again: open(history.as_slice()),
                context: history.len(),
                first_kept: None,
            });
        }
        if !context::is_overflow(&error) {
            return None;
        }
        // `_recover_context_overflow` (`app.py:866-882`) and
        // `recover_overflow` (`timing.py:463-487`).
        let failed = history.remove(at);
        let context = history.len();
        let (allowed, revision) = {
            let mut s = self.lock();
            (s.timing.try_overflow(), s.revision.clone())
        };
        if !allowed {
            // The attempts are spent: a transaction that does nothing
            // (`compaction_coordinator.py:481-494`, `timing.py:470-471`).
            self.emit(Event::Start { reason: "overflow" });
            self.emit(Event::End {
                reason: "overflow",
                compacted: false,
                aborted: false,
                will_retry: false,
                error: None,
            });
            return Some(Recovered {
                again: false,
                context,
                first_kept: None,
            });
        }
        let options = Attempt {
            force: true,
            ..Attempt::default()
        };
        let AttemptOutcome { done, cancelled } = self.attempt(
            &revision,
            Trigger::Overflow,
            "overflow",
            history,
            cancel,
            options,
            guard,
        );
        let caller_cancelled = cancel.load(SeqCst);
        if done.is_none()
            && (!Arc::ptr_eq(&revision, &self.revision())
                || guard.and_then(Guard::summary_failure).is_some()
                || (cancelled && !caller_cancelled))
        {
            // Explicitly finish recovery so a transport retry cannot remove
            // the original error or schedule another call in this turn.
            history.insert(at, failed);
            return Some(Recovered {
                again: false,
                context,
                first_kept: None,
            });
        }
        if done.is_none() && caller_cancelled {
            // A cancelled recovery leaves the chat as it was
            // (`compaction_coordinator.py:516-517`).
            history.insert(at, failed);
            return None;
        }
        // A chat that already holds a summary is asked again as it is.
        let recovered = done.is_some() || history.iter().any(|m| m.role == "compactionSummary");
        Some(Recovered {
            again: recovered && open(history.as_slice()),
            context,
            first_kept: done.map(|c| c.first_kept),
        })
    }

    /// The run ended on a failed answer (`app.py:884-906`, `timing.py:428-460`).
    /// A provider error reopens preflight. Then, unless this run already
    /// compacted, a context over the trigger is summarised whole: no tail is
    /// kept.
    pub fn failed_run(
        &self,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        just_compacted: bool,
    ) -> Option<Compacted> {
        self.failed_run_guarded(None, history, cancel, just_compacted)
    }
    pub(crate) fn failed_run_guarded(
        &self,
        guard: Option<&Guard<'_>>,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        just_compacted: bool,
    ) -> Option<Compacted> {
        self.resume(history);
        let answer = history.iter().rev().find(|m| m.role == "assistant")?;
        match stop_reason(answer) {
            Some("error") => self.lock().timing.failed(),
            Some("aborted") => {}
            _ => return None,
        }
        if just_compacted || cancel.load(SeqCst) {
            return None;
        }
        let tokens = rough(history);
        let revision = {
            // During a cooldown nothing is due and nothing is recorded
            // (`app.py:895-898`, `compressor.py:692-696`).
            let s = self.lock();
            let cooling = self.cooling(&s);
            if !s.timing.due(tokens, cooling) {
                return None;
            }
            s.revision.clone()
        };
        let options = Attempt {
            whole: true,
            estimated: true,
            ..Attempt::default()
        };
        self.attempt(
            &revision,
            Trigger::ErrorContext,
            "threshold",
            history,
            cancel,
            options,
            guard,
        )
        .done
    }

    /// Once after a run, in the order of `app.py:745-760`. `started` is
    /// [`Status::compressions`] when the run began; `recovered` is what
    /// [`Owner::recover`] returned in this run, if it acted. After a recovery
    /// only an answer that arrived is examined, and after one that could not
    /// ask again, nothing is.
    pub fn after_run(
        &self,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        started: u64,
        recovered: Option<Recovered>,
    ) -> Option<Compacted> {
        self.after_run_guarded(None, history, cancel, started, recovered, None)
    }
    pub(crate) fn after_run_guarded(
        &self,
        guard: Option<&Guard<'_>>,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        started: u64,
        recovered: Option<Recovered>,
        measured: Option<runtime::Measurements>,
    ) -> Option<Compacted> {
        let failed = matches!(
            history
                .iter()
                .rev()
                .find(|m| m.role == "assistant")
                .and_then(stop_reason),
            Some("error" | "aborted")
        );
        match recovered {
            Some(r) if failed || !r.again => None,
            None if failed => {
                let just_compacted = self.lock().compressions > started;
                self.failed_run_guarded(guard, history, cancel, just_compacted)
            }
            _ => self.post_response_guarded(guard, history, cancel, measured),
        }
    }

    /// One transaction (`compaction_coordinator.py:720-752`) around one run of
    /// the compressor (`timing.py:249-346`). The history changes in a single
    /// assignment, and only after the summary and the new history both exist.
    fn attempt(
        &self,
        revision: &Arc<()>,
        trigger: Trigger,
        reason: &'static str,
        history: &mut Vec<Message>,
        cancel: &AtomicBool,
        options: Attempt,
        guard: Option<&Guard<'_>>,
    ) -> AttemptOutcome {
        self.emit(Event::Start { reason });
        let before = rough(history);
        let (active, selected, nothing_new, compacted_before, over, written) = {
            let mut s = self.lock();
            if !Arc::ptr_eq(revision, &s.revision) {
                s.ledger
                    .push(LedgerEntry::unchanged(trigger, before, "aborted", None));
                drop(s);
                self.emit(Event::End {
                    reason,
                    compacted: false,
                    aborted: true,
                    will_retry: false,
                    error: None,
                });
                return AttemptOutcome {
                    done: None,
                    cancelled: true,
                };
            }
            // `compressor.py:1704-1717`: not for a whole-chat summary.
            let nothing_new = !options.whole
                && s.settled == Some(history.len())
                && history.iter().any(|m| m.role == "compactionSummary");
            let over = options.force || before >= s.trigger;
            let written = s.written.filter(|_| !self.durable);
            (
                s.active.clone(),
                s.selected.clone(),
                nothing_new,
                s.compressions > 0,
                over,
                written,
            )
        };
        let result = if nothing_new {
            Err((Failure::InsufficientReduction, false))
        } else {
            let policy = (options.whole, compacted_before, over, written);
            match SummaryPermit::new(guard) {
                Ok(permit) => {
                    let client: &dyn runtime::Model = match &selected {
                        Some(client) => client.as_ref(),
                        None => self.summarizer,
                    };
                    let generated =
                        self.generate(&active, client, history, cancel, &permit, policy);
                    if permit.valid() {
                        generated
                    } else {
                        Err((Failure::Cancelled, false))
                    }
                }
                Err(_) => Err((Failure::Cancelled, false)),
            }
        };
        let requested = identity(self.auxiliary.as_ref().map_or(&active, |(m, _)| m));
        let mut failed = guard.and_then(Guard::summary_failure).map(str::to_owned);
        let mut s = self.lock();
        // Revalidate while holding the publication lock. A stale response
        // must not change history, start a cooldown or count as a strike.
        let result = if !cancel.load(SeqCst) && Arc::ptr_eq(revision, &s.revision) {
            result
        } else {
            Err((Failure::Cancelled, false))
        };
        let cancelled = matches!(result, Err((Failure::Cancelled, _)));
        // A forced attempt bypasses the cooldown while it runs. Only a
        // current, uncancelled attempt may clear it or install a new one.
        if options.force && !cancelled {
            s.cooldown_until = 0.0;
        }
        let (done, aborted) = match result {
            Ok((compacted, head, first_kept, checkpoint)) => {
                // Python measures the compressor's own result, in which old
                // images are text, also for a saved chat that then reads its
                // images again (`compressor.py:1945`, `timing.py:306`, `:384`).
                let after = {
                    let mut measured = compacted.clone();
                    compaction::strip_images(&mut measured);
                    rough(&measured)
                };
                *history = compacted;
                s.settled = Some(history.len());
                s.compressions += 1;
                s.written = Some(compaction::written(&history[..head], &history[head + 1..]));
                // `_mark_compressed` (`timing.py:204-209`).
                s.timing.compressed(after);
                let details = &checkpoint.details;
                let fallback = details["summaryFallback"] == true;
                if fallback {
                    // `_try_generate_summary` (`compressor.py:1829-1851`): the
                    // static summary is written and no model is asked again
                    // for a while.
                    s.cooldown_until = (self.clock.monotonic)() + COOLDOWN_SECONDS;
                    s.cooldown_seen = details["summaryCooldownUntil"].as_f64().unwrap_or(0.0);
                }
                let model = &details["summaryModel"];
                let text = |v: &Value| v.as_str().map(str::to_owned);
                s.ledger.push(LedgerEntry {
                    trigger,
                    tokens_before: before,
                    tokens_after: after,
                    compressed: true,
                    estimated_after: options.estimated,
                    summary_fallback: fallback,
                    summary_model_requested: Some(requested),
                    // No model wrote a fallback summary.
                    summary_model_used: (!fallback)
                        .then(|| text(&model["used"]).unwrap_or_else(|| identity(&active))),
                    summary_model_fallback: model["fallback"] == true,
                    summary_model_error: text(&model["error"])
                        .or_else(|| text(&details["lastSummaryError"])),
                    stop_reason: None,
                    first_kept_message_index: Some(first_kept),
                    error: None,
                });
                (Some(Compacted { first_kept }), false)
            }
            Err((Failure::InsufficientReduction, strike)) => {
                if strike {
                    // `_middle_for_summary` (`compressor.py:1823-1827`).
                    s.timing.strike();
                }
                let entry =
                    LedgerEntry::unchanged(trigger, before, "protected_recent_context", None);
                s.ledger.push(entry);
                (None, false)
            }
            Err((Failure::Cancelled, _)) => {
                let entry = LedgerEntry::unchanged(trigger, before, "aborted", None);
                s.ledger.push(entry);
                (None, true)
            }
            Err((Failure::Access(why), _)) => {
                // The summary model refused the key or could not be reached:
                // the chat stays as it is, the attempt ends aborted and the
                // cooldown starts (`compressor.py:2016-2024`, `:1853-1873`,
                // `timing.py:226-229`).
                s.cooldown_until = (self.clock.monotonic)() + COOLDOWN_SECONDS;
                let mut entry = LedgerEntry::unchanged(trigger, before, "aborted", None);
                entry.summary_model_requested = Some(requested);
                entry.summary_model_error = Some(why);
                s.ledger.push(entry);
                (None, true)
            }
            Err((failure, _)) => {
                // Any other failure is the transaction's own
                // (`timing.py:290-304`, `compaction_coordinator.py:731-740`):
                // the cooldown starts and the end says what failed.
                s.cooldown_until = (self.clock.monotonic)() + COOLDOWN_SECONDS;
                let why = describe(&failure);
                let prefix = match trigger {
                    Trigger::Overflow => "Context overflow recovery failed",
                    _ => "Auto-compaction failed",
                };
                failed = Some(format!("{prefix}: {why}"));
                let entry = LedgerEntry::unchanged(trigger, before, "failed", Some(why));
                s.ledger.push(entry);
                (None, false)
            }
        };
        drop(s);
        self.emit(Event::End {
            reason,
            compacted: done.is_some(),
            aborted,
            // Only an overflow recovery asks the model again, and it does so
            // too when the chat already holds a summary (`:481-512`,
            // `timing.py:482-487`).
            will_retry: trigger == Trigger::Overflow
                && !cancelled
                && (done.is_some() || history.iter().any(|m| m.role == "compactionSummary")),
            error: failed,
        });
        AttemptOutcome { done, cancelled }
    }

    /// Saved chats restore the original suffix. Unsaved chats keep the
    /// compressor's messages, including converted rows in the protected head.
    fn generate(
        &self,
        active: &Model,
        client: &dyn runtime::Model,
        history: &[Message],
        cancel: &AtomicBool,
        permit: &SummaryPermit<'_>,
        (whole, compacted_before, over, written): (bool, bool, bool, Option<compaction::Written>),
    ) -> Result<(Vec<Message>, usize, usize, Checkpoint), (Failure, bool)> {
        // SessionCompactionAdapter.apply_result uses the compressor output
        // directly without a store. Carry original indices for first_kept.
        let unsaved = (!self.durable)
            .then(|| compaction::compressor_view(history, written.is_some()));
        let messages = unsaved.as_ref().map_or(history, |(_, view)| view.as_slice());
        // What stays in front of the summary (`compressor.py:1745-1770`).
        let (head, whole) = if whole {
            (0, true)
        } else {
            let head = compaction::protected_head(messages, self.durable, compacted_before);
            if head < messages.len() {
                (head, false)
            } else {
                let first = compaction::emergency_head(messages, head, over)
                    .ok_or((Failure::InsufficientReduction, false))?;
                (first, true)
            }
        };
        let rows: Vec<Entry> = messages
            .iter()
            .enumerate()
            .skip(head)
            .map(|(i, m)| Entry {
                id: unsaved.as_ref().map_or(i, |(source, _)| source[i]).to_string(),
                message: m.clone(),
            })
            .collect();
        let wall = (self.clock.wall)();
        let date = match &self.clock.date {
            Some(date) => date(),
            None => utc_date(wall),
        };
        let primary = SummaryModel(client, permit);
        let auxiliary = self
            .auxiliary
            .as_ref()
            .map(|(model, client)| (model, SummaryModel(*client, permit)));
        let summaries = Summaries {
            active,
            auxiliary: auxiliary
                .as_ref()
                .map(|(m, client)| (*m, client as &dyn runtime::Model)),
            date: &date,
            now: wall.max(0.0) as u64,
        };
        let checkpoint = match (whole, written) {
            (true, _) => summaries.generate_whole(&primary, &rows, cancel),
            (false, Some(written)) => summaries.generate_unsaved(&primary, &rows, written, cancel),
            (false, None) => summaries.generate(&primary, &rows, Mode::Normal, cancel),
        };
        // Nothing lies between the summary and the kept rows: a strike.
        let mut checkpoint = checkpoint.map_err(|f| {
            let strike = f == Failure::InsufficientReduction;
            (f, strike)
        })?;
        if self.durable
            && !cancel.load(SeqCst)
            && let Some(resolve) = self.processes
        {
            checkpoint.attach_processes(resolve(history));
        }
        let restored = checkpoint.restore(&rows).map_err(|f| (f, false))?;
        if cancel.load(SeqCst) {
            return Err((Failure::Cancelled, false));
        }
        let first_kept = checkpoint
            .first_kept_entry_id
            .parse()
            .unwrap_or(history.len());
        let mut compacted = messages[..head].to_vec();
        compacted.extend(restored.into_iter().map(|e| e.message));
        compacted[head]
            .fields
            .insert("summaryUsage".into(), json!(checkpoint.usage));
        // A saved chat is read again from its file, images and all
        // (`compaction_adapter.py:164-192`); only a chat that is not saved
        // holds the compressor's own result (`compressor.py:1945`).
        if !self.durable {
            compaction::strip_images(&mut compacted);
        }
        Ok((compacted, head, first_kept, checkpoint))
    }
}
