//! What a provider says when it refuses a request reaches the engine in words its
//! recovery reads (K1-S3-3): a context overflow compacts the chat and asks again,
//! and an output-cap refusal lowers the output limit and asks again. Each test runs
//! the real client and `runtime::Driver` against a local server that plays the
//! provider's replies and keeps the request bodies.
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
use waing_host::{
    compaction_owner::Owner,
    contracts::{Owner as Sessions, *},
    r#loop::{Response, ToolResult},
    models::Model,
    runtime::{self, Driver, Tools},
};
use waing_host::openai::{OpenAi, anthropic::Anthropic};

/// Answers each request with the next reply and keeps the bodies.
struct Server {
    port: u16,
    bodies: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    job: Option<std::thread::JoinHandle<()>>,
}
impl Server {
    fn new(mut replies: Vec<Vec<u8>>) -> Self {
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
                // An unexpected further request is refused, so a loop ends.
                let reply = if replies.is_empty() {
                    refusal(500, "no more replies")
                } else {
                    replies.remove(0)
                };
                socket.write_all(&reply).unwrap();
            }
        });
        Self {
            port,
            bodies,
            stop,
            job: Some(job),
        }
    }
    fn bodies(mut self) -> Vec<Value> {
        self.stop.store(true, SeqCst);
        let _ = std::net::TcpStream::connect(("127.0.0.1", self.port));
        self.job.take().unwrap().join().unwrap();
        let bodies = self.bodies.lock().unwrap();
        bodies
            .iter()
            .map(|b| serde_json::from_str(b).unwrap())
            .collect()
    }
}
fn refusal(status: u16, body: &str) -> Vec<u8> {
    format!(
        "HTTP/1.1 {status} Refused\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}
fn events(stream: String) -> Vec<u8> {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
        stream.len()
    )
    .into_bytes()
}
/// A complete OpenAI Responses answer.
fn openai_says(text: &str) -> Vec<u8> {
    let all = [
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ];
    events(all.iter().map(|e| format!("data: {e}\n\n")).collect())
}
/// A complete Anthropic Messages answer.
fn anthropic_says(text: &str) -> Vec<u8> {
    let all = [
        json!({"type":"message_start","message":{"usage":{"input_tokens":7,"output_tokens":1}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":text}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":3}}),
        json!({"type":"message_stop"}),
    ];
    events(
        all.iter()
            .map(|e| format!("event: {}\r\ndata: {e}\r\n\r\n", e["type"].as_str().unwrap()))
            .collect(),
    )
}
// The texts the two services send, as their documentation and the reference's own
// cases give them (`waing/ai/overflow.py`).
const OPENAI_OVERFLOW: &str = r#"{"error":{"message":"Your input exceeds the context window of this model. Please adjust your input and try again.","type":"invalid_request_error","param":"input","code":"context_length_exceeded"}}"#;
const ANTHROPIC_OVERFLOW: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213462 tokens > 200000 maximum"}}"#;
const ANTHROPIC_OUTPUT_CAP: &str = r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 4096 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000"}}"#;

fn msg(v: Value) -> Message {
    serde_json::from_value(v).unwrap()
}
/// Three short exchanges: well under the trigger, so only a refusal can compact.
fn short() -> Vec<Message> {
    (0..3)
        .flat_map(|i| {
            [
                msg(json!({"role":"user","content":format!("ask{i} ").repeat(80),"timestamp":1})),
                msg(json!({"role":"assistant","content":[{"type":"text","text":format!("reply{i} ").repeat(60)}],"stop_reason":"stop"})),
            ]
        })
        .collect()
}
fn window() -> Model {
    Model {
        context_window: 2000,
        max_tokens: 8192,
        ..Model::new("test", "main")
    }
}
/// Writes every summary and counts them.
#[derive(Default)]
struct Summarizer(Mutex<usize>);
impl runtime::Model for Summarizer {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        *self.0.lock().unwrap() += 1;
        Response {
            message: msg(json!({"role":"assistant","content":[{"type":"text","text":"## Goal\ncheckpoint"}],"stop_reason":"stop"})),
            events: vec!["start", "text_delta", "done"],
        }
    }
}
struct NoTools;
impl Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("No tools registered".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        unreachable!()
    }
}
fn session(dir: &std::path::Path) -> Handle {
    Sessions::open_persistent(
        dir,
        Config {
            version: (1, 0),
            principal: "local".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap()
    .session(SessionSpec::Create(SessionKey {
        id: SessionId::new("session").unwrap(),
        generation: 1,
    }))
    .unwrap()
}
/// One prompt through the driver with a compaction owner. Returns the settled
/// record of the turn and how many summaries were written.
fn turn(client: &dyn runtime::Model) -> (Value, usize) {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path());
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(client, &NoTools);
    driver.history = short();
    driver.compaction = Some(&owner);
    driver
        .run(
            &h,
            1,
            TurnRequest {
                operation: OperationId::new("turn").unwrap(),
                turn: Turn::Prompt {
                    text: "continue after the refusal".into(),
                    images: vec![],
                },
            },
            None,
        )
        .unwrap();
    let record = match h.lookup(OperationId::new("turn").unwrap()).unwrap() {
        OperationState::Terminal { result, .. } => serde_json::from_str(&result).unwrap(),
        state => panic!("{state:?}"),
    };
    let summaries = *summarizer.0.lock().unwrap();
    (record, summaries)
}
fn compacted(body: &Value) -> bool {
    body.to_string().contains("CONTEXT COMPACTION")
}

#[test]
fn an_openai_overflow_compacts_the_chat_and_asks_again() {
    let server = Server::new(vec![refusal(400, OPENAI_OVERFLOW), openai_says("done")]);
    let client = OpenAi::loopback("gpt-5.4", server.port).unwrap();
    let (record, summaries) = turn(&client);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "the refused request and one repeat: {record}");
    assert!(!compacted(&bodies[0]));
    assert!(compacted(&bodies[1]), "{}", bodies[1]);
    assert!(bodies[1].to_string().contains("continue after the refusal"));
    assert_eq!(summaries, 1);
    assert_eq!(record["result"], "done", "{record}");
    // The saved turn keeps what the provider said.
    let refused = &record["transcript"][1];
    assert_eq!(refused["stop_reason"], "error");
    let text = refused["error_message"].as_str().unwrap();
    assert!(
        text.starts_with("OpenAI API error (400): ") && text.contains("context_length_exceeded"),
        "{text}"
    );
}

#[test]
fn an_anthropic_overflow_compacts_the_chat_and_asks_again() {
    let server = Server::new(vec![
        refusal(400, ANTHROPIC_OVERFLOW),
        anthropic_says("done"),
    ]);
    let client = Anthropic::loopback("claude-haiku-4-5", server.port).unwrap();
    let (record, summaries) = turn(&client);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "the refused request and one repeat: {record}");
    assert!(!compacted(&bodies[0]));
    assert!(compacted(&bodies[1]), "{}", bodies[1]);
    assert_eq!(summaries, 1);
    assert_eq!(record["result"], "done", "{record}");
    let text = record["transcript"][1]["error_message"].as_str().unwrap();
    assert!(
        text.starts_with("400: ") && text.contains("prompt is too long: 213462 tokens > 200000 maximum"),
        "{text}"
    );
}

#[test]
fn an_anthropic_output_cap_refusal_lowers_the_limit_and_asks_again() {
    let server = Server::new(vec![
        refusal(400, ANTHROPIC_OUTPUT_CAP),
        anthropic_says("done"),
    ]);
    let client = Anthropic::loopback("claude-haiku-4-5", server.port).unwrap();
    let (record, summaries) = turn(&client);
    let bodies = server.bodies();
    assert_eq!(bodies.len(), 2, "the refused request and one repeat: {record}");
    assert_eq!(bodies[0]["max_tokens"], 64_000, "the model's own limit");
    assert_eq!(bodies[1]["max_tokens"], 2000);
    assert_eq!(bodies[1]["messages"], bodies[0]["messages"], "the same request");
    assert_eq!(summaries, 0, "an output cap does not compact");
    assert_eq!(record["result"], "done", "{record}");
    // The numbers the engine reads are in the saved text.
    let text = record["transcript"][1]["error_message"].as_str().unwrap();
    assert!(text.contains("available_tokens: 2000"), "{text}");
}

#[test]
fn the_anthropic_client_only_lowers_its_output_limit() {
    use runtime::Model as _;
    let client = Anthropic::loopback("claude-haiku-4-5", 9).unwrap();
    // Nothing to lower: the client already asks for no more than this.
    assert!(!client.limit_output(64_000));
    assert!(!client.limit_output(100_000));
    assert!(client.limit_output(100));
    assert!(!client.limit_output(100));
    assert!(!client.limit_output(2000), "a limit is never raised");
    assert!(client.limit_output(0), "at least one token is asked for");
    assert!(!client.limit_output(1));
}
