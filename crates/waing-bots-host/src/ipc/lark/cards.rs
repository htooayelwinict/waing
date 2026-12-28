//! Card identity is a provider receipt bound to one admitted reply. A tap
//! cannot select a prompt, a turn or a person by its button label.
use super::*;
use crate::{groups::member_grant, items::Prompt, outbox::record_of, provider_routing::stream};
use waing_bots_transport::{Provider, Sent, lark::{CardAction, Choice}};
use sha2::{Digest, Sha256};

fn check(t: &Transaction, e: &Event) -> Result<()> {
    if e.actor.origin != "lark" || e.account != e.installation || e.actor.tenant != e.account {
        return Err(denied());
    }
    active(t,&e.actor.bot,e.installation)
}

fn chat(thread: &str) -> &str {
    thread.split_once('/').map_or(thread, |(id,_)| id)
}

pub(crate) fn bound(host: &Host, e: &Event) -> Result<bool> {
    if !e.thread.contains('/') { return Ok(false); }
    host.records(|t| {
        check(t,e)?;
        t.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_replies r
             JOIN lark_apps a ON a.app=?1 AND a.bot=r.bot AND a.groups_state='active'
             JOIN rooms room ON room.id=r.room AND room.bot=r.bot AND r.seq>room.cutoff
             JOIN posts p ON p.room=r.room AND p.seq=r.seq AND p.withdrawn=0
             JOIN members m ON m.room=r.room AND m.actor=r.person AND m.active=1 AND m.epoch=r.grant_revision
             WHERE r.stream=?2 AND r.room=?3 AND r.thread=?4 AND r.source IS NOT NULL
             AND r.state NOT IN ('failed','denied','expired','refused'))",
            params![e.installation,stream(e),e.room,e.thread],|r| r.get(0)).map_err(db)
    })
}

fn opted_in(t: &Transaction, e: &Event) -> Result<bool> {
    check(t,e)?;
    t.query_row("SELECT status_cards FROM lark_apps WHERE app=?", [e.installation],
        |r| r.get(0)).map_err(db)
}

fn reserve(t: &Transaction, e: &Event, kind: &str) -> Result<bool> {
    t.execute("INSERT OR IGNORE INTO lark_effects VALUES(?,?,?)",
        params![e.installation,e.key(),kind]).map(|n| n==1).map_err(db)
}

pub(super) fn take_notice(host: &Host, e: &Event, paused: bool, now: i64) -> Result<bool> {
    host.with_tables(TABLES, |t| {
        check(t,e)?;
        t.execute("INSERT INTO lark_notices VALUES(?,?,?,?,?) ON CONFLICT(app,chat,actor,paused)
            DO UPDATE SET sent=excluded.sent WHERE sent<=excluded.sent-3600000",
            params![e.installation,chat(e.thread),e.actor.person,paused,now]).map(|n| n==1).map_err(db)
    })
}

/// Called only after the stream has committed its refusal.
pub(crate) fn observe(host: &Host, provider: &impl Provider, e: &Event, now: i64) -> Result<bool> {
    if e.actor.person.is_empty() || e.actor.grant_revision != 0 || provider.account()!=e.account
        || e.expires <= now
    {
        return Ok(false);
    }
    let eligible = host.records(|t| {
        if !opted_in(t,e)? || !crate::outbox::sharing_on(t)?
            || member_grant(t,e.room,&e.actor.person)?.is_some()
        {
            return Ok(false);
        }
        reserve(t,e,"notice")
    })?;
    Ok(eligible && take_notice(host,e,false,now)?)
}

fn button(label: &str, value: Value) -> Value {
    json!({"tag":"button","type":"default","text":{"tag":"plain_text","content":label},
        "behaviors":[{"type":"callback","value":value}]})
}

fn card(elements: Vec<Value>) -> Value {
    json!({"schema":"2.0","body":{"elements":elements}})
}

pub(crate) fn prompt_card(group: bool, raised_by_host: bool, id: &str, title: &str,
    choices: &[(&str,&str)]) -> Value
{
    if group && raised_by_host {
        return card(vec![json!({"tag":"markdown","content":"Needs attention in Waing."})]);
    }
    let mut rows = vec![json!({"tag":"markdown","content":title})];
    for &(option,label) in choices {
        rows.push(button(label,json!({"action":"answer","promptId":id,"optionId":option})));
    }
    card(rows)
}

fn bind(host: &Host, e: &Event, message: &str, prompt: Option<&Prompt>, options: &[&str]) -> Result<()> {
    host.records(|t| {
        check(t,e)?;
        if !e.authorized(t,e)? || message.is_empty() { return Err(denied()); }
        let reply = record_of(t,e)?.ok_or_else(denied)?;
        if let Some(p) = prompt {
            let valid: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM prompts WHERE id=? AND room=?
                AND session=? AND generation=? AND policy=? AND args=? AND expires=?
                AND actor IS NULL AND retired=0 AND used=0)",
                params![p.id,e.room,p.session,p.generation,p.policy,p.arguments,p.expires],
                |r| r.get(0)).map_err(db)?;
            if !valid || p.room!=e.room || options.is_empty() { return Err(denied()); }
        }
        t.execute("INSERT INTO lark_cards(app,message,stream,reply,thread,room,prompt,options,
            generation,policy,session,expires) VALUES(?,?,?,?,?,?,?,?,?,?,?,?)",
            params![e.installation,message,stream(e),reply.id,e.thread,e.room,prompt.map(|p| p.id),
                json!(options).to_string(),prompt.map(|p| p.generation),prompt.map(|p| p.policy),
                prompt.map(|p| p.session),prompt.map_or(e.expires,|p| p.expires)]).map_err(db)?;
        Ok(())
    })
}

pub(super) fn bind_status(host: &Host, e: &Event, message: &str) -> Result<()> {
    bind(host,e,message,None,&[])
}

pub(crate) fn bind_prompt(host: &Host, e: &Event, message: &str, p: &Prompt,
    raised_by_host: bool, options: &[&str]) -> Result<()>
{
    if raised_by_host && e.thread.contains('/') { return Err(denied()); }
    bind(host,e,message,Some(p),options)
}

pub(crate) fn status(host: &Host, provider: &mut impl Provider, e: &Event) -> Result<()> {
    if provider.account()!=e.account || provider.installation()!=e.installation {
        return Err(denied());
    }
    let offer = host.records(|t| {
        if !opted_in(t,e)? || !e.authorized(t,e)? || record_of(t,e)?.is_none() {
            return Ok(false);
        }
        reserve(t,e,"status")
    })?;
    if !offer { return Ok(()); }
    let status = card(vec![
        json!({"tag":"markdown","content":"Working…"}),
        button("Stop",json!({"action":"stop","externalId":format!("{}:{}",e.installation,e.thread)})),
    ]);
    let uuid = format!("{:x}",Sha256::digest(format!("status:{}",e.key())));
    if let Sent::Accepted(message) = provider.lark_send_card(e.thread,&status,&uuid[..32]) {
        bind_status(host,e,&message)?;
    }
    Ok(())
}

pub(crate) fn tap(host: &Host, e: &Event, card: &CardAction, now: i64) -> Result<bool> {
    if e.thread!=card.chat || e.expires<=now { return Ok(false); }
    host.records(|t| {
        check(t,e)?;
        if !e.authorized(t,e)? { return Ok(false); }
        let row: Option<(i64,String,Option<String>)> = t.query_row(
            "SELECT c.reply,c.thread,c.prompt FROM lark_cards c
             JOIN lark_people u ON u.app=c.app AND u.open_id=?1 AND u.person=?2
             JOIN bot_replies r ON r.id=c.reply AND r.stream=c.stream AND r.room=c.room
             JOIN rooms room ON room.id=r.room AND room.bot=r.bot AND r.seq>room.cutoff
             JOIN members m ON m.room=r.room AND m.actor=r.person AND m.active=1 AND m.epoch=r.grant_revision
             JOIN posts p ON p.room=r.room AND p.seq=r.seq AND p.withdrawn=0
             WHERE c.app=?3 AND c.message=?4 AND c.room=?5 AND c.stream=?6 AND c.used=0
             AND c.expires>?7 AND r.expires>?7 AND r.state IN ('owed','answering','held')",
            params![card.operator,e.actor.person,e.installation,card.message,e.room,stream(e),now],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?;
        let Some((reply,thread,prompt)) = row else { return Ok(false); };
        if chat(&thread)!=card.chat { return Ok(false); }
        let changed = match (&card.choice,prompt) {
            (Choice::Stop{external_id},None) if external_id==&format!("{}:{thread}",e.installation) =>
                t.execute("UPDATE bot_replies SET state='failed',owner=NULL,text=NULL,reason='stopped'
                    WHERE id=? AND state IN ('owed','answering','held')", [reply]).map_err(db)?,
            (Choice::Answer{prompt_id,option_id},Some(id)) if prompt_id==&id => {
                let allowed: bool = t.query_row(
                    "SELECT EXISTS(SELECT 1 FROM lark_cards c,json_each(c.options) o
                     WHERE c.app=? AND c.message=? AND o.value=?)",
                    params![e.installation,card.message,option_id],|r| r.get(0)).map_err(db)?;
                if !allowed { return Ok(false); }
                let allow = match option_id.as_str() {
                    "approve" | "allow" => true,
                    "deny" | "reject" => false,
                    _ => return Ok(false),
                };
                t.execute("UPDATE prompts SET retired=NOT ?1,
                    actor=CASE WHEN ?1 THEN ?2 END,epoch=CASE WHEN ?1 THEN ?3 END
                    WHERE id=?4 AND actor IS NULL AND used=0 AND retired=0 AND expires>?5
                    AND EXISTS(SELECT 1 FROM lark_cards c WHERE c.app=?6 AND c.message=?7
                        AND c.prompt=prompts.id AND c.room=prompts.room AND c.session=prompts.session
                        AND c.policy=prompts.policy AND c.generation=prompts.generation AND c.expires=prompts.expires)",
                    params![allow,e.actor.person,e.actor.grant_revision,id,now,e.installation,card.message])
                    .map_err(db)?
            }
            _ => return Ok(false),
        };
        if changed==0 { return Ok(false); }
        t.execute("UPDATE lark_cards SET used=1 WHERE app=? AND message=?",
            params![e.installation,card.message]).map_err(db)?;
        Ok(true)
    })
}
