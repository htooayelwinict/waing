#![cfg(unix)]
use serde_json::{Value, json};
use std::sync::{Arc, Mutex, atomic::AtomicBool};
use waing_connectors::mcp::proxy::{Exchange, RemoteClient};

#[test]
fn configured_client_without_workspace() {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let trace = seen.clone();
    let http: Exchange = Arc::new(move |url, _, bytes| {
        assert_eq!(url, "https://fixture.invalid/mcp");
        let msg: Value = serde_json::from_slice(bytes).unwrap();
        let method = msg["method"].as_str().unwrap();
        trace.lock().unwrap().push(method.to_owned());
        let result = match method {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
            "notifications/initialized" => return Some((202, vec![])),
            "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
            "tools/call" => {
                assert_eq!(msg["params"]["name"], "echo");
                json!({"content":[{"type":"text","text":"echoed"}]})
            }
            "resources/list" => json!({"resources":[{"uri":"fixture://notes","name":"notes"}]}),
            "resources/read" => {
                assert_eq!(msg["params"]["uri"], "fixture://notes");
                json!({"contents":[{"uri":"fixture://notes","text":"synthetic note"}]})
            }
            "resources/templates/list" => json!({"resourceTemplates":[]}),
            "prompts/list" => json!({"prompts":[{"name":"review","arguments":[{"name":"topic","required":true}]}]}),
            "prompts/get" => {
                assert_eq!(msg["params"], json!({"name":"review","arguments":{"topic":"draft"}}));
                json!({"messages":[{"role":"user","content":{"type":"text","text":"review draft"}}]})
            }
            _ => panic!("unexpected method: {method}"),
        };
        Some((
            200,
            json!({"jsonrpc":"2.0","id":msg["id"],"result":result})
                .to_string()
                .into_bytes(),
        ))
    });
    let mut client = RemoteClient::new("docs", "https://fixture.invalid/mcp", http, |args| {
        args["name"] != "private"
    })
    .unwrap();
    let abort = AtomicBool::new(false);
    let call = json!({"server":"docs","operation":"tools.call","name":"echo"});
    assert!(!client.call(&json!({}), &abort).is_error);
    assert!(client.call(&call, &AtomicBool::new(true)).is_error);
    assert!(
        client
            .call(
                &json!({"server":"docs","operation":"tools.call","name":"private"}),
                &abort
            )
            .is_error
    );
    assert!(
        client
            .call(&json!({"server":"other","operation":"tools.list"}), &abort)
            .is_error
    );
    assert!(seen.lock().unwrap().is_empty());
    let mut saved = String::new();
    for operation in ["tools.list", "prompts.list", "resources.list"] {
        let reply = client.call(&json!({"server":"docs","operation":operation}), &abort);
        assert!(!reply.is_error, "{}", reply.text);
        if operation == "resources.list" {
            assert!(!reply.text.contains("fixture://notes"));
            let reference = reply
                .text
                .split_whitespace()
                .find(|s| s.starts_with("mcp-resource-"))
                .unwrap();
            saved = reference.to_owned();
            let read = client.call(
                &json!({"server":"docs","operation":"resources.read","resource":reference}),
                &abort,
            );
            assert!(
                !read.is_error && read.text.contains("synthetic note"),
                "{}",
                read.text
            );
        }
    }
    for args in [
        json!({"server":"docs","operation":"tools.search","query":"echo"}),
        json!({"server":"docs","operation":"tools.describe","name":"echo"}),
        json!({"server":"docs","search":"echo"}),
        json!({"server":"docs","describe":"echo"}),
    ] {
        let reply = client.call(&args, &abort);
        assert!(!reply.is_error && reply.text.contains("echo"), "{}", reply.text);
    }
    let before = seen.lock().unwrap().len();
    for invalid in [
        json!({"server":"docs","operation":"tools.call","tool":"echo"}),
        json!({"server":"docs","operation":"prompts.get","prompt":"review","arguments":{"topic":1}}),
        json!({"server":"docs","operation":"prompts.get","prompt":"review","arguments":{}}),
        json!({"server":"docs","operation":"resources.read","resource":"fixture://notes"}),
    ] {
        assert!(client.call(&invalid, &abort).is_error);
    }
    assert_eq!(before, seen.lock().unwrap().len());
    let prompt = client.call(&json!({"server":"docs","operation":"prompts.get",
        "prompt":"review","arguments":{"topic":"draft"}}), &abort);
    assert!(!prompt.is_error && prompt.text.contains("review draft"), "{}", prompt.text);
    assert!(!client.call(&json!({"server":"docs","operation":"reconnect"}), &abort).is_error);
    let after = seen.lock().unwrap().len();
    let stale = client.call(&json!({"server":"docs","operation":"resources.read","resource":saved}), &abort);
    assert!(stale.is_error && stale.text.contains("stale"));
    assert_eq!(after, seen.lock().unwrap().len());
    assert_eq!(client.call(&call, &abort).text, "echoed");
    assert_eq!(
        seen.lock()
            .unwrap()
            .iter()
            .filter(|s| *s == "tools/call")
            .count(),
        1
    );
    client.close();
    let count = seen.lock().unwrap().len();
    assert!(client.call(&call, &abort).is_error);
    assert_eq!(count, seen.lock().unwrap().len());
}

#[test]
fn rejected_catalog_pages_never_authorize_a_partial_target() {
    for (case,expected) in [("repeat",2),("limit",100),("malformed",2),("duplicate",2)] {
        let pages = Arc::new(Mutex::new(0usize));
        let count = pages.clone();
        let http: Exchange = Arc::new(move |_,_,bytes| {
            let q: Value = serde_json::from_slice(bytes).unwrap();
            let result = match q["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
                "notifications/initialized" => return Some((202,vec![])),
                "tools/list" | "prompts/list" => {
                    let mut n = count.lock().unwrap();
                    *n += 1;
                    if *n == 1 {
                        assert!(q["params"].get("cursor").is_none());
                    } else {
                        assert_eq!(q["params"]["cursor"], json!((*n-1).to_string()));
                    }
                    let tool = json!({"name":"echo","inputSchema":{"type":"object"}});
                    match case {
                        "duplicate" if *n == 1 => json!({"prompts":[{"name":"echo"}],"nextCursor":"1"}),
                        "duplicate" => json!({"prompts":[{"name":"echo"}]}),
                        "malformed" if *n == 2 => json!({"tools":false}),
                        "repeat" => json!({"tools":[tool],"nextCursor":"1"}),
                        _ => json!({"tools":[tool],"nextCursor":n.to_string()}),
                    }
                }
                _ => panic!("partial catalog reached an invocation"),
            };
            Some((200,json!({"jsonrpc":"2.0","id":q["id"],"result":result}).to_string().into_bytes()))
        });
        let mut client = RemoteClient::new("docs","https://fixture.invalid/mcp",http,|_|true).unwrap();
        let request = if case == "duplicate" {
            json!({"server":"docs","operation":"prompts.get","prompt":"echo"})
        } else {
            json!({"server":"docs","operation":"tools.call","name":"echo","arguments":{}})
        };
        let reply = client.call(&request,&AtomicBool::new(false));
        assert!(reply.is_error && !reply.tool_result_received(), "{case}");
        assert_eq!(*pages.lock().unwrap(), expected, "{case}");
    }
}
