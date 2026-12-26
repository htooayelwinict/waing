use super::owner;
use serde_json::{Value,json};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn regular_memory_panel_never_tunnels_manual_runs_or_unscoped_fields() {
        assert!(allowed(&json!({"action":"edit","text":"Remember tea","revision":2})));
        assert!(allowed(&json!({"action":"lookAround.set","focus":"Follow up"})));
        assert!(allowed(&json!({"action":"upNext.seen","through":4})));
        assert!(!allowed(&json!({"action":"lookAround.lookNow"})));
        assert!(!allowed(&json!({"action":"tidyUp.now"})));
        assert!(!allowed(&json!({"action":"edit","text":"Remember tea","actor":"other"})));
        assert!(!allowed(&json!({"action":"upNext.seen","through":0})));

        let read = json!({"revision":2,"text":"- tea","lookAround":{
            "focus":"","enabled":true,"schedule":"every-4h","weekdaysOnly":false}});
        assert!(valid("read", &read));
        let mut leaked = read;
        leaked["grant"] = json!("other");
        assert!(!valid("read", &leaked));
    }

    #[test]
    fn manual_memory_reply_is_bound_to_the_explicit_operation() {
        let request = json!({"op":"a".repeat(32),"action":"lookAround.lookNow"});
        let data = json!({"op":"a".repeat(32),"revision":2,"count":5});
        assert!(valid_manual(&request, &data));
        assert!(!valid_manual(&request, &json!({"op":"b".repeat(32),"revision":2,"count":5})));
        assert!(!valid_manual(&request, &json!({"op":"a".repeat(32),"revision":2,"count":6})));
    }
}

pub(super) fn run() -> Result<Value,&'static str> {
    let mut request = owner::input().ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m|m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    let action = request["action"].as_str().ok_or("invalid_request")?;
    if !allowed(&request) {
        return Err("invalid_request");
    }
    let mut client = owner::Client::default();
    let (_,view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({"panel":"memory","bot":bot,"roster":view["roster_id"],"request":request}))?;
    valid(action, &data).then_some(data).ok_or(owner::BAD)
}

fn fields(value: &Value, count: usize) -> bool {
    value.as_object().is_some_and(|map| map.len() == count)
}

fn text(value: &Value) -> bool {
    value.as_str().is_some_and(|value| !value.trim().is_empty())
}

fn positive(value: &Value) -> bool {
    value.as_u64().is_some_and(|value| value > 0)
}

fn allowed(request: &Value) -> bool {
    let Some(action) = request["action"].as_str() else { return false };
    let fields: &[&str] = match action {
        "read" | "tidyUp.get" | "upNext.unseen" => &[],
        "edit" => &["text", "fact", "revision"],
        "forget" => &["fact"],
        "history" => &["before"],
        "undo" => &["id"],
        "tidyUp.undo" => &["rowId"],
        "tidyUp.set" => &["enabled"],
        "lookAround.set" => &["enabled", "schedule", "weekdaysOnly", "focus"],
        "suggestions.start" | "suggestions.dismiss" => &["suggestionId"],
        "upNext.seen" => &["through"],
        _ => return false,
    };
    if request.as_object().is_none_or(|map| map.keys().any(|key| key != "action" && !fields.contains(&key.as_str()))) {
        return false;
    }
    match action {
        "read" | "tidyUp.get" | "upNext.unseen" => true,
        "edit" => text(&request["text"])
            && request.get("fact").is_none_or(text)
            && request.get("revision").is_none_or(Value::is_u64),
        "forget" => text(&request["fact"]),
        "history" => request.get("before").is_none_or(positive),
        "undo" => positive(&request["id"]),
        "tidyUp.undo" => positive(&request["rowId"]),
        "tidyUp.set" => request["enabled"].is_boolean(),
        "lookAround.set" => request.get("enabled").is_none_or(Value::is_boolean)
            && request.get("weekdaysOnly").is_none_or(Value::is_boolean)
            && request.get("focus").is_none_or(|value| value.as_str().is_some_and(|s| s.chars().count() <= 500))
            && request.get("schedule").is_none_or(|value| matches!(value.as_str(),
                Some("every-4h" | "every-2h" | "twice-daily" | "mornings"))),
        "suggestions.start" | "suggestions.dismiss" => positive(&request["suggestionId"]),
        "upNext.seen" => positive(&request["through"]),
        _ => false,
    }
}

fn lines(value: &Value) -> bool {
    value.as_array().is_some_and(|lines| lines.iter().all(Value::is_string))
}

fn history_actor(value: &Value) -> bool {
    match value.as_str() {
        Some("owner" | "tidy") => true,
        Some(value) => value.strip_prefix("undo:").is_some_and(|id|
            id.parse::<u64>().is_ok_and(|number| number > 0)),
        None => false,
    }
}

fn valid(action: &str, data: &Value) -> bool {
    match action {
        "read" => fields(data, 3) && data["revision"].is_u64() && data["text"].is_string()
            && fields(&data["lookAround"], 4) && data["lookAround"]["focus"].is_string()
            && data["lookAround"]["enabled"].is_boolean()
            && matches!(data["lookAround"]["schedule"].as_str(),
                Some("every-4h" | "every-2h" | "twice-daily" | "mornings"))
            && data["lookAround"]["weekdaysOnly"].is_boolean(),
        "edit" => fields(data, 2) && data["revision"].is_u64() && data["alreadyInMemory"].is_boolean(),
        "forget" => fields(data, 1) && data["forgot"].is_boolean(),
        "history" => fields(data, 2) && data["more"].is_boolean() && data["rows"].as_array().is_some_and(|rows|
            rows.len() <= 8 && rows.iter().all(|row| fields(row, 5) && positive(&row["id"])
                && row["at"].is_i64() && history_actor(&row["by"])
                && lines(&row["added"]) && lines(&row["removed"]))),
        "undo" | "tidyUp.undo" => fields(data, 1) && data["undone"].is_boolean(),
        "tidyUp.get" => fields(data, 1) && fields(&data["tidyUp"], 3)
            && data["tidyUp"]["enabled"].is_boolean() && data["tidyUp"]["running"].is_boolean()
            && (data["tidyUp"]["rowId"].is_null() || positive(&data["tidyUp"]["rowId"])),
        "upNext.unseen" => fields(data, 2) && data["unseen"].is_boolean()
            && data["suggestions"].as_array().is_some_and(|rows| rows.len() <= 50 && rows.iter().all(|row|
                fields(row, 6) && positive(&row["id"]) && row["title"].is_string() && row["why"].is_string()
                && row["ask"].is_string() && (row["link"].is_null() || row["link"].is_string())
                && row["unseen"].is_boolean())),
        "suggestions.start" => fields(data, 2) && data["ok"] == true && data["ask"].is_string(),
        "suggestions.dismiss" | "lookAround.set" | "upNext.seen" | "tidyUp.set" => fields(data, 1) && data["ok"] == true,
        _ => false,
    }
}

fn valid_manual(request: &Value, data: &Value) -> bool {
    fields(data, 3) && data["op"] == request["op"] && data["revision"].is_u64()
        && data["count"].as_u64().is_some_and(|count| match request["action"].as_str() {
            Some("lookAround.lookNow") => count <= 5,
            Some("tidyUp.now") => count == 0,
            _ => false,
        })
}

pub(super) fn manual() -> Result<Value,&'static str> {
    let mut q=owner::input().ok_or("invalid_request")?;
    if q.as_object().is_none_or(|m|m.len()!=5)
        || !["botId","op","roster"].iter().all(|k|owner::id(&q[*k]))
        || !q["revision"].is_u64()
        || !matches!(q["action"].as_str(),Some("lookAround.lookNow"|"tidyUp.now")) {
        return Err("invalid_request");
    }
    let mut client=owner::Client {roster:q["roster"].as_str().map(str::to_owned),..Default::default()};
    q["panel"]=json!("memory-run");
    let data=client.panel(&q)?;
    valid_manual(&q, &data).then_some(data).ok_or(owner::BAD)
}
