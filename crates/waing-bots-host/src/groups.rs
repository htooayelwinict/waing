//! Local room operations and shared lifecycle transactions.
//! Audience is supplied by the trusted host adapter, never parsed from a post.

pub(crate) mod drafts;
mod mail;
mod threads;
pub use drafts::quoted_reply_draft;
pub use mail::RoomMail;
pub use threads::{GroupThread, ThreadCard, ThreadMember, ThreadState};
pub(crate) use threads::title as thread_title;

use crate::{Host, Result, fault, turns::Audience};
use rusqlite::{Connection, Transaction, params};
use sha2::{Digest, Sha256};
pub(crate) fn db(_: rusqlite::Error) -> waing_bots_wire::Fault {
    fault("storage_error")
}
pub(crate) fn principal(a: &Audience) -> Result<&str> {
    match a {
        Audience::Owner => Ok(""),
        Audience::Teammate(s) if !s.is_empty() => Ok(s),
        _ => Err(fault("denied")),
    }
}

pub(crate) fn owner(a: &Audience) -> Result<()> {
    if *a != Audience::Owner {
        return Err(fault("denied"));
    }
    Ok(())
}
fn sharing_on(t: &Connection) -> Result<()> {
    if !t
        .query_row(
            "SELECT EXISTS(SELECT 1
                FROM sharing
                WHERE enabled=1
                AND signed_in=1)",
            [],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db)?
    {
        return Err(fault("denied"));
    }
    Ok(())
}
pub(crate) fn access(t: &Connection, room: &str, actor: &str) -> Result<i64> {
    if !actor.is_empty() {
        sharing_on(t)?;
    }
    t.query_row(
        "SELECT CASE WHEN ?1='' THEN 0 ELSE m.epoch END
                FROM rooms r
                LEFT JOIN members m ON m.room=r.id
                AND m.actor=?1
                WHERE r.id=?2
                AND (?1='' OR m.active=1)",
        [actor, room],
        |r| r.get(0),
    )
    .map_err(|error| match error {
        rusqlite::Error::QueryReturnedNoRows => fault("denied"),
        other => db(other),
    })
}

/// Absence and revocation are normal denials. A failed read must leave the
/// delivery available to retry. The owner sentinel cannot be a member grant.
pub(crate) fn member_grant(t: &Connection, room: &str, actor: &str) -> Result<Option<i64>> {
    if actor.is_empty() { return Ok(None); }
    match access(t, room, actor) {
        Ok(epoch) if epoch > 0 => Ok(Some(epoch)),
        Ok(_) => Err(fault("storage_error")),
        Err(e) if e.code == "denied" => Ok(None),
        Err(e) => Err(e),
    }
}
fn check_room(t: &Connection, room: &str, a: &Audience, rev: i64) -> Result<()> {
    access(t, room, principal(a)?)?;
    let current: i64 = t
        .query_row("SELECT rev FROM rooms WHERE id=?", [room], |r| r.get(0))
        .map_err(db)?;
    if rev != current {
        return Err(fault("room_changed"));
    }
    Ok(())
}
// Use the same owner-visible rooms for mail and sidebar operations. A matching room
// id alone cannot confer access to a teammate's chat or a background session.
const OWNER_ROOMS: &str = "WITH owned AS (
    SELECT r.id, r.rowid AS created, c.id AS chat FROM rooms r LEFT JOIN bot_chats c ON c.id=r.id
    WHERE r.bot=?1 AND (c.id IS NULL OR (c.bot=?1 AND c.viewer='owner'
        AND c.visible AND NOT c.retired AND NOT c.background))
)";

fn prepare_owner_rooms(t: &Connection, bot: &str) -> Result<()> {
    // Removing a bot drops its chats. Its rooms must not reappear as unlinked rooms.
    if t.query_row(
        "SELECT EXISTS(SELECT 1 FROM removed_bots WHERE id=?)",
        [bot],
        |r| r.get::<_, bool>(0),
    )
    .map_err(db)?
    {
        return Err(fault("bot_missing"));
    }
    crate::chats::owner_home(t, bot).map(drop)
}

fn sidebar_scope(t: &Connection, bot: &str, a: &Audience) -> Result<()> {
    owner(a)?;
    crate::store::require_switch(t)?;
    prepare_owner_rooms(t, bot)?;
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS room_sidebar(
        room TEXT PRIMARY KEY, position INTEGER NOT NULL);",
    )
    .map_err(db)
}

impl Host {
    // Serialize on the existing host connection. DDL is additive and leaves the
    // roster schema version, journal and recovery checkpoints alone.
    pub(crate) fn lifecycle<T>(&self, f: impl FnOnce(&Transaction) -> Result<T>) -> Result<T> {
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(db)?;
        tx.execute_batch("
            CREATE TABLE IF NOT EXISTS remote_asks(room TEXT,seq INTEGER,target TEXT,
                stopped INTEGER DEFAULT 0,reply TEXT,PRIMARY KEY(room,seq,target));
            CREATE TABLE IF NOT EXISTS remote_requests(
                room TEXT NOT NULL,seq INTEGER NOT NULL,target TEXT NOT NULL,
                environment TEXT NOT NULL,request TEXT NOT NULL,
                notice INTEGER NOT NULL DEFAULT 0,truncated INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY(room,seq,target), UNIQUE(room,environment,request));
            CREATE TABLE IF NOT EXISTS sharing(id INTEGER PRIMARY KEY,signed_in INTEGER,
                enabled INTEGER);
            CREATE TABLE IF NOT EXISTS seen(item TEXT,actor TEXT,rev INTEGER,PRIMARY KEY(item,
                actor));
            CREATE TABLE IF NOT EXISTS item_events(item TEXT,rev INTEGER,body TEXT,wake INTEGER,
                PRIMARY KEY(item,rev));
            CREATE TABLE IF NOT EXISTS cards(id TEXT PRIMARY KEY,room TEXT,body TEXT,
                spent INTEGER DEFAULT 0);
            CREATE TABLE IF NOT EXISTS lineage(room TEXT,old TEXT UNIQUE,
                next TEXT UNIQUE);
            CREATE TABLE IF NOT EXISTS rooms(id TEXT PRIMARY KEY,bot TEXT,rev INTEGER DEFAULT 0,
                seq INTEGER DEFAULT 0,cutoff INTEGER DEFAULT 0);
            CREATE TABLE IF NOT EXISTS members(room TEXT,actor TEXT,active INTEGER,epoch INTEGER,
                PRIMARY KEY(room,actor));
            CREATE TABLE IF NOT EXISTS posts(room TEXT,seq INTEGER,actor TEXT,body TEXT,
                withdrawn INTEGER DEFAULT 0,PRIMARY KEY(room,seq));
            CREATE TABLE IF NOT EXISTS proposals(digest BLOB PRIMARY KEY,body BLOB,
                paused INTEGER);
            CREATE TABLE IF NOT EXISTS prompts(id TEXT PRIMARY KEY,room TEXT,session TEXT,
                generation INTEGER,policy INTEGER,args TEXT,expires INTEGER,actor TEXT,epoch INTEGER,
                used INTEGER DEFAULT 0,retired INTEGER DEFAULT 0);
            CREATE TABLE IF NOT EXISTS work_items(id TEXT PRIMARY KEY,room TEXT,title TEXT,
                priority INTEGER,status INTEGER DEFAULT 0,rev INTEGER DEFAULT 0,body TEXT DEFAULT '',
                human INTEGER DEFAULT 0,snooze INTEGER,timer TEXT);
            CREATE TABLE IF NOT EXISTS work(id INTEGER PRIMARY KEY,item TEXT,workspace TEXT,
                gen INTEGER,report TEXT);
            CREATE TABLE IF NOT EXISTS notes(bot TEXT,rev INTEGER,body TEXT,PRIMARY KEY(bot,
                rev));
            CREATE TABLE IF NOT EXISTS looks(bot TEXT,zone TEXT,day INTEGER,
                hour INTEGER);
            CREATE TABLE IF NOT EXISTS timers(id TEXT PRIMARY KEY,room TEXT,due INTEGER,
                fired INTEGER DEFAULT 0);
            CREATE TABLE IF NOT EXISTS histories(id INTEGER PRIMARY KEY,rule TEXT,subject TEXT,
                latest INTEGER,canceled INTEGER DEFAULT 0,room TEXT,seq INTEGER);
            CREATE TABLE IF NOT EXISTS events(run INTEGER,rule TEXT,key TEXT,subject TEXT,at INTEGER,
                PRIMARY KEY(rule,key));").map_err(db)?;
        let result = f(&tx)?;
        tx.commit().map_err(db)?;
        Ok(result)
    }
    pub fn create_room(&self, id: &str, bot: &str) -> Result<()> {
        self.lifecycle(|t| {
            t.execute("INSERT INTO rooms(id,bot) VALUES(?,?)", [id, bot])
                .map(drop)
                .map_err(db)
        })
    }
    /// Save a drag without advancing the room revision or the message sequence.
    pub fn set_room_sidebar_order(
        &self,
        bot: &str,
        room: &str,
        a: &Audience,
        position: i64,
    ) -> Result<()> {
        self.lifecycle(|t| {
            sidebar_scope(t, bot, a)?;
            if !(0..=9_007_199_254_740_991).contains(&position) {
                return Err(fault("invalid_argument"));
            }
            let changed = t
                .execute(
                    &format!(
                        "{OWNER_ROOMS}
                INSERT INTO room_sidebar(room,position) SELECT id,?3 FROM owned WHERE id=?2
                ON CONFLICT(room) DO UPDATE SET position=excluded.position"
                    ),
                    params![bot, room, position],
                )
                .map_err(db)?;
            if changed != 1 {
                return Err(fault("denied"));
            }
            Ok(())
        })
    }

    /// Manual order for the sidebar view. SQLite sorts unset positions first.
    /// The room insertion order breaks ties, newest first, independent of activity.
    pub fn room_sidebar(&self, bot: &str, a: &Audience) -> Result<Vec<(String, Option<i64>)>> {
        self.lifecycle(|t| {
            sidebar_scope(t, bot, a)?;
            let mut stmt = t
                .prepare(&format!(
                    "{OWNER_ROOMS}
                SELECT o.id,s.position FROM owned o LEFT JOIN room_sidebar s ON s.room=o.id
                ORDER BY s.position ASC,o.created DESC"
                ))
                .map_err(db)?;
            stmt.query_map([bot], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })
    }

    #[cfg(test)]
    pub(crate) fn test_room_revision(&self, room: &str) -> i64 {
        self.lifecycle(|t| {
            t.query_row("SELECT rev FROM rooms WHERE id=?", [room], |row| row.get(0))
                .map_err(db)
        }).unwrap()
    }

    pub fn membership(
        &self,
        room: &str,
        a: &Audience,
        member: &str,
        active: bool,
        rev: i64,
    ) -> Result<()> {
        self.lifecycle(|t| {
            owner(a)?;
            sharing_on(t)?;
            check_room(t, room, a, rev)?;
            t.execute("UPDATE rooms SET rev=rev+1 WHERE id=?", [room])
                .map_err(db)?;
            if !active {
                t.execute(
                    "UPDATE posts
                SET withdrawn=1
                WHERE room=?
                AND actor=?
                AND seq>(SELECT cutoff
                FROM rooms
                WHERE id=?1)",
                    [room, member],
                )
                .map_err(db)?;
            }
            t.execute(
                "INSERT INTO members VALUES(?,?,?,1)
                ON CONFLICT(room,actor) DO UPDATE
                SET active=excluded.active,epoch=epoch+1",
                params![room, member, active],
            )
            .map(drop)
            .map_err(db)
        })
    }
    /// Returns the new room sequence, independent of the room revision.
    pub fn post(&self, room: &str, a: &Audience, text: &str, rev: i64) -> Result<i64> {
        self.lifecycle(|t| {
            check_room(t, room, a, rev)?;
            append(t, room, a, text)
        })
    }
    pub fn stop(&self, room: &str, a: &Audience, rev: i64) -> Result<i64> {
        self.stop_members(room, a, rev, None)
    }
    pub fn stop_target(&self, room: &str, a: &Audience, rev: i64, target: &str) -> Result<i64> {
        self.stop_members(room, a, rev, Some(target))
    }
    fn stop_members(
        &self,
        room: &str,
        a: &Audience,
        rev: i64,
        target: Option<&str>,
    ) -> Result<i64> {
        self.lifecycle(|t| {
            check_room(t, room, a, rev)?;
            stop_remote(t, room, target)?;
            // Each room has one local Bot. Stopping a peer must leave the
            // local queue, approvals and scheduled wakes alone.
            let local: bool = t
                .query_row(
                    "SELECT ?1 IS NULL OR bot=?1 FROM rooms WHERE id=?2",
                    params![target, room],
                    |row| row.get(0),
                )
                .map_err(db)?;
            if local {
                retire_prompts(t, room)?;
                // Consume the outstanding timers without delivering a wake.
                // Keep their IDs so a late event cannot wake a replacement.
                t.execute("UPDATE timers SET fired=1 WHERE room=? AND fired=0", [room])
                    .map_err(db)?;
            }
            t.query_row(
                "UPDATE rooms SET rev=rev+1,cutoff=CASE WHEN ?1 THEN seq ELSE cutoff END
                WHERE id=?2 RETURNING seq",
                params![local, room],
                |r| r.get(0),
            )
            .map_err(db)
        })
    }
    pub fn pending(&self, room: &str, a: &Audience) -> Result<Vec<(i64, String)>> {
        self.lifecycle(|t| {
            access(t, room, principal(a)?)?;
            let mut q = t
                .prepare(
                    "SELECT seq,body
                FROM posts
                WHERE room=?1
                AND withdrawn=0
                AND seq>(SELECT cutoff
                FROM rooms
                WHERE id=?1)
                ORDER BY seq LIMIT 100",
                )
                .map_err(db)?;
            q.query_map([room], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })
    }
    pub fn steer(&self, room: &str, a: &Audience, seq: i64, text: &str) -> Result<bool> {
        self.lifecycle(|t| {
            access(t, room, principal(a)?)?;
            let changed = t
                .execute(
                    "UPDATE posts
                SET body=body||char(10)||?
                WHERE room=?
                AND seq=?
                AND actor=?
                AND withdrawn=0
                AND seq>(SELECT cutoff
                FROM rooms
                WHERE id=?2)",
                    params![text, room, seq, principal(a)?],
                )
                .map_err(db)?;
            if changed == 0 {
                append(t, room, a, text)?;
            }
            Ok(changed > 0)
        })
    }
    pub fn accept(&self, a: &Audience, p: &Preview, body: &[u8]) -> Result<bool> {
        owner(a)?;
        if preview("SOUL.md", body)?.0 != p.0 {
            return Err(fault("proposal_changed"));
        }
        self.lifecycle(|t| {
            t.execute(
                "INSERT OR IGNORE INTO proposals VALUES(?,?,1)",
                params![p.0, body],
            )
            .map(|n| n > 0)
            .map_err(db)
        })
    }
}
pub(crate) fn append(t: &Connection, room: &str, a: &Audience, text: &str) -> Result<i64> {
    let seq: i64 = t
        .query_row(
            "UPDATE rooms SET rev=rev+1,seq=seq+1 WHERE id=? RETURNING seq",
            [room],
            |r| r.get(0),
        )
        .map_err(db)?;
    t.execute(
        "INSERT INTO posts(room,seq,actor,body) VALUES(?,?,?,?)",
        params![room, seq, principal(a)?, text],
    )
    .map_err(db)?;
    Ok(seq)
}
#[derive(Debug)]
pub struct Preview([u8; 32]);
pub fn preview(path: &str, body: &[u8]) -> Result<Preview> {
    if path != "SOUL.md"
        || body.is_empty()
        || body.len() > 8000
        || std::str::from_utf8(body).map_or(true, secret_like)
    {
        return Err(fault("invalid_package"));
    }
    Ok(Preview(Sha256::digest(body).into()))
}
impl Host {
    pub fn continue_room(
        &self,
        room: &str,
        a: &Audience,
        rev: i64,
        old: &str,
        next: &str,
    ) -> Result<()> {
        owner(a)?;
        self.lifecycle(|t| {
            check_room(t, room, a, rev)?;

            if old == next
                || next.is_empty()
                || t.query_row(
                    "SELECT EXISTS(SELECT 1
                FROM lineage
                WHERE old=?1 OR old=?2 OR next=?2 OR (next=?1
                AND room!=?3))
                OR EXISTS(SELECT 1
                FROM lineage
                WHERE room=?3
                AND next!=?1
                AND next NOT IN (SELECT old
                FROM lineage))
                OR EXISTS(SELECT 1
                FROM prompts
                WHERE room=?3
                AND retired=0
                AND session!=?1)",
                    [old, next, room],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?
            {
                return Err(fault("invalid_lineage"));
            }
            retire_prompts(t, room)?;
            t.execute("INSERT INTO lineage VALUES(?,?,?)", [room, old, next])
                .map_err(db)?;
            t.execute("UPDATE rooms SET rev=rev+1 WHERE id=?", [room])
                .map(drop)
                .map_err(db)
        })
    }
}

pub(crate) fn retire_prompts(t: &Connection, room: &str) -> Result<()> {
    t.execute(
        "UPDATE prompts SET retired=1 WHERE room=? AND used=0",
        [room],
    )
    .map(drop)
    .map_err(db)
}
pub(crate) fn secret_like(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    let compact: String = lower
        .chars()
        .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '_' | '-' | '\'' | '\\'))
        .collect();
    [
        "token",
        "apikey",
        "secret",
        "password",
        "accountkey",
        "accesskey",
        "privatekey",
    ]
    .iter()
    .any(|key| {
        [":", "="]
            .iter()
            .any(|sep| compact.contains(&format!("{key}{sep}")))
    }) || [
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "private key-----",
        "bearer ",
    ]
    .iter()
    .any(|key| lower.contains(key))
        || lower.split_whitespace().any(|word| {
            (word.contains("sk-") && word.len() >= 23)
                || (word.contains("akia") && word.len() >= 20)
                || word
                    .split_once('@')
                    .is_some_and(|(prefix, _)| prefix.contains(':'))
        })
}
impl Host {
    pub fn sharing(&self, a: &Audience, signed_in: bool, enabled: bool) -> Result<()> {
        owner(a)?;
        let mut slot = self.team_session.lock().map_err(|_| fault("storage_error"))?;
        self.set_team_state(signed_in,enabled)?;
        let previous = slot.take();
        drop(slot);
        drop(previous);
        Ok(())
    }

    pub(crate) fn set_team_state(&self, signed_in:bool, enabled:bool)->Result<()> {
        self.lifecycle(|t| {
            if !signed_in || !enabled {
                t.execute(
                    "UPDATE prompts SET retired=1 WHERE actor!='' AND used=0",
                    [],
                )
                .map_err(db)?;
            }
            // Retired with the sign-out itself, so no crash can come between the two.
            if !signed_in {
                crate::pairing::sign_out(t)?;
            }
            t.execute(
                "INSERT OR REPLACE INTO sharing VALUES(1,?,?)",
                params![signed_in, enabled],
            )
            .map(drop)
            .map_err(db)
        })
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Remote {
    Open,
    StoppedUnknown,
    Notice,
    Answered,
}
/// Input is rendered prose with Markdown code and block quotes already masked.
/// Members are the current local bot roster as (id, display name).
pub fn reply_mentions<'a>(text: &str, members: &[(&'a str, &str)], speaker: &str) -> Vec<&'a str> {
    let mut result = Vec::new();
    let mut skip = 0;
    for (i, ch) in text.char_indices() {
        if i < skip {
            continue;
        }
        let rest = &text[i..];
        if let Some(history) = rest.strip_prefix("<quoted_room_history>") {
            let Some((_, tail)) = history.split_once("</quoted_room_history>") else {
                break;
            };
            skip = text.len() - tail.len();
            continue;
        }
        if matches!(ch, '"' | '“') {
            let close = if ch == '“' { '”' } else { '"' };
            if let Some((quote, tail)) = text[i + ch.len_utf8()..].split_once(close)
                && !quote.contains('\n')
            {
                skip = text.len() - tail.len();
                continue;
            }
        }
        if ch != '@'
            || text[..i]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_alphanumeric() || "_.@".contains(c))
        {
            continue;
        }
        let name_text = &rest[1..];
        let mut matched = None;
        let mut longest = 0;
        for &(id, name) in members {
            if name.is_empty() || name.len() < longest {
                continue;
            }
            let Some(prefix) = name_text.get(..name.len()) else {
                continue;
            };
            if prefix.to_lowercase() != name.to_lowercase()
                || name_text[name.len()..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_alphanumeric() || c == '_')
            {
                continue;
            }
            matched = if name.len() == longest || name.eq_ignore_ascii_case("everyone") {
                None
            } else {
                Some(id)
            };
            longest = name.len();
        }
        skip = i + 1 + longest;
        if let Some(id) = matched
            && id != speaker
            && !result.contains(&id)
        {
            result.push(id)
        }
    }
    result
}
pub(crate) fn stop_remote(t: &Connection, room: &str, target: Option<&str>) -> Result<()> {
    t.execute("UPDATE remote_asks SET stopped=1 WHERE room=?1 AND (?2 IS NULL OR target=?2) AND reply IS NULL AND stopped=0
        AND NOT EXISTS(SELECT 1 FROM remote_requests m WHERE m.room=remote_asks.room
          AND m.seq=remote_asks.seq AND m.target=remote_asks.target AND m.notice)
        AND seq IN (SELECT seq FROM posts WHERE room=?1 ORDER BY seq DESC LIMIT 40)",params![room,target]).map(drop).map_err(db)
}
impl Host {
    pub fn remote_ask(&self, room: &str, seq: i64, target: &str) -> Result<()> {
        self.lifecycle(|t| {
            t.execute(
                "INSERT INTO remote_asks(room,seq,target) VALUES(?,?,?)",
                params![room, seq, target],
            )
            .map(drop)
            .map_err(db)
        })
    }
    pub fn remote_state(&self, room: &str, seq: i64, target: &str) -> Result<Remote> {
        self.lifecycle(|t| {
            t.query_row(
                "SELECT stopped,reply,COALESCE(notice,0) FROM remote_asks
                LEFT JOIN remote_requests USING(room,seq,target) WHERE room=? AND seq=? AND target=?",
                params![room, seq, target],
                |r| {
                    Ok(if r.get::<_, Option<String>>(1)?.is_some() {
                        Remote::Answered
                    } else if r.get(2)? {
                        Remote::Notice
                    } else if r.get(0)? {
                        Remote::StoppedUnknown
                    } else {
                        Remote::Open
                    })
                },
            )
            .map_err(db)
        })
    }
}


#[cfg(test)]
mod grant_regressions {
    use super::*;
    #[test]
    fn member_grant_read_fault_is_storage_error_not_denial() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        assert_eq!(member_grant(&db, "room", "person").unwrap_err().code, "storage_error");
    }
}
