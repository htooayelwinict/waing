use super::*;

#[test]
fn mcp_error_details_are_redacted_before_they_are_saved() {
    let entry = servers()["mcpServers"]["fake"].clone();
    let (_dir, home) = home(Some(json!({"mcpServers": {(KEY): entry}})));
    let server = serve(vec![
        call(1, json!({"server":KEY,"operation":"prompts.get","prompt":"attachment"})),
        said("Refused."),
    ]);
    let mut terminal = Terminal::start(&home, server.port, &["--session", "chat.jsonl", "--tools", "mcp"]);
    terminal.turn("get it without a label", "1\r", "Refused.");
    terminal.press("/exit\r");
    assert_eq!(terminal.finish(), Some(0));

    let transcript = std::fs::read_to_string(home.join("chat.jsonl")).unwrap();
    let message = transcript
        .lines()
        .map(|row| serde_json::from_str::<Value>(row).unwrap())
        .map(|mut row| row["message"].take())
        .find(|message| message["role"] == "toolResult")
        .expect("the approved MCP call should save a result");
    assert_eq!(message["isError"], true);
    assert_eq!(
        message["details"],
        json!({"waingMcp": {"operation": "prompts.get", "server": "[redacted]", "isError": true}})
    );
}
