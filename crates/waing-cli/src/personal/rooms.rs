//! Group actions use the local owner handshake and never bootstrap a provider.
use super::owner;
use serde_json::{Value, json};

pub(super) fn run() -> Result<Value, &'static str> {
    let mut request = owner::input().ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m| m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    let action = request["action"].as_str().ok_or("invalid_request")?;
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({
        "panel":"rooms","bot":bot,"roster":view["roster_id"],"request":request
    }))?;
    let group = &data["group"];
    let bound = group["id"] == request["groupId"] && owner::id(&group["id"]);
    let ok = match action {
        "list" => data["groups"].as_array().is_some_and(|rows|
            rows.iter().all(|r| owner::id(&r["id"]) && r["revision"].is_u64())),
        "create" => owner::id(&group["id"]) && group["revision"] == 1,
        "update" | "renameThread" => bound && group["revision"].is_u64(),
        "newThread" => bound && owner::id(&data["threadId"]),
        "read" => bound && data["members"].is_array() && data["more"].is_boolean()
            && data["messages"].as_array().is_some_and(|rows| rows.iter().all(message)),
        "turnRows" => data["items"].as_array().is_some_and(|items| items.len() == 1
            && turn(&items[0]) && items[0]["operationId"] == request["operationId"]),
        "send" => data["message"]["messageId"] == request["messageId"] && message(&data["message"]),
        "stop" => data["throughSequence"].is_u64() && data["pendingStopped"].is_u64()
            && data["stopPending"].is_u64(),
        "reorder" => data == json!({"ok":true}),
        "delete" => data == json!({"deleted":true}),
        _ => false,
    };
    ok.then_some(data).ok_or(owner::BAD)
}

fn message(v: &Value) -> bool {
    v["messageId"].is_string() && v["text"].is_string() && v["sequence"].is_u64()
        && v["turns"].as_array().is_some_and(|rows| rows.iter().all(|t| {
            turn(t) && t["messageId"] == v["messageId"] && t["sequence"] == v["sequence"]
        }))
}

fn turn(v: &Value) -> bool {
    ["operationId", "botId", "sessionId"].iter().all(|k| owner::id(&v[*k]))
        && v["epoch"].as_u64().is_some_and(|n| n > 0) && v["generation"] == 1
        && matches!(v["state"].as_str(), Some("pending" | "stopped" | "withdrawn" |
            "admitted" | "uncertain" | "stopping" | "cancelled" | "completed" | "failed"))
}
