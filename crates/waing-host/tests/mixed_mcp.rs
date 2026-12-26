//! A personal and a workspace session on one SDK may use identically named
//! servers. Neither session can use the other's grant or cached catalog.
#![cfg(unix)]

use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    mpsc::sync_channel,
};
use waing_host::{
    Config, Error, OperationId, OperationState, Sdk, SessionId, SessionKey, SessionSpec, Turn,
    TurnRequest,
    mcp::{ControlledExchange, RemotePost, RemoteTools},
    policy::{Effect, LocalTools, Mode, Policy},
    runtime::{Driver, LocalModel},
};

#[test]
fn mixed_sessions_do_not_share_servers() {
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let open = |id| {
        sdk.local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new(id).unwrap(),
            generation: 1,
        }))
        .unwrap()
    };
    let personal = open("personal");
    let coding = open("coding");
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("note"), "workspace proof").unwrap();
    let local = LocalTools::new(dir.path(), Policy::new(Mode::Enforce, [Effect::Read])).unwrap();
    let driver = Driver::new(&LocalModel, &local);
    let read = || TurnRequest {
        operation: OperationId::new("check-workspace").unwrap(),
        turn: Turn::Prompt {
            text: r#"/tool read {"path":"note"}"#.into(),
            images: vec![],
        },
    };
    coding.run(&driver, read()).unwrap();
    assert!(matches!(
        coding.automation_handle().lookup(read().operation).unwrap(),
        OperationState::Terminal { result, .. } if result.contains("workspace proof")
    ));
    assert!(matches!(personal.run(&driver, read()), Err(Error::Revoked)));

    let sent = Arc::new(AtomicUsize::new(0));
    let count = sent.clone();
    let exchange: ControlledExchange = Arc::new(move |url, headers, body, stopped| {
        assert!(!stopped());
        count.fetch_add(1, SeqCst);
        let frame: Value = serde_json::from_slice(body).unwrap();
        let (name, session) = match url {
            "https://fixture.invalid/home" => ("calendar", "fixture-home-id"),
            "https://fixture.invalid/work" => ("build", "fixture-work-id"),
            _ => panic!("unexpected endpoint"),
        };
        let received: Vec<_> = headers.iter()
            .filter(|(name, _)| name.eq_ignore_ascii_case("Mcp-Session-Id"))
            .map(|(_, value)| value.as_str())
            .collect();
        let mut response_headers = vec![];
        if frame["method"] == "initialize" {
            assert!(received.is_empty());
            response_headers.push(("Mcp-Session-Id".to_owned(), session.to_owned()));
        } else {
            assert_eq!(received, [session]);
        }
        let result = match frame["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{
                "tools":{}, "resources":{}
            }}),
            "notifications/initialized" => return Some((202, vec![], vec![])),
            "tools/list" => json!({"tools":[{"name":name,"inputSchema":{"type":"object"}}]}),
            "tools/call" => {
                assert_eq!(frame["params"]["name"], name);
                json!({"content":[{"type":"text","text":name}]})
            }
            "resources/list" => json!({"resources":[{"name":name,"uri":url}]}),
            "resources/templates/list" => json!({"resourceTemplates":[]}),
            "resources/read" => {
                assert_eq!(frame["params"]["uri"], url);
                json!({"contents":[{"uri":url,"text":format!("{name} {session}")}]})
            }
            _ => panic!("unexpected method"),
        };
        Some((
            200,
            response_headers,
            serde_json::to_vec(&json!({"jsonrpc":"2.0","id":frame["id"],"result":result})).unwrap(),
        ))
    });
    let (tx, rx) = sync_channel::<RemotePost>(1);
    let worker = std::thread::spawn(move || {
        for post in rx {
            post.execute_controlled(&exchange);
        }
    });
    let abort = AtomicBool::new(false);
    let mut home = RemoteTools::bind(
        &personal,
        "docs",
        "https://fixture.invalid/home",
        tx.clone(),
        |_| true,
    )
    .unwrap();
    let mut work = RemoteTools::bind(&coding, "docs", "https://fixture.invalid/work", tx, |_| {
        true
    })
    .unwrap();
    for (binding, own, other, name) in [
        (&mut home, &personal, &coding, "calendar"),
        (&mut work, &coding, &personal, "build"),
    ] {
        let before = sent.load(SeqCst);
        let list = json!({"server":"docs","operation":"tools.list"});
        let call = json!({"server":"docs","tool":name});
        assert!(matches!(
            binding.call(other, &list, &abort),
            Err(Error::Revoked)
        ));
        assert_eq!(sent.load(SeqCst), before);
        assert_eq!(binding.call(own, &call, &abort).unwrap().text, name);
        assert_eq!(sent.load(SeqCst), before + 4);
        // Warm catalogs must also remain private, even on a transport-free list.
        for request in [&list, &call] {
            assert!(matches!(
                binding.call(other, request, &abort),
                Err(Error::Revoked)
            ));
        }
        assert_eq!(sent.load(SeqCst), before + 4);
    }

    // Even a valid caller on its own binding cannot use the other catalog's
    // opaque reference. Each successful read keeps its original HTTP session.
    let list = json!({"server":"docs","operation":"resources.list"});
    let reference = |text: String| {
        text.split_whitespace()
            .find(|word| word.starts_with("mcp-resource-"))
            .unwrap()
            .to_owned()
    };
    let calendar = reference(home.call(&personal, &list, &abort).unwrap().text);
    let build = reference(work.call(&coding, &list, &abort).unwrap().text);
    let read = |id: &str| json!({"server":"docs","operation":"resources.read","resource":id});
    for (binding, own, valid, foreign, name) in [
        (&mut home, &personal, &calendar, &build, "calendar"),
        (&mut work, &coding, &build, &calendar, "build"),
    ] {
        let before = sent.load(SeqCst);
        let refused = binding.call(own, &read(foreign), &abort).unwrap();
        assert!(refused.is_error && refused.text.contains("stale"));
        assert_eq!(sent.load(SeqCst), before);
        let answer = binding.call(own, &read(valid), &abort).unwrap();
        assert!(!answer.is_error && answer.text.contains(name));
        assert!(!answer.text.contains("fixture-"));
        assert_eq!(sent.load(SeqCst), before + 1);
    }
    drop((home, work));
    worker.join().unwrap();
}
