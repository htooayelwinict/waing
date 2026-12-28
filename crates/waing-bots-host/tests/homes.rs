#![cfg(any(target_os = "macos", target_os = "linux"))]

use std::os::unix::fs::DirBuilderExt;
use std::process::{Command, Stdio};
use std::{fs, thread, time::Duration};

fn private_profile(dir: &tempfile::TempDir) -> std::path::PathBuf {
    let root = dir.path().join("agent");
    fs::DirBuilder::new().mode(0o700).create(&root).unwrap();
    root
}

#[test]
fn one_supervised_writer() {
    let dir = tempfile::tempdir().unwrap();
    let root = private_profile(&dir);
    let mut run = Command::new(env!("CARGO_BIN_EXE_waing-bots-host"));
    run.arg("serve")
        .arg(&root)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut first = run.spawn().unwrap();
    let database = root.join("bots/bots.sqlite3");
    for _ in 0..200 {
        if database.exists() || first.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let ready = database.is_file();
    let mut second = run.spawn().unwrap();
    for _ in 0..200 {
        if second.try_wait().unwrap().is_some() {
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let refused = second.try_wait().unwrap().is_some();
    let _ = second.kill();
    let result = second.wait_with_output().unwrap();
    let alive = first.try_wait().unwrap().is_none();
    let _ = first.kill();
    first.wait().unwrap();
    assert!(ready && alive, "expected one live writer with a database");
    assert!(refused && !result.status.success());
    assert_eq!(result.stderr, b"host_running\n");
}

#[test]
fn embedded_deep_root_does_not_change_process_directory() {
    use waing_bots_wire::{Actor, Command, read_frame};
    let dir = tempfile::tempdir().unwrap();
    let root = dir
        .path()
        .join("deep".repeat(45))
        .join("deep".repeat(45))
        .join("deep".repeat(45));
    let before = std::env::current_dir().unwrap();
    let host = waing_bots_host::open(&root).unwrap();
    let data=br#"{"action":"bots.create","target":"local","expected_revision":0,"major":1,"operation_id":"deep","name":"Atlas"}"#;
    let frame = [&(data.len() as u32).to_be_bytes()[..], data].concat();
    let request = read_frame(&mut &frame[..]).unwrap();
    let actor = Actor {
        bot: "local".into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    };
    host.apply(Command { actor, request }).unwrap();
    assert_eq!(before, std::env::current_dir().unwrap());
    assert_eq!(root.join("bots/homes").read_dir().unwrap().count(), 1);
    drop(host);
    let reopened = waing_bots_host::open(&root).unwrap();
    assert_eq!(before, std::env::current_dir().unwrap());
    drop(reopened);
}

#[test]
fn replacing_lock_inode_does_not_create_a_second_writer() {
    let dir = tempfile::tempdir().unwrap();
    let root = private_profile(&dir);
    let root = root.as_path();
    let first = waing_bots_host::open(root).unwrap();
    let path = root.join("bots/host.lock");
    fs::remove_file(&path).unwrap();
    for _ in 0..2 {
        assert!(matches!(waing_bots_host::open(root),Err(e) if e.code=="host_running"));
        if !path.exists() {
            use std::os::unix::fs::OpenOptionsExt;
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)
                .unwrap();
        }
    }
    drop(first);
    assert!(waing_bots_host::open(root).is_ok());
}
