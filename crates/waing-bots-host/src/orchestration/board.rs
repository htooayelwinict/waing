//! Personal Item board. The host authenticates Actor and owns the surrounding
//! transaction, including the operation receipt and any reassignment handoff.
use super::{Actor, recipient};
use crate::{
    Result, fault,
    groups::{db, secret_like},
    ipc::visible_text,
    items::{self, Assignee, BoardChange, Status, Writer},
    store::require_enabled,
};
use rusqlite::{OptionalExtension, Row, Transaction, params};
use serde_json::{Value, json};

#[cfg(test)]
mod tests;

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn active(t: &Transaction, bot: &str, session: &str) -> Result<()> {
    require_enabled(t, bot)?;
    crate::chats::owner_home(t, bot)?;
    let live: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=?1 AND id=?2 AND viewer='owner'
            AND visible AND NOT retired AND NOT background AND NOT linked)
         AND NOT EXISTS(SELECT 1 FROM rooms WHERE id=?2 AND bot IS NOT ?1)
         AND NOT EXISTS(SELECT 1 FROM members WHERE room=?2)",
        params![bot,session], |row| row.get(0),
    ).map_err(db)?;
    if !live {
        return Err(fault("access_denied"));
    }
    Ok(())
}

fn attach(t: &Transaction, bot: &str, session: &str) -> Result<()> {
    active(t, bot, session)?;
    t.execute(
        "INSERT INTO rooms(id,bot) VALUES(?,?) ON CONFLICT(id) DO NOTHING",
        [session,bot],
    ).map_err(db)?;
    Ok(())
}

// Scope both count and page before applying a limit. A stale room pointer,
// removed member or private teammate chat cannot contribute a row or count.
const SCOPE: &str = "
    FROM work_items i JOIN rooms r ON r.id=i.room JOIN bot_chats c ON c.id=i.room
    WHERE r.bot=?1 AND c.bot=?1 AND c.viewer='owner' AND c.visible AND NOT c.retired
      AND NOT c.background AND NOT c.linked
      AND NOT EXISTS(SELECT 1 FROM members WHERE room=i.room)";

const FIELDS: &str = "
    SELECT i.id,i.title,i.rev,i.status,i.human,i.snooze,
       i.rev>coalesce((SELECT rev FROM seen WHERE item=i.id AND actor=''),-1) AS unread";

fn status_name(status: Status) -> &'static str {
    match status {
        Status::Planned => "planned",
        Status::Working => "working",
        Status::Waiting => "waiting",
        Status::NeedsYou => "needs_you",
        Status::Done => "done",
        Status::Canceled => "canceled",
    }
}

fn summary(row: &Row<'_>) -> rusqlite::Result<Value> {
    Ok(json!({
        "itemId":row.get::<_,String>(0)?,
        "title":visible_text(&row.get::<_,String>(1)?),
        "version":row.get::<_,i64>(2)?,
        "status":status_name(items::status_of(row.get(3)?)?),
        "assignee":if row.get::<_,bool>(4)? { "human" } else { "bot" },
        "snooze":row.get::<_,Option<i64>>(5)?,
        "unread":row.get::<_,bool>(6)?,
    }))
}

fn list(t: &Transaction, actor: &Actor, request: &Value) -> Result<Value> {
    let offset = request["offset"].as_i64().unwrap_or(0);
    let limit = request["limit"].as_i64().unwrap_or(50);
    if offset < 0 || !(1..=100).contains(&limit) {
        return Err(invalid());
    }
    let total: i64 = t.query_row(
        &format!("SELECT count(*) {SCOPE}"), [&actor.bot], |row| row.get(0),
    ).map_err(db)?;
    let mut query = t.prepare(&format!(
        "{FIELDS} {SCOPE} ORDER BY i.priority DESC,i.rowid LIMIT ?2 OFFSET ?3"
    )).map_err(db)?;
    let rows = query.query_map(params![actor.bot,limit,offset], summary).map_err(db)?
        .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    let mut page = json!({"items":rows,"offset":offset,"total":total});
    let next = offset.saturating_add(limit);
    if next < total {
        page["nextOffset"] = json!(next);
    }
    Ok(page)
}

fn read(t: &Transaction, actor: &Actor, id: &str) -> Result<Value> {
    let mut data = t.query_row(
        &format!("{FIELDS},i.body {SCOPE} AND i.id=?2"),
        params![actor.bot,id],
        |row| {
            let mut data = summary(row)?;
            data["body"] = json!(visible_text(&row.get::<_,String>(7)?));
            Ok(data)
        },
    ).optional().map_err(db)?.ok_or_else(|| fault("item_missing"))?;
    data["botId"] = json!(actor.bot);
    Ok(data)
}

fn show(t: &Transaction, id: &str, mut data: Value) -> Result<Value> {
    let mut history = Vec::new();
    let mut budget = waing_bots_wire::MAX_BODY / 2;
    let mut query = t.prepare(
        "SELECT e.rev,e.body,l.kind,l.owner FROM item_events e
         LEFT JOIN item_log l ON l.item=e.item AND l.rev=e.rev
         WHERE e.item=? ORDER BY e.rev DESC",
    ).map_err(db)?;
    let mut rows = query.query([id]).map_err(db)?;
    while let Some(row) = rows.next().map_err(db)? {
        let event = json!({
            "version":row.get::<_,i64>(0).map_err(db)?,
            "text":visible_text(&row.get::<_,String>(1).map_err(db)?),
            "kind":row.get::<_,Option<String>>(2).map_err(db)?,
            "owner":row.get::<_,Option<bool>>(3).map_err(db)?,
        });
        let size = event.to_string().len() + 1;
        if size > budget {
            data["earlierHistoryOmitted"] = json!(true);
            break;
        }
        budget -= size;
        history.push(event);
    }
    history.reverse();
    data["history"] = Value::Array(history);
    Ok(data)
}

fn text(request: &Value) -> Result<&str> {
    let text = request["text"].as_str().ok_or_else(invalid)?.trim();
    if text.is_empty() || text.encode_utf16().count() > 8_000 || secret_like(text)
        || text.chars().any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return Err(invalid());
    }
    Ok(text)
}

fn add(t: &Transaction, actor: &Actor, request: &Value) -> Result<Value> {
    let id = request["op"].as_str().ok_or_else(invalid)?;
    let title = text(request)?;
    if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        || title.encode_utf16().count() > 200 || title.chars().any(char::is_control)
    {
        return Err(invalid());
    }
    attach(t, &actor.bot, &actor.session)?;
    let created = t.execute(
        "INSERT INTO work_items(id,room,title,priority) VALUES(?,?,?,0)
         ON CONFLICT(id) DO NOTHING", params![id,actor.session,title],
    ).map_err(db)?;
    if created != 1 {
        return Err(fault("operation_conflict"));
    }
    let mut data = read(t, actor, id)?;
    data["changed"] = json!(true);
    Ok(data)
}

fn new_status(request: &Value) -> Result<Status> {
    match request["status"].as_str() {
        Some("planned") => Ok(Status::Planned),
        Some("working") => Ok(Status::Working),
        Some("waiting") => Ok(Status::Waiting),
        Some("needs_you") => Ok(Status::NeedsYou),
        Some("done") => Ok(Status::Done),
        Some("canceled") => Ok(Status::Canceled),
        _ => Err(invalid()),
    }
}

/// Resolve an implicit note within the same transaction that records it.
/// Never pick between competing items or infer one from a different chat.
pub(super) fn status_target(t: &Transaction<'_>, actor: &Actor) -> Result<(String, i64)> {
    active(t, &actor.bot, &actor.session)?;
    items::schema(t)?;
    let mut query = t.prepare(&format!(
        "SELECT i.id,i.rev {SCOPE} AND i.room=?2 AND i.status IN (0,1,2,3) LIMIT 2"
    )).map_err(db)?;
    let mut rows = query.query(params![actor.bot,actor.session]).map_err(db)?;
    let row = rows.next().map_err(db)?.ok_or_else(invalid)?;
    let target = (row.get(0).map_err(db)?, row.get(1).map_err(db)?);
    if rows.next().map_err(db)?.is_some() {
        return Err(invalid());
    }
    Ok(target)
}

pub(super) fn item(t: &Transaction<'_>, actor: &Actor, request: &Value) -> Result<Value> {
    active(t, &actor.bot, &actor.session)?;
    items::schema(t)?;
    let action = request["action"].as_str().ok_or_else(invalid)?;
    match action {
        "item.list" => return list(t, actor, request),
        "item.add" => return add(t, actor, request),
        _ => {}
    }
    let id = request["itemId"].as_str().ok_or_else(invalid)?;
    let mut data = read(t, actor, id)?;
    if action == "item.show" {
        return show(t, id, data);
    }
    if !actor.owner && data["assignee"] == "human" {
        return Err(fault("not_owner"));
    }
    let expected = request["expectedVersion"].as_i64().ok_or_else(invalid)?;
    if expected < 0 || expected == i64::MAX || data["version"] != expected {
        return Err(fault("item_changed"));
    }
    let writer = if actor.owner {
        Writer::Owner
    } else {
        attach(t, &actor.bot, &actor.session)?;
        Writer::Chat(&actor.session)
    };
    let to = if action == "item.reassign" && request["to"] != "human" {
        let (bot, session) = recipient(t, request["to"].as_str().ok_or_else(invalid)?)?;
        attach(t, &bot, &session)?;
        Some((bot, session))
    } else {
        None
    };
    let change = match action {
        "item.comment" => BoardChange::Comment(text(request)?),
        "item.status" => BoardChange::StatusNote(text(request)?),
        "item.set" => BoardChange::Set(
            new_status(request)?,
            if request.get("text").is_some() { text(request)? } else { "" },
        ),
        "item.done" => BoardChange::Set(Status::Done, text(request)?),
        "item.cancel" => BoardChange::Set(Status::Canceled, text(request)?),
        "item.reassign" => BoardChange::Reassign(
            to.as_ref().map_or(Assignee::Owner, |(_, session)| Assignee::Chat(session)), "",
        ),
        _ => return Err(invalid()),
    };
    let revision = items::board_write(t, id, writer, change)?;
    if let Some((bot, session)) = to {
        // Scope has moved. Return only the pre-authorized fields and exact
        // destination to the caller that must record this handoff atomically.
        data["recipientBotId"] = json!(bot);
        data["recipientSession"] = json!(session);
        data["botId"] = json!(bot);
        data["assignee"] = json!("bot");
        data["version"] = json!(revision.unwrap_or(expected));
        if revision.is_some() {
            data["snooze"] = Value::Null;
            data["unread"] = json!(true);
        }
    } else {
        data = read(t, actor, id)?;
    }
    data["changed"] = json!(revision.is_some());
    if action == "item.status" {
        data["messages"] = json!([]);
        data["recipients"] = json!(0);
    }
    Ok(data)
}

pub(super) fn require_assignment(t: &Transaction<'_>, actor: &Actor, id: &str) -> Result<()> {
    active(t, &actor.bot, &actor.session)?;
    if read(t, actor, id)?["assignee"] != "bot" {
        return Err(fault("access_denied"));
    }
    Ok(())
}
