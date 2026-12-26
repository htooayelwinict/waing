//! The authenticated personal panel has one local viewer. It never accepts
//! an actor, a worker observation, a force flag or a permission decision.
use crate::{Host, Result, fault, items::panel};
use serde_json::{Value, json};

pub(super) fn handle(host: &Host, q: &Value) -> Result<Value> {
    let invalid = || fault("invalid_request");
    let bot = q["bot"].as_str().ok_or_else(invalid)?;
    let r = &q["request"];
    let action = r["action"].as_str().ok_or_else(invalid)?;
    let allowed: &[&str] = match action {
        "list" | "inbox" => &["chatId", "offset", "limit"],
        "show" => &["item", "after", "limit"],
        "targets" => &[],
        "add" => &["chatId", "requestId", "title"],
        "opened" => &["seenEventId"],
        "mark" => &["item", "revision", "unread"],
        "comment" => &["item", "revision", "text", "requestId", "questionId", "files"],
        "link" => &["item", "revision", "refs", "check", "requestId"],
        "links" | "attachments" => &["item", "offset", "limit"],
        "attachment" => &["item", "revision", "attachmentId"],
        "snooze" => &["item", "revision", "until"],
        "reassign" => &["item", "revision", "assignee"],
        "status" => &["item", "revision", "status", "note", "reason"],
        _ => return Err(invalid()),
    };
    if bot.len() != 32 || !bot.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        || r.as_object().is_none_or(|m| m.keys().any(|k| k != "action" && !allowed.contains(&k.as_str())))
    {
        return Err(invalid());
    }
    host.check_bot_start(bot)?;
    let text = |key: &str| r[key].as_str().ok_or_else(invalid);
    let data = match action {
        "add" => panel::create(host, bot, text("chatId")?, text("requestId")?, text("title")?)?,
        "targets" => panel::targets(host, bot)?,
        _ => panel::owner::request(host, bot, action, r)?,
    };
    Ok(json!({"panel":"items","data":data}))
}

#[cfg(test)]
mod tests;
