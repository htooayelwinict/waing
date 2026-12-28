//! Local status cards for authenticated, admitted chat turns. No card is an
//! owner message, a dispatch, an answer, or permission to apply an import.
use super::{db, fault, landing_text, secret_like, sha256, strict};
use crate::{Result, store::require_enabled, supervisor::{Attempt, Supervisor}};
use waing_bots_wire::Actor;
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;
mod import;

/// Supplied only by the host's authenticated local tool callback. Never build
/// the actor, operation, call id or attempt from a tool's JSON arguments.
pub struct CardCall<'a> {
    pub actor: &'a Actor,
    pub attempt: &'a Attempt,
    pub operation: &'a str,
    pub call_id: &'a str,
}

pub(crate) fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn denied() -> waing_bots_wire::Fault {
    fault("access_denied")
}

pub(crate) fn line(value: &Value, max: usize) -> Result<&str> {
    value.as_str().map(str::trim)
        .filter(|s| !s.is_empty() && landing_text(s, max) && !secret_like(s))
        .ok_or_else(invalid)
}

fn excluded_session(t: &Transaction, session: &str, bot: &str) -> Result<bool> {
    // A personal Item uses the chat id as its room. A group membership
    // (including a revoked one) can never turn this into a personal grant.
    if t.query_row(
        "SELECT EXISTS(SELECT 1 FROM rooms r WHERE r.id=?1 AND r.bot IS NOT ?2)
         OR EXISTS(SELECT 1 FROM members WHERE room=?1)
         OR EXISTS(SELECT 1 FROM posts WHERE room=?1)",
        params![session, bot], |row| row.get::<_, bool>(0),
    ).map_err(db)? {
        return Ok(true);
    }
    // Group threads and look-around runs install their tables lazily.
    for (table, column) in [
        ("group_threads", "room"), ("thread_members", "session"), ("look_runs", "session"),
    ] {
        let installed: bool = t.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
            [table], |r| r.get(0),
        ).map_err(db)?;
        if installed && t.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE {column}=?)"),
            [session], |r| r.get::<_, bool>(0),
        ).map_err(db)? {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Supervisor {
    /// The host verifies the receipt before entering the writer. The writer
    /// checks the same admission, principal, live claim and generation again.
    fn signed_turn(
        &self,
        t: &Transaction,
        call: &CardCall<'_>,
        receipt: &Value,
    ) -> Result<Value> {
        let actor = call.actor;
        let a = call.attempt;
        require_enabled(t, &actor.bot)?;
        let principal = json!([actor.host,actor.tenant,actor.bot,actor.person,actor.origin,actor.role]);
        let saved: Option<String> = t.query_row(
            "SELECT i.body FROM engine_intents i
             JOIN engine_attempts e ON e.session=i.session AND e.generation=i.generation
             JOIN engine_principals p ON p.session=i.session AND p.chat=1 AND p.preparing=0
             JOIN bot_chats c ON c.id=p.session AND c.bot=p.bot
             WHERE c.bot=?1 AND c.id=?2 AND c.viewer='owner' AND c.visible=1
               AND c.retired=0 AND c.background=0 AND c.linked=0 AND p.principal=?3
               AND e.epoch=?4 AND e.generation=?5 AND e.owner=?6 AND e.implementation=?7
               AND e.starting=0 AND i.op=?8 AND i.refusal IS NULL AND i.digest=?9
               AND i.receipt IS NOT NULL AND i.proof IS NOT NULL
               AND NOT EXISTS(SELECT 1 FROM engine_events v WHERE v.session=i.session
                 AND v.generation=i.generation AND v.op=i.op AND v.kind IN ('settled','cancelled'))",
            params![actor.bot,a.session,principal.to_string(),a.epoch,a.generation,self.host.instance,
                self.implementation(),call.operation,receipt["digest"].as_str().ok_or_else(denied)?],
            |row| row.get(0),
        ).optional().map_err(db)?;
        let body: Value = serde_json::from_str(&saved.ok_or_else(denied)?).map_err(|_| denied())?;
        let request = &body["request"];
        let digest = sha256(waing_bots_wire::canonical(&json!({
            "actor":actor, "request":request, "session":a.session,
        })).as_bytes());
        if body["method"] != "admit" || body["actor"] != json!(actor)
            || !matches!(request["method"].as_str(), Some("submit" | "queue" | "steer"))
            || request["target"] != actor.bot || request["operation_id"] != call.operation
            || request["generation"] != a.generation || receipt["digest"] != digest
            || excluded_session(t, &a.session, &actor.bot)?
        {
            return Err(denied());
        }
        Ok(request.clone())
    }

    /// Run host work in the same transaction that proves the active local
    /// turn. The caller cannot promote the Bot's personal scope to owner.
    pub(crate) fn with_card_turn<T>(
        &self,
        call: &CardCall<'_>,
        work: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        if call.operation.starts_with("mail-") {
            return Err(denied());
        }
        self.with_signed_turn(call, |t, admitted| {
            if let Some(binding) = &self.board {
                binding.verify(t, call, admitted)?;
            }
            let owner: bool = t.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_chat_messages m WHERE m.session=?1
                   AND m.bot=?2 AND m.viewer='owner' AND m.id=?3 AND m.state='claimed'
                   AND json_extract(m.body,'$.sender')='owner'
                   AND NOT json_extract(m.body,'$.connector') AND NOT json_extract(m.body,'$.claim')
                   AND NOT json_extract(m.body,'$.mail') AND json_extract(m.body,'$.text')=?4)
                 OR EXISTS(SELECT 1 FROM bot_first_run f WHERE f.home=?1 AND f.bot=?2
                   AND f.operation=?3 AND f.state IN ('pending','accepted') AND f.done=0
                   AND f.message=?4)",
                params![call.attempt.session,call.actor.bot,call.operation,admitted["payload"].as_str()],
                |row| row.get(0),
            ).map_err(db)?;
            if !owner { return Err(denied()); }
            work(t)
        })
    }

    /// A mail turn has no general card authority. Its only entry point
    /// rechecks the addressed delivery and applies its restricted action.
    pub(crate) fn mail_orchestration(
        &self, call: &CardCall<'_>, request: &waing_bots_wire::orchestration::Request, op: &str,
    ) -> Result<Value> {
        self.with_signed_turn(call, |t, admitted| {
            crate::orchestration::dispatch_mail(t, call, admitted, request, op)
        })
    }

    fn with_signed_turn<T>(
        &self,
        call: &CardCall<'_>,
        work: impl FnOnce(&Transaction<'_>, &Value) -> Result<T>,
    ) -> Result<T> {
        if call.call_id.trim().is_empty() || call.call_id.len() > 128
            || call.call_id.chars().any(char::is_control)
        {
            return Err(invalid());
        }
        let a = call.attempt;
        let bot = &call.actor.bot;
        self.host.bot_status(call.actor)?;
        self.host.check_bot_start(bot)?;
        let (key, _) = self.credentials(a)?;
        let receipt = self.receipt_for_event(a, call.operation, &key)?;
        if receipt["status"] != "accepted" {
            return Err(denied());
        }
        self.host.lifecycle(|t| {
            let admitted = self.signed_turn(t, call, &receipt)?;
            work(t, &admitted)
        })
    }

    pub(crate) fn append_card(
        &self,
        call: &CardCall<'_>,
        presentation: &str,
        input: &Value,
        build: impl FnOnce(&Transaction, &str) -> Result<Option<Value>>,
    ) -> Result<Option<Value>> {
        let a = call.attempt;
        let bot = &call.actor.bot;
        let key = sha256(waing_bots_wire::canonical(&json!([
            bot, a.session, a.generation, call.operation, call.call_id,
        ])).as_bytes());
        let id = format!("status:{key}");
        // Replays keep the original host-generated time, mascot and offer id.
        let fingerprint = Sha256::digest(
            waing_bots_wire::canonical(&json!([presentation,input])).as_bytes(),
        ).to_vec();
        self.with_card_turn(call, |t| {
            let prior: Option<(String, bool)> = t.query_row(
                "SELECT body,session=?3 AND state='status' AND fingerprint=?4
                 FROM bot_chat_messages WHERE bot=?1 AND viewer='owner' AND id=?2",
                params![bot,id,a.session,fingerprint], |r| Ok((r.get(0)?,r.get(1)?)),
            ).optional().map_err(db)?;
            if let Some((body, same)) = prior {
                if !same {
                    return Err(fault("operation_conflict"));
                }
                return serde_json::from_str(&body).map(Some).map_err(|_| fault("storage_error"));
            }
            let Some(body) = build(t, &key)? else { return Ok(None) };
            let raw = waing_bots_wire::canonical(&body);
            if raw.len() > waing_bots_wire::MAX_BODY {
                return Err(fault("frame_too_large"));
            }
            t.execute(
                "INSERT INTO bot_chat_messages(bot,viewer,session,id,position,body,fingerprint,state,instance)
                 VALUES(?1,'owner',?2,?3,(SELECT coalesce(max(position),0)+1 FROM bot_chat_messages
                 WHERE session=?2),?4,?5,'status',?6)",
                params![bot,a.session,id,raw,fingerprint,self.host.instance],
            ).map_err(db)?;
            t.execute("UPDATE bot_chats SET unread=1 WHERE id=?", [&a.session]).map_err(db)?;
            Ok(Some(body))
        })
    }
}
