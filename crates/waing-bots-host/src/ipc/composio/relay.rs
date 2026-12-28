//! One trusted per-app tool router. Only the adapter resolves the short-lived
//! session URL and adds the project header. Neither value enters the catalog.
use super::*;
use crate::{bot_mcp::{BotMcp,Endpoint,RemoteSession},ingress::Caller,turns::{Audience,Scope}};
use std::sync::Arc;
use waing_connectors::mcp::proxy::ControlledExchange;

pub(super) fn router(url:&str)->bool{
    url.strip_prefix("https://backend.composio.dev/tool_router/")
        .and_then(|rest|rest.strip_suffix("/mcp")).is_some_and(|id|
            (1..=256).contains(&id.len()) && id.bytes().all(|c|c.is_ascii_alphanumeric()||c==b'_'||c==b'-'))
}
pub(super) fn allows(app:&str,q:&Value)->bool {
    let prefix=format!("{}_",app.to_ascii_uppercase());
    q["operation"]=="tools.call" && q["name"].as_str().is_some_and(|name|
        name.strip_prefix(&prefix).is_some_and(|suffix| !suffix.is_empty() && suffix.len()<=200
            && suffix.bytes().all(|c|c.is_ascii_uppercase()||c.is_ascii_digit()||c==b'_')))
}

impl Project {
    /// The account adapter obtains the URL and the exact allowed tool from the
    /// active single-app session. It never accepts a router URL from IPC.
    pub fn relay(&self,grant:Grant,session:&str,endpoint:&str,tool:&str,exchange:ControlledExchange)
        ->Result<RemoteSession>{
        if !self.live(&grant) || !router(endpoint) ||
            !allows(&grant.app,&json!({"operation":"tools.call","name":tool})) {return Err(denied());}
        let scope=Scope{host:"local".into(),bot:grant.bot.clone(),session:session.into(),audience:Audience::Owner};
        let m=BotMcp::open(&self.host,&scope,Some(Caller::Person),false)?;
        let launch=m.launch(crate::session_adapter::EXECUTOR)?;
        let Endpoint::Http(public)=m.connect(&launch,"composio")? else {return Err(denied());};
        if public!="https://backend.composio.dev/tool_router" {return Err(denied());}
        let endpoint=endpoint.to_owned();
        let selected=tool.to_owned();
        let project=self.clone();
        let grant=Arc::new(grant);
        let released=grant.clone();
        let project_id=self.id.clone();
        let checked=grant.clone();
        let owner=self.clone();
        m.remote(launch,"composio",Arc::new(move|url,headers,body,stop|{
            if url!=public || stop() || !project.live(&grant) {return None;}
            let result=exchange(&endpoint,headers,body,&||stop()||!project.live(&grant))?;
            if stop() || !project.live(&grant) {return None;}
            Some(result)
        }),move|q|owner.live(&checked) && allows(&checked.app,q) && q["name"]==selected)
        .map(|session|session.with_permission(move |t|{
            t.query_row("SELECT EXISTS(SELECT 1 FROM composio_project p,composio_accounts a
                WHERE p.project=? AND p.epoch=? AND a.bot=? AND a.app=? AND a.account=? AND a.epoch=?
                AND a.enabled=1)",params![project_id,released.project,released.bot,released.app,
                    released.account,released.epoch],|r|r.get(0)).map_err(db)
        }))
    }
}
