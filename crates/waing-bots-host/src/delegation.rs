//! Local work reservations.
//! Settlement requires verified exit evidence from the coordination owner.
//! No worker executes here.

use crate::{Host, Result, groups::*, turns::Audience};
use rusqlite::{OptionalExtension, params};
#[derive(Clone, Debug)]
pub struct Work {
    pub id: i64,
    pub generation: i64,
}
impl Host {
    pub fn delegate(&self, item: &str, a: &Audience, workspace: &str, rev: i64) -> Result<Work> {
        owner(a)?;
        self.lifecycle(|t| {
            work_schema(t)?;
            let job = t.query_row(
                "INSERT INTO work(item,workspace,gen)
                SELECT id,?1,rev+1
                FROM work_items
                WHERE id=?2
                AND rev=?3
                AND human=0
                AND status<4
                AND NOT EXISTS(SELECT 1
                FROM work
                WHERE item=?2
                AND gen=?3+1)
                AND NOT EXISTS(SELECT 1
                FROM work
                WHERE (workspace=?1 OR item=?2)
                AND report IS NULL)
                RETURNING id,gen",
                params![workspace, item, rev],
                |r| {
                    Ok(Work {
                        id: r.get(0)?,
                        generation: r.get(1)?,
                    })
                },
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => crate::fault("work_unavailable"),
                other => db(other),
            })?;
            // An item can move to another Bot. Pin the original room now so a
            // later reassignment cannot move a workspace or its report.
            t.execute(
                "INSERT INTO work_origin(work,generation,bot,chat)
                 SELECT ?1,?2,r.bot,r.id FROM work_items i JOIN rooms r ON r.id=i.room
                 WHERE i.id=?3", params![job.id,job.generation,item],
            ).map_err(db)?;
            Ok(job)
        })
    }
    pub fn settle(&self, w: &Work, verified: bool, report: &str) -> Result<bool> {
        if !verified || report.is_empty() {
            return Ok(false);
        }
        self.lifecycle(|t| {
            work_schema(t)?;
            t.execute(
                "UPDATE work
                SET report=?
                WHERE id=?
                AND gen=?
                AND NOT EXISTS(SELECT 1 FROM supervised_items s WHERE s.work=work.id)
                AND report IS NULL",
                params![report, w.id, w.generation],
            )
            .map(|n| n > 0)
            .map_err(db)
        })
    }
}
impl Host {
    pub fn not_started(&self, room: &str, run: &str, text: &str) -> Result<()> {
        self.lifecycle(|t| {
            t.execute(
                "INSERT INTO cards(id,room,body) VALUES(?,?,?)",
                [run, room, text],
            )
            .map(drop)
            .map_err(db)
        })
    }
    /// The owner's Send again on a run that could not start: the text its card kept goes to the
    /// card's chat once, ever. The run must be the named bot's.
    pub fn send_again(&self, room: &str, a: &Audience, bot: &str, run: &str) -> Result<()> {
        owner(a)?;
        self.lifecycle(|t| send_again_in(t, room, a, bot, run))
    }
}

pub(crate) fn send_again_in(
    t: &rusqlite::Transaction<'_>, room: &str, a: &Audience, bot: &str, run: &str,
) -> Result<()> {
    owner(a)?;
    let card: Option<(bool, String)> = t.query_row(
        "SELECT c.spent,c.body FROM cards c JOIN rooms r ON r.id=c.room
         WHERE c.id=? AND c.room=? AND r.bot=?",
        [run, room, bot], |r| Ok((r.get(0)?, r.get(1)?)),
    ).optional().map_err(db)?;
    let Some((spent, body)) = card else { return Err(crate::fault("run_not_found")) };
    if spent {
        return Err(crate::fault("run_already_sent"));
    }
    t.execute("UPDATE cards SET spent=1 WHERE id=? AND room=?", [run, room]).map_err(db)?;
    append(t, room, a, &body).map(drop)
}

/// Which worker a bot's conversation handed its work to (Orca `BotWorkStore`): links only. The
/// worker's state is read live by the caller and passed to `check_work`.
#[derive(Debug, Clone, Copy)]
pub struct Bind<'a> {
    pub bot: &'a str,
    /// A connector name ("slack", "github", ...) or "chat" for one of the bot's own chats.
    pub source: &'a str,
    pub address: &'a str,
    pub task: &'a str,
    pub dispatch: &'a str,
    /// "local", or the paired server's id.
    pub host: &'a str,
}
/// A row as it was read: a close names its generation, so a later row is never touched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WorkRef {
    pub row: i64,
    pub generation: i64,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkRow {
    pub at: WorkRef,
    pub dispatch: String,
    pub host: String,
    /// The conversation's default for follow-ups; a superseded row stays live for its links.
    pub current: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Stopped,
    TaskGone,
    WorkspaceGone,
    ThreadGone,
    OwnerReset,
    Superseded,
    BotGone,
    StartFailed,
}
/// The worker as the caller read it for one row.
#[derive(Debug, Clone, Copy)]
pub enum WorkerRead<'a> {
    /// Left out of the read: it could not be read, which proves nothing.
    Unread,
    /// Read, and no such worker exists.
    Absent,
    Found {
        host: &'a str,
        stopped: bool,
        start_failed: bool,
        workspace_gone: bool,
    },
}
const COLUMNS: &str = "id,generation,dispatch,host,current";
pub(crate) fn work_schema(t: &rusqlite::Connection) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS work_origin(work INTEGER PRIMARY KEY,generation INTEGER NOT NULL,
            bot TEXT NOT NULL,chat TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS supervised_inputs(
            bot TEXT NOT NULL,op TEXT NOT NULL,events INTEGER NOT NULL,PRIMARY KEY(bot,op));
        CREATE TABLE IF NOT EXISTS supervised_items(
            bot TEXT NOT NULL,op TEXT NOT NULL,work INTEGER NOT NULL UNIQUE,generation INTEGER NOT NULL,
            item TEXT NOT NULL,chat TEXT NOT NULL,digest TEXT NOT NULL,run TEXT NOT NULL,
            task TEXT NOT NULL,attempt TEXT,report TEXT,PRIMARY KEY(bot,op));
        CREATE TABLE IF NOT EXISTS bot_work(id INTEGER PRIMARY KEY,bot TEXT NOT NULL,
            source TEXT NOT NULL,address TEXT NOT NULL,generation INTEGER NOT NULL,
            task TEXT NOT NULL,dispatch TEXT NOT NULL,host TEXT NOT NULL,
            current INTEGER NOT NULL DEFAULT 1,reason TEXT,
            UNIQUE(bot,source,address,generation));
        CREATE UNIQUE INDEX IF NOT EXISTS bot_work_current ON bot_work(bot,source,address)
            WHERE reason IS NULL AND current=1;
        CREATE INDEX IF NOT EXISTS bot_work_dispatch ON bot_work(dispatch);",
    )
    .map_err(db)
}
fn work_row(r: &rusqlite::Row) -> rusqlite::Result<WorkRow> {
    Ok(WorkRow {
        at: WorkRef {
            row: r.get(0)?,
            generation: r.get(1)?,
        },
        dispatch: r.get(2)?,
        host: r.get(3)?,
        current: r.get(4)?,
    })
}
fn reason_word(reason: CloseReason) -> &'static str {
    match reason {
        CloseReason::Stopped => "stopped",
        CloseReason::TaskGone => "task_gone",
        CloseReason::WorkspaceGone => "workspace_gone",
        CloseReason::ThreadGone => "thread_gone",
        CloseReason::OwnerReset => "owner_reset",
        CloseReason::Superseded => "superseded",
        CloseReason::BotGone => "bot_gone",
        CloseReason::StartFailed => "start_failed",
    }
}
/// The address's live rows, newest first: its current one and the superseded ones still live.
fn address_rows(t: &rusqlite::Connection, bot: &str, source: &str, address: &str) -> Result<Vec<WorkRow>> {
    let mut q = t
        .prepare(&format!(
            "SELECT {COLUMNS} FROM bot_work WHERE bot=? AND source=? AND address=?
                AND reason IS NULL ORDER BY id DESC"
        ))
        .map_err(db)?;
    q.query_map([bot, source, address], work_row)
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
}
/// A new generation for this address as its current row, unless one is: storage refuses a second.
fn bind(t: &rusqlite::Connection, b: &Bind) -> Result<Option<WorkRow>> {
    if [b.bot, b.source, b.address, b.task, b.dispatch, b.host]
        .iter()
        .any(|field| field.trim().is_empty())
    {
        return Err(crate::fault("invalid_argument"));
    }
    t.query_row(
        &format!(
            "INSERT INTO bot_work(bot,source,address,generation,task,dispatch,host)
            SELECT ?1,?2,?3,coalesce(max(generation),0)+1,?4,?5,?6 FROM bot_work
            WHERE bot=?1 AND source=?2 AND address=?3
            ON CONFLICT DO NOTHING RETURNING {COLUMNS}"
        ),
        params![b.bot, b.source, b.address, b.task, b.dispatch, b.host],
        work_row,
    )
    .optional()
    .map_err(db)
}
fn close(t: &rusqlite::Connection, r: WorkRef, reason: CloseReason) -> Result<bool> {
    t.execute(
        "UPDATE bot_work SET reason=? WHERE id=? AND generation=? AND reason IS NULL",
        params![reason_word(reason), r.row, r.generation],
    )
    .map(|n| n > 0)
    .map_err(db)
}
impl Host {
    pub fn bind_work(&self, b: &Bind) -> Result<Option<WorkRow>> {
        self.lifecycle(|t| {
            work_schema(t)?;
            bind(t, b)
        })
    }
    /// The address's current row: where its conversation's follow-ups go.
    pub fn live_work(&self, bot: &str, source: &str, address: &str) -> Result<Option<WorkRow>> {
        Ok(self
            .address_work(bot, source, address)?
            .into_iter()
            .find(|row| row.current))
    }
    pub fn address_work(&self, bot: &str, source: &str, address: &str) -> Result<Vec<WorkRow>> {
        self.lifecycle(|t| {
            work_schema(t)?;
            address_rows(t, bot, source, address)
        })
    }
    /// Compare-and-swap: false when the row was already closed or is another generation.
    pub fn close_work(&self, r: WorkRef, reason: CloseReason) -> Result<bool> {
        self.lifecycle(|t| {
            work_schema(t)?;
            close(t, r, reason)
        })
    }
    /// The current row steps aside, still live, and the next generation becomes current, in one
    /// transaction. None: `r` is no longer the live current row.
    pub fn replace_work(&self, r: WorkRef, b: &Bind) -> Result<Option<WorkRow>> {
        self.lifecycle(|t| {
            work_schema(t)?;
            // The next row is for the same conversation; another one's would leave this one
            // with no current row.
            let same: Option<bool> = t
                .query_row(
                    "SELECT bot=? AND source=? AND address=? FROM bot_work WHERE id=? AND generation=?",
                    params![b.bot, b.source, b.address, r.row, r.generation],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?;
            if same == Some(false) {
                return Err(crate::fault("invalid_argument"));
            }
            if t.execute(
                "UPDATE bot_work SET current=0
                WHERE id=? AND generation=? AND reason IS NULL AND current=1",
                params![r.row, r.generation],
            )
            .map_err(db)?
                == 0
            {
                return Ok(None);
            }
            bind(t, b)
        })
    }
    /// This dispatch becomes the address's current row: the current one, unless it is already this
    /// dispatch's, steps aside, still live. Concurrent starts each land, newest last.
    pub fn make_current(&self, b: &Bind) -> Result<Option<WorkRow>> {
        self.lifecycle(|t| {
            work_schema(t)?;
            let current = address_rows(t, b.bot, b.source, b.address)?
                .into_iter()
                .find(|row| row.current);
            if let Some(current) = current {
                if current.dispatch == b.dispatch {
                    return Ok(Some(current));
                }
                t.execute(
                    "UPDATE bot_work SET current=0 WHERE id=? AND generation=?",
                    params![current.at.row, current.at.generation],
                )
                .map_err(db)?;
            }
            bind(t, b)
        })
    }
    /// Validates a live row against the caller's worker read, closing it only on proof
    /// (`judge`). True while it stays live; an unreadable worker proves nothing.
    pub fn check_work(&self, r: WorkRef, read: WorkerRead) -> Result<bool> {
        self.lifecycle(|t| {
            work_schema(t)?;
            let host: Option<String> = t
                .query_row(
                    "SELECT host FROM bot_work WHERE id=? AND generation=? AND reason IS NULL",
                    params![r.row, r.generation],
                    |row| row.get(0),
                )
                .optional()
                .map_err(db)?;
            let Some(row_host) = host else {
                return Ok(false);
            };
            let reason = match read {
                WorkerRead::Unread => None,
                WorkerRead::Absent => Some(CloseReason::TaskGone),
                WorkerRead::Found { host, .. } if host != row_host => Some(CloseReason::TaskGone),
                WorkerRead::Found { stopped: true, .. } => Some(CloseReason::Stopped),
                WorkerRead::Found { start_failed: true, .. } => Some(CloseReason::StartFailed),
                WorkerRead::Found { workspace_gone: true, .. } => Some(CloseReason::WorkspaceGone),
                WorkerRead::Found { .. } => None,
            };
            match reason {
                Some(reason) => close(t, r, reason).map(|_| false),
                None => Ok(true),
            }
        })
    }
    /// Why the row closed, or None while it is live.
    pub fn work_closed(&self, r: WorkRef) -> Result<Option<String>> {
        self.lifecycle(|t| {
            work_schema(t)?;
            t.query_row(
                "SELECT reason FROM bot_work WHERE id=? AND generation=?",
                params![r.row, r.generation],
                |row| row.get(0),
            )
            .optional()
            .map_err(db)?
            .ok_or_else(|| crate::fault("not_found"))
        })
    }
    /// The owner said to forget this conversation's work, superseded rows too: its next request
    /// starts fresh.
    pub fn forget_work(&self, a: &Audience, bot: &str, source: &str, address: &str) -> Result<bool> {
        owner(a)?;
        self.lifecycle(|t| forget_work_in(t, a, bot, source, address))
    }
    /// A deleted bot's rows close as `bot_gone`.
    pub fn forget_bot_work(&self, bot: &str) -> Result<()> {
        self.lifecycle(|t| {
            work_schema(t)?;
            t.execute(
                "UPDATE bot_work SET reason='bot_gone' WHERE bot=? AND reason IS NULL",
                [bot],
            )
            .map(drop)
            .map_err(db)
        })
    }
}

pub(crate) fn forget_work_in(
    t: &rusqlite::Transaction<'_>, a: &Audience, bot: &str, source: &str, address: &str,
) -> Result<bool> {
    owner(a)?;
    work_schema(t)?;
    t.execute(
        "UPDATE bot_work SET reason='owner_reset'
         WHERE bot=? AND source=? AND address=? AND reason IS NULL",
        [bot, source, address],
    ).map(|n| n > 0).map_err(db)
}
