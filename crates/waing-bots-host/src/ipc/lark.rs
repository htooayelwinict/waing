//! Local Feishu/Lark setup. The owner can request setup and inspect public
//! state. Only the trusted provider process can attest to an installation.
//! App secrets, QR grants and pairing codes never enter this database.
use crate::{Host, Result, fault, groups::db, ingress::Event, store::{require_dispatch, require_switch}};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

mod cards;
pub(crate) use cards::{bound, observe, status, tap};
#[cfg(test)]
use cards::{bind_prompt, bind_status, prompt_card, take_notice};
#[cfg(test)]
mod tests;

const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS lark_apps(
        app TEXT PRIMARY KEY,bot TEXT NOT NULL,region TEXT NOT NULL,
        tenant TEXT,open_id TEXT,owner TEXT,enabled INTEGER NOT NULL DEFAULT 1,
        app_enabled INTEGER,groups_state TEXT NOT NULL DEFAULT 'unknown',
        status_cards INTEGER NOT NULL DEFAULT 0,removed INTEGER NOT NULL DEFAULT 0,
        ready INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS lark_qr(
        session TEXT PRIMARY KEY,bot TEXT NOT NULL,expires INTEGER NOT NULL,app TEXT,
        status_cards INTEGER NOT NULL DEFAULT 0);
    CREATE TABLE IF NOT EXISTS lark_people(
        app TEXT NOT NULL,open_id TEXT NOT NULL,person TEXT NOT NULL,PRIMARY KEY(app,open_id));
    CREATE TABLE IF NOT EXISTS lark_cards(
        app TEXT NOT NULL,message TEXT NOT NULL,stream TEXT NOT NULL,
        reply INTEGER NOT NULL,thread TEXT NOT NULL,room TEXT NOT NULL,prompt TEXT,
        options TEXT,generation INTEGER,policy INTEGER,session TEXT,expires INTEGER,
        used INTEGER NOT NULL DEFAULT 0,PRIMARY KEY(app,message));
    CREATE TABLE IF NOT EXISTS lark_effects(
        app TEXT NOT NULL,event TEXT NOT NULL,kind TEXT NOT NULL,
        PRIMARY KEY(app,event,kind));
    CREATE TABLE IF NOT EXISTS lark_notices(
        app TEXT NOT NULL,chat TEXT NOT NULL,actor TEXT NOT NULL,paused INTEGER NOT NULL,
        sent INTEGER NOT NULL,PRIMARY KEY(app,chat,actor,paused));
    CREATE TRIGGER IF NOT EXISTS remove_lark_bot AFTER DELETE ON bots BEGIN
        DELETE FROM lark_qr WHERE bot=OLD.id;
        UPDATE lark_apps SET removed=1 WHERE bot=OLD.id;
    END;
    CREATE TRIGGER IF NOT EXISTS remove_lark_app AFTER UPDATE OF removed ON lark_apps
    WHEN NEW.removed=1 BEGIN
        DELETE FROM lark_qr WHERE app=NEW.app;
        DELETE FROM lark_people WHERE app=NEW.app;
        DELETE FROM lark_cards WHERE app=NEW.app;
        DELETE FROM lark_notices WHERE app=NEW.app;
    END;";

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn denied() -> waing_bots_wire::Fault { fault("access_denied") }
fn public(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| (1..=256).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-')))
        .ok_or_else(invalid)
}
fn app_id(v: &Value) -> Result<&str> {
    let id = public(v)?;
    id.strip_prefix("cli_").filter(|s| s.len()==16 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .map(|_| id).ok_or_else(invalid)
}
fn region(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| matches!(*s,"feishu"|"lark")).ok_or_else(invalid)
}
fn optional(v: &Value, key: &str) -> Result<Option<bool>> {
    v.get(key).map(|b| b.as_bool().ok_or_else(invalid)).transpose()
}

/// Called by the explicit provider launch after transport validation. Read
/// only public, closed fields. A stale launch cannot undo a disconnect.
pub(crate) fn configure(host: &Host, bot: &str, p: &Value) -> Result<()> {
    let app = app_id(&p["app_id"])?;
    let domain = region(&p["region"])?;
    let tenant = public(&p["tenant"])?;
    let open = public(&p["bot_open_id"])?;
    let owner = p.get("owner_open_id").map(public).transpose()?;
    let enabled = optional(p,"enabled")?;
    let approved = optional(p,"app_enabled")?;
    let groups = p.get("group_msg_status").map_or(Ok("unknown"), |s|
        s.as_str().filter(|v| matches!(*v,"active"|"pending_admin"|"missing"|"unknown"))
            .ok_or_else(invalid))?;
    let qr = p.get("qr_session").map(public).transpose()?;
    host.with_tables(TABLES, |t| {
        require_dispatch(t,bot)?;
        let cards = if let Some(session) = qr {
            t.query_row("UPDATE lark_qr SET app=?1 WHERE session=?2 AND bot=?3 AND
                (app IS NULL OR app=?1) AND expires>?4 RETURNING status_cards",
                params![app,session,bot,crate::imports::now_ms()], |r| r.get::<_,bool>(0))
                .optional().map_err(db)?.ok_or_else(denied)?
        } else { false };
        let changed = t.execute(
            "INSERT INTO lark_apps(app,bot,region,tenant,open_id,owner,enabled,app_enabled,groups_state,status_cards,ready)
             VALUES(?,?,?,?,?,?,coalesce(?7,1),?,?,?,1) ON CONFLICT(app) DO UPDATE SET
             tenant=excluded.tenant,open_id=excluded.open_id,owner=coalesce(excluded.owner,owner),
             enabled=coalesce(?7,enabled),app_enabled=coalesce(excluded.app_enabled,app_enabled),
             groups_state=excluded.groups_state,ready=1
             WHERE bot=excluded.bot AND region=excluded.region AND removed=0
             AND (tenant IS NULL OR (tenant=excluded.tenant AND open_id=excluded.open_id))
             AND (owner IS NULL OR excluded.owner IS NULL OR owner=excluded.owner)",
            params![app,bot,domain,tenant,open,owner,enabled,approved,groups,cards]).map_err(db)?;
        if changed != 1 { return Err(denied()); }
        Ok(())
    })
}

pub(crate) fn principals(host: &Host, bot: &str, app: &str, people: &[(String,String)]) -> Result<()> {
    host.with_tables(TABLES, |t| {
        active(t,bot,app)?;
        t.execute("DELETE FROM lark_people WHERE app=?", [app]).map_err(db)?;
        for (open,person) in people {
            if person.trim().is_empty() || person.len() > 256 || crate::groups::secret_like(person) {
                return Err(invalid());
            }
            t.execute("INSERT INTO lark_people VALUES(?,?,?)",params![app,open,person]).map_err(db)?;
        }
        Ok(())
    })
}

fn active(t: &Transaction, bot: &str, app: &str) -> Result<()> {
    require_dispatch(t,bot)?;
    let allowed: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM lark_apps
        WHERE bot=? AND app=? AND removed=0 AND ready=1 AND enabled=1 AND app_enabled IS NOT 0
        AND tenant IS NOT NULL AND open_id IS NOT NULL)", [bot,app], |r| r.get(0)).map_err(db)?;
    if allowed { Ok(()) } else { Err(denied()) }
}

pub(crate) fn require(host: &Host, bot: &str, app: &str) -> Result<()> {
    host.with_tables(TABLES, |t| active(t,bot,app))
}

fn info(t: &Transaction, bot: &str, app: &str) -> Result<Value> {
    t.query_row("SELECT region,CASE WHEN ready THEN open_id END,CASE WHEN ready THEN owner END,
        enabled,app_enabled,groups_state,status_cards
        FROM lark_apps WHERE bot=? AND app=? AND removed=0", [bot,app], |r| {
        let open: Option<String> = r.get(1)?;
        let enabled: bool = r.get(3)?;
        let approved: Option<bool> = r.get(4)?;
        let groups: String = r.get(5)?;
        let state = if !enabled { "off" } else if open.is_none() { "pending" }
            else if approved == Some(false) { "pending_enable" }
            else if groups == "pending_admin" { "pending_admin" } else { "configured" };
        Ok(json!({"appId":app,"botId":bot,"region":r.get::<_,String>(0)?,"status":state,
            "botOpenId":open,"ownerOpenId":r.get::<_,Option<String>>(2)?,"enabled":enabled,
            "appEnabled":approved,"groupMsgStatus":groups,"statusCards":r.get::<_,bool>(6)?}))
    }).optional().map_err(db)?.ok_or_else(denied)
}

fn apply(t: &Transaction, bot: &str, action: &str, q: &Value, now: i64) -> Result<Value> {
    require_switch(t)?;
    let cards = optional(q,"statusCards")?.unwrap_or(false);
    match action {
        "state" => {
            let apps = t.prepare("SELECT app FROM lark_apps WHERE bot=? AND removed=0 ORDER BY app")
                .and_then(|mut s| s.query_map([bot], |r| r.get(0))?.collect::<rusqlite::Result<Vec<String>>>())
                .map_err(db)?;
            return Ok(json!({"apps":apps.iter().map(|app| info(t,bot,app)).collect::<Result<Vec<_>>>()?}));
        }
        "startQr" => {
            if q["region"] != "feishu" { return Err(invalid()); }
            t.execute("DELETE FROM lark_qr WHERE expires<=? OR (bot=? AND app IS NULL)",params![now,bot]).map_err(db)?;
            let expires = now + 600_000;
            let session: String = t.query_row("INSERT INTO lark_qr(session,bot,expires,status_cards)
                VALUES(lower(hex(randomblob(16))),?,?,?) RETURNING session",
                params![bot,expires,cards], |r| r.get(0)).map_err(db)?;
            return Ok(json!({"status":"pending","region":"feishu","sessionId":session,"expiresAt":expires}));
        }
        "pollQr" | "cancelQr" => {
            let session = public(&q["sessionId"])?;
            if action == "cancelQr" {
                t.execute("DELETE FROM lark_qr WHERE bot=? AND session=?", [bot,session]).map_err(db)?;
                return Ok(json!({"cancelled":true}));
            }
            let app = t.query_row("SELECT app FROM lark_qr WHERE bot=? AND session=? AND expires>?",
                params![bot,session,now], |r| r.get::<_,Option<String>>(0)).optional().map_err(db)?;
            return Ok(match app {
                None => json!({"status":"expired"}),
                Some(None) => json!({"status":"pending","region":"feishu"}),
                Some(Some(app)) => {
                    let row = info(t,bot,&app)?;
                    json!({"status":row["status"],"app":row})
                }
            });
        }
        _ => {}
    }
    let app = app_id(&q["appId"])?;
    if action == "connectManual" {
        let domain = region(&q["region"])?;
        if let Some(replace) = q.get("replaceAppId") {
            if app_id(replace)? != app || info(t,bot,app)?["region"] != domain {
                return Err(invalid());
            }
        }
        let changed = t.execute("INSERT INTO lark_apps(app,bot,region,status_cards) VALUES(?,?,?,?)
            ON CONFLICT(app) DO UPDATE SET removed=0,
            status_cards=CASE WHEN ?5 THEN excluded.status_cards ELSE status_cards END,
            ready=CASE WHEN removed=1 OR ?6 THEN 0 ELSE ready END
            WHERE bot=excluded.bot AND region=excluded.region AND enabled=1",
            params![app,bot,domain,cards,q.get("statusCards").is_some(),q.get("replaceAppId").is_some()]).map_err(db)?;
        if changed != 1 { return Err(denied()); }
        let row = info(t,bot,app)?;
        return Ok(json!({"status":row["status"],"app":row}));
    }
    let row = info(t,bot,app)?;
    if action == "disconnect" {
        t.execute("UPDATE lark_apps SET removed=1,ready=0,status_cards=0 WHERE bot=? AND app=?",
            [bot,app]).map_err(db)?;
        let replies: bool = t.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='bot_replies')",
            [], |r| r.get(0)).map_err(db)?;
        if replies {
            t.execute("UPDATE bot_replies SET state='failed',owner=NULL,text=NULL,reason='stopped'
                WHERE bot=? AND state IN ('owed','answering','held') AND source IS NOT NULL
                AND json_extract(stream,'$[0]')='lark' AND json_extract(stream,'$[5]')=?",
                [bot,app]).map_err(db)?;
        }
        return Ok(json!({"disconnected":true}));
    }
    if row["enabled"] != true { return Err(denied()); }
    match action {
        "completePairing" => Ok(json!({"paired":row["ownerOpenId"].is_string(),
            "ownerOpenId":row["ownerOpenId"],"app":row})),
        "checkApproval" => Ok(json!({"status":row["status"],"appEnabled":row["appEnabled"],
            "groupMsgStatus":row["groupMsgStatus"]})),
        "exportDiagnostics" => Ok(json!({"json":json!({"region":row["region"],
            "appId":format!("cli_****{}",&app[16..]),"status":row["status"],
            "groupMsgStatus":row["groupMsgStatus"]}).to_string()})),
        "people" => {
            let query = q.get("query").map_or(Ok(""),|v| v.as_str().filter(|s| s.len()<=256).ok_or_else(invalid))?;
            let people: Vec<Value> = t.prepare("SELECT open_id,person FROM lark_people
                WHERE app=? AND (instr(lower(person),lower(?2))>0 OR instr(open_id,?2)>0)
                ORDER BY person,open_id LIMIT 100")
                .and_then(|mut s| s.query_map([app,query],|r| Ok(json!({"openId":r.get::<_,String>(0)?,
                    "name":r.get::<_,String>(1)?})))?.collect()).map_err(db)?;
            Ok(json!({"people":people}))
        }
        _ => Err(invalid()),
    }
}

pub(super) fn handle(host: &Host, panel: &Value) -> Result<Value> {
    let bot = public(&panel["bot"])?;
    let q = &panel["request"];
    let action = q["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "state" => &[],
        "startQr" => &["region","statusCards"],
        "pollQr" | "cancelQr" => &["sessionId"],
        "connectManual" => &["region","appId","replaceAppId","statusCards"],
        "checkApproval" | "completePairing" | "disconnect" | "exportDiagnostics" => &["appId"],
        "people" => &["appId","query"],
        _ => return Err(invalid()),
    };
    if q.as_object().is_none_or(|m| m.keys().any(|k| k!="action" && !fields.contains(&k.as_str()))) {
        return Err(invalid());
    }
    host.bot_status(&super::owner(bot))?;
    let data = host.with_tables(TABLES, |t| apply(t,bot,action,q,crate::imports::now_ms()))?;
    Ok(json!({"panel":"lark","data":data}))
}
