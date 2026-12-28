//! Composio project metadata and grants. The trusted host supplies a project
//! identity after validating the private key, a signed event transport, and
//! the session relay. No project key or authorization URL is an owner action.
use crate::{Host,Result,fault,groups::{db,secret_like},store::require_enabled};
use rusqlite::{Transaction,OptionalExtension,params};
use serde_json::{Value,json};
use sha2::{Sha256,Digest};

#[cfg(test)]
mod tests;
pub mod local;
pub(super) mod events;
#[cfg(feature="connectors")]
mod relay;

fn bad()->waing_bots_wire::Fault{fault("invalid_request")}
fn denied()->waing_bots_wire::Fault{fault("access_denied")}
fn safe(s:&str)->bool {
    (1..=200).contains(&s.len()) && !secret_like(s)
        && s.bytes().all(|b|b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-'))
}
fn slug(s:&str)->bool {
    safe(s) && s.len()<=100 && s.as_bytes()[0].is_ascii_alphanumeric()
        && !s.bytes().any(|b|b.is_ascii_uppercase())
}
fn trigger(s:&str)->bool {
    safe(s) && s.len()<=120 && s.bytes().all(|b|b.is_ascii_uppercase()||b.is_ascii_digit()||b==b'_')
}
fn schema(t:&Transaction)->Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS composio_project(
        slot INTEGER PRIMARY KEY CHECK(slot=1),project TEXT,epoch INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS composio_signers(epoch INTEGER PRIMARY KEY,slot TEXT UNIQUE NOT NULL);
        CREATE TABLE IF NOT EXISTS composio_subscriptions(
            bot TEXT,hook TEXT,kind TEXT,account TEXT,epoch INTEGER,attempt TEXT UNIQUE NOT NULL,
            since INTEGER NOT NULL,PRIMARY KEY(bot,hook,kind,account));
        CREATE TABLE IF NOT EXISTS composio_apps(app TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS composio_attempts(
        bot TEXT,app TEXT,attempt TEXT UNIQUE,expiry INTEGER,PRIMARY KEY(bot,app));
        CREATE TABLE IF NOT EXISTS composio_accounts(
        bot TEXT,app TEXT,account TEXT UNIQUE,enabled INTEGER NOT NULL DEFAULT 0,
        epoch INTEGER NOT NULL,PRIMARY KEY(bot,app,account));
        CREATE TABLE IF NOT EXISTS composio_event_grants(
        bot TEXT NOT NULL,hook TEXT NOT NULL,trigger_name TEXT NOT NULL,project TEXT NOT NULL,
        app TEXT NOT NULL,account TEXT NOT NULL,account_epoch INTEGER NOT NULL,project_epoch INTEGER NOT NULL,
        attempt TEXT UNIQUE,enabled INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY(bot,hook,trigger_name,account));
        CREATE TRIGGER IF NOT EXISTS revoke_subscription AFTER UPDATE ON composio_event_grants
        WHEN NEW.enabled=0 BEGIN
          DELETE FROM composio_subscriptions WHERE bot=OLD.bot AND hook=OLD.hook
            AND kind=OLD.trigger_name AND account=OLD.account;
        END;
        CREATE TRIGGER IF NOT EXISTS drop_subscription AFTER DELETE ON composio_event_grants BEGIN
          DELETE FROM composio_subscriptions WHERE bot=OLD.bot AND hook=OLD.hook
            AND kind=OLD.trigger_name AND account=OLD.account;
        END;
        CREATE TRIGGER IF NOT EXISTS revoke_composio_events AFTER DELETE ON composio_accounts BEGIN
          UPDATE composio_event_grants SET enabled=0,attempt=NULL WHERE account=OLD.account;
        END;
        CREATE TRIGGER IF NOT EXISTS disable_composio_events AFTER UPDATE OF enabled ON composio_accounts
        WHEN NEW.enabled=0 BEGIN
          UPDATE composio_event_grants SET enabled=0,attempt=NULL WHERE account=OLD.account;
        END;
        CREATE TRIGGER IF NOT EXISTS forget_composio AFTER DELETE ON bots BEGIN
          DELETE FROM composio_attempts WHERE bot=OLD.id;
          DELETE FROM composio_accounts WHERE bot=OLD.id;
          DELETE FROM composio_event_grants WHERE bot=OLD.id;
        END;").map_err(db)
}
fn project(t:&Transaction)->Result<Option<(String,i64)>>{
    t.query_row("SELECT project,epoch FROM composio_project WHERE project IS NOT NULL",[],
        |r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)
}
fn random(t:&Transaction)->Result<String>{
    t.query_row("SELECT lower(hex(randomblob(16)))",[],|r|r.get(0)).map_err(db)
}
fn known(t:&Transaction,app:&str)->Result<()>{
    if !slug(app) || !t.prepare("SELECT 1 FROM composio_apps WHERE app=?")
        .and_then(|mut q|q.exists([app])).map_err(db)? {return Err(denied());}
    Ok(())
}
fn clear(t:&Transaction,events:bool)->Result<()> {
    t.execute_batch("DELETE FROM composio_attempts;DELETE FROM composio_accounts;DELETE FROM composio_apps;
        UPDATE composio_project SET epoch=epoch+1,project=NULL;").map_err(db)?;
    if events {t.execute("DELETE FROM composio_event_grants",[]).map_err(db)?;}
    Ok(())
}

/// A capability of the project adapter. Its generation never comes from IPC.
#[derive(Clone)]
pub struct Project { host:Host, id:String, epoch:i64 }
pub struct Grant { bot:String,app:String,account:String,epoch:i64,project:i64 }

impl Project {
    pub fn install(h:&Host,id:&str,apps:&[&str])->Result<Self>{
        if !safe(id) || apps.len()>5000 || apps.iter().any(|a|!slug(a)) {return Err(bad());}
        let epoch=h.lifecycle(|t|{
            schema(t)?;
            if project(t)?.is_none_or(|(prior,_)|prior!=id) {
                clear(t,true)?;
                t.execute("INSERT INTO composio_project VALUES(1,?,1)
                    ON CONFLICT(slot) DO UPDATE SET project=excluded.project",[id]).map_err(db)?;
            }
            t.execute("DELETE FROM composio_apps",[]).map_err(db)?;
            for app in apps {
                t.execute("INSERT INTO composio_apps VALUES(?)",[*app]).map_err(db)?;
            }
            t.execute_batch("DELETE FROM composio_attempts WHERE app NOT IN (SELECT app FROM composio_apps);
                DELETE FROM composio_accounts WHERE app NOT IN (SELECT app FROM composio_apps);").map_err(db)?;
            Ok(project(t)?.ok_or_else(denied)?.1)
        })?;
        Ok(Self{host:h.clone(),id:id.into(),epoch})
    }
    fn check(&self,t:&Transaction,bot:&str)->Result<()> {
        require_enabled(t,bot)?;
        if project(t)?.is_none_or(|(id,epoch)|id!=self.id || epoch!=self.epoch) {return Err(denied());}
        Ok(())
    }
    pub fn connected(&self,bot:&str,app:&str,attempt:&str,account:&str)->Result<()> {
        if !safe(account){return Err(bad());}
        self.host.lifecycle(|t|{
            self.check(t,bot)?;
            known(t,app)?;
            let n=t.execute("DELETE FROM composio_attempts WHERE bot=? AND app=? AND attempt=?
                AND expiry>unixepoch()",[bot,app,attempt]).map_err(db)?;
            if n!=1 {return Err(denied());}
            let n=t.execute("INSERT OR IGNORE INTO composio_accounts(bot,app,account,epoch)
                VALUES(?,?,?,random())",[bot,app,account]).map_err(db)?;
            if n!=1 {return Err(denied());}
            Ok(())
        })
    }
    pub fn permit(&self,bot:&str,app:&str,account:&str)->Result<Grant>{
        let epoch=self.host.lifecycle(|t|{
            self.check(t,bot)?;
            known(t,app)?;
            t.query_row("SELECT epoch FROM composio_accounts WHERE bot=? AND app=? AND account=?
                AND enabled=1",[bot,app,account],|r|r.get(0)).optional().map_err(db)?.ok_or_else(denied)
        })?;
        Ok(Grant{bot:bot.into(),app:app.into(),account:account.into(),epoch,project:self.epoch})
    }
    pub fn live(&self,g:&Grant)->bool {
        g.project==self.epoch && self.permit(&g.bot,&g.app,&g.account).is_ok_and(|a|a.epoch==g.epoch)
    }
    /// The trusted project worker supplies the signing secret. A valid
    /// signature alone cannot select an account or activate a trigger.
    pub fn receive(&self,bot:&str,hook:&str,kind:&str,signed:&waing_bots_transport::webhook::Signed<'_>,
        secret:&str)->Result<Value>{
        let now=crate::imports::now_ms();
        if !safe(hook) || !trigger(kind) {return Err(bad());}
        let payload=signed.verify(secret,now/1000).ok_or_else(denied)?;
        self.verified_event(bot,hook,kind,signed.id,&payload,now)
    }
    fn verified_event(&self,bot:&str,hook:&str,kind:&str,event:&str,payload:&Value,now:i64)->Result<Value>{
        let user=format!("orca-bot-{bot}");
        if payload["type"]!="composio.trigger.message" || !payload["data"].is_object()
            || payload["metadata"]["user_id"]!=user || payload["metadata"]["trigger_slug"]!=kind {
            return Err(denied());
        }
        let account=payload["metadata"]["connected_account_id"].as_str()
            .filter(|s|safe(s)).ok_or_else(denied)?;
        let key=format!("{:x}",Sha256::digest(json!([self.id,bot,hook,kind,account,event]).to_string().as_bytes()));
        self.host.lifecycle(|t|self.admit(t,bot,hook,kind,account,&key,payload,now))
    }

    fn admit(&self,t:&Transaction,bot:&str,hook:&str,kind:&str,account:&str,key:&str,
        payload:&Value,now:i64)->Result<Value>{
            self.check(t,bot)?;
            let enabled:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM composio_event_grants e
                JOIN composio_accounts a ON a.bot=e.bot AND a.app=e.app AND a.account=e.account
                  AND a.epoch=e.account_epoch AND a.enabled=1
                JOIN composio_apps c ON c.app=a.app
                WHERE e.bot=? AND e.hook=? AND e.trigger_name=? AND e.project=? AND e.enabled=1
                  AND e.project_epoch=? AND e.account=?)",
                params![bot,hook,kind,self.id,self.epoch,account],|r|r.get(0)).map_err(db)?;
            if !enabled {return Err(denied());}
            // Orca rules inspect body.metadata as well as body.data.
            super::webhooks::composio_event(t,bot,hook,key,payload,now)
    }
    /// Called only after the project service confirms the requested trigger.
    pub fn activated(&self,bot:&str,hook:&str,kind:&str,attempt:&str)->Result<()>{
        self.host.lifecycle(|t|self.activate(t,bot,hook,kind,attempt))
    }
    fn activate(&self,t:&Transaction,bot:&str,hook:&str,kind:&str,attempt:&str)->Result<()>{
            self.check(t,bot)?;
            super::webhooks::available(t,bot,hook)?;
            let n=t.execute("UPDATE composio_event_grants AS e SET enabled=1,attempt=NULL
                WHERE bot=? AND hook=? AND trigger_name=? AND project=? AND project_epoch=?
                  AND enabled=0 AND attempt=? AND EXISTS(SELECT 1 FROM composio_accounts a
                    WHERE a.bot=e.bot AND a.app=e.app AND a.account=e.account
                      AND a.enabled=1 AND a.epoch=e.account_epoch)",
                params![bot,hook,kind,self.id,self.epoch,attempt]).map_err(db)?;
            if n!=1{return Err(denied());}
            Ok(())
    }
}

pub(super) fn handle(h:&Host,p:&Value)->Result<Value>{
    let bot=p["bot"].as_str().ok_or_else(bad)?;
    let q=&p["request"];
    let action=q["action"].as_str().ok_or_else(bad)?;
    let fields:&[&str]=match action{
        "status"|"connections"|"checkLimit"|"declineKey"=>&[],
        "removeKey"=>&["alsoEvents","approve","expectedEpoch"],
        "apps"=>&["search","cursor"],
        "app"|"connect"|"setup"|"startSetup"=>&["app"],
        "cancelConnect"=>&["app","attempt"],
        "disconnect"=>&["accountId"],
        "add"|"remove"=>&["app","accountId"],
        "events"|"eventsStatus"|"eventsByHand"=>&["hookId","trigger","app","accountId"],
        "setUpEvents"=>&["hookId","trigger","app","accountId","approve"],
        _=>return Err(bad()),
    };
    if q.as_object().ok_or_else(bad)?.keys().any(|k|k!="action"&&!fields.contains(&k.as_str())) {
        return Err(bad());
    }
    let field=|k:&str|q[k].as_str().filter(|s|safe(s)).ok_or_else(bad);
    let data=h.lifecycle(|t|{
        if matches!(action,"disconnect"|"remove"|"removeKey"|"cancelConnect"){
            if !t.prepare("SELECT 1 FROM bots WHERE id=?").and_then(|mut q|q.exists([bot])).map_err(db)? {
                return Err(fault("bot_missing"));
            }
        }else{require_enabled(t,bot)?;}
        schema(t)?;
        let current=project(t)?;
        if matches!(action,"status"|"checkLimit"|"declineKey") {
            return Ok(json!({"configured":current.is_some(),"projectEpoch":current.map(|(_,epoch)|epoch),"usageKnown":false,"declined":action=="declineKey"}));
        }
        let (project_id,project_epoch)=current.ok_or_else(||fault("managed_account_required"))?;
        match action {
            "removeKey"=>{
                if q["approve"]!=true {return Err(denied());}
                if q["expectedEpoch"].as_i64()!=Some(project_epoch){return Err(fault("stale_revision"));}
                let events=q.get("alsoEvents").map_or(Some(false),Value::as_bool).ok_or_else(bad)?;
                clear(t,events)?;
                Ok(json!({"ok":true,"scope":"local"}))
            }
            "apps"=>{
                let search=q.get("search").map_or(Some(""),Value::as_str).filter(|s|s.len()<=100).ok_or_else(bad)?;
                let after=q.get("cursor").map_or(Some(""),Value::as_str).filter(|s|s.len()<=100).ok_or_else(bad)?;
                let mut stmt=t.prepare("SELECT app FROM composio_apps WHERE app>? AND instr(app,lower(?))>0
                    ORDER BY app LIMIT 51").map_err(db)?;
                let mut rows=stmt.query_map([after,search],|r|r.get::<_,String>(0)).map_err(db)?
                    .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
                let more=rows.len()>50;
                rows.truncate(50);
                Ok(json!({"apps":rows,"more":more}))
            }
            "connections"=>{
                let mut stmt=t.prepare("SELECT app,account,enabled FROM composio_accounts WHERE bot=?
                    ORDER BY app,account LIMIT 200").map_err(db)?;
                let rows=stmt.query_map([bot],|r|Ok(json!({"app":r.get::<_,String>(0)?,
                    "accountId":r.get::<_,String>(1)?,"enabled":r.get::<_,bool>(2)?}))).map_err(db)?
                    .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
                Ok(json!({"connections":rows}))
            }
            "disconnect"=>{
                if t.execute("DELETE FROM composio_accounts WHERE bot=? AND account=?",
                    [bot,field("accountId")?]).map_err(db)?!=1{return Err(denied());}
                Ok(json!({"ok":true,"scope":"local"}))
            }
            "events"|"eventsStatus"|"setUpEvents"|"eventsByHand"=>{
                let hook=field("hookId")?;
                let kind=field("trigger")?;
                let app=field("app")?;
                let account=field("accountId")?;
                if !trigger(kind){return Err(bad());}
                known(t,app)?;
                let epoch:i64=t.query_row("SELECT epoch FROM composio_accounts
                    WHERE bot=? AND app=? AND account=? AND enabled=1",
                    [bot,app,account],|r|r.get(0)).optional().map_err(db)?.ok_or_else(denied)?;
                super::webhooks::available(t,bot,hook)?;
                if action=="setUpEvents" {
                    if q["approve"]!=true {return Err(denied());}
                    let attempt=random(t)?;
                    t.execute("INSERT INTO composio_event_grants
                        (bot,hook,trigger_name,project,app,account,account_epoch,project_epoch,attempt)
                        VALUES(?,?,?,?,?,?,?,?,?) ON CONFLICT(bot,hook,trigger_name,account)
                        DO UPDATE SET project=excluded.project,app=excluded.app,
                            account_epoch=excluded.account_epoch,project_epoch=excluded.project_epoch,
                            attempt=excluded.attempt,enabled=0
                        WHERE account_epoch<>excluded.account_epoch OR project_epoch<>excluded.project_epoch
                            OR (enabled=0 AND attempt IS NULL)",
                        params![bot,hook,kind,project_id,app,account,epoch,project_epoch,attempt]).map_err(db)?;
                }
                let (active,attempt):(bool,Option<String>)=t.query_row(
                    "SELECT enabled,attempt FROM composio_event_grants WHERE bot=?
                     AND hook=? AND trigger_name=? AND project=? AND app=? AND account=?
                     AND account_epoch=? AND project_epoch=?",
                    params![bot,hook,kind,project_id,app,account,epoch,project_epoch],
                    |r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?.unwrap_or_default();
                Ok(json!({"hookId":hook,"trigger":kind,"app":app,"accountId":account,
                    "pending":attempt.is_some(),"active":active,"attempt":attempt}))
            }
            _=>{
                let app=field("app")?;
                known(t,app)?;
                match action {
                    "connect"=>{
                        let id=random(t)?;
                        t.execute("INSERT OR REPLACE INTO composio_attempts VALUES(?,?,?,unixepoch()+600)",
                            [bot,app,id.as_str()]).map_err(db)?;
                        Ok(json!({"app":app,"attempt":id,"pending":true}))
                    }
                    "cancelConnect"=>{
                        let n=t.execute("DELETE FROM composio_attempts WHERE bot=? AND app=? AND attempt=?",
                            [bot,app,field("attempt")?]).map_err(db)?;
                        if n!=1{return Err(denied());}
                        Ok(json!({"ok":true}))
                    }
                    "add"|"remove"=>{
                        let n=t.execute("UPDATE composio_accounts SET enabled=?1,epoch=CASE WHEN enabled=?1
                            THEN epoch ELSE random() END WHERE bot=?2 AND app=?3 AND account=?4",
                            params![action=="add",bot,app,field("accountId")?]).map_err(db)?;
                        if n!=1{return Err(denied());}
                        Ok(json!({"ok":true}))
                    }
                    "app"|"startSetup"|"setup"=>Ok(json!({"app":app,"configured":true,"requiresConnection":true})),
                    _=>Err(bad()),
                }
            }
        }
    })?;
    Ok(json!({"panel":"composio","data":data}))
}
