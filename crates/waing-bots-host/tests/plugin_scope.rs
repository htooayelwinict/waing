#![cfg(all(feature = "extensions", unix))]
#[path = "support/row02.rs"]
mod row02;
#[path = "../../../tests/fixtures/word_count/mod.rs"]
mod word_count;
use waing_bots_host::{session_adapter::ChatPlugins, turns::Audience};
use std::sync::{Arc, atomic::AtomicBool};
use waing_core::{
    Config, Owner, SessionId, SessionKey, SessionSpec, r#loop::ToolResult, runtime::Tools,
};
use waing_extensions::{Capability::*, Registry, Scope, json};

#[test]
fn private_selection_cannot_cross_chats_or_survive_revocation() {
    let (root, host) = row02::profile();
    let host = Arc::new(host);
    let bot = row02::create(&host, "Pilot");
    let chats = host.chats(&bot, Audience::Owner);
    let chat = chats.home("waing").unwrap().id;
    let side = chats.side("waing", "waing", &[], false).unwrap().id;
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "p".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new(&chat).unwrap(),
            generation: 1,
        }))
        .unwrap();
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let bind = |which: &str| {
        let mut scope = Scope::new("p", &chat, 1);
        scope.bot_chat = Some((bot.clone(), which.into()));
        ChatPlugins::bind(
            &host,
            &handle,
            epoch,
            &registry,
            scope,
            &["sample_words"],
            &[Compute, Progress],
            None,
        )
    };
    assert!(bind(&side).is_err());
    let selection = bind(&chat).unwrap();
    let tools = selection.tools();
    let call = json!({"name":"sample_words","arguments":{"text":"one two three"},"id":"count"});
    let run = || tools.execute(&call, &AtomicBool::new(false));
    assert!(matches!(run(),ToolResult::Success{text,terminate:false} if text=="3"));
    chats.visible(&chat, false).unwrap();
    assert!(matches!(run(), ToolResult::Error(_)));
    chats.visible(&chat, true).unwrap();
    assert!(tools.definitions().is_empty());
    drop(host);
    let _reopened = waing_bots_host::open(root.path()).unwrap();
    assert!(matches!(run(), ToolResult::Error(_)));
}

#[test]
fn trusted_host_selects_for_the_runner_and_rebuilds_only_after_a_fresh_grant() {
    use waing_bots_host::{session_adapter::PluginSelection, turns::Scope as Chat};
    use waing_core::{Error, OperationId, Turn, TurnRequest};
    use waing_host::openai::OpenAi;
    let (root, h) = row02::profile();
    let h = Arc::new(h);
    let bot = row02::create(&h, "Pilot");
    let home = h.chats(&bot, Audience::Owner).home("waing").unwrap().id;
    let side = h
        .chats(&bot, Audience::Owner)
        .side("waing", "waing", &[], false)
        .unwrap()
        .id;
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new(&home).unwrap(),
            generation: 1,
        }))
        .unwrap();
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let bind = |host: &Arc<waing_bots_host::Host>,
                audience: Audience,
                grants: &[waing_extensions::Capability]| {
        host.bind_plugin_provider(
            OpenAi::loopback("gpt-5.4", port)
                .unwrap()
                .with_max_retries(0),
            &handle,
            epoch,
            &Chat {
                host: "local".into(),
                bot: bot.clone(),
                session: home.clone(),
                audience,
            },
            PluginSelection {
                principal: "owner",
                generation: 1,
                registry: &registry,
                names: &["sample_words"],
                grants,
                workspace: None,
            },
        )
    };
    assert!(bind(&h, Audience::Other, &[Compute, Progress]).is_err());
    let mut provider = bind(&h, Audience::Owner, &[Compute, Progress]).unwrap();
    let id = "0123456789abcdef0123456789abcdef";
    let admit = |provider: &mut waing_bots_host::runner::provider::Provider, room: &str| {
        provider.admit(&handle,epoch,TurnRequest{operation:OperationId::new(id).unwrap(),turn:Turn::Prompt{text:"count".into(),images:vec![]}},
            json!({"session":room,"actor":{"role":"owner","person":"owner","bot":bot,"tenant":"local","host":"local","origin":"terminal"},
                   "request":{"method":"submit","operation_id":id,"turn_id":id,"target":bot,"generation":1}}))
    };
    assert_eq!(admit(&mut provider, &side), Err(Error::Revoked));
    let mut live = bind(&h, Audience::Owner, &[Compute, Progress]).unwrap();
    admit(&mut live, &home).unwrap();
    serve_count(listener);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    loop {
        if let waing_core::OperationState::Terminal { result, .. } =
            handle.lookup(OperationId::new(id).unwrap()).unwrap()
        {
            assert!(result.contains("counted"));
            break;
        }
        assert!(std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    drop(live);
    drop(h);
    let reopened = Arc::new(waing_bots_host::open(root.path()).unwrap());
    assert_eq!(admit(&mut provider, &home), Err(Error::Revoked));
    assert!(bind(&reopened, Audience::Owner, &[]).is_err());
    let mut fresh = bind(&reopened, Audience::Owner, &[Compute, Progress]).unwrap();
    reopened
        .chats(&bot, Audience::Owner)
        .reset(&home, "waing", None, true)
        .unwrap();
    assert_eq!(admit(&mut fresh, &home), Err(Error::Revoked));
    assert!(bind(&reopened, Audience::Owner, &[Compute, Progress]).is_err());
}

fn serve_count(listener: std::net::TcpListener) {
    use std::io::{Read, Write};
    use std::time::{Duration, Instant};
    listener.set_nonblocking(true).unwrap();
    for step in 0..2 {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e)
                    if e.kind() == std::io::ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10))
                }
                Err(e) => panic!("provider request {step}: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut head = vec![];
        while !head.ends_with(b"\r\n\r\n") {
            assert!(head.len() < 16384);
            let mut b = [0];
            stream.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let length = String::from_utf8(head)
            .unwrap()
            .to_lowercase()
            .lines()
            .find_map(|s| s.strip_prefix("content-length: "))
            .unwrap()
            .parse::<usize>()
            .unwrap();
        assert!(length < 1024 * 1024);
        let mut data = vec![0; length];
        stream.read_exact(&mut data).unwrap();
        let body: serde_json::Value = serde_json::from_slice(&data).unwrap();
        let output = if step == 0 {
            assert_eq!(body["tools"].as_array().unwrap().len(), 1);
            assert_eq!(body["tools"][0]["name"], "sample_words");
            json!([{"type":"function_call","name":"sample_words","call_id":"words","arguments":json!({"text":"one two three"}).to_string(),"status":"completed"}])
        } else {
            let results: Vec<_> = body["input"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|v| v["type"] == "function_call_output")
                .collect();
            assert_eq!(results.len(), 1);
            assert_eq!(results[0]["call_id"], "words");
            assert_eq!(results[0]["output"], "3");
            json!([{"type":"message","content":[{"type":"output_text","text":"counted"}]}])
        };
        let event = json!({"type":"response.completed","response":{"id":format!("resp_{step}"),"status":"completed","output":output}});
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n").unwrap();
    }
}
