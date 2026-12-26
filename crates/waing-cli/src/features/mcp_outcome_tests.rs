use super::*;

#[test]
fn mcp_marker_changes_status_at_finalization() {
    let home = tempfile::tempdir().unwrap();
    let mcp = Mcp {
        proxy: Mutex::new(Proxy::new(home.path(), home.path(), false, None, Box::new(|_| None))),
    };
    for (marker, initial, expected) in [
        (json!(true), false, true),
        (json!(false), true, false),
        (json!("true"), false, false),
        (Value::Null, true, true),
    ] {
        let details = json!({"waingMcp": {"isError": marker}});
        let outcome = ToolOutcome {
            content: ToolContent::Text("same text".into()),
            details: Some(details.clone()),
            is_error: initial,
            terminate: false,
        };
        let finalized = mcp.after_tool_outcome(outcome);
        assert_eq!(finalized.is_error, expected);
        assert!(matches!(finalized.content, ToolContent::Text(text) if text == "same text"));
        assert_eq!(finalized.details, Some(details));
        assert!(!finalized.terminate);
    }
}

fn with_native_mcp(test: impl FnOnce(&Mcp, &Chat<'_>)) {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let config = root.join(".waing/agent/mcp.json");
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::write(&config, r#"{"mcpServers":{"fixture":{"url":"https://mcp.invalid/mcp"}}}"#).unwrap();
    let proxy = Proxy::new(&root, &root, false, None, Box::new(|_| None)).with_http(Arc::new(|_, _, body| {
        let call: Value = serde_json::from_slice(body).unwrap();
        let result = match call["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
            "notifications/initialized" => return Some((202, vec![])),
            "prompts/list" => json!({
                "prompts":[{"name":"attachment","arguments":[{"name":"label","required":true}]}]
            }),
            "tools/list" => json!({"tools":[{"name":"broken","inputSchema":{"type":"object"}}]}),
            "tools/call" => json!({"content":[{"type":"text","text":"it broke"}],"isError":true}),
            other => panic!("unexpected fixture request: {other}"),
        };
        Some((200, json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string().into_bytes()))
    }));
    let mcp = Mcp { proxy: Mutex::new(proxy) };
    let child: crate::compose::Child = Arc::new(|_, _, _, _, _, _| panic!("unexpected child"));
    let held = crate::compose::Secrets::default();
    let chat = Chat {
        id: "fixture", file: None, cwd: &root, secret: None,
        child: &child, bound: &Default::default(), held: [&held, &held],
    };
    test(&mcp, &chat);
}

fn assert_native_marker_timing(args: Value, marker: Value, expected_text: &str) {
    with_native_mcp(|mcp, chat| {
        let call = json!({"name":"mcp","arguments":args});
        let abort = AtomicBool::new(false);
        let outcome = mcp.execute_outcome(chat, &call, &ToolExecution::new(&abort));
        assert!(!outcome.is_error, "marked MCP adapter result was already an error before the hook");
        let details = Some(json!({"waingMcp":marker}));
        assert_eq!(outcome.details, details);
        let finalized = mcp.after_tool_outcome(outcome);
        assert!(finalized.is_error);
        assert_eq!(finalized.details, details);
        assert!(matches!(finalized.content, ToolContent::Text(text) if text == expected_text));
        assert!(matches!(mcp.execute(chat, &call, &abort), ToolResult::Error(text) if text == expected_text));
    });
}

#[test]
fn marked_mcp_validation_result_becomes_error_only_at_the_hook() {
    assert_native_marker_timing(
        json!({"server":"unknown","operation":"prompts.get","prompt":"attachment"}),
        json!({"operation":"validation","isError":true}),
        r#"Unknown configured MCP server "unknown". Example: {"server":"server-name"}"#,
    );
}

#[test]
fn marked_mcp_operation_result_becomes_error_only_at_the_hook() {
    assert_native_marker_timing(
        json!({"server":"fixture","operation":"prompts.get","prompt":"attachment"}),
        json!({"operation":"prompts.get","server":"fixture","isError":true}),
        "Missing required MCP prompt argument; list prompts for required names.",
    );
}

#[test]
fn mcp_status_and_call_markers_reach_the_hook_but_cancellation_is_immediate() {
    with_native_mcp(|mcp, chat| {
        let abort = AtomicBool::new(false);
        let execution = ToolExecution::new(&abort);
        let status = mcp.execute_outcome(chat, &json!({"arguments":{}}), &execution);
        assert!(!status.is_error);
        let marker = &status.details.as_ref().unwrap()["waingMcp"];
        assert_eq!(marker["operation"], "status");
        assert_eq!(marker["servers"][0]["status"], "disconnected");
        assert!(!mcp.after_tool_outcome(status).is_error);

        let call = json!({"arguments":{"server":"fixture","operation":"tools.call","name":"broken","arguments":{}}});
        let ordinary = mcp.execute_outcome(chat, &call, &execution);
        let expected = Some(json!({"waingMcp":{
            "operation":"call","server":"fixture","isError":true,
            "hasStructuredContent":false,"spilled":false
        }}));
        assert!(!ordinary.is_error);
        assert_eq!(ordinary.details, expected);
        let ordinary = mcp.after_tool_outcome(ordinary);
        assert!(ordinary.is_error);
        assert_eq!(ordinary.details, expected);
        assert!(matches!(ordinary.content, ToolContent::Text(text) if text == "it broke"));

        let status = mcp.execute_outcome(chat, &json!({"arguments":{}}), &execution);
        let connected = &status.details.as_ref().unwrap()["waingMcp"]["servers"][0];
        assert_eq!(connected["status"], "connected");
        assert!(connected["connectedAtMs"].is_u64());
        assert!(connected.get("lastErrorType").is_none());

        let abort = AtomicBool::new(true);
        let call = json!({"arguments":{"server":"fixture","operation":"prompts.get","prompt":"attachment"}});
        let cancelled = mcp.execute_outcome(chat, &call, &ToolExecution::new(&abort));
        assert!(cancelled.is_error && cancelled.details.is_none());
        assert!(mcp.after_tool_outcome(cancelled).is_error);
    });
}
