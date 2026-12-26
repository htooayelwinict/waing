//! Native Responses branch summaries, using the frozen Python prompt cases.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::Duration,
};
use waing_host::{
    compaction::{Call, Entry, Mode, Request},
    contracts::Message,
    models::Model,
    runtime::Model as _,
};
use waing_host::openai::OpenAi;

const TIMEOUT: Duration = Duration::from_secs(10);
const CHAT_ID: &str = "branch-summary-chat";
const CHAT_INSTRUCTIONS: &str = "Preserve these instructions on the next chat.";

struct Wire {
    head: String,
    body: Value,
}

impl Wire {
    fn read(socket: &mut TcpStream) -> Self {
        socket.set_read_timeout(Some(TIMEOUT)).unwrap();
        let mut reader = BufReader::new(socket);
        let mut head = String::new();
        loop {
            let mut line = String::new();
            assert_ne!(
                reader.read_line(&mut line).unwrap(),
                0,
                "incomplete request"
            );
            if line == "\r\n" {
                break;
            }
            head.push_str(&line);
        }
        let mut body = vec![
            0;
            Self::header(&head, "content-length")
                .unwrap()
                .parse()
                .unwrap()
        ];
        reader.read_exact(&mut body).unwrap();
        Self {
            head,
            body: serde_json::from_slice(&body).unwrap(),
        }
    }

    fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
        head.lines().find_map(|line| {
            let (key, value) = line.split_once(':')?;
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }
}

struct Loopback {
    port: u16,
    requests: Arc<Mutex<Vec<Wire>>>,
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl Loopback {
    fn scripted(texts: &[&'static str]) -> Self {
        let texts = texts.to_vec();
        Self::start(move |index, socket| send_answer(socket, texts[index]))
    }

    fn start(mut reply: impl FnMut(usize, &mut TcpStream) + Send + 'static) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (seen, ended) = (Arc::clone(&requests), Arc::clone(&stop));
        let join = thread::spawn(move || {
            for (index, socket) in listener.incoming().enumerate() {
                let mut socket = socket.unwrap();
                if ended.load(SeqCst) {
                    break;
                }
                let wire = Wire::read(&mut socket);
                seen.lock().unwrap().push(wire);
                reply(index, &mut socket);
            }
        });
        Self {
            port,
            requests,
            stop,
            join: Some(join),
        }
    }

    fn shutdown(&mut self) -> thread::Result<()> {
        let Some(join) = self.join.take() else {
            return Ok(());
        };
        self.stop.store(true, SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        join.join()
    }

    fn finish(mut self) -> Vec<Wire> {
        self.shutdown().unwrap();
        std::mem::take(&mut *self.requests.lock().unwrap())
    }
}

impl Drop for Loopback {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}

fn send_answer(socket: &mut TcpStream, text: &str) {
    let delta = json!({"type":"response.output_text.delta","output_index":0,"delta":text});
    let done = json!({"type":"response.completed","response":{"status":"completed","output":[
        {"type":"message","role":"assistant","content":[{"type":"output_text","text":text}]}
    ]}});
    let stream = format!("data: {delta}\n\ndata: {done}\n\n");
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{stream}",
        stream.len(),
    )
    .unwrap();
}

fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text})).unwrap()
}

fn user_item(text: &str) -> Value {
    json!({"role":"user","content":[{"type":"input_text","text":text}]})
}

fn fixture() -> Value {
    serde_json::from_str(include_str!(
        "../../waing-host/tests/reference/branch_instructions.json"
    ))
    .unwrap()
}

fn branch_request(
    client: &OpenAi,
    model: &str,
    window: u64,
    fixture: &Value,
    instructions: &str,
    replace: bool,
) {
    let rows: Vec<_> = fixture["selected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| Entry {
            id: row["id"].as_str().unwrap().into(),
            message: serde_json::from_value(row["message"].clone()).unwrap(),
        })
        .collect();
    let active = Model {
        context_window: window,
        max_tokens: 8192,
        ..Model::new("openai", model)
    };
    let auxiliary = Model {
        context_window: 100_000,
        max_tokens: 97,
        ..Model::new("openai", "gpt-4.1-mini")
    };
    let checkpoint = Request {
        now: 1000,
        date: "2026-06-07",
        active: &active,
        summary: Some(&auxiliary),
        mode: Mode::Branch,
        cancel: &AtomicBool::new(false),
    }
    .generate_branch(&rows, Some(instructions), replace, |call| {
        assert!(
            std::ptr::eq(call.model, &active),
            "branch must use the active descriptor"
        );
        assert_eq!(
            call.max_tokens, 2048,
            "engine requests its usual branch cap"
        );
        let answer = client.summarize(&call);
        assert_eq!(answer.message.fields["stop_reason"], "stop");
        Ok((answer.message.text(), Default::default()))
    })
    .unwrap();
    assert!(checkpoint.summary.contains("fixture summary"));
}

fn branch_wire(case: &str, model: &str, window: u64, role: &str, suffix: &str, expected_cap: u64) {
    let fixture = fixture();
    let case = &fixture["cases"][case];
    let expected = &case["request"];
    let instructions = format!(
        "{}{suffix}",
        case["options"]["customInstructions"].as_str().unwrap()
    );
    let expected_prompt = format!("{}{suffix}", expected["prompt"].as_str().unwrap());
    let server = Loopback::scripted(&["fixture summary"]);
    let client = OpenAi::loopback(model, server.port)
        .unwrap()
        .with_max_retries(0);
    branch_request(
        &client,
        model,
        window,
        &fixture,
        &instructions,
        case["options"]["replaceInstructions"]
            .as_bool()
            .unwrap_or(false),
    );
    let sent = server.finish();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].head.starts_with("POST /v1/responses HTTP/1.1\r\n"));
    let body = &sent[0].body;
    assert_eq!(body["model"], model);
    let input = body["input"].as_array().unwrap();
    assert_eq!(input.len(), 2, "branch request must have exactly two items");
    assert_eq!(input[0], json!({"role":role,"content":expected["system"]}));
    // Avoid dumping an entire pressure fixture if the content differs.
    assert!(
        input[1] == user_item(&expected_prompt),
        "branch user item differs from Python"
    );
    assert_eq!(
        body["max_output_tokens"], expected_cap,
        "Python branch wire output limit"
    );
}

#[test]
fn focused_branch_sends_developer_and_exact_prompt_on_bound_model() {
    branch_wire("focus", "gpt-5.4", 272_000, "developer", "", 2048);
}

#[test]
fn replacement_branch_sends_system_and_exact_prompt_on_bound_model() {
    branch_wire("replace", "gpt-4o", 128_000, "system", "", 2048);
}

#[test]
fn focused_branch_clamps_to_active_window_after_appending_focus() {
    // Python estimates system 78 and 61,009 prompt code points as 15,253.
    // Active window 20,000 minus the estimates and 4,096 leaves 573.
    branch_wire(
        "focus",
        "gpt-4o",
        20_000,
        "system",
        &"界".repeat(60_245),
        573,
    );
}

#[test]
fn replacement_branch_applies_responses_floor_after_context_clamp() {
    // Python estimates system 78 and 63,273 prompt code points as 15,819.
    // The remaining seven are below the Responses floor.
    branch_wire(
        "replace",
        "gpt-4o",
        20_000,
        "system",
        &"界".repeat(63_218),
        16,
    );
}

#[test]
fn branch_summary_isolates_settings_and_preserves_them_on_the_same_client() {
    let server = Loopback::scripted(&["fixture summary", "regular reply"]);
    let shown = Arc::new(Mutex::new(String::new()));
    let observer = Arc::clone(&shown);
    let client = OpenAi::loopback("gpt-5.4", server.port)
        .unwrap()
        .with_max_retries(0)
        .with_tools(vec![json!({
            "name":"read", "description":"Read a file", "parameters":{"type":"object"}
        })])
        .unwrap()
        .with_instructions(CHAT_INSTRUCTIONS)
        .with_session(CHAT_ID)
        .unwrap()
        .with_thinking("high")
        .on_text(move |text| observer.lock().unwrap().push_str(text));
    let model = Model::new("openai", "gpt-5.4");
    let stop = AtomicBool::new(false);
    let answer = client.summarize(&Call {
        system: Some("Branch instructions only."),
        model: &model,
        prompt: "Branch input.",
        max_tokens: 73,
        cancel: &stop,
    });
    assert_eq!(answer.message.text(), "fixture summary");
    assert!(
        shown.lock().unwrap().is_empty(),
        "the chat observer saw summary text"
    );
    let answer = client.respond(&[user("regular prompt")], &stop, &mut |_| {});
    assert_eq!(answer.message.text(), "regular reply");
    assert_eq!(*shown.lock().unwrap(), "regular reply");
    let sent = server.finish();
    assert_eq!(sent.len(), 2);
    let summary = &sent[0].body;
    let chat = &sent[1].body;
    assert_eq!(
        summary["input"],
        json!([
            {"role":"developer","content":"Branch instructions only."}, user_item("Branch input.")
        ])
    );
    assert_eq!(
        summary["max_output_tokens"], 73,
        "honor a non-default explicit cap"
    );
    for key in ["tools", "instructions", "include", "prompt_cache_key"] {
        assert!(summary.get(key).is_none(), "summary leaked {key}");
    }
    assert_eq!(summary["reasoning"], json!({"effort":"none"}));
    assert_eq!(
        chat["input"],
        json!([
            {"role":"developer","content":CHAT_INSTRUCTIONS}, user_item("regular prompt")
        ])
    );
    assert_eq!(chat["max_output_tokens"], 128_000);
    assert_eq!(chat["tools"].as_array().unwrap().len(), 1);
    assert_eq!(chat["tools"][0]["name"], "read");
    assert_eq!(chat["reasoning"], json!({"effort":"high","summary":"auto"}));
    assert_eq!(chat["include"], json!(["reasoning.encrypted_content"]));
    assert_eq!(chat["prompt_cache_key"], CHAT_ID);
    for key in ["x-client-request-id", "session_id"] {
        assert_eq!(Wire::header(&sent[0].head, key), None);
        assert_eq!(Wire::header(&sent[1].head, key), Some(CHAT_ID));
    }
}

#[test]
fn systemless_summary_hook_keeps_the_clients_listed_or_omitted_limit() {
    let server = Loopback::scripted(&["ordinary reply", "deep reply"]);
    let regular = OpenAi::loopback("gpt-4o", server.port).unwrap();
    let bare = regular.clone().without_output_limit();
    let model = Model::new("openai", "gpt-4o");
    let stop = AtomicBool::new(false);
    for (client, prompt, reply) in [
        (regular, "ordinary prompt", "ordinary reply"),
        (bare, "deep prompt", "deep reply"),
    ] {
        let answer = client.summarize(&Call {
            system: None,
            model: &model,
            prompt,
            max_tokens: 73,
            cancel: &stop,
        });
        assert_eq!(answer.message.text(), reply);
    }
    let sent = server.finish();
    assert_eq!(sent.len(), 2);
    assert_eq!(sent[0].body["input"], json!([user_item("ordinary prompt")]));
    assert_eq!(sent[1].body["input"], json!([user_item("deep prompt")]));
    assert_eq!(sent[0].body["max_output_tokens"], 16_384);
    assert!(sent[1].body.get("max_output_tokens").is_none());
}

#[test]
fn openai_responses_replay_keeps_its_single_flattened_user_item() {
    let server = Loopback::scripted(&["fixture replay"]);
    let client = OpenAi::profile_loopback("openai", "gpt-5.4", server.port).unwrap();
    let model = Model::new("openai", "gpt-5.4");
    let answer = client.summarize(&Call {
        system: Some("Branch instructions."),
        model: &model,
        prompt: "Branch input.",
        max_tokens: 73,
        cancel: &AtomicBool::new(false),
    });
    assert_eq!(answer.message.text(), "fixture replay");
    let sent = server.finish();
    assert_eq!(sent.len(), 1);
    assert!(sent[0].head.starts_with("POST /v1/responses HTTP/1.1\r\n"));
    assert_eq!(sent[0].body["model"], "gpt-5.4");
    assert_eq!(
        sent[0].body["input"],
        json!([user_item("Branch instructions.\n\nBranch input.")])
    );
    assert!(sent[0].body.get("max_output_tokens").is_none());
}

#[test]
fn preaborted_branch_summary_never_connects() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let client = OpenAi::loopback("gpt-4o", listener.local_addr().unwrap().port()).unwrap();
    let model = Model::new("openai", "gpt-4o");
    let (settled, result) = mpsc::channel();
    let (answer, accepted) = thread::scope(|scope| {
        scope.spawn(|| {
            let answer = client.summarize(&Call {
                system: Some("Branch instructions."),
                model: &model,
                prompt: "Branch input.",
                max_tokens: 2048,
                cancel: &AtomicBool::new(true),
            });
            settled.send(answer).unwrap();
        });
        let answer = result.recv_timeout(TIMEOUT);
        let accepted = listener.accept().map(|_| ()).map_err(|error| error.kind());
        drop(listener);
        (answer, accepted)
    });
    assert_eq!(accepted, Err(std::io::ErrorKind::WouldBlock));
    let answer = answer.expect("pre-abort must settle without a peer");
    assert_eq!(answer.message.fields["stop_reason"], "aborted");
    assert!(answer.message.text().is_empty());
}

#[test]
fn inflight_branch_summary_aborts_while_the_peer_withholds_its_reply() {
    let (accepted, observed) = mpsc::channel();
    let (release, wait) = mpsc::channel();
    let server = Loopback::start(move |_, _| {
        accepted.send(()).unwrap();
        let _ = wait.recv_timeout(TIMEOUT * 2);
    });
    let client = OpenAi::loopback("gpt-4o", server.port).unwrap();
    let model = Model::new("openai", "gpt-4o");
    let stop = AtomicBool::new(false);
    let (settled, result) = mpsc::channel();
    let answer = thread::scope(|scope| {
        scope.spawn(|| {
            let answer = client.summarize(&Call {
                system: Some("Branch instructions."),
                model: &model,
                prompt: "Branch input.",
                max_tokens: 2048,
                cancel: &stop,
            });
            settled.send(answer).unwrap();
        });
        let peer = observed.recv_timeout(TIMEOUT);
        stop.store(true, SeqCst);
        let answer = result.recv_timeout(TIMEOUT);
        let _ = release.send(());
        peer.expect("peer must receive the full request before cancellation");
        answer.expect("cancellation must settle before the peer is released")
    });
    assert_eq!(answer.message.fields["stop_reason"], "aborted");
    assert!(answer.message.text().is_empty());
    assert_eq!(server.finish().len(), 1);
}
