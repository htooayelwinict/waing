//! T1. A complete tool item is still provisional until the response is complete.
use super::*;
use serde_json::{Value, json};

#[derive(Default)]
struct CountingTool(AtomicUsize);

impl runtime::Tools for CountingTool {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }

    fn execute(&self, call: &Value, _: &AtomicBool) -> r#loop::ToolResult {
        self.0.fetch_add(1, SeqCst);
        assert_eq!(call["name"], "read");
        assert_eq!(call["arguments"], json!({"path":"notes.txt"}));
        r#loop::ToolResult::Success {
            text: "fixture".into(),
            terminate: true,
        }
    }
}

#[test]
fn orphan_openai_arguments_keep_truncation_retry_but_can_never_confirm_a_call() {
    let args = r#"{"path":"notes.txt"}"#;
    let orphan =
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":args});
    let terminal = json!({"type":"response.completed","response":{"status":"completed","output":[
        {"type":"function_call","id":"fc_1","call_id":"call_1","name":"read",
         "arguments":args,"status":"completed"}
    ]}});
    let mut outcomes = vec![];
    for (frames, diagnostic) in [
        (
            vec![&orphan],
            "Responses stream ended before a terminal response event",
        ),
        (vec![&orphan, &terminal], "Inconsistent OpenAI tool call"),
    ] {
        let body: String = frames
            .iter()
            .map(|frame| format!("data: {frame}\n\n"))
            .collect();
        let reply = said("200 OK", &body);
        let server = Server::new(&reply);
        let model = OpenAi::loopback("gpt-5.4", server.port).unwrap()
            .with_tools(vec![json!({"name":"read","description":"Read a file",
                "parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}})])
            .unwrap();
        let tool = CountingTool::default();
        let mut driver = runtime::Driver::new(&model, &tool);
        driver.max_retries = 1;
        driver.retry_delay_ms = 0;
        let session = session();
        session.run(&driver, prompt()).unwrap();
        let result = saved(&session);
        let trace: Value = serde_json::from_str(&result).unwrap();
        let assistant = trace["transcript"].as_array().unwrap().last().unwrap();
        outcomes.push((
            server.requests(),
            tool.0.load(SeqCst),
            assistant["error_message"] == diagnostic,
            assistant["content"].clone(),
        ));
    }
    assert_eq!(outcomes, [(2, 0, true, json!([])), (1, 0, true, json!([]))]);
}

#[test]
fn a_cut_openai_tool_stream_never_executes_the_provisional_call() {
    let args = r#"{"path":"notes.txt"}"#;
    let item = json!({"type":"function_call","id":"fc_1","call_id":"call_1",
                      "name":"read","arguments":args,"status":"completed"});
    let frames = [
        json!({"type":"response.output_item.added","output_index":0,
               "item":{"type":"function_call","id":"fc_1","call_id":"call_1","name":"read","arguments":""}}),
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":args}),
        json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":args}),
        json!({"type":"response.output_item.done","output_index":0,"item":item}),
        json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
    ];
    let chunks: Vec<_> = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    let length = chunks.concat().len();
    // The same declared length in every case forces a real HTTP cut, distinct
    // from a complete HTTP transfer missing its terminal SSE event.
    for end in 2..=chunks.len() {
        let body = chunks[..end].concat();
        let server = Server::new(&format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n{body}"
        ));
        let model = OpenAi::loopback("gpt-5.4", server.port)
            .unwrap()
            .with_tools(vec![json!({"name":"read","description":"Read a file",
                "parameters":{"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}})])
            .unwrap();
        let tool = CountingTool::default();
        let mut driver = runtime::Driver::new(&model, &tool);
        driver.max_retries = 2;
        driver.retry_delay_ms = 0;
        driver.limit = Some(2);
        let session = session();
        session.run(&driver, prompt()).unwrap();
        let result = saved(&session);
        assert_eq!(server.requests(), 1, "after frame {end}: {result}");
        assert_eq!(
            tool.0.load(SeqCst),
            usize::from(end == chunks.len()),
            "after frame {end}: {result}"
        );
        if end < chunks.len() {
            let diagnostic = format!("received {} bytes, expected {length}", body.len());
            assert!(result.contains(&diagnostic), "after frame {end}: {result}");
        }
    }
}
