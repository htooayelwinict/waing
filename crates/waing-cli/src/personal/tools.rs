use super::owner;
use serde_json::{Value,json};

#[cfg(test)]
#[path="tools/tests.rs"]
mod tests;

#[test]
fn only_opaque_starts_and_confirmed_host_choices_reach_the_owner(){
    let start=json!({"action":"signIn.start"});
    let v=json!({"attempt":"d".repeat(32),"state":"starting"});
    assert!(valid(&start,&v));
    assert!(!valid(&start,&json!({"attempt":v["attempt"],"state":"done"})));
    assert!(!valid(&start,&json!({"attempt":v["attempt"],"state":"starting","url":"private"})));
    let grant=json!({"action":"setHostMcpServers","enabled":false});
    assert!(valid(&grant,&json!({"epoch":2,"hostMcpServers":false})));
    assert!(!valid(&grant,&json!({"epoch":2,"hostMcpServers":true})));
    let mut begin=json!({"action":"signIn.start","sessionId":"a".repeat(32),
        "catalog":"host","name":"docs","id":1,"revision":1,"generation":2});
    assert!(sign_in_fields(&begin));
    begin["url"]=json!("unexpected");
    assert!(!sign_in_fields(&begin));
    let mut finish=json!({"action":"signIn.finish","sessionId":"a".repeat(32),"attempt":v["attempt"]});
    assert!(sign_in_fields(&finish));
    finish["request"]=json!({"query":"not accepted"});
    assert!(!sign_in_fields(&finish));
}

fn fields(v:&Value,n:usize)->bool {
    v.as_object().is_some_and(|m|m.len()==n)
}
fn name(v:&Value)->bool {
    v.as_str().is_some_and(|s|s.len()<=64 && s.as_bytes().first().is_some_and(u8::is_ascii_alphanumeric)
        && s.bytes().all(|c|c.is_ascii_alphanumeric() || matches!(c,b'-'|b'_')))
}
fn launch(v:&Value)->bool {
    v.as_str().is_some_and(|s|s.len()==64 && s.bytes().all(|c|c.is_ascii_hexdigit() && !c.is_ascii_uppercase()))
}
fn server(v:&Value)->bool {
    fields(v,8) && name(&v["name"]) && v["remote"]==true
        && matches!(v["catalog"].as_str(),Some("bot"|"host"))
        && v["approved"].is_boolean() && v["shared"].is_boolean()
        && ["id","revision","generation"].iter().all(|k|v[*k].as_i64().is_some_and(|n|n>0))
}
fn sign_in_fields(q:&Value)->bool {
    let n=2+usize::from(q.get("catalog").is_some());
    if !owner::id(&q["sessionId"]) || q.get("catalog").is_some_and(|v|
        !matches!(v.as_str(),Some("bot"|"host"))) {return false;}
    match q["action"].as_str(){
        Some("receipt")=>fields(q,3) && q.get("catalog").is_none() && owner::id(&q["operationId"]),
        Some("signIn.start")=>fields(q,n+4) && name(&q["name"])
            && ["id","revision","generation"].iter().all(|k|q[*k].as_i64().is_some_and(|v|v>0)),
        Some("signIn.wait"|"signInStatus"|"signIn.cancel"|"signIn.finish"|"finishSignIn")=>
            fields(q,n+1) && owner::id(&q["attempt"]),
        _=>true,
    }
}
fn valid(q:&Value,data:&Value)->bool {
    match q["action"].as_str(){
        Some("catalog")=>fields(data,1) && data["apps"].as_array().is_some_and(|apps|
            apps.iter().all(|a|fields(a,2) && name(&a["id"]) && a["signIn"].is_boolean())),
        Some("list")=>fields(data,3) && data["epoch"].is_u64() && data["hostMcpServers"].is_boolean()
            && data["servers"].as_array().is_some_and(|a|a.iter().all(server)),
        Some("discover"|"context")=>fields(data,6) && name(&data["agent"]) && data["epoch"].is_u64()
            && data["hostMcpServers"].is_boolean()
            && data["connectorHost"].is_boolean() && launch(&data["launchId"])
            && data["servers"].as_array().is_some_and(|a|a.iter().all(|v|server(v) && v["approved"]==true
                && (v["catalog"]=="bot" || data["hostMcpServers"]==true))),
        Some("previewPaste")=>fields(data,1) && data["servers"].as_array().is_some_and(|a|
            !a.is_empty() && a.iter().all(|v|fields(v,2) && name(&v["name"]) && v["remote"]==true)),
        Some("sessions.stale")=>fields(data,1) && data["stale"].is_boolean(),
        Some("sessions.restart")=>fields(data,1) && launch(&data["launchId"]) && data["launchId"]!=q["launchId"],
        Some("problems") if q.get("checkId").is_none()=>fields(data,2) && data["source"]=="configuration"
            && data["problems"].as_array().is_some_and(|a|a.iter().all(|v|
                fields(v,2) && name(&v["name"]) && v["issue"]=="approval_required")),
        Some("problems")=>fields(data,3) && data["source"]=="remote" && data["pending"].is_boolean()
            && data["problems"].as_array().is_some_and(|a|a.iter().all(name) && (data["pending"]==false || a.is_empty())),
        Some("cancelProblems")=>fields(data,1) && data["stopRequested"].is_boolean(),
        Some("signIn.start")=>fields(data,2) && owner::id(&data["attempt"]) && data["state"]=="starting",
        Some("signIn.wait"|"signInStatus")=>fields(data,1)
            && matches!(data["state"].as_str(),Some("starting"|"waiting"|"failed"|"done")),
        Some("signIn.cancel")=>fields(data,1) && matches!(data["state"].as_str(),Some("failed"|"done")),
        Some("signIn.finish"|"finishSignIn")=>fields(data,1) && data["state"]=="done",
        Some("add"|"update"|"copy"|"move")=>server(data) && data["name"]==q["name"] && data["approved"]==false,
        Some("details")=>fields(data,2) && server(&data["server"])
            && ["name","id","revision","generation"].iter().all(|k|data["server"][*k]==q[*k])
            && data["target"].as_str().is_some_and(|s|!s.is_empty() && !s.contains(['/','?','#','@'])),
        Some("receipt")=>fields(data,2) && owner::id(&q["operationId"])
            && data["operationId"]==q["operationId"] && matches!(data["state"].as_str(),
                Some("unrecorded"|"unknown"|"settled"|"error"|"withdrawn")),
        Some("call")=>fields(data,3) && data["operationId"]==q["operationId"] && data["isError"].is_boolean()
            && data["text"].as_str().is_some_and(|s|s.len()<=256_000),
        Some("connect")=>fields(data,2) && data["schema"].is_object() && data["connected"]==false,
        Some("setHostServers"|"setHostMcpServers")=>fields(data,2) && data["epoch"].is_u64()
            && data["hostMcpServers"].is_boolean() && data["hostMcpServers"]==q["enabled"],
        Some("approve"|"signOut"|"remove"|"setAgentEnabled"|"setWorkspaces"|"setSharedProcess")=>
            fields(data,1) && data["ok"]==true,
        _=>false,
    }
}

fn client_allows(action:&str,remote:bool)->bool{
    remote || !matches!(action,"connect"|"call"|"signIn.start"|"signIn.finish"|"finishSignIn")
}

pub(super) fn run(approve:bool)->Result<Value,&'static str>{
    let mut q=owner::tools_input().ok_or("invalid_request")?;
    let bot=q.as_object_mut().and_then(|m|m.remove("botId")).filter(owner::id).ok_or("invalid_request")?;
    if !sign_in_fields(&q) || q.as_object().unwrap().keys().any(|k|!matches!(k.as_str(),
        "action"|"sessionId"|"catalog"|"enabled"|"name"|"app"|"site"|"url"|"id"|"revision"|
        "generation"|"operationId"|"request"|"approved"|"agent"|"workspaces"|"shared"|
        "source"|"launchId"|"attempt"|"checkId"|"expectedEpoch")) {return Err("invalid_request");}
    if (q["action"]=="call")!=approve {return Err("invalid_request");}
    if approve {
        if !owner::id(&q["operationId"]) || !q["request"].is_object() {return Err("invalid_request");}
        q["approve"]=json!(true);
    }
    let action=q["action"].as_str().ok_or("invalid_request")?;
    if !client_allows(action,cfg!(feature="remote-bots")) {
        return Err("connector_unavailable");
    }
    let mut c=owner::Client::default();
    let (_,view)=owner::first_page(&mut c)?;
    c.instance=view["host"]["instance"].as_str().map(str::to_owned);
    let data=c.panel(&json!({"panel":"tools","bot":bot,"roster":view["roster_id"],"request":q}))?;
    valid(&q,&data).then_some(data).ok_or(owner::BAD)
}

#[test]
fn receipt_requires_an_exact_operation_and_closed_state() {
    let q=json!({"action":"receipt","sessionId":"a".repeat(32),"operationId":"b".repeat(32)});
    for state in ["unrecorded","unknown","settled","withdrawn","error"] {
        assert!(valid(&q,&json!({"operationId":q["operationId"],"state":state})));
    }
    assert!(!valid(&q,&json!({"operationId":q["sessionId"],"state":"settled"})));
    assert!(!valid(&q,&json!({"operationId":q["operationId"],"state":"retry"})));
    assert!(!valid(&q,&json!({"operationId":q["operationId"],"state":"unknown","text":"private"})));
}
