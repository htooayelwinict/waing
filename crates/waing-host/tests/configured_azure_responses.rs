//! Loopback acceptance for the configured Azure OpenAI Responses route.
use serde_json::{Value, json};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::atomic::AtomicBool,
    thread,
    time::Duration,
};
use waing_host::{contracts::Message, models::Model as ModelSpec};
use waing_host::{openai::Configured, runtime::Model};

const REPLY: &str = concat!(
    r#"data: {"type":"response.output_item.added","output_index":0,"item":{"type":"message","id":"msg_fixture","role":"assistant","status":"completed","content":[]}}"#,
    "\r\n\r\n",
    r#"data: {"type":"response.output_text.delta","output_index":0,"delta":"Azure "}"#,
    "\r\n\r\n",
    r#"data: {"type":"response.output_text.delta","output_index":0,"delta":"fixture reply"}"#,
    "\r\n\r\n",
    r#"data: {"type":"response.output_item.done","output_index":0,"item":{"type":"message","id":"msg_fixture","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Azure fixture reply"}]}}"#,
    "\r\n\r\n",
    r#"data: {"type":"response.completed","response":{"status":"completed","output":[{"type":"message","id":"msg_fixture","role":"assistant","status":"completed","content":[{"type":"output_text","text":"Azure fixture reply"}]}],"usage":{"input_tokens":7,"output_tokens":3,"total_tokens":10}}}"#,
    "\r\n\r\n",
);

fn round_trip(
    model: ModelSpec,
    path: &str,
    key: &str,
    headers: &[(String, String)],
    status: &'static str,
) -> (String, Value) {
    round_trip_history(model, path, key, headers, status, vec![], Request::Plain)
}

enum Request<'a> {
    Plain,
    Measured(Option<&'a str>),
}

fn round_trip_history(
    mut model: ModelSpec,
    path: &str,
    key: &str,
    headers: &[(String, String)],
    status: &'static str,
    mut history: Vec<Message>,
    request: Request<'_>,
) -> (String, Value) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    model.extra.insert(
        "baseUrl".into(),
        json!(format!("http://{}{path}", listener.local_addr().unwrap())),
    );
    let client = Configured::new(&model, key, headers, vec![], vec![], "Be brief.".into()).unwrap();
    let chat = model.extra["api"] == "openai-completions";
    let reply = if chat {
        concat!(
            r#"data: {"choices":[{"delta":{"content":"Azure fixture reply"},"finish_reason":"stop"}]}"#,
            "\n\n",
            r#"data: {"choices":[],"usage":{"completion_tokens":3,"total_tokens":10}}"#,
            "\n\ndata: [DONE]\n\n",
        )
    } else {
        REPLY
    };
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut reader = BufReader::new(&mut socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert_ne!(reader.read_line(&mut head).unwrap(), 0);
        }
        let length = head
            .to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        let mut body = vec![0; length];
        reader.read_exact(&mut body).unwrap();
        write!(
            socket,
            "HTTP/1.1 {status}\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{reply}",
            reply.len()
        )
        .unwrap();
        (head, serde_json::from_slice(&body).unwrap())
    });
    let input: Message =
        serde_json::from_value(json!({"role":"user","content":"Ping from the fixture"})).unwrap();
    let mut text = String::new();
    history.push(input);
    let abort = AtomicBool::new(false);
    let response = if let Request::Measured(rules) = request {
        let (response, usage) = client.stream_measured(
            waing_host::runtime::Call {
                history: &history,
                abort: &abort,
                text: &mut |s| text.push_str(s),
                thinking: None,
                event: &mut |_| {},
            },
            rules,
        );
        let usage = usage.expect("configured route lost native usage");
        assert_eq!(usage.prompt, (!chat).then_some(7));
        assert_eq!(usage.output, Some(3));
        response
    } else {
        client.respond(&history, &abort, &mut |s| text.push_str(s))
    };
    assert_eq!(
        response.message.fields["stop_reason"], "stop",
        "{:?}",
        response.message.fields
    );
    assert_eq!(response.events.last(), Some(&"done"));
    assert_eq!(text, "Azure fixture reply");
    assert_eq!(response.message.text(), text);
    assert_eq!(response.message.fields["api"], model.extra["api"]);
    if !chat {
        assert_eq!(response.message.fields["usage"]["input"], 7);
    }
    assert_eq!(response.message.fields["usage"]["output"], 3);
    server.join().unwrap()
}

fn expected_input() -> Value {
    json!([
        {"role":"system","content":"Be brief."},
        {"role":"user","content":[{"type":"input_text","text":"Ping from the fixture"}]}
    ])
}

#[test]
fn configured_azure_responses_matches_the_reference_request_and_completion() {
    let mut model = ModelSpec::new("azure-openai-responses", "fixture-deployment");
    model
        .extra
        .insert("api".into(), json!("azure-openai-responses"));
    (model.max_tokens, model.context_window) = (128, 8192);
    let (head, body) = round_trip(
        model.clone(),
        "/openai/v1?tag=two%20words&api-version=2025-03-01-preview",
        "fixture-azure-key",
        &[
            ("Authorization".into(), "Bearer fixture-shadow".into()),
            ("API-Key".into(), "fixture-stale-key".into()),
            ("X-Fixture".into(), "configured-route".into()),
        ],
        "201 Created",
    );
    assert!(head.starts_with(
        "POST /openai/v1/responses?tag=two+words&api-version=2025-03-01-preview HTTP/"
    ));
    let head = head.to_ascii_lowercase();
    assert_eq!(
        head.lines()
            .filter(|line| line.starts_with("api-key:"))
            .collect::<Vec<_>>(),
        ["api-key: fixture-azure-key"]
    );
    assert!(!head.contains("authorization:"));
    assert!(head.contains("\r\nx-fixture: configured-route\r\n"));
    assert_eq!(
        body,
        json!({
            "model":"fixture-deployment","input":expected_input(),"stream":true,"store":false,
            "max_output_tokens":128
        })
    );

    for (base, expected) in [
        (
            "https://sample.openai.azure.com/",
            "https://sample.openai.azure.com/openai/v1/responses?api-version=v1",
        ),
        (
            "https://sample.cognitiveservices.azure.com/openai/",
            "https://sample.cognitiveservices.azure.com/openai/v1/responses?api-version=v1",
        ),
        (
            "https://sample.ai.azure.com/openai/v1/responses?api-version=2025-03-01-preview",
            "https://sample.ai.azure.com/openai/v1/responses?api-version=v1",
        ),
        (
            "http://127.0.0.1:1234/mock?flag&api%2Dversion=old&api-version=new#discarded",
            "http://127.0.0.1:1234/mock/responses?flag=&api-version=new",
        ),
    ] {
        model.extra.insert("baseUrl".into(), json!(base));
        assert_eq!(Configured::endpoint(&model).unwrap(), expected);
    }
}

#[test]
fn configured_openai_responses_keeps_its_bearer_and_existing_request() {
    let mut model = ModelSpec::new("openai", "gpt-fixture");
    model.extra.insert("api".into(), json!("openai-responses"));
    (model.max_tokens, model.context_window) = (128, 4096);
    let (head, body) = round_trip(
        model,
        "/v1/responses/",
        "fixture-openai-key",
        &[("X-Fixture".into(), "configured-route".into())],
        "200 OK",
    );
    assert!(head.starts_with("POST /v1/responses HTTP/"));
    let head = head.to_ascii_lowercase();
    assert!(head.contains("\r\nauthorization: bearer fixture-openai-key\r\n"));
    assert!(!head.contains("\r\napi-key:"));
    assert!(head.contains("\r\nx-fixture: configured-route\r\n"));
    assert_eq!(
        body,
        json!({
            "model":"gpt-fixture","input":expected_input(),"stream":true,"store":false
        })
    );
}

#[test]
fn oversized_instructions_do_not_send_below_the_history_trigger() {
    check_instruction_limit(false);
}

#[test]
fn previous_usage_cannot_hide_new_instructions() {
    check_instruction_limit(true);
}

fn check_instruction_limit(prior_usage: bool) {
    use waing_host::context::{Policy, estimate, measure};
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut model = ModelSpec::new("openai", "gpt-fixture");
    model.extra.insert("api".into(), json!("openai-responses"));
    model.extra.insert(
        "baseUrl".into(),
        json!(format!("http://{}", listener.local_addr().unwrap())),
    );
    (model.max_tokens, model.context_window) = (8_000, 128_000);
    let mut policy = Policy::new(model.context_window);
    policy.output = model.max_tokens;
    let budget = policy.budget().unwrap();
    assert_eq!(
        (
            budget.trigger,
            budget.tail,
            budget.soft_ceiling,
            budget.summary_max
        ),
        (90_000, 18_000, 27_000, 6_400)
    );
    let mut history: Vec<Message> = vec![
        serde_json::from_value(json!({"role":"user","content":"a".repeat(89_999 * 4)})).unwrap(),
    ];
    assert_eq!(estimate(&history[0]) as u64, budget.trigger - 1);
    let system = "s".repeat(38_002 * 4);
    assert_eq!(measure(&system, &history, &[]).total(), 128_001);
    if prior_usage {
        history.insert(
            0,
            serde_json::from_value(json!({
                "role":"assistant", "content":"done", "stop_reason":"stop", "usage":{"input":5}
            }))
            .unwrap(),
        );
        assert!(measure(&system, &history, &[]).total() < 128_000);
    }
    let client = Configured::new(&model, "fixture", &[], vec![], vec![], system).unwrap();
    assert_no_send(listener, client, history);
}

fn assert_no_send(listener: TcpListener, client: Configured, history: Vec<Message>) {
    listener.set_nonblocking(true).unwrap();
    let response = thread::scope(|scope| {
        let request =
            scope.spawn(|| client.respond(&history, &AtomicBool::new(false), &mut |_| {}));
        while !request.is_finished() {
            match listener.accept() {
                Ok((socket, _)) => {
                    drop(socket);
                    panic!("oversized request reached transport");
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(1))
                }
                Err(e) => panic!("{e}"),
            }
        }
        request.join().unwrap()
    });
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert!(waing_host::context::is_overflow(
        response.message.fields["error_message"].as_str().unwrap()
    ));
}

fn azure(window: u64) -> ModelSpec {
    let mut m = ModelSpec::new("azure-openai-responses", "fixture-deployment");
    m.extra
        .insert("api".into(), json!("azure-openai-responses"));
    (m.max_tokens, m.context_window) = (8000, window);
    m
}

#[test]
fn azure_needs_sixteen_tokens_after_input() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut m = azure(24);
    m.extra.insert(
        "baseUrl".into(),
        json!(format!("http://{}/openai", listener.local_addr().unwrap())),
    );
    let client = Configured::new(&m, "fixture", &[], vec![], vec![], "Be brief.".into()).unwrap();
    let history =
        serde_json::from_value(json!([{"role":"user","content":"Ping from the fixture"}])).unwrap();
    assert_no_send(listener, client, history);
}

#[test]
fn discarded_prompt_does_not_consume_azure_capacity() {
    let history = serde_json::from_value(json!([
        {"role":"user","content":"x".repeat(50000)},
        {"role":"assistant","content":[],"stop_reason":"aborted"}
    ]))
    .unwrap();
    // Three system tokens and six user tokens leave exactly sixteen.
    let (_, body) = round_trip_history(
        azure(25),
        "/openai",
        "fixture-key",
        &[],
        "200 OK",
        history,
        Request::Plain,
    );
    assert_eq!(body["max_output_tokens"], 16);
    assert_eq!(body["input"], expected_input());
}

#[test]
fn configured_routes_forward_native_usage() {
    let mut openai = ModelSpec::new("openai", "gpt-fixture");
    openai.extra.insert("api".into(), json!("openai-responses"));
    for model in [azure(8192), openai] {
        round_trip_history(
            model,
            "/v1",
            "fixture-key",
            &[],
            "200 OK",
            vec![],
            Request::Measured(None),
        );
    }
}

#[test]
fn configured_chat_keeps_prompt_unknown_despite_billing_total() {
    let mut model = ModelSpec::new("openai", "gpt-fixture");
    model
        .extra
        .insert("api".into(), json!("openai-completions"));
    round_trip_history(
        model,
        "/v1",
        "fixture-key",
        &[],
        "200 OK",
        vec![],
        Request::Measured(None),
    );
}

#[test]
fn configured_rules_share_one_host_section_and_limit_output() {
    for (api, field, cap) in [
        ("openai-completions", "max_completion_tokens", 1),
        ("openai-responses", "max_output_tokens", 16),
        ("azure-openai-responses", "max_output_tokens", 16),
    ] {
        let mut model = ModelSpec::new("openai", "gpt-fixture");
        model.extra.insert("api".into(), json!(api));
        (model.context_window, model.max_tokens) = (64, 256);
        let (_, body) = round_trip_history(
            model,
            "/v1",
            "fixture-key",
            &[],
            "200 OK",
            vec![],
            Request::Measured(Some("Keep files unchanged.")),
        );
        let rows = body
            .get("messages")
            .unwrap_or(&body["input"])
            .as_array()
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(
            rows[0],
            json!({"role":"system","content":"Be brief.\n\nKeep files unchanged."})
        );
        assert_eq!(rows[1]["role"], "user");
        assert_eq!(body[field], cap);
    }
}

#[test]
fn configured_mandatory_rules_fail_closed_before_transport() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut model = azure(64);
    model.extra.insert(
        "baseUrl".into(),
        json!(format!("http://{}/openai", listener.local_addr().unwrap())),
    );
    let client = Configured::new(&model, "fixture", &[], vec![], vec![], "base".into()).unwrap();
    let huge = "x".repeat(256);
    for (role, rule) in [
        ("system", "rule"),
        ("developer", "rule"),
        ("user", " "),
        ("user", huge.as_str()),
    ] {
        let row = serde_json::from_value(json!({"role":role,"content":"test"})).unwrap();
        let answer = client.stream_constrained(
            waing_host::runtime::Call {
                history: &[row],
                abort: &AtomicBool::new(false),
                text: &mut |_| {},
                thinking: None,
                event: &mut |_| {},
            },
            rule,
        );
        let fields = answer.message.fields;
        assert_eq!(fields["stop_reason"], "error");
        if rule == huge {
            assert!(waing_host::context::is_overflow(
                fields["error_message"].as_str().unwrap()
            ));
        } else {
            assert_eq!(fields["retryable"], false);
        }
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
