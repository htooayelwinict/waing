//! These commands only observe a disposable profile. They must never start a
//! chat, upgrade a live profile, or replace files on any filesystem.
#![cfg(all(unix, feature = "standard"))]
use serde_json::Value;
use std::{fs, path::Path, process::Command};
use waing_host::contracts::upgrade;

fn cli(home: &Path, args: &[&str], code: i32) -> Value {
    let out = Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .current_dir(home)
        .output().unwrap();
    assert_eq!(out.status.code(), Some(code), "{args:?}");
    assert!(out.stderr.is_empty());
    assert!(!String::from_utf8_lossy(&out.stdout).contains("private-setting"));
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn prefixed_profile_commands_do_not_start_a_chat_or_send_a_prompt() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let agent = home.join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    assert_eq!(cli(home, &["--offline", "upgrade", "inspect"], 0)["state"], "original");
    assert_eq!(cli(home, &["--offline", "upgrade", "admit"], 1)["error"], "not_upgraded");
    assert_eq!(cli(home, &["--offline", "rollback", "--keep"], 1)["error"], "rollback_held");
    assert_eq!(cli(home, &["--offline", "--mode", "print", "upgrade", "inspect"], 2)["error"],
        "invalid_request");
    assert_eq!(cli(home, &["--tools", "echo", "--offline", "rollback"], 2)["error"],
        "invalid_request");
    assert_eq!(fs::read_dir(agent).unwrap().count(), 0);
}

#[test]
fn inspection_and_admission_on_an_original_profile_are_read_only() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let agent = home.join(".waing/agent");
    assert_eq!(cli(home, &["upgrade", "inspect"], 1)["error"], "profile_missing");
    assert!(!agent.exists());
    fs::create_dir_all(&agent).unwrap();
    let settings = br#"{"theme":"private-setting"}"#;
    fs::write(agent.join("settings.json"), settings).unwrap();
    assert_eq!(cli(home, &["upgrade", "inspect"], 0)["state"], "original");
    assert_eq!(cli(home, &["upgrade", "admit"], 1)["error"], "not_upgraded");
    assert_eq!(cli(home, &["rollback"], 1)["error"], "not_upgraded");
    assert_eq!(cli(home, &["upgrade", "--force"], 2)["error"], "invalid_request");
    assert_eq!(cli(home, &["rollback", "--restore", "--yes"], 2)["error"], "invalid_request");
    assert_eq!(fs::read_dir(&agent).unwrap().count(), 1);
    assert_eq!(fs::read(agent.join("settings.json")).unwrap(), settings.as_slice());
}

#[test]
fn admission_probe_and_preview_do_not_authorize_keep_or_restore() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let agent = home.join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    fs::write(agent.join("settings.json"), "{}").unwrap();
    upgrade::upgrade(&agent).unwrap();
    let marker = agent.join(".native-upgrade/state.json");
    let before = fs::read(&marker).unwrap();
    let settings = br#"{"theme":"private-setting"}"#;
    fs::write(agent.join("settings.json"), settings).unwrap();
    assert_eq!(cli(home, &["upgrade", "admit"], 0)["probe"], "available");
    let plan = cli(home, &["rollback"], 0);
    assert_eq!(plan["preview"], true);
    assert_eq!(plan["restore"]["droppedFiles"], 1);
    assert_eq!(plan["applyEnabled"], false);
    for arg in ["--keep", "--restore"] {
        let refusal = cli(home, &["rollback", arg], 1);
        assert_eq!(refusal["error"], "rollback_held");
        if arg == "--restore" {
            assert!(refusal["holds"].as_array().unwrap().iter().any(|id| id == "K11-4"));
        }
    }
    assert_eq!(fs::read(marker).unwrap(), before);
    assert_eq!(fs::read(agent.join("settings.json")).unwrap(), settings.as_slice());
}
