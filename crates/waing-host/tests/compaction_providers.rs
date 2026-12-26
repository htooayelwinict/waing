//! K1 acceptance 1 on both provider paths: the OpenAI client and the Anthropic
//! client, each as the model of the shared `runtime::Driver` with the one
//! compaction owner. A local server stands in for the provider and keeps each
//! request body; nothing leaves 127.0.0.1.
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
    },
    time::Duration,
};
use waing_host::compaction_owner::Owner;
use waing_host::{
    models::Model,
    openai::{OpenAi, anthropic::Anthropic},
    *,
};

/// Answers each request with the next scripted stream and keeps the bodies.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    job: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn scripted(mut replies: Vec<String>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let bodies = Arc::<Mutex<Vec<String>>>::default();
        let stop = Arc::<AtomicBool>::default();
        let (seen, ended) = (bodies.clone(), stop.clone());
        let job = std::thread::spawn(move || {
            while let Ok((mut socket, _)) = listener.accept() {
                if ended.load(SeqCst) {
                    break;
                }
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let (mut head, mut byte) = (vec![], [0]);
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let length: usize = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap()
                    .trim()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                seen.lock().unwrap().push(String::from_utf8(body).unwrap());
                // An unscripted request gets an empty stream, which fails the turn.
                let stream = if replies.is_empty() {
                    String::new()
                } else {
                    replies.remove(0)
                };
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
                    stream.len()
                );
                socket.write_all(reply.as_bytes()).unwrap();
            }
        });
        Self {
            port,
            bodies,
            stop,
            job: Some(job),
        }
    }
    fn bodies(mut self) -> Vec<String> {
        self.stop.store(true, SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        self.job.take().unwrap().join().unwrap();
        self.bodies.lock().unwrap().clone()
    }
}
/// One provider path: its client and its stream format.
trait Path {
    type Client: runtime::Model;
    fn client(port: u16) -> Self::Client;
    /// A finished text answer that reports `input` prompt tokens.
    fn said(text: &str, input: u64) -> String;
}
struct OpenAiPath;
impl Path for OpenAiPath {
    type Client = OpenAi;
    fn client(port: u16) -> OpenAi {
        OpenAi::loopback("gpt-5.4", port).unwrap()
    }
    fn said(text: &str, input: u64) -> String {
        [
            json!({"type":"response.output_text.delta","delta":text}),
            json!({"type":"response.completed","response":{"status":"completed",
                "usage":{"input_tokens":input,"output_tokens":1},
                "output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
        ]
        .iter()
        .map(|e| format!("data: {e}\n\n"))
        .collect()
    }
}
struct AnthropicPath;
impl Path for AnthropicPath {
    type Client = Anthropic;
    fn client(port: u16) -> Anthropic {
        Anthropic::loopback("claude-opus-5-5", port).unwrap()
    }
    fn said(text: &str, input: u64) -> String {
        [
            json!({"type":"message_start","message":{"usage":{"input_tokens":input,"output_tokens":1}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":1}}),
            json!({"type":"message_stop"}),
        ]
        .iter()
        .map(|e| format!("event: {}\r\ndata: {e}\r\n\r\n", e["type"].as_str().unwrap()))
        .collect()
    }
}
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("No tools registered".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> r#loop::ToolResult {
        unreachable!()
    }
}
fn session() -> Session {
    Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
    .local_session(SessionSpec::Create(SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    }))
    .unwrap()
}
fn prompt(id: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: "newest question".into(),
            images: vec![],
        },
    }
}
fn record(s: &Session, id: &str) -> Value {
    match s
        .automation_handle()
        .lookup(OperationId::new(id).unwrap())
        .unwrap()
    {
        OperationState::Terminal { result, .. } => serde_json::from_str(&result).unwrap(),
        state => panic!("{state:?}"),
    }
}
fn message(role: &str, text: String) -> Message {
    let content = match role {
        "user" => json!(text),
        _ => json!([{"type":"text","text":text}]),
    };
    serde_json::from_value(
        json!({"role":role,"content":content,"timestamp":1,"stop_reason":"stop"}),
    )
    .unwrap()
}
/// `pairs` questions and answers of about `words` words each.
fn chat(pairs: usize, words: usize) -> Vec<Message> {
    (0..pairs)
        .flat_map(|i| {
            [
                message("user", format!("ask{i} ").repeat(words)),
                message("assistant", format!("reply{i} ").repeat(words)),
            ]
        })
        .collect()
}
/// A 2,000 token window, so the trigger is 1,700 tokens.
fn window() -> Model {
    Model {
        context_window: 2000,
        ..Model::new("test", "main")
    }
}
fn asks_for_summary(body: &str) -> bool {
    body.contains("summarization agent")
}

/// A chat over the trigger: the summary is asked for first, then the model is
/// sent the summary and the kept tail with the new prompt.
fn a_long_chat_compacts_before_the_model_is_asked<P: Path>() {
    let server = Server::scripted(vec![
        P::said("## Goal\ncheckpoint alpha", 10),
        P::said("done", 10),
    ]);
    let client = P::client(server.port);
    let owner = Owner::new(window(), &client);
    let mut driver = runtime::Driver::new(&client, &NoTools);
    driver.allow_images = true;
    // 20 exchanges of about 500 tokens: far over the trigger.
    driver.history = chat(20, 160);
    driver.compaction = Some(&owner);
    let s = session();

    s.run(&driver, prompt("long")).unwrap();

    let trace = record(&s, "long");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "{trace}");
    assert!(asks_for_summary(&bodies[0]));
    assert!(bodies[0].contains("ask0 ask0"));
    assert!(!asks_for_summary(&bodies[1]));
    assert!(bodies[1].contains("CONTEXT COMPACTION"), "{}", bodies[1]);
    assert!(bodies[1].contains("checkpoint alpha"));
    assert!(!bodies[1].contains("ask0 ask0"));
    assert!(bodies[1].contains("newest question"));
    assert_eq!(trace["result"], "done");
    let cuts = trace["compactions"].as_array().expect("recorded");
    assert_eq!(cuts.len(), 1);
    assert_eq!(cuts[0]["at"], 1, "after the prompt, before the answer");
    assert_eq!(owner.status().compressions, 1);
}
#[test]
fn a_long_chat_compacts_before_the_model_is_asked_on_openai() {
    a_long_chat_compacts_before_the_model_is_asked::<OpenAiPath>();
}
#[test]
fn a_long_chat_compacts_before_the_model_is_asked_on_anthropic() {
    a_long_chat_compacts_before_the_model_is_asked::<AnthropicPath>();
}

/// A chat whose estimate is under the trigger while the provider reports more
/// prompt tokens than the trigger: it compacts once, after the run, on the
/// provider's number.
fn reported_usage_over_the_trigger_compacts_after_the_run<P: Path>() {
    let server = Server::scripted(vec![
        P::said("done", 5000),
        P::said("## Goal\ncheckpoint beta", 10),
    ]);
    let client = P::client(server.port);
    let owner = Owner::new(window(), &client);
    let mut driver = runtime::Driver::new(&client, &NoTools);
    driver.allow_images = true;
    // Three exchanges of about 100 tokens a message: under the trigger.
    driver.history = chat(3, 70);
    driver.compaction = Some(&owner);
    let s = session();

    s.run(&driver, prompt("usage")).unwrap();

    let trace = record(&s, "usage");
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "{trace}");
    assert!(!asks_for_summary(&bodies[0]), "the chat request came first");
    assert!(asks_for_summary(&bodies[1]));
    assert_eq!(trace["result"], "done");
    let cuts = trace["compactions"].as_array().expect("recorded");
    assert_eq!(cuts.len(), 1);
    assert_eq!(cuts[0]["at"], trace["transcript"].as_array().unwrap().len());
    assert_eq!(owner.status().compressions, 1);
    assert!(owner.status().awaiting);
}
#[test]
fn reported_usage_over_the_trigger_compacts_after_the_run_on_openai() {
    reported_usage_over_the_trigger_compacts_after_the_run::<OpenAiPath>();
}
#[test]
fn reported_usage_over_the_trigger_compacts_after_the_run_on_anthropic() {
    reported_usage_over_the_trigger_compacts_after_the_run::<AnthropicPath>();
}

/// The output limit of a request body, whichever name the provider uses.
fn output_limit(body: &str) -> Option<u64> {
    let body: Value = serde_json::from_str(body).unwrap();
    ["max_tokens", "max_completion_tokens", "max_output_tokens"]
        .into_iter()
        .find_map(|key| body[key].as_u64())
}
/// A deliberate difference from Python, found in the live run at a 48,000
/// token window (WP-L1, scenarios 03, 07 and 09). Python lowers the output
/// limit to the room it thinks is left (`waing/ai/context_estimate.py:
/// 115-119`, called from `waing/ai/providers/provider_request.py:117`), and
/// measures the context from the last answer that reports usage (`:63-68`).
/// After a compaction that answer is in the kept tail and still reports the
/// prompt of the chat before the compaction, so Python asked for 16 output
/// tokens and the answers were cut short. Here the request after a compaction
/// asks for the same output limit as any other request.
fn the_request_after_a_compaction_asks_for_the_usual_output_limit<P: Path>() {
    // The usual limit: a short chat, no compaction.
    let server = Server::scripted(vec![P::said("done", 10)]);
    let client = P::client(server.port);
    let mut driver = runtime::Driver::new(&client, &NoTools);
    driver.history = chat(1, 4);
    let s = session();
    s.run(&driver, prompt("short")).unwrap();
    let usual = output_limit(&server.bodies()[0]);

    let server = Server::scripted(vec![
        P::said("## Goal\ncheckpoint alpha", 10),
        P::said("done", 10),
    ]);
    let client = P::client(server.port);
    let owner = Owner::new(window(), &client);
    let mut driver = runtime::Driver::new(&client, &NoTools);
    // Every earlier answer reports a prompt of 1,990 of the 2,000 tokens.
    driver.history = chat(20, 160);
    for m in driver.history.iter_mut().filter(|m| m.role == "assistant") {
        m.fields.insert("usage".into(), json!({"input":1990}));
    }
    driver.compaction = Some(&owner);
    let s = session();
    s.run(&driver, prompt("long")).unwrap();

    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(bodies[1].contains("CONTEXT COMPACTION"), "{}", bodies[1]);
    assert!(bodies[1].contains("reply19"), "an answer with the old usage is kept");
    assert_eq!(output_limit(&bodies[1]), usual);
    // A path that sends no limit leaves it to the provider, before and after
    // a compaction alike; one that sends a limit sends a usable one.
    assert!(usual.is_none_or(|limit| limit > 1024), "{usual:?}");
    assert_eq!(record(&s, "long")["result"], "done");
}
#[test]
fn the_request_after_a_compaction_asks_for_the_usual_output_limit_on_openai() {
    the_request_after_a_compaction_asks_for_the_usual_output_limit::<OpenAiPath>()
}
#[test]
fn the_request_after_a_compaction_asks_for_the_usual_output_limit_on_anthropic() {
    the_request_after_a_compaction_asks_for_the_usual_output_limit::<AnthropicPath>()
}

fn chat_tools() -> Vec<Value> {
    vec![json!({"name":"read", "description":"Workspace only", "parameters":{"type":"object"}})]
}

fn isolated_summary<P: Path>(build: impl FnOnce(u16, Arc<Mutex<String>>) -> P::Client) {
    let server = Server::scripted(vec![
        P::said("## Goal\ncheckpoint", 10),
        P::said("done", 10),
    ]);
    let shown = Arc::new(Mutex::new(String::new()));
    let client = build(server.port, shown.clone());
    let owner = Owner::new(window(), &client);
    let mut driver = runtime::Driver::new(&client, &NoTools);
    driver.history = chat(20, 160);
    driver.compaction = Some(&owner);
    session().run(&driver, prompt("isolation")).unwrap();
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2);
    assert!(asks_for_summary(&bodies[0]));
    assert!(bodies[0].contains("ask0 ask0"));
    assert!(!bodies[0].contains("newest question"));
    assert!(!bodies[0].contains("Workspace only"));
    assert!(!bodies[0].contains("chat instructions"));
    assert!(!bodies[0].contains("chat-session"));
    assert!(bodies[1].contains("Workspace only"));
    assert!(bodies[1].contains("chat instructions"));
    assert!(bodies[1].contains("newest question"));
    assert_eq!(*shown.lock().unwrap(), "done");
}

#[test]
fn openai_summary_does_not_inherit_the_chat() {
    isolated_summary::<OpenAiPath>(|port, shown| {
        OpenAiPath::client(port)
            .with_tools(chat_tools())
            .unwrap()
            .with_instructions("chat instructions")
            .with_session("chat-session")
            .unwrap()
            .on_text(move |s| shown.lock().unwrap().push_str(s))
    });
}

#[test]
fn anthropic_summary_does_not_inherit_the_chat() {
    isolated_summary::<AnthropicPath>(|port, shown| {
        AnthropicPath::client(port)
            .with_tools(chat_tools())
            .with_instructions("chat instructions")
            .on_text(move |s| shown.lock().unwrap().push_str(s))
    });
}

#[test]
fn configured_summary_is_tool_free() {
    check_tool_free(false);
}
#[test]
fn replay_summary_is_tool_free() {
    check_tool_free(true);
}
fn check_tool_free(replay: bool) {
    let server = Server::scripted(vec![OpenAiPath::said("checkpoint", 10)]);
    let mut model = Model::new("openai", "gpt-5.4");
    model.extra.insert("api".into(), json!("openai-responses"));
    model.extra.insert(
        "baseUrl".into(),
        json!(format!("http://127.0.0.1:{}", server.port)),
    );
    let client: Box<dyn runtime::Model> = if replay {
        Box::new(
            OpenAi::profile_loopback("openai", "gpt-5.4", server.port)
                .unwrap()
                .local_schema(chat_tools())
                .unwrap(),
        )
    } else {
        Box::new(
            openai::Configured::new(
                &model,
                "fixture-key",
                &[],
                vec![],
                chat_tools(),
                "chat instructions".into(),
            )
            .unwrap(),
        )
    };
    let answer = client.summarize(&waing_host::compaction::Call {
        system: None,
        model: &model,
        prompt: "summarize",
        max_tokens: 73,
        cancel: &AtomicBool::new(false),
    });
    let bodies = server.bodies();
    assert_eq!(answer.message.text(), "checkpoint");
    assert_eq!(bodies.len(), 1);
    assert!(!bodies[0].contains("Workspace only"), "replay={replay}");
    assert!(!bodies[0].contains("chat instructions"));
}

#[test]
fn switched_provider_routes_keep_model_limits_and_send_tool_free_summaries() {
    for replay in [false, true] {
        let server = Server::scripted(vec![OpenAiPath::said("checkpoint", 10)]);
        let mut selected = Model::new("openai", "gpt-5.4");
        selected.context_window = 96_000;
        selected.max_tokens = 8192;
        selected
            .extra
            .insert("api".into(), json!("openai-responses"));
        selected.extra.insert(
            "baseUrl".into(),
            json!(format!("http://127.0.0.1:{}", server.port)),
        );
        let client: Box<dyn runtime::Model> = if replay {
            Box::new(
                OpenAi::profile_loopback("openai", "gpt-5.4", server.port)
                    .unwrap()
                    .local_schema(chat_tools())
                    .unwrap(),
            )
        } else {
            Box::new(
                openai::Configured::new(
                    &selected,
                    "fixture-key",
                    &[],
                    vec![],
                    chat_tools(),
                    "chat instructions".into(),
                )
                .unwrap(),
            )
        };
        let (model, summary) = client.compaction_route().unwrap();
        assert_eq!(
            (model.provider.as_str(), model.id.as_str()),
            ("openai", "gpt-5.4")
        );
        assert_eq!(
            (model.context_window, model.max_tokens),
            if replay {
                (272_000, 128_000)
            } else {
                (96_000, 8192)
            }
        );
        let response = summary.summarize(&waing_host::compaction::Call {
            system: None,
            model: &model,
            prompt: "summarize",
            max_tokens: 73,
            cancel: &AtomicBool::new(false),
        });
        assert_eq!(response.message.text(), "checkpoint");
        let bodies = server.bodies();
        assert_eq!(bodies.len(), 1);
        assert!(!bodies[0].contains("Workspace only"));
        assert!(!bodies[0].contains("chat instructions"));
    }
}

#[test]
fn switched_provider_catalog_selects_luna_and_global_grok_by_exact_id() {
    use runtime::Model as _;
    let luna = OpenAi::loopback("gpt-6-luna", 1).unwrap();
    let grok = openai::Bedrock::loopback("global.xai.grok-4.6", 1).unwrap();
    let (a, _) = luna.compaction_route().unwrap();
    let (b, _) = grok.compaction_route().unwrap();
    assert_eq!(
        (
            a.provider.as_str(),
            a.id.as_str(),
            a.context_window,
            a.max_tokens
        ),
        ("openai", "gpt-6-luna", 272000, 128000)
    );
    assert_eq!(
        (
            b.provider.as_str(),
            b.id.as_str(),
            b.context_window,
            b.max_tokens
        ),
        ("amazon-bedrock", "global.xai.grok-4.6", 500000, 500000)
    );
}
