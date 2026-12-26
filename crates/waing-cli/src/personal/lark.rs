//! Local owner controls. Only the trusted provider launch accepts credentials.
use super::owner;
use serde_json::{Value,json};

pub(super) fn run() -> Result<Value,&'static str> {
    let mut q = owner::input().ok_or("invalid_request")?;
    let bot = q.as_object_mut().and_then(|m| m.remove("botId")).filter(owner::id)
        .ok_or("invalid_request")?;
    let action = q["action"].as_str().ok_or("invalid_request")?;
    let fields: &[&str] = match action {
        "state" => &[],
        "startQr" => &["region","statusCards"],
        "pollQr" | "cancelQr" => &["sessionId"],
        "connectManual" => &["region","appId","replaceAppId","statusCards"],
        "checkApproval" | "completePairing" | "disconnect" | "exportDiagnostics" => &["appId"],
        "people" => &["appId","query"],
        _ => return Err("invalid_request"),
    };
    if q.as_object().is_none_or(|m| m.iter().any(|(k,v)| k!="action"
        && (!fields.contains(&k.as_str()) || if k=="statusCards" { !v.is_boolean() } else { !v.is_string() })))
    {
        return Err("invalid_request");
    }
    let mut client = owner::Client::default();
    let (_,view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({"panel":"lark","bot":bot,"roster":view["roster_id"],"request":q}))?;
    let valid = |app: &Value| app["botId"]==bot && app["appId"].is_string()
        && q.get("appId").is_none_or(|id| id==&app["appId"])
        && matches!(app["region"].as_str(),Some("feishu"|"lark"))
        && app["enabled"].is_boolean() && app["statusCards"].is_boolean();
    let ok = match action {
        "state" => data["apps"].as_array().is_some_and(|rows| rows.iter().all(valid)),
        "startQr" => owner::id(&data["sessionId"]) && data["region"]=="feishu"
            && data["expiresAt"].is_u64() && data["status"]=="pending",
        "pollQr" => matches!(data["status"].as_str(),Some("pending"|"expired")) || valid(&data["app"]),
        "cancelQr" => data==json!({"cancelled":true}),
        "connectManual" => valid(&data["app"]) && data["status"]==data["app"]["status"],
        "checkApproval" => matches!(data["groupMsgStatus"].as_str(),Some("active"|"pending_admin"|"missing"|"unknown")),
        "completePairing" => valid(&data["app"]) && data["paired"].is_boolean(),
        "people" => data["people"].as_array().is_some_and(|rows| rows.iter().all(|v|
            v["openId"].is_string() && v["name"].is_string())),
        "exportDiagnostics" => data["json"].is_string(),
        "disconnect" => data==json!({"disconnected":true}),
        _ => false,
    };
    ok.then_some(data).ok_or(owner::BAD)
}
