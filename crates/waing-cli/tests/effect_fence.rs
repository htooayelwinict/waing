//! The real shell has changed the workspace, but its result has not returned
//! to the owner. A disconnected client alone would let the last turn finish.
#![cfg(unix)]

use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use std::{
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    os::fd::AsRawFd,
    path::Path,
    process::{Command, Stdio},
};

fn cli(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_waing"));
    cmd.env_clear()
        .env("HOME", root.join("home"))
        .env("PATH", "/usr/bin:/bin")
        .current_dir(root.join("work"))
        .args([
            "--offline",
            "--approve",
            "--tools",
            "bash",
            "--session",
            "chat.jsonl",
        ]);
    cmd
}

fn rows(work: &Path) -> Vec<Value> {
    fs::read_to_string(work.join("chat.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

// Observe the checkpoint without opening an SDK session, which would itself
// recover a running operation. Only a normal CLI reopen may do that here.
fn attempt(work: &Path, id: &str) -> Value {
    let journals: Vec<_> = fs::read_dir(work)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.join("sdk.sqlite3").is_file())
        .collect();
    assert_eq!(journals.len(), 1);
    let db = Connection::open_with_flags(
        journals[0].join("sdk.sqlite3"),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let payload: Vec<u8> = db
        .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
        .unwrap();
    let saved: Value = serde_json::from_slice(&payload).unwrap();
    let op = &saved["sessions"][0][1]["operations"][id];
    assert_eq!(op["receipt"]["operation"], id);
    op.clone()
}

fn channel(path: &Path) -> File {
    assert!(Command::new("mkfifo").arg(path).status().unwrap().success());
    OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap()
}

#[test]
fn disconnect_after_shell_effect_before_result_fences_the_operation_across_reopens() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let work = root.join("work");
    fs::create_dir(root.join("home")).unwrap();
    fs::create_dir(&work).unwrap();
    let mut ready = channel(&work.join("ready"));
    let mut gate = channel(&work.join("gate"));
    let effects = || fs::read(work.join("effects")).unwrap();
    let command = "echo effect >> effects && echo R > ready && { read -t 20 answer < gate; echo done > returned; }";
    let text = format!("/tool bash {}", json!({"command": command}));
    let request = json!({"id":"cut","method":"prompt","params":{"text":text}});
    let mut owner = cli(&root)
        .args(["--mode", "rpc"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(owner.stdin.as_mut().unwrap(), "{request}").unwrap();
    let mut fd = libc::pollfd {
        fd: ready.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: ready owns the descriptor and fd is one writable pollfd.
    let notified = unsafe { libc::poll(&mut fd, 1, 10_000) };
    let mut byte = [0];
    let dispatched = notified == 1
        && fd.revents & libc::POLLIN != 0
        && ready.read_exact(&mut byte).is_ok()
        && byte == *b"R";
    let before = fs::read(work.join("effects"));
    drop(owner.stdin.take());
    drop(owner.stdout.take());
    owner.kill().unwrap();
    let status = owner.wait().unwrap();
    let returned = work.join("returned").exists();
    gate.write_all(b"release\n").unwrap();
    assert!(dispatched && !returned && !status.success());
    assert_eq!(before.unwrap(), b"effect\n");

    let saved = rows(&work);
    let messages: Vec<_> = saved.iter().filter(|r| r["type"] == "message").collect();
    assert_eq!(messages.len(), 2);
    let id = messages[0]["nativeOperation"].as_str().unwrap();
    assert_eq!(messages[0]["message"]["role"], "user");
    assert_eq!(messages[1]["nativeOperation"], id);
    assert_eq!(messages[1]["message"]["role"], "assistant");
    let running = attempt(&work, id);
    assert_eq!(running["state"], "Running");

    for prompt in ["first reopen", "second reopen"] {
        let out = cli(&root).arg(prompt).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8(out.stdout).unwrap().trim(), prompt);
        let warning = String::from_utf8(out.stderr).unwrap();
        assert_eq!(
            warning
                .matches("was interrupted and was not run again")
                .count(),
            1
        );
        assert!(warning.contains("--resolve-interrupted"));
        let current = rows(&work);
        assert!(current.starts_with(&saved));
        let markers: Vec<_> = current
            .iter()
            .filter(|r| r["customType"] == "native_interrupted_turn")
            .collect();
        assert_eq!(markers.len(), 1);
        assert_eq!(
            markers[0]["data"],
            json!({"operation":id,"reason":"interrupted"})
        );
        assert_eq!(
            current
                .iter()
                .filter(|r| r["nativeOperation"] == id && r["type"] == "message")
                .count(),
            2
        );
        let op = attempt(&work, id);
        assert_eq!(op["state"], "Uncertain");
        assert_eq!(op["digest"], running["digest"]);
        assert_eq!(effects(), b"effect\n");
    }
}
