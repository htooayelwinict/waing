//! Foreground owner onboarding of an existing project and connected account.
//! Neither the key nor account metadata passes through a Bot session.
use super::*;
use waing_bots_transport::{PollError,composio::{Accounts,OFFICIAL}};
use std::{io::{IsTerminal,Read},path::Path};

pub(super) fn add_verified(host:&Host,bot:&str,id:&str,app:&str)->Result<Project>{
    if !safe(id) || !slug(app) || app=="composio" {return Err(bad());}
    let epoch=host.lifecycle(|t|{
        require_enabled(t,bot)?;
        schema(t)?;
        if let Some((active,_))=project(t)? {
            if active!=id{return Err(denied());}
        }else{
            t.execute("INSERT INTO composio_project VALUES(1,?,1)
                ON CONFLICT(slot) DO UPDATE SET project=excluded.project",[id]).map_err(db)?;
        }
        let count:i64=t.query_row("SELECT COUNT(*) FROM composio_apps WHERE app<>?",[app],|r|r.get(0)).map_err(db)?;
        if count>=5000{return Err(fault("limit_reached"));}
        t.execute("INSERT OR IGNORE INTO composio_apps VALUES(?)",[app]).map_err(db)?;
        Ok(project(t)?.ok_or_else(denied)?.1)
    })?;
    Ok(Project{host:host.clone(),id:id.into(),epoch})
}

pub(super) fn finish(p:&Project,bot:&str,app:&str,attempt:&str,account:&str,
    verify:impl FnOnce()->Result<()>)->Result<()> {
    if !safe(account) || !safe(attempt){return Err(bad());}
    p.host.lifecycle(|t|{
        p.check(t,bot)?;
        known(t,app)?;
        let waiting:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM composio_attempts
            WHERE bot=? AND app=? AND attempt=? AND expiry>unixepoch())",
            [bot,app,attempt],|r|r.get(0)).map_err(db)?;
        if !waiting{return Err(denied());}
        Ok(())
    })?;
    verify()?;
    // Consume only the same unexpired attempt after the slow provider read.
    // Enabling tools is a subsequent, separate owner decision.
    p.connected(bot,app,attempt,account)
}

fn provider_error(e:PollError)->waing_bots_wire::Fault{
    match e {
        PollError::Unauthorized=>denied(),
        PollError::RateLimited(_)=>fault("rate_limited"),
        _=>fault("provider_unavailable"),
    }
}

pub fn serve(root:&Path)->Result<()>{
    if std::env::var_os("WAING_BOT_CHANNEL").is_some() || std::io::stdin().is_terminal(){return Err(denied());}
    let mut bytes=vec![];
    std::io::stdin().take(16_385).read_to_end(&mut bytes).map_err(|_|bad())?;
    if bytes.len()>16_384{return Err(bad());}
    let q=crate::ipc::webhooks::local::object(&bytes,false)?;
    let text=|k:&str|q[k].as_str().ok_or_else(bad);
    let h=crate::open(root)?;
    if text("roster")?!=h.roster_id{return Err(denied());}
    let bot=text("bot")?;
    let app=text("app")?;
    if !slug(app) || app=="composio"{return Err(bad());}
    let key=text("projectKey")?;
    let client=Accounts::new(key,OFFICIAL).ok_or_else(bad)?;
    // A different key requires explicit removal before binding. Rotation can
    // never move a previous account or event grant to another project.
    let id=crate::imports::sha256(key.as_bytes());
    let prior=h.lifecycle(|t|{
        require_enabled(t,bot)?;
        schema(t)?;
        let prior=project(t)?;
        if prior.as_ref().is_some_and(|(saved,_)|saved!=&id){return Err(denied());}
        Ok(prior)
    })?;
    match (text("action")?,q.as_object().ok_or_else(bad)?.len()){
        ("setup",5)=>{
            client.toolkit(app).map_err(provider_error)?;
            add_verified(&h,bot,&id,app)?;
        }
        ("events",8)=>{
            let (id,epoch)=prior.ok_or_else(denied)?;
            let p=Project{host:h,id,epoch};
            let account=text("accountId")?;
            events::bind(&p,bot,app,account,text("attempt")?,text("signingSecret")?,
                ||client.active(app,&format!("orca-bot-{bot}"),account).map_err(provider_error))?;
        }
        ("finish",7)=>{
            let (id,epoch)=prior.ok_or_else(denied)?;
            let p=Project{host:h,id,epoch};
            let account=text("accountId")?;
            finish(&p,bot,app,text("attempt")?,account,
                ||client.active(app,&format!("orca-bot-{bot}"),account).map_err(provider_error))?;
        }
        _=>return Err(bad()),
    }
    println!("{}",json!({"ok":true}));
    Ok(())
}
