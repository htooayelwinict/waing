//! The personal panel reads local reservations and owner chat links. A link
//! proves neither a running worker nor a verified exit.
use crate::{
    Host, Result, chats, delegation, fault,
    groups::{db, secret_like},
    session_adapter::EXECUTOR, store::require_enabled, turns::Audience,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use super::visible_text;

pub mod coding;
pub mod driver;
pub mod runtime;
#[cfg(test)]
mod tests;

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn id(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| s.len() == 32 && s.bytes().all(|b| b.is_ascii_digit()
        || (b'a'..=b'f').contains(&b))).ok_or_else(invalid)
}

fn key(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| !s.is_empty() && s.len() <= 128 && !secret_like(s)
        && !s.chars().any(char::is_control)).ok_or_else(invalid)
}

fn positive(v: &Value) -> Result<i64> {
    v.as_i64().filter(|n| *n > 0).ok_or_else(invalid)
}

// A chat link need not yet have a room. A room with a conflicting Bot or
// a membership history must never become a private owner work address.
const SCOPE: &str = "WITH owned AS (
    SELECT c.id,c.home FROM bot_chats c
    WHERE c.bot=?1 AND c.viewer='owner' AND c.agent=?2 AND c.visible
      AND NOT c.retired AND NOT c.background AND NOT c.linked
      AND NOT EXISTS(SELECT 1 FROM members m WHERE m.room=c.id)
      AND NOT EXISTS(SELECT 1 FROM rooms r WHERE r.id=c.id AND r.bot IS NOT ?1)
)";

fn prepare(t: &Transaction<'_>, bot: &str) -> Result<()> {
    require_enabled(t, bot)?;
    chats::owner_home(t, bot)?;
    delegation::work_schema(t)
}

fn chat(t: &Transaction<'_>, bot: &str, session: &str) -> Result<bool> {
    t.query_row(&format!("{SCOPE} SELECT home FROM owned WHERE id=?3"),
        params![bot,EXECUTOR,session], |row| row.get(0))
        .optional().map_err(db)?.ok_or_else(|| fault("chat_missing"))
}

fn list(t: &Transaction<'_>, bot: &str, r: &Value) -> Result<Value> {
    let limit = r.get("limit").map(positive).transpose()?.unwrap_or(50);
    let offset = r.get("offset").map(|v| v.as_i64().ok_or_else(invalid)).transpose()?.unwrap_or(0);
    if limit > 100 || offset < 0 { return Err(invalid()); }
    let focus = r.get("chatId").map(id).transpose()?;
    if let Some(session) = focus { chat(t, bot, session)?; }
    let base = format!("{SCOPE}, records(kind,seq,chat,generation,is_current,item,settled) AS (
        SELECT 'link',b.id,c.id,b.generation,b.current,NULL,NULL
        FROM bot_work b JOIN owned c ON c.id=b.address
        WHERE b.bot=?1 AND b.source='chat' AND b.reason IS NULL
        UNION ALL
        SELECT 'reservation',w.id,c.id,w.gen,NULL,w.item,w.report IS NOT NULL
        FROM work w JOIN work_origin o ON o.work=w.id AND o.generation=w.gen
        JOIN owned c ON c.id=o.chat WHERE o.bot=?1
    )");
    let mut stmt = t.prepare(&format!(
        "{base} SELECT *,count(*) OVER () FROM records WHERE ?3 IS NULL OR chat=?3
         ORDER BY kind,seq DESC LIMIT ?4 OFFSET ?5"
    )).map_err(db)?;
    let mut rows = stmt.query(params![bot,EXECUTOR,focus,limit,offset]).map_err(db)?;
    let mut entries = Vec::new();
    let mut total = 0_i64;
    while let Some(row) = rows.next().map_err(db)? {
        total = row.get(7).map_err(db)?;
        let mut data = json!({"kind":row.get::<_,String>(0).map_err(db)?,
            "chatId":row.get::<_,String>(2).map_err(db)?,
            "generation":row.get::<_,i64>(3).map_err(db)?,"state":"unknown"});
        if data["kind"] == "link" {
            data["current"] = json!(row.get::<_,bool>(4).map_err(db)?);
        } else {
            data["workId"] = json!(row.get::<_,i64>(1).map_err(db)?);
            data["itemId"] = json!(row.get::<_,String>(5).map_err(db)?);
            if row.get::<_,bool>(6).map_err(db)? { data["state"] = json!("settled"); }
        }
        entries.push(data);
    }
    let more = (total.saturating_sub(offset) - entries.len() as i64).max(0);
    Ok(json!({"work":entries,"more":more}))
}

pub(super) fn handle(host: &Host, q: &Value) -> Result<Value> {
    // Personal archives carry no coding grant. A CLI flag, stored reservation
    // or chat name cannot turn one into an approved workspace.
    handle_with(host, q, None)
}

fn handle_with(host: &Host, q: &Value, driver: Option<&coding::ApprovedWork<'_>>) -> Result<Value> {
    let bot = id(&q["bot"])?;
    let r = &q["request"];
    let action = r["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "list" => &["chatId","offset","limit"],
        "forget" => &["chatId"],
        "sendRunAgain" => &["sessionId","runId"],
        "inspect" => &["workId","generation"],
        "chooseBase" => &["workId","generation","operationId","base"],
        "steer" => &["workId","generation","operationId","text"],
        "stop" | "releaseBotHome" => &["workId","generation","operationId"],
        "takeOver" => &["workId","generation","operationId","chat","goal"],
        _ => return Err(invalid()),
    };
    if r.as_object().is_none_or(|m| m.keys().any(|k| k != "action" && !fields.contains(&k.as_str()))) {
        return Err(invalid());
    }
    let data = match action {
        "list" | "forget" | "sendRunAgain" => host.lifecycle(|t| {
            prepare(t, bot)?;
            if action == "list" { return list(t, bot, r); }
            if action == "forget" {
                let session = id(&r["chatId"])?;
                chat(t, bot, session)?;
                let forgotten = delegation::forget_work_in(t, &Audience::Owner, bot, "chat", session)?;
                return Ok(json!({"forgotten":forgotten}));
            }
            let session = id(&r["sessionId"])?;
            let run = key(&r["runId"])?;
            chat(t, bot, session)?;
            let seen: bool = t.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_chat_messages
                 WHERE bot=? AND viewer='owner' AND session=? AND id=?)",
                [bot,session,run], |row| row.get(0),
            ).map_err(db)?;
            if seen { return Err(fault("run_already_sent")); }
            delegation::send_again_in(t, session, &Audience::Owner, bot, run)?;
            Ok(json!({"sessionId":session}))
        })?,
        _ => host.with_recovery(&format!("launch:{bot}"), || match driver {
            Some(approved)=>coding::request(host,bot,r,action,Some(approved)),
            None=>runtime::dispatch(host,bot,r,action),
        })?,
    };
    Ok(json!({"panel":"work","data":data}))
}
