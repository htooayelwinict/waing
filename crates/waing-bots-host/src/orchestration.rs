//! The local mailbox and board share the host writer. A request contains no
//! sender. Owner commands and signed tool turns have different entry points.
use crate::{Host, Result, fault, groups::{db, secret_like}, imports::{cards::CardCall, sha256},
    session_adapter::EXECUTOR, store::require_enabled, supervisor::Supervisor};
use waing_bots_wire::orchestration::Request;
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

mod board;
mod assignments;
pub use assignments::{BoardAssignment, BoardCompletion, BoardTurn};
pub(crate) mod board_turn;
pub use board_turn::BoardObservation;
mod delivery;
pub(crate) use delivery::dispatch_mail;
#[cfg(test)]
mod tests;

struct Actor {
    bot: String,
    session: String,
    owner: bool,
}

fn denied() -> waing_bots_wire::Fault { fault("access_denied") }
fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn now() -> Result<i64> {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
        .ok().and_then(|d| d.as_millis().try_into().ok()).ok_or_else(|| fault("storage_error"))
}

fn schema(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch("
        CREATE TABLE IF NOT EXISTS bot_mail(
            id TEXT PRIMARY KEY, root TEXT NOT NULL, seq INTEGER NOT NULL,
            sender TEXT NOT NULL, origin TEXT NOT NULL, recipient TEXT NOT NULL, destination TEXT NOT NULL,
            kind TEXT NOT NULL, item TEXT, subject TEXT NOT NULL, body TEXT NOT NULL,
            created INTEGER NOT NULL, checked INTEGER, UNIQUE(root,seq));
        CREATE INDEX IF NOT EXISTS bot_mail_inbox ON bot_mail(recipient,destination,checked);
        CREATE INDEX IF NOT EXISTS bot_mail_asks ON bot_mail(sender,recipient,destination,created);
        CREATE TABLE IF NOT EXISTS bot_mail_delivery(
            message TEXT PRIMARY KEY, recipient TEXT NOT NULL, destination TEXT NOT NULL,
            operation TEXT UNIQUE NOT NULL, digest TEXT NOT NULL, state TEXT NOT NULL,
            receipt TEXT, generation INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS bot_board_receipts(
            bot TEXT NOT NULL, session TEXT NOT NULL, owner INTEGER NOT NULL,
            operation TEXT NOT NULL, digest TEXT NOT NULL, result TEXT NOT NULL,
            PRIMARY KEY(bot,session,owner,operation));"
    ).map_err(db)
}

fn live(t: &Transaction<'_>, bot: &str, session: &str) -> Result<()> {
    require_enabled(t, bot)?;
    if !t.prepare("SELECT 1 FROM bot_chats WHERE id=? AND bot=? AND viewer='owner'
            AND visible AND NOT retired AND NOT background AND NOT linked AND agent=?")
        .and_then(|mut q| q.exists(params![session,bot,EXECUTOR])).map_err(db)?
    {
        return Err(denied());
    }
    Ok(())
}

fn recipient(t: &Transaction<'_>, to: &str) -> Result<(String,String)> {
    let name = to.strip_prefix("bot:").ok_or_else(invalid)?.trim().to_lowercase();
    let mut matches = t.prepare("SELECT id,name FROM bots").map_err(db)?;
    let mut rows = matches.query([]).map_err(db)?;
    let mut found = None;
    while let Some(row) = rows.next().map_err(db)? {
        if row.get::<_,String>(1).map_err(db)?.to_lowercase() == name {
            if found.is_some() { return Err(fault("ambiguous_recipient")); }
            found = Some(row.get::<_,String>(0).map_err(db)?);
        }
    }
    let bot = found.ok_or_else(|| fault("bot_missing"))?;
    let session = crate::chats::owner_home(t, &bot)?.ok_or_else(|| fault("chat_missing"))?;
    live(t, &bot, &session)?;
    Ok((bot,session))
}

impl Supervisor {
    /// Only the trusted runner adapter has the signed admission and current
    /// tool call identity. Retry the same call without repeating its effects.
    pub fn orchestration(&self, call: &CardCall<'_>, request: &Request) -> Result<Value> {
        if self.board.as_ref().is_some_and(|binding| !binding.permits(request.value())) {
            return Err(denied());
        }
        let a = call.attempt;
        let actor = Actor { bot:call.actor.bot.clone(), session:a.session.clone(), owner:false };
        let op = sha256(waing_bots_wire::canonical(&json!([
            "orchestration", actor.bot, actor.session, a.generation, call.operation, call.call_id
        ])).as_bytes());
        if call.operation.starts_with("mail-") {
            if !self.mail_tools(call.operation) { return Err(denied()); }
            return self.mail_orchestration(call, request, &op[..32]);
        }
        self.with_card_turn(call, |t| dispatch(t, &actor, request, &op[..32], now()?))
    }
}

impl Host {
    /// The owner can inspect a mailbox and manage its board. Only the
    /// recipient's admitted turn can consume mail or speak for the Bot.
    pub(crate) fn owner_orchestration(&self, bot: &str, session: &str, op: &str, request: &Request) -> Result<Value> {
        let actor = Actor { bot:bot.into(), session:session.into(), owner:true };
        self.lifecycle(|t| {
            if crate::chats::owner_home(t, bot)?.as_deref() != Some(session) { return Err(denied()); }
            dispatch(t, &actor, request, op, now()?)
        })
    }
}

fn dispatch(t: &Transaction<'_>, actor: &Actor, request: &Request, op: &str, at: i64) -> Result<Value> {
    live(t,&actor.bot,&actor.session)?;
    if op.len() != 32 || !op.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
        return Err(invalid());
    }
    let q = request.value();
    let action = q["action"].as_str().ok_or_else(invalid)?;
    if actor.owner && matches!(action, "send" | "reply" | "check") { return Err(denied()); }
    if ["subject","body","text"].iter().any(|k| q[*k].as_str().is_some_and(secret_like)) {
        return Err(invalid());
    }
    schema(t)?;
    let read = matches!(action, "item.list" | "item.show" | "inbox");
    let digest = sha256(waing_bots_wire::canonical(q).as_bytes());
    if !read {
        let prior: Option<(String,String)> = t.query_row(
            "SELECT digest,result FROM bot_board_receipts WHERE bot=? AND session=? AND owner=? AND operation=?",
            params![actor.bot,actor.session,actor.owner,op],|r| Ok((r.get(0)?,r.get(1)?))
        ).optional().map_err(db)?;
        if let Some((saved,result)) = prior {
            if saved != digest { return Err(fault("operation_conflict")); }
            return serde_json::from_str(&result).map_err(|_| fault("storage_error"));
        }
    }
    let message_id = sha256(waing_bots_wire::canonical(&json!([
        "mail",actor.bot,actor.session,actor.owner,op
    ])).as_bytes());
    let id = &message_id[..32];
    let result = match action {
        "inbox" | "check" => mailbox(t,actor,q,at)?,
        "send" | "reply" => send(t,actor,q,id,at)?,
        _ => {
            let mut edit = q.clone();
            edit["op"] = json!(op);
            let mut result = board::item(t,actor,&edit)?;
            if action == "item.reassign" && result["changed"] == true && q["to"] != "human" {
                let bot = result["recipientBotId"].as_str().ok_or_else(denied)?;
                let session = result["recipientSession"].as_str().ok_or_else(denied)?;
                let handoff = json!({"type":"handoff","subject":"Item reassigned",
                    "itemId":q["itemId"],"body":format!("Please take over Item {}.",q["itemId"].as_str().unwrap_or_default())});
                let sent = enqueue(t,actor,(bot,session),&handoff,id,None,at)?;
                result["handoff"] = sent;
            }
            result
        }
    };
    let raw = waing_bots_wire::canonical(&result);
    if raw.len() > waing_bots_wire::MAX_BODY - 512 { return Err(fault("frame_too_large")); }
    if !read {
        t.execute("INSERT INTO bot_board_receipts(bot,session,owner,operation,digest,result) VALUES(?,?,?,?,?,?)",
            params![actor.bot,actor.session,actor.owner,op,digest,raw]).map_err(db)?;
    }
    Ok(result)
}

fn mailbox(t: &Transaction<'_>, actor: &Actor, q: &Value, at: i64) -> Result<Value> {
    let check = q["action"] == "check";
    let limit = q["limit"].as_i64().unwrap_or(20);
    let offset = q["offset"].as_i64().unwrap_or(0);
    let mut statement = t.prepare("SELECT id,root,seq,sender,kind,item,subject,body,created,checked
        FROM bot_mail WHERE recipient=? AND destination=? AND (?=0 OR (checked IS NULL AND EXISTS(
            SELECT 1 FROM bot_mail_delivery d WHERE d.message=bot_mail.id AND d.state='pending')))
        ORDER BY rowid LIMIT ? OFFSET ?").map_err(db)?;
    let mut rows = statement.query(params![actor.bot,actor.session,check,limit,offset]).map_err(db)?;
    let mut messages = Vec::new();
    let mut remaining = waing_bots_wire::MAX_BODY - 1024;
    while let Some(row) = rows.next().map_err(db)? {
        let message = json!({
            "message_id":row.get::<_,String>(0).map_err(db)?, "root":row.get::<_,String>(1).map_err(db)?,
            "sequence":row.get::<_,i64>(2).map_err(db)?, "senderBotId":row.get::<_,String>(3).map_err(db)?,
            "type":row.get::<_,String>(4).map_err(db)?, "itemId":row.get::<_,Option<String>>(5).map_err(db)?,
            "subject":row.get::<_,String>(6).map_err(db)?, "body":row.get::<_,String>(7).map_err(db)?,
            "createdAt":row.get::<_,i64>(8).map_err(db)?, "checked":check || row.get::<_,Option<i64>>(9).map_err(db)?.is_some()
        });
        let Some(left) = remaining.checked_sub(message.to_string().len()+1) else { break };
        remaining = left;
        messages.push(message);
    }
    drop(rows);
    drop(statement);
    if check {
        for message in &messages {
            let changed = t.execute("UPDATE bot_mail SET checked=? WHERE id=? AND recipient=? AND destination=? AND checked IS NULL
                AND EXISTS(SELECT 1 FROM bot_mail_delivery d WHERE d.message=bot_mail.id AND d.state='pending')",
                params![at,message["message_id"].as_str(),actor.bot,actor.session]).map_err(db)?;
            if changed != 1 { return Err(fault("stale_revision")); }
        }
    }
    Ok(json!({"messages":messages}))
}

fn send(t: &Transaction<'_>, actor: &Actor, q: &Value, id: &str, at: i64) -> Result<Value> {
    if q["action"] == "reply" {
        // Keep the original sender chat, even if the Item has since moved.
        // Knowledge of a message ID is not permission to answer it.
        let source = t.query_row(
            "SELECT root,sender,origin,item,subject FROM bot_mail
              WHERE id=? AND recipient=? AND destination=?",
            params![q["id"].as_str(),actor.bot,actor.session],|r| Ok((
                r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,String>(2)?,
                r.get::<_,Option<String>>(3)?, r.get::<_,String>(4)?
            ))).optional().map_err(db)?.ok_or_else(denied)?;
        let (root,bot,session,item,subject) = source;
        let message = json!({"type":"reply","itemId":item,"subject":subject,"body":q["body"]});
        return enqueue(t,actor,(&bot,&session),&message,id,Some(&root),at);
    }
    let (bot,session) = recipient(t,q["to"].as_str().ok_or_else(invalid)?)?;
    if actor.session == session { return Err(invalid()); }
    if q["type"] == "status" {
        let (item, version) = match (q["itemId"].as_str(), q["expectedVersion"].as_i64()) {
            (Some(item), Some(version)) => (item.to_owned(), version),
            (None, None) => board::status_target(t, actor)?,
            _ => return Err(invalid()),
        };
        // Orca bot-status-waiting-ask.ts. An interim reply doesn't end
        // the waiting interval. An unrelated or closed Item does not block.
        let waiting = t.prepare(
            "SELECT 1 FROM bot_mail m WHERE sender=?1 AND recipient=?2 AND destination=?3
              AND (sender<>recipient OR origin=?4) AND kind IN ('question','handoff') AND created>=?5
              AND (item IS NULL OR (item=?6 AND EXISTS(
                SELECT 1 FROM work_items w WHERE w.id=m.item AND w.status IN (0,1,2,3))))"
        ).and_then(|mut sql| sql.exists(params![bot,actor.bot,actor.session,session,
            at.saturating_sub(86_400_000),item])).map_err(db)?;
        if waiting { return Err(fault("bot_ask_waiting")); }
        let name = |bot: &str| t.query_row("SELECT name FROM bots WHERE id=?", [bot],
            |r| r.get::<_,String>(0)).map_err(db);
        let mut text = format!("Status from {} for {}: {}", name(&actor.bot)?,name(&bot)?,
            q["subject"].as_str().ok_or_else(invalid)?);
        if let Some(body) = q["body"].as_str() {
            text.push_str("\n\n");
            text.push_str(body.trim());
        }
        return board::item(t,actor,&json!({"action":"item.status","op":id,
            "itemId":item,"expectedVersion":version,"text":text}));
    }
    if let Some(item) = q["itemId"].as_str() {
        board::item(t,actor,&json!({"action":"item.show","itemId":item}))?;
    }
    enqueue(t,actor,(&bot,&session),q,id,None,at)
}

fn enqueue(t: &Transaction<'_>, actor: &Actor, (bot,session): (&str,&str), q: &Value,
    id: &str, reply_to: Option<&str>, at: i64) -> Result<Value>
{
    live(t,bot,session)?;
    let root = reply_to.unwrap_or(id);
    let sequence = if reply_to.is_some() {
        t.query_row("SELECT max(seq)+1 FROM bot_mail WHERE root=?", [root], |r| r.get::<_,i64>(0)).map_err(db)?
    } else { 0 };
    let body = q["body"].as_str().unwrap_or_default();
    let subject = q["subject"].as_str().ok_or_else(invalid)?;
    let kind = q["type"].as_str().ok_or_else(invalid)?;
    let item = q["itemId"].as_str();
    t.execute("INSERT INTO bot_mail(id,root,seq,sender,origin,recipient,destination,kind,item,subject,body,created)
        VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
        params![id,root,sequence,actor.bot,actor.session,bot,session,kind,item,subject,body,at]).map_err(db)?;
    let has_attempts = t.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='engine_attempts'")
        .and_then(|mut s| s.exists([])).map_err(db)?;
    let generation = if has_attempts {
        t.query_row("SELECT generation FROM engine_attempts WHERE session=?", [session],
            |row| row.get::<_,i64>(0)).optional().map_err(db)?.unwrap_or(1)
    } else { 1 };
    let digest = sha256(waing_bots_wire::canonical(&json!([
        id,root,sequence,actor.bot,actor.session,bot,session,kind,item,subject,body,generation
    ])).as_bytes());
    // Reading or checking the inbox never starts a model. A separately
    // admitted delivery reuses this stable key, even after a lost receipt.
    t.execute("INSERT INTO bot_mail_delivery(message,recipient,destination,operation,digest,generation,state)
        VALUES(?,?,?,?,?,?,'pending')",params![id,bot,session,format!("mail-{id}"),digest,generation]).map_err(db)?;
    Ok(json!({"message_id":id,"root":root,"sequence":sequence,"recipients":1,"delivery":"pending"}))
}

impl Supervisor {
    /// Serve exactly one command on a channel supplied by the trusted
    /// caller. Never accept an actor or call identity from the channel.
    pub fn orchestration_channel(&self, call: &CardCall<'_>, peer: &mut std::os::unix::net::UnixStream) -> Result<()> {
        use std::io::{Read,Write};
        let timeout = Some(std::time::Duration::from_secs(30));
        peer.set_read_timeout(timeout).map_err(|_| denied())?;
        peer.set_write_timeout(timeout).map_err(|_| denied())?;
        let result = (|| {
            let mut prefix = [0;4];
            peer.read_exact(&mut prefix).map_err(|_| invalid())?;
            let length = u32::from_be_bytes(prefix) as usize;
            if length > waing_bots_wire::MAX_BODY { return Err(fault("frame_too_large")); }
            let mut raw = vec![0;length];
            peer.read_exact(&mut raw).map_err(|_| invalid())?;
            let value = serde_json::from_slice::<Value>(&raw).map_err(|_| invalid())?;
            if waing_bots_wire::canonical(&value).as_bytes() != raw { return Err(invalid()); }
            self.orchestration(call, &Request::parse(&value)?)
        })();
        let response = match result {
            Ok(data) => json!({"data":data}),
            Err(e) => json!({"error":e.code}),
        };
        let raw = waing_bots_wire::canonical(&response);
        if raw.len() > waing_bots_wire::MAX_BODY { return Err(fault("frame_too_large")); }
        peer.write_all(&(raw.len() as u32).to_be_bytes()).and_then(|_| peer.write_all(raw.as_bytes()))
            .map_err(|_| fault("recovery_required"))
    }
}

#[cfg(feature="google")]
pub(crate) fn inbox_item(t:&Transaction<'_>,bot:&str,session:&str,op:&str)->Result<()> {
    if crate::chats::owner_home(t,bot)?.as_deref()!=Some(session) { return Err(denied()); }
    let actor=Actor{bot:bot.into(),session:session.into(),owner:true};
    let request=Request::parse(&json!({"action":"item.add","text":"Review incoming Gmail conversation"}))?;
    dispatch(t,&actor,&request,op,now()?).map(drop)
}
