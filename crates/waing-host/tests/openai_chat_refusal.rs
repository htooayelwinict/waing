//! OpenAI Chat Completions can report a refusal inside an accepted SSE response.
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

const REFUSED_CHAT: &str = concat!(
    r#"data: {"choices":[{"delta":{"content":"Draft ","tool_calls":[{"index":0,"id":"call_review","type":"function","function":{"name":"inspect","arguments":"{\"path\":"}}]},"finish_reason":null}]}"#,
    "\r\n\r\n",
    r#"data: {"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"draft\"}"}}]},"finish_reason":null}]}"#,
    "\r\n\r\n",
    r#"data: {"choices":[{"delta":{},"finish_reason":"content_filter"}]}"#,
    "\r\n\r\ndata: [DONE]\r\n\r\n"
);

#[test]
fn chat_content_filter_preserves_its_finish_reason_after_tool_fragments() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let mut model = ModelSpec::new("openai", "gpt-4.1");
    model
        .extra
        .insert("api".into(), json!("openai-completions"));
    model
        .extra
        .insert("baseUrl".into(), json!(format!("http://{address}/v1")));
    let tool = json!({
        "name": "inspect",
        "description": "Inspect a fixture",
        "parameters": {"type": "object", "properties": {"path": {"type": "string"}}}
    });
    let client =
        Configured::new(&model, "dummy-test", &[], vec![], vec![tool], String::new()).unwrap();
    let history: [Message; 1] =
        [
            serde_json::from_value(json!({"role": "user", "content": "Inspect a fixture"}))
                .unwrap(),
        ];
    let server = thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut request = BufReader::new(&mut socket);
        let mut headers = String::new();
        while !headers.ends_with("\r\n\r\n") {
            assert_ne!(request.read_line(&mut headers).unwrap(), 0);
        }
        assert!(headers.starts_with("POST /v1/chat/completions HTTP/"));
        let length = headers
            .to_ascii_lowercase()
            .lines()
            .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
            .unwrap();
        let mut body = vec![0; length];
        request.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["stream"], true);
        assert_eq!(body["tools"][0]["function"]["name"], "inspect");
        write!(
            socket,
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{REFUSED_CHAT}",
            REFUSED_CHAT.len()
        )
        .unwrap();
    });

    let mut text = String::new();
    let response = client.respond(&history, &AtomicBool::new(false), &mut |s| text.push_str(s));
    assert_eq!(text, "Draft ");
    server.join().unwrap();
    assert_eq!(
        response
            .events
            .iter()
            .filter(|&&kind| kind == "toolcall_delta")
            .count(),
        2
    );
    assert_eq!(response.events.last(), Some(&"error"));
    assert_eq!(response.message.fields["stop_reason"], "error");
    assert_eq!(
        response.message.fields["error_message"],
        "Provider finish_reason: content_filter"
    );
}
