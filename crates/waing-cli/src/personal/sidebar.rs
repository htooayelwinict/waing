//! Read-only local owner view. The host owns filtering and the page cursor.
use super::owner;
use serde_json::{Value, json};

#[cfg(test)]
mod tests {
    use super::*;

    fn first(enabled: bool) -> Value {
        json!({"roster_id":"a".repeat(32),"host":{"instance":"b".repeat(32)},"enabled":enabled})
    }

    fn bot(paused: bool) -> Value {
        json!({"id":"c".repeat(32),"name":"Atlas","paused":paused,"revision":7})
    }

    fn response(enabled: bool, bots: Value) -> Value {
        json!({"bots":bots,"enabled":enabled,"revision":7,
            "roster_id":"a".repeat(32),"host":{"instance":"b".repeat(32)}})
    }

    #[test]
    fn sidebar_rejects_host_switch_stale_pages_filter_and_skip_bypass() {
        let view = json!({"limit":1,"hidePausedBots":true});
        let data = response(true, json!([bot(false)]));
        assert!(valid(&first(true), 7, &view, &data));

        let mut switched = data.clone();
        switched["host"]["instance"] = json!("d".repeat(32));
        assert!(!valid(&first(true), 7, &view, &switched));

        let mut stale = data.clone();
        stale["next"] = json!({"offset":2,"snapshot":"e".repeat(64)});
        let cursor = json!({"limit":1,"hidePausedBots":true,
            "cursor":{"offset":1,"snapshot":"f".repeat(64)}});
        assert!(!valid(&first(true), 7, &cursor, &stale));

        assert!(!valid(&first(true), 7, &view, &response(true, json!([bot(true)]))));
        assert!(!valid(&first(false), 7, &json!({}), &response(false, json!([bot(false)]))));
    }
}

fn valid_view(view: &Value) -> bool {
    view.as_object().is_some_and(|fields| fields.iter().all(|(key, value)| match key.as_str() {
        "hidePausedBots" | "hideSleepingBots" | "hideSharedBots" |
        "hidePoppedOutBots" | "hideSleepingWorkers" => value.is_boolean(),
        "sortBy" => value.is_string(),
        "limit" => value.as_u64().is_some_and(|n| (1..=100).contains(&n)),
        "cursor" => value.as_object().is_some_and(|m| m.len() == 2)
            && value["offset"].as_u64().is_some_and(|n| n > 0)
            && value["snapshot"].as_str().is_some_and(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())),
        _ => false,
    }))
}

fn valid(first: &Value, revision: u64, view: &Value, data: &Value) -> bool {
    let Some(rows) = data["bots"].as_array() else { return false };
    let limit = view["limit"].as_u64().unwrap_or(50);
    if !valid_view(view)
        || data.as_object().is_none_or(|m| m.len() != 5 + usize::from(m.contains_key("next")))
        || data["roster_id"] != first["roster_id"] || data["host"] != first["host"]
        || data["enabled"] != first["enabled"] || data["revision"] != revision
        || rows.len() as u64 > limit || rows.iter().any(|bot| !owner::valid_bot(bot, revision))
        || (view["hidePausedBots"] == true && rows.iter().any(|bot| bot["paused"] == true))
        || (data["enabled"] == false && (!rows.is_empty() || data.get("next").is_some()))
    {
        return false;
    }
    if let Some(next) = data.get("next") {
        let start = view["cursor"]["offset"].as_u64().unwrap_or(0);
        if rows.len() as u64 != limit || next.as_object().is_none_or(|m| m.len() != 2)
            || next["offset"].as_u64() != start.checked_add(limit)
            || next["snapshot"].as_str().is_none_or(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
            || (start > 0 && next["snapshot"] != view["cursor"]["snapshot"])
        {
            return false;
        }
    }
    true
}

pub(super) fn read() -> Result<Value, &'static str> {
    let view = owner::input().filter(Value::is_object).ok_or("invalid_request")?;
    if !valid_view(&view) {
        return Err("invalid_request");
    }
    let mut client = owner::Client::default();
    let (revision, first) = owner::first_page(&mut client)?;
    client.instance = first["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({
        "panel":"sidebar", "roster":first["roster_id"], "revision":revision, "view":view
    }))?;
    if !valid(&first, revision, &view, &data) {
        return Err(owner::BAD);
    }
    Ok(data)
}
