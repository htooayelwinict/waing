//! A bot's memory, Look Around and Tidy (Orca row 07). Memory is one note per bot whose lines are
//! facts (Orca `bot-memory-lines.ts`); every change is a history row of the fact lines it added
//! and removed, so an undo touches only its own lines.
//! The scheduler supplies the local day, activity and readiness snapshot.

use crate::{Host, Result, fault, groups::*, turns::Audience};
use rusqlite::{Connection, OptionalExtension, params};

const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;
/// Waing's bound on one bot's memory note.
const MEMORY_MAX_BYTES: usize = 8000;
/// `BOT_MEMORY_HISTORY_DAYS` and `MAX_ROWS` in Orca `bot-memory-history.ts`.
const HISTORY_DAYS: i64 = 90;
const HISTORY_ROWS: i64 = 1000;
/// `BOT_MEMORY_SEED_INTRO`: the how-to line a new bot's MEMORY.md starts with, not a fact.
const SEED_INTRO: &str = "One line per fact, newest first. Longer notes go in memory/<topic>.md.";
const SOURCE_SEPARATOR: &str = " · from: ";

// ---- Fact lines (Orca `bot-memory-lines.ts`, `bot-memory-fences.ts`, `bot-memory-anchors.ts`) ----

fn split(text: &str) -> (Vec<String>, &'static str) {
    let eol = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let lines = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect();
    (lines, eol)
}
/// A code fence opener or closer: three or more backticks with no backtick after them, or tildes.
fn fence(raw: &str) -> Option<(char, usize)> {
    let s = raw.trim_start();
    for mark in ['`', '~'] {
        let n = s.chars().take_while(|&c| c == mark).count();
        if n >= 3 && (mark == '~' || !s[n..].contains('`')) {
            return Some((mark, n));
        }
    }
    None
}
/// For each place between lines (0: above the first), the line opening the fence it is in, or -1.
fn fence_openers(lines: &[String]) -> Vec<isize> {
    let mut open: Option<(char, usize, isize)> = None;
    let mut openers = vec![-1];
    for (i, raw) in lines.iter().enumerate() {
        if let Some((mark, n)) = fence(raw) {
            match open {
                None => open = Some((mark, n, i as isize)),
                Some((m, len, _)) if m == mark && n >= len && raw.trim().chars().all(|c| c == mark) => {
                    open = None
                }
                _ => {}
            }
        }
        openers.push(open.map_or(-1, |o| o.2));
    }
    openers
}
/// Headings ("# x", never "#123"), table rows, HTML comments and rules.
fn not_a_fact(plain: &str) -> bool {
    let hashes = plain.chars().take_while(|&c| c == '#').count();
    let heading = (1..=6).contains(&hashes)
        && plain[hashes..]
            .chars()
            .next()
            .is_none_or(char::is_whitespace);
    heading
        || plain.starts_with('|')
        || plain.starts_with("<!--")
        || plain
            .chars()
            .all(|c| c.is_whitespace() || "*_=:-".contains(c))
}
fn collapse(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}
/// `YYYY-MM-DD` then a separator (spaces, or a colon or dash between optional spaces).
fn undated(body: &str) -> &str {
    let b = body.as_bytes();
    let date = b.len() >= 10
        && b[..10]
            .iter()
            .enumerate()
            .all(|(i, c)| if i == 4 || i == 7 { *c == b'-' } else { c.is_ascii_digit() });
    if !date {
        return body;
    }
    let rest = &body[10..];
    let spaced = rest.trim_start();
    if let Some(after) = spaced
        .strip_prefix(':')
        .or_else(|| spaced.strip_prefix('–'))
        .or_else(|| spaced.strip_prefix('—'))
        .or_else(|| spaced.strip_prefix('-'))
    {
        return after.trim();
    }
    if spaced.len() < rest.len() {
        return spaced.trim();
    }
    body
}
/// A line's fact key: its words without date, bullet, Orca's source mark or spacing.
fn fact_key(raw: &str) -> Option<String> {
    let plain = raw.trim();
    if plain.is_empty() || plain == SEED_INTRO || not_a_fact(plain) || fence(plain).is_some() {
        return None;
    }
    let start = raw.trim_start();
    let body = match start.strip_prefix(['-', '*']) {
        Some(rest) if rest.starts_with(char::is_whitespace) => rest.trim(),
        _ => plain,
    };
    if body.is_empty() {
        return None;
    }
    let text = undated(body);
    let text = match text.rfind(SOURCE_SEPARATOR) {
        Some(at) if at > 0 => text[..at].trim(),
        _ => text,
    };
    Some(collapse(text))
}
fn line_keys(lines: &[String]) -> Vec<Option<String>> {
    let openers = fence_openers(lines);
    lines
        .iter()
        .enumerate()
        .map(|(i, raw)| {
            (openers[i] == -1 && openers[i + 1] == -1)
                .then(|| fact_key(raw))
                .flatten()
        })
        .collect()
}
/// A fact line and the non-blank line it followed (None: the top).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Line {
    line: String,
    after: Option<String>,
}
#[derive(Debug, Default)]
struct Change {
    added: Vec<Line>,
    removed: Vec<Line>,
}
impl Change {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty()
    }
}
/// The facts `after` has that `before` hasn't, and the reverse (`botMemoryChange`).
fn change(before: &str, after: &str) -> Change {
    let only = |from: &str, other: &str| {
        let (other_lines, _) = split(other);
        let keys: std::collections::HashSet<String> =
            line_keys(&other_lines).into_iter().flatten().collect();
        let (rows, _) = split(from);
        let mut lines = Vec::new();
        let mut previous: Option<String> = None;
        for (raw, key) in rows.iter().zip(line_keys(&rows)) {
            if key.is_some_and(|k| !keys.contains(&k)) {
                lines.push(Line {
                    line: raw.clone(),
                    after: previous.clone(),
                });
            }
            if !raw.trim().is_empty() {
                previous = Some(raw.clone());
            }
        }
        lines
    };
    Change {
        added: only(after, before),
        removed: only(before, after),
    }
}
/// Where a fact put back goes: after the last copy of the line it followed outside a fence, else
/// after the last fact with that line's key, else after the last non-blank line; above a fence
/// that place is in (`botMemoryPutBack`).
fn put_back(lines: &mut Vec<String>, line: &str, after: Option<&str>) {
    let openers = fence_openers(lines);
    let anchor = |i: usize| openers[i + 1] == -1;
    let place = match after {
        None => 0,
        Some(after) => lines
            .iter()
            .enumerate()
            .rev()
            .find(|(i, raw)| raw.as_str() == after && anchor(*i))
            .map(|(i, _)| i + 1)
            .or_else(|| {
                let want = fact_key(after)?;
                let keys = line_keys(lines);
                (0..lines.len())
                    .rev()
                    .find(|&i| anchor(i) && keys[i].as_deref() == Some(want.as_str()))
                    .map(|i| i + 1)
            })
            .unwrap_or_else(|| {
                lines
                    .iter()
                    .rposition(|raw| !raw.trim().is_empty())
                    .map_or(0, |i| i + 1)
            }),
    };
    let at = match openers[place] {
        -1 => place,
        opener => opener as usize,
    };
    lines.insert(at, line.to_string());
}
/// `text` with `change` made: its removed facts gone and each added one not already there put
/// back where it was (`applyBotMemoryChange`).
fn apply(text: &str, change: &Change) -> String {
    if change.is_empty() {
        return text.to_string();
    }
    let gone: std::collections::HashSet<Option<String>> =
        change.removed.iter().map(|l| fact_key(&l.line)).collect();
    let (lines, eol) = split(text);
    let keys = line_keys(&lines);
    let mut kept: Vec<String> = lines
        .into_iter()
        .zip(keys)
        .filter(|(_, key)| key.is_none() || !gone.contains(key))
        .map(|(line, _)| line)
        .collect();
    for added in &change.added {
        let Some(key) = fact_key(&added.line) else {
            continue;
        };
        if line_keys(&kept).contains(&Some(key)) {
            continue;
        }
        put_back(&mut kept, &added.line, added.after.as_deref());
    }
    kept.join(eol)
}

// ---- Memory and its history (Orca `bot-memory-history.ts`, `bot-memory-record.ts`) ----

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryRow {
    pub id: i64,
    pub at: i64,
    /// "owner", "tidy", or "undo:<row id>".
    pub by: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
}
fn memory_schema(t: &Connection) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_history(id INTEGER PRIMARY KEY,bot TEXT NOT NULL,
            at INTEGER NOT NULL,by TEXT NOT NULL,added TEXT NOT NULL,removed TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS memory_history_bot ON memory_history(bot,id);",
    )
    .map_err(db)
}
fn current(t: &Connection, bot: &str) -> Result<(i64, String)> {
    t.query_row(
        "SELECT rev,body FROM notes WHERE bot=? ORDER BY rev DESC LIMIT 1",
        [bot],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map(|found| found.unwrap_or((0, String::new())))
    .map_err(db)
}
/// History past 90 days, and beyond the newest 1,000 rows, is deleted.
fn prune(t: &Connection, bot: &str, now: i64) -> Result<()> {
    t.execute(
        "DELETE FROM memory_history WHERE bot=?1 AND (at<?2 OR id NOT IN
            (SELECT id FROM memory_history WHERE bot=?1 ORDER BY id DESC LIMIT ?3))",
        params![bot, now - HISTORY_DAYS * DAY_MS, HISTORY_ROWS],
    )
    .map(drop)
    .map_err(db)
}
/// Whether a text holds a credential: a line `secret_like` matches, a line opening a private key
/// block (PGP included), or two adjacent lines whose join matches, when the second is not a rule
/// of `=` or `-` under a heading (a value on the line after its label).
fn holds_credential(lines: &[String]) -> bool {
    let rule = |line: &str| {
        let line = line.trim();
        !line.is_empty() && line.chars().all(|c| c == '=' || c == '-')
    };
    lines.iter().any(|line| {
        let lower = line.to_ascii_lowercase();
        secret_like(line) || (lower.contains("-----begin") && lower.contains("private key"))
    }) || lines
        .windows(2)
        .any(|pair| !rule(&pair[1]) && secret_like(&format!("{}\n{}", pair[0], pair[1])))
}
/// Writes `next` as the bot's memory at `rev`+1 and records what changed. A text holding a
/// credential is refused whole (`secret`): memory never filters what was written, so nothing is
/// cut out unseen and no history row needs redacting. Older revisions of the note are not kept.
fn record(t: &Connection, bot: &str, rev: i64, by: &str, next: &str, now: i64) -> Result<bool> {
    if next.len() > MEMORY_MAX_BYTES {
        return Err(fault("memory_limit"));
    }
    let (held, before) = current(t, bot)?;
    if held != rev {
        return Err(fault("memory_changed"));
    }
    if holds_credential(&split(next).0) {
        return Err(fault("secret"));
    }
    let made = change(&before, next);
    let words = |lines: &[Line]| {
        serde_json::Value::from(
            lines
                .iter()
                .map(|l| serde_json::json!([l.line, l.after]))
                .collect::<Vec<_>>(),
        )
        .to_string()
    };
    t.execute(
        "INSERT INTO notes(bot,rev,body) VALUES(?,?,?)",
        params![bot, rev + 1, next],
    )
    .map_err(db)?;
    t.execute("DELETE FROM notes WHERE bot=? AND rev<?", params![bot, rev + 1])
        .map_err(db)?;
    if !made.is_empty() {
        t.execute(
            "INSERT INTO memory_history(bot,at,by,added,removed) VALUES(?,?,?,?,?)",
            params![bot, now, by, words(&made.added), words(&made.removed)],
        )
        .map_err(db)?;
    }
    prune(t, bot, now)?;
    Ok(!made.is_empty())
}
struct Stored {
    id: i64,
    at: i64,
    by: String,
    added: Vec<Line>,
    removed: Vec<Line>,
}
fn history(t: &Connection, bot: &str, now: i64) -> Result<Vec<Stored>> {
    prune(t, bot, now)?;
    let mut q = t
        .prepare(
            "SELECT id,at,by,added,removed FROM memory_history WHERE bot=?
            ORDER BY id DESC",
        )
        .map_err(db)?;
    let rows = q
        .query_map([bot], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
            ))
        })
        .map_err(db)?;
    let mut out = Vec::new();
    for row in rows {
        let (id, at, by, added, removed) = row.map_err(db)?;
        let parse = |s: &str| -> Result<Vec<Line>> {
            let rows: Vec<(String, Option<String>)> =
                serde_json::from_str(s).map_err(|_| fault("storage_error"))?;
            Ok(rows
                .into_iter()
                .map(|(line, after)| Line { line, after })
                .collect())
        };
        out.push(Stored {
            id,
            at,
            by,
            added: parse(&added)?,
            removed: parse(&removed)?,
        });
    }
    Ok(out)
}
impl Host {
    /// The bot's memory and its revision; revision 0 and no text before the first write.
    pub fn memory(&self, bot: &str, a: &Audience) -> Result<(i64, String)> {
        owner(a)?;
        self.lifecycle(|t| {
            memory_schema(t)?;
            current(t, bot)
        })
    }
    /// The owner's save of the whole note, read at `rev`. A save made from an older read is
    /// refused, so the save that landed stands.
    pub fn edit_memory(&self, bot: &str, a: &Audience, rev: i64, text: &str, now: i64) -> Result<()> {
        owner(a)?;
        self.lifecycle(|t| {
            memory_schema(t)?;
            record(t, bot, rev, "owner", text, now).map(drop)
        })
    }
    /// Takes a fact out; false when no line states it. The Forget is a history row of its own.
    pub fn forget_memory(&self, bot: &str, a: &Audience, fact: &str, now: i64) -> Result<bool> {
        owner(a)?;
        let Some(key) = fact_key(&format!("- {fact}")) else {
            return Err(fault("invalid_argument"));
        };
        self.lifecycle(|t| forget_memory_in(t,bot,key,now))
    }
    /// Newest first, within 90 days and 1,000 rows.
    pub fn memory_history(&self, bot: &str, a: &Audience, now: i64) -> Result<Vec<HistoryRow>> {
        owner(a)?;
        self.lifecycle(|t| {
            memory_schema(t)?;
            Ok(history(t, bot, now)?
                .into_iter()
                .map(|r| HistoryRow {
                    id: r.id,
                    at: r.at,
                    by: r.by,
                    added: r.added.into_iter().map(|l| l.line).collect(),
                    removed: r.removed.into_iter().map(|l| l.line).collect(),
                })
                .collect())
        })
    }
    /// Puts back what history row `id` changed, leaving alone any fact a later change touched or
    /// that is gone; false when nothing was left to undo (Orca `undo`).
    pub fn undo_memory(&self, bot: &str, a: &Audience, id: i64, now: i64) -> Result<bool> {
        owner(a)?;
        self.lifecycle(|t| undo_memory_in(t,bot,id,now))
    }
}

// ---- Look Around (Orca `bot-look-around.ts`, `-schedule.ts`, `-state.ts`) ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Preset {
    Four,
    Two,
    Twice,
    Morning,
}
impl Preset {
    fn word(self) -> &'static str {
        match self {
            Self::Four => "every-4h",
            Self::Two => "every-2h",
            Self::Twice => "twice-daily",
            Self::Morning => "mornings",
        }
    }
    /// A preset a newer client saved reads as the default.
    fn read(word: &str) -> Self {
        [Self::Two, Self::Twice, Self::Morning]
            .into_iter()
            .find(|p| p.word() == word)
            .unwrap_or(Self::Four)
    }
    /// Local hours it looks at, and the hours between its first two looks.
    fn hours(self) -> (&'static [u8], u32) {
        match self {
            Self::Four => (&[8, 12, 16, 20], 4),
            Self::Two => (&[8, 10, 12, 14, 16, 18, 20], 2),
            Self::Twice => (&[8, 13], 5),
            Self::Morning => (&[8], 24),
        }
    }
}
/// One scheduler tick on the host's local clock.
pub struct Tick<'a> {
    pub zone: &'a str,
    /// Local day number, for one catch-up per slot and day.
    pub day: i64,
    /// 1 Monday … 7 Sunday.
    pub weekday: u8,
    pub hour: u8,
    pub minute: u8,
    pub now: i64,
    /// Hours since the bot's first conversation.
    pub armed_hours: u32,
    pub agent: &'a str,
    pub paused: bool,
    /// The session a look claimed now runs in.
    pub session: &'a str,
}
#[derive(Debug, Clone, Copy)]
pub struct LookSetting<'a> {
    pub on: bool,
    pub every: Preset,
    pub weekdays_only: bool,
    /// What to look for, in the owner's words; empty means anything waiting on them.
    pub focus: &'a str,
}
/// `LOOK_AROUND_DEFAULTS`: absent means on, every 4 hours, weekdays only.
const LOOK_DEFAULTS: LookSetting<'static> = LookSetting {
    on: true,
    every: Preset::Four,
    weekdays_only: true,
    focus: "",
};
const FOCUS_MAX: usize = 500;
/// A look started this soon before a slot, such as Look now, stands in for it.
const LOOK_RECENT_MS: i64 = HOUR_MS;
const DISMISSED_FOR_MS: i64 = 30 * DAY_MS;
const OPEN_FOR_MS: i64 = 3 * DAY_MS;
/// `LOOK_RUN_LIMIT_MS`: a look not ended by then no longer counts as running.
pub const LOOK_RUN_LIMIT_MS: i64 = 10 * 60_000;
/// `SUGGESTION_LIMITS`: per look, and the field bounds.
pub const SUGGESTIONS_PER_LOOK: i64 = 5;
pub const SUGGESTIONS_SHOWN: usize = 3;
const TITLE_MAX: usize = 80;
const WHY_MAX: usize = 400;
const ASK_MAX: usize = 2000;
fn look_supported(agent: &str) -> bool {
    matches!(agent, "claude" | "codex")
}
#[derive(Debug, Clone, Copy)]
pub struct Suggestion<'a> {
    pub title: &'a str,
    pub why: &'a str,
    /// The message Start puts in the bot's message box.
    pub ask: &'a str,
    pub link: Option<&'a str>,
}
fn look_schema(t: &Connection) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS look_settings(bot TEXT PRIMARY KEY,on_ INTEGER NOT NULL,
            every TEXT NOT NULL,weekdays INTEGER NOT NULL,focus TEXT NOT NULL,since INTEGER);
        CREATE TABLE IF NOT EXISTS look_runs(bot TEXT,session TEXT,at INTEGER NOT NULL,
            ended INTEGER,error TEXT,PRIMARY KEY(bot,session));
        CREATE TABLE IF NOT EXISTS look_suggestions(id INTEGER PRIMARY KEY,bot TEXT NOT NULL,
            run TEXT NOT NULL,key TEXT NOT NULL,title TEXT NOT NULL,why TEXT NOT NULL,
            ask TEXT NOT NULL,link TEXT,status TEXT NOT NULL,created INTEGER NOT NULL,
            resolved INTEGER);
        CREATE TABLE IF NOT EXISTS look_dismissals(bot TEXT,key TEXT,at INTEGER NOT NULL,
            PRIMARY KEY(bot,key));",
    )
    .map_err(db)
}
fn look_setting(t: &Connection, bot: &str) -> Result<(LookSetting<'static>, Option<i64>)> {
    Ok(t
        .query_row(
            "SELECT on_,every,weekdays,since FROM look_settings WHERE bot=?",
            [bot],
            |r| {
                Ok((
                    LookSetting {
                        on: r.get(0)?,
                        every: Preset::read(&r.get::<_, String>(1)?),
                        weekdays_only: r.get(2)?,
                        focus: "",
                    },
                    r.get(3)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
        .unwrap_or((LOOK_DEFAULTS, None)))
}
/// A look still running: not ended, and within its run bound.
fn running_look(t: &Connection, bot: &str, session: Option<&str>, now: i64) -> Result<bool> {
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM look_runs WHERE bot=?1 AND (?2 IS NULL OR session=?2)
        AND ended IS NULL AND at>?3)",
        params![bot, session, now - LOOK_RUN_LIMIT_MS],
        |r| r.get(0),
    )
    .map_err(db)
}
/// A link naming a credential in its text, its userinfo, or a query or fragment parameter
/// (`linkCarriesCredential`); one that is not a URL counts as carrying one.
fn link_carries_credential(link: &str) -> bool {
    if secret_like(link) {
        return true;
    }
    let Some((_, rest)) = link.trim().split_once("://") else {
        return true;
    };
    let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    if rest[..end].contains('@') {
        return true;
    }
    let (before, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let query = before.split_once('?').map_or("", |q| q.1);
    query
        .split('&')
        .chain(fragment.split('&'))
        .map(|pair| pair.split('=').next().unwrap_or("").to_ascii_lowercase())
        .any(|name| {
            name == "sig"
                || ["token", "secret", "passw", "apikey", "api_key", "api-key", "accesskey",
                    "access_key", "access-key", "signature", "auth", "credential", "session"]
                    .iter()
                    .any(|word| name.contains(word))
        })
}
/// Open suggestions past their age are replaced (`expired`).
fn expire_suggestions(t: &Connection, bot: &str, now: i64) -> Result<()> {
    t.execute(
        "UPDATE look_suggestions SET status='replaced',resolved=?1
        WHERE bot=?2 AND status='open' AND created<?1-?3",
        params![now, bot, OPEN_FOR_MS],
    )
    .map(drop)
    .map_err(db)
}
/// A suggestion's identity: its link, else its title ignoring case and spacing.
fn suggestion_key(title: &str, link: Option<&str>) -> String {
    match link.map(|l| l.trim().trim_end_matches('/').to_lowercase()) {
        Some(link) if !link.is_empty() => format!("link:{link}"),
        _ => format!("title:{}", collapse(&title.to_lowercase())),
    }
}
impl Host {
    /// Only the owner changes it. Turning it on stamps when, so a slot from before is never
    /// caught up.
    pub fn set_look_around(&self, bot: &str, a: &Audience, s: &LookSetting, now: i64) -> Result<()> {
        owner(a)?;
        if s.focus.chars().count() > FOCUS_MAX {
            return Err(fault("invalid_argument"));
        }
        if secret_like(s.focus) {
            return Err(fault("secret"));
        }
        self.lifecycle(|t| set_look_around_in(t,bot,s,now))
    }
    /// The slot due now, claimed once and recorded as a look run in `k.session`; None before
    /// the first interval, already looked, turned off or on since, or stood in for by a look
    /// started within the hour before it (`lookAroundDueAt`).
    pub fn look(&self, bot: &str, k: &Tick) -> Result<Option<u8>> {
        if k.paused || !look_supported(k.agent) || k.hour > 23 || k.minute > 59 {
            return Ok(None);
        }
        self.lifecycle(|t| {
            look_schema(t)?;
            let (setting, since) = look_setting(t, bot)?;
            if !setting.on || (setting.weekdays_only && !(1..=5).contains(&k.weekday)) {
                return Ok(None);
            }
            let (hours, gap) = setting.every.hours();
            let Some(&slot) = hours.iter().rev().find(|&&h| h <= k.hour) else {
                return Ok(None);
            };
            if k.armed_hours < gap + u32::from(k.hour - slot) {
                return Ok(None);
            }
            let slot_at =
                k.now - (i64::from(k.hour - slot) * 60 + i64::from(k.minute)) * 60_000;
            let recent: bool = t
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM look_runs WHERE bot=? AND at>?)",
                    params![bot, slot_at - LOOK_RECENT_MS],
                    |r| r.get(0),
                )
                .map_err(db)?;
            if since.is_some_and(|since| slot_at < since)
                || recent
                || running_look(t, bot, None, k.now)?
            {
                return Ok(None);
            }
            let claimed = t
                .execute(
                    "INSERT INTO looks(bot,zone,day,hour) SELECT ?1,?2,?3,?4 WHERE NOT EXISTS(SELECT 1 FROM looks
                    WHERE bot=?1 AND zone=?2 AND day=?3 AND hour=?4)",
                    params![bot, k.zone, k.day, slot],
                )
                .map_err(db)?
                > 0;
            if claimed {
                // A session already used is refused, which rolls the claim back.
                t.execute(
                    "INSERT INTO look_runs(bot,session,at) VALUES(?,?,?)",
                    params![bot, k.session, k.now],
                )
                .map_err(|_| fault("running"))?;
            }
            Ok(claimed.then_some(slot))
        })
    }
    /// The owner's Look now: a look run of its own, refused for an unsupported agent, while Look
    /// Around is off, for a paused bot, or while a look runs (`lookNow`).
    pub fn look_now(&self, bot: &str, session: &str, agent: &str, paused: bool, now: i64) -> Result<()> {
        if !look_supported(agent) {
            return Err(fault("unsupported"));
        }
        self.lifecycle(|t| {
            look_schema(t)?;
            if !look_setting(t, bot)?.0.on {
                return Err(fault("off"));
            }
            if paused {
                return Err(fault("paused"));
            }
            if running_look(t, bot, None, now)? {
                return Err(fault("running"));
            }
            t.execute(
                "INSERT INTO look_runs(bot,session,at) VALUES(?,?,?)",
                params![bot, session, now],
            )
            .map(drop)
            .map_err(|_| fault("running"))
        })
    }
    /// A look ended: what earlier looks left open is replaced by what this one suggested. A look
    /// that failed (`error`) only adds (`endRun`).
    pub fn end_look(&self, bot: &str, session: &str, now: i64, error: Option<&str>) -> Result<()> {
        self.lifecycle(|t| end_look_in(t,bot,session, now, error))
    }
    /// One next step from a running look. Refused: not a running look, repeated in this look,
    /// five already, dismissed within 30 days, or secret-looking (`suggest`).
    pub fn suggest(&self, bot: &str, session: &str, s: &Suggestion, now: i64) -> Result<i64> {
        self.lifecycle(|t| suggest_in(t,bot,session, s, now))
    }
    /// Start (true) or Dismiss moves an open suggestion out of open exactly once.
    pub fn resolve_suggestion(&self, bot: &str, a: &Audience, id: i64, start: bool, now: i64) -> Result<()> {
        owner(a)?;
        self.lifecycle(|t| resolve_suggestion_in(t,bot,id, start,now))
    }
    /// Up next: the open suggestions, oldest first, as (id, title). Show the first
    /// `SUGGESTIONS_SHOWN` before "Show N more".
    pub fn suggestions(&self, bot: &str, a: &Audience, now: i64) -> Result<Vec<(i64, String)>> {
        owner(a)?;
        self.lifecycle(|t| {
            look_schema(t)?;
            let mut q = t
                .prepare(
                    "SELECT id,title FROM look_suggestions WHERE bot=? AND status='open'
                    AND created>=? ORDER BY created,id",
                )
                .map_err(db)?;
            q.query_map(params![bot, now - OPEN_FOR_MS], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })
    }
}

// ---- Tidy (Orca `bot-tidy-up.ts`, `bot-memory-tidy-up*.ts`) ----

/// One scheduled tidy check on the host's clock. `slot` is tonight's start (03:00 local by
/// default); `since` is when Tidy was last turned on, else when the bot was made.
pub struct Tidy<'a> {
    pub slot: i64,
    pub now: i64,
    pub weekly: bool,
    pub busy: bool,
    pub paused: bool,
    pub since: i64,
    /// The session a claimed tidy runs in.
    pub session: &'a str,
}
/// `TIDY_UP_WINDOW_MS` and `TIDY_UP_START_SPREAD_MS`.
const TIDY_WINDOW_MS: i64 = 5 * HOUR_MS;
const TIDY_SPREAD_MS: i64 = HOUR_MS;
/// `TIDY_UP_APPLY_LIMIT_MS`: a run not applied by then ends; its late write is fenced.
pub const TIDY_APPLY_LIMIT_MS: i64 = 60_000;
/// `LOOK_FAILURES_TO_TURN_OFF`.
const TIDY_FAILURES_TO_TURN_OFF: i64 = 10;
fn tidy_schema(t: &Connection) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS tidies(bot TEXT,slot INTEGER);
        CREATE TABLE IF NOT EXISTS tidy_settings(bot TEXT PRIMARY KEY,on_ INTEGER NOT NULL,
            since INTEGER);
        CREATE TABLE IF NOT EXISTS tidy_runs(bot TEXT,session TEXT,started INTEGER NOT NULL,
            ended INTEGER,error TEXT,held INTEGER NOT NULL DEFAULT 1,PRIMARY KEY(bot,session));",
    )
    .map_err(db)
}
fn tidy_setting(t: &Connection, bot: &str) -> Result<(bool, i64)> {
    Ok(t
        .query_row(
            "SELECT on_,coalesce(since,0) FROM tidy_settings WHERE bot=?",
            [bot],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db)?
        .unwrap_or((true, 0)))
}
/// A run still holds its bot until it settles, also after its bound ended it.
fn tidy_held(t: &Connection, bot: &str) -> Result<bool> {
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM tidy_runs WHERE bot=? AND held=1)",
        [bot],
        |r| r.get(0),
    )
    .map_err(db)
}
fn begin_tidy(t: &Connection, bot: &str, session: &str, now: i64) -> Result<()> {
    t.execute(
        "INSERT INTO tidy_runs(bot,session,started) VALUES(?,?,?)",
        params![bot, session, now],
    )
    .map(drop)
    .map_err(|_| fault("running"))
}
impl Host {
    /// The bot's scheduled tidy is due and claimed for `k.session`: on, not paused or busy, not
    /// running, within tonight's window after its own start, once a night or once a week
    /// (`tidyUpDue`).
    pub fn tidy(&self, bot: &str, k: &Tidy) -> Result<bool> {
        self.lifecycle(|t| {
            tidy_schema(t)?;
            let (on, turned_on) = tidy_setting(t, bot)?;
            use sha2::{Digest, Sha256};
            let hash = Sha256::digest(bot.as_bytes());
            let offset =
                i64::from(u32::from_be_bytes([hash[0], hash[1], hash[2], hash[3]])) % TIDY_SPREAD_MS;
            let elapsed = k.now.saturating_sub(k.slot);
            let since = k.since.max(turned_on);
            if !on
                || k.busy
                || k.paused
                || tidy_held(t, bot)?
                || elapsed < offset
                || (elapsed >= TIDY_WINDOW_MS && since > k.slot)
            {
                return Ok(false);
            }
            let threshold = if k.weekly {
                k.slot.saturating_sub(6 * DAY_MS)
            } else {
                k.slot
            };
            let claimed = t
                .execute(
                    "INSERT INTO tidies(bot,slot) SELECT ?1,?2 WHERE NOT EXISTS(SELECT 1 FROM tidies
                    WHERE bot=?1 AND slot>=?3)",
                    params![bot, k.slot, threshold],
                )
                .map_err(db)?
                > 0;
            if claimed {
                begin_tidy(t, bot, k.session, k.now)?;
            }
            Ok(claimed)
        })
    }
    /// The owner's Tidy now, refused for an agent outside the registry, a paused bot, a tidy
    /// still running, or a busy bot (`tidyNowRefusal`).
    pub fn tidy_now(
        &self,
        bot: &str,
        agent: &str,
        paused: bool,
        busy: bool,
        session: &str,
        now: i64,
    ) -> Result<()> {
        if !crate::session_adapter::known_choice(agent) {
            return Err(fault("unsupported"));
        }
        if paused {
            return Err(fault("paused"));
        }
        self.lifecycle(|t| {
            tidy_schema(t)?;
            if tidy_held(t, bot)? {
                return Err(fault("running"));
            }
            if busy {
                return Err(fault("busy"));
            }
            begin_tidy(t, bot, session, now)
        })
    }
    /// A run ended without applying, failed with `error` or found nothing. True when this
    /// failure made ten in a row since Tidy was last turned on, which turns it off.
    pub fn end_tidy(&self, bot: &str, session: &str, now: i64, error: Option<&str>) -> Result<bool> {
        self.lifecycle(|t| {
            tidy_schema(t)?;
            // Only a run not ended yet takes this end; a run that applied stays a success.
            t.execute(
                "UPDATE tidy_runs SET ended=?,error=? WHERE bot=? AND session=? AND ended IS NULL",
                params![now, error, bot, session],
            )
            .map_err(db)?;
            let failed: Option<bool> = t
                .query_row(
                    "UPDATE tidy_runs SET held=0 WHERE bot=? AND session=? RETURNING error IS NOT NULL",
                    [bot, session],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            let (on, since) = tidy_setting(t, bot)?;
            if failed != Some(true) || !on {
                return Ok(false);
            }
            let streak: i64 = t
                .query_row(
                    "SELECT count(*) FROM tidy_runs WHERE bot=?1 AND started>=?2
                    AND ended IS NOT NULL AND error IS NOT NULL AND started>coalesce(
                    (SELECT max(started) FROM tidy_runs WHERE bot=?1 AND ended IS NOT NULL
                    AND error IS NULL),?2-1)",
                    params![bot, since],
                    |r| r.get(0),
                )
                .map_err(db)?;
            if streak < TIDY_FAILURES_TO_TURN_OFF {
                return Ok(false);
            }
            t.execute(
                "INSERT INTO tidy_settings(bot,on_,since) VALUES(?,0,?) ON CONFLICT(bot) DO UPDATE SET on_=0",
                params![bot, since],
            )
            .map_err(db)?;
            Ok(true)
        })
    }
    pub fn tidy_on(&self, bot: &str) -> Result<bool> {
        self.lifecycle(|t| {
            tidy_schema(t)?;
            tidy_setting(t, bot).map(|s| s.0)
        })
    }
    /// Only the owner turns Tidy on or off; turning it on stamps when, so only nights and
    /// failures from then on count.
    pub fn set_tidy(&self, bot: &str, a: &Audience, on: bool, now: i64) -> Result<()> {
        owner(a)?;
        self.lifecycle(|t| set_tidy_in(t,bot,on,now))
    }
    /// Ends every run past its apply bound as failed. Each still holds its bot until
    /// `release_tidy`, and its late write is fenced.
    pub fn expire_tidy(&self, now: i64) -> Result<()> {
        self.lifecycle(|t| {
            tidy_schema(t)?;
            t.execute(
                "UPDATE tidy_runs SET ended=?1,error='tidy-up apply timed out'
                WHERE ended IS NULL AND started<?1-?2",
                params![now, TIDY_APPLY_LIMIT_MS],
            )
            .map(drop)
            .map_err(db)
        })
    }
    /// The run's late callback settled: its bot may start again.
    pub fn release_tidy(&self, bot: &str, session: &str) -> Result<()> {
        self.lifecycle(|t| {
            tidy_schema(t)?;
            // Released before it ended, the run failed.
            t.execute(
                "UPDATE tidy_runs SET held=0,
                error=CASE WHEN ended IS NULL THEN 'tidy-up released before it ended' ELSE error END,
                ended=coalesce(ended,started) WHERE bot=? AND session=?",
                [bot, session],
            )
            .map(drop)
            .map_err(db)
        })
    }
    /// The run's tidied memory, written only while the run is live: an ended or timed-out run's
    /// late write is `fenced`. Recorded in history as Tidy's.
    pub fn apply_tidy(&self, bot: &str, session: &str, rev: i64, text: &str, now: i64) -> Result<()> {
        self.lifecycle(|t| apply_tidy_in(t,bot,session, rev, text, now))
    }
}

impl Host {
    /// What Look Around looks for, in the owner's words; empty means anything waiting on them.
    pub fn look_focus(&self, bot: &str, a: &Audience) -> Result<String> {
        owner(a)?;
        self.lifecycle(|t| {
            look_schema(t)?;
            t.query_row("SELECT focus FROM look_settings WHERE bot=?", [bot], |r| r.get(0))
                .optional()
                .map(Option::unwrap_or_default)
                .map_err(db)
        })
    }
    /// At host start, before any look or tidy: the runs recorded without an end were cut off by
    /// the restart. They end as unfinished and hold no bot; their late writes stay fenced
    /// (Orca `closeAbandoned`).
    pub fn abandon_runs(&self, now: i64) -> Result<()> {
        // Startup must leave profiles that never used these features untouched.
        let mut connection = self.connection()?;
        let t = connection.transaction().map_err(db)?;
        let exists = |name: &str| t.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
            [name], |r| r.get::<_, bool>(0),
        ).map_err(db);
        if exists("look_runs")? {
            t.execute(
                "UPDATE look_runs SET ended=?,error='unfinished' WHERE ended IS NULL",
                [now],
            )
            .map_err(db)?;
        }
        if exists("tidy_runs")? {
            t.execute(
                "UPDATE tidy_runs SET ended=coalesce(ended,?1),
                error=CASE WHEN ended IS NULL THEN 'unfinished' ELSE error END,held=0
                WHERE ended IS NULL OR held=1",
                [now],
            )
            .map_err(db)?;
        }
        t.commit().map_err(db)
    }
}

#[cfg(test)]
mod lines {
    use super::*;

    #[test]
    fn fact_keys_ignore_bullets_dates_sources_and_fences() {
        let text = "# Memory\n\nOne line per fact, newest first. Longer notes go in memory/<topic>.md.\n- 2026-11-01 deploys  at noon · from: Slack\n* plain fact\n```\n- inside\n```\n---\n| a |\n";
        let (lines, _) = split(text);
        let keys: Vec<_> = line_keys(&lines).into_iter().flatten().collect();
        assert_eq!(keys, ["deploys at noon", "plain fact"]);
        assert_eq!(fact_key("- 2026-11-01: x").as_deref(), Some("x"));
        assert_eq!(fact_key("####### seven").as_deref(), Some("####### seven"));
    }

    #[test]
    fn put_back_never_lands_inside_a_fence() {
        let mut lines: Vec<String> = ["- a", "```", "- code", "```"]
            .map(String::from)
            .into();
        put_back(&mut lines, "- b", Some("- code"));
        assert_eq!(lines, ["- a", "```", "- code", "```", "- b"]);
        let mut open: Vec<String> = ["- a", "```", "- code"].map(String::from).into();
        put_back(&mut open, "- b", Some("- missing"));
        assert_eq!(open, ["- a", "- b", "```", "- code"]);
    }
}

fn forget_memory_in(t: &Connection, bot: &str, key: String, now: i64) -> Result<bool> {
    memory_schema(t)?;
    let (rev, text) = current(t, bot)?;
    let (lines, eol) = split(&text);
    let keys = line_keys(&lines);
    let next: Vec<String> = lines
        .into_iter()
        .zip(keys)
        .filter(|(_, k)| k.as_deref() != Some(key.as_str()))
        .map(|(line, _)| line)
        .collect();
    let next = next.join(eol);
    if next == text {
        return Ok(false);
    }
    record(t, bot, rev, "owner", &next, now)
}

fn undo_memory_in(t: &Connection, bot: &str, id: i64, now: i64) -> Result<bool> {
    memory_schema(t)?;
    let rows = history(t, bot, now)?;
    let Some(index) = rows.iter().position(|r| r.id == id) else {
        return Err(fault("not_found"));
    };
    let row = &rows[index];
    let later: std::collections::HashSet<Option<String>> = rows[..index]
        .iter()
        .flat_map(|r| r.added.iter().chain(&r.removed))
        .map(|l| fact_key(&l.line))
        .collect();
    let (rev, text) = current(t, bot)?;
    let (lines, _) = split(&text);
    let present: std::collections::HashSet<String> =
        line_keys(&lines).into_iter().flatten().collect();
    let live: Vec<Line> = row
        .added
        .iter()
        .filter(|l| {
            let key = fact_key(&l.line);
            key.as_ref().is_some_and(|k| present.contains(k)) && !later.contains(&key)
        })
        .cloned()
        .collect();
    // An edit whose new words were changed since or are gone was superseded: the old
    // words stay out.
    let superseded = live.len() < row.added.len();
    let undo = Change {
        added: if superseded {
            vec![]
        } else {
            row.removed
                .iter()
                .filter(|l| !later.contains(&fact_key(&l.line)))
                .cloned()
                .collect()
        },
        removed: live,
    };
    if undo.is_empty() {
        return Ok(false);
    }
    record(t, bot, rev, &format!("undo:{id}"), &apply(&text, &undo), now)
}

fn resolve_suggestion_in(t: &Connection, bot: &str, id: i64, start: bool, now: i64) -> Result<()> {
    look_schema(t)?;
    let found: Option<(String, String, i64)> = t
        .query_row(
            "SELECT status,key,created FROM look_suggestions WHERE id=? AND bot=?",
            params![id, bot],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db)?;
    let Some((status, key, created)) = found else {
        return Err(fault("not_found"));
    };
    match status.as_str() {
        "open" if now - created <= OPEN_FOR_MS => {}
        "started" => return Err(fault("already_started")),
        "dismissed" => return Err(fault("already_dismissed")),
        _ => return Err(fault("no_longer_listed")),
    }
    let to = if start { "started" } else { "dismissed" };
    t.execute(
        "UPDATE look_suggestions SET status=?,resolved=? WHERE id=?",
        params![to, now, id],
    )
    .map_err(db)?;
    if !start {
        t.execute(
            "INSERT OR REPLACE INTO look_dismissals(bot,key,at) VALUES(?,?,?)",
            params![bot, key, now],
        )
        .map_err(db)?;
    }
    Ok(())
}

fn set_look_around_in(t: &Connection, bot: &str, s: &LookSetting, now: i64) -> Result<()> {
    look_schema(t)?;
    let (prior, since) = look_setting(t, bot)?;
    let since = if s.on && !prior.on { Some(now) } else { since };
    t.execute(
        "INSERT OR REPLACE INTO look_settings(bot,on_,every,weekdays,focus,since)
        VALUES(?,?,?,?,?,?)",
        params![bot, s.on, s.every.word(), s.weekdays_only, s.focus, since],
    )
    .map(drop)
    .map_err(db)
}

fn set_tidy_in(t: &Connection, bot: &str, on: bool, now: i64) -> Result<()> {
    tidy_schema(t)?;
    let (was, since) = tidy_setting(t, bot)?;
    let since = if on && !was { now } else { since };
    t.execute(
        "INSERT OR REPLACE INTO tidy_settings(bot,on_,since) VALUES(?,?,?)",
        params![bot, on, since],
    )
    .map(drop)
    .map_err(db)
}

pub(crate) mod panel;

fn end_look_in(t: &Connection, bot: &str, session: &str, now:i64, error: Option<&str>) -> Result<()> {

    look_schema(t)?;
    // An end after the run's bound is a time-out: Orca stops a look there as failed.
    let error = match t
        .query_row(
            "SELECT at FROM look_runs WHERE bot=? AND session=? AND ended IS NULL",
            [bot, session],
            |r| r.get::<_, i64>(0),
        )
        .optional()
        .map_err(db)?
    {
        None => return Ok(()),
        Some(at) if error.is_none() && at <= now - LOOK_RUN_LIMIT_MS => {
            Some("look timed out")
        }
        Some(_) => error,
    };
    t.execute(
        "UPDATE look_runs SET ended=?,error=? WHERE bot=? AND session=?",
        params![now, error, bot, session],
    )
    .map_err(db)?;
    if error.is_none() {
        t.execute(
            "UPDATE look_suggestions SET status='replaced',resolved=?
            WHERE bot=? AND status='open' AND run!=?",
            params![now, bot, session],
        )
        .map_err(db)?;
    }
    Ok(())
}

fn suggest_in(t: &Connection, bot: &str, session: &str, s: &Suggestion, now:i64) -> Result<i64> {
        if s.title.trim().is_empty()
            || s.ask.trim().is_empty()
            || s.title.chars().count() > TITLE_MAX
            || s.why.chars().count() > WHY_MAX
            || s.ask.chars().count() > ASK_MAX
        {
            return Err(fault("invalid_argument"));
        }
        let key = suggestion_key(s.title, s.link);

    look_schema(t)?;
    if !running_look(t, bot, Some(session), now)? {
        return Err(fault("not_a_look"));
    }
    expire_suggestions(t, bot, now)?;
    let (repeated, count): (bool, i64) = t
        .query_row(
            "SELECT coalesce(max(key=?3),0),count(*) FROM look_suggestions
            WHERE bot=?1 AND run=?2",
            params![bot, session, key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(db)?;
    if repeated {
        return Err(fault("repeated"));
    }
    if count >= SUGGESTIONS_PER_LOOK {
        return Err(fault("full"));
    }
    let dismissed: bool = t
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM look_dismissals WHERE bot=? AND key=? AND at>=?)",
            params![bot, key, now - DISMISSED_FOR_MS],
            |r| r.get(0),
        )
        .map_err(db)?;
    if dismissed {
        return Err(fault("dismissed"));
    }
    if secret_like(&format!("{}\n{}\n{}", s.title, s.why, s.ask))
        || s.link.is_some_and(link_carries_credential)
    {
        return Err(fault("secret"));
    }
    // Suggested again: it keeps its id and age.
    let earlier: Option<i64> = t
        .query_row(
            "SELECT id FROM look_suggestions WHERE bot=? AND key=? AND status='open'",
            [bot, &key],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?;
    match earlier {
        Some(id) => t
            .execute(
                "UPDATE look_suggestions SET run=?,title=?,why=?,ask=?,link=? WHERE id=?",
                params![session, s.title, s.why, s.ask, s.link, id],
            )
            .map(|_| id)
            .map_err(db),
        None => t
            .query_row(
                "INSERT INTO look_suggestions(bot,run,key,title,why,ask,link,status,created)
                VALUES(?,?,?,?,?,?,?,'open',?) RETURNING id",
                params![bot, session, key, s.title, s.why, s.ask, s.link, now],
                |r| r.get(0),
            )
            .map_err(db),
    }
}

fn apply_tidy_in(t: &Connection, bot: &str, session:&str, rev:i64, text:&str, now:i64) -> Result<()> {

    tidy_schema(t)?;
    memory_schema(t)?;
    if t.execute(
        "UPDATE tidy_runs SET ended=?1,held=0
        WHERE bot=?2 AND session=?3 AND ended IS NULL AND started>?1-?4",
        params![now, bot, session, TIDY_APPLY_LIMIT_MS],
    )
    .map_err(db)?
        == 0
    {
        return Err(fault("fenced"));
    }
    record(t, bot, rev, "tidy", text, now).map(drop)
}

pub(crate) mod manual;
pub mod background;
