//! Exercise the CLI and private owner protocol in disposable profiles.
use std::{io::Write, path::Path, process::{Command, Output, Stdio}};
use serde_json::{Value, json};

fn command(home: &Path, args: &[&str], input: &str) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(args).env_clear().env("HOME", home).env("PATH", "/usr/bin:/bin")
        .current_dir(home).stdin(Stdio::piped()).stdout(Stdio::piped())
        .stderr(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    child.wait_with_output().unwrap()
}

fn create(home: &Path, name: &str) -> Value {
    let out = command(home, &["bots","--action","bots.create","--json"], &json!({"name":name}).to_string());
    assert!(out.status.success(), "{out:?}");
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn named_home_reopens_without_sending_and_refuses_stale_targets() {
    let dir = tempfile::Builder::new().prefix("waing-").tempdir_in("/tmp").unwrap();
    let home = dir.path().canonicalize().unwrap();
    let atlas = create(&home, "Atlas");
    let out = command(&home, &["bots","chat","Atlas"], "/exit\n");
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stdout).contains("Home · Atlas"));
    let out = command(&home, &["bots","chat","Atlas"], "unapproved\n");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("approval"));
    let update = json!({"botId":atlas["bot"]["id"],"updates":{"paused":true}});
    assert!(command(&home, &["bots","--action","bots.update","--json"], &update.to_string()).status.success());
    for name in ["Atlas", "Unknown"] {
        assert!(!command(&home, &["bots","chat",name], "/exit\n").status.success());
    }
}

#[test]
fn malformed_approval_never_falls_through_to_a_coding_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let out = command(dir.path(), &["bots", "chat", "Atlas", "--approve"], "send\n");
    assert_eq!(out.status.code(), Some(2));
    assert!(!dir.path().join(".waing").exists());
}
