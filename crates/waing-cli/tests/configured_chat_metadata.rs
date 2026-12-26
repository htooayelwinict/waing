//! Configured registry metadata on the SDK's Chat Completions wire request.
use serde_json::json;
use std::{
    fs::{self, DirBuilder},
    os::unix::fs::DirBuilderExt,
    path::Path,
    process::{Command, Output, Stdio},
    time::Duration,
};

#[path = "mcp/tool_images/provider.rs"]
mod provider;
use provider::ImageProvider;

const PRIMARY: &str = "gpt-oss-120b";
const SIBLING: &str = "qwen-3.8-27b";
const REPLY: &str = "metadata matched";

fn ask(home: &Path, model_id: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", home)
        .env("TMPDIR", home)
        .env("PATH", "")
        .current_dir(home)
        .stdin(Stdio::null())
        .args([
            "--provider",
            "cerebras",
            "--model",
            &format!("cerebras/{model_id}"),
            "--no-tools",
            "--no-session",
            "--approve",
            "hello",
        ])
        .output()
        .expect("run configured Chat Completions turn")
}

#[test]
fn configured_chat_metadata_reaches_sdk_request() {
    let reply = json!({"choices": [{"delta": {"content": REPLY}, "finish_reason": "stop"}]});
    let server = ImageProvider::start(
        vec![vec![reply.clone()], vec![reply]],
        Duration::from_secs(20),
    );
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&agent)
        .unwrap();
    fs::write(
        agent.join("models.json"),
        json!({"providers": {"cerebras": {
            "baseUrl": format!("http://127.0.0.1:{}/v1", server.port),
            "apiKey": "metadata-fixture-placeholder",
            "models": [{"id": PRIMARY}, {"id": SIBLING}],
            "compat": {"supportsStore": true, "supportsUsageInStreaming": false},
            "modelOverrides": {(PRIMARY): {
                "compat": {"supportsUsageInStreaming": true}
            }}
        }}})
        .to_string(),
    )
    .unwrap();

    // Run the rejection with the server still listening. A stray request
    // would consume one of the two replies reserved for the listed models.
    let unknown = ask(home.path(), "fixture-unknown");
    assert!(!unknown.status.success());
    assert!(
        String::from_utf8_lossy(&unknown.stderr)
            .contains("Invalid or unsupported configured model route.")
    );
    for model_id in [PRIMARY, SIBLING] {
        let output = ask(home.path(), model_id);
        assert!(
            output.status.success(),
            "configured turn failed for {model_id} ({})",
            output.status
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(REPLY));
    }

    let requests = server
        .finish()
        .expect("capture both SDK Chat Completions requests");
    let [primary, sibling] = requests.as_slice() else {
        panic!(
            "expected exactly two configured SDK requests, got {}",
            requests.len()
        );
    };
    for (body, model_id) in [(primary, PRIMARY), (sibling, SIBLING)] {
        assert_eq!(body["model"], model_id);
        assert_eq!(body["stream"], true);
        assert!(
            body.get("store").is_none(),
            "catalog supportsStore=false must survive provider config for {model_id}"
        );
    }
    assert_eq!(primary["stream_options"], json!({"include_usage": true}));
    assert!(sibling.get("stream_options").is_none());
}
