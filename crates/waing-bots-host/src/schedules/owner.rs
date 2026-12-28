//! Local owner definitions and immutable run targets. Only rows in this
//! projection belong to the owner panel. Connector rules share the recurrence
//! engine and history allocator but never grant access through these tables.
use super::{Admission, DAY, MINUTE, Rule, Saved, schema, store_at};
use crate::{Host, Result, fault, groups::{db, secret_like}, session_adapter::EXECUTOR,
    store::{require_enabled, require_switch}};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub(crate) mod execution;
pub mod runtime;

fn tables(t: &Transaction) -> Result<()> {
    schema(t)?;
    t.execute_batch("
        CREATE TABLE IF NOT EXISTS owner_schedules(
            id TEXT PRIMARY KEY, bot TEXT NOT NULL, definition TEXT NOT NULL,
            request_key TEXT, digest BLOB NOT NULL, consumed INTEGER NOT NULL DEFAULT 0,
            UNIQUE(bot,request_key));
        CREATE TABLE IF NOT EXISTS owner_schedule_runs(
            run INTEGER PRIMARY KEY, bot TEXT NOT NULL, rule TEXT NOT NULL, session TEXT,
            snapshot TEXT NOT NULL, created INTEGER NOT NULL, kind TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS owner_schedule_history ON owner_schedule_runs(bot,rule,run);
        CREATE TABLE IF NOT EXISTS owner_schedule_execution(
            run INTEGER PRIMARY KEY, binding TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS remove_schedule_execution AFTER DELETE ON owner_schedule_runs BEGIN
            DELETE FROM owner_schedule_execution WHERE run=OLD.run;
        END;
        CREATE TRIGGER IF NOT EXISTS remove_bot_schedules AFTER DELETE ON bots BEGIN
            UPDATE histories SET canceled=1 WHERE id IN
                (SELECT run FROM owner_schedule_runs WHERE bot=OLD.id)
                AND seq IS NULL AND id NOT IN (SELECT run FROM run_results);
            DELETE FROM owner_schedule_runs WHERE bot=OLD.id;
            DELETE FROM automations WHERE id IN (SELECT id FROM owner_schedules WHERE bot=OLD.id);
            DELETE FROM owner_schedules WHERE bot=OLD.id;
        END;").map_err(db)
}

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn missing() -> waing_bots_wire::Fault { fault("not_found") }

fn installed(db_handle: &rusqlite::Connection) -> Result<bool> {
    db_handle.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='owner_schedules')",
        [], |r| r.get(0)).map_err(db)
}

pub(super) fn belongs_to_panel(t: &Transaction, rule: &str) -> Result<bool> {
    if rule.len() != 32 || !rule.bytes().all(|b| b.is_ascii_hexdigit()) || !installed(t)? {
        return Ok(false);
    }
    t.query_row("SELECT EXISTS(SELECT 1 FROM owner_schedules WHERE id=?)",
        [rule], |r| r.get(0)).map_err(db)
}

pub(super) fn require_separate_rule(t: &Transaction, rule: &str) -> Result<()> {
    if belongs_to_panel(t,rule)? {
        return Err(fault("invalid_rule"));
    }
    Ok(())
}

fn text(v: &Value, max: usize) -> Result<&str> {
    v.as_str().filter(|s| !s.trim().is_empty() && s.len() <= max && !s.contains('\0')
        && !secret_like(s)).ok_or_else(invalid)
}

fn operation(v: &Value) -> Result<&str> {
    let key = text(v, waing_bots_wire::MAX_OPERATION_ID_BYTES)?;
    waing_core::OperationId::new(key).map_err(|_| invalid())?;
    Ok(key)
}

fn number(v: &Value) -> Result<i64> {
    v.as_str().and_then(|s| s.parse::<i64>().ok().filter(|n| *n > 0 && n.to_string() == s))
        .ok_or_else(invalid)
}

fn read(t: &Transaction, bot: &str, id: &str) -> Result<Value> {
    let (body, next): (String, Option<i64>) = t.query_row(
        "SELECT o.definition,a.next FROM owner_schedules o JOIN automations a ON o.id=a.id
         WHERE o.bot=? AND o.id=? AND o.consumed=0", [bot,id],
        |r| Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?.ok_or_else(missing)?;
    let mut d: Value = serde_json::from_str(&body).map_err(|_| fault("storage_error"))?;
    d["nextRunAt"] = json!(next);
    Ok(d)
}

// A named chat must still be the owner's active chat at admission. An
// unspecified home follows the current home until the reservation pins it.
fn target(t: &Transaction, bot: &str, v: &Value, reserve: bool) -> Result<Option<String>> {
    if v.as_object().is_none_or(|m| m.keys().any(|k| !matches!(k.as_str(),
        "botId" | "runsIn" | "resultsTo" | "chat" | "letBotReact")))
        || v["botId"] != bot || !matches!(v["runsIn"].as_str(), Some("chat" | "new"))
        || !matches!(v["resultsTo"].as_str(), Some("chat" | "none"))
        || v.get("letBotReact").is_some_and(|x| !x.is_boolean() || v["resultsTo"] != "chat")
    {
        return Err(invalid());
    }
    let home = crate::chats::owner_home(t, bot)?;
    let session = if let Some(chat) = v.get("chat") {
        if v["runsIn"] != "chat" || chat.as_object().is_none_or(|m| m.len() != 1) {
            return Err(invalid());
        }
        text(&chat["sessionId"], 128)?.to_owned()
    } else if reserve && (v["runsIn"] == "chat" || v["resultsTo"] == "chat") {
        home.ok_or_else(|| fault("chat_missing"))?
    } else {
        return Ok(None);
    };
    let active: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=? AND viewer='owner'
         AND id=? AND agent=? AND retired=0 AND background=0 AND visible=1)",
        params![bot,session,EXECUTOR], |r| r.get(0)).map_err(db)?;
    if !active {
        return Err(fault("chat_missing"));
    }
    Ok(Some(session))
}

const EDITABLE: &[&str] = &["name","prompt","agentId","bot","enabled","timezone","clock",
    "rrule","dtstart","missedRunGraceMinutes","once"];

fn save(t: &Transaction, bot: &str, q: &Value, id: Option<&str>, now: i64) -> Result<Value> {
    let creation = q.get("creationKey").map(operation).transpose()?;
    let digest = Sha256::digest(waing_bots_wire::canonical(q).as_bytes()).to_vec();
    if let Some(key) = creation && let Some((old, same)) = t.query_row(
        "SELECT id,digest=? FROM owner_schedules WHERE bot=? AND request_key=?",
        params![digest,bot,key], |r| Ok((r.get::<_,String>(0)?,r.get::<_,bool>(1)?)))
        .optional().map_err(db)?
    {
        if !same { return Err(fault("operation_conflict")); }
        return read(t,bot,&old);
    }
    let (id, mut d, updates, saved) = if let Some(id) = id {
        let d = read(t,bot,id)?;
        if q.get("revision").is_some_and(|rev| rev != &d["revision"]) {
            return Err(fault("stale_revision"));
        }
        let updates = &q["updates"];
        if updates.as_object().is_none_or(|m| m.is_empty()
            || m.keys().any(|k| !EDITABLE.contains(&k.as_str())))
        {
            return Err(invalid());
        }
        (id.to_owned(), d, updates, Saved::read(t,id)?)
    } else {
        let id: String = t.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0)).map_err(db)?;
        let d = json!({"id":id,"createdAt":now,"revision":0,"enabled":true,"dtstart":now,"clock":false,
            "missedRunGraceMinutes":720,"missedRunPolicy":"run_once_within_grace",
            "bot":{"botId":bot,"runsIn":"chat","resultsTo":"chat"},"agentId":EXECUTOR,
            "schedulerOwner":"local_host_service","executionTargetType":"local"});
        (id, d, q, None)
    };
    for &k in EDITABLE {
        if let Some(value) = updates.get(k) {
            d[k] = value.clone();
        }
    }
    let name = text(&d["name"], 256)?.trim().to_owned();
    if name.chars().any(char::is_control) || d["agentId"] != EXECUTOR || !d["clock"].is_boolean() {
        return Err(invalid());
    }
    text(&d["prompt"], 8192)?;
    d["name"] = json!(name);
    d["updatedAt"] = json!(now);
    d["revision"] = json!(d["revision"].as_i64().ok_or_else(invalid)? + 1);
    if updates.get("bot").is_some() || saved.is_none() {
        target(t,bot,&d["bot"],false)?;
    }
    let start = d["dtstart"].as_i64().filter(|t| (0..=253_402_300_799_999).contains(t)).ok_or_else(invalid)?;
    let grace = d["missedRunGraceMinutes"].as_i64().filter(|g| *g > 0)
        .and_then(|g| g.checked_mul(MINUTE)).ok_or_else(invalid)?;
    let zone = d.get("timezone").map(|v| text(v,128)).transpose()?;
    let enabled = d["enabled"].as_bool().ok_or_else(invalid)?;
    let deadline = if let Some(once) = d.get("once") {
        let created = d["createdAt"].as_i64().ok_or_else(invalid)?;
        let by = once["by"].as_i64().filter(|by| *by > created && *by <= created + 360 * DAY)
            .ok_or_else(invalid)?;
        if once.as_object().is_none_or(|m| m.len() != 1) || d.get("rrule").is_some() {
            return Err(invalid());
        }
        Some(by)
    } else { None };
    let schedule = if deadline.is_some() { None } else { Some(text(&d["rrule"], 512)?) };
    store_at(t, &Rule { id:&id, schedule, zone, grace, enabled }, now, start, saved.as_ref())?;
    if let Some(by) = deadline {
        t.execute("UPDATE automations SET next=? WHERE id=?", params![by,id]).map_err(db)?;
    }
    t.execute("INSERT INTO owner_schedules(id,bot,definition,request_key,digest)
        VALUES(?,?,?,?,?) ON CONFLICT(id) DO UPDATE SET definition=excluded.definition",
        params![id,bot,d.to_string(),creation,digest]).map_err(db)?;
    read(t,bot,&id)
}

fn snapshot(t: &Transaction, bot: &str, d: &Value, run: i64, now: i64, kind: &str) -> Result<()> {
    let session = target(t, bot, &d["bot"], true)?;
    let mut pinned=d.clone();
    if let Some(chat)=&session {
        pinned["chatGeneration"]=json!(execution::generation(t,chat)?.unwrap_or(1));
    }
    t.execute("INSERT INTO owner_schedule_runs(run,bot,rule,session,snapshot,created,kind)
               VALUES(?,?,?,?,?,?,?)",
        params![run,bot,d["id"].as_str(),session,pinned.to_string(),now,kind]).map_err(db)?;
    Ok(())
}

fn run(t: &Transaction, bot: &str, id: Option<&str>, n: i64) -> Result<Value> {
    t.query_row(
        "SELECT h.rule,h.latest,h.canceled,r.session,r.created,r.kind,s.status,s.error,
            (SELECT count(*) FROM events WHERE run=h.id),json_extract(r.snapshot,'$.revision')
         FROM owner_schedule_runs r JOIN histories h ON r.run=h.id AND r.rule=h.rule
         LEFT JOIN run_results s ON s.run=h.id
         WHERE r.bot=?1 AND (?2 IS NULL OR r.rule=?2) AND r.run=?3",
        params![bot,id,n], |r| {
            let canceled = r.get::<_,bool>(2)?;
            let status: Option<String> = r.get(6)?;
            let error: Option<String> = r.get(7)?;
            Ok(json!({"id":n.to_string(),"automationId":r.get::<_,String>(0)?,
                "scheduledFor":r.get::<_,i64>(1)?,"sessionId":r.get::<_,Option<String>>(3)?,
                "createdAt":r.get::<_,i64>(4)?, "trigger":r.get::<_,String>(5)?,
                "occurrenceCount":r.get::<_,i64>(8)?.max(1),"revision":r.get::<_,i64>(9)?,
                "status":if canceled { "dispatch_failed" } else { status.as_deref().unwrap_or("pending") },
                "error":if canceled { Some("runCancelled") } else { error.as_deref() }}))
        }).optional().map_err(db)?.ok_or_else(|| fault("run_not_found"))
}

fn page(t: &Transaction, bot: &str, q: &Value, definitions: bool) -> Result<Value> {
    let limit = q.get("limit").map_or(Ok(25), |v|
        v.as_i64().filter(|n| (1..=100).contains(n)).ok_or_else(invalid))?;
    let before = q.get("cursor").map(number).transpose()?.unwrap_or(i64::MAX);
    let rule = q["automationId"].as_str();
    let sql = if definitions {
        "SELECT rowid,id FROM owner_schedules WHERE bot=?1 AND consumed=0 AND rowid<?2
         ORDER BY rowid DESC LIMIT ?4"
    } else {
        "SELECT run,rule FROM owner_schedule_runs WHERE bot=?1 AND run<?2
         AND (?3 IS NULL OR rule=?3) ORDER BY run DESC LIMIT ?4"
    };
    let rows: Vec<(i64,String)> = t.prepare(sql).and_then(|mut s|
        s.query_map(params![bot,before,rule,limit+1], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
        .map_err(db)?;
    let mut bytes = 0;
    let mut items = vec![];
    let mut cursor = None;
    let mut last = before;
    for (index,id) in rows {
        let item = if definitions { read(t,bot,&id)? } else { run(t,bot,Some(&id),index)? };
        bytes += item.to_string().len();
        if items.len() == limit as usize || bytes > waing_bots_wire::MAX_BODY / 2 {
            cursor = Some(last.to_string());
            break;
        }
        items.push(item);
        last = index;
    }
    Ok(if definitions { json!({"automations":items,"nextCursor":cursor}) }
        else { json!({"runs":items,"nextCursor":cursor}) })
}

// Only cancel the scoped reservation. This neither interrupts the agent nor
// changes a result that already won the race.
fn cancel(t: &Transaction, bot: &str, id: &str, n: Option<i64>) -> Result<()> {
    t.execute("UPDATE histories SET canceled=1 WHERE rule=?1 AND seq IS NULL
        AND (?3 IS NULL OR id=?3) AND id NOT IN (SELECT run FROM run_results)
        AND id IN (SELECT run FROM owner_schedule_runs WHERE bot=?2 AND rule=?1)",
        params![id,bot,n]).map_err(db)?;
    Ok(())
}

pub(crate) fn apply(host: &Host, bot: &str, action: &str, q: &Value, now: i64) -> Result<Value> {
    host.lifecycle(|t| {
        require_switch(t)?;
        tables(t)?;
        let id = || q["id"].as_str().ok_or_else(invalid);
        let definition = |d: Value| Ok(json!({"automation":d,"owner":{"selector":{"kind":"self"}}}));
        match action {
            "list" => page(t,bot,q,true),
            "show" => definition(read(t,bot,id()?)?),
            "create" | "update" => {
                let previous = if action == "update" { Some(id()?) } else { None };
                definition(save(t,bot,q,previous,now)?)
            }
            "delete" => {
                let id = id()?;
                let d = read(t,bot,id)?;
                if q.get("revision").is_some_and(|rev| rev != &d["revision"]) {
                    return Err(fault("stale_revision"));
                }
                cancel(t,bot,id,None)?;
                t.execute("DELETE FROM owner_schedule_runs WHERE bot=? AND rule=?", [bot,id]).map_err(db)?;
                t.execute("DELETE FROM owner_schedules WHERE bot=? AND id=?", [bot,id]).map_err(db)?;
                t.execute("DELETE FROM automations WHERE id=?", [id]).map_err(db)?;
                Ok(json!({"deleted":true}))
            }
            "runNow" => {
                require_enabled(t,bot)?;
                let id = id()?;
                let d = read(t,bot,id)?;
                let op = operation(&q["operationId"])?;
                let n = match Host::reserve_manual(t,id,op,now,bot)? {
                    Admission::Launch(n) => {
                        snapshot(t,bot,&d,n,now,"manual")?;
                        n
                    }
                    Admission::Known(n) => n,
                    _ => return Err(fault("storage_error")),
                };
                Ok(json!({"run":run(t,bot,Some(id),n)?}))
            }
            "runs" if q.get("runId").is_none() => page(t,bot,q,false),
            "runs" | "cancelRun" => {
                let id = q["automationId"].as_str().ok_or_else(invalid)?;
                let n = number(&q["runId"])?;
                if action == "cancelRun" {
                    cancel(t,bot,id,Some(n))?;
                }
                Ok(json!({"run":run(t,bot,Some(id),n)?}))
            }
            _ => Err(invalid()),
        }
    })
}

pub(crate) fn webhook_rule(t: &Transaction, bot: &str, id: &str) -> Result<bool> {
    tables(t)?;
    let definition = read(t,bot,id)?;
    Ok(definition["enabled"] == true)
}

/// Preflight one destination while selecting a fanout. The hook was installed
/// against this projection, but the schedule or its chat may no longer exist.
/// The reservation still checks the current definition in this transaction.
pub(crate) fn webhook_ready(t:&Transaction, bot:&str, id:&str, now:i64) -> Result<bool> {
    let d = match read(t,bot,id) {
        Err(e) if e.code=="not_found" => return Ok(false),
        result => result?,
    };
    if d["enabled"]!=true || d["once"]["by"].as_i64().is_some_and(|by| by<=now) {
        return Ok(false);
    }
    match target(t,bot,&d["bot"],true) {
        Ok(_) => Ok(true),
        Err(e) if e.code=="chat_missing" => Ok(false),
        Err(e) => Err(e),
    }
}

/// The verified caller commits its own call receipt and this reservation
/// together. The same event may start a different automation independently.
pub(crate) fn webhook_trigger(t: &Transaction, bot: &str, id: &str, call_id: &str,
    subject: Option<&str>, now: i64) -> Result<i64>
{
    require_enabled(t,bot)?;
    if !webhook_rule(t,bot,id)? || call_id.trim().is_empty() {
        return Err(fault("admission_refused"));
    }
    if let Some(run) = super::event_run(t,id,call_id)? {
        return Ok(run);
    }
    let d = read(t,bot,id)?;
    let by = d["once"]["by"].as_i64();
    if by.is_some_and(|at| at <= now) { return Err(fault("admission_refused")); }
    let (run,fresh) = super::record(t,super::Event { rule:id,key:call_id,subject,at:now },None)?;
    if fresh {
        snapshot(t,bot,&d,run,now,"event")?;
    }
    if by.is_some() { consume_wait(t,bot,id)?; }
    Ok(run)
}

fn consume_wait(t: &Transaction, bot: &str, id: &str) -> Result<()> {
    t.execute("UPDATE owner_schedules SET consumed=1 WHERE id=? AND bot=?", [id,bot]).map_err(db)?;
    t.execute("UPDATE automations SET enabled=0,next=NULL WHERE id=?", [id]).map_err(db)?;
    Ok(())
}

fn due(t: &Transaction, bot: &str, id: &str, now: i64) -> Result<Option<i64>> {
    require_enabled(t,bot)?;
    let d = read(t,bot,id)?;
    if d["clock"] != true || d["enabled"] != true
        || d["nextRunAt"].as_i64().is_none_or(|next| next > now)
    {
        return Ok(None);
    }
    let n = if let Some(at) = d["once"]["by"].as_i64() {
        // Spending the wait and reserving its only scheduled occurrence are
        // one commit. A failed target check rolls back both.
        consume_wait(t,bot,id)?;
        t.execute("INSERT INTO histories(rule,latest) VALUES(?,?)", params![id,at]).map_err(db)?;
        t.last_insert_rowid()
    } else {
        match Host::reserve_due(t,id,now)? {
            Admission::Launch(n) => n,
            Admission::Missed(n) => {
                snapshot(t,bot,&d,n,now,"scheduled")?;
                return Ok(None);
            }
            _ => return Ok(None),
        }
    };
    snapshot(t,bot,&d,n,now,"scheduled")?;
    Ok(Some(n))
}

impl Host {
    /// Do not install any schedule tables for a profile that never opted in.
    pub(crate) fn owner_schedule_wake(&self) -> Result<Option<i64>> {
        let db_handle = self.connection()?;
        if !installed(&db_handle)? {
            return Ok(None);
        }
        db_handle.query_row(
            "SELECT min(a.next) FROM owner_schedules o JOIN automations a ON a.id=o.id
             WHERE o.consumed=0 AND a.enabled=1 AND json_type(o.definition,'$.clock')='true'",
            [], |r| r.get(0)).map_err(db)
    }

    /// Reserve due local occurrences. Only the authenticated host clock calls
    /// this path. It never starts a turn or records a delivery.
    pub fn reserve_due_schedules(&self, now: i64) -> Result<Vec<i64>> {
        let candidates: Vec<(String,String)> = self.lifecycle(|t| {
            tables(t)?;
            t.prepare("SELECT o.bot,o.id FROM owner_schedules o JOIN automations a ON a.id=o.id
                       WHERE o.consumed=0 AND a.enabled=1 AND a.next<=?
                       AND json_type(o.definition,'$.clock')='true' ORDER BY a.next,o.id")
                .and_then(|mut s| s.query_map([now], |r| Ok((r.get(0)?,r.get(1)?)))?.collect())
                .map_err(db)
        })?;
        let mut runs = vec![];
        for (bot,id) in candidates {
            let result = self.with_recovery(&format!("owner-schedules:{bot}"), || {
                self.check_bot_start(&bot)?;
                if self.configured_bot_launch(&bot)?.is_some_and(|l| l.agent != EXECUTOR) {
                    return Ok(None);
                }
                self.lifecycle(|t| due(t,&bot,&id,now))
            });
            match result {
                Ok(Some(n)) => runs.push(n),
                Ok(None) => {}
                Err(e) if matches!(e.code, "bot_missing" | "bot_paused" | "bots_disabled"
                    | "home_conflict" | "chat_missing" | "session_busy" | "not_found") => {}
                Err(e) => return Err(e),
            }
        }
        Ok(runs)
    }
}
