//! Only public selectors cross the owner socket. Credentials are read through
//! the host's private configuration path and never accepted as setup input.
use super::owner;
use serde_json::{Value, json};

#[cfg(test)]
#[path = "telegram/tests.rs"]
mod tests;

fn numeric(v: &Value) -> bool {
    v.as_str().is_some_and(|s| (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit()))
}

fn pairing(v: &Value) -> bool {
    v.as_str().is_some_and(|s| (1..=256).contains(&s.len()) && s.bytes().all(|b|
        b.is_ascii_alphanumeric() || matches!(b,b'-'|b'_')))
}

fn fields(v: &Value, n: usize) -> bool {
    v.as_object().is_some_and(|m| m.len() == n)
}

fn allowed(r: &Value) -> bool {
    let approved = r["approve"] == true;
    match r["action"].as_str() {
        Some("state") => fields(r, 1),
        Some("startPairing" | "connectToken") => approved && (fields(r, 2)
            || fields(r, 3) && numeric(&r["replaceTelegramBotId"])),
        Some("pollPairing" | "clearWebhookAndConnect") =>
            approved && fields(r, 3) && pairing(&r["pairingId"]),
        Some("cancelPairing") => fields(r, 2) && pairing(&r["pairingId"]),
        Some("claimState" | "exportDiagnostics") => fields(r, 2) && numeric(&r["telegramBotId"]),
        Some("retry" | "disconnect" | "checkPrivacy") =>
            approved && fields(r, 3) && numeric(&r["telegramBotId"]),
        Some("people") => fields(r, 3) && numeric(&r["telegramBotId"])
            && r["query"].as_str().is_some_and(|q| q.encode_utf16().count() <= 200
                && !q.contains(':') && !q.contains('=') && !q.chars().any(char::is_control)),
        _ => false,
    }
}

fn poll_state(v: &Value) -> bool {
    matches!(v.as_str(), Some("disconnected" | "starting" | "disabled" | "running" |
        "unavailable" | "auth_error" | "retrying" | "conflict"))
}

fn privacy(v: &Value, unknown: bool) -> bool {
    ["canJoinGroups","canReadAllGroupMessages","hasTopicsEnabled"].iter()
        .all(|key| v.get(*key).is_some_and(|flag| flag.is_boolean() || unknown && flag.is_null()))
}

fn valid(r: &Value, data: &Value) -> bool {
    match r["action"].as_str() {
        Some("state") => fields(data, 1) && data["bots"].as_array().is_some_and(|bots|
            bots.len() <= 1 && bots.iter().all(|v| fields(v, 6) && owner::id(&v["botId"])
                && numeric(&v["telegramBotId"]) && privacy(v,true) && poll_state(&v["pollState"]))),
        Some("claimState") => fields(data, 2) && data["status"] == "unverified"
            && data["telegramBotId"] == r["telegramBotId"],
        Some("connectToken" | "checkPrivacy") => fields(data, 5) && privacy(data,false)
            && numeric(&data["telegramBotId"]) && if r["action"] == "connectToken" {
                data["status"] == "verified" && r.get("replaceTelegramBotId")
                    .is_none_or(|id| id == &data["telegramBotId"])
            } else { data["status"] == "ok" && data["telegramBotId"] == r["telegramBotId"] },
        Some("startPairing") => fields(data, 2) && pairing(&data["pairingId"]) && data["expiresAt"].is_i64(),
        Some("pollPairing" | "clearWebhookAndConnect" | "cancelPairing") => match data["status"].as_str() {
            Some("expired" | "canceled" | "webhook_conflict") => fields(data, 1),
            Some("pending") => fields(data, 2) && data["expiresAt"].is_i64(),
            Some("connected") => fields(data, 2) && numeric(&data["telegramBotId"]),
            _ => false,
        },
        Some("retry") => data == &json!({"retrying":true}),
        Some("disconnect") => data == &json!({"disconnected":true}),
        Some("people") => fields(data, 1) && data["people"].as_array().is_some_and(|rows|
            rows.len() <= 100 && rows.iter().all(|v| fields(v, 2) && numeric(&v["userId"])
                && v["name"].as_str().is_some_and(|s| s.encode_utf16().count() <= 200 &&
                    !s.contains(':') && !s.chars().any(char::is_control)))),
        Some("exportDiagnostics") => {
            let Some(id) = r["telegramBotId"].as_str().filter(|s| s.is_ascii()) else { return false };
            let suffix = if id.len() > 3 { &id[id.len()-3..] } else { "" };
            fields(data, 8) && data["schemaVersion"] == 1
                && data["maskedBotId"] == format!("***{suffix}") && privacy(data,true)
                && poll_state(&data["pollState"]) && data["pollingConflict"] == (data["pollState"] == "conflict")
                && data.get("lastErrorKind").is_some_and(|e| e.is_null()
                    || matches!(e.as_str(), Some("auth_error" | "conflict" | "unavailable")))
        }
        _ => false,
    }
}

pub(super) fn run() -> Result<Value, &'static str> {
    let mut r = owner::input().ok_or("invalid_request")?;
    let bot = r.as_object_mut().and_then(|m| m.remove("botId")).filter(owner::id).ok_or("invalid_request")?;
    if !allowed(&r) { return Err("invalid_request"); }
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({"panel":"telegram","bot":bot,"roster":view["roster_id"],"request":r}))?;
    if fields(&data, 1) && let Some(error) = data["error"].as_str() {
        return Err(["managed_pairing_unavailable","not_connected","token_in_use","unauthorized",
            "webhook_conflict","rate_limited","unavailable","uncertain"].into_iter()
            .find(|code| *code == error).unwrap_or(owner::BAD));
    }
    if r["action"] == "state" && data["bots"][0].is_object() && data["bots"][0]["botId"] != bot {
        return Err(owner::BAD);
    }
    valid(&r, &data).then_some(data).ok_or(owner::BAD)
}
