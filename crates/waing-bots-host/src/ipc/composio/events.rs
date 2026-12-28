//! A trusted owner binds an existing project subscription. The first matching
//! signed event confirms the trigger and reserves its run in one transaction.
use super::*;
use crate::ipc::webhooks::{Material,OwnerVault,Webhooks,local::{Vault,object}};
use waing_bots_transport::webhook::Signed;
use subtle::ConstantTimeEq;

pub(super) fn bind(p:&Project,bot:&str,app:&str,account:&str,attempt:&str,secret:&str,verify:impl FnOnce()->Result<()>)->Result<()>{
    if !safe(account) || !safe(attempt) || !waing_bots_transport::webhook::valid_secret(secret){
        return Err(bad());
    }
    let vault=Vault(&p.host);
    let pending=|t:&Transaction|->Result<(String,String,bool)>{
        p.check(t,bot)?;
        known(t,app)?;
        let (hook,kind):(String,String)=t.query_row(
            "SELECT e.hook,e.trigger_name FROM composio_event_grants e
             JOIN composio_accounts a USING(bot,app,account)
             WHERE e.project=? AND e.project_epoch=? AND e.bot=? AND e.app=? AND e.account=?
             AND e.attempt=? AND e.enabled=0 AND a.enabled=1 AND a.epoch=e.account_epoch",
            params![p.id,p.epoch,bot,app,account,attempt],|r|Ok((r.get(0)?,r.get(1)?)))
            .optional().map_err(db)?.ok_or_else(denied)?;
        crate::ipc::webhooks::available(t,bot,&hook)?;
        let slot:Option<String>=t.query_row("SELECT slot FROM composio_signers WHERE epoch=?",
            [p.epoch],|r|r.get(0)).optional().map_err(db)?;
        if let Some(ref slot)=slot{
            if !bool::from(vault.read(slot)?.as_bytes().ct_eq(secret.as_bytes())){return Err(denied());}
        }
        if t.prepare("SELECT 1 FROM composio_subscriptions WHERE attempt=?")
            .and_then(|mut q|q.exists([attempt])).map_err(db)?{return Err(denied());}
        Ok((hook,kind,slot.is_none()))
    };
    p.host.lifecycle(|t|pending(t))?;
    verify()?;
    p.host.lifecycle(|t|{
        let (hook,kind,needs_key)=pending(t)?;
        // Refuse events from before this opt-in, including its partial second.
        if t.execute("INSERT OR IGNORE INTO composio_subscriptions VALUES(?,?,?,?,?,?,unixepoch()+1)",
            params![bot,hook,kind,account,p.epoch,attempt]).map_err(db)?!=1{return Err(denied());}
        if needs_key{
            let slot:String=t.query_row("SELECT lower(hex(randomblob(24)))",[],|r|r.get(0)).map_err(db)?;
            vault.create(&slot,Material::Standard(Some(secret)))?;
            t.execute("INSERT INTO composio_signers VALUES(?,?)",params![p.epoch,slot]).map_err(db)?;
        }
        Ok(())
    })
}

pub(crate) fn receive(h:&Host,q:&Value)->Result<Value>{
    if q["action"]!="composio" || q.as_object().is_none_or(|o|o.len()!=5){return Err(bad());}
    let text=|k:&str|q[k].as_str().ok_or_else(bad);
    let signed=Signed{id:text("eventId")?,timestamp:text("timestamp")?,
        signature:text("signature")?,body:text("body")?.as_bytes()};
    let (id,epoch,slot)=h.lifecycle(|t|{
        schema(t)?;
        let (id,epoch)=project(t)?.ok_or_else(denied)?;
        let slot:String=t.query_row("SELECT slot FROM composio_signers WHERE epoch=?",
            [epoch],|r|r.get(0)).optional().map_err(db)?.ok_or_else(denied)?;
        Ok((id,epoch,slot))
    })?;
    let now=crate::imports::now_ms();
    let bytes=signed.authenticated_body(&Vault(h).read(&slot)?,now/1000).ok_or_else(denied)?;
    let payload=object(bytes,false)?;
    dispatch(&Project{host:h.clone(),id,epoch},signed.id,&payload,
        signed.timestamp.parse().map_err(|_|bad())?,now)
}

pub(super) fn dispatch(p:&Project,event:&str,payload:&Value,sent:i64,now:i64)->Result<Value>{
    if payload["type"]!="composio.trigger.message" || !payload["data"].is_object(){return Err(denied());}
    let meta=&payload["metadata"];
    let bot=meta["user_id"].as_str().and_then(|s|s.strip_prefix("orca-bot-")).ok_or_else(denied)?;
    let kind=meta["trigger_slug"].as_str().filter(|s|trigger(s)).ok_or_else(denied)?;
    let account=meta["connected_account_id"].as_str().filter(|s|safe(s)).ok_or_else(denied)?;
    p.host.lifecycle(|t|{
        p.check(t,bot)?;
        // Select live destinations before applying the fanout bound. A
        // disabled schedule leaves its hook and subscription intact.
        let mut select=t.prepare("SELECT s.hook,s.attempt,e.enabled,w.rule FROM composio_subscriptions s
            JOIN composio_event_grants e ON e.hook=s.hook AND e.bot=s.bot AND e.account=s.account
              AND e.trigger_name=s.kind AND e.project_epoch=s.epoch
            JOIN bot_webhooks w ON w.bot=s.bot AND w.hook=s.hook AND w.deleted=0 AND w.paused=0
            WHERE s.bot=? AND s.kind=? AND s.account=? AND s.epoch=? AND e.project=?
              AND s.since<=? AND (e.enabled=1 OR s.attempt=e.attempt) AND s.hook>?
            ORDER BY s.hook LIMIT 100").map_err(db)?;
        let mut after=String::new();
        let mut rows=Vec::new();
        loop {
            let page=select.query_map(params![bot,kind,account,p.epoch,p.id,sent,after],|r|
                Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,bool>(2)?,r.get::<_,String>(3)?)))
                .and_then(|it|it.collect::<rusqlite::Result<Vec<_>>>()).map_err(db)?;
            let last=page.len()<100;
            for (hook,attempt,active,rule) in page {
                after.clone_from(&hook);
                let key=crate::imports::sha256(json!([p.id,bot,hook,kind,account,event]).to_string().as_bytes());
                let replay=active && Webhooks::has_composio_receipt(t,&hook,&key)?;
                if !replay && !crate::schedules::owner::webhook_ready(t,bot,&rule,now)? {continue;}
                if rows.len()==100 {return Err(fault("limit_reached"));}
                rows.push((hook,attempt,active,key));
            }
            if last {break;}
        }
        drop(select);
        if rows.is_empty(){return Err(denied());}
        let mut calls=Vec::new();
        for (hook,attempt,active,key) in rows{
            if !active{p.activate(t,bot,&hook,kind,&attempt)?;}
            calls.push(p.admit(t,bot,&hook,kind,account,&key,payload,now)?);
        }
        Ok(json!({"calls":calls}))
    })
}
