use super::owner;
use serde_json::{Value,json};

#[test]
fn mirror_controls_and_file_metadata_are_bound_to_the_requested_record() {
    let sid=format!("bots-{}","a".repeat(64));
    let mut q=json!({"action":"mirror.post","teamId":"T1","sessionId":sid,
        "itemId":"orca:msg-1","operation":"dismiss"});
    assert!(valid_request(&q));
    let mut v=json!({"teamId":"T1","sessionId":sid,"ok":true,"itemId":"orca:msg-1","operation":"dismiss"});
    assert!(valid_answer(&q,&v));
    v["itemId"]=json!("orca:other");
    assert!(!valid_answer(&q,&v));
    q["operation"]=json!("send");
    assert!(!valid_request(&q));
    q["operation"]=json!("retry");
    q["text"]=json!("substitute");
    assert!(!valid_request(&q));
    let q=json!({"action":"files","teamId":"T1","appId":"A1","eventId":"slack:T1:D1:123.000001"});
    let mut v=json!({"teamId":"T1","appId":"A1","eventId":q["eventId"],
        "files":[{"id":"F1","name":"notes","mediaType":"text/plain","size":32}]});
    assert!(valid_request(&q) && valid_answer(&q,&v));
    v["files"][0]["size"]=Value::Null;
    v["files"][0]["mediaType"]=Value::Null;
    assert!(valid_answer(&q,&v));
    v["eventId"]=json!("Ev2");
    assert!(!valid_answer(&q,&v));
    v["eventId"]=q["eventId"].clone();
    v["files"][0]["url_private"]=json!("private");
    assert!(!valid_answer(&q,&v));
    let state=json!({"action":"state","teamId":"T1"});
    assert!(!valid_answer(&state,&json!({"teamId":"T1","connected":false,
        "eventIds":["slack:T2:D1:123.000001"]})));
    let q=json!({"action":"mirror.status","teamId":"T1","sessionId":sid});
    let mut v=json!({"teamId":"T1","sessionId":sid,"thread":"T1:G1:123.000001:U1","blocked":null,
        "status":{"customize":false,"external":true,"channelName":"ops"},"chosen":false,
        "on":false,"canPost":false,"posts":[]});
    assert!(valid_answer(&q,&v));
    v["thread"]=json!("T2:G1:123.000001:U1");
    assert!(!valid_answer(&q,&v));
}

fn session(v:&Value)->bool {
    v.as_str().and_then(|s|s.strip_prefix("bots-")).is_some_and(|s|s.len()==64
        && s.bytes().all(|b|b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}
fn item(v:&Value)->bool {
    v.as_str().and_then(|s|s.strip_prefix("orca:")).is_some_and(|s|(1..=128).contains(&s.len())
        && s.bytes().all(|b|b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-'|b'.')))
}
fn slack_id(s:&str,prefix:&str)->bool {
    (2..=64).contains(&s.len()) && prefix.as_bytes().contains(&s.as_bytes()[0])
        && s.bytes().all(|b|b.is_ascii_uppercase() || b.is_ascii_digit())
}
fn timestamp(ts:&str)->bool {
    ts.split_once('.').is_some_and(|(s,u)|(1..=12).contains(&s.len()) && u.len()==6
        && s.bytes().chain(u.bytes()).all(|b|b.is_ascii_digit()))
}
fn thread(v:&Value,team:&Value)->bool {
    let Some(id)=v.as_str() else {return false;};
    let mut fields=id.split(':');
    let (Some(workspace),Some(channel),Some(root),Some(account),None)=
        (fields.next(),fields.next(),fields.next(),fields.next(),fields.next()) else {return false;};
    team.as_str()==Some(workspace) && slack_id(channel,"CDG") && slack_id(account,"UW")
        && (timestamp(root) || channel.starts_with('D') && root==channel)
}
fn event(v:&Value,team:&Value)->bool {
    let Some(id)=v.as_str() else {return false;};
    let mut fields=id.split(':');
    let (Some("slack"),Some(workspace),Some(channel),Some(ts),None)=
        (fields.next(),fields.next(),fields.next(),fields.next(),fields.next()) else {return false;};
    team.as_str()==Some(workspace) && slack_id(channel,"CDG") && timestamp(ts)
}
fn facts(v:&Value)->bool {
    v.is_null() || v.as_object().is_some_and(|m|v["customize"].is_boolean() && m.iter().all(|(key,value)|
        match key.as_str() {
            "customize"=>true,
            "channelName"=>value.as_str().is_some_and(|s|(1..=200).contains(&s.len()) && !s.chars().any(char::is_control)),
            "external"|"missing"|"archived"|"notInChannel"|"dm"=>value.as_bool()==Some(true),
            _=>false,
        }))
}
fn valid_request(q:&Value)->bool {
    let Some(map)=q.as_object() else {return false;};
    if !q["teamId"].as_str().is_some_and(|s|slack_id(s,"T")) {return false;}
    match q["action"].as_str() {
        Some("state"|"forgetGrant")=>map.len()==2,
        Some("members")=>map.len()==2 || map.len()==3 && q["query"].is_string(),
        Some("mute")=>map.len()==4 && thread(&q["thread"],&q["teamId"]) && q["muted"].is_boolean(),
        Some("remove")=>map.len()==3 && q["appId"].is_string(),
        Some("files")=>map.len()==4 && q["appId"].as_str().is_some_and(|s|slack_id(s,"A"))
            && event(&q["eventId"],&q["teamId"]),
        Some("mirror.set")=>map.len()==4 && session(&q["sessionId"]) && q["on"].is_boolean(),
        Some("mirror.status")=>map.len()==3 && session(&q["sessionId"]),
        Some("mirror.post")=>map.len()==5 && session(&q["sessionId"]) && item(&q["itemId"])
            && matches!(q["operation"].as_str(),Some("retry"|"dismiss"|"delete")),
        _=>false,
    }
}

fn valid_answer(q:&Value,v:&Value)->bool {
    let Some(map)=v.as_object() else {return false;};
    if v["teamId"]!=q["teamId"] {return false;}
    match q["action"].as_str(){
        Some("members")=>v["members"].is_array(),
        Some("mute")=>v["muted"].is_boolean() && v["muted"]==q["muted"],
        Some("state")=>v["connected"].is_boolean()
            && v.get("eventIds").is_none_or(|ids|ids.as_array().is_some_and(|a|a.len()<=100
                && a.iter().all(|id|event(id,&q["teamId"]))))
            && v.get("sessions").is_none_or(|entries|
            entries.as_array().is_some_and(|a|a.len()<=100 && a.iter().all(|e|
                e.as_object().is_some_and(|m|m.len()==2) && session(&e["sessionId"]) && thread(&e["thread"],&q["teamId"])))),
        Some("files")=>map.len()==4 && v["appId"]==q["appId"] && v["eventId"]==q["eventId"]
            && v["files"].as_array().is_some_and(|a|a.len()<=20 && a.iter().all(|f|
                f.as_object().is_some_and(|m|m.len()==4) && f["id"].is_string() && f["name"].is_string()
                && f.get("mediaType").is_some_and(|m|m.is_string() || m.is_null())
                && f.get("size").is_some_and(|s|s.is_u64() || s.is_null()))),
        Some("mirror.set")=>map.len()==3 && v["sessionId"]==q["sessionId"] && v["ok"].is_boolean(),
        Some("mirror.post")=>map.len()==5 && v["sessionId"]==q["sessionId"] && v["ok"].is_boolean()
            && v["operation"]==q["operation"] && v["itemId"]==q["itemId"],
        Some("mirror.status")=>map.len()==9 && v["sessionId"]==q["sessionId"] && thread(&v["thread"],&q["teamId"])
            && v["on"].is_boolean() && v["chosen"].is_boolean() && v["canPost"].is_boolean()
            && v.get("blocked").is_some_and(|b|b.is_null() || matches!(b.as_str(),Some("thread_unavailable"|"not_in_channel")))
            && v.get("status").is_some_and(facts)
            && v["posts"].as_array().is_some_and(|a|a.len()<=100 && a.iter().all(|p|
                p.as_object().is_some_and(|m|m.len()==4) && item(&p["itemId"]) && p["at"].is_u64()
                && matches!(p["state"].as_str(),Some("posting"|"posted"|"failed"))
                && p.get("error").is_some_and(|e|e.is_null() || e.as_str().is_some_and(|s|s.len()<=64)))),
        Some("forgetGrant"|"remove")=>v["connected"]==false && v["scope"]=="local",
        _=>false,
    }
}

pub(super) fn run()->Result<Value,&'static str>{
    let mut q=owner::input().ok_or("invalid_request")?;
    let bot=q.as_object_mut().and_then(|m|m.remove("botId")).filter(owner::id).ok_or("invalid_request")?;
    if !valid_request(&q) {return Err("invalid_request");}
    let mut client=owner::Client::default();
    let (_,view)=owner::first_page(&mut client)?;
    client.instance=view["host"]["instance"].as_str().map(str::to_owned);
    let v=client.panel(&json!({"panel":"slack","bot":bot,"roster":view["roster_id"],"request":q}))?;
    valid_answer(&q,&v).then_some(v).ok_or(owner::BAD)
}
