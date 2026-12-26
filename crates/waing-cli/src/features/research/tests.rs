use super::*;
use std::{path::Path, sync::Arc};

#[path = "../../../tests/fixtures/mcp/trace.rs"]
mod trace;

fn run(feature: &dyn Feature, args: &Value, stop: &AtomicBool) -> ToolOutcome {
    let child: crate::compose::Child = Arc::new(|_, _, _, _, _, _| panic!("unexpected child"));
    let held = crate::compose::Secrets::default();
    let chat = Chat {
        id: "fixture",
        file: None,
        cwd: Path::new("/"),
        secret: Some("fixture-private-key"),
        child: &child,
        bound: &Default::default(),
        held: [&held, &held],
    };
    let call = json!({"name":"research","arguments":args});
    feature.execute_outcome(&chat, &call, &ToolExecution::new(stop))
}

fn text(result: &ToolOutcome) -> &str {
    match &result.content {
        ToolContent::Text(s) => s,
        _ => panic!("the evidence server only returns text"),
    }
}

#[test]
fn python_facade_schema_requests_events_and_result_hook() {
    let reference: Value =
        serde_json::from_str(include_str!("../../../tests/fixtures/mcp/reference.json")).unwrap();
    let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
    let events = seen.clone();
    let feature = bind(
        SERVER,
        true,
        |_, _| true,
        move |name, args, _| {
            events.lock().unwrap().push(json!(["call", name, args]));
            Ok(json!({"content":[{"type":"text","text":format!("answer:{name}")}]}))
        },
    )
    .unwrap()
    .unwrap();
    let tools = feature.tools();
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0].name(), "research");
    assert_eq!(tools[0].definition["parameters"], reference["schema"]);
    assert_eq!(json!([SKILL]), reference["skills"]);
    let cancelled = run(&*feature, &json!({}), &AtomicBool::new(true));
    assert!(cancelled.is_error && cancelled.details.is_none());
    assert!(text(&cancelled).contains("cancelled"));
    assert!(seen.lock().unwrap().is_empty());
    let mut observed = Vec::new();
    for row in reference["research"].as_array().unwrap() {
        let outcome = run(&*feature, &row["request"], &AtomicBool::new(false));
        assert!(!outcome.is_error);
        assert_eq!(json!([text(&outcome)]), row["text"]);
        assert_eq!(json!(text(&outcome).len()), row["bytes"]);
        assert_eq!(outcome.details, Some(json!({"waingMcp":row["marker"]})));
        let sent = std::mem::take(&mut *seen.lock().unwrap());
        assert_eq!(json!(sent), row["events"]);
        let finalized = feature.after_tool_outcome(outcome);
        assert_eq!(json!(finalized.is_error), row["marker"]["isError"]);
        observed.push(json!({
            "request":row["request"], "events":sent,
            "text":[text(&finalized)], "bytes":text(&finalized).len(),
            "marker":finalized.details.as_ref().unwrap()["waingMcp"]
        }));
    }
    trace::compare("research", &[tools[0].name()], &Value::Array(observed));
}

#[test]
fn unqualified_denied_cancelled_and_malformed_never_dispatch() {
    for (name, qualified) in [("other", true), (SERVER, false)] {
        assert!(bind(name, qualified, |_, _| true, |_, _, _| panic!()).is_err());
    }
    let feature = bind(SERVER, true, |op, _| op != "attend", |_, _, _| panic!())
        .unwrap()
        .unwrap();
    let id = format!("run-{}", "a".repeat(32));
    for args in [
        json!(null),
        json!({"operation":"status","run_id":id,"wait_seconds":51}),
        json!({"operation":"query","run_id":id,"question":"two words"}),
        json!({"operation":"recent","limit":0}),
        json!({"operation":"recent","tool":"tools.list"}),
        json!({"operation":"attend","run_id":id,"action":"capture_own_browser"}),
        json!({"operation":"start","request":"fixture-private-key"}),
        json!({"operation":"start","request":"test","candidate_ids":["invalid"]}),
        json!({"operation":"discover","request":"test","discovery_id":format!("discovery-{}", "a".repeat(32))}),
    ] {
        let result = run(&*feature, &args, &AtomicBool::new(false));
        assert!(feature.after_tool_outcome(result).is_error, "{args}");
    }
    assert!(run(&*feature, &json!({}), &AtomicBool::new(true)).is_error);
}

#[test]
fn cancellation_discards_late_results() {
    let feature = bind(
        SERVER,
        true,
        |_, _| true,
        |_, _, signal| {
            signal.store(true, Ordering::SeqCst);
            Ok(json!({"content":[{"type":"text","text":"late answer"}]}))
        },
    )
    .unwrap()
    .unwrap();
    let result = run(&*feature, &json!({}), &AtomicBool::new(false));
    assert!(result.is_error && result.details.is_none());
    assert!(!text(&result).contains("late answer"));
}

fn evidence(payload: Value) -> Value {
    json!({
        "content":[{"type":"text","text":payload.to_string()}],
        "structuredContent":payload,
        "isError":false
    })
}

#[test]
fn installed_replies_must_belong_to_the_requested_run_before_projection() {
    let requested = format!("run-{}", "a".repeat(32));
    let other = format!("run-{}", "b".repeat(32));
    let args = json!({"run_id":requested});
    for (name, payload) in [
        ("research_status", json!({"run":{"id":other}})),
        ("research_cancel", json!({"run":{"id":other}})),
        ("research_resume", json!({"run_id":other})),
        ("research_query", json!({"run_id":other})),
        ("research_export", json!({"receipt":{"run_id":other},"page":"omit"})),
        ("research_export", json!({"page":"missing receipt"})),
        ("research_start", json!({"run_id":"malformed"})),
        ("tools/list", json!({"tools":[]})),
    ] {
        assert!(package_result(name, &args, evidence(payload)).is_err(), "{name}");
    }
    let discovery = format!("discovery-{}", "c".repeat(32));
    let retrieval = json!({"discovery_id":discovery});
    let mismatched = evidence(json!({"discovery_id":format!("discovery-{}", "d".repeat(32))}));
    assert!(package_result("research_discover", &retrieval, mismatched).is_err());
    let mut conflicting = evidence(json!({"run_id":requested}));
    conflicting["content"][0]["text"] = json!(json!({"run_id":other}).to_string());
    assert!(package_result("research_query", &args, conflicting).is_err());
}

#[test]
fn synthetic_research_keeps_the_receipt_across_rebind_and_never_opens_a_browser() {
    let run_id = format!("run-{}", "a".repeat(32));
    let cancelled_id = format!("run-{}", "b".repeat(32));
    let operations = Arc::new(Mutex::new(Vec::<String>::new()));
    let bind_server = || {
        let calls = operations.clone();
        let id = run_id.clone();
        let second = cancelled_id.clone();
        bind(
            SERVER, true,
            |op, _| super::super::research_install::unattended(op),
            move |name, args, _| {
                calls.lock().unwrap().push(name.to_owned());
                let payload = match name {
                    "research_start" => json!({"run_id":id,"state":"queued"}),
                    "research_status" => {
                        assert_eq!(args["wait_seconds"], 1);
                        json!({"run":{"id":id,"state":"failed"},"attention":["decision pending"],
                               "blocked":[{"reason":"browser unavailable"}]})
                    }
                    "research_query" => {
                        assert_eq!(args["limit"], 1);
                        let next = match args["cursor"].as_str() {
                            None => Some("next"),
                            Some("next") => None,
                            _ => panic!("unexpected cursor"),
                        };
                        json!({"run_id":id,"claims":[],"next_cursor":next})
                    }
                    "research_export" => json!({"receipt":{"run_id":id},"page":"private"}),
                    "research_cancel" => json!({"run":{"id":second,"state":"cancelled"}}),
                    _ => panic!("unexpected server operation {name}"),
                };
                package_result(name, args, evidence(payload))
            },
        ).unwrap().unwrap()
    };
    let call = |server: &dyn Feature, request: Value| -> Value {
        let outcome = run(server, &request, &AtomicBool::new(false));
        assert!(!outcome.is_error);
        let result = server.after_tool_outcome(outcome);
        assert!(!result.is_error);
        let marker = &result.details.as_ref().unwrap()["waingMcp"];
        assert_eq!(marker["operation"], request["operation"]);
        assert_eq!(marker["facade"], "research");
        assert_eq!(marker["hasStructuredContent"], true);
        assert!(text(&result).len() <= 50 * 1024);
        serde_json::from_str(text(&result)).unwrap()
    };
    let first = bind_server();
    let started = call(&*first, json!({
        "operation":"start","request":"Synthetic storefront","targets":["https://fixture.invalid/"]
    }));
    assert_eq!(started["run_id"], run_id);
    drop(first);
    let server = bind_server();
    let status = call(&*server, json!({"operation":"status","run_id":started["run_id"],"wait_seconds":1}));
    assert_eq!(status["run"]["state"], "failed");
    assert_eq!(status["attention"][0], "decision pending");
    for request in [
        json!({"operation":"follow_up","run_id":run_id}),
        json!({"operation":"attend","run_id":run_id,"action":"capture"}),
        json!({"operation":"attend","run_id":run_id,"action":"capture_own_browser"}),
    ] {
        let denied = run(&*server, &request, &AtomicBool::new(false));
        assert!(server.after_tool_outcome(denied).is_error);
    }
    let mut query = json!({"operation":"query","run_id":run_id,"question":"price","limit":1});
    let page = call(&*server, query.clone());
    query["cursor"] = page["next_cursor"].clone();
    assert!(call(&*server, query)["next_cursor"].is_null());
    let export = call(&*server, json!({"operation":"export","run_id":run_id,"format":"markdown"}));
    assert_eq!(export, json!({"receipt":{"run_id":run_id}}));
    let cancelled = call(&*server, json!({"operation":"cancel","run_id":cancelled_id}));
    assert_eq!(cancelled["run"]["state"], "cancelled");
    assert_eq!(operations.lock().unwrap().as_slice(), [
        "research_start", "research_status", "research_query", "research_query",
        "research_export", "research_cancel",
    ]);
}

#[test]
fn export_projects_before_output_guard_and_spills_are_session_scoped() {
    let feature = bind(SERVER, true, |_, _| true, |name, _, _| {
        let payload = if name == "research_export" {
            json!({"page":"private".repeat(12000),"receipt":"saved"})
        } else {
            json!({"response":"λ".repeat(30000),"omitted":"fixture-private-key"})
        };
        Ok(json!({"content":[{"type":"text","text":payload.to_string()}],"structuredContent":payload}))
    }).unwrap().unwrap();
    let request =
        json!({"operation":"export","run_id":format!("run-{}", "a".repeat(32)),"format":"csv"});
    let output = run(&*feature, &request, &AtomicBool::new(false));
    assert_eq!(text(&output), r#"{"receipt":"saved"}"#);
    assert_eq!(output.details.unwrap()["waingMcp"]["spilled"], false);
    let output = run(&*feature, &json!({}), &AtomicBool::new(false));
    assert!(text(&output).len() < 4400);
    let marker = &output.details.as_ref().unwrap()["waingMcp"];
    assert_eq!(marker["truncatedBy"], "bytes");
    let path = Path::new(marker["spillPath"].as_str().unwrap());
    let data = std::fs::read_to_string(path).unwrap();
    assert!(!data.contains("fixture-private-key"));
    drop(feature);
    assert!(!path.exists());
}
