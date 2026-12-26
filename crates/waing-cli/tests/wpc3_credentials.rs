#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Only generated values in a disposable profile. No authorized bot or room,
//! so even the configuration for the official origin cannot start a poll.
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    process::Command,
};
use waing_host::credentials::Store;

#[test]
fn a_private_telegram_binding_resolves_its_store_keys_without_printing_them() {
    let temp = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = temp.path().join(".waing/agent");
    fs::create_dir_all(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let store = Store::new(&root);
    let token = "4242:only-a-loopback-fixture-000000000000000";
    let model = "synthetic-provider-fixture";
    store.set_key("telegram", token).unwrap();
    store.set_key("openai", model).unwrap();
    let cfg = json!({"from_store":true,"telegram":{},"model":{"name":"gpt-5.4"},"people":{},
        "room":"unused","host":"local","bot":"absent","device":"local"});
    let path = root.join("telegram.json");
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(&path)
        .unwrap();
    file.write_all(&serde_json::to_vec(&cfg).unwrap()).unwrap();
    drop(file);
    let out = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", temp.path())
        .args(["bots", "--action", "list", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success());
    for output in [out.stdout, out.stderr] {
        let text = String::from_utf8_lossy(&output);
        assert!(!text.contains(token) && !text.contains(model));
    }
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(saved["telegram"]["token"] == token);
    assert!(saved["model"]["api_key"] == model);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
