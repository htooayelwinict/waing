//! Local owner work inquiries, link reset and retained run retries.
use super::owner;
use serde_json::{Value, json};

#[cfg(test)]
#[path = "work/tests.rs"]
mod tests;

pub(super) fn run() -> Result<Value, &'static str> {
    let mut request = owner::input().ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m| m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    if !allowed(&request) { return Err("invalid_request"); }
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let result = client.panel(&json!({
        "panel":"work","bot":bot,"roster":view["roster_id"],"request":request
    }))?;
    valid(&request, &result).then_some(result).ok_or(owner::BAD)
}

fn fields(v: &Value, n: usize) -> bool {
    v.as_object().is_some_and(|m| m.len() == n)
}

fn allowed(q:&Value)->bool {
    let Some(action)=q["action"].as_str() else {return false};
    let keys:&[&str]=match action {
        "list"=>&["chatId","offset","limit"],
        "forget"=>&["chatId"],
        "sendRunAgain"=>&["sessionId","runId"],
        "inspect"=>&["workId","generation"],
        "chooseBase"=>&["workId","generation","operationId","base"],
        "steer"=>&["workId","generation","operationId","text"],
        "stop"|"releaseBotHome"=>&["workId","generation","operationId"],
        "takeOver"=>&["workId","generation","operationId","chat","goal"],
        _=>return false,
    };
    if q.as_object().is_none_or(|m|m.keys().any(|key|key!="action"&&!keys.contains(&key.as_str()))) {
        return false;
    }
    let positive=|key:&str|q[key].as_i64().is_some_and(|value|value>0);
    let operation=||owner::id(&q["operationId"]);
    let prose=|key:&str|q[key].as_str().is_some_and(|text|!text.trim().is_empty()
        && text.encode_utf16().count()<=4000&&!text.chars().any(|c|c.is_control()&&c!='\n'));
    match action {
        "list"=>q.get("chatId").is_none_or(owner::id)
            && q.get("offset").is_none_or(|value|value.as_i64().is_some_and(|n|n>=0))
            && q.get("limit").is_none_or(|value|value.as_i64().is_some_and(|n|(1..=100).contains(&n))),
        "forget"=>owner::id(&q["chatId"]),
        "sendRunAgain"=>owner::id(&q["sessionId"])&&q["runId"].as_str().is_some_and(|id|
            !id.is_empty()&&id.len()<=128&&!id.chars().any(char::is_control)),
        "inspect"=>positive("workId")&&positive("generation"),
        "chooseBase"=>positive("workId")&&positive("generation")&&operation()
            && q["base"].as_str().is_some_and(|base|matches!(base.len(),40|64)
                &&base.bytes().all(|byte|byte.is_ascii_hexdigit()&&!byte.is_ascii_uppercase())),
        "steer"=>positive("workId")&&positive("generation")&&operation()&&prose("text"),
        "stop"|"releaseBotHome"=>positive("workId")&&positive("generation")&&operation(),
        "takeOver"=>positive("workId")&&positive("generation")&&operation()
            &&matches!(q["chat"].as_str(),Some("home"|"new"))
            &&q.get("goal").is_none_or(|_|prose("goal")),
        _=>false,
    }
}

fn row(v: &Value, detail: bool) -> bool {
    if !owner::id(&v["chatId"]) || !v["generation"].as_i64().is_some_and(|n| n > 0) {
        return false;
    }
    match v["kind"].as_str() {
        Some("link") => !detail && fields(v, 5) && v["current"].is_boolean() && v["state"] == "unknown",
        Some("reservation") => {
            let bound = v["workId"].as_i64().is_some_and(|n| n > 0)
                && v["itemId"].is_string() && matches!(v["state"].as_str(), Some("unknown" | "settled"));
            if !detail { return bound && fields(v, 6); }
            let report = v.get("report").is_some_and(|r|
                if v["state"] == "unknown" { r.is_null() } else { r.is_string() });
            let workspace = v.get("workspace");
            bound && report && fields(v, 7 + usize::from(workspace.is_some()))
                && workspace.is_none_or(|w| fields(w, 3) && w["branch"].is_string()
                    && ["checks","pullRequest"].iter().all(|k|
                        w.get(*k).is_some_and(|s| s.is_null() || s.is_string())))
        }
        _ => false,
    }
}

fn valid(r: &Value, data: &Value) -> bool {
    match r["action"].as_str() {
        Some("list") => fields(data, 2) && data["more"].is_u64()
            && data["work"].as_array().is_some_and(|rows| {
                rows.len() as u64 <= r["limit"].as_u64().unwrap_or(50).min(100)
                    && rows.iter().all(|v| row(v, false) && r.get("chatId").is_none_or(|id| v["chatId"] == *id))
            }),
        Some("inspect") => row(data, true) && data.get("workspace").is_none()
            && data["workId"] == r["workId"] && data["generation"] == r["generation"],
        Some("forget") => fields(data, 1) && data["forgotten"].is_boolean(),
        Some("sendRunAgain") => fields(data, 1) && owner::id(&data["sessionId"])
            && data["sessionId"] == r["sessionId"],
        Some("chooseBase") => fields(data, 1) && data["base"].is_string() && data["base"] == r["base"],
        Some("stop") => data == &json!({"stopRequested":true}),
        Some("steer") => data == &json!({"steered":true}),
        Some("takeOver") => fields(data, 1) && owner::id(&data["sessionId"]),
        Some("releaseBotHome") => fields(data, 1) && data["released"].is_u64(),
        _ => false,
    }
}
