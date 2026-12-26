//! Coordination of supervised workers. **Parked** by owner decision (19
//! December 2026, gate 26.15 deferred): orchestration belongs to the
//! application, and the SDK core keeps sub-agent spawn (`delegation`).
//!
//! The modules below are the reference's coordination store on its
//! `state.sqlite3`, compiled and tested, and nothing calls them except the
//! read-only `waing coordination status` and `peek`. No tool is offered
//! to a model from here. Switching it on means porting the reference's
//! parent tools (`coordination_runtime/tools.py`) over this store and
//! registering them as one more application feature in
//! `waing-cli/src/features.rs`; `.superpowers/handover/coordination-parked.md`
//! lists what is merged, what is not ported and where to resume.
//!
//! The rest of this file is an older model (known issue WP10b-14, Class 3):
//! synthetic, one-assignment runs with a logical clock starting at zero, on
//! tables of its own that the application cannot store or read. Only the
//! trusted host may supply identities, canonical workspace keys, request and
//! output digests, lock ownership and shutdown evidence. A launch is an
//! instruction returned after commit; never replay it on reopen. Worker
//! epoch one denotes the only host attempt in this model. It is deleted,
//! with `tests/coordination.rs`, when the tools are served by the store.
pub mod approvals;
pub mod messages;
pub mod outputs;
pub mod paging;
pub mod pyjson;
pub mod reports;
pub mod scheduling;
pub mod store;

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy)]
pub struct Owner<'a> {
    pub session: &'a str,
    pub epoch: u64,
}

#[derive(Clone, Copy)]
pub struct Intent<'a> {
    pub user: bool,
    pub planning: bool,
    pub message: &'a str,
    pub delegation: bool,
    pub supervise: bool,
}

#[derive(Clone, Copy)]
pub enum Action<'a> {
    Approve(Intent<'a>),
    Renew {
        now: u64,
        locked: bool,
    },
    /// Replace the coordinator after the old owner has stopped.
    Transfer {
        now: u64,
        stopped: bool,
    },
    Dispatch {
        request: &'a str,
        digest: &'a str,
        worker: &'a str,
        path: &'a str,
    },
    Lost,
    /// The user retains the worker and workspace. No automatic cleanup.
    Takeover,
    Release {
        explicit: bool,
        exited: bool,
    },
    /// Request ID and question body.
    Ask(&'a str, &'a str),
    /// Question ID, reply request ID and answer.
    Reply(&'a str, &'a str, &'a str),
    Send(&'a str),
    Process(usize),
    Ack(usize),
    Report(&'a str),
    Finalize {
        quiet: bool,
    },
    Accept(&'a str),
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
pub enum Phase {
    #[default]
    Planned,
    Running,
    Unknown,
    TakenOver,
    Released,
    Reported,
    Review,
    Succeeded,
}

#[derive(PartialEq, Serialize, Deserialize)]
struct Assignment {
    request: String,
    digest: String,
    worker: String,
    path: String,
}

#[derive(Debug, PartialEq)]
pub enum Effect {
    Saved,
    Launch,
    Duplicate,
}

#[derive(Debug, PartialEq)]
pub enum Error {
    Denied,
    Storage,
    Conflict,
    Unknown,
}

impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        Self::Storage
    }
}

impl From<serde_json::Error> for Error {
    fn from(_: serde_json::Error) -> Self {
        Self::Storage
    }
}

#[derive(Serialize, Deserialize, Default)]
pub struct Question {
    pub id: String,
    pub body: String,
    pub reply: Option<(String, String)>,
}

#[derive(Serialize, Deserialize, Default)]
pub struct Run {
    pub questions: Vec<Question>,
    pub approval: Option<String>,
    pub epoch: u64,
    pub until: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_observed: Option<u64>,
    pub phase: Phase,
    assignment: Option<Assignment>,
    pub inbox: Vec<String>,
    pub notices: Vec<String>,
    pub acked: usize,
    processed: Option<usize>,
    report: Option<String>,
}

pub fn create(db: &mut Connection, id: &str, session: &str) -> Result<(), Error> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS coordination_runs(
            id TEXT PRIMARY KEY, owner TEXT NOT NULL, state TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS coordination_paths(
            path TEXT PRIMARY KEY, run_id TEXT UNIQUE NOT NULL, worker TEXT UNIQUE NOT NULL
        )",
    )?;
    db.execute(
        "INSERT INTO coordination_runs VALUES(?,?,?)",
        params![
            id,
            session,
            serde_json::to_string(&Run {
                epoch: 1,
                until: 60,
                ..Run::default()
            })?
        ],
    )?;
    Ok(())
}

pub fn read(db: &Connection, id: &str) -> Result<Run, Error> {
    let state: String = db.query_row(
        "SELECT state FROM coordination_runs WHERE id=?",
        [id],
        |r| r.get(0),
    )?;
    Ok(serde_json::from_str(&state)?)
}

pub fn apply(db: &mut Connection, id: &str, owner: Owner, action: Action) -> Result<Effect, Error> {
    apply_inner(db, id, owner, action, None)
}

/// The host supplies monotonic seconds relative to run creation. Once a run
/// has entered timed operation, callers cannot fall back to the untimed API.
pub fn apply_at(
    db: &mut Connection,
    id: &str,
    owner: Owner,
    action: Action,
    now: u64,
) -> Result<Effect, Error> {
    apply_inner(db, id, owner, action, Some(now))
}
fn apply_inner(
    db: &mut Connection,
    id: &str,
    owner: Owner,
    action: Action,
    now: Option<u64>,
) -> Result<Effect, Error> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut run = read(&tx, id)?;
    let parent: String = tx.query_row(
        "SELECT owner FROM coordination_runs WHERE id=?",
        [id],
        |r| r.get(0),
    )?;
    authorize(&run, &parent, owner, action)?;
    if let Some(now) = now {
        if run.last_observed.is_some_and(|previous| now < previous) {
            return Err(Error::Denied);
        }
        run.last_observed = Some(now);
        let valid = match action {
            Action::Renew {
                now: timestamp,
                locked,
            } => timestamp == now && (now < run.until || locked),
            Action::Transfer {
                now: timestamp,
                stopped,
            } => timestamp == now && stopped,
            _ => now < run.until,
        };
        if !valid {
            // Persist the observed high-water mark even for an expired lease.
            tx.execute(
                "UPDATE coordination_runs SET state=? WHERE id=?",
                params![serde_json::to_string(&run)?, id],
            )?;
            tx.commit()?;
            return Err(Error::Denied);
        }
    } else if run.last_observed.is_some() {
        return Err(Error::Denied);
    }
    let effect = transition(&tx, id, &parent, &mut run, action)?;
    tx.execute(
        "UPDATE coordination_runs SET state=? WHERE id=?",
        params![serde_json::to_string(&run)?, id],
    )?;
    tx.commit()?;
    Ok(effect)
}

fn authorize(run: &Run, parent: &str, owner: Owner, action: Action) -> Result<(), Error> {
    let worker_action = matches!(
        action,
        Action::Ask(..) | Action::Process(_) | Action::Ack(_) | Action::Report(_)
    );
    let authorized = if worker_action {
        (run.phase == Phase::Running
            || (run.phase == Phase::Reported && matches!(action, Action::Report(_))))
            && run
                .assignment
                .as_ref()
                .is_some_and(|a| a.worker == owner.session)
            && owner.epoch == 1
    } else {
        owner.session == parent && run.epoch == owner.epoch
    };
    if !authorized {
        return Err(Error::Denied);
    }
    Ok(())
}

fn transition(
    tx: &rusqlite::Transaction<'_>,
    id: &str,
    parent: &str,
    run: &mut Run,
    action: Action,
) -> Result<Effect, Error> {
    if run.phase == Phase::Unknown
        && !matches!(
            action,
            Action::Renew { .. } | Action::Transfer { .. } | Action::Takeover
        )
    {
        return if matches!(action, Action::Lost) {
            Ok(Effect::Duplicate)
        } else {
            Err(Error::Unknown)
        };
    }
    let effect = match action {
        Action::Approve(intent) => {
            if !intent.user
                || intent.planning
                || !intent.supervise
                || !intent.delegation
                || intent.message.trim().is_empty()
            {
                return Err(Error::Denied);
            }
            run.approval = Some(intent.message.into());
            Effect::Saved
        }
        Action::Renew { now, locked } => {
            if now >= run.until && !locked {
                return Err(Error::Denied);
            }
            run.until = now.saturating_add(60);
            Effect::Saved
        }
        Action::Transfer { now, stopped } => {
            if !stopped {
                return Err(Error::Denied);
            }
            run.epoch = run.epoch.checked_add(1).ok_or(Error::Conflict)?;
            run.until = now.saturating_add(60);
            Effect::Saved
        }
        Action::Dispatch {
            request,
            digest,
            worker,
            path,
        } => {
            let assignment = Assignment {
                request: request.into(),
                digest: digest.into(),
                worker: worker.into(),
                path: path.into(),
            };
            if run.approval.is_none()
                || worker == parent
                || [worker, request, digest, path]
                    .iter()
                    .any(|v| v.trim().is_empty())
            {
                return Err(Error::Denied);
            }
            if let Some(existing) = &run.assignment {
                return if existing == &assignment {
                    Ok(Effect::Duplicate)
                } else {
                    Err(Error::Conflict)
                };
            }
            if path.split('/').any(|part| matches!(part, "" | "." | "..")) || path.contains('\\') {
                return Err(Error::Denied);
            }
            if tx.execute(
                "INSERT OR IGNORE INTO coordination_paths VALUES(?,?,?)",
                params![path, id, worker],
            )? != 1
            {
                return Err(Error::Conflict);
            }
            run.assignment = Some(assignment);
            run.phase = Phase::Running;
            Effect::Launch
        }
        Action::Lost if matches!(run.phase, Phase::Running | Phase::Reported) => {
            run.phase = Phase::Unknown;
            run.notices.push("outcome_unknown".into());
            Effect::Saved
        }
        Action::Takeover if run.assignment.is_some() && run.phase != Phase::Released => {
            run.phase = Phase::TakenOver;
            Effect::Saved
        }
        Action::Release { explicit: true, .. } if run.phase == Phase::Released => Effect::Duplicate,
        Action::Release {
            explicit: true,
            exited: true,
        } if run.phase == Phase::Succeeded => {
            if tx.execute("DELETE FROM coordination_paths WHERE run_id=?", [id])? != 1 {
                return Err(Error::Conflict);
            }
            run.phase = Phase::Released;
            Effect::Saved
        }
        Action::Ask(key, body) => {
            if let Some(q) = run.questions.iter().find(|q| q.id == key) {
                return if q.body == body {
                    Ok(Effect::Duplicate)
                } else {
                    Err(Error::Conflict)
                };
            }
            if run.questions.iter().any(|q| q.reply.is_none()) {
                return Err(Error::Conflict);
            }
            run.questions.push(Question {
                id: key.into(),
                body: body.into(),
                reply: None,
            });
            Effect::Saved
        }
        Action::Reply(key, request, body) if run.phase == Phase::Running => {
            let q = run
                .questions
                .iter_mut()
                .find(|q| q.id == key)
                .ok_or(Error::Denied)?;
            if let Some((prior, text)) = &q.reply {
                return if prior == request && text == body {
                    Ok(Effect::Duplicate)
                } else {
                    Err(Error::Conflict)
                };
            }
            q.reply = Some((request.into(), body.into()));
            run.inbox.push(body.into());
            Effect::Saved
        }
        Action::Send(body) if matches!(run.phase, Phase::Running | Phase::Reported) => {
            run.report = None;
            run.phase = Phase::Running;
            run.inbox.push(body.into());
            Effect::Saved
        }
        Action::Process(index) if index == run.acked && index < run.inbox.len() => {
            run.processed = Some(index);
            Effect::Saved
        }
        Action::Ack(index) if run.processed == Some(index) => {
            run.acked = index + 1;
            run.processed = None;
            Effect::Saved
        }
        Action::Report(digest) if run.phase == Phase::Reported => {
            if run.report.as_deref() != Some(digest) {
                return Err(Error::Conflict);
            }
            Effect::Duplicate
        }
        Action::Report(digest)
            if run.questions.iter().all(|q| q.reply.is_some())
                && run.acked == run.inbox.len()
                && !digest.is_empty() =>
        {
            run.report = Some(digest.into());
            run.phase = Phase::Reported;
            Effect::Saved
        }
        Action::Finalize { quiet: true } if run.phase == Phase::Reported => {
            run.phase = Phase::Review;
            Effect::Saved
        }
        Action::Accept(digest)
            if run.phase == Phase::Review && run.report.as_deref() == Some(digest) =>
        {
            run.phase = Phase::Succeeded;
            Effect::Saved
        }
        Action::Release { .. } | Action::Takeover => return Err(Error::Denied),
        _ => return Err(Error::Conflict),
    };
    Ok(effect)
}
