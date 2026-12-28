//! A host supplies executors. Only the selected definitions cross the wire.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering::SeqCst},
    },
    time::Duration,
};
use waing_host::{
    r#loop::ToolResult,
    openai::{OpenAi, providers::{Protocol::Responses, prepare::prepare}},
    tools::*,
    *,
};

fn session() -> Session {
    Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
    .local_session(SessionSpec::Create(SessionKey {
        id: SessionId::new("host").unwrap(),
        generation: 1,
    }))
    .unwrap()
}

fn request(id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}

fn definition(name: &str) -> Value {
    json!({"name":name,"description":"Host fixture","parameters":{"type":"object","properties":{"count":{"type":"integer"}},"required":["count"]}})
}

fn tool(name: &str, effect: Effect, hits: &Arc<AtomicUsize>) -> CustomTool {
    let hits = hits.clone();
    CustomTool::new(definition(name), [effect], move |ctx, args| {
        assert!(!ctx.abort.load(SeqCst));
        hits.fetch_add(1, SeqCst);
        ToolResult::Success {
            text: format!("{} {} {}", ctx.model, ctx.call_id, args["count"]),
            terminate: false,
        }
    })
}

fn local(session: &Session, tools: &ToolSession, id: &str, text: &str) -> String {
    let receipt = tools
        .run(&runtime::LocalModel, "local", request(id, text))
        .unwrap();
    match session
        .automation_handle()
        .lookup(receipt.operation)
        .unwrap()
    {
        OperationState::Terminal { result, .. } => serde_json::from_str::<Value>(&result).unwrap()
            ["result"]
            .as_str()
            .unwrap()
            .to_owned(),
        state => panic!("{state:?}"),
    }
}

// The second request brings back the result of the first response's call.
fn turn(tools: &ToolSession, id: &str) -> Vec<Value> {
    let call_id = if id == "repeat" { "first" } else { id };
    turn_with_responses(tools, id, [
        json!({"type":"function_call","call_id":call_id,"name":"custom","arguments":"{\"count\":\"7\"}"}),
        json!({"type":"message","content":[{"type":"output_text","text":"done"}]}),
    ])
}

fn turn_with_responses<const N: usize>(
    tools: &ToolSession,
    id: &str,
    replies: [Value; N],
) -> Vec<Value> {
    with_replies(replies, |model| {
        tools.execute_openai(model, request(id, "try it")).unwrap();
    })
}

fn with_replies<const N: usize>(replies: [Value; N], run: impl FnOnce(&OpenAi)) -> Vec<Value> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let model = OpenAi::loopback("gpt-5.4", listener.local_addr().unwrap().port()).unwrap();
    let server = std::thread::spawn(move || {
        let mut bodies = vec![];
        for reply in replies {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = BufReader::new(&socket);
            let head: Vec<_> = request
                .by_ref()
                .lines()
                .map(Result::unwrap)
                .take_while(|l| !l.is_empty())
                .collect();
            if head.is_empty() {
                break;
            }
            let size = head
                .into_iter()
                .find_map(|l| {
                    l.to_ascii_lowercase()
                        .strip_prefix("content-length: ")?
                        .parse::<usize>()
                        .ok()
                })
                .unwrap();

            let mut body = vec![0; size];
            request.read_exact(&mut body).unwrap();
            bodies.push(serde_json::from_slice::<Value>(&body).unwrap());
            let done = json!({"type":"response.completed","response":{"status":"completed","output":[reply]}});
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {done}\n\n").unwrap();
        }
        bodies
    });
    run(&model);
    // Release a waiting server even if the provider refused the first response.
    let _ = std::net::TcpStream::connect(("127.0.0.1", model.binding().1.unwrap()));
    server.join().unwrap()
}

fn settled(s: &Session, id: &str) -> Value {
    let op = OperationId::new(id).unwrap();
    let OperationState::Terminal { result, .. } = s.automation_handle().lookup(op).unwrap() else {
        panic!("expected a terminal tool session receipt");
    };
    serde_json::from_str(&result).unwrap()
}

const PROGRESS_CALL: &str = r#"/tool custom {"count":"7"}"#;

#[test]
fn registered_progress_is_live_on_the_coordinator_and_only_the_final_result_settles() {
    let root = tempfile::tempdir().unwrap();
    let s = session();
    let coordinator = std::thread::current().id();
    let (seen, wait) = std::sync::mpsc::channel();
    let wait = Mutex::new(wait);
    let custom = CustomTool::with_progress(
        definition("custom"),
        [Effect::Read],
        move |ctx, args, update| {
            assert_eq!(ctx.call_id, "local_1");
            assert_eq!(args["count"], 7);
            for text in ["phase one", "phase two"] {
                update(ToolProgress::text(text));
                wait.lock().unwrap().recv_timeout(Duration::from_secs(5)).expect("live update");
            }
            ToolResult::Success { text: "finished".into(), terminate: false }
        },
    );
    let tools = s.with_tools(root.path(), vec![custom]).unwrap();
    let updates = Mutex::new(vec![]);
    tools.run_with_progress(&runtime::LocalModel, "local", request("live", PROGRESS_CALL), &|event| {
        assert_eq!(std::thread::current().id(), coordinator);
        assert_eq!((event.call_id, event.name), ("local_1", "custom"));
        updates.lock().unwrap().push(event.partial_result["content"].clone());
        seen.send(()).unwrap();
    }).unwrap();
    assert_eq!(updates.into_inner().unwrap(), [
        json!([{"type":"text","text":"phase one"}]),
        json!([{"type":"text","text":"phase two"}]),
    ]);
    let trace = settled(&s, "live");
    assert_eq!(trace["result"], "finished");
    assert!(!trace.to_string().contains("phase "));
    let kinds = trace["events"].as_array().unwrap();
    assert_eq!(kinds.iter().filter(|kind| **kind == "tool_execution_end").count(), 1);
    assert!(!kinds.contains(&json!("tool_execution_update")));
    let events = s.automation_handle()
        .events(Cursor(0))
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[2].kind, EventKind::Settled);
    assert!(!events.iter().any(|e| e.payload.contains("phase ")));
}

#[test]
fn registered_openai_progress_protects_every_key_split_and_preserves_the_model_reply() {
    const KEY: &str = "dummy-test";
    let root = tempfile::tempdir().unwrap();
    for cut in 1..KEY.len() {
        let s = session();
        let custom = CustomTool::with_progress(definition("custom"), [Effect::Read], move |_, _, update| {
            update(ToolProgress::text("preview "));
            update(ToolProgress::text(&KEY[..cut]));
            update(ToolProgress::text(&KEY[cut..]));
            update(ToolProgress::text(" tail dumm"));
            ToolResult::Success { text: "final value".into(), terminate: false }
        });
        let tools = s.with_tools(root.path(), vec![custom]).unwrap();
        let visible = Mutex::new(String::new());
        let bodies = with_replies([
            json!({"type":"function_call","call_id":"live","name":"custom","arguments":"{\"count\":7}"}),
            json!({"type":"message","content":[{"type":"output_text","text":"model answer"}]}),
        ], |model| {
            tools.execute_openai_with_progress(model, request("reply", "try it"), &|event| {
                assert_eq!((event.call_id, event.name), ("live", "custom"));
                for block in event.partial_result["content"].as_array().unwrap() {
                    visible.lock().unwrap().push_str(block["text"].as_str().unwrap());
                }
            }).unwrap();
        });
        let visible = visible.into_inner().unwrap();
        assert!(visible.contains("preview") && visible.contains("tail"));
        assert!(!visible.contains("dumm"), "key split at {cut}");
        let trace = settled(&s, "reply");
        assert_eq!(trace["result"], "model answer");
        for text in [bodies[1]["input"].to_string(), trace.to_string()] {
            assert!(text.contains("final value"));
            assert!(!text.contains("preview") && !text.contains(" tail") && !text.contains(KEY));
        }
    }
}

#[test]
fn registered_progress_stops_at_denial_and_cancellation() {
    let root = tempfile::tempdir().unwrap();
    let s = session();
    let hits = Arc::new(AtomicUsize::new(0));
    let calls = hits.clone();
    let custom = CustomTool::with_progress(definition("custom"), [Effect::Write], move |ctx, _, update| {
        calls.fetch_add(1, SeqCst);
        update(ToolProgress::text("started"));
        let until = std::time::Instant::now() + Duration::from_secs(4);
        while !ctx.abort.load(SeqCst) && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
        update(ToolProgress::text("late"));
        ToolResult::Error("aborted".into())
    });
    let tools = s.with_tools(root.path(), vec![custom]).unwrap().with_approval(|a| {
        Some(if a.operation.as_str() == "cancel" { Scope::Once } else { Scope::Deny })
    });
    let updates = Mutex::new(vec![]);
    for id in ["deny", "cancel"] {
        tools.run_with_progress(&runtime::LocalModel, "local", request(id, PROGRESS_CALL), &|event| {
            updates.lock().unwrap().push(event.partial_result["content"][0]["text"].clone());
            if id == "cancel" {
                s.automation_handle().cancel(OperationId::new(id).unwrap()).unwrap();
            }
        }).unwrap();
    }
    assert!(settled(&s, "deny")["result"].as_str().unwrap().contains("approval_denied"));
    assert_eq!(settled(&s, "cancel")["cancelled"], true);
    assert_eq!(updates.into_inner().unwrap(), [json!("started")]);
    assert_eq!(hits.load(SeqCst), 1);
    s.automation_handle().attach_epoch(s.epoch() + 1).unwrap();
    let retired = tools.run_with_progress(
        &runtime::LocalModel,
        "local",
        request("retired", PROGRESS_CALL),
        &|_| panic!("progress after retirement"),
    );
    assert!(matches!(retired, Err(Error::Fenced | Error::Revoked)));
    assert_eq!(hits.load(SeqCst), 1);
}

fn result_images(body: &Value, call: &str) -> Vec<String> {
    let output = &body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call)
        .expect("Responses must keep the result associated with its original call")["output"];
    output
        .as_array()
        .into_iter()
        .flatten()
        .filter(|item| item["type"] == "input_image")
        .map(|item| item["image_url"].as_str().unwrap().to_owned())
        .collect()
}

fn recorded_tool_images(blocks: Vec<Value>) -> Value {
    let history: Vec<Message> = serde_json::from_value(json!([
        {"role":"user","content":"show it"},
        {"role":"assistant","content":[
            {"type":"toolCall","id":"recorded","name":"custom","arguments":{}}
        ]},
        {"role":"toolResult","tool_call_id":"recorded","tool_name":"custom","content":blocks,
            "details":{"local":"recorded-details-marker"},"is_error":false},
    ]))
    .unwrap();
    prepare(Responses, "gpt-5.4", &history, &[]).unwrap()
}

#[test]
fn sdk_declared_non_reader_image_survives_journal_and_replay() {
    // A 1 × 1, 24-bit BMP. File sniffers intentionally do not classify this
    // format. An SDK executor already supplies its MIME and bytes.
    const BMP: &str = "Qk06AAAAAAAAADYAAAAoAAAAAQAAAAEAAAABABgAAAAAAAQAAAAAAAAAAAAAAAAAAAAAAAAAAAD/AA==";
    const SDK_CALL: &str = "declared-image";
    let blocks = vec![
        json!({"type":"image","mime_type":"image/bmp","mimeType":"image/png","data":BMP}),
        json!({"type":"image","mime_type":"image/png",
            "data":format!("data:image/bmp;name=red%20pixel.bmp;charset=binary;base64,{BMP}")}),
        json!({"type":"image","mimeType":"image/bmp","data":BMP.trim_end_matches('=')}),
    ];
    let config = Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new(SDK_CALL).unwrap(),
        generation: 1,
    };
    let journal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let live = {
        let sdk = Sdk::persistent(journal.path(), config.clone()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
        let content = blocks.clone();
        let custom = CustomTool::new(definition("custom"), [Effect::Read], move |_, _| {
            ToolResult::Content {
                content: content.clone(),
                terminate: false,
            }
        });
        let tools = session.with_tools(workspace.path(), vec![custom]).unwrap();
        turn(&tools, SDK_CALL)
    };

    let sdk = Sdk::persistent(journal.path(), config).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let OperationState::Terminal { result, .. } = session
        .automation_handle()
        .lookup(OperationId::new(SDK_CALL).unwrap())
        .unwrap()
    else {
        panic!("expected a terminal SDK receipt after reopen");
    };
    let saved: Value = serde_json::from_str(&result).unwrap();
    let saved_blocks = &saved["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "toolResult")
        .unwrap()["content"];
    let tools = session.with_tools(workspace.path(), vec![]).unwrap();
    let resumed = turn_with_responses(&tools, "after-reopen", [
        json!({"type":"message","content":[{"type":"output_text","text":"continued"}]}),
    ]);
    let expected = vec![
        format!("data:image/bmp;base64,{BMP}"),
        format!("data:image/bmp;base64,{BMP}"),
        format!("data:image/bmp;base64,{}", BMP.trim_end_matches('=')),
    ];
    assert_eq!(
        (
            saved_blocks == &json!(blocks),
            result_images(&live[1], SDK_CALL),
            result_images(&resumed[0], SDK_CALL),
            result_images(&recorded_tool_images(blocks), "recorded"),
        ),
        (true, expected.clone(), expected.clone(), expected),
        "a declared image must behave the same in fresh results and recorded history"
    );
}

#[test]
fn sdk_tool_image_parameters_require_well_formed_assignments() {
    const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
    let blocks: Vec<_> = [
        "name=red%20pixel.gif;charset=utf-8",
        "flag",
        "name=",
        "=pixel.gif",
        "name=red pixel.gif",
        "name=red%2Qpixel.gif",
        "name=red%00pixel.gif",
        "name=pixel.gif;",
        "base64",
    ]
    .into_iter()
    .map(|parameters| json!({
        "type":"image",
        "data":format!("data:image/gif;{parameters};base64,{GIF}"),
    }))
    .collect();
    let valid = blocks[0].clone();
    let history = recorded_tool_images(blocks.clone());
    let workspace = tempfile::tempdir().unwrap();
    let session = session();
    let custom = CustomTool::new(definition("custom"), [Effect::Read], move |_, _| {
        ToolResult::Content {
            content: blocks.clone(),
            terminate: false,
        }
    });
    let tools = session.with_tools(workspace.path(), vec![custom]).unwrap();
    let bodies = turn(&tools, "parameters");
    let OperationState::Terminal { result, .. } = session
        .automation_handle()
        .lookup(OperationId::new("parameters").unwrap())
        .unwrap()
    else {
        panic!("expected a terminal SDK receipt");
    };
    let saved: Value = serde_json::from_str(&result).unwrap();
    let saved_images: Vec<_> = saved["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "toolResult")
        .unwrap()["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|block| block["type"] == "image")
        .collect();
    let expected = vec![format!("data:image/gif;base64,{GIF}")];
    assert_eq!(
        (
            saved_images,
            result_images(&bodies[1], "parameters"),
            result_images(&history, "recorded"),
        ),
        (vec![&valid], expected.clone(), expected),
        "the journal and fresh and historical wire projections must omit malformed parameters"
    );
}

#[test]
fn sdk_historical_tool_images_respect_payload_and_header_bounds() {
    const MEDIA_LIMIT: usize = 5 * 1024 * 1024;
    const FRAME_LIMIT: usize = 1 << 20;
    let payload_overflow = "A".repeat(MEDIA_LIMIT.div_ceil(3) * 4);
    let header_overflow = "x".repeat(FRAME_LIMIT);
    let valid = json!({"type":"image","mime_type":"image/gif","data":"AAAA"});
    let mut at_limit = payload_overflow.clone();
    at_limit.replace_range(at_limit.len() - 1.., "=");
    let oversized_payload = recorded_tool_images(vec![
        json!({"type":"image","mime_type":"image/gif","data":payload_overflow}),
        valid.clone(),
    ]);
    let combined_payload = recorded_tool_images(vec![
        json!({"type":"image","mime_type":"image/gif","data":at_limit}),
        valid,
    ]);
    let oversized_header = recorded_tool_images(vec![
        json!({"type":"image",
            "data":format!("data:image/gif;name={header_overflow};base64,AAAA")}),
    ]);
    let payload_images = result_images(&oversized_payload, "recorded");
    let aggregate_images = result_images(&combined_payload, "recorded");
    assert_eq!(
        (
            payload_images.len() == 1
                && payload_images.first().is_some_and(|url| url == "data:image/gif;base64,AAAA"),
            aggregate_images.len(),
            aggregate_images.first().map(String::len),
            result_images(&oversized_header, "recorded").is_empty(),
        ),
        (true, 1, Some("data:image/gif;base64,".len() + at_limit.len()), true),
        "individual payload, aggregate payload and envelope limits also apply on replay"
    );
}

#[test]
fn sdk_tool_result_data_url_survives_reopen_and_responses() {
    const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
    const BAD_URL: &str = "data:image/gif;base64,AA%=";
    let url = format!("data:image/gif;base64,{GIF}");
    let bare = json!({"type":"image","mime_type":"image/gif","data":GIF});
    let data_url = json!({"type":"image","data":url});
    let config = Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    };
    let key = SessionKey {
        id: SessionId::new("sdk-media").unwrap(),
        generation: 1,
    };
    let journal = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();

    let bodies = {
        let sdk = Sdk::persistent(journal.path(), config.clone()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
        let bare = bare.clone();
        let data_url = data_url.clone();
        let custom = CustomTool::new(definition("custom"), [Effect::Read], move |_, _| {
            ToolResult::Content {
                content: vec![
                    json!({"type":"text","text":"fixture"}),
                    bare.clone(),
                    data_url.clone(),
                    json!({"type":"image","data":BAD_URL}),
                ],
                terminate: false,
            }
        });
        let tools = session.with_tools(workspace.path(), vec![custom]).unwrap();
        turn(&tools, "sdk-media")
    };

    let sdk = Sdk::persistent(journal.path(), config).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    let OperationState::Terminal { result, .. } = session
        .automation_handle()
        .lookup(OperationId::new("sdk-media").unwrap())
        .unwrap()
    else {
        panic!("expected a terminal receipt after reopening the SDK");
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    let saved = trace["transcript"]
        .as_array()
        .unwrap()
        .iter()
        .find(|message| message["role"] == "toolResult")
        .unwrap()["content"]
        .as_array()
        .unwrap();

    let output = &bodies[1]["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output")
        .unwrap()["output"];
    let wire = output.as_array().unwrap();
    assert!(saved.contains(&bare));
    assert!(!trace.to_string().contains(BAD_URL));
    assert!(wire.iter().any(|item| {
        item["text"]
            .as_str()
            .is_some_and(|text| text.contains("fixture") && text.contains("image omitted"))
    }));

    let images: Vec<_> = wire
        .iter()
        .filter(|item| item["type"] == "input_image")
        .map(|item| item["image_url"].as_str().unwrap())
        .collect();
    assert_eq!(
        (saved.contains(&data_url), images),
        (true, vec![url.as_str(), url.as_str()]),
        "both SDK image representations must reach the model and the data URL must survive reopening"
    );
}

#[test]
fn openai_tool_receipt_omits_provisional_text_after_provider_failure() {
    check_failed_openai_reply(false);
    check_failed_openai_reply(true);
}

fn check_failed_openai_reply(observe: bool) {
    let directory = tempfile::tempdir().unwrap();
    let session = session();
    let hits = Arc::new(AtomicUsize::new(0));
    let tools = session
        .with_tools(directory.path(), vec![tool("custom", Effect::Read, &hits)])
        .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (visible, seen) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let timeout = Duration::from_secs(5);
        socket.set_read_timeout(Some(timeout)).unwrap();
        socket.set_write_timeout(Some(timeout)).unwrap();
        let mut input = BufReader::new(&socket);
        let mut size = None;
        loop {
            let mut line = String::new();
            assert_ne!(input.read_line(&mut line).unwrap(), 0);
            if line == "\r\n" {
                break;
            }
            if let Some(length) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                size = Some(length.trim().parse().unwrap());
            }
        }
        let mut body = vec![0; size.unwrap()];
        input.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["tools"][0]["name"], "custom");
        socket.write_all(
            b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\n\n",
        ).unwrap();
        assert_eq!(seen.recv_timeout(timeout).unwrap(), "first");
        socket
            .write_all(b"data: {\"type\":\"response.failed\"}\n\n")
            .unwrap();
    });
    let model = OpenAi::loopback("gpt-5.4", port)
        .unwrap()
        .on_text(move |text| visible.send(text.to_owned()).unwrap());
    let turn = request("failed", "try it");
    let receipt = if observe {
        tools.execute_openai_with_progress(&model, turn, &|_| panic!("no tool was called"))
    } else {
        tools.execute_openai(&model, turn)
    }.unwrap();
    server.join().unwrap();
    let OperationState::Terminal { result, .. } = session
        .automation_handle()
        .lookup(receipt.operation)
        .unwrap()
    else {
        panic!("expected a terminal tool session receipt");
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    let transcript = trace["transcript"].as_array().unwrap();
    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[1]["stop_reason"], "error");
    assert_eq!(transcript[1]["error_message"], "OpenAI response failed");
    assert_eq!(
        transcript[1]["content"],
        json!([{"type":"text","text":"first"}])
    );
    assert_eq!(hits.load(SeqCst), 0);
    assert_eq!(
        trace["result"], "",
        "failed tool session receipt must omit provisional text"
    );
}

#[test]
fn host_tool_runs_and_a_filtered_call_never_reaches_it() {
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let mut tools = session()
        .with_custom_tools(root.path(), vec![tool("custom", Effect::Read, &hits)])
        .unwrap();
    tools.set_active_tools_by_name(&["custom", "missing", "read"]);
    let bodies = turn(&tools, "first");
    for body in &bodies {
        let offered = body["tools"].as_array().expect("offered definitions");
        assert_eq!(
            offered.iter().map(|d| &d["name"]).collect::<Vec<_>>(),
            ["custom", "read"]
        );
        assert_eq!(offered[0]["parameters"], definition("custom")["parameters"]);
    }
    assert!(
        bodies[1]["input"].to_string().contains("gpt-5.4 first 7"),
        "{bodies:?}"
    );
    assert_eq!(hits.load(SeqCst), 1);
    let duplicate = turn(&tools, "repeat");
    assert!(
        duplicate[1]["input"]
            .to_string()
            .contains("Duplicate tool call"),
        "{duplicate:?}"
    );
    assert_eq!(hits.load(SeqCst), 1);
    tools.set_active_tools_by_name(&["read"]);
    let bodies = turn(&tools, "second");
    assert_eq!(bodies[0]["tools"].as_array().unwrap().len(), 1);
    assert_eq!(bodies[0]["tools"][0]["name"], "read");
    assert!(
        bodies[1]["input"]
            .to_string()
            .contains("Tool custom not found. Available tools: read"),
        "{bodies:?}"
    );
    assert_eq!(hits.load(SeqCst), 1);
}

#[test]
fn explicit_tools_replace_defaults_and_factory_keeps_four_active() {
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let s = session();
    let mut t = s
        .with_tools(
            root.path(),
            vec![
                tool("custom", Effect::Read, &hits),
                tool("extra", Effect::Read, &hits),
            ],
        )
        .unwrap();
    assert_eq!(t.active_tool_names(), ["custom", "extra"]);
    t.restrict_tools(Some(&["custom", "extra"]), &["extra"]);
    t.set_active_tools_by_name(&["missing", "extra", "custom"]);
    assert_eq!(t.active_tool_names(), ["custom"]);
    t.set_active_tools_by_name(&[]);
    assert!(t.definitions().is_empty());
    assert!(
        s.with_tools(root.path(), vec![])
            .unwrap()
            .active_tool_names()
            .is_empty()
    );
    let mut factory = s
        .with_custom_tools(root.path(), vec![tool("custom", Effect::Read, &hits)])
        .unwrap();
    assert_eq!(
        factory.active_tool_names(),
        ["read", "bash", "edit", "write"]
    );
    std::fs::write(root.path().join("note"), "test file").unwrap();
    assert!(local(&s, &factory, "file", r#"/tool read {"path":"note"}"#).contains("test file"));
    factory.restrict_tools(Some(&["custom"]), &[]);
    factory.set_active_tools_by_name(&["read", "custom"]);
    assert_eq!(factory.active_tool_names(), ["custom"]);
    factory.restrict_tools(Some(&[]), &[]);
    assert!(factory.definitions().is_empty());
}

#[test]
fn validation_precedes_policy_and_one_broker_handles_builtins_and_custom_calls() {
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let s = session();
    let mut t = s
        .with_custom_tools(root.path(), vec![tool("custom", Effect::Write, &hits)])
        .unwrap();
    t.set_active_tools_by_name(&["write", "custom"]);
    let call = r#"/tool custom {"count":"8"}"#;
    assert!(local(&s, &t, "no", call).contains("Tool policy denied custom (approval_unavailable)"));
    let asks = Arc::new(Mutex::new(vec![]));
    let record = asks.clone();
    let t = t.with_approval(move |a| {
        assert_eq!(
            a.fingerprint,
            waing_host::policy::fingerprint(&a.call["arguments"])
        );
        assert_eq!(
            a.effects.iter().copied().collect::<Vec<_>>(),
            [Effect::Write]
        );
        record.lock().unwrap().push(a.call.clone());
        Some(match a.operation.as_str() {
            "once" => Scope::Once,
            "session" => Scope::Session,
            _ => Scope::Deny,
        })
    });
    assert!(local(&s, &t, "invalid", "/tool custom {}").contains("Validation failed"));
    assert!(asks.lock().unwrap().is_empty());
    assert!(local(&s, &t, "once", call).ends_with(" 8"));
    assert!(local(&s, &t, "deny", call).contains("approval_denied"));
    assert!(
        local(&s, &t, "file", r#"/tool write {"path":"a","content":"x"}"#)
            .contains("Tool policy denied write (approval_denied)")
    );
    assert!(!root.path().join("a").exists());
    assert!(local(&s, &t, "session", call).ends_with(" 8"));
    assert!(local(&s, &t, "again", call).ends_with(" 8"));
    let asks = asks.lock().unwrap();
    assert_eq!(asks.len(), 4);
    assert_eq!(asks[0]["arguments"], json!({"count":8}));
    assert_eq!(hits.load(SeqCst), 3);
}

#[test]
fn malformed_or_ambiguous_registrations_are_refused() {
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let s = session();
    let bad = CustomTool::new(json!({"name":"bad"}), [Effect::Read], |_, _| unreachable!());
    assert!(matches!(
        s.with_tools(root.path(), vec![bad]),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        s.with_custom_tools(root.path(), vec![tool("read", Effect::Write, &hits)]),
        Err(Error::Invalid)
    ));
    assert!(matches!(
        s.with_tools(
            root.path(),
            vec![
                tool("same", Effect::Read, &hits),
                tool("same", Effect::Write, &hits)
            ]
        ),
        Err(Error::Invalid)
    ));
}

#[test]
fn a_cancelled_approval_grants_nothing_to_the_next_turn() {
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let s = session();
    let (entered, ready) = std::sync::mpsc::channel();
    let (released, done) = std::sync::mpsc::channel();
    let t = s
        .with_tools(root.path(), vec![tool("custom", Effect::Write, &hits)])
        .unwrap()
        .with_approval(move |a| {
            if a.operation.as_str() != "cancel" {
                return Some(Scope::Deny);
            }
            entered.send(()).unwrap();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(4);
            while !a.abort.load(SeqCst) && std::time::Instant::now() < until {
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            released.send(a.abort.load(SeqCst)).unwrap();
            // Even a late session answer cannot cross the cancellation.
            Some(Scope::Session)
        });
    let call = r#"/tool custom {"count":1}"#;
    let id = OperationId::new("cancel").unwrap();
    let wait = std::time::Duration::from_secs(2);
    std::thread::scope(|scope| {
        let run = scope.spawn(|| t.run(&runtime::LocalModel, "local", request("cancel", call)));
        ready.recv_timeout(wait).expect("entered approval");
        s.automation_handle().cancel(id.clone()).unwrap();
        assert!(
            done.recv_timeout(wait)
                .expect("broker observed cancellation")
        );
        run.join().unwrap().unwrap();
    });
    let OperationState::Terminal { result, .. } = s.automation_handle().lookup(id).unwrap() else {
        panic!("turn did not settle")
    };
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap()["cancelled"],
        true
    );
    assert_eq!(hits.load(SeqCst), 0);
    assert!(local(&s, &t, "next", call).contains("approval_denied"));
    assert_eq!(hits.load(SeqCst), 0);
}

#[test]
fn command_only_tools_are_omitted_only_from_the_initial_selection() {
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let mut t = session()
        .with_tools(
            root.path(),
            vec![
                tool("waing_worker", Effect::Read, &hits),
                tool("fixture", Effect::Read, &hits),
            ],
        )
        .unwrap();
    assert_eq!(t.active_tool_names(), ["fixture"]);
    t.set_active_tools_by_name(&["waing_worker"]);
    assert_eq!(t.active_tool_names(), ["waing_worker"]);
}

#[test]
fn a_retired_session_cannot_run_a_host_executor() {
    let root = tempfile::tempdir().unwrap();
    let s = session();
    let hits = Arc::new(AtomicUsize::new(0));
    let t = s
        .with_tools(root.path(), vec![tool("custom", Effect::Read, &hits)])
        .unwrap();
    s.automation_handle().attach_epoch(s.epoch() + 1).unwrap();
    let result = t.run(
        &runtime::LocalModel,
        "local",
        request("retired", r#"/tool custom {"count":1}"#),
    );
    assert!(matches!(result, Err(Error::Fenced | Error::Revoked)));
    assert_eq!(hits.load(SeqCst), 0);
}

#[test]
fn tool_results_are_redacted_before_the_wire_and_session_record() {
    // The public loopback fixture always uses this synthetic token.
    const FIXTURE: &str = "dummy-test";
    const ENCODED: &str = "ZHVtbXktdGVzdA==";
    for kind in [
        "text", "error", "image", "image-url", "image-url-param", "metadata", "details", "field",
    ] {
        let root = tempfile::tempdir().unwrap();
        let s = session();
        let custom = CustomTool::new(
            definition("custom"),
            [Effect::Read],
            move |_, _| match kind {
                "text" => ToolResult::Success {
                    text: format!("seen {FIXTURE}"),
                    terminate: false,
                },
                "error" => ToolResult::Error(format!("failed {FIXTURE}")),
                "details" | "field" => ToolResult::Detailed {
                    text: format!("seen {FIXTURE}"),
                    details: if kind == "field" {
                        json!({"nested":[{(FIXTURE):true}]})
                    } else {
                        json!({"nested":[{"name":FIXTURE,"action":"local-marker"}]})
                    },
                    terminate: false,
                },
                "metadata" => ToolResult::Content {
                    content: vec![
                        json!({"type":"text","text":"top level",(FIXTURE):true}),
                        json!({"type":"text","text":"nested block","extra":[{(format!("prefix_{FIXTURE}")):42}]}),
                        json!({"type":"text","text":"clean control","extra":{"ordinary":"retained"}}),
                    ],
                    terminate: false,
                },
                "image-url" | "image-url-param" => ToolResult::Content {
                    content: vec![json!({
                        "type":"image",
                        "data":if kind == "image-url" {
                            format!("data:image/png;base64,{}", ENCODED.trim_end_matches('='))
                        } else {
                            format!("data:image/png;name={FIXTURE};base64,AAAA")
                        }
                    })],
                    terminate: false,
                },
                _ => ToolResult::Content {
                    content: vec![json!({"type":"image","mime_type":"image/png","data":ENCODED})],
                    terminate: false,
                },
            },
        );
        let tools = s.with_tools(root.path(), vec![custom]).unwrap();
        let bodies = turn(&tools, kind);
        let handle = s.automation_handle();
        let events = handle
            .events(Cursor(0))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let record = handle.lookup(OperationId::new(kind).unwrap()).unwrap();
        let check = format!("{bodies:?}{record:?}{events:?}");
        assert!(
            !check.contains(FIXTURE) && !check.contains(ENCODED.trim_end_matches('=')),
            "{kind}"
        );
        assert!(bodies[1]["input"].to_string().contains("[redacted]"));
        assert!(format!("{record:?}").contains("[redacted]"));
        if kind == "details" {
            assert!(format!("{record:?}").contains("local-marker"));
            assert!(!format!("{bodies:?}").contains("local-marker"));
        }
        if kind == "metadata" {
            assert!(!check.contains("top level") && !check.contains("nested block"));
            assert!(format!("{record:?}").contains("retained"));
            assert!(bodies[1]["input"].to_string().contains("clean control"));
        }
    }
}

#[test]
fn guarded_builtin_reads_need_a_fresh_answer_and_return_redacted_text() {
    let root = tempfile::tempdir().unwrap();
    std::fs::write(root.path().join("note"), "synthetic dummy-test").unwrap();
    let s = session();
    let asks = Arc::new(AtomicUsize::default());
    let count = asks.clone();
    let mut t = s
        .with_custom_tools(root.path(), vec![])
        .unwrap()
        .with_approval(move |_| {
            count.fetch_add(1, SeqCst);
            Some(Scope::Session)
        });
    t.set_active_tools_by_name(&["read"]);
    // Bind the loopback provider, then run the deterministic model in this same session.
    turn(&t, "binding");
    for id in ["a", "b"] {
        let text = local(&s, &t, id, r#"/tool read {"path":"note"}"#);
        assert!(text.contains("synthetic [redacted]"));
    }
    assert_eq!(asks.load(SeqCst), 2);
}

#[test]
fn a_nested_wrapper_cannot_offer_a_different_name_than_the_executor() {
    let root = tempfile::tempdir().unwrap();
    let mut wrapper = definition("custom");
    wrapper["function"] = definition("other");
    let bad = CustomTool::new(
        json!({"function":wrapper}),
        [Effect::Read],
        |_, _| unreachable!(),
    );
    assert!(matches!(
        session().with_tools(root.path(), vec![bad]),
        Err(Error::Invalid)
    ));
}

#[test]
fn deeply_nested_metadata_is_discarded_before_key_redaction() {
    let mut details = (0..10_000).fold(json!("synthetic"), |v, _| Value::Array(vec![v]));
    waing_host::tools::redact_tool_details(&mut details, &["synthetic".into()]);
    assert!(details.is_null());
}

#[cfg(feature = "google-code")]
#[test]
fn workspace_calls_require_a_fresh_decision_and_stop_on_account_retirement() {
    use waing_host::tools::google::{Workspace, Result as WorkspaceResult};
    struct Mail(Arc<AtomicUsize>);
    impl Workspace for Mail {
        fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>)
            -> WorkspaceResult<Value> {
            assert_eq!((service,method), ("gmail","GET"));
            assert!(path.contains("q=invoice") && body.is_none());
            self.0.fetch_add(1, SeqCst);
            Ok(json!({"threads":[]}))
        }
    }
    let s = session();
    let root = tempfile::tempdir().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let (tools, retire) = s.with_google_tools(root.path(), vec![], "owner", Mail(hits.clone()),
        &["google.gmail.search"]).unwrap();
    assert_eq!(tools.active_tool_names(), ["google_gmail_search"]);
    let asks = Arc::new(AtomicUsize::new(0));
    let seen = asks.clone();
    let tools = tools.with_approval(move |a| {
        assert!(a.effects.contains(&Effect::Network));
        assert_eq!(a.call["arguments"], json!({"query":"invoice"}));
        seen.fetch_add(1, SeqCst);
        Some(if a.operation.as_str()=="persistent" {Scope::Session} else {Scope::Once})
    });
    let call = r#"/tool google_gmail_search {"query":"invoice"}"#;
    local(&s, &tools, "invalid", r#"/tool google_gmail_search {"query":"invoice","account":"other"}"#);
    assert_eq!(asks.load(SeqCst),0);
    local(&s, &tools, "persistent", call);
    assert_eq!(hits.load(SeqCst),0);
    local(&s, &tools, "single", call);
    assert_eq!(hits.load(SeqCst),1);
    retire.revoke();
    local(&s, &tools, "retired", call);
    assert_eq!(hits.load(SeqCst),1);
    assert_eq!(asks.load(SeqCst),2);
}

#[cfg(feature = "google-code")]
#[test]
fn scoped_workspace_registration_refuses_foreign_broad_or_send_grants() {
    use waing_host::tools::google::{Workspace, Result as WorkspaceResult, WorkspaceTask};
    struct Never;
    impl Workspace for Never {
        fn request(&self, _: &'static str, _: &'static str, _: &str, _: Option<&Value>) -> WorkspaceResult<Value> {
            panic!("registration must not use transport")
        }
    }
    let s = session();
    let root = tempfile::tempdir().unwrap();
    let account = "reader@example.invalid";
    let mut scopes = vec!["openid".into(), "email".into(), "https://www.googleapis.com/auth/gmail.readonly".into()];
    let bind = |verified, grant: &[String], task| {
        s.with_scoped_workspace(root.path(), account, verified, grant, Never, task)
    };
    assert!(bind("other@example.invalid", &scopes, WorkspaceTask::Inbox).is_err());
    assert!(bind(account, &scopes, WorkspaceTask::ReplyDraft("a1")).is_err());
    let (inbox, retire) = bind(account, &scopes, WorkspaceTask::Inbox).unwrap();
    assert_eq!(inbox.active_tool_names(), ["google_gmail_search"]);
    retire.revoke();
    scopes.push("https://www.googleapis.com/auth/gmail.compose".into());
    assert!(bind(account, &scopes, WorkspaceTask::Inbox).is_err());
    assert!(bind(account, &scopes, WorkspaceTask::ReplyDraft("")).is_err());
    let (draft, _) = bind(account, &scopes, WorkspaceTask::ReplyDraft("a1")).unwrap();
    assert_eq!(draft.active_tool_names(), ["google_gmail_draft"]);
    scopes.push("https://www.googleapis.com/auth/gmail.send".into());
    assert!(bind(account, &scopes, WorkspaceTask::ReplyDraft("a1")).is_err());
}

#[cfg(feature = "google-code")]
#[test]
fn workspace_reply_limits_arguments_before_approval() {
    use waing_host::tools::google::{Workspace, Result as WorkspaceResult, WorkspaceTask};
    struct Never;
    impl Workspace for Never {
        fn request(&self, _: &'static str, _: &'static str, _: &str, _: Option<&Value>) -> WorkspaceResult<Value> {
            panic!("no network without approval")
        }
    }
    let s = session();
    let root = tempfile::tempdir().unwrap();
    let account = "reader@example.invalid";
    let grant = ["openid","email","https://www.googleapis.com/auth/gmail.readonly",
        "https://www.googleapis.com/auth/gmail.compose"].map(str::to_owned);
    let (tools, _) = s.with_scoped_workspace(root.path(), account, account, &grant, Never, WorkspaceTask::ReplyDraft("a1")).unwrap();
    let asks = Arc::new(AtomicUsize::new(0));
    let seen = asks.clone();
    let tools = tools.with_approval(move |_| { seen.fetch_add(1, SeqCst); Some(Scope::Deny) });
    local(&s, &tools, "foreign", r#"/tool google_gmail_draft {"replyTo":"gmail:thread:a2","body":"hello"}"#);
    local(&s, &tools, "all", r#"/tool google_gmail_draft {"replyTo":"gmail:thread:a1","body":"hello","replyAll":true}"#);
    assert_eq!(asks.load(SeqCst), 0);
    local(&s, &tools, "valid", r#"/tool google_gmail_draft {"replyTo":"gmail:thread:a1","body":"hello"}"#);
    assert_eq!(asks.load(SeqCst), 1);
}

#[cfg(all(feature = "google-code", feature = "google-account"))]
#[test]
fn embedded_code_requires_a_live_owner_through_dispatch_and_publication() {
    use waing_host::google_account::{AccountManager, Consumer, InboxGrant, WATCH};
    use waing_host::tools::google::{Workspace, WorkspaceTask, Result as WorkspaceResult};
    use waing_connectors::google::consent::action_scopes;
    use std::time::Instant;

    struct Mail {
        hits: Arc<AtomicUsize>,
        owner: Arc<Mutex<Option<AccountManager>>>,
        lose_during_read: bool,
    }
    impl Workspace for Mail {
        fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>)
            -> WorkspaceResult<Value> {
            assert_eq!((service, method), ("gmail", "GET"));
            assert!(path.contains("/threads?q=invoice") && body.is_none());
            self.hits.fetch_add(1, SeqCst);
            if self.lose_during_read {
                self.owner.lock().unwrap().take();
            }
            Ok(json!({"threads":[{"id":"late-private-result"}]}))
        }
    }

    for when in ["before", "during", "revoked"] {
        let account = "reader@example.invalid";
        let scopes = action_scopes(&[WATCH]).unwrap();
        let manager = AccountManager::default();
        let grant = InboxGrant::verify("subject", account, &scopes).unwrap();
        manager.attach(grant, "fixture", 1, Instant::now() + Duration::from_secs(60)).unwrap();
        let code = Consumer::Code("host".into());
        manager.allow(account, 1, code.clone()).unwrap();
        let lease = manager.select(account, code, "google.gmail.search").unwrap();
        let bot = Consumer::Bot { id: "atlas".into(), revision: 1 };
        manager.allow(account, 1, bot.clone()).unwrap();
        let bot_lease = manager.select(account, bot, WATCH).unwrap();
        let owner = Arc::new(Mutex::new(Some(manager)));
        let hits = Arc::new(AtomicUsize::new(0));
        let mail = Mail { hits: hits.clone(), owner: owner.clone(), lose_during_read: when == "during" };
        let api = lease.code_workspace(mail).unwrap();
        let root = tempfile::tempdir().unwrap();
        let s = session();
        let (tools, _) = s.with_scoped_workspace(root.path(), account, account, &scopes, api, WorkspaceTask::Inbox).unwrap();
        let tools = tools.with_approval(|_| Some(Scope::Once));
        if when == "before" {
            owner.lock().unwrap().take();
        } else if when == "revoked" {
            owner.lock().unwrap().as_ref().unwrap().revoke(account, 1).unwrap();
        }
        let result = local(&s, &tools, "search", r#"/tool google_gmail_search {"query":"invoice"}"#);
        assert_eq!(hits.load(SeqCst), usize::from(when == "during"), "{when}");
        assert!(result.contains("session_unavailable"), "{when}: {result}");
        assert!(!result.contains("late-private-result"));
        assert!(bot_lease.check().is_err());
    }
}
