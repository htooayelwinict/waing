//! Paired with oracle.py. The fake executable has no access to a tmux server.
use super::*;
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::Arc,
};

#[test]
fn python_tmux_action_text_and_details() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let digest = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let prefix = format!("waing-{}-", &digest[..12]);
    fs::create_dir(root.join("a b")).unwrap();
    symlink(root.join("a b"), root.join("link")).unwrap();
    let program = root.join("tmux");
    fs::write(
        &program,
        r#"#!/bin/sh
cd "$(dirname "$0")" || exit 2
echo "$1" >> calls
case "$1" in
  new-session) echo '$1 %2' ;;
  has-session) test ! -f absent ;;
  list-sessions) cat names ;;
  capture-pane) cat pane ;;
  set-option|respawn-pane|send-keys|kill-session) exit 0 ;;
  *) exit 2 ;;
esac
"#,
    )
    .unwrap();
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let client = Tmux::new(&program, None).unwrap();
    let tool = Sessions(WorkspaceTool::new(&root, None, Some(client)).unwrap());
    let child: crate::compose::Child = Arc::new(|_, _, _, _, _, _| Err(String::new()));
    let held = crate::compose::Secrets::default();
    let chat = Chat {
        id: "test",
        file: None,
        cwd: &root,
        secret: None,
        child: &child,
        bound: &Default::default(),
        held: [&held, &held],
    };
    let run = AtomicBool::new(false);
    let pairs: Vec<Value> = serde_json::from_str(
        &include_str!("oracle.json")
            .replace("@ROOT@", root.to_str().unwrap())
            .replace("@PREFIX@", &prefix)
            .replace("@PARTIAL@", &"雪".repeat(51200 / 3)),
    )
    .unwrap();
    let mut mismatches = vec![];
    let handoff = format!("waing-handoff-{}", "a".repeat(24));
    for pair in &pairs {
        let case = pair["case"].as_str().unwrap();
        let names = match case {
            "mixed" => format!("{prefix}dev\nother\n{handoff}\n{prefix}two\n"),
            "handoff" => format!("{handoff}\nwaing-handoff-{}b\n", "a".repeat(23)),
            "foreign" | "absent" => "dev\n".into(),
            _ => String::new(),
        };
        let pane = match case {
            "plain" => "hello\n".into(),
            "lines" => "one\n雪\nlast\n".into(),
            "bytes" => format!("{}\nend\n", "a".repeat(110000)),
            "partial" => "雪".repeat(40000),
            _ => String::new(),
        };
        fs::write(root.join("names"), names).unwrap();
        fs::write(root.join("pane"), pane).unwrap();
        fs::write(root.join("calls"), "").unwrap();
        if matches!(case, "absent" | "foreign") {
            fs::write(root.join("absent"), "").unwrap();
        } else if root.join("absent").exists() {
            fs::remove_file(root.join("absent")).unwrap();
        }
        let call = json!({"name":"tmux","arguments":pair["args"]});
        let result = tool.execute(&chat, &call, &run);
        if case == "lines" {
            let ToolResult::Detailed {
                text,
                details,
                terminate: false,
            } = crate::launch::without_key(result.clone(), "last")
            else {
                panic!("capture lost details during redaction")
            };
            assert_eq!(text, "雪\n[redacted]");
            // "last" also occurs in the field name lastLinePartial. A
            // sensitive field name withholds the object instead of renaming it.
            assert_eq!(details, "[redacted]");
            let ToolResult::Detailed {
                text,
                details,
                terminate: false,
            } = crate::launch::without_key(result.clone(), "雪")
            else {
                panic!("capture lost details during value redaction")
            };
            assert_eq!(text, "[redacted]\nlast");
            assert_eq!(details["truncation"]["content"], text);
        }
        let (text, details) = match result {
            ToolResult::Detailed {
                text,
                details,
                terminate: false,
            } => (text, details),
            ToolResult::Success {
                text,
                terminate: false,
            } => (text, Value::Null),
            ToolResult::Error(e) => panic!("{case}: {e}"),
            _ => panic!("{case}: unexpected tool result"),
        };
        assert!(text == pair["text"], "{case}: text changed");
        if details != pair["details"] {
            mismatches.push(case);
        }
        let calls = fs::read_to_string(root.join("calls")).unwrap();
        let expected = match case {
            "start" => "new-session\nset-option\nrespawn-pane\n",
            "stop" => "has-session\nkill-session\n",
            "send" => "has-session\nsend-keys\nsend-keys\n",
            "literal" => "has-session\nsend-keys\n",
            "absent" => "has-session\n",
            "foreign" => "has-session\nlist-sessions\n",
            "mixed" | "empty" | "handoff" => "list-sessions\n",
            _ => "has-session\ncapture-pane\n",
        };
        assert_eq!(calls, expected, "{case}");
    }
    fs::write(root.join("calls"), "").unwrap();
    let foreign = json!({"arguments":{"action":"stop","name":"waing-000000000000-dev"}});
    assert!(matches!(
        tool.execute(&chat, &foreign, &run),
        ToolResult::Error(_)
    ));
    assert!(matches!(
        tool.execute(
            &chat,
            &json!({"arguments":{"action":"list"}}),
            &AtomicBool::new(true)
        ),
        ToolResult::Error(_)
    ));
    assert_eq!(fs::read(root.join("calls")).unwrap(), b"");
    assert_eq!(pairs.len(), 14);
    assert!(mismatches.is_empty(), "details mismatch: {mismatches:?}");
}

#[test]
fn tmux_details_respect_the_encoded_carrier_budget() {
    use waing_host::r#loop::bound_tool_details;
    // A maximally escaped 50 KiB pane fits even with the truncation fields.
    let mut pairs: Vec<Value> = serde_json::from_str(include_str!("oracle.json")).unwrap();
    let mut capture = pairs.iter_mut().find(|p| p["case"] == "bytes").unwrap()["details"].take();
    capture["truncation"]["content"] = json!("\u{1}".repeat(51200));
    bound_tool_details(&mut capture);
    assert_eq!(
        capture["truncation"]["content"].as_str().unwrap().len(),
        51200
    );
    // A 1 MiB list can exceed the frame after adding JSON delimiters.
    // The carrier preserves the text and omits oversized metadata.
    let name = format!("waing-0123456789ab-{}", "a".repeat(48));
    let sessions = vec![name.as_str(); (1 << 20) / (name.len() + 1)];
    let mut list = json!({"action":"list","sessions":sessions});
    bound_tool_details(&mut list);
    assert_eq!(list, Value::Null);
}
