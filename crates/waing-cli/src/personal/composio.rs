use super::owner;
use serde_json::{Value,json};

#[cfg(test)]
#[path="composio/tests.rs"]
mod tests;

fn valid_status(data:&Value)->bool{
    data.as_object().is_some_and(|m|m.len()==4) && data["usageKnown"].is_boolean()
        && data["declined"].is_boolean() && match data["configured"].as_bool(){
            Some(true)=>data["projectEpoch"].as_i64().is_some_and(|epoch|epoch>0),
            Some(false)=>data.get("projectEpoch").is_some_and(Value::is_null),
            None=>false,
        }
}

fn valid_event(q:&Value,data:&Value)->bool {
    data.as_object().is_some_and(|m|m.len()==7)
        && ["hookId","trigger","app","accountId"].iter()
            .all(|k| q[*k].is_string() && data[*k]==q[*k])
        && data["active"].is_boolean() && data["pending"].is_boolean()
        && if data["pending"]==true {
            data["active"]==false && owner::id(&data["attempt"])
        } else {
            data.get("attempt").is_some_and(Value::is_null)
                && (q["action"]!="setUpEvents" || data["active"]==true)
        }
}

pub(super) fn run()->Result<Value,&'static str>{
    let mut q=owner::input().ok_or("invalid_request")?;
    let bot=q.as_object_mut().and_then(|m|m.remove("botId")).filter(owner::id).ok_or("invalid_request")?;
    if !q["action"].is_string() || q.as_object().unwrap().keys().any(|k|!matches!(k.as_str(),
        "action"|"app"|"accountId"|"search"|"cursor"|"hookId"|"trigger"|"attempt"|"approve"|"alsoEvents"|"expectedEpoch")) {
        return Err("invalid_request");
    }
    let mut c=owner::Client::default();
    let (_,view)=owner::first_page(&mut c)?;
    c.instance=view["host"]["instance"].as_str().map(str::to_owned);
    let data=c.panel(&json!({"panel":"composio","bot":bot,"roster":view["roster_id"],"request":q}))?;
    let valid=match q["action"].as_str(){
        Some("status"|"checkLimit"|"declineKey")=>valid_status(&data),
        Some("apps")=>data["apps"].is_array(),
        Some("connections")=>data["connections"].is_array(),
        Some("connect")=>data["pending"]==true && owner::id(&data["attempt"]),
        Some("app"|"startSetup"|"setup")=>data["app"]==q["app"] && data["configured"]==true,
        Some("events"|"eventsStatus"|"setUpEvents"|"eventsByHand")=>valid_event(&q,&data),
        _=>data["ok"]==true,
    };
    valid.then_some(data).ok_or(owner::BAD)
}
