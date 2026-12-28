//! The reply record: one row per reply the host owes, for a chat message or a
//! schedule's run. It holds where the reply goes, its text while that can still
//! matter, the intent saved before a send, the outcome, the receipt and why it was
//! denied, expired or failed. The state table is
//! docs/superpowers/specs/2026-12-18-wp7b-reply-record.md; every transition here is
//! one short transaction, and no turn or send runs inside one.
#[cfg(feature="google")]
pub mod gmail;
mod telegram_parts;
#[cfg(test)]
mod telegram_cases;
use crate::groups::{db, member_grant};
use crate::{Host, Result, ingress::Event, provider_routing::stream};
use waing_bots_wire::InstantUtc;
use rusqlite::{OptionalExtension, Transaction, params};

/// What a caller sees of a reply. Made from the record by `reply` alone.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    /// Owed: no answer yet, and nothing sent.
    Pending,
    /// Answered and kept here until it can be sent.
    Held,
    Delivered(String),
    /// It may have been sent; only a verified receipt can say.
    Unknown,
    Refused,
    Denied,
    Expired,
    /// The turn ended without an answer, and nothing was sent.
    NotSent,
}
/// The result of one hand-off to a provider.
#[derive(Debug, PartialEq, Eq)]
pub enum Submission {
    Accepted(String),
    Refused,
    Unknown,
    /// Nothing left this machine. Keep the text for a later drain.
    Held(String),
    /// The provider explicitly rejected this attempt with a safe code.
    Rejected(waing_bots_transport::rest::SendDetail),
    /// The provider accepted nothing. Wait until this Unix millisecond.
    RetryAt(InstantUtc),
}
/// A held reply as the route sees it. `seq` is the post it answers, 0 for a
/// schedule's reply, and `person` is empty for a schedule's reply.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldReply {
    pub seq: i64,
    pub room: String,
    pub thread: String,
    pub person: String,
    pub body: String,
}
/// One owed reply for the owner's view: the event it answers (or `run:<id>`), what
/// came of it, and its text while it can still matter (held, in flight, unknown).
#[derive(Debug, PartialEq, Eq)]
pub struct Owed {
    pub event: String,
    pub reply: Reply,
    pub text: Option<String>,
}
/// The record a call set out to move: a chat event's, or a schedule run's.
enum Target<'a> {
    Event(&'a Event<'a>),
    Run(i64),
}
/// At most this many replies of one stream wait at once.
const WAITING: u16 = 1000;
/// Tables an earlier build kept a reply's state in.
const OUTDATED: [&str; 4] = [
    "connector_inbox",
    "connector_held",
    "connector_carried",
    "run_replies",
];

/// The only place a stored state becomes a Reply.
fn reply(state: &str, receipt: Option<String>) -> Reply {
    match state {
        "owed" | "answering" => Reply::Pending,
        "held" => Reply::Held,
        "sending" | "unknown" => Reply::Unknown,
        "delivered" => Reply::Delivered(receipt.unwrap_or_default()),
        "refused" => Reply::Refused,
        "denied" => Reply::Denied,
        "expired" => Reply::Expired,
        _ => Reply::NotSent,
    }
}
pub(crate) fn read(t: &Transaction, id: i64) -> Result<Reply> {
    t.query_row(
        "SELECT state,receipt FROM bot_replies WHERE id=?",
        [id],
        |r| Ok(reply(&r.get::<_, String>(0)?, r.get(1)?)),
    )
    .map_err(db)
}
pub(crate) fn sharing_on(t: &Transaction) -> Result<bool> {
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM sharing WHERE enabled=1 AND signed_in=1)",
        [],
        |r| r.get(0),
    )
    .map_err(db)
}
/// A record as the transitions need it.
pub(crate) struct Record {
    pub(crate) id: i64,
    state: String,
    source: Option<String>,
    run: Option<i64>,
    room: String,
    thread: String,
    person: Option<String>,
    grant: Option<i64>,
    bot: String,
    pub(crate) seq: i64,
    expires: i64,
    text: Option<String>,
    receipt: Option<String>,
}
const RECORD: &str = "SELECT r.id,r.state,r.source,r.run,r.room,r.thread,r.person,
    r.grant_revision,r.bot,r.seq,r.expires,r.text,r.receipt FROM bot_replies r";
fn record(r: &rusqlite::Row) -> rusqlite::Result<Record> {
    Ok(Record {
        id: r.get(0)?,
        state: r.get(1)?,
        source: r.get(2)?,
        run: r.get(3)?,
        room: r.get(4)?,
        thread: r.get(5)?,
        person: r.get(6)?,
        grant: r.get(7)?,
        bot: r.get(8)?,
        seq: r.get(9)?,
        expires: r.get(10)?,
        text: r.get(11)?,
        receipt: r.get(12)?,
    })
}
impl Record {
    fn reply(&self) -> Reply {
        reply(&self.state, self.receipt.clone())
    }
}
/// The record that answers this admitted event, found by its key and contents.
pub(crate) fn record_of(t: &Transaction, e: &Event) -> Result<Option<Record>> {
    t.query_row(
        &format!("{RECORD} JOIN bot_inbox i ON i.reply=r.id WHERE i.event=? AND i.fingerprint=?"),
        params![e.key(), e.fingerprint()],
        record,
    )
    .optional()
    .map_err(db)
}
fn by_id(t: &Transaction, id: i64) -> Result<Record> {
    t.query_row(&format!("{RECORD} WHERE r.id=?"), [id], record)
        .map_err(db)
}
/// Settle a record that is not yet final and report its run. `from` names the
/// states it may leave; nothing changes when the record moved on meanwhile.
fn settle(
    t: &Transaction,
    id: i64,
    from: &[&str],
    to: &str,
    receipt: Option<&str>,
    why: Option<&str>,
) -> Result<bool> {
    let keep = matches!(to, "held" | "unknown");
    let changed = t
        .execute(
            &format!(
                "UPDATE bot_replies SET state=?1,receipt=?2,reason=coalesce(?3,reason),owner=NULL,
                 text=CASE WHEN ?4 THEN text END
                 WHERE id=?5 AND state IN ({})",
                from.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(",")
            ),
            params![to, receipt, why, keep, id],
        )
        .map_err(db)?;
    if changed > 0 && to == "delivered" && let Some(receipt) = receipt {
        crate::telegram_threads::delivered(t, id, receipt)?;
    }
    if changed > 0
        && to != "held"
        && let Some(run) = by_id(t, id)?.run
    {
        crate::schedules::reply_settled(t, run, to, why)?;
    }
    Ok(changed > 0)
}
/// Whether the record may still go where it was admitted to: the person keeps the
/// grant it was admitted under and the room still has its bot.
fn allowed(t: &Transaction, r: &Record) -> Result<bool> {
    if let Some(source)=&r.source && !crate::provider_host::slack_actions::may_send(t,source)? {
        return Ok(false);
    }
    if let Some(person) = &r.person {
        let Some(epoch) = member_grant(t, &r.room, person)? else { return Ok(false) };
        if Some(epoch) != r.grant { return Ok(false); }
    }
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND bot=?)",
        [&r.room, &r.bot],
        |row| row.get(0),
    )
    .map_err(db)
}

/// How many new replies the stream can admit in this transaction.
pub(crate) fn available(t: &Transaction, e: &Event) -> Result<usize> {
    t.query_row(
        "SELECT max(0, ? - count(*)) FROM bot_replies WHERE stream=?
         AND state IN ('owed','answering','held','sending')",
        params![WAITING, stream(e)],
        |r| r.get::<_, u16>(0).map(usize::from),
    )
    .map_err(db)
}
impl Host {
    /// Whether this bot may start work now (WP-C2, C2-00c): the effective switch (the
    /// owner's choice, Skip and the team block), and for a roster bot that it is not
    /// paused or removed. Every turn, hand-off and send claim asks here; receipts and
    /// Stop do not, because they start nothing. Answers the reason it is closed.
    pub(crate) fn closed(t: &Transaction, bot: &str) -> Result<Option<&'static str>> {
        match crate::store::require_dispatch(t, bot) {
            Ok(()) => Ok(None),
            Err(f) if matches!(f.code, "bots_disabled" | "bot_paused" | "bot_missing") => {
                Ok(Some(f.code))
            }
            Err(f) => Err(f),
        }
    }
    /// The reason a closed bot's claimed record ends with, in the run-result vocabulary.
    fn stopped_by(code: &str) -> &'static str {
        match code {
            "bot_paused" => "botPaused",
            "bot_missing" => "botRemoved",
            _ => "botsDisabled",
        }
    }
    /// Fails `bots_disabled`, `bot_paused` or `bot_missing` when the bot may not start
    /// work; the bridge asks before it polls or launches a schedule.
    pub fn reply_gate(&self, bot: &str) -> Result<()> {
        self.records(|t| Self::closed(t, bot)?.map_or(Ok(()), |code| Err(crate::fault(code))))
    }
    fn check_reply_schema(t: &Transaction) -> Result<()> {
        let old: i64 = t
            .query_row(
                &format!(
                    "SELECT count(*) FROM sqlite_master WHERE type='table' AND name IN ({})",
                    OUTDATED.map(|n| format!("'{n}'")).join(",")
                ),
                [],
                |r| r.get(0),
            )
            .map_err(db)?;
        if old > 0 {
            return Err(crate::fault("reply_store_outdated"));
        }
        Ok(())
    }
    /// Check a connector source against its original grant and retained post
    /// without recovering pending replies. The adapter supplies the live binding
    /// independently and still enforces provider policy, journal scope and text
    /// redaction. A delivery deadline is not a retention deadline.
    pub fn retains_admission(&self, event: &Event, current: &Event) -> Result<bool> {
        if self.state.join("provider_poll.sqlite3").exists() {
            return Err(crate::fault("reply_store_outdated"));
        }
        let mut connection = self.connection()?;
        let t = connection.transaction().map_err(db)?;
        Self::check_reply_schema(&t)?;
        if !event.authorized(&t, current)? || Self::closed(&t, &event.actor.bot)?.is_some() {
            return Ok(false);
        }
        // No connector has run yet on a fresh profile. A partial schema
        // must still reach record_of so storage faults remain visible.
        let initialized: bool = t
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master
                 WHERE name IN ('bot_replies','bot_inbox','bot_streams','telegram_links'))",
                [],
                |row| row.get(0),
            )
            .map_err(db)?;
        if !initialized {
            return Ok(false);
        }
        let Some(record) = record_of(&t, event)? else {
            return Ok(false);
        };
        if record.person.as_deref() != Some(event.actor.person.as_str())
            || record.grant.and_then(|g| u64::try_from(g).ok()) != Some(event.actor.grant_revision)
            || record.room != event.room
            || record.thread != event.thread
            || record.bot != event.actor.bot
        {
            return Ok(false);
        }
        t.query_row(
            "SELECT EXISTS(SELECT 1 FROM posts p JOIN rooms r ON r.id=p.room
             WHERE p.room=? AND p.seq=? AND p.actor=? AND p.withdrawn=0 AND p.seq>r.cutoff)",
            params![event.room, record.seq, event.actor.person],
            |row| row.get(0),
        )
        .map_err(db)
    }
    /// Recover abandoned work (T9) once per writer. The directory lock proves
    /// the old process has ended. A turn sent nothing and a send may have
    /// happened. Keep all receipts, unknowns and replay keys.
    pub(crate) fn records<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        if self.state.join("provider_poll.sqlite3").exists() {
            return Err(crate::fault("reply_store_outdated"));
        }
        self.lifecycle(|t| {
            Self::check_reply_schema(t)?;
            // All Host clones use this connection. The TEMP marker commits
            // with recovery and the caller's operation, so any rollback
            // retries initialization and reopening always starts fresh.
            let ready: bool = t.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_temp_schema
                 WHERE type='table' AND name='bot_replies_recovered')",
                [], |row| row.get(0),
            ).map_err(db)?;
            if ready { return f(t); }
            t.execute_batch(
                "CREATE TABLE IF NOT EXISTS bot_replies(
 id INTEGER PRIMARY KEY, stream TEXT NOT NULL, source TEXT UNIQUE, run INTEGER UNIQUE,
 room TEXT NOT NULL, thread TEXT NOT NULL, person TEXT, grant_revision INTEGER, bot TEXT NOT NULL,
 seq INTEGER NOT NULL, expires INTEGER NOT NULL,
 state TEXT NOT NULL CHECK (state IN ('owed','answering','held','sending','delivered',
  'unknown','refused','denied','expired','failed')),
 owner TEXT, text TEXT, receipt TEXT, reason TEXT, retry_at INTEGER,
 CHECK ((source IS NULL) <> (run IS NULL)),
 CHECK ((state='delivered') = (receipt IS NOT NULL)),
 CHECK (state<>'held' OR text IS NOT NULL),
 CHECK (state NOT IN ('owed','answering','sending') OR owner IS NOT NULL));
 CREATE INDEX IF NOT EXISTS bot_replies_state ON bot_replies(stream,state);
 CREATE TABLE IF NOT EXISTS bot_inbox(
 event TEXT PRIMARY KEY, fingerprint BLOB NOT NULL,
 reply INTEGER NOT NULL REFERENCES bot_replies(id), stream TEXT, offset INTEGER,
 UNIQUE(stream,offset));
 CREATE TABLE IF NOT EXISTS telegram_links(
 id INTEGER PRIMARY KEY, stream TEXT NOT NULL, thread TEXT NOT NULL,
 message TEXT NOT NULL, reply INTEGER NOT NULL, UNIQUE(stream,message));
 CREATE INDEX IF NOT EXISTS telegram_by_thread ON telegram_links(stream,thread,id);
 CREATE INDEX IF NOT EXISTS telegram_by_reply ON telegram_links(reply);
 CREATE TABLE IF NOT EXISTS bot_streams(
 stream TEXT PRIMARY KEY, epoch INTEGER NOT NULL, deadline INTEGER NOT NULL,
 cursor INTEGER NOT NULL DEFAULT 0);",
            )
            .map_err(db)?;
            // A profile created by WP7b already has the table and may have held work.
            if !t.column_exists(None, "bot_replies", "retry_at").map_err(db)? {
                t.execute_batch("ALTER TABLE bot_replies ADD COLUMN retry_at INTEGER").map_err(db)?;
            }
            t.execute(
                "UPDATE bot_replies SET state='failed',reason='hostStopped',owner=NULL
                 WHERE state IN ('owed','answering') AND owner<>?",
                [&self.instance],
            )
            .map_err(db)?;
            t.execute(
                "UPDATE bot_replies SET state='unknown',owner=NULL
                 WHERE state='sending' AND owner<>?",
                [&self.instance],
            )
            .map_err(db)?;
            t.execute_batch("CREATE TEMP TABLE bot_replies_recovered(done INTEGER)").map_err(db)?;
            f(t)
        })
    }
    /// T1: owe a reply for an admitted post, owned by this process until its turn
    /// or hand-off starts.
    pub(crate) fn owe(&self, t: &Transaction, e: &Event, seq: i64) -> Result<i64> {
        t.execute(
            "INSERT INTO bot_replies(stream,source,room,thread,person,grant_revision,bot,seq,
             expires,state,owner) VALUES(?,?,?,?,?,?,?,?,?,'owed',?)",
            params![
                stream(e),
                e.key(),
                e.room,
                e.thread,
                e.actor.person,
                i64::try_from(e.actor.grant_revision).unwrap_or(-1),
                e.actor.bot,
                seq,
                e.expires,
                self.instance
            ],
        )
        .map_err(db)?;
        Ok(t.last_insert_rowid())
    }
    /// Claim an owed reply for its turn or hand-off (T3, T5, T10). Err holds the
    /// reply to report instead: answered elsewhere, no longer allowed, or too late.
    fn start(
        &self,
        e: &Event,
        current: &Event,
        now: InstantUtc,
        to: &str,
    ) -> Result<std::result::Result<Record, Reply>> {
        if e.route() != current.route() {
            return Ok(Err(Reply::Denied));
        }
        self.records(|t| {
            let Some(r) = record_of(t, e)? else {
                return Ok(Err(Reply::Denied));
            };
            // A carried send is answered by its head's turn.
            if r.source.as_deref() != Some(&e.key()) || r.state != "owed" {
                return Ok(Err(r.reply()));
            }
            if let Some(code) = Self::closed(t, &r.bot)? {
                settle(t, r.id, &["owed"], "failed", None, Some(Self::stopped_by(code)))?;
                return Ok(Err(Reply::NotSent));
            }
            if !e.authorized(t, current)? {
                settle(t, r.id, &["owed"], "denied", None, Some("accessChanged"))?;
                return Ok(Err(Reply::Denied));
            }
            if now >= r.expires {
                settle(t, r.id, &["owed"], "expired", None, Some("deadline"))?;
                return Ok(Err(Reply::Expired));
            }
            t.execute(
                "UPDATE bot_replies SET state=?,owner=? WHERE id=?",
                params![to, self.instance, r.id],
            )
            .map_err(db)?;
            if to == "sending" && current.actor.origin == "telegram" {
                // A direct hand-off has one outcome and no stored body.
                telegram_parts::prepare(t, &r)?;
            }
            Ok(Ok(r))
        })
    }
    /// Hand an owed reply off to a route that may send it (T5, then T7). The intent
    /// is saved first, so a crash inside the hand-off reads Unknown and never sends
    /// again. Return Submission::Held to keep the answer for drain_replies instead.
    pub fn submit(
        &self,
        e: &Event,
        current: &Event,
        now: InstantUtc,
        handoff: impl FnOnce() -> Submission,
    ) -> Result<Reply> {
        let slot = self.dispatch.reserve(&format!("reply:{}", e.key())).map_err(|_| crate::fault("host_busy"))?;
        if !slot.current() { return Err(crate::fault("host_busy")); }
        match self.start(e, current, now, "sending") {
            Ok(Ok(r)) => self.outcome(r.id, handoff()),
            Ok(Err(reply)) => Ok(reply),
            // The claim itself faulted, so nothing was handed off.
            Err(fault) => {
                self.abandon(Target::Event(e), "owed");
                Err(fault)
            }
        }
    }
    /// One reply per admitted event, through `submit`.
    pub fn send_reply(
        &self,
        e: &Event,
        current: &Event,
        now: InstantUtc,
        send: impl FnOnce() -> Option<String>,
    ) -> Result<Reply> {
        self.submit(e, current, now, || {
            send().map_or(Submission::Unknown, Submission::Accepted)
        })
    }
    /// Run the turn for an owed reply (T3, then T4). Nothing can be sent from here:
    /// the turn gets the admitted text and returns its answer, which is held for
    /// drain_replies. A crash inside the turn reads NotSent.
    pub fn answer(
        &self,
        e: &Event,
        current: &Event,
        now: InstantUtc,
        turn: impl FnOnce(&str) -> Option<String>,
    ) -> Result<Reply> {
        // The state this call leaves the record in until it has finished with it.
        let mut stage = "owed";
        let done = (|| -> Result<Reply> {
            let r = match self.start(e, current, now, "answering")? {
                Err(reply) => return Ok(reply),
                Ok(r) => r,
            };
            stage = "answering";
            let text: String = self.records(|t| {
                t.query_row(
                    "SELECT body FROM posts WHERE room=? AND seq=?",
                    params![r.room, r.seq],
                    |row| row.get(0),
                )
                .map_err(db)
            })?;
            self.answered(r.id, turn(&text))
        })();
        done.inspect_err(|_| self.abandon(Target::Event(e), stage))
    }
    /// T13: a call that set out to move a record failed with a fault before the
    /// record was `held`, `sending` or final, so nothing in this process will move it
    /// again. End it, if it is still in the state that call left it in, so that it
    /// reads NotSent and its thread does not wait behind it. `submit`, `answer` and
    /// `answer_scheduled` each have this one error exit. A `sending` record is never
    /// touched: its send may have happened. When this cannot be saved either, the
    /// record ends at the next start (T9).
    fn abandon(&self, target: Target, stage: &str) {
        let _ = self.records(|t| {
            let id: Option<i64> = match target {
                // A carried send's record belongs to its head's call.
                Target::Event(e) => record_of(t, e)?
                    .filter(|r| r.source.as_deref() == Some(&e.key()))
                    .map(|r| r.id),
                Target::Run(run) => t
                    .query_row("SELECT id FROM bot_replies WHERE run=?", [run], |r| r.get(0))
                    .optional()
                    .map_err(db)?,
            };
            match id {
                Some(id) => settle(t, id, &[stage], "failed", None, Some("storageFault")).map(drop),
                None => Ok(()),
            }
        });
    }
    /// T4: keep the turn's answer, or record that it gave none.
    fn answered(&self, id: i64, answer: Option<String>) -> Result<Reply> {
        self.records(|t| {
            match answer.filter(|a| !a.trim().is_empty()) {
                Some(text) => {
                    t.execute(
                        "UPDATE bot_replies SET state='held',text=?,owner=NULL
                         WHERE id=? AND state='answering'",
                        params![text, id],
                    )
                    .map_err(db)?;
                }
                None => {
                    settle(t, id, &["answering"], "failed", None, Some("noAnswer"))?;
                }
            }
            read(t, id)
        })
    }
    /// T7: what the provider said. Only a non-blank receipt is delivery; a blank
    /// Held keeps the text already stored, and with none there is nothing to keep.
    fn outcome(&self, id: i64, result: Submission) -> Result<Reply> {
        self.records(|t| {
            let sending = &["sending"];
            match result {
                Submission::Accepted(r) if !r.trim().is_empty() => {
                    settle(t, id, sending, "delivered", Some(&r), None)?;
                }
                Submission::Rejected(detail) => {
                    use waing_bots_transport::rest::SendDetail;
                    let reason = match detail {
                        SendDetail::Refused(status) => format!("http:{status}"),
                        SendDetail::ProviderCode(code) => code.to_owned(),
                        SendDetail::RateLimited(_) => "rateLimited".to_owned(),
                    };
                    settle(t, id, sending, "refused", None, Some(&reason))?;
                }
                Submission::Refused => {
                    settle(t, id, sending, "refused", None, Some("refused"))?;
                }
                held @ (Submission::Held(_) | Submission::RetryAt(_)) => {
                    let (body, retry) = match held {
                        Submission::Held(body) => (body, None),
                        Submission::RetryAt(at) => (String::new(), Some(at)),
                        _ => unreachable!(),
                    };
                    let r = by_id(t, id)?;
                    let stopped = match r.run {
                        Some(run) => crate::schedules::stopped(t, run)?,
                        None => false,
                    };
                    match r.text.or((!body.trim().is_empty()).then_some(body)) {
                        // Stop came while the reply was with the route (T12).
                        Some(_) if stopped => {
                            settle(t, id, sending, "failed", None, Some("stopped"))?;
                        }
                        Some(text) => {
                            t.execute(
                                "UPDATE bot_replies SET state='held',text=?1,owner=NULL,
                                 retry_at=?2,reason=CASE WHEN ?2 IS NOT NULL THEN 'rateLimited' END
                                 WHERE id=?3 AND state='sending'",
                                params![text, retry, id],
                            )
                            .map_err(db)?;
                        }
                        None => {
                            settle(t, id, sending, "unknown", None, None)?;
                        }
                    }
                }
                _ => {
                    settle(t, id, sending, "unknown", None, None)?;
                }
            }
            read(t, id)
        })
    }
    /// T8: only a verified provider receipt resolves an uncertain send.
    pub fn confirm_reply(&self, e: &Event, receipt: &str) -> Result<Reply> {
        if receipt.trim().is_empty() {
            return Ok(Reply::Denied);
        }
        self.records(|t| {
            let Some(r) = record_of(t, e)? else {
                return Ok(Reply::Denied);
            };
            if r.state == "delivered" && r.receipt.as_deref() == Some(receipt) {
                return Ok(r.reply());
            }
            if e.actor.origin=="telegram" { return telegram_parts::confirm(t,&r,receipt); }
            if !settle(t, r.id, &["sending", "unknown"], "delivered", Some(receipt), None)? {
                return Ok(Reply::Denied);
            }
            read(t, r.id)
        })
    }
    /// Offer each held reply of `current`'s stream to the route once, in record
    /// order (T6, then T7). A reply waits while an earlier one of its thread is owed,
    /// answering or held; one past its deadline expires unsent; one whose person or
    /// room no longer allows it is denied. While sharing is off or the bot may not
    /// start work, nothing is offered and no access is judged, but deadlines are
    /// still settled. Run one drain at a time for a stream. The callback runs outside
    /// every transaction. An error ends the drain and comes with what was settled
    /// before it.
    pub fn drain_replies(
        &self,
        current: &Event,
        now: InstantUtc,
        mut send: impl FnMut(&HeldReply) -> Submission,
    ) -> (Vec<(i64, Reply)>, Option<waing_bots_wire::Fault>) {
        let key = stream(current);
        let mut settled = vec![];
        let mut last = 0;
        loop {
            let next = self.records(|t| {
                let late: Vec<(i64, i64)> = t
                    .prepare(
                        "SELECT id,seq FROM bot_replies WHERE stream=? AND state='held'
                         AND expires<=? ORDER BY id",
                    )
                    .and_then(|mut q| {
                        q.query_map(params![key, now], |r| Ok((r.get(0)?, r.get(1)?)))?
                            .collect()
                    })
                    .map_err(db)?;
                let mut gone = vec![];
                for (id, seq) in late {
                    if settle(t, id, &["held"], "expired", None, Some("deadline"))? {
                        gone.push((seq, Reply::Expired));
                    }
                }
                // An unknown reply's text is kept for the owner until its deadline.
                t.execute(
                    "UPDATE bot_replies SET text=NULL WHERE stream=? AND state='unknown'
                     AND expires<=?",
                    params![key, now],
                )
                .map_err(db)?;
                // Signed out, sharing off, or a bot that may not start work: every
                // reply still in time waits, and none is judged or sent.
                if !sharing_on(t)? || Self::closed(t, &current.actor.bot)?.is_some() {
                    return Ok((gone, None));
                }
                let found = t
                    .query_row(
                        &format!(
                            "{RECORD} WHERE r.stream=?1 AND r.state='held' AND r.id>?2
                             AND NOT EXISTS(SELECT 1 FROM bot_replies limit_row
                               WHERE limit_row.stream=r.stream AND limit_row.state='held'
                                 AND limit_row.retry_at>?3)
                             AND NOT EXISTS(SELECT 1 FROM bot_replies b WHERE b.stream=r.stream
                              AND b.room=r.room AND b.thread=r.thread AND b.id<r.id
                              AND b.state IN ('owed','answering','held'))
                             ORDER BY r.id LIMIT 1"
                        ),
                        params![key, last, now],
                        record,
                    )
                    .optional()
                    .map_err(db)?;
                let Some(r) = found else {
                    return Ok((gone, None));
                };
                if !allowed(t, &r)? {
                    settle(t, r.id, &["held"], "denied", None, Some("accessChanged"))?;
                    gone.push((r.seq, Reply::Denied));
                    return Ok((gone, Some((r, false, false))));
                }
                t.execute(
                    "UPDATE bot_replies SET state='sending',owner=?,retry_at=NULL,reason=NULL WHERE id=?",
                    params![self.instance, r.id],
                )
                .map_err(db)?;
                let continued=current.actor.origin=="telegram" && telegram_parts::prepare(t,&r)?;
                Ok((gone, Some((r, true, continued))))
            });
            let (gone, claimed) = match next {
                Ok(found) => found,
                Err(fault) => return (settled, Some(fault)),
            };
            settled.extend(gone);
            let Some((r, allowed, continued)) = claimed else {
                return (settled, None);
            };
            last = r.id;
            if !allowed {
                continue;
            }
            let telegram=current.actor.origin=="telegram";
            let text=r.text.as_deref().unwrap_or_default();
            let (body,tail)=if telegram {waing_bots_transport::telegram::split_message(text)} else {(text,"")};
            let thread=if continued {r.thread.split('#').next().unwrap_or_default()} else {&r.thread};
            let held = HeldReply {
                seq: r.seq,
                room: r.room.clone(),
                thread: thread.to_owned(),
                person: r.person.clone().unwrap_or_default(),
                body: body.to_owned(),
            };
            let outcome=match send(&held) {
                Submission::Accepted(receipt) if telegram && (continued || !tail.is_empty()) => {
                    self.records(|t|{
                        let current=by_id(t,r.id)?;
                        if current.state!="sending" || current.text!=r.text { return Ok(current.reply()); }
                        let state=telegram_parts::confirm(t,&current,&receipt)?;
                        if state==Reply::Denied {
                            settle(t,r.id,&["sending"],"unknown",None,Some("invalidReceipt"))?;
                            return Ok(Reply::Unknown);
                        }
                        Ok(state)
                    }).map(|state|{
                        let advance=state==Reply::Held;
                        (state,advance)
                    })
                }
                other=>self.outcome(r.id,other).map(|state|(state,false)),
            };
            match outcome {
                Ok((_,true)) => { last=r.id.saturating_sub(1); }
                Ok((reply,false)) => settled.push((held.seq, reply)),
                Err(fault) => return (settled, Some(fault)),
            }
        }
    }
    /// Every reply owed on `current`'s stream, in record order, for the owner: the
    /// event it answers (`run:<id>` for a schedule), what came of it, and its text
    /// while it is held, in flight or unknown. Nothing here sends.
    pub fn reply_records(&self, current: &Event) -> Result<Vec<Owed>> {
        let key = stream(current);
        self.records(|t| {
            let mut q = t
                .prepare(&format!("{RECORD} WHERE r.stream=? ORDER BY r.id"))
                .map_err(db)?;
            let rows = q.query_map([&key], record).map_err(db)?;
            let mut owed = vec![];
            for r in rows {
                let r = r.map_err(db)?;
                let event = match (&r.source, r.run) {
                    (Some(source), _) => serde_json::from_str::<Vec<String>>(source)
                        .ok()
                        .and_then(|k| k.last().cloned())
                        .unwrap_or_default(),
                    (None, run) => format!("run:{}", run.unwrap_or_default()),
                };
                owed.push(Owed {
                    event,
                    reply: r.reply(),
                    text: r.text.clone(),
                });
            }
            Ok(owed)
        })
    }
    /// T1 for a launched schedule run: owe its one reply on `current`'s stream.
    /// A run owes at most one; a second call changes nothing.
    pub fn owe_scheduled(
        &self,
        run: i64,
        current: &Event,
        thread: &str,
        expires: InstantUtc,
    ) -> Result<()> {
        self.records(|t| {
            if !crate::schedules::can_owe_reply(t, run)? {
                return Err(crate::fault("not_scheduled"));
            }
            t.execute(
                "INSERT INTO bot_replies(stream,run,room,thread,bot,seq,expires,state,owner)
                 VALUES(?,?,?,?,?,0,?,'owed',?) ON CONFLICT(run) DO NOTHING",
                params![
                    stream(current),
                    run,
                    current.room,
                    thread,
                    current.actor.bot,
                    expires,
                    self.instance
                ],
            )
            .map(drop)
            .map_err(db)
        })
    }
    /// T3 and T4 for a schedule's reply: run its turn once and hold the answer.
    pub fn answer_scheduled(
        &self,
        run: i64,
        turn: impl FnOnce() -> Option<String>,
    ) -> Result<Reply> {
        let mut stage = "owed";
        let done = (|| -> Result<Reply> {
            let claimed = self.records(|t| {
                let Some(r) = t
                    .query_row(&format!("{RECORD} WHERE r.run=?"), [run], record)
                    .optional()
                    .map_err(db)?
                else {
                    return Ok(Err(Reply::Denied));
                };
                if r.state != "owed" {
                    return Ok(Err(r.reply()));
                }
                if let Some(code) = Self::closed(t, &r.bot)? {
                    settle(t, r.id, &["owed"], "failed", None, Some(Self::stopped_by(code)))?;
                    return Ok(Err(Reply::NotSent));
                }
                t.execute(
                    "UPDATE bot_replies SET state='answering',owner=? WHERE id=?",
                    params![self.instance, r.id],
                )
                .map_err(db)?;
                Ok(Ok(r.id))
            })?;
            match claimed {
                Err(reply) => Ok(reply),
                Ok(id) => {
                    stage = "answering";
                    self.answered(id, turn())
                }
            }
        })();
        done.inspect_err(|_| self.abandon(Target::Run(run), stage))
    }
    /// A schedule run's reply, if it owes one.
    pub fn scheduled_reply(&self, run: i64) -> Result<Option<Reply>> {
        self.records(|t| {
            t.query_row(
                "SELECT state,receipt FROM bot_replies WHERE run=?",
                [run],
                |r| Ok(reply(&r.get::<_, String>(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(db)
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ingress::Gate, turns::Audience::Owner};

    fn event(id: &str) -> Event<'_> {
        Event {
            actor: waing_bots_wire::Actor {
                bot: "b".into(),
                grant_revision: 1,
                host: "machine".into(),
                origin: "slack".into(),
                person: "p".into(),
                policy_revision: 1,
                role: "member".into(),
                tenant: "team".into(),
            },
            room: "room",
            account: "acct",
            installation: "app",
            device: "d",
            thread: "thread",
            id,
            body: "hello",
            expires: 20000,
        }
    }
    #[test]
    fn remapped_person_only_reconstructs_the_same_admitted_payload() {
        let original = event("original");
        let mut changed = event("original");
        changed.actor.person = "another".into();
        assert_ne!(original.fingerprint(), changed.fingerprint());
        assert_eq!(original.fingerprint(), changed.fingerprint_for_person("p"));
        changed.body = "substitute";
        assert_ne!(original.fingerprint(), changed.fingerprint_for_person("p"));
        changed.body = original.body;
        changed.expires += 1;
        assert_ne!(original.fingerprint(), changed.fingerprint_for_person("p"));
        changed.expires = original.expires;
        changed.thread = "elsewhere";
        assert_ne!(original.fingerprint(), changed.fingerprint_for_person("p"));
    }

    #[test]
    fn recovery_commits_once_per_writer_and_retries_after_rollback() {
        let root = crate::test_profile();
        let h = crate::open(root.path()).unwrap();
        h.create_room("room", "b").unwrap();
        h.sharing(&Owner, true, true).unwrap();
        h.membership("room", &Owner, "p", true, 0).unwrap();
        for id in ["delivered", "uncertain", "pending"] {
            h.receive(&event(id), &event(id), 1, Gate::Ready).unwrap();
        }
        h.submit(&event("delivered"), &event("delivered"), 2,
            || Submission::Accepted("kept".into())).unwrap();
        h.submit(&event("uncertain"), &event("uncertain"), 2, || Submission::Unknown).unwrap();
        drop(h);
        let h = crate::open(root.path()).unwrap();
        let aborted: Result<()> = h.records(|_| Err(crate::fault("storage_error")));
        assert!(aborted.is_err());
        let recovered = h.reply_records(&event("pending")).unwrap();
        assert_eq!(recovered[0].reply, Reply::Delivered("kept".into()));
        assert_eq!(recovered[1].reply, Reply::Unknown);
        assert_eq!(recovered[2].reply, Reply::NotSent);
        // A foreign owner here is a probe for a second recovery pass. There
        // is only one writer until its directory lock has been released.
        h.records(|t| {
            t.execute("UPDATE bot_replies SET state='sending',owner='probe' WHERE seq=3", []).map_err(db)?;
            Ok(())
        }).unwrap();
        h.clone().records(|t| {
            let state: String = t.query_row("SELECT state FROM bot_replies WHERE seq=3",
                [], |row| row.get(0)).map_err(db)?;
            assert_eq!(state, "sending");
            Ok(())
        }).unwrap();
        drop(h);
        let h = crate::open(root.path()).unwrap();
        let rows = h.reply_records(&event("pending")).unwrap();
        assert_eq!(rows[0].reply, Reply::Delivered("kept".into()));
        assert_eq!(rows[1].reply, Reply::Unknown);
        assert_eq!(rows[2].reply, Reply::Unknown);
    }

    #[test]
    fn changed_person_after_admission_never_maps_to_the_original_reply() {
        let root = crate::test_profile();
        let h = crate::open(root.path()).unwrap();
        h.create_room("room", "b").unwrap();
        h.sharing(&Owner, true, true).unwrap();
        h.membership("room", &Owner, "p", true, 0).unwrap();
        let original = event("person-change");
        h.receive(&original, &original, 1, Gate::Ready).unwrap();
        let mut current = event(original.id);
        current.actor.person = "other".into();
        assert_eq!(h.submit(&original, &current, 2, || panic!("remapped person dispatched")).unwrap(), Reply::Denied);
    }

    #[test]
    fn carried_send_never_answers_before_its_turn() {
        let root = crate::test_profile();
        let h = crate::open(root.path()).unwrap();
        h.create_room("room", "b").unwrap();
        h.sharing(&Owner, true, true).unwrap();
        h.membership("room", &Owner, "p", true, 0).unwrap();
        let (head, next) = (event("1"), event("2"));
        let joined = crate::ingress::Joined {
            event: &next,
            offset: None,
            intervening: 0,
        };
        h.records(|t| crate::ingress::admit(&h, t, &head, &head, 1, Gate::Ready, &[joined], None))
            .unwrap();
        let mut sends = 0;
        let mut send = || {
            sends += 1;
            Submission::Accepted("r".into())
        };
        assert_eq!(h.submit(&next, &next, 2, &mut send).unwrap(), Reply::Pending);
        assert_eq!(
            h.submit(&head, &head, 2, &mut send).unwrap(),
            Reply::Delivered("r".into())
        );
        assert_eq!(
            h.submit(&next, &next, 3, &mut send).unwrap(),
            Reply::Delivered("r".into())
        );
        assert_eq!(sends, 1);
    }
    /// The turn and the send run while the host's connection is free and no
    /// transaction is open.
    #[test]
    fn turns_and_sends_run_outside_the_host_lock() {
        let root = crate::test_profile();
        let h = crate::open(root.path()).unwrap();
        h.create_room("room", "b").unwrap();
        h.sharing(&Owner, true, true).unwrap();
        h.membership("room", &Owner, "p", true, 0).unwrap();
        let e = event("1");
        h.receive(&e, &e, 1, Gate::Ready).unwrap();
        let mut free = vec![];
        h.answer(&e, &e, 2, |_| {
            free.push(h.db.try_lock().is_ok());
            Some("answer".into())
        })
        .unwrap();
        let (settled, error) = h.drain_replies(&e, 3, |_| {
            free.push(h.db.try_lock().is_ok());
            Submission::Accepted("r".into())
        });
        assert!(error.is_none());
        assert_eq!(settled, [(1, Reply::Delivered("r".into()))]);
        assert_eq!(free, [true, true]);
    }
}
