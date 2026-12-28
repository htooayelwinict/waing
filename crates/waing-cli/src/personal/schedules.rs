//! Owner schedule authoring and history, bound to the same local roster.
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
        "panel":"schedules","bot":bot,"roster":view["roster_id"],"request":request
    }))?;
    let definition = |v: &Value| owner::id(&v["id"]) && v["bot"]["botId"] == bot
        && v["name"].is_string() && v["prompt"].is_string() && v["enabled"].is_boolean()
        && v["clock"].is_boolean() && v["revision"].is_u64() && v["nextRunAt"].is_u64()
        && (v["rrule"].is_string() || v["once"]["by"].is_u64());
    let history = |v: &Value| owner::id(&v["automationId"])
        && request.get("automationId").is_none_or(|id| id == &v["automationId"])
        && request.get("runId").is_none_or(|id| id == &v["id"])
        && positive(&v["id"]) && v["scheduledFor"].is_u64()
        && matches!(v["trigger"].as_str(), Some("manual" | "scheduled" | "event"))
        && matches!(v["status"].as_str(), Some("pending" | "completed" | "dispatch_failed"
            | "skipped_missed" | "skipped_unavailable"));
    let page = data["nextCursor"].is_null() || positive(&data["nextCursor"]);
    let ok = match action {
        "list" => page && data["automations"].as_array().is_some_and(|v| v.iter().all(definition)),
        "show" | "create" | "update" => definition(&data["automation"])
            && (action == "create" || data["automation"]["id"] == request["id"])
            && data["owner"] == json!({"selector":{"kind":"self"}}),
        "delete" => data == json!({"deleted":true}),
        "runNow" => history(&data["run"]) && data["run"]["automationId"] == request["id"]
            && data["run"]["trigger"] == "manual",
        "runs" if request.get("runId").is_none() =>
            page && data["runs"].as_array().is_some_and(|v| v.iter().all(history)),
        "runs" | "cancelRun" => history(&data["run"]),
        _ => false,
    };
    ok.then_some(data).ok_or(owner::BAD)
}

pub(super) fn grant(approve: bool) -> Result<Value, &'static str> {
    let input = owner::input().ok_or("invalid_request")?;
    if input.as_object().is_none_or(|m| m.len() != 4)
        || !["botId","sessionId","automationId"].iter().all(|k| owner::id(&input[*k]))
        || !input["revision"].as_i64().is_some_and(|n| n > 0) {
        return Err("invalid_request");
    }
    let (mut client, view) = super::managed()?;
    let panel = if approve { "schedule-approve" } else { "schedule-revoke" };
    let q = json!({"panel":panel,"instance":view["host"]["instance"],"roster":view["roster_id"],
        "bot":input["botId"],"rule":input["automationId"],"session":input["sessionId"],"revision":input["revision"]});
    let provider = if approve { Some(super::provider().ok_or("provider_required")?) } else { None };
    let data = client.panel_with(&q,provider)?;
    if data != json!({"approved":approve,"rule":q["rule"],"revision":q["revision"],"session":q["session"]}) {
        return Err(owner::BAD);
    }
    Ok(data)
}

fn positive(v: &Value) -> bool {
    v.as_str().is_some_and(|s| s.parse::<i64>().is_ok_and(|n| n > 0 && n.to_string() == s))
}

fn approved_shape(q:&Value)->bool {
    q.as_object().is_some_and(|m|m.len()==6)
        && ["roster","botId","sessionId","automationId"].iter().all(|k|owner::id(&q[*k]))
        && positive(&q["runId"]) && q["revision"].as_i64().is_some_and(|n|n>0)
}

fn execution_result(q:&Value,data:&Value)->bool {
    let r=&data["run"];
    data.as_object().is_some_and(|m|m.len()==2)
        && data["cursor"].as_i64().is_some_and(|n|n>0)
        && r.as_object().is_some_and(|m|m.len()==10 && m.contains_key("error"))
        && r["id"]==q["runId"] && r["automationId"]==q["automationId"]
        && r["sessionId"]==q["sessionId"] && r["revision"]==q["revision"]
        && r["scheduledFor"].is_u64() && r["createdAt"].is_u64()
        && r["occurrenceCount"].as_i64().is_some_and(|n|n>0)
        && matches!(r["trigger"].as_str(),Some("scheduled"|"manual"|"event"))
        && ((r["status"]=="completed" && r["error"].is_null())
            || (r["status"]=="dispatch_failed" && matches!(r["error"].as_str(),
                Some("runCancelled"|"providerError"))))
}

pub(super) fn execute()->Result<Value,&'static str> {
    let mut q=owner::input().ok_or("invalid_request")?;
    if !approved_shape(&q) {return Err("invalid_request");}
    let mut client=owner::Client{roster:q["roster"].as_str().map(str::to_owned),..Default::default()};
    q["panel"]=json!("schedule-run");
    let data=client.panel(&q)?;
    execution_result(&q,&data).then_some(data).ok_or(owner::BAD)
}

#[test]
fn schedule_execution_requires_the_pinned_target_and_a_matching_terminal_history() {
    let mut q=json!({"roster":"a".repeat(32),"botId":"b".repeat(32),"sessionId":"c".repeat(32),
        "automationId":"d".repeat(32),"runId":"5","revision":2});
    let mut result=json!({"run":{"id":"5","automationId":q["automationId"],"sessionId":q["sessionId"],
        "revision":2,"status":"completed","error":null,"trigger":"scheduled","createdAt":10,
        "scheduledFor":8,"occurrenceCount":1},"cursor":1});
    assert!(approved_shape(&q));
    assert!(execution_result(&q,&result));
    result["run"]["status"]=json!("pending");
    assert!(!execution_result(&q,&result));
    result["run"]["status"]=json!("completed");
    result["run"]["sessionId"]=json!("0".repeat(32));
    assert!(!execution_result(&q,&result));
    q["prompt"]=json!("arbitrary replacement");
    assert!(!approved_shape(&q));
}
