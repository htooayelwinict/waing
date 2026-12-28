//! Scope every read and write to the same rooms as the owner's activity panel.
//! The domain records local work owed. No mail or permission is sent here.
use super::snapshot;
use crate::{
    Host, Result, fault,
    groups::{db, secret_like},
    ipc::visible_text,
    items::{Close, Status, TEXT_MAX, Writer, close_in, event, is_open, row, schema, set_status},
    store::require_enabled,
    turns::Audience,
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

mod resources;

const STATES: [&str; 6] = ["planned", "working", "waiting", "needs_you", "done", "canceled"];
const BOARD: &str = "WITH board AS (
    SELECT i.id, i.title, i.room, i.rev, i.status, i.body, i.human, i.priority, i.rowid AS position,
        i.rev > coalesce(v.rev,-1) AS unread,
        coalesce(i.snooze>unixepoch('subsec')*1000,0) AS snoozed, e.rowid AS activity
    FROM work_items i JOIN rooms r ON r.id=i.room
    LEFT JOIN bot_chats c ON c.id=i.room
    LEFT JOIN seen v ON v.item=i.id AND v.actor=''
    LEFT JOIN item_events e ON e.item=i.id AND e.rev=i.rev
    WHERE r.bot=?1 AND (c.id IS NULL OR (c.bot=?1 AND c.viewer='owner' AND NOT c.background))
)";

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn field<'a>(r: &'a Value, key: &str) -> Result<&'a str> {
    r[key].as_str().filter(|s| !s.trim().is_empty() && s.chars().count() <= TEXT_MAX
        && !s.chars().any(char::is_control) && !secret_like(s)).ok_or_else(invalid)
}

fn number(r: &Value, key: &str, default: i64) -> Result<i64> {
    match r.get(key) {
        None => Ok(default),
        Some(v) => v.as_i64().filter(|n| *n >= 0).ok_or_else(invalid),
    }
}

fn limit(r: &Value) -> Result<i64> {
    let n = number(r, "limit", 20)?;
    if !(1..=20).contains(&n) { return Err(invalid()); }
    Ok(n)
}

fn summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    let index = usize::from(row.get::<_, u8>("status")?);
    let state = STATES.get(index).ok_or(rusqlite::Error::InvalidQuery)?;
    Ok(json!({
        "id":row.get::<_,String>("id")?, "chatId":row.get::<_,String>("room")?,
        "title":visible_text(&row.get::<_,String>("title")?), "status":state,
        "revision":row.get::<_,i64>("rev")?, "unread":row.get::<_,bool>("unread")?,
        "snoozed":row.get::<_,bool>("snoozed")?,
        "assignee":if row.get::<_,bool>("human")? { "owner" } else { "chat" }
    }))
}

fn latest(t: &Connection, bot: &str) -> Result<i64> {
    t.query_row(&format!("{BOARD} SELECT coalesce(max(activity),0) FROM board"),
        [bot], |r| r.get(0)).map_err(db)
}

fn list(t: &Connection, bot: &str, inbox: bool, r: &Value) -> Result<Value> {
    let offset = number(r, "offset", 0)?;
    let limit = limit(r)?;
    let chat = r.get("chatId").map(|_| field(r, "chatId")).transpose()?;
    let scope = "FROM board WHERE (?2 IS NULL OR room=?2) AND (NOT ?3 OR (status<4 AND NOT snoozed))";
    let mut counts = [0_i64; 6];
    let mut keys = t.prepare(&format!("{BOARD} SELECT status,count(*) {scope} GROUP BY status")).map_err(db)?;
    let mut rows = keys.query(params![bot, chat, inbox]).map_err(db)?;
    while let Some(record) = rows.next().map_err(db)? {
        let index = usize::from(record.get::<_, u8>(0).map_err(db)?);
        *counts.get_mut(index).ok_or_else(|| fault("storage_error"))? = record.get(1).map_err(db)?;
    }
    let mut q = t.prepare(&format!("{BOARD} SELECT * {scope}
        ORDER BY status>=4, snoozed, priority DESC, activity DESC, position DESC LIMIT ?4 OFFSET ?5"))
        .map_err(db)?;
    let items = q.query_map(params![bot, chat, inbox, limit, offset], summary).map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    let more = (counts.iter().sum::<i64>() - offset).max(0) - items.len() as i64;
    let counts: serde_json::Map<String, Value> = STATES.into_iter().zip(counts)
        .map(|(name, n)| (name.to_owned(), json!(n))).collect();
    Ok(json!({"items":items, "counts":counts, "more":more, "latestEventId":format!("e{}", latest(t,bot)?)}))
}

fn show(t: &Connection, bot: &str, id: &str, mut item: Value, r: &Value) -> Result<Value> {
    let after = number(r, "after", 0)?;
    let limit = limit(r)?;
    let body: String = t.query_row("SELECT body FROM work_items WHERE id=?", [id], |row| row.get(0)).map_err(db)?;
    item["body"] = json!(visible_text(&body));
    if is_open(row(t, id)?.status) {
        let s = snapshot(t, bot, id)?;
        item["blockers"] = json!(s.guard.blockers.len());
        if s.can_answer() {
            item["questionId"] = json!(format!("q{}", s.question.unwrap()));
        }
    }
    let mut q = t.prepare("SELECT e.rev,l.kind,e.body FROM item_events e
        JOIN item_log l ON e.item=l.item AND e.rev=l.rev
        WHERE e.item=? AND e.rev>? ORDER BY e.rev LIMIT ?").map_err(db)?;
    let mut events = q.query_map(params![id,after,limit+1], |row| {
        let kind: String = row.get(1)?;
        // Link descriptions may hold private worker addresses or local paths.
        let text = match kind.as_str() {
            "commented" | "status" | "set" => visible_text(&row.get::<_,String>(2)?),
            _ => String::new(),
        };
        Ok(json!({"revision":row.get::<_,i64>(0)?,"kind":kind,"text":text}))
    }).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    let more = events.len() > limit as usize;
    events.truncate(limit as usize);
    Ok(json!({"item":item,"events":events,"more":more}))
}

fn opened(t: &Connection, bot: &str, r: &Value) -> Result<Value> {
    let value = field(r, "seenEventId")?;
    let bound = value.strip_prefix('e').and_then(|s| s.parse::<i64>().ok())
        .filter(|n| *n >= 0 && format!("e{n}") == value).ok_or_else(invalid)?;
    let through = bound.min(latest(t, bot)?);
    // A new item without an event has no cursor. Only an explicit mark naming
    // its revision can clear it. Later events never inherit an older mark.
    t.execute(&format!("{BOARD} INSERT OR REPLACE INTO seen(item,actor,rev)
        SELECT id,'',rev FROM board WHERE activity<=?2"), params![bot,through]).map_err(db)?;
    Ok(json!({"seenEventId":format!("e{through}")}))
}

fn status(t: &Connection, id: &str, r: &Value) -> Result<()> {
    let to = match field(r, "status")? {
        "planned" => Status::Planned,
        "working" => Status::Working,
        "waiting" => Status::Waiting,
        "needs_you" => Status::NeedsYou,
        "done" => Status::Done,
        "canceled" => Status::Canceled,
        _ => return Err(invalid()),
    };
    let note = r.get("note").map(|_| field(r, "note")).transpose()?;
    let reason = r.get("reason").map(|_| field(r, "reason")).transpose()?;
    if (reason.is_some() != (to == Status::Canceled)) || (reason.is_some() && note.is_some())
        || (to == Status::Waiting && note.is_none()) {
        return Err(invalid());
    }
    if !is_open(to) {
        let close = Close { to, note, reason, force: false };
        close_in(t, id, Writer::Owner, &close, &[], None, None)?;
        return Ok(());
    }
    let current = row(t, id)?;
    if !is_open(current.status) {
        if !matches!(to, Status::Planned | Status::Working) { return Err(fault("item_closed")); }
        t.execute("UPDATE item_state SET note=NULL,forced=NULL WHERE item=?", [id]).map_err(db)?;
    }
    let body = note.unwrap_or_default();
    set_status(t, id, to, body)?;
    event(t, id, "status", true, None, body, !current.human)?;
    Ok(())
}

enum Operation {
    Saved(Value),
    New(Option<String>),
}

fn operation(t:&Connection,id:&str,r:&Value) -> Result<Operation> {
    if r.get("requestId").is_none() {return Ok(Operation::New(None));}
    let key = field(r, "requestId")?;
    if key.len() > 128 { return Err(invalid()); }
    let prefix = format!("owner:{:x}:", Sha256::digest(key.as_bytes()));
    let identity = format!("{prefix}{:x}", Sha256::digest(waing_bots_wire::canonical(r).as_bytes()));
    let made: Option<(String,i64,String)> = t.query_row(
        "SELECT l.request,l.rev,e.body FROM item_log l JOIN item_events e USING(item,rev)
            WHERE l.item=?1 AND substr(l.request,1,length(?2))=?2",
        [id,&prefix], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?))).optional().map_err(db)?;
    if let Some((saved, revision, body)) = made {
        if saved != identity { return Err(fault("operation_conflict")); }
        // The link event has one whitespace-free word per fresh reference.
        return Ok(Operation::Saved(if r["action"]=="link" {
            json!({"revision":revision,"added":body.split_whitespace().count(),"checked":false})
        } else { json!({"commentRevision":revision}) }));
    }
    Ok(Operation::New(Some(identity)))
}

fn comment(t:&Connection,bot:&str,id:&str,r:&Value,request:Option<&str>) -> Result<Value> {
    let files = resources::files(r)?;
    let text = match r.get("text") {
        None if !files.is_empty() => "[Attachment]",
        Some(Value::String(s)) if s.is_empty() && !files.is_empty() => "[Attachment]",
        _ => field(r,"text")?,
    };
    let question = r.get("questionId").map(|_| field(r,"questionId")).transpose()?;
    let answer = if is_open(row(t,id)?.status) {
        let s = snapshot(t, bot, id)?;
        if s.question.is_some() && !s.can_answer()
            || question != s.question.map(|q| format!("q{q}")).as_deref() {
            return Err(fault("item_changed"));
        }
        s.question
    } else if question.is_some() {
        return Err(fault("item_changed"));
    } else { None };
    let made = Host::comment_in(t,id,&Audience::Owner,text,request,answer)?;
    if !files.is_empty() { resources::save(t,bot,id,made,files)?; }
    Ok(json!({"commentRevision":made}))
}

pub(crate) fn request(host: &Host, bot: &str, action: &str, r: &Value) -> Result<Value> {
    let mut assignment = None;
    let reply = host.lifecycle(|t| {
        require_enabled(t,bot)?;
        crate::chats::owner_home(t,bot)?;
        schema(t)?;
        match action {
            "list" | "inbox" => return list(t,bot,action=="inbox",r),
            "opened" => return opened(t,bot,r),
            _ => {}
        }
        let id = field(r, "item")?;
        let item = t.query_row(&format!("{BOARD} SELECT * FROM board WHERE id=?2"),
            [bot,id], summary).optional().map_err(db)?.ok_or_else(|| fault("item_missing"))?;
        if action == "show" { return show(t,bot,id,item,r); }
        if matches!(action,"link"|"links"|"attachment"|"attachments") || r.get("files").is_some() {
            resources::scope(t,bot,&item)?;
        }
        if action=="links" || action=="attachments" {
            return resources::page(t,bot,id,&item["revision"],r);
        }
        let rev = r["revision"].as_i64().filter(|n| *n>=0).ok_or_else(invalid)?;
        let request = if matches!(action,"comment"|"link") {
            match operation(t,id,r)? {
                Operation::Saved(saved) => return Ok(saved),
                Operation::New(key) => key,
            }
        } else {None};
        if item["revision"] != rev { return Err(fault("item_changed")); }
        let owner = &Audience::Owner;
        match action {
            "comment" => return comment(t,bot,id,r,request.as_deref()),
            "link" => return resources::link(t,id,rev,r,request.as_deref()),
            "attachment" => return resources::attachment(t,bot,id,r),
            "status" => status(t,id,r)?,
            "mark" => {
                if r.get("unread").map_or(Ok(false), |v| v.as_bool().ok_or_else(invalid))? {
                    t.execute("DELETE FROM seen WHERE item=? AND actor=''", [id]).map_err(db)?;
                } else {
                    Host::mark_seen_in(t,id,owner,rev)?;
                }
            }
            "snooze" => {
                let until = if r["until"] == "clear" { None } else {
                    Some(r["until"].as_i64().ok_or_else(invalid)?)
                };
                Host::snooze_in(t,id,owner,rev,crate::imports::now_ms(),until)?;
            }
            "reassign" => {
                assignment = Some((id, snapshot(t,bot,id)?.stamp, field(r,"assignee")?));
            }
            _ => return Err(invalid()),
        }
        Ok(json!({"saved":true}))
    })?;
    // Reuse the existing owner-chat eligibility check. edit checks the stamp
    // again inside the transaction that actually changes the assignment.
    if let Some((id,stamp,target)) = assignment {
        return super::edit(host,bot,id,&stamp,"assign",target);
    }
    Ok(reply)
}
