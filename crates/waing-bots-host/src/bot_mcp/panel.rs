//! The owner may inspect or consent to a server. No process, browser,
//! network exchange, agent identity or credential is supplied on this route.
use super::*;

#[cfg(test)]
mod tests;
mod pending;
pub use pending::SignInOffer;

const APPS:[(&str,&str);19]=[
    ("vercel","https://mcp.vercel.com"),("sentry","https://mcp.sentry.dev/mcp"),
    ("datadog","https://mcp.{site}/v1/mcp"),("posthog","https://mcp.posthog.com/mcp"),
    ("cloudflare","https://mcp.cloudflare.com/mcp"),("supabase","https://mcp.supabase.com/mcp"),
    ("neon","https://mcp.neon.tech/mcp"),("netlify","https://mcp.netlify.com/mcp"),
    ("gitlab","https://{site}/api/v4/mcp"),("context7","https://mcp.context7.com/mcp"),
    ("atlassian","https://mcp.atlassian.com/v2/mcp"),("notion","https://mcp.notion.com/mcp"),
    ("stripe","https://mcp.stripe.com"),("clickup","https://mcp.clickup.com/mcp"),
    ("airtable","https://mcp.airtable.com/mcp"),("todoist","https://ai.todoist.net/mcp"),
    ("zapier","https://mcp.zapier.com/api/v1/connect"),("granola","https://mcp.granola.ai/mcp"),
    ("intercom","https://mcp.{site}/mcp"),
];

fn bad()->waing_bots_wire::Fault{fault("invalid_request")}
fn domain(s:&str)->bool {
    s.contains('.') && s.len()<=253
        && !s.rsplit('.').next().is_some_and(|t|t.eq_ignore_ascii_case("local") || t.eq_ignore_ascii_case("localhost"))
        && s.rsplit('.').next().is_some_and(|t|t.bytes().all(|c|c.is_ascii_alphabetic()))
        && s.split('.').all(|l|!l.is_empty() && l.len()<=63 && !l.starts_with('-') && !l.ends_with('-')
            && l.bytes().all(|c|c.is_ascii_alphanumeric() || c==b'-'))
}
fn config(q:&Value)->Result<Value>{
    let url=if let Some(raw)=q.get("app"){
        if q.get("url").is_some() {return Err(bad());}
        let app=raw.as_str().ok_or_else(bad)?;
        let template=APPS.iter().find(|(id,_)|*id==app).ok_or_else(bad)?.1;
        let site=q.get("site").map(|v|v.as_str().ok_or_else(bad)).transpose()?;
        let host=match app{
            "datadog"=>site.or(Some("datadoghq.com")).filter(|h|matches!(*h,
                "datadoghq.com"|"us3.datadoghq.com"|"us5.datadoghq.com"|"datadoghq.eu"|
                "ap1.datadoghq.com"|"ap2.datadoghq.com"|"uk1.datadoghq.com")).ok_or_else(bad)?,
            "intercom"=>site.or(Some("intercom.com")).filter(|h|matches!(*h,"intercom.com"|"eu.intercom.com")).ok_or_else(bad)?,
            "gitlab"=>site.unwrap_or("gitlab.com"),
            _ if site.is_none()=>"",
            _=>return Err(bad()),
        };
        if template.contains("{site}") && !domain(host) {return Err(bad());}
        template.replace("{site}",host)
    }else{
        if q.get("site").is_some(){return Err(bad());}
        q["url"].as_str().ok_or_else(bad)?.to_owned()
    };
    if !url.starts_with("https://") || !domain(authority(&url)?) || crate::groups::secret_like(&url)
        || url.contains(['?','#','%']) || url.split('/').any(|s|matches!(s,"."|"..")) {return Err(bad());}
    let cfg=json!({"url":url});
    endpoint(&cfg)?;
    Ok(cfg)
}
fn row(e:&Entry)->Value{
    json!({"name":e.name,"id":e.id,"revision":e.revision,"generation":e.generation,
        "catalog":if e.catalog==Catalog::Bot {"bot"} else {"host"},
        "approved":e.approved,"remote":e.transport==Transport::Http,"shared":e.shared_process})
}
fn entry<'a>(list:&'a [Entry],q:&Value)->Result<&'a Entry>{
    list.iter().find(|e|q["id"]==e.id && q["revision"]==e.revision
        && q["generation"]==e.generation && q["name"]==e.name && e.transport==Transport::Http)
        .ok_or_else(||fault("stale_revision"))
}

pub(crate) fn handle(h:&Host,panel:&Value)->Result<Value>{
    let q=&panel["request"];
    let bot=panel["bot"].as_str().ok_or_else(bad)?;
    let session=q["sessionId"].as_str().ok_or_else(bad)?;
    let scope=Scope{bot:bot.into(),host:"local".into(),session:session.into(),audience:Audience::Owner};
    let action=q["action"].as_str().ok_or_else(bad)?;
    let catalog=match q.get("catalog").map(Value::as_str) {
        None|Some(Some("bot"))=>Catalog::Bot,Some(Some("host"))=>Catalog::Host,_=>return Err(bad()),
    };
    let extras:&[&str]=match action{
        "catalog"|"list"|"context"|"discover"=>&[],
        "setHostServers"|"setHostMcpServers"=>&["enabled","expectedEpoch"],
        "previewPaste"=>&["source"],
        "sessions.stale"|"sessions.restart"=>&["launchId"],
        "agentFiles.allow"=>&["agent","enabled"],
        "signIn.start"=>&["name","id","revision","generation"],
        "signIn.wait"|"signInStatus"|"signIn.cancel"|"signIn.finish"|"finishSignIn"=>&["attempt"],
        "problems"|"cancelProblems"=>&["checkId"],
        "add"=>&["name","app","site","url"],
        "details"|"remove"|"signOut"|"connect"|"copy"|"move"=>&["name","id","revision","generation"],
        "receipt" if q.get("catalog").is_none()=>&["operationId"],
        "call"=>&["name","id","revision","generation","operationId","request","approve"],
        "approve"=>&["name","id","revision","generation","approved"],
        "update"=>&["name","id","revision","generation","app","site","url"],
        "setAgentEnabled"=>&["name","id","revision","generation","agent","enabled"],
        "setWorkspaces"=>&["name","id","revision","generation","workspaces"],
        "setSharedProcess"=>&["name","id","revision","generation","shared"],
        _=>return Err(bad()),
    };
    if q.as_object().ok_or_else(bad)?.keys().any(|k|!matches!(k.as_str(),"action"|"sessionId"|"catalog")
        && !extras.contains(&k.as_str())) {return Err(bad());}
    // A provider call must not block a concurrent revocation on the catalog gate.
    if action=="call" {
        if q["approve"]!=true {return Err(denied());}
        #[cfg(feature="connectors")]
        return invoke(h,&scope,catalog,q).map(|data|json!({"panel":"tools","data":data}));
        #[cfg(not(feature="connectors"))]
        return Err(fault("connector_unavailable"));
    }
    let data=h.with_recovery("owner-mcp-catalog",||{
        let m=BotMcp::open(h,&scope,Some(Caller::Person),false)?;
        let agent=m.tx(|t|{
            require_enabled(t,bot)?;
            let allowed:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats
                WHERE bot=? AND id=? AND viewer='owner' AND visible AND NOT retired AND NOT linked AND NOT background)",
                [bot,session],|r|r.get(0)).map_err(db)?;
            if !allowed {return Err(denied());}
            m.chat_agent(t)
        })?;
        match action{
            // Read-only even in a personal install after the optional
            // connector host was removed. No replay and no payload recovery.
            "receipt"=>m.tx(|t|{
                let op=q["operationId"].as_str().filter(|s|s.len()==32 &&
                    s.bytes().all(|c|c.is_ascii_hexdigit()&&!c.is_ascii_uppercase())).ok_or_else(bad)?;
                let record:Option<String>=if crate::store::has_table(t,"bot_connector_receipts")?{
                    t.query_row("SELECT state FROM bot_connector_receipts WHERE bot=? AND session=? AND op=?",
                        [bot,session,op],|row|row.get(0)).optional().map_err(db)?
                }else{None};
                let state=match record.as_deref(){
                    None=>"unrecorded",
                    Some("pending")=>"unknown",
                    Some(s @ ("settled"|"withdrawn"|"error"))=>s,
                    _=>return Err(denied()),
                };
                Ok(json!({"operationId":op,"state":state}))
            }),
            "catalog"=>Ok(json!({"apps":APPS.iter().map(|(id,_)|json!({"id":id,"signIn":*id!="context7"})).collect::<Vec<_>>()})),
            "list"=>m.tx(|t|{
                let (enabled,epoch,_)=m.grant(t)?;
                let entries=m.entries(t,catalog,None)?;
                Ok(json!({"hostMcpServers":enabled,"epoch":epoch,
                    "servers":entries.iter().filter(|e|e.transport==Transport::Http).map(row).collect::<Vec<_>>()}))
            }),
            "previewPaste"=>preview(&m,catalog,q["source"].as_str().ok_or_else(bad)?),
            "sessions.stale"|"sessions.restart"=>{
                let seen=q["launchId"].as_str().filter(|id|id.len()==64 &&
                    id.bytes().all(|c|c.is_ascii_hexdigit() && !c.is_ascii_uppercase())).ok_or_else(bad)?;
                let launch=m.launch(&agent)?;
                let stale=fingerprint(&launch)!=seen;
                if action=="sessions.stale" {return Ok(json!({"stale":stale}));}
                if stale {return Err(fault("stale_revision"));}
                m.restart(&launch)?;
                Ok(json!({"launchId":fingerprint(&m.launch(&agent)?)}))
            }
            "agentFiles.allow"=>Err(fault("connector_unavailable")),
            "signIn.start"=>pending::start(&m,&agent,catalog,q),
            "signIn.wait"|"signInStatus"|"signIn.cancel"|"signIn.finish"|"finishSignIn"=>
                pending::sign_in(&m,&agent,action,&q["attempt"],q.get("catalog").map(|_|catalog)),
            "problems" if q.get("checkId").is_none()=>{
                // The local view can report missing consent without asking
                // any remote server or declaring a connection healthy.
                let problems=m.list(catalog)?.into_iter()
                    .filter(|e|e.transport==Transport::Http && !e.approved)
                    .map(|e|json!({"name":e.name,"issue":"approval_required"})).collect::<Vec<_>>();
                Ok(json!({"source":"configuration","problems":problems}))
            }
            "problems"|"cancelProblems"=>pending::problems(&m,&agent,action,&q["checkId"]),
            "context"|"discover"=>{
                let launch=m.launch(&agent)?;
                Ok(json!({"agent":agent,"epoch":launch.epoch,"hostMcpServers":launch.host_servers,
                    "connectorHost":cfg!(feature="connectors"),
                    "launchId":fingerprint(&launch),
                    "servers":launch.servers().iter().filter(|e|e.transport==Transport::Http).map(row).collect::<Vec<_>>()}))
            }
            "setHostServers"|"setHostMcpServers"=>{
                let enabled=q["enabled"].as_bool().ok_or_else(bad)?;
                let expected=q.get("expectedEpoch").map(|v|v.as_i64().filter(|n|*n>=0).ok_or_else(bad)).transpose()?;
                let epoch=m.set_host_servers_at(enabled,expected)?;
                Ok(json!({"epoch":epoch,"hostMcpServers":enabled}))
            }
            "add"=>Ok(row(&m.add(catalog,q["name"].as_str().ok_or_else(bad)?,&config(q)?)?)),
            _=>{
                let list=m.list(catalog)?;
                let e=entry(&list,q)?;
                match action{
                    "details"=>Ok(json!({"server":row(e),"target":m.details(e)?.target})),
                    "approve"=>{m.approve(e,q["approved"].as_bool().ok_or_else(bad)?)?;Ok(json!({"ok":true}))}
                    "signOut"=>{m.sign_out(e)?;Ok(json!({"ok":true}))}
                    "remove"=>{m.remove(e)?;Ok(json!({"ok":true}))}
                    "update"=>Ok(row(&m.update(e,&config(q)?)?)),
                    "copy"|"move"=>transfer(&m,e,action=="move"),
                    "setAgentEnabled"|"setWorkspaces"|"setSharedProcess"=>visibility(&m,e,action,q),
                    "connect"=>{
                        let launch=m.launch(&agent)?;
                        if !launch.servers().contains(e) {return Err(denied());}
                        #[cfg(feature="connectors")]
                        {
                            let Endpoint::Http(_)=m.connect(&launch,&e.name)? else {return Err(denied());};
                            Ok(json!({"schema":owner_schema(&e.name),"connected":false}))
                        }
                        #[cfg(not(feature="connectors"))]
                        {Err(fault("connector_unavailable"))}
                    }
                    _=>Err(bad()),
                }
            }
        }
    })?;
    Ok(json!({"panel":"tools","data":data}))
}

pub(super) fn fingerprint(launch:&Launch)->String {
    let entries=launch.servers().iter().map(|e|(e.id,e.revision,e.generation)).collect::<Vec<_>>();
    crate::imports::sha256(waing_bots_wire::canonical(&json!([launch.instance,launch.scope.bot,
        launch.scope.session,launch.agent,launch.epoch,launch.host_servers,launch.session_epoch,entries])).as_bytes())
}

fn preview(m:&BotMcp<'_>,catalog:Catalog,source:&str)->Result<Value>{
    if source.len()>256*1024 {return Err(bad());}
    let input=source.trim();
    let raw=if input.starts_with("https://") {json!({"url":input})} else {jsonc(input)?};
    let block=match (raw.get("mcpServers"),raw.get("servers")) {
        (Some(value),None)|(None,Some(value)) if raw.as_object().is_some_and(|m|m.len()==1)=>value,
        (None,None)=>&raw,
        _=>return Err(bad()),
    };
    let validate=|v:&Value|->Result<()> {
        if v.as_object().is_none_or(|o|o.len()!=1) {return Err(bad());}
        let url=v.get("url").or_else(||v.get("httpUrl")).ok_or_else(bad)?;
        config(&json!({"url":url}))?;
        Ok(())
    };
    if block["url"].is_string() || block["httpUrl"].is_string() {
        validate(block)?;
    } else {
        for (name,cfg) in block.as_object().ok_or_else(bad)? {
            check_name(&name.replace('.',"-"))?;
            validate(cfg)?;
        }
    }
    let list=m.preview(catalog,&raw.to_string())?;
    if list.iter().any(|p|p.transport!=Transport::Http){return Err(denied());}
    Ok(json!({"servers":list.iter().map(|p|json!({"name":p.name,"remote":true})).collect::<Vec<_>>()}))
}

fn transfer(m:&BotMcp<'_>,e:&Entry,moving:bool)->Result<Value>{
    m.tx(|t|{
        m.current(t,e)?;
        let other=if e.catalog==Catalog::Bot {Catalog::Host} else {Catalog::Bot};
        let n=t.execute("INSERT OR IGNORE INTO mcp_servers(owner,name,config)
            SELECT ?,name,config FROM mcp_servers WHERE id=? AND generation=?",
            params![m.owner(other),e.id,e.generation]).map_err(db)?;
        if n!=1 {return Err(fault("name_taken"));}
        if moving{
            end_flows(t,e.id)?;
            t.execute("DELETE FROM mcp_servers WHERE id=?",[e.id]).map_err(db)?;
        }
        let servers=m.entries(t,other,None)?;
        Ok(row(servers.iter().find(|s|s.name==e.name).ok_or_else(bad)?))
    })
}
fn visibility(m:&BotMcp<'_>,e:&Entry,action:&str,q:&Value)->Result<Value>{
    let mut v=m.tx(|t|{
        m.current(t,e)?;
        let (off,ws):(String,Option<String>)=t.query_row(
            "SELECT agents_off,workspaces FROM mcp_servers WHERE id=? AND generation=?",
            params![e.id,e.generation],|r|Ok((r.get(0)?,r.get(1)?))).map_err(db)?;
        Ok(Visibility{agents_off:serde_json::from_str(&off).map_err(|_|bad())?,
            workspaces:ws.map(|s|serde_json::from_str(&s)).transpose().map_err(|_|bad())?,
            shared_process:e.shared_process})
    })?;
    match action{
        "setAgentEnabled"=>{
            let name=q["agent"].as_str().ok_or_else(bad)?;
            check_name(name)?;
            v.agents_off.retain(|s|s!=name);
            if !q["enabled"].as_bool().ok_or_else(bad)? {v.agents_off.push(name.into());}
        }
        "setWorkspaces"=>v.workspaces=serde_json::from_value(q.get("workspaces").ok_or_else(bad)?.clone())
            .map_err(|_|bad())?,
        "setSharedProcess"=>v.shared_process=q["shared"].as_bool().ok_or_else(bad)?,
        _=>return Err(bad()),
    }
    m.visibility(e,&v)?;
    Ok(json!({"ok":true}))
}

#[cfg(feature="connectors")]
fn owner_schema(server:&str)->Value {
    let mut choices=Vec::new();
    for (op,required,optional) in [
        ("tools.list",&[][..],&[][..]),
        ("tools.search",&["query"][..],&[][..]),
        ("tools.describe",&["name"][..],&[][..]),
        ("tools.call",&["name","arguments"][..],&[][..]),
        ("prompts.list",&[][..],&["query"][..]),
        ("prompts.get",&["prompt"][..],&["arguments"][..]),
    ] {
        let mut properties=json!({"server":{"const":server},"operation":{"const":op}});
        for &field in required.iter().chain(optional.iter()) {
            properties[field]=match field {
                "arguments" if op=="prompts.get"=>json!({"type":"object","additionalProperties":{"type":"string"}}),
                "arguments"=>json!({"type":"object"}),
                _=>json!({"type":"string","minLength":1,"maxLength":4096}),
            };
        }
        let mut keys=vec!["server","operation"];
        keys.extend_from_slice(required);
        choices.push(json!({"type":"object","properties":properties,"required":keys,"additionalProperties":false}));
    }
    json!({"type":"object","oneOf":choices})
}

#[cfg(feature="connectors")]
fn owner_request(server:&str,request:&Value)->Result<Value>{
    // A command opens one fresh session. Never accept a capability from
    // another session, a raw resource URI or a legacy alias here.
    if request["server"]!=server {return Err(bad());}
    match request["operation"].as_str(){
        Some("tools.list"|"tools.search"|"tools.describe"|"prompts.list"|"prompts.get")=>{},
        Some("tools.call") if request["arguments"].is_object()=>{},
        _=>return Err(bad()),
    }
    for field in ["name","prompt","query"] {
        if request.get(field).is_some_and(|v| !v.as_str().is_some_and(|s| text(s) && s.trim()==s)){
            return Err(bad());
        }
    }
    if request.get("arguments").is_some_and(|v|!v.is_object()){return Err(bad());}
    waing_connectors::mcp::proxy::RemoteClient::authorization_request(request).map_err(|_|bad())
}

#[cfg(feature="connectors")]
fn invoke(h:&Host,scope:&Scope,catalog:Catalog,q:&Value)->Result<Value>{
    use std::sync::{Arc,atomic::AtomicBool};
    use waing_host::{credentials::{HttpRequest,Method},openai::CredentialHttp};
    let m=BotMcp::open(h,scope,Some(Caller::Person),false)?;
    let agent=m.tx(|t|{
        require_enabled(t,&scope.bot)?;
        let live:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=? AND id=?
            AND viewer='owner' AND visible AND NOT retired AND NOT linked AND NOT background)",
            [&scope.bot,&scope.session],|r|r.get(0)).map_err(db)?;
        if !live {return Err(denied());}
        m.chat_agent(t)
    })?;
    let list=m.list(catalog)?;
    let e=entry(&list,q)?;
    let launch=m.launch(&agent)?;
    if !e.approved || !launch.servers().contains(e) {return Err(denied());}
    let Endpoint::Http(url)=m.connect(&launch,&e.name)? else {return Err(denied());};
    let target=authority(&url)?;
    if !domain(target) || target.eq_ignore_ascii_case("backend.composio.dev") {return Err(denied());}
    let op=q["operationId"].as_str().ok_or_else(bad)?;
    let request=&q["request"];
    let approved=owner_request(&e.name,request)?;
    let mut session=m.remote(launch,&e.name,Arc::new(|url,headers,body,stop|{
        let request=HttpRequest{url:url.to_owned(),method:Method::Post,headers:headers.to_vec(),body:body.to_vec()};
        CredentialHttp::new().send_controlled(&request,stop).ok().map(|v|(v.status,v.headers,v.body))
    }),move|a|a==&approved)?;
    let result=session.call(op,request,&AtomicBool::new(false))?;
    session.close();
    if result.text.len()>256_000 || crate::groups::secret_like(&result.text) {return Err(denied());}
    Ok(json!({"operationId":op,"text":result.text,"isError":result.is_error}))
}
