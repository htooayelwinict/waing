//! Exercise MCP in both a minimal host and the full mixed application.
#![cfg(unix)]
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use waing_host::{
    Config, Error, Sdk, Session, SessionId, SessionKey, SessionSpec,
    mcp::{ControlledExchange, Exchange, RemotePost, RemoteTools},
};

fn session(principal: &str) -> (Sdk, SessionKey, Session) {
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: principal.to_owned(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("same-key").unwrap(),
        generation: 1,
    };
    let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
    (sdk, key, session)
}

fn server(requests: Arc<AtomicUsize>) -> std::sync::mpsc::SyncSender<RemotePost> {
    let (tx, rx) = std::sync::mpsc::sync_channel::<RemotePost>(1);
    std::thread::spawn(move || {
        let send = exchange(requests);
        for post in rx {
            post.execute(&send);
        }
    });
    tx
}

fn exchange(requests: Arc<AtomicUsize>) -> Exchange {
    Arc::new(move |_, _, body| {
        requests.fetch_add(1, SeqCst);
        let frame: Value = serde_json::from_slice(body).unwrap();
        let result = match frame["method"].as_str().unwrap() {
            "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
            "notifications/initialized" => return Some((202, vec![])),
            "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
            "tools/call" => json!({"content":[{"type":"text","text":"ok"}]}),
            _ => panic!("unexpected send"),
        };
        Some((
            200,
            json!({"jsonrpc":"2.0","id":frame["id"],"result":result})
                .to_string()
                .into_bytes(),
        ))
    })
}

#[test]
fn personal_mcp_without_code() {
    let (sdk, key, personal) = session("personal");
    let sent = Arc::new(AtomicUsize::new(0));
    let mut tools = RemoteTools::bind(
        &personal,
        "docs",
        "https://fixture.invalid",
        server(sent.clone()),
        |request| request["operation"] == "tools.call" && request["name"] == "echo",
    )
    .unwrap();
    let abort = AtomicBool::new(false);
    assert!(
        tools
            .call(
                &personal,
                &json!({"server":"docs","operation":"tools.list"}),
                &abort
            )
            .unwrap()
            .is_error
    );
    assert_eq!(sent.load(SeqCst), 0);
    let request = json!({"server":"docs","tool":"echo"});
    assert_eq!(tools.call(&personal, &request, &abort).unwrap().text, "ok");
    assert_eq!(sent.load(SeqCst), 4);
    sdk.owner().takeover(&key, personal.epoch() + 1).unwrap();
    let resumed = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    assert!(matches!(
        tools.call(&resumed, &request, &abort),
        Err(Error::Revoked)
    ));
    assert_eq!(sent.load(SeqCst), 4);
}

#[test]
fn personal_mcp_ignores_ambient_project_and_user_servers() {
    // Run the normal binding case in its own working directory and HOME.
    // This leaves concurrently running tests' configuration untouched.
    let home = tempfile::tempdir().unwrap();
    let project = home.path().join("project");
    let agent = home.path().join(".waing/agent");
    let marker = home.path().join("unexpected-launch");
    for (path, name) in [(project.join(".mcp.json"), "project"), (agent.join("mcp.json"), "user")] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let config = json!({"mcpServers": {
            (name): {"command":"/usr/bin/touch","args":[marker]}
        }});
        std::fs::write(path, config.to_string()).unwrap();
    }
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .env_clear()
        .env("HOME", home.path())
        .current_dir(project)
        .args([
            "--exact",
            "personal_mcp_rechecks_policy_on_a_warm_connection_and_rebinds_after_takeover",
        ])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("1 passed"));
    assert!(!marker.exists());
}

#[test]
fn personal_mcp_rechecks_policy_on_a_warm_connection_and_rebinds_after_takeover() {
    let (sdk, key, personal) = session("personal");
    let (tx, rx) = std::sync::mpsc::sync_channel::<RemotePost>(1);
    let sent = Arc::new(AtomicUsize::new(0));
    let transport = exchange(sent.clone());
    let methods = Arc::new(std::sync::Mutex::new(Vec::new()));
    let trace = methods.clone();
    let worker = std::thread::spawn(move || {
        let record: Exchange = Arc::new(move |url, headers, body| {
            assert_eq!(url, "https://fixture.invalid/personal");
            let frame: Value = serde_json::from_slice(body).unwrap();
            let method = frame["method"].as_str().unwrap();
            if method == "tools/call" {
                assert_eq!(frame["params"], json!({"name":"echo","arguments":{"n":1}}));
            }
            trace.lock().unwrap().push(method.to_owned());
            transport(url, headers, body)
        });
        for post in rx {
            post.execute(&record);
        }
    });
    let allowed = Arc::new(AtomicBool::new(true));
    let bind = |session: &Session| {
        let live = allowed.clone();
        RemoteTools::bind(
            session,
            "docs",
            "https://fixture.invalid/personal",
            tx.clone(),
            move |args| {
                args["server"] == "docs"
                    && args["operation"] == "tools.call"
                    && args["name"] == "echo"
                    && args["arguments"] == json!({"n":1})
                    && live.load(SeqCst)
            },
        )
        .unwrap()
    };
    let abort = AtomicBool::new(false);
    let mut tools = bind(&personal);
    let status = tools.call(&personal, &json!({}), &abort).unwrap();
    assert_eq!(status.text.lines().count(), 2);
    assert!(status.text.contains("- docs: idle"));
    let legacy = json!({"server":"docs","tool":"echo","args":{"n":1}});
    let explicit = json!({
        "server":"docs","operation":"tools.call","name":"echo","arguments":{"n":1}
    });
    for request in [
        json!({"server":"project","tool":"echo","args":{"n":1}}),
        json!({"server":"user","tool":"echo","args":{"n":1}}),
        json!({"server":"docs","tool":"echo","args":{"n":2}}),
    ] {
        assert!(tools.call(&personal, &request, &abort).unwrap().is_error);
    }
    assert!(
        tools.call(&personal, &legacy, &AtomicBool::new(true)).unwrap().is_error
    );
    assert_eq!(sent.load(SeqCst), 0);
    assert_eq!(tools.call(&personal, &legacy, &abort).unwrap().text, "ok");
    allowed.store(false, SeqCst);
    assert!(tools.call(&personal, &explicit, &abort).unwrap().is_error);
    assert_eq!(sent.load(SeqCst), 4);

    sdk.owner().takeover(&key, personal.epoch() + 1).unwrap();
    let resumed = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    allowed.store(true, SeqCst);
    assert!(matches!(
        tools.call(&resumed, &explicit, &abort),
        Err(Error::Revoked)
    ));
    let mut fresh = bind(&resumed);
    assert_eq!(fresh.call(&resumed, &explicit, &abort).unwrap().text, "ok");
    drop((tools, fresh, tx));
    worker.join().unwrap();
    let sequence = ["initialize", "notifications/initialized", "tools/list", "tools/call"];
    assert_eq!(*methods.lock().unwrap(), sequence.repeat(2));
}

#[test]
fn independent_owners_with_the_same_session_key_do_not_share_servers() {
    let (_, _, personal) = session("personal");
    let (_, _, coding) = session("coding");
    let sent = Arc::new(AtomicUsize::new(0));
    let mut tools = RemoteTools::bind(
        &personal,
        "docs",
        "https://fixture.invalid",
        server(sent.clone()),
        |_| true,
    )
    .unwrap();
    let request = json!({"server":"docs","tool":"echo"});
    assert!(matches!(
        tools.call(&coding, &request, &AtomicBool::new(false)),
        Err(Error::Revoked)
    ));
    assert_eq!(sent.load(SeqCst), 0);
}

#[test]
fn revoked_while_awaiting_approval_sends_nothing() {
    let (sdk, key, personal) = session("owner");
    let sent = Arc::new(AtomicUsize::new(0));
    let epoch = personal.epoch();
    let mut tools = RemoteTools::bind(
        &personal,
        "docs",
        "https://fixture.invalid",
        server(sent.clone()),
        move |_| {
            sdk.owner().takeover(&key, epoch + 1).unwrap();
            true
        },
    )
    .unwrap();
    let request = json!({"server":"docs","tool":"echo"});
    assert!(matches!(
        tools.call(&personal, &request, &AtomicBool::new(false)),
        Err(Error::Revoked)
    ));
    assert_eq!(sent.load(SeqCst), 0);
}

#[test]
fn takeover_between_approval_and_transport_rejects_stale_dispatch() {
    let (sdk, key, personal) = session("owner");
    let lease = personal.tool_lease().unwrap();
    let dispatch = personal
        .automation_handle()
        .tool_dispatch(personal.epoch())
        .unwrap();
    assert!(!lease.revoked());
    sdk.owner().takeover(&key, personal.epoch() + 1).unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
    assert!(matches!(dispatch.claim(deadline), Err(Error::Revoked)));
    assert_eq!(dispatch.in_flight(), 0);
}

#[test]
fn queued_post_cannot_reach_transport_after_takeover() {
    let (sdk, key, personal) = session("owner");
    let sent = Arc::new(AtomicUsize::new(0));
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut tools =
        RemoteTools::bind(&personal, "docs", "https://fixture.invalid", tx, |_| true).unwrap();
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            tools.call(
                &personal,
                &json!({"server":"docs","tool":"echo"}),
                &AtomicBool::new(false),
            )
        });
        let post = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        sdk.owner().takeover(&key, personal.epoch() + 1).unwrap();
        post.execute(&exchange(sent.clone()));
        assert!(matches!(task.join().unwrap(), Err(Error::Revoked)));
    });
    assert_eq!(sent.load(SeqCst), 0);
}

#[test]
fn controlled_posts_check_cancellation_in_the_queue_and_during_transport() {
    for queued in [true, false] {
        let (_, _, personal) = session("owner");
        let abort = Arc::new(AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::sync_channel(1);
        let mut tools =
            RemoteTools::bind(&personal, "docs", "https://fixture.invalid", tx, |_| true).unwrap();
        let sent = Arc::new(AtomicUsize::new(0));
        std::thread::scope(|scope| {
            let caller = scope.spawn(|| {
                tools.call(&personal, &json!({"server":"docs","tool":"echo"}), &abort)
            });
            let post = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
            if queued {
                abort.store(true, SeqCst);
            }
            let signal = abort.clone();
            let count = sent.clone();
            let transport: ControlledExchange = Arc::new(move |_, _, _, stopped| {
                assert!(!stopped());
                count.fetch_add(1, SeqCst);
                signal.store(true, SeqCst);
                assert!(stopped());
                None
            });
            post.execute_controlled(&transport);
            assert!(caller.join().unwrap().unwrap().is_error);
            assert!(rx.try_recv().is_err());
        });
        assert_eq!(sent.load(SeqCst), usize::from(!queued));
    }
}

#[test]
fn a_full_transport_queue_never_blocks_session_retirement() {
    let (sdk, key, personal) = session("owner");
    // A zero-capacity channel with no waiting receiver is always full.
    let (tx, rx) = std::sync::mpsc::sync_channel(0);
    let mut tools =
        RemoteTools::bind(&personal, "docs", "https://fixture.invalid", tx, |_| true).unwrap();
    let result = tools
        .call(
            &personal,
            &json!({"server":"docs","tool":"echo"}),
            &AtomicBool::new(false),
        )
        .unwrap();
    assert!(result.is_error);
    sdk.owner().takeover(&key, personal.epoch() + 1).unwrap();
    assert!(rx.try_recv().is_err());
}

#[test]
fn retained_tool_must_not_be_a_second_session_owner() {
    let temp = tempfile::tempdir().unwrap();
    let directory = temp.path().to_owned();
    let config = Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let sdk = Sdk::persistent(&directory, config.clone()).unwrap();
    let session = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new("retention").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let lease = session.tool_lease().unwrap();
    let tools = RemoteTools::bind(
        &session,
        "docs",
        "https://fixture.invalid",
        server(Arc::new(AtomicUsize::new(0))),
        |_| true,
    )
    .unwrap();
    drop(session);
    drop(sdk);
    let revoked = lease.revoked();
    let reopened = Sdk::persistent(&directory, config.clone()).is_ok();
    drop(tools);
    assert!(
        lease.revoked() && Sdk::persistent(&directory, config).is_ok(),
        "Control could not reopen after drop"
    );
    assert!(
        revoked && reopened,
        "tool retained owner: revoked={revoked}, reopened={reopened}"
    );
}

#[test]
fn one_dispatch_decision_is_ordered_with_takeover() {
    use std::time::{Duration, Instant};
    let (sdk, key, personal) = session("owner");
    let binding = personal
        .automation_handle()
        .tool_dispatch(personal.epoch())
        .unwrap();
    assert!(binding.claim(Instant::now()).is_err());
    assert_eq!(binding.in_flight(), 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    let claim = binding.claim(deadline).unwrap();
    assert_eq!(binding.in_flight(), 1);
    sdk.owner().takeover(&key, personal.epoch() + 1).unwrap();
    assert!(matches!(binding.claim(deadline), Err(Error::Revoked)));
    assert_eq!(binding.in_flight(), 1);
    drop(claim);
    assert_eq!(binding.in_flight(), 0);
}

#[test]
fn exchange_can_retire_its_session_without_leaking_a_late_result() {
    let (sdk, key, personal) = session("owner");
    let next = personal.epoch() + 1;
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    let mut tools =
        RemoteTools::bind(&personal, "docs", "https://fixture.invalid", tx, |_| true).unwrap();
    std::thread::scope(|scope| {
        let caller = scope.spawn(|| {
            tools.call(
                &personal,
                &json!({"server":"docs","tool":"echo"}),
                &AtomicBool::new(false),
            )
        });
        let post = rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap();
        let requests = Arc::new(AtomicUsize::new(0));
        let transport = exchange(requests.clone());
        let late: Exchange = Arc::new(move |url, headers, body| {
            sdk.owner().takeover(&key, next).unwrap();
            transport(url, headers, body)
        });
        post.execute(&late);
        assert!(matches!(caller.join().unwrap(), Err(Error::Revoked)));
        assert_eq!(requests.load(SeqCst), 1);
        assert!(rx.try_recv().is_err());
    });
}

#[test]
fn takeover_during_the_final_tool_call_discards_the_reply_without_retry() {
    let (sdk, key, personal) = session("owner");
    let next = personal.epoch() + 1;
    let owner = sdk.owner();
    let retiring = key.clone();
    let sent = Arc::new(AtomicUsize::new(0));
    let transport = exchange(sent.clone());
    let late: Exchange = Arc::new(move |url, headers, body| {
        let frame: Value = serde_json::from_slice(body).unwrap();
        let reply = transport(url, headers, body);
        if frame["method"] == "tools/call" {
            // The remote effect completed. Retire this generation before the
            // successful reply can be delivered to its caller.
            owner.takeover(&retiring, next).unwrap();
        }
        reply
    });
    let (tx, rx) = std::sync::mpsc::sync_channel::<RemotePost>(1);
    let worker = std::thread::spawn(move || {
        for post in rx {
            post.execute(&late);
        }
    });
    let mut tools =
        RemoteTools::bind(&personal, "docs", "https://fixture.invalid", tx, |_| true).unwrap();
    let request = json!({"server":"docs","tool":"echo"});
    let abort = AtomicBool::new(false);
    assert!(matches!(
        tools.call(&personal, &request, &abort),
        Err(Error::Revoked)
    ));
    let resumed = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    assert_eq!(resumed.epoch(), next);
    assert!(matches!(
        tools.call(&resumed, &request, &abort),
        Err(Error::Revoked)
    ));
    drop(tools);
    worker.join().unwrap();
    assert_eq!(sent.load(SeqCst), 4, "initialize, initialized, list, call");
}
