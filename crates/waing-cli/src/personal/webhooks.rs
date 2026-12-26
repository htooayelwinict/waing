//! Owner inspection only. Key reveal, rotation and sender secret setup have
//! no CLI route. Never forward a credential-bearing request to the panel.
use super::owner;
use serde_json::{Value,json};

#[cfg(test)]
#[path = "webhooks/tests.rs"]
mod tests;

fn safe(v: &Value) -> bool {
    let raw = v.to_string().to_ascii_lowercase();
    !["://","whsec_","bearer ","authorization","password","secret","token","api_key",
        "signing_key","private_key"].iter().any(|s| raw.contains(*s))
}

fn fields(v:&Value,n:usize) -> bool { v.as_object().is_some_and(|m| m.len()==n) }
fn id(v:&Value,prefix:&str,n:usize) -> bool {
    v.as_str().and_then(|s| s.strip_prefix(prefix)).is_some_and(|v|
        v.len()==n && v.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn parse(mut r:Value) -> Result<(String,Value), &'static str> {
    let bot = r.as_object_mut().and_then(|m| m.remove("botId")).filter(owner::id)
        .ok_or("invalid_request")?;
    let ok = if r["action"]=="list" { fields(&r,1) }
    else if !id(&r["hookId"],"wh_",16) { false }
    else {
        match r["action"].as_str() {
            Some("card"|"calls"|"delete") => fields(&r,2),
            Some("check") => fields(&r,2) || fields(&r,3) && r["filters"].is_object() && safe(&r["filters"]),
            Some("call") => fields(&r,3) && id(&r["callId"],"call_",20),
            Some("sample") => fields(&r,3) && r["operationId"].as_str().is_some_and(|s|
                !s.trim().is_empty() && s.len()<=256 && !s.chars().any(char::is_control))
                && safe(&r["operationId"]),
            Some("pause") => fields(&r,3) && r["paused"].is_boolean(),
            _ => false,
        }
    };
    if !ok { return Err("invalid_request"); }
    Ok((bot.as_str().ok_or("invalid_request")?.to_owned(),r))
}

fn valid(bot:&str,q:&Value,v:&Value) -> bool {
    let card = |row:&Value| fields(row,8) && row["botId"]==bot && id(&row["hookId"],"wh_",16)
        && owner::id(&row["automationId"]) && matches!(row["state"].as_str(),Some("live"|"paused"|"orphaned"))
        && row.get("adapter").is_some_and(|a| a.is_null() || a=="standard")
        && row["pendingCalls"].is_u64() && row["keyGeneration"].as_u64().is_some_and(|n| n>0)
        && row.get("previousKeyExpiresAt").is_some_and(|at| at.is_null() || at.is_u64());
    match q["action"].as_str() {
        Some("list") => fields(v,1) && v["hooks"].as_array().is_some_and(|rows| rows.iter().all(card)),
        Some("card") => card(v) && v["hookId"]==q["hookId"],
        Some("calls") => fields(v,1) && v["calls"].as_array().is_some_and(|rows|
            rows.len()<=100 && rows.iter().all(|r| fields(r,5) && id(&r["callId"],"call_",20)
                && r["receivedAt"].is_u64() && r["sample"].is_boolean()
                && matches!(r["state"].as_str(),Some("queued"|"ignored"|"delivered"|"cancelled"))
                && r.get("runId").is_some_and(|id| id.is_null() || id.is_u64()))),
        Some("call") => fields(v,2) && v["callId"]==q["callId"] && safe(&v["text"])
            && v["text"].as_str().is_some_and(|s| s=="Webhook body not retained"
                || s.starts_with("Untrusted webhook data\n")),
        Some("check") => fields(v,4) && ["matched","unmatched","ignored","unknown"]
            .iter().all(|k| v[*k].as_u64().is_some_and(|n| n<=100)),
        Some("sample") => fields(v,1) && id(&v["callId"],"call_",20),
        Some("pause") => v==&json!({"paused":q["paused"],"pending":false}),
        Some("delete") => v==&json!({"removed":true,"pending":false}),
        _ => false,
    }
}

pub(super) fn run() -> Result<Value, &'static str> {
    let (bot,request) = parse(owner::input().ok_or("invalid_request")?)?;
    let mut client = owner::Client::default();
    let (_,view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({"panel":"webhooks","bot":bot,
        "roster":view["roster_id"],"request":request}))?;
    valid(&bot,&request,&data).then_some(data).ok_or(owner::BAD)
}
