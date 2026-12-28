//! Explicit delivery of one already addressed message. A mailbox check and a
//! provider turn compete for the same pending row. Only Core proves admission.
use super::{Host, Result, Supervisor, db, denied, fault, live, schema, sha256};
use crate::{RecoveryState, ipc, supervisor::Attempt, turns::{Audience, Card}};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use std::{path::Path, process::Child, time::{Duration, Instant}};
use waing_host::openai::OpenAi;

fn recovery() -> waing_bots_wire::Fault { fault("recovery_required") }

struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[derive(PartialEq)]
struct Mail {
    operation: String,
    generation: i64,
    digest: String,
    sender: String,
    text: String,
    state: String,
    checked: bool,
    receipt: Option<String>,
    tools: bool,
}

// The pending envelope keeps its original digest. Reservation binds the
// opt-in once and the signed Core payload independently carries the choice.
fn with_tools_digest(base: &str) -> String {
    sha256(waing_bots_wire::canonical(&json!(["mail_tools_v1",base])).as_bytes())
}

fn load(t: &Transaction<'_>, bot: &str, session: &str, id: &str) -> Result<Mail> {
    live(t, bot, session)?;
    let (mut mail, origin, payload) = t.query_row(
        "SELECT d.operation,d.generation,d.digest,d.state,d.receipt,m.checked IS NOT NULL,
                m.sender,m.origin,m.root,m.seq,m.kind,m.item,m.subject,m.body
         FROM bot_mail m JOIN bot_mail_delivery d ON d.message=m.id
             AND d.recipient=m.recipient AND d.destination=m.destination
         WHERE m.recipient=? AND m.destination=? AND m.id=?", [bot,session,id], |row| {
            let mail = Mail {
                operation: row.get(0)?, generation: row.get(1)?, digest: row.get(2)?,
                state: row.get(3)?, receipt: row.get(4)?, checked: row.get(5)?,
                sender: row.get(6)?, text: String::new(), tools: false,
            };
            let origin: String = row.get(7)?;
            let payload = json!({
                "message_id":id, "senderBotId":mail.sender, "root":row.get::<_,String>(8)?,
                "sequence":row.get::<_,i64>(9)?, "type":row.get::<_,String>(10)?,
                "itemId":row.get::<_,Option<String>>(11)?, "subject":row.get::<_,String>(12)?,
                "body":row.get::<_,String>(13)?
            });
            Ok((mail,origin,payload))
        }).optional().map_err(db)?.ok_or_else(denied)?;
    let digest = sha256(waing_bots_wire::canonical(&json!([
        id, payload["root"], payload["sequence"], mail.sender, origin, bot, session,
        payload["type"], payload["itemId"], payload["subject"], payload["body"], mail.generation
    ])).as_bytes());
    mail.tools = mail.state != "pending" && mail.digest == with_tools_digest(&digest);
    if mail.operation != format!("mail-{id}") || (!mail.tools && mail.digest != digest) {
        return Err(fault("operation_conflict"));
    }
    live(t, &mail.sender, &origin)?;
    let mut envelope = json!({"bot_mail":payload});
    if mail.tools { envelope["mail_tools"] = json!(true); }
    mail.text = waing_bots_wire::canonical(&envelope);
    Ok(mail)
}

/// Called inside the signed turn's writer. The operation names the only
/// message this recipient may answer. Sender and destination come from storage.
pub(crate) fn dispatch_mail(
    t: &Transaction<'_>, call: &super::CardCall<'_>, admitted: &Value,
    request: &super::Request, op: &str,
) -> Result<Value> {
    let id = call.operation.strip_prefix("mail-").filter(|id| id.len() == 32
        && id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).ok_or_else(denied)?;
    let q = request.value();
    match q["action"].as_str() {
        Some("inbox" | "check") => {}
        Some("reply") if q["id"] == id => {}
        _ => return Err(denied()),
    }
    let bot = &call.actor.bot;
    let session = &call.attempt.session;
    let mail = load(t,bot,session,id)?;
    if !mail.tools || mail.state != "dispatching" || mail.receipt.is_some() || mail.checked
        || mail.generation != call.attempt.generation || mail.operation != call.operation
        || admitted["method"] != "submit" || admitted["turn_id"] != mail.operation
        || admitted["payload"] != mail.text
    {
        return Err(denied());
    }
    let claimed: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_chat_messages
         WHERE bot=? AND session=? AND viewer='owner' AND id=? AND state='claimed'
           AND json_extract(body,'$.sender')=? AND json_extract(body,'$.text')=?
           AND json_type(body,'$.mail')='true' AND json_type(body,'$.claim')='false'
           AND json_type(body,'$.connector')='false' AND json_type(body,'$.steer')='false'
           AND json_type(body,'$.editing')='false' AND json_type(body,'$.returned')='false'
           AND json_type(body,'$.hold')='null')
         AND (SELECT kind FROM engine_events WHERE session=? AND generation=? AND op=?
             ORDER BY cursor DESC LIMIT 1) IS 'running'",
        params![bot,session,mail.operation,format!("bot:{}",mail.sender),mail.text,
            session,mail.generation,mail.operation], |r| r.get(0),
    ).map_err(db)?;
    if !claimed { return Err(denied()); }
    let actor = super::Actor { bot:bot.clone(), session:session.clone(), owner:false };
    super::dispatch(t,&actor,request,op,super::now()?)
}

fn outcome(id: &str, state: &str) -> Value {
    json!({"message_id":id,"delivery":state})
}

fn check_assignment(t: &Transaction<'_>, id: &str, item: &str, session: &str) -> Result<()> {
    // Reassigning back to the same Home cannot revive an older handoff.
    // The original board receipt pins the assignment revision. Comments
    // advance the item revision without changing that assignment.
    let assigned: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_mail m JOIN work_items i ON i.id=m.item
         JOIN bot_board_receipts r ON r.bot=m.sender AND r.session=m.origin
         WHERE m.id=? AND m.kind='handoff' AND m.item=? AND i.room=?
           AND NOT i.human AND i.status IN (0,1,2,3)
           AND json_extract(r.result,'$.handoff.message_id')=m.id
           AND json_extract(r.result,'$.version')=(SELECT MAX(l.rev) FROM item_log l
               WHERE l.item=i.id AND l.kind='reassigned'))",
        params![id,item,session], |r| r.get(0),
    ).map_err(db)?;
    if !assigned { return Err(denied()); }
    Ok(())
}

impl Host {
    pub(crate) fn reserve_handoff(&self, bot: &str, session: &str, id: &str, item: &str) -> Result<()> {
        self.check_bot_start(bot)?;
        self.with_recovery(&format!("panel:{session}"), || self.lifecycle(|t| {
            schema(t)?;
            let mail = load(t, bot, session, id)?;
            check_assignment(t,id,item,session)?;
            if mail.checked || mail.state != "pending" || mail.receipt.is_some() {
                return Err(denied());
            }
            let changed = t.execute(
                "UPDATE bot_mail_delivery SET state='reserved',digest=?
                 WHERE message=? AND state='pending' AND digest=? AND generation=?",
                params![with_tools_digest(&mail.digest),id,mail.digest,mail.generation],
            ).map_err(db)?;
            if changed != 1 { return Err(recovery()); }
            Ok(())
        }))
    }

    pub(crate) fn deliver_mail_with_tools(&self, bot: &str, session: &str, message_id: &str,
                                          client: OpenAi) -> Result<Value> {
        let supervisor = Supervisor::openai_mail(self,client,message_id)?;
        deliver_with(&supervisor,bot,session,message_id,&ipc::chat::runner()?)
    }

    pub(crate) fn deliver_mail(&self, bot: &str, session: &str, message_id: &str,
                               client: Option<OpenAi>) -> Result<Value> {
        let Some(client) = client else {
            return self.lifecycle(|t| {
                schema(t)?;
                let mail = load(t,bot,session,message_id)?;
                Ok(outcome(message_id, if mail.checked { "checked" } else { "pending" }))
            });
        };
        let supervisor = Supervisor::openai(self,client)?;
        deliver_with(&supervisor,bot,session,message_id,&ipc::chat::runner()?)
    }
}

struct Delivery<'a> {
    s: &'a Supervisor,
    bot: &'a str,
    session: &'a str,
    id: &'a str,
}

impl Delivery<'_> {
    // The panel lock serializes dispatch. No writer transaction spans a
    // provider exchange. Each boundary rechecks the live envelope.
    fn verify(&self, t: &Transaction<'_>, mail: &Mail) -> Result<()> {
        if &load(t,self.bot,self.session,self.id)? != mail {
            return Err(fault("operation_conflict"));
        }
        let current: Option<i64> = t.query_row(
            "SELECT generation FROM engine_attempts WHERE session=?", [self.session],
            |r| r.get(0)).optional().map_err(db)?;
        if current.unwrap_or(1) != mail.generation { return Err(fault("chat_replaced")); }
        Ok(())
    }

    fn transition(&self, mail: &mut Mail, state: &str, receipt: Option<String>) -> Result<()> {
        let next = self.s.host.lifecycle(|t| {
            self.verify(t, mail)?;
            if state == "dispatching" {
                let item: Option<String> = t.query_row(
                    "SELECT item FROM bot_mail WHERE id=? AND kind='handoff' AND item IS NOT NULL",
                    [self.id], |r| r.get(0),
                ).optional().map_err(db)?;
                if let Some(item) = item {
                    check_assignment(t, self.id, &item, self.session)?;
                }
                let sender = format!("bot:{}", mail.sender);
                let card = Card { id:&mail.operation, text:&mail.text, sender:&sender, mail:true,
                    ..Default::default() };
                self.s.host.chats(self.bot, Audience::Owner).claim_mail_in(t, self.session, &card)?;
            }
            let digest = if state=="reserved" && self.s.mail_tools(&mail.operation) {
                with_tools_digest(&mail.digest)
            } else {
                mail.digest.clone()
            };
            let changed = t.execute("UPDATE bot_mail_delivery SET state=?,receipt=?,digest=?
                WHERE message=? AND state=? AND digest=? AND generation=?
                AND EXISTS(SELECT 1 FROM bot_mail WHERE id=message AND checked IS NULL)",
                params![state,receipt,digest,self.id,mail.state,mail.digest,mail.generation]).map_err(db)?;
            if changed != 1 { return Err(recovery()); }
            load(t,self.bot,self.session,self.id)
        })?;
        *mail = next;
        Ok(())
    }

    fn observe(&self, a: &Attempt, mail: &Mail) -> Result<Option<String>> {
        // Reconcile may drain an unsent queue. Never run it if any such intent
        // exists, including a lost or uncertain admission of this very mail.
        self.s.host.lifecycle(|t| {
            self.verify(t,mail)?;
            let pending: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM engine_intents
                WHERE session=? AND generation=? AND receipt IS NULL AND refusal IS NULL)",
                params![a.session,a.generation], |r| r.get(0)).map_err(db)?;
            if pending { return Err(recovery()); }
            Ok(())
        })?;
        self.s.reconcile(a)?;
        let settled = self.s.settlement(a,&mail.operation)?;
        if mail.tools && settled.is_none() { self.callback(a,mail)?; }
        Ok(settled)
    }

    fn callback(&self, a: &Attempt, mail: &Mail) -> Result<()> {
        let poll = json!({"method":"mail_poll","operation_id":mail.operation});
        let (reply,_,_) = self.s.bounded_exchange(a,poll,None,None)?;
        let pending = reply.get("callback").ok_or_else(recovery)?;
        if reply.as_object().is_none_or(|m| m.len()!=1) { return Err(recovery()); }
        if pending.is_null() { return Ok(()); }
        if pending.as_object().is_none_or(|m| m.len()!=4)
            || pending["operation_id"] != mail.operation
            || pending["sequence"].as_u64().is_none_or(|v| v==0)
        {
            return Err(recovery());
        }
        let actor = ipc::owner(self.bot);
        let call = super::CardCall { actor:&actor, attempt:a, operation:&mail.operation,
            call_id:pending["call_id"].as_str().ok_or_else(recovery)? };
        let request = super::Request::parse(&pending["request"])?;
        let result = match self.s.orchestration(&call,&request) {
            Ok(data) => json!({"data":data}),
            Err(e) if matches!(e.code,"invalid_request" | "operation_conflict" | "frame_too_large") =>
                json!({"error":e.code}),
            Err(e) => return Err(e),
        };
        #[cfg(test)]
        if request.value()["action"]=="reply" && tests::DROP_FIRST_REPLY.replace(false) {
            tests::inspect_live_reply(self.s,&call);
            return Ok(());
        }
        self.s.host.lifecycle(|t| self.verify(t,mail))?;
        let answer = json!({"method":"mail_answer","operation_id":mail.operation,
            "call_id":call.call_id,"sequence":pending["sequence"],"result":result});
        let (ack,_,_) = self.s.bounded_exchange(a,answer,None,None)?;
        if ack != json!({"accepted":true}) { return Err(recovery()); }
        Ok(())
    }

    fn complete(&self, a: &Attempt, mail: &mut Mail, raw: &str) -> Result<Value> {
        let (key,_) = self.s.credentials(a)?;
        let receipt = self.s.receipt_for_event(a,&mail.operation,&key)?;
        if receipt["status"] != "accepted" { return Err(recovery()); }
        let recorded = waing_bots_wire::canonical(&receipt);
        let reply = ipc::chat::reply(raw).ok();
        let state = if reply.is_some() {
            "settled"
        } else if raw == "cancelled"
            || serde_json::from_str::<Value>(raw).is_ok_and(|v| v["cancelled"] == true) {
            "canceled"
        } else {
            "failed"
        };
        let first = mail.state == "dispatching" && mail.receipt.is_none();
        if !first && (mail.state != state || mail.receipt.as_ref() != Some(&recorded)) {
            return Err(recovery());
        }
        self.s.host.lifecycle(|t| self.verify(t,mail))?;
        self.s.host.chats(self.bot,Audience::Owner).finish(self.session,&mail.operation,
            &json!({"panel_reply":reply}).to_string())?;
        if first { self.transition(mail,state,Some(recorded))?; }
        self.s.host.lifecycle(|t| self.verify(t,mail))?;
        let mut result = outcome(self.id,state);
        result["cursor"] = receipt["cursor"].clone();
        if let Some(text) = reply { result["reply"] = json!(text); }
        Ok(result)
    }
}

pub(super) fn deliver_with(s: &Supervisor, bot: &str, session: &str, id: &str, runner: &Path) -> Result<Value> {
    let host = &s.host;
    let slot = host.dispatch.reserve(&format!("mail:{id}")).map_err(|_| fault("host_busy"))?;
    let delivery = Delivery { s, bot, session, id };
    host.with_recovery(&format!("panel:{session}"), || {
        let mut mail = host.lifecycle(|t| {
            schema(t)?;
            load(t,bot,session,id)
        })?;
        if mail.checked { return Ok(outcome(id,"checked")); }
        if !slot.current() { return Err(denied()); }
        let tools = s.mail_tools(&mail.operation);
        if mail.state != "pending" && tools != mail.tools {
            return Err(fault("operation_conflict"));
        }
        host.check_bot_start(bot)?;
        let actor = ipc::owner(bot);
        let chats = host.chats(bot,Audience::Owner);
        let messages = chats.messages(session)?;
        let prior = messages.iter().find(|m| m.id == mail.operation);
        let sender = format!("bot:{}",mail.sender);
        if prior.is_some_and(|m| m.body["mail"] != true || m.body["sender"] != sender
            || m.body["text"] != mail.text) {
            return Err(fault("operation_conflict"));
        }
        let fresh = mail.state == "pending";
        if fresh && (prior.is_some() || mail.receipt.is_some()) {
            return Err(recovery());
        }
        if matches!(mail.state.as_str(), "pending" | "reserved") && messages.iter().any(|m|
            m.id != mail.operation && matches!(m.state.as_str(), "claimed" | "queued")) {
            return Err(fault("session_busy"));
        }
        let exists = host.lifecycle(|t| {
            delivery.verify(t,&mail)?;
            t.query_row("SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=?)",
                [session], |r| r.get::<_,bool>(0)).map_err(db)
        })?;
        if !exists && (!matches!(mail.state.as_str(), "pending" | "reserved") || !messages.is_empty()) {
            return Err(recovery());
        }
        // Tool selection changes the signed payload. Pin it before forming a
        // request, including when attaching to an existing chat.
        if fresh && tools { delivery.transition(&mut mail,"reserved",None)?; }
        let mut child = None;
        let a = if exists {
            s.attach(session)?
        } else {
            // A check can still win before this conditional reservation.
            // Reserved means no call to admit has begun, even after a crash.
            if mail.state=="pending" { delivery.transition(&mut mail,"reserved",None)?; }
            let (a, launched) = s.launch_chat(runner,&actor,session)?;
            child = Some(Runner(launched));
            a
        };
        if a.generation != mail.generation { return Err(fault("chat_replaced")); }
        let request = ipc::chat::request(host,&a,&actor,&mail.operation,&mail.text)?;
        let state = match s.recovery_state(&a,&actor,&request) {
            Ok(state) => Some(state),
            Err(e) if e.code == "turn_missing" => None,
            Err(e) => return Err(e),
        };
        let send = match state {
            Some(RecoveryState::Settled { .. } | RecoveryState::Cancelled) => {
                let raw = s.settlement(&a,&mail.operation)?.ok_or_else(recovery)?;
                return delivery.complete(&a,&mut mail,&raw);
            }
            Some(RecoveryState::Accepted | RecoveryState::Running)
                if mail.state == "dispatching" && prior.is_some_and(|m| m.state == "claimed") => false,
            None if matches!(mail.state.as_str(), "pending" | "reserved") && mail.receipt.is_none() => true,
            Some(RecoveryState::Refused(_)) => return Err(fault("admission_refused")),
            _ => return Ok(outcome(id,"uncertain")),
        };
        let busy: bool = host.connection()?.query_row("SELECT EXISTS(SELECT 1 FROM engine_intents
            WHERE session=? AND generation=? AND receipt IS NULL AND refusal IS NULL)",
            params![session,a.generation], |r| r.get(0)).map_err(db)?;
        if busy { return Ok(outcome(id,"uncertain")); }
        if mail.state == "pending" { delivery.transition(&mut mail,"reserved",None)?; }
        host.lifecycle(|t| delivery.verify(t,&mail))?;
        if child.is_none() {
            match s.recover_detached(&a,runner) {
                Ok(launched) => child = Some(Runner(launched)),
                Err(e) if e.code == "session_busy" => {}
                Err(e) => return Err(e),
            }
        }
        let _child = child;
        if send {
            if !slot.current() { return Err(denied()); }
            delivery.transition(&mut mail,"dispatching",None)?;
            s.admit(&a,&actor,&request)?;
            #[cfg(test)]
            if tests::EXIT_AFTER_ADMISSION.get() { std::process::exit(73); }
        }
        let deadline = Instant::now() + Duration::from_secs(130);
        let mut changed = false;
        loop {
            match delivery.observe(&a,&mail) {
                Ok(Some(raw)) => return delivery.complete(&a,&mut mail,&raw),
                Ok(None) => {}
                // The model may settle between snapshot probes. Only read
                // again here. No admission or new process is attempted.
                Err(e) if e.code == "recovery_required" && !changed => changed = true,
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline { return Ok(outcome(id,"admitted")); }
            std::thread::sleep(Duration::from_millis(100));
        }
    })
}

#[cfg(test)]
mod tests;
