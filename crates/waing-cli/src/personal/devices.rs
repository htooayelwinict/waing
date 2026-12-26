//! Owner views of local device grants, shared agents and cached server rosters.
use super::owner;
use serde_json::{Value,json};

pub(super) fn run() -> Result<Value,&'static str> {
    let mut request = owner::input().ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m| m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    let action = request["action"].as_str().ok_or("invalid_request")?;
    let account = match action {
        "list" | "revoke" => false,
        "shares" | "accept" | "decline" | "forgetPhone" | "rosters" => true,
        _ => return Err("invalid_request"),
    };
    if account && request["scope"]!="account" { return Err("invalid_request"); }
    if request.get("refresh").is_some_and(|value|action!="rosters" || !value.is_boolean()) {
        return Err("invalid_request");
    }
    let mut client = owner::Client::default();
    let (_,view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({"panel":"devices","roster":view["roster_id"],
        "bot":bot,"request":request}))?;
    valid(&bot,&request,&data).then_some(data).ok_or(owner::BAD)
}

fn valid(bot:&Value,request:&Value,data:&Value)->bool{
    let Some(action)=request["action"].as_str() else{return false};
    let account=!matches!(action,"list"|"revoke");
    if account && data["scope"]!="account" {return false;}
    let fields=|v:&Value,n:usize|v.as_object().is_some_and(|o|o.len()==n);
    let count=match action{
        "list"|"rosters"=>4,
        "shares"=>7,
        "accept"|"decline"|"forgetPhone"=>2,
        "revoke"=>1,
        _=>return false,
    };
    if !fields(data,count){return false;}
    let snapshot = data["reset"].is_boolean() && data["cursor"].as_str()
        .is_some_and(|s| s.len()==64 && s.bytes().all(|b| b.is_ascii_hexdigit()));
    match action {
        "list" => snapshot && &data["botId"]==bot && data["devices"].as_array().is_some_and(|rows|
            rows.iter().all(|r| r.as_object().is_some_and(|o| o.len()==3)
                && r["deviceId"].is_string() && r["accountId"].is_string()
                && r.get("parentId").is_some_and(|v|v.is_null() || v.is_string()))),
        "rosters" => snapshot && data["servers"].as_array().is_some_and(|rows|
            rows.iter().all(|r| fields(r,3) && r["environmentId"].is_string() && r["unreachable"].is_boolean()
                && request.get("environmentId").is_none_or(|id| id==&r["environmentId"])
                && (r["bots"].as_array().is_some_and(|v| v.iter().all(Value::is_string))
                    || r["unreachable"]==true && r.get("bots").is_some_and(Value::is_null)))),
        "shares" => snapshot && data["pendingRevocations"].is_u64()
            && data["phones"].as_array().is_some_and(|v| v.iter().all(Value::is_string))
            && ["shares","requests"].iter().all(|k| data[*k].as_array().is_some_and(|v|
                v.iter().all(|r| r["shareId"].is_string() && r.as_object().is_some_and(|o| o.len()==1)))),
        "accept" | "decline" => data["answered"].is_boolean(),
        "revoke" => data["revoked"].is_boolean(),
        "forgetPhone" => data["forgotten"].is_boolean(),
        _ => false,
    }
}

#[test]
fn only_the_selected_public_device_projection_reaches_the_terminal(){
    let bot=json!("a".repeat(32));
    let request=json!({"action":"rosters","scope":"account","environmentId":"a"});
    let mut data=json!({"scope":"account","reset":true,"cursor":"b".repeat(64),
        "servers":[{"environmentId":"a","unreachable":true,"bots":null}]});
    assert!(valid(&bot,&request,&data));
    data["servers"][0]["pairing"]=json!("private");
    assert!(!valid(&bot,&request,&data));
    data["servers"][0].as_object_mut().unwrap().remove("pairing");
    data["servers"][0]["environmentId"]=json!("other");
    assert!(!valid(&bot,&request,&data));
    data["servers"][0]["environmentId"]=json!("a");
    data["key"]=json!("private");
    assert!(!valid(&bot,&request,&data));
    let list=json!({"action":"list"});
    let mut data=json!({"botId":bot,"reset":false,"cursor":"a".repeat(64),"devices":[
        {"deviceId":"phone","accountId":"a","publicKey":"hidden"}]});
    assert!(!valid(&bot,&list,&data));
    data["devices"][0]=json!({"deviceId":"phone","accountId":"a","parentId":null});
    assert!(valid(&bot,&list,&data));
    let accept=json!({"scope":"account","action":"accept"});
    assert!(valid(&bot,&accept,&json!({"scope":"account","answered":true})));
    assert!(!valid(&bot,&accept,&json!({"scope":"account","answered":true,"key":"hidden"})));
}
