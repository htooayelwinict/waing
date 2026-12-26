//! Replay the Python adapter's synthetic protocol examples without a network.
#![cfg(unix)]
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, atomic::AtomicBool};
use waing_host::integrations::proxy::Proxy;

#[path = "fixtures/mcp/trace.rs"]
mod trace;

fn reference() -> Value {
    serde_json::from_str(include_str!("fixtures/mcp/reference.json")).unwrap()
}

#[test]
fn release_comparison_requires_both_python_inputs() {
    let path = Some("receipt.json".into());
    let revision = Some("a".repeat(40).into());
    assert_eq!(trace::inputs(None, None, None), Ok(None));
    for (file, commit) in [
        (None, None),
        (path.clone(), None),
        (None, revision.clone()),
        (path.clone(), Some("short".into())),
    ] {
        assert!(trace::inputs(Some("1".into()), file, commit).is_err());
    }
    assert!(trace::inputs(Some("typo".into()), None, None).is_err());
    assert!(trace::inputs(None, path.clone(), None).is_err());
    assert!(trace::inputs(Some("1".into()), path, revision).unwrap().is_some());
}

#[test]
fn full_trace_rejects_changed_fields_and_extra_or_reordered_effects() {
    let fixture = reference();
    for (profile, name) in [("proxy", "mcp"), ("research", "research")] {
        // Negative controls only. This synthetic revision is never capture evidence.
        let expected = trace::document(profile, &"a".repeat(40), &[name], &fixture[profile]);
        assert!(trace::matches(&expected, &expected));
        for field in expected.as_object().unwrap().keys() {
            let mut changed = expected.clone();
            changed.as_object_mut().unwrap().remove(field);
            assert!(!trace::matches(&expected, &changed), "{profile} {field}");
        }
        for field in expected["cases"][0].as_object().unwrap().keys() {
            let mut changed = expected.clone();
            changed["cases"][0].as_object_mut().unwrap().remove(field);
            assert!(!trace::matches(&expected, &changed), "{profile} {field}");
        }
        let mut changed = expected.clone();
        changed["selected"].as_array_mut().unwrap().push(json!("bash"));
        assert!(!trace::matches(&expected, &changed));
        let mut changed = expected.clone();
        changed["cases"][0]["marker"]["operation"] = json!("other");
        assert!(!trace::matches(&expected, &changed));
        let mut changed = expected.clone();
        changed["cases"].as_array_mut().unwrap().swap(0, 1);
        assert!(!trace::matches(&expected, &changed));
        let mut changed = expected.clone();
        let call = if profile == "proxy" { 3 } else { 0 };
        let events = changed["cases"][call]["events"].as_array_mut().unwrap();
        events.push(events[0].clone());
        assert!(!trace::matches(&expected, &changed));
        if profile == "proxy" {
            let mut changed = expected.clone();
            changed["cases"][0]["events"].as_array_mut().unwrap().reverse();
            assert!(!trace::matches(&expected, &changed));
        }
    }
}

#[test]
fn proxy_matches_the_python_operations_including_exact_text() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let config = root.join(".waing/agent/mcp.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(
        config,
        r#"{"mcpServers":{"fixture":{"url":"https://fixture.invalid/mcp"}}}"#,
    )
    .unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    let trace = events.clone();
    let methods = Arc::new(Mutex::new(Vec::new()));
    let wire = methods.clone();
    let mut client = Proxy::new(root, root, false, None, Box::new(|_| None))
        .with_http(Arc::new(move |_, _, body| {
            let call: Value = serde_json::from_slice(body).unwrap();
            let params = &call["params"];
            wire.lock().unwrap().push(call["method"].as_str().unwrap().to_owned());
            let result = match call["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
                "notifications/initialized" => return Some((202, vec![])),
                "tools/list" => {
                    trace.lock().unwrap().push(json!(["list",params["cursor"]]));
                    let first = params["cursor"].is_null();
                    let name = if first {"echo"} else {"other"};
                    let mut page = json!({"tools":[{"name":name,"inputSchema":{"type":"object"},"description":"A fixture"}]});
                    if first { page["nextCursor"] = json!("next"); }
                    page
                }
                "tools/call" => {
                    trace.lock().unwrap().push(json!(["call",params["name"],params["arguments"]]));
                    json!({"content":[{"type":"text","text":"answer:echo"}]})
                }
                method => panic!("unexpected method {method}"),
            };
            Some((200, json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string().into_bytes()))
        }));
    let fixture = reference();
    let rows = fixture["proxy"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    let cancelled = client.call(&rows[3]["request"], &AtomicBool::new(true));
    assert!(cancelled.is_error && cancelled.details.is_none());
    assert!(cancelled.text.contains("cancelled"));
    assert!(methods.lock().unwrap().is_empty());
    let mut observed = Vec::new();
    for row in rows {
        let answer = client.call(&row["request"], &AtomicBool::new(false));
        assert_eq!(answer.details, Some(json!({"waingMcp":row["marker"]})));
        assert_eq!(row["marker"]["isError"], answer.is_error);
        assert!(answer.blocks.is_none());
        let sent = std::mem::take(&mut *events.lock().unwrap());
        observed.push(json!({
            "request":row["request"],
            "events":sent, "bytes":answer.text.len(), "text":[answer.text],
            "marker":answer.details.unwrap()["waingMcp"]
        }));
    }
    assert_eq!(
        methods.lock().unwrap().as_slice(),
        ["initialize", "notifications/initialized", "tools/list", "tools/list", "tools/call"]
    );
    trace::compare("proxy", &["mcp"], &Value::Array(observed));
}

#[test]
fn typed_discovery_and_approved_call_follow_the_same_python_events() {
    use waing_host::{
        integrations::{Boundary, Error, McpServer, Output, Page, Reply, Request, Tool},
        policy::{Mode, Policy, Scope},
    };
    struct Fixture(Arc<Mutex<Vec<Value>>>);
    impl McpServer for Fixture {
        fn list_tools(&mut self, cursor: Option<&str>, _: &AtomicBool) -> Result<Page, Error> {
            self.0.lock().unwrap().push(json!(["list", cursor]));
            let (name, next) = match cursor {
                None => ("echo", Some("next".to_owned())),
                Some("next") => ("other", None),
                _ => panic!("unexpected cursor"),
            };
            Ok(Page {
                tools: vec![Tool { name: name.into(), input_schema: json!({"type":"object"}) }],
                next,
            })
        }

        fn call_tool(&mut self, name: &str, args: &Value, _: &AtomicBool) -> Result<Output, Error> {
            self.0.lock().unwrap().push(json!(["call", name, args]));
            let text = format!("answer:{name}");
            Ok(Output { source_bytes: text.len(), text, artifact_id: None })
        }

        fn shutdown(&mut self) {
            self.0.lock().unwrap().push(json!(["shutdown"]));
        }
    }
    let fixture = reference();
    let rows = &fixture["proxy"];
    let events = Arc::new(Mutex::new(Vec::new()));
    let mut client = Boundary::new("fixture", Some(Fixture(events.clone())), true).unwrap();
    let mut policy = Policy::new(Mode::Enforce, []);
    let active = AtomicBool::new(false);
    let call = || Request::Call("echo", rows[3]["request"]["arguments"].clone());
    assert_eq!(
        client.dispatch(call(), &mut policy, &active, |_| Some(Scope::Deny)),
        Err(Error::Denied)
    );
    assert_eq!(
        client.dispatch(call(), &mut policy, &AtomicBool::new(true), |_| panic!()),
        Err(Error::Cancelled)
    );
    assert!(events.lock().unwrap().is_empty());
    assert_eq!(
        client.dispatch(Request::List, &mut policy, &active, |_| Some(Scope::Once)),
        Ok(Reply::Names(vec!["echo".into(), "other".into()]))
    );
    assert_eq!(json!(std::mem::take(&mut *events.lock().unwrap())), rows[0]["events"]);
    let result = client.dispatch(call(), &mut policy, &active, |_| Some(Scope::Once));
    let Ok(Reply::Result(answer)) = result else { panic!("typed fixture failed") };
    assert_eq!(json!([answer.text]), rows[3]["text"]);
    assert_eq!(json!(answer.source_bytes), rows[3]["bytes"]);
    assert_eq!(json!(std::mem::take(&mut *events.lock().unwrap())), rows[3]["events"]);
    drop(client);
    assert_eq!(json!(*events.lock().unwrap()), json!([["shutdown"]]));
}

#[test]
fn same_length_mutations_are_detected() {
    let expected = &reference()["proxy"][3];
    assert_eq!(expected["text"][0], "answer:echo");
    let mut other = expected.clone();
    other["text"][0] = json!("answer:fake");
    assert_ne!(expected, &other);
    assert!(!trace::matches(expected, &other));
    other = expected.clone();
    other["events"][0][2]["text"] = json!("world");
    assert!(!trace::matches(expected, &other));
}
