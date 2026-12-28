//! Local inbox and prompt decisions.
//! An item comment cannot consume a permission.
//! The adapter supplies the current call and policy at use.

use crate::{Host, Result, fault, groups::*, turns::Audience};
use rusqlite::{OptionalExtension, params};

pub(crate) mod panel;
#[derive(Debug, Clone, Copy)]
pub struct Prompt<'a> {
    pub id: &'a str,
    pub room: &'a str,
    pub session: &'a str,
    pub generation: i64,
    pub policy: i64,
    pub arguments: &'a str,
    pub expires: i64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Planned,
    Working,
    Waiting,
    NeedsYou,
    Done,
    Canceled,
}

fn check_prompt(t: &rusqlite::Connection, p: &Prompt, now: i64) -> Result<()> {
    let found: bool = t
        .query_row(
            "SELECT EXISTS(SELECT 1
                FROM prompts
                WHERE id=?
                AND room=?
                AND session=?
                AND generation=?
                AND policy=?
                AND args=?
                AND expires=?
                AND retired=0)",
            params![
                p.id,
                p.room,
                p.session,
                p.generation,
                p.policy,
                p.arguments,
                p.expires
            ],
            |r| r.get(0),
        )
        .map_err(db)?;
    if !found {
        return Err(fault("approval_changed"));
    }
    if now >= p.expires {
        return Err(fault("expired"));
    }
    Ok(())
}
impl Host {
    pub fn ask(&self, p: &Prompt) -> Result<()> {
        self.lifecycle(|t| {
            access(t, p.room, "")?;
            if t.query_row("SELECT EXISTS(SELECT 1
                FROM lineage
                WHERE old=? OR (next=?
                AND room!=?))", [p.session, p.session, p.room], |r| {
                r.get::<_, bool>(0)
            })
            .map_err(db)?
            {
                return Err(fault("invalid_lineage"));
            }
            t.execute(
                "INSERT INTO prompts(id,room,session,generation,policy,args,expires) VALUES(?,?,?,?,?,?,?)",
                params![
                    p.id,
                    p.room,
                    p.session,
                    p.generation,
                    p.policy,
                    p.arguments,
                    p.expires
                ],
            )
            .map(drop)
            .map_err(db)
        })
    }
    pub fn approve(&self, p: &Prompt, a: &Audience, now: i64) -> Result<()> {
        self.lifecycle(|t| {
            check_prompt(t, p, now)?;
            let actor = principal(a)?;
            let epoch = access(t, p.room, actor)?;
            if t.execute(
                "UPDATE prompts
                SET actor=?,epoch=?
                WHERE id=?
                AND actor IS NULL",
                params![actor, epoch, p.id],
            )
            .map_err(db)?
                == 0
            {
                return Err(fault("decided"));
            }
            Ok(())
        })
    }
    /// True only for the transaction that consumed the approval.
    pub fn consume(&self, p: &Prompt, now: i64) -> Result<bool> {
        self.lifecycle(|t| {
            check_prompt(t, p, now)?;
            let (actor, epoch): (String, i64) = t
                .query_row(
                    "SELECT actor,epoch
                FROM prompts
                WHERE id=?
                AND actor IS NOT NULL",
                    [p.id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .map_err(|_| fault("denied"))?;
            if access(t, p.room, &actor)? != epoch {
                return Err(fault("denied"));
            }
            t.execute("UPDATE prompts SET used=1 WHERE id=? AND used=0", [p.id])
                .map(|n| n > 0)
                .map_err(db)
        })
    }
    pub fn add_item(&self, room: &str, id: &str, title: &str, priority: i32) -> Result<()> {
        if title.is_empty() || title.chars().count() > 200 {
            return Err(fault("invalid_title"));
        }
        self.lifecycle(|t| {
            t.execute(
                "INSERT INTO work_items(id,room,title,priority) VALUES(?,?,?,?)",
                params![id, room, title, priority],
            )
            .map(drop)
            .map_err(db)
        })
    }
    pub fn item(&self, id: &str) -> Result<(i64, Status, String)> {
        self.lifecycle(|t| {
            t.query_row(
                "SELECT rev,status,body FROM work_items WHERE id=?",
                [id],
                |r| {
                    Ok((
                        r.get(0)?,
                        status_of(r.get(1)?)?,
                        r.get(2)?,
                    ))
                },
            )
            .map_err(db)
        })
    }
    pub fn inbox(&self, room: &str, a: &Audience) -> Result<Vec<String>> {
        self.inbox_at(room, a, i64::MIN)
    }
    pub fn inbox_at(&self, room: &str, a: &Audience, now: i64) -> Result<Vec<String>> {
        self.lifecycle(|t| {
            access(t, room, principal(a)?)?;
            let mut q = t
                .prepare(
                    "SELECT id
                FROM work_items
                WHERE room=?
                AND status<4
                AND (snooze IS NULL OR snooze<=?)
                ORDER BY priority DESC,rowid LIMIT 50",
                )
                .map_err(db)?;
            q.query_map(params![room, now], |r| r.get(0))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })
    }
}
impl Host {
    pub fn mark_seen(&self, id: &str, a: &Audience, rev: i64) -> Result<()> {
        self.lifecycle(|t| Self::mark_seen_in(t, id, a, rev))
    }

    fn mark_seen_in(t: &rusqlite::Connection, id: &str, a: &Audience, rev: i64) -> Result<()> {
        item_access(t, id, a)?;
        if t.execute(
            "INSERT OR REPLACE INTO seen
            SELECT id,?,rev
            FROM work_items
            WHERE id=?
            AND rev=?",
            params![principal(a)?, id, rev],
        )
        .map_err(db)?
            == 0
        {
            return Err(fault("item_changed"));
        }
        Ok(())
    }
    pub fn unread(&self, id: &str, a: &Audience) -> Result<bool> {
        self.lifecycle(|t| {
            item_access(t, id, a)?;
            t.query_row(
                "SELECT rev>coalesce((SELECT rev
                FROM seen
                WHERE item=?1
                AND actor=?2),-1)
                FROM work_items
                WHERE id=?1",
                [id, principal(a)?],
                |r| r.get(0),
            )
            .map_err(db)
        })
    }
    pub fn wakes(&self, room: &str, a: &Audience) -> Result<Vec<(String, i64)>> {
        self.lifecycle(|t| {
            access(t, room, principal(a)?)?;
            let mut q = t
                .prepare(
                    "SELECT item,e.rev
                FROM item_events e JOIN work_items i ON i.id=e.item
                WHERE room=?
                AND wake=1
                ORDER BY e.rowid",
                )
                .map_err(db)?;
            q.query_map([room], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })
    }
    pub fn link_wait(&self, id: &str, timer: &str, rev: i64) -> Result<()> {
        self.lifecycle(|t| {
            if t.execute(
                "UPDATE work_items
                SET timer=?1,rev=rev+1
                WHERE id=?2
                AND rev=?3
                AND timer IS NULL
                AND EXISTS(SELECT 1
                FROM timers
                WHERE id=?1
                AND room=work_items.room)",
                params![timer, id, rev],
            )
            .map_err(db)?
                == 0
            {
                return Err(fault("item_changed"));
            }
            Ok(())
        })
    }
}

fn item_access(t: &rusqlite::Connection, id: &str, a: &Audience) -> Result<()> {
    let room: String = t
        .query_row("SELECT room FROM work_items WHERE id=?", [id], |r| r.get(0))
        .map_err(db)?;
    access(t, &room, principal(a)?).map(drop)
}


const STATUSES: [Status; 6] = [
    Status::Planned,
    Status::Working,
    Status::Waiting,
    Status::NeedsYou,
    Status::Done,
    Status::Canceled,
];
pub(crate) fn status_of(n: i64) -> rusqlite::Result<Status> {
    usize::try_from(n)
        .ok()
        .and_then(|n| STATUSES.get(n).copied())
        .ok_or(rusqlite::Error::InvalidQuery)
}
fn is_open(s: Status) -> bool {
    !matches!(s, Status::Done | Status::Canceled)
}
/// Longer text is refused, so details go in a file the item links (`BOT_ITEM_LIMITS.text`).
const TEXT_MAX: usize = 8000;
const LINKS_MAX: i64 = 1000;
const SNOOZE_MAX_MS: i64 = 366 * 86_400_000;

/// Kinds of reference an item links, as Orca's `BOT_ITEM_LINK_KINDS`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkKind {
    Dispatch,
    Pr,
    Url,
    File,
    Automation,
}
impl LinkKind {
    fn word(self) -> &'static str {
        match self {
            Self::Dispatch => "dispatch",
            Self::Pr => "pr",
            Self::Url => "url",
            Self::File => "file",
            Self::Automation => "automation",
        }
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrState {
    Open,
    Draft,
    Merged,
    Closed,
}
impl PrState {
    fn word(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Draft => "draft",
            Self::Merged => "merged",
            Self::Closed => "closed",
        }
    }
    fn read(word: &str) -> Option<Self> {
        [Self::Open, Self::Draft, Self::Merged, Self::Closed]
            .into_iter()
            .find(|s| s.word() == word)
    }
}
/// A worker as the item sees it. Unknown (orchestration unreadable) and Missing (its records are
/// gone) are no evidence of success or failure.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkerState {
    Working,
    Completed,
    Failed,
    Stopped,
    Unknown,
    Missing,
}
impl WorkerState {
    fn word(self) -> &'static str {
        match self {
            Self::Working => "working",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
            Self::Unknown => "unknown",
            Self::Missing => "missing",
        }
    }
}
/// What the caller read live for one link just before a close. A PR the caller could not read
/// is left out, so its cached state stands; a worker left out counts as unknown.
#[derive(Debug, Clone, Copy)]
pub enum Live<'a> {
    Pr(&'a str, PrState),
    Worker(&'a str, WorkerState),
    Wait(&'a str, bool),
}
/// Who writes: the owner, or a bot from one of its chats (a room).
#[derive(Debug, Clone, Copy)]
pub enum Writer<'a> {
    Owner,
    Chat(&'a str),
}
#[derive(Debug, Clone, Copy)]
pub enum Assignee<'a> {
    Owner,
    Chat(&'a str),
}
/// Done with an optional note, or canceled with a reason; `force` closes over open work and
/// needs a reason (`assertBotItemCloseForceArgs`).
#[derive(Debug, Clone, Copy)]
pub struct Close<'a> {
    pub to: Status,
    pub note: Option<&'a str>,
    pub reason: Option<&'a str>,
    pub force: bool,
}
/// The links a close checked, as `kind:ref`, and the open work that blocks it, one line each.
#[derive(Debug, Default)]
pub struct Guard {
    pub checked: Vec<String>,
    pub blockers: Vec<String>,
}

pub(crate) fn schema(t: &rusqlite::Connection) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS item_links(item TEXT,kind TEXT,ref TEXT,pr TEXT,
            PRIMARY KEY(item,kind,ref));
        CREATE TABLE IF NOT EXISTS item_log(item TEXT,rev INTEGER,kind TEXT,owner INTEGER,
            request TEXT,PRIMARY KEY(item,rev));
        CREATE UNIQUE INDEX IF NOT EXISTS item_log_request ON item_log(item,request)
            WHERE request IS NOT NULL;
        CREATE TABLE IF NOT EXISTS item_state(item TEXT PRIMARY KEY,question INTEGER,note TEXT,
            forced TEXT);",
    )
    .map_err(db)
}
struct Row {
    room: String,
    status: Status,
    human: bool,
    snooze: Option<i64>,
    question: Option<i64>,
}
fn row(t: &rusqlite::Connection, id: &str) -> Result<Row> {
    t.query_row(
        "SELECT room,status,human,snooze,(SELECT question FROM item_state WHERE item=?1)
            FROM work_items WHERE id=?1",
        [id],
        |r| {
            Ok(Row {
                room: r.get(0)?,
                status: status_of(r.get(1)?)?,
                human: r.get(2)?,
                snooze: r.get(3)?,
                question: r.get(4)?,
            })
        },
    )
    .map_err(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => fault("not_found"),
        other => db(other),
    })
}
/// One write: the item's next revision, its event, and whether it wakes the item's chat.
fn event(
    t: &rusqlite::Connection,
    id: &str,
    kind: &str,
    by_owner: bool,
    request: Option<&str>,
    body: &str,
    wake: bool,
) -> Result<i64> {
    let rev: i64 = t
        .query_row(
            "UPDATE work_items SET rev=rev+1 WHERE id=? RETURNING rev",
            [id],
            |r| r.get(0),
        )
        .map_err(db)?;
    t.execute(
        "INSERT INTO item_events(item,rev,body,wake) VALUES(?,?,?,?)",
        params![id, rev, body, wake],
    )
    .map_err(db)?;
    t.execute(
        "INSERT INTO item_log(item,rev,kind,owner,request) VALUES(?,?,?,?,?)",
        params![id, rev, kind, by_owner, request],
    )
    .map_err(db)?;
    Ok(rev)
}
fn set_status(t: &rusqlite::Connection, id: &str, status: Status, body: &str) -> Result<()> {
    t.execute(
        "UPDATE work_items SET status=?,body=?,snooze=NULL WHERE id=?",
        params![status as i64, body, id],
    )
    .map_err(db)?;
    t.execute(
        "INSERT INTO item_state(item) VALUES(?) ON CONFLICT(item) DO UPDATE SET question=NULL",
        [id],
    )
    .map(drop)
    .map_err(db)
}
fn bot_of(t: &rusqlite::Connection, room: &str) -> Result<String> {
    t.query_row("SELECT bot FROM rooms WHERE id=?", [room], |r| r.get(0))
        .map_err(|_| fault("denied"))
}
/// A bot writes only items of its own chats (`assertBotItemOwnerWrite`).
fn own_write(t: &rusqlite::Connection, item: &Row, by: Writer) -> Result<bool> {
    match by {
        Writer::Owner => Ok(true),
        Writer::Chat(chat) => {
            if bot_of(t, chat)? != bot_of(t, &item.room)? {
                return Err(fault("not_owner"));
            }
            Ok(chat != item.room)
        }
    }
}
fn too_long(text: Option<&str>) -> bool {
    text.is_some_and(|t| t.chars().count() > TEXT_MAX)
}
fn blank(text: Option<&str>) -> bool {
    text.is_none_or(|t| t.trim().is_empty())
}
fn link_words(t: &rusqlite::Connection, id: &str) -> Result<Vec<(String, String, Option<String>)>> {
    let mut q = t
        .prepare("SELECT kind,ref,pr FROM item_links WHERE item=? ORDER BY rowid")
        .map_err(db)?;
    q.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
}
fn table(t: &rusqlite::Connection, name: &str) -> Result<bool> {
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?)",
        [name],
        |r| r.get(0),
    )
    .map_err(db)
}
/// The bot whose conversation started this worker, as this host's work records say.
fn started_by(t: &rusqlite::Connection, dispatch: &str) -> Result<Option<String>> {
    if !table(t, "bot_work")? {
        return Ok(None);
    }
    t.query_row(
        "SELECT bot FROM bot_work WHERE dispatch=? ORDER BY id DESC LIMIT 1",
        [dispatch],
        |r| r.get(0),
    )
    .optional()
    .map_err(db)
}
fn rule_enabled(t: &rusqlite::Connection, rule: &str) -> Result<bool> {
    if !table(t, "automations")? {
        return Ok(false);
    }
    t.query_row(
        "SELECT coalesce((SELECT enabled FROM automations WHERE id=?),0)",
        [rule],
        |r| r.get(0),
    )
    .map_err(db)
}
/// `inspectBotItemCloseGuard` and `botItemOpenWork`: open or draft PRs (the fresh state, else the
/// cached one), live or unreadable workers, active waits, and this host's own unsettled work.
fn guard(t: &rusqlite::Connection, id: &str, fresh: &[Live]) -> Result<Guard> {
    let mut g = Guard::default();
    for (kind, reference, cached) in link_words(t, id)? {
        g.checked.push(format!("{kind}:{reference}"));
        match kind.as_str() {
            "pr" => {
                let read = fresh.iter().find_map(|l| match l {
                    Live::Pr(r, s) if r.eq_ignore_ascii_case(&reference) => Some(*s),
                    _ => None,
                });
                if let Some(state) = read {
                    t.execute(
                        "UPDATE item_links SET pr=? WHERE item=? AND kind='pr' AND ref=?",
                        params![state.word(), id, reference],
                    )
                    .map_err(db)?;
                }
                let state = read.or_else(|| cached.as_deref().and_then(PrState::read));
                if let Some(s @ (PrState::Open | PrState::Draft)) = state {
                    g.blockers
                        .push(format!("Open PR: {reference} ({})", s.word()));
                }
            }
            "dispatch" => {
                let state = fresh
                    .iter()
                    .find_map(|l| match l {
                        Live::Worker(r, s) if *r == reference => Some(*s),
                        _ => None,
                    })
                    .unwrap_or(WorkerState::Unknown);
                if matches!(state, WorkerState::Working | WorkerState::Unknown) {
                    g.blockers.push(format!(
                        "Live worker: dispatch:{reference} ({})",
                        state.word()
                    ));
                }
            }
            "automation" => {
                let active = match fresh.iter().find_map(|l| match l {
                    Live::Wait(r, on) if *r == reference => Some(*on),
                    _ => None,
                }) {
                    Some(on) => on,
                    None => rule_enabled(t, &reference)?,
                };
                if active {
                    g.blockers
                        .push(format!("Active wait: automation:{reference}"));
                }
            }
            _ => {}
        }
    }
    let mut q = t
        .prepare("SELECT id FROM work WHERE item=? AND report IS NULL ORDER BY id")
        .map_err(db)?;
    for work in q
        .query_map([id], |r| r.get::<_, i64>(0))
        .map_err(db)?
    {
        g.blockers
            .push(format!("Live worker: work:{}", work.map_err(db)?));
    }
    let mut q = t
        .prepare(
            "SELECT timers.id FROM timers JOIN work_items i ON timers.id=i.timer
            WHERE i.id=? AND fired=0",
        )
        .map_err(db)?;
    for timer in q.query_map([id], |r| r.get::<_, String>(0)).map_err(db)? {
        g.blockers
            .push(format!("Active wait: timer:{}", timer.map_err(db)?));
    }
    Ok(g)
}
/// `prepareBotItemClose`, `assertCheckedLinksUnchanged` and `assertBotItemCloseAllowed`, then the
/// close itself; `checked` None means the links are read in this same transaction.
fn close_in(
    t: &rusqlite::Connection,
    id: &str,
    by: Writer,
    c: &Close,
    fresh: &[Live],
    checked: Option<&[String]>,
    wake: Option<bool>,
) -> Result<i64> {
    let item = row(t, id)?;
    let mails = own_write(t, &item, by)?;
    let done = match c.to {
        Status::Done => true,
        Status::Canceled => false,
        _ => return Err(fault("invalid_argument")),
    };
    let reason = if done { c.reason } else { c.reason.or(c.note) };
    let note = if done { c.note } else { None };
    if too_long(note) || too_long(reason) {
        return Err(fault("invalid_argument"));
    }
    if (!done && blank(reason))
        || (done && reason.is_some() && !c.force)
        || (done && c.force && blank(reason) && blank(note))
    {
        return Err(fault("invalid_argument"));
    }
    if !is_open(item.status) {
        return Err(fault("item_closed"));
    }
    let g = guard(t, id, fresh)?;
    if let Some(checked) = checked
        && g.checked.iter().any(|link| !checked.contains(link))
    {
        return Err(fault("item_changed"));
    }
    if !c.force && !g.blockers.is_empty() {
        return Err(fault("item_has_open_work"));
    }
    let close_note = if done && !blank(note) { note } else { reason };
    let forced = (done && c.force && !blank(reason) && !blank(note))
        .then_some(reason)
        .flatten()
        .filter(|r| Some(r.trim()) != note.map(str::trim));
    let body = close_note.unwrap_or("");
    set_status(t, id, c.to, body)?;
    let rev = event(
        t,
        id,
        "status",
        matches!(by, Writer::Owner),
        None,
        body,
        wake.unwrap_or(mails),
    )?;
    t.execute(
        "UPDATE item_state SET note=?,forced=? WHERE item=?",
        params![close_note, forced, id],
    )
    .map_err(db)?;
    Ok(rev)
}
impl Host {
    /// Returns whether the committed item event owes a wake to its chat. A close goes through
    /// the same guard as `close_item`, with the note (done) or reason (canceled) from `body`.
    pub fn change_item(&self, id: &str, rev: i64, status: Status, body: &str) -> Result<bool> {
        self.lifecycle(|t| {
            schema(t)?;
            if body.chars().count() > TEXT_MAX {
                return Err(fault("invalid_body"));
            }
            let current: i64 = t
                .query_row("SELECT rev FROM work_items WHERE id=?", [id], |r| r.get(0))
                .map_err(|_| fault("item_changed"))?;
            if current != rev {
                return Err(fault("item_changed"));
            }
            let item = row(t, id)?;
            // A closed item reopens only to Planned or Working, without its close note
            // (`assertBotItemOpen`, `writeStatus`).
            if !is_open(item.status) {
                if !matches!(status, Status::Planned | Status::Working) {
                    return Err(fault("item_closed"));
                }
                t.execute(
                    "UPDATE item_state SET note=NULL,forced=NULL WHERE item=?",
                    [id],
                )
                .map_err(db)?;
            }
            if !is_open(status) {
                let close = Close {
                    to: status,
                    note: Some(body),
                    reason: (status == Status::Canceled).then_some(body),
                    force: false,
                };
                let wake = !body.is_empty();
                let chat = item.room.clone();
                close_in(t, id, Writer::Chat(&chat), &close, &[], None, Some(wake))?;
                return Ok(wake);
            }
            set_status(t, id, status, body)?;
            let wake = !body.is_empty()
                || (!item.human && !(item.status == Status::Waiting && status == Status::Waiting));
            let kind = if item.status == status { "set" } else { "status" };
            let rev = event(t, id, kind, false, None, body, wake)?;
            if status == Status::NeedsYou && !body.is_empty() {
                t.execute(
                    "UPDATE item_state SET question=? WHERE item=?",
                    params![rev, id],
                )
                .map_err(db)?;
            }
            Ok(wake)
        })
    }
    /// Adds the links not there yet. A worker the item's own bot links moves Planned, Waiting, or
    /// Needs you with no open question to Working (`picksUpOnWorker`). None: nothing new.
    pub fn link_item(&self, id: &str, by: Writer, links: &[(LinkKind, &str)]) -> Result<Option<i64>> {
        self.lifecycle(|t| Self::link_in(t,id,by,links,false,None).map(|(rev,_)|rev))
    }

    // The owner panel checks room membership and the revision in this same
    // transaction. A dry run checks even the deduplicated item-wide limit.
    fn link_in(t:&rusqlite::Connection,id:&str,by:Writer,links:&[(LinkKind,&str)],
        check:bool,request:Option<&str>) -> Result<(Option<i64>,usize)> {
            schema(t)?;
            let item = row(t, id)?;
            let (mails, own_bot) = match by {
                Writer::Owner => (true, false),
                Writer::Chat(chat) => {
                    let bot = bot_of(t, chat)?;
                    let own = bot == bot_of(t, &item.room)?;
                    // Another bot links only workers it started (`assertBotItemAttach`).
                    for &(kind, reference) in links {
                        if !own
                            && kind == LinkKind::Dispatch
                            && started_by(t, reference)?.as_deref() != Some(bot.as_str())
                        {
                            return Err(fault("not_owner"));
                        }
                    }
                    (chat != item.room, own)
                }
            };
            if !is_open(item.status) {
                return Err(fault("item_closed"));
            }
            let held = link_words(t, id)?;
            let mut fresh: Vec<(LinkKind, &str)> = Vec::new();
            for &(kind, reference) in links {
                if reference.trim().is_empty() || reference.chars().count() > TEXT_MAX {
                    return Err(fault("invalid_argument"));
                }
                if !held.iter().any(|(k, r, _)| k == kind.word() && r == reference)
                    && !fresh.contains(&(kind, reference))
                {
                    fresh.push((kind, reference));
                }
            }
            if fresh.is_empty() {
                return Ok((None,0));
            }
            if held.len() as i64 + fresh.len() as i64 > LINKS_MAX {
                return Err(fault("invalid_argument"));
            }
            if check { return Ok((None,0)); }
            let words: Vec<String> = fresh
                .iter()
                .map(|(k, r)| format!("{}:{r}", k.word()))
                .collect();
            let owner = matches!(by, Writer::Owner);
            let mut rev = event(t, id, "linked", owner, request, &words.join(" "), mails)?;
            for (kind, reference) in &fresh {
                t.execute(
                    "INSERT INTO item_links(item,kind,ref) VALUES(?,?,?)",
                    params![id, kind.word(), reference],
                )
                .map_err(db)?;
            }
            let picks_up = matches!(item.status, Status::Planned | Status::Waiting)
                || (item.status == Status::NeedsYou && item.question.is_none());
            if own_bot && picks_up && fresh.iter().any(|(k, _)| *k == LinkKind::Dispatch) {
                set_status(t, id, Status::Working, "")?;
                rev = event(t, id, "status", false, None, "", mails)?;
            }
            Ok((Some(rev),fresh.len()))
    }
    /// What a close would be refused for, and the links it checked: pass both to `close_item`.
    pub fn close_guard(&self, id: &str, fresh: &[Live]) -> Result<Guard> {
        self.lifecycle(|t| {
            schema(t)?;
            row(t, id)?;
            guard(t, id, fresh)
        })
    }
    /// Done or canceled after `close_guard`: a link added since it read is `item_changed`.
    pub fn close_item(
        &self,
        id: &str,
        by: Writer,
        c: &Close,
        fresh: &[Live],
        checked: &[String],
    ) -> Result<i64> {
        self.lifecycle(|t| {
            schema(t)?;
            close_in(t, id, by, c, fresh, Some(checked), None)
        })
    }
    /// The close note: the done note, else the reason.
    pub fn close_note(&self, id: &str) -> Result<Option<String>> {
        self.lifecycle(|t| {
            schema(t)?;
            t.query_row("SELECT note FROM item_state WHERE item=?", [id], |r| r.get(0))
                .optional()
                .map(Option::flatten)
                .map_err(db)
        })
    }
    /// The owner's comment, mailed to the item's chat. Sent again with the same request id it
    /// returns the comment it already made. `question` names the ask it answers; a reply hands a
    /// Needs you item back to the bot.
    pub fn comment(
        &self,
        id: &str,
        a: &Audience,
        text: &str,
        request: Option<&str>,
        question: Option<i64>,
    ) -> Result<i64> {
        self.lifecycle(|t| Self::comment_in(t, id, a, text, request, question))
    }

    fn comment_in(
        t: &rusqlite::Connection,
        id: &str,
        a: &Audience,
        text: &str,
        request: Option<&str>,
        question: Option<i64>,
    ) -> Result<i64> {
        owner(a)?;
        if text.trim().is_empty() || text.chars().count() > TEXT_MAX {
            return Err(fault("invalid_argument"));
        }
        schema(t)?;
        let item = row(t, id)?;
        if let Some(request) = request
            && let Some(made) = t
                .query_row(
                    "SELECT rev FROM item_log WHERE item=? AND request=?",
                    [id, request],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?
        {
            return Ok(made);
        }
        let asking = (item.status == Status::NeedsYou)
            .then_some(item.question)
            .flatten();
        if let Some(q) = question {
            if !is_open(item.status) {
                return Err(fault("item_closed"));
            }
            if asking != Some(q) {
                return Err(fault("item_changed"));
            }
        }
        let rev = event(t, id, "commented", true, request, text, true)?;
        if item.snooze.is_some() {
            t.execute("UPDATE work_items SET snooze=NULL WHERE id=?", [id])
                .map_err(db)?;
        }
        if item.status == Status::NeedsYou {
            set_status(t, id, Status::Working, "")?;
            event(t, id, "status", true, None, "", true)?;
        }
        Ok(rev)
    }
    /// Snoozes the item until a time, or brings it back with None; no mail. Refused when anyone
    /// but the owner changed its status after revision `seen`, which the owner's view showed.
    pub fn snooze(&self, id: &str, a: &Audience, seen: i64, now: i64, until: Option<i64>) -> Result<()> {
        self.lifecycle(|t| Self::snooze_in(t, id, a, seen, now, until))
    }

    fn snooze_in(t: &rusqlite::Connection, id: &str, a: &Audience, seen: i64, now: i64, until: Option<i64>) -> Result<()> {
        owner(a)?;
        if until.is_some_and(|until| until <= now || until.saturating_sub(now) > SNOOZE_MAX_MS) {
            return Err(fault("invalid_argument"));
        }
        schema(t)?;
        let item = row(t, id)?;
        if !is_open(item.status) {
            return Err(fault("item_closed"));
        }
        let Some(until) = until else {
            if item.snooze.is_some_and(|s| s > now) {
                t.execute("UPDATE work_items SET snooze=NULL WHERE id=?", [id])
                    .map_err(db)?;
                event(t, id, "unsnoozed", true, None, "", false)?;
            }
            return Ok(());
        };
        let moved: bool = t
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM item_log WHERE item=? AND rev>?
                    AND kind='status' AND owner=0)",
                params![id, seen],
                |r| r.get(0),
            )
            .map_err(db)?;
        if moved {
            return Err(fault("item_changed"));
        }
        t.execute(
            "UPDATE work_items SET snooze=? WHERE id=?",
            params![until, id],
        )
        .map_err(db)?;
        event(t, id, "snoozed", true, None, "", false).map(drop)
    }
    /// The owner hands an open item to themself (no bot wakes) or to a bot chat (it wakes).
    /// None: it was already assigned there.
    pub fn reassign(&self, id: &str, a: &Audience, to: Assignee) -> Result<Option<i64>> {
        self.lifecycle(|t| Self::reassign_in(t, id, a, to))
    }

    fn reassign_in(t: &rusqlite::Connection, id: &str, a: &Audience, to: Assignee) -> Result<Option<i64>> {
        owner(a)?;
        schema(t)?;
        let item = row(t, id)?;
        Self::move_in(t, id, &item, to, true, "")
    }

    fn move_in(
        t: &rusqlite::Connection,
        id: &str,
        item: &Row,
        to: Assignee,
        by_owner: bool,
        note: &str,
    ) -> Result<Option<i64>> {
        if !is_open(item.status) {
            return Err(fault("item_closed"));
        }
        let (room, human, wake) = match to {
            Assignee::Owner => (item.room.as_str(), true, false),
            Assignee::Chat(chat) => {
                bot_of(t, chat)?;
                (chat, false, true)
            }
        };
        if item.human == human && item.room == room {
            return Ok(None);
        }
        t.execute(
            "UPDATE work_items SET human=?,room=?,snooze=CASE WHEN ? THEN snooze END WHERE id=?",
            params![human, room, human, id],
        )
        .map_err(db)?;
        event(t, id, "reassigned", by_owner, None, note, wake).map(Some)
    }
}

/// The orchestration writer has already checked the live session, board
/// visibility and expected version in this same transaction.
pub(crate) enum BoardChange<'a> {
    Comment(&'a str),
    StatusNote(&'a str),
    Set(Status, &'a str),
    Reassign(Assignee<'a>, &'a str),
}

pub(crate) fn board_write(
    t: &rusqlite::Transaction<'_>,
    id: &str,
    writer: Writer<'_>,
    change: BoardChange<'_>,
) -> Result<Option<i64>> {
    let item = row(t, id)?;
    let owner = matches!(writer, Writer::Owner);
    let wake = own_write(t, &item, writer)?;
    if item.human && !owner {
        return Err(fault("not_owner"));
    }
    match change {
        BoardChange::Reassign(target, note) => Host::move_in(t, id, &item, target, owner, note),
        BoardChange::Comment(text) => {
            // A note is neither an answer to a Needs you question nor a grant.
            event(t, id, "commented", owner, None, text, wake && !item.human).map(Some)
        }
        BoardChange::StatusNote(text) => {
            if !is_open(item.status) {
                return Err(fault("item_closed"));
            }
            event(t, id, "bot-status", owner, None, text, false).map(Some)
        }
        BoardChange::Set(status, text) if !is_open(status) => {
            let close = Close {
                to: status,
                note: (status == Status::Done && !text.is_empty()).then_some(text),
                reason: (status == Status::Canceled).then_some(text),
                force: false,
            };
            close_in(t, id, writer, &close, &[], None, Some(wake && !item.human)).map(Some)
        }
        BoardChange::Set(status, text) => {
            if !is_open(item.status) {
                if !matches!(status, Status::Planned | Status::Working) {
                    return Err(fault("item_closed"));
                }
                if !owner && item.status == Status::Canceled {
                    let canceled_by_owner = t.query_row(
                        "SELECT owner FROM item_log WHERE item=? AND kind='status' ORDER BY rev DESC LIMIT 1",
                        [id], |row| row.get::<_, bool>(0),
                    ).optional().map_err(db)?.unwrap_or(true);
                    if canceled_by_owner {
                        return Err(fault("item_closed"));
                    }
                }
                t.execute("UPDATE item_state SET note=NULL,forced=NULL WHERE item=?", [id]).map_err(db)?;
            }
            set_status(t, id, status, text)?;
            let kind = if item.status == status { "set" } else { "status" };
            let rev = event(t, id, kind, owner, None, text, wake && !item.human)?;
            if status == Status::NeedsYou && !text.is_empty() {
                t.execute("UPDATE item_state SET question=? WHERE item=?", params![rev,id]).map_err(db)?;
            }
            Ok(Some(rev))
        }
    }
}
