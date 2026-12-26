use super::*;

#[path = "tool_images/provider.rs"]
mod provider;
use provider::ImageProvider;

const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const SESSION: &[&str] = &["--session", "chat.jsonl", "--tools", "mcp"];
const PROVIDER_BUDGET: Duration = Duration::from_secs(90);

const IMAGE_SERVER: &str = r#"
while IFS= read -r line; do
 printf '%s\n' "$line" >> log
 id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
 case "$line" in
 *'"method":"initialize"'*) reply '{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"fake","version":"1"}}' ;;
 *'"method":"tools/list"'*) reply '{"tools":[{"name":"image","inputSchema":{"type":"object"}}]}' ;;
 *'"method":"tools/call"'*) reply "$(cat image-result.json)" ;;
 esac
done
"#;

fn image_home(result: Value) -> (tempfile::TempDir, PathBuf) {
    let mut config = servers();
    config["mcpServers"]["fake"]["args"] = json!(["-c", IMAGE_SERVER]);
    let (dir, home) = home(Some(config));
    std::fs::write(home.join("image-result.json"), result.to_string()).unwrap();
    (dir, home)
}

fn image_result(before: &str) -> Value {
    json!({
        "content": [
            {"type":"text","text":before},
            {"type":"image","mimeType":"image/gif","data":GIF},
            {"type":"text","text":"after"},
        ],
        "structuredContent": {"ok":true},
    })
}

fn call_image(id: u32) -> Vec<Value> {
    call(
        id,
        json!({"server":"fake","operation":"tools.call","name":"image","arguments":{}}),
    )
}

fn output_for(body: &Value, call_id: &str) -> Value {
    body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
        .unwrap_or_else(|| panic!("no tool result for {call_id} in {body}"))["output"]
        .clone()
}

#[test]
fn mcp_local_tool_images_reach_saved_result_and_vision_request() {
    let (_dir, home) = image_home(image_result("before"));
    let server = ImageProvider::start(
        vec![call_image(73), said("Image received."), said("Replayed.")],
        PROVIDER_BUDGET,
    );
    let mut terminal = Terminal::start(&home, server.port, SESSION);
    terminal.turn("fetch the image", "1\r", "Image received.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let saved = only_saved_mcp_result(&home);
    assert_eq!(saved["toolCallId"], "call_73|fc_73");
    assert_eq!(saved["isError"], false);
    assert_eq!(
        saved["content"],
        json!([
            {"type":"text","text":"before"},
            {"type":"image","mimeType":"image/gif","data":GIF},
            {"type":"text","text":"after"},
            {"type":"text","text":"{\"ok\":true}"},
        ])
    );
    assert_eq!(
        saved["details"],
        json!({"waingMcp": {
            "operation":"call","server":"fake","isError":false,
            "hasStructuredContent":true,"spilled":false,
        }})
    );
    let expected = json!([
        {"type":"input_text","text":"before\nafter\n{\"ok\":true}"},
        {"type":"input_image","detail":"auto","image_url":format!("data:image/gif;base64,{GIF}")},
    ]);
    let mut terminal = Terminal::start(&home, server.port, SESSION);
    let mark = terminal.mark();
    terminal.press("describe the previous image\r");
    terminal.since(mark, "Replayed.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));
    let bodies = server.finish().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(bodies.len(), 3);
    assert_eq!(output_for(&bodies[1], "call_73"), expected);
    assert_eq!(output_for(&bodies[2], "call_73"), expected);
    assert!(
        bodies
            .iter()
            .all(|body| !body.to_string().contains("waingMcp"))
    );
    assert_eq!(only_saved_mcp_result(&home), saved);
    let requests = sent(&home, "tools/call");
    assert_eq!(requests.len(), 1);
    assert_eq!(
        requests[0]["params"],
        json!({"name":"image","arguments":{}})
    );
}

#[test]
fn mcp_local_tool_images_respect_the_image_setting() {
    let (_dir, home) = image_home(image_result("before"));
    std::fs::write(
        home.join(".waing/agent/settings.json"),
        json!({"images":{"blockImages":true}}).to_string(),
    )
    .unwrap();
    let server = ImageProvider::start(
        vec![call_image(74), said("Blocked by settings.")],
        PROVIDER_BUDGET,
    );
    let mut terminal = Terminal::start(&home, server.port, SESSION);
    terminal.turn("fetch the image", "1\r", "Blocked by settings.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    assert_eq!(only_saved_mcp_result(&home)["content"][1]["data"], GIF);
    let bodies = server.finish().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        output_for(&bodies[1], "call_74"),
        "before\nImage reading is disabled.\nafter\n{\"ok\":true}"
    );
    assert!(bodies.iter().all(|body| !body.to_string().contains(GIF)));
}

#[test]
fn mcp_local_tool_images_keep_guarded_text_and_error_status() {
    let mut result = image_result(&"x".repeat(50 * 1024 + 1));
    result["isError"] = json!(true);
    let (_dir, home) = image_home(result);
    let server = ImageProvider::start(vec![call_image(75), said("Guarded.")], PROVIDER_BUDGET);
    let mut terminal = Terminal::start(&home, server.port, SESSION);
    terminal.turn("fetch the image", "1\r", "Guarded.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let saved = only_saved_mcp_result(&home);
    assert_eq!(saved["isError"], true);
    let marker = &saved["details"]["waingMcp"];
    let path = Path::new(marker["spillPath"].as_str().unwrap());
    let name = path.file_name().unwrap().to_str().unwrap();
    assert_eq!(
        *marker,
        json!({"operation":"call","server":"fake","isError":true,"hasStructuredContent":true,
            "spilled":true,"spillPath":path,"truncatedBy":"bytes"})
    );
    let preview = format!(
        "MCP output exceeded the inline bytes limit. Full output retained as {name}.\nPreview:\n{}…",
        "x".repeat(4096),
    );
    assert_eq!(
        saved["content"],
        json!([
            {"type":"text","text":preview},
            {"type":"image","mimeType":"image/gif","data":GIF},
        ])
    );
    let bodies = server.finish().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        output_for(&bodies[1], "call_75"),
        json!([
            {"type":"input_text","text":preview},
            {"type":"input_image","detail":"auto","image_url":format!("data:image/gif;base64,{GIF}")},
        ])
    );
    assert!(
        !path.exists(),
        "exiting the chat must release the MCP spill"
    );
}

#[test]
fn mcp_local_tool_images_screen_malformed_and_protected_data() {
    // The latter payload decodes to the synthetic environment value that
    // the configured server was permitted to read.
    let (_dir, home) = image_home(json!({"content":[
        {"type":"text","text":"before"},
        {"type":"image","mimeType":"image/gif","data":"!not-base64!"},
        {"type":"image","mimeType":"image/gif","data":"dmFsdWUtd2hv"},
        {"type":"text","text":"after value-who"},
    ]}));
    let server = ImageProvider::start(vec![call_image(76), said("Screened.")], PROVIDER_BUDGET);
    let mut terminal = Terminal::start(&home, server.port, SESSION);
    terminal.turn("fetch the images", "1\r", "Screened.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let saved = only_saved_mcp_result(&home);
    assert_eq!(
        saved["content"],
        json!([
            {"type":"text","text":"before"},
            {"type":"text","text":"[Tool image omitted: invalid image or size limit exceeded]"},
            {"type":"text","text":"[redacted]"},
            {"type":"text","text":"after [redacted]"},
        ])
    );
    let bodies = server.finish().unwrap_or_else(|error| panic!("{error}"));
    assert_eq!(
        output_for(&bodies[1], "call_76"),
        "before\n[Tool image omitted: invalid image or size limit exceeded]\n[redacted]\nafter [redacted]"
    );
}
