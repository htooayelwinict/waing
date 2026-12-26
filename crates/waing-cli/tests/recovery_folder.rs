//! WP-R1, slice A: a recovery folder is the app's own only when the app
//! recorded that inside it. Anything else beside a chat is named and left
//! exactly as it was. Driven through the installed command in a disposable home.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::{DirBuilderExt, PermissionsExt},
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

const CHAT: [&str; 9] = [
    "--provider",
    "groq-loopback",
    "--model",
    "llama-3.1-8b-instant",
    "--approve",
    "--tools",
    "read",
    "--session",
    "chat.jsonl",
];

/// Answer each request with one text reply.
fn serve(replies: &[&str]) -> (u16, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let replies: Vec<String> = replies.iter().map(|r| r.to_string()).collect();
    let job = std::thread::spawn(move || {
        for text in replies {
            let (mut socket, _) = listener.accept().unwrap();
            let mut head = vec![];
            while !head.ends_with(b"\r\n\r\n") {
                let mut byte = [0];
                socket.read_exact(&mut byte).unwrap();
                head.push(byte[0]);
            }
            let head = String::from_utf8(head).unwrap().to_lowercase();
            let length = head
                .lines()
                .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                .unwrap();
            let mut body = vec![0; length];
            socket.read_exact(&mut body).unwrap();
            let frame = json!({"choices":[{"delta":{"content":text},"finish_reason":"stop"}]});
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {frame}\n\n"
            )
            .unwrap();
        }
    });
    (port, job)
}
fn run(home: &Path, port: u16, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(args)
        .env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null())
        .output()
        .unwrap()
}
/// One finished turn in `chat.jsonl`.
fn chat(home: &Path, prompt: &str) -> Output {
    let (port, job) = serve(&["ok"]);
    let mut args = CHAT.to_vec();
    args.push(prompt);
    let out = run(home, port, &args);
    // An app that failed before it asked leaves the server waiting for ever.
    if out.status.success() {
        job.join().unwrap();
    }
    out
}
fn saved(home: &Path) -> Vec<Value> {
    fs::read_to_string(home.join("chat.jsonl"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}
/// The saved rows of one custom kind.
fn kind(home: &Path, kind: &str) -> Vec<Value> {
    let rows = saved(home).into_iter();
    rows.filter(|r| r["customType"] == kind).collect()
}
/// A name in the exact form the app generates for this chat's recovery folder.
fn recovery_name(home: &Path, token: &str) -> PathBuf {
    let id = saved(home)[0]["id"].as_str().unwrap().to_owned();
    let owner = waing_host::policy::fingerprint(&json!(id));
    home.join(format!("chat.jsonl.native-{}-{token}", &owner[..12]))
}
/// Every path below `root` with its mode and, for a file, its bytes. Nothing
/// for a path that is not there.
fn tree(root: &Path) -> Vec<(PathBuf, u32, Option<Vec<u8>>)> {
    let mut found = vec![];
    let Ok(meta) = fs::symlink_metadata(root) else {
        return found;
    };
    found.push((
        root.to_owned(),
        meta.permissions().mode(),
        meta.is_file().then(|| fs::read(root).unwrap()),
    ));
    if meta.is_dir() {
        let mut names: Vec<_> = fs::read_dir(root)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        names.sort();
        for path in names {
            found.extend(tree(&path));
        }
    }
    found
}
fn names(home: &Path) -> Vec<String> {
    let mut names: Vec<_> = fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}
fn folders(home: &Path) -> Vec<PathBuf> {
    names(home)
        .into_iter()
        .filter(|n| n.contains(".native-"))
        .map(|n| home.join(n))
        .collect()
}
/// How many lines of the notices name this path.
fn named(out: &Output, path: &Path) -> usize {
    let name = path.file_name().unwrap().to_string_lossy().into_owned();
    String::from_utf8_lossy(&out.stderr)
        .lines()
        .filter(|l| l.contains(&name))
        .count()
}
/// Start a turn and kill the app while the provider holds its request. The
/// app's own recovery folder is left behind.
fn die_mid_turn(home: &Path, prompt: &str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(CHAT)
        .arg(prompt)
        .env_clear()
        .env("HOME", home)
        .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
        .current_dir(home)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let (mut socket, _) = listener.accept().unwrap();
    let (mut seen, mut part) = (vec![], [0; 4096]);
    while !String::from_utf8_lossy(&seen).contains("\"stream\":true") {
        let n = socket.read(&mut part).unwrap();
        assert!(n > 0);
        seen.extend_from_slice(&part[..n]);
    }
    child.kill().unwrap();
    child.wait().unwrap();
}

/// J1 and A35. Another program's SQLite files at a generated recovery name
/// are never opened, changed or deleted, whatever is inside them.
#[test]
fn a_foreign_database_at_a_recovery_name_is_never_opened_or_deleted() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    assert!(chat(home, "first").status.success());
    let private = |path: &Path| fs::DirBuilder::new().mode(0o700).create(path).unwrap();

    // A database with unsaved work in its write-ahead log.
    let wal = recovery_name(home, "000102030405060708090a0b0c0d0e0f");
    private(&wal);
    let scratch = tempfile::tempdir().unwrap();
    let source = scratch.path().join("x.sqlite3");
    let conn = rusqlite::Connection::open(&source).unwrap();
    let mode: String = conn
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    conn.execute_batch(
        "PRAGMA wal_autocheckpoint=0; CREATE TABLE notes(body TEXT); INSERT INTO notes VALUES('mine');",
    )
    .unwrap();
    // Copied while open, so the log still holds the only copy of the row.
    for suffix in ["", "-wal", "-shm"] {
        let mut from = source.clone().into_os_string();
        from.push(suffix);
        fs::copy(from, wal.join(format!("sdk.sqlite3{suffix}"))).unwrap();
    }
    drop(conn);
    assert!(fs::metadata(wal.join("sdk.sqlite3-wal")).unwrap().len() > 0);

    // A database that holds settings in its header and no table at all.
    let bare = recovery_name(home, "101112131415161718191a1b1c1d1e1f");
    private(&bare);
    let conn = rusqlite::Connection::open(bare.join("sdk.sqlite3")).unwrap();
    conn.execute_batch("PRAGMA application_id=7; PRAGMA user_version=3;")
        .unwrap();
    drop(conn);
    assert!(fs::metadata(bare.join("sdk.sqlite3")).unwrap().len() > 0);

    let before = (tree(&wal), tree(&bare));
    let check = |step: &str, out: &Output| {
        assert!(out.status.success(), "{step}: {out:?}");
        assert_eq!((tree(&wal), tree(&bare)), before, "{step} changed a file");
        for path in [&wal, &bare] {
            assert_eq!(named(out, path), 1, "{step}: {out:?}");
        }
    };
    check("start", &chat(home, "second"));
    check("resume", &chat(home, "third"));
    check("export", &run(home, 9, &["--export", "chat.jsonl"]));
    // The chat itself went on working beside them.
    let texts = fs::read_to_string(home.join("chat.jsonl")).unwrap();
    for prompt in ["first", "second", "third"] {
        assert!(texts.contains(prompt), "{prompt} is missing");
    }
    assert_eq!(folders(home), [wal, bare]);
}

/// A38. Something else in the app's own folder, such as a file a desktop
/// leaves behind, does not keep its turns out of the chat.
#[test]
fn an_extra_file_in_the_apps_own_folder_does_not_block_recovery() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    die_mid_turn(home, "cut off");
    let left = folders(home);
    assert_eq!(left.len(), 1, "{:?}", names(home));
    fs::write(left[0].join(".DS_Store"), b"desktop").unwrap();

    let out = chat(home, "next");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(kind(home, "native_interrupted_turn").len(), 1, "{out:?}");
    // The turn may have had an effect, so its folder waits for the person.
    // Then everything in it goes with it.
    assert_eq!(folders(home), left);
    let out = run(home, 9, &["--resolve-interrupted", "chat.jsonl"]);
    assert!(out.status.success(), "{out:?}");
    assert!(folders(home).is_empty(), "{:?}", names(home));
}

/// R2-A. A turn that was cut off after it was sent may have had an effect.
/// Its record stays, and every opening of that chat names it and the command
/// that resolves it, until the person runs that command. The chat goes on
/// working meanwhile, and other chats are not told about it.
#[test]
fn an_interrupted_turn_is_kept_until_the_person_resolves_it() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    die_mid_turn(home, "cut off");
    let left = folders(home);
    assert_eq!(left.len(), 1, "{:?}", names(home));
    for prompt in ["second", "third"] {
        let out = chat(home, prompt);
        assert!(out.status.success(), "{prompt}: {out:?}");
        assert_eq!(named(&out, &left[0]), 1, "{prompt}: {out:?}");
        let notices = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(
            notices.contains("waing --resolve-interrupted") && notices.contains("chat.jsonl"),
            "{prompt}: {notices}"
        );
        assert_eq!(folders(home), left, "{prompt}");
    }
    let text = fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert!(text.contains("second") && text.contains("third"), "{text}");
    assert_eq!(kind(home, "native_interrupted_turn").len(), 1);

    // Another chat in the same folder has nothing to do with it.
    let (port, job) = serve(&["ok"]);
    let mut other = CHAT.to_vec();
    other[8] = "other.jsonl";
    other.push("hello");
    let out = run(home, port, &other);
    job.join().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(named(&out, &left[0]), 0, "{out:?}");

    // The note is every word after the chat, quoted or not (R1A-18).
    let resolve = ["--resolve-interrupted", "chat.jsonl", "checked", "by", "hand"];
    let out = run(home, 9, &resolve);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "Resolved 1 interrupted turn.\n"
    );
    assert!(folders(home).is_empty(), "{:?}", names(home));
    let said = kind(home, "native_interrupted_turn_resolved");
    assert_eq!(said.len(), 1, "{said:?}");
    assert_eq!(said[0]["data"]["note"], "checked by hand");

    // With nothing waiting the command is refused and changes nothing.
    let before = tree(home);
    let out = run(home, 9, &resolve);
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("No interrupted turn"),
        "{out:?}"
    );
    assert_eq!(tree(home), before);
    let out = chat(home, "fourth");
    assert!(out.status.success(), "{out:?}");
    assert!(
        !String::from_utf8_lossy(&out.stderr).contains("interrupted"),
        "{out:?}"
    );
}

/// R1A-13. While another opening of the chat holds the turn's folder, the
/// command cannot resolve the turn. It says that the record is kept and to
/// run the command again, never that nothing is waiting.
#[test]
fn resolving_while_the_folder_is_in_use_says_to_run_the_command_again() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    die_mid_turn(home, "cut off");
    assert!(chat(home, "next").status.success());
    let left = folders(home);
    assert_eq!(left.len(), 1, "{:?}", names(home));
    let owner = fs::File::open(left[0].join("owner.json")).unwrap();
    owner.lock().unwrap();
    let resolve = ["--resolve-interrupted", "chat.jsonl"];
    let out = run(home, 9, &resolve);
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(!said.contains("No interrupted turn"), "{said}");
    assert!(said.contains("Run the command again"), "{said}");
    assert_eq!(folders(home), left);
    assert!(kind(home, "native_interrupted_turn_resolved").is_empty());
    drop(owner);
    let out = run(home, 9, &resolve);
    assert!(out.status.success(), "{out:?}");
    assert!(folders(home).is_empty(), "{:?}", names(home));
}

/// R1A-18. An export and a resolution are two commands. Given together they
/// are refused, and neither is done.
#[test]
fn export_and_resolve_together_are_refused() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    die_mid_turn(home, "cut off");
    let before = tree(home);
    let both = ["--export", "chat.jsonl", "--resolve-interrupted", "chat.jsonl"];
    let out = run(home, 9, &both);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    let said = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(said.contains("--export") && said.contains("--resolve-interrupted"), "{said}");
    assert_eq!(tree(home), before);
}

/// A32. A copy that an interrupted save left beside the chat is not the
/// app's to delete by its name. It is named and left alone.
#[test]
fn staged_copies_beside_a_chat_are_named_and_untouched() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    assert!(chat(home, "first").status.success());
    let old = home.join("chat.jsonl.staged-abcdef");
    let new = home.join("chat.jsonl.staged-202122232425262728292a2b2c2d2e2f");
    for path in [&old, &new] {
        fs::write(path, b"someone's copy\n").unwrap();
    }
    let out = chat(home, "second");
    assert!(out.status.success(), "{out:?}");
    for path in [&old, &new] {
        assert_eq!(
            fs::read(path).ok().as_deref(),
            Some(&b"someone's copy\n"[..]),
            "{path:?}"
        );
        assert_eq!(named(&out, path), 1, "{out:?}");
    }
}

/// K2 and K3. Exporting a chat that has no recovery folder reads it and
/// does nothing else: no notice, no lock file, no folder.
#[test]
fn export_of_a_chat_with_nothing_to_recover_writes_only_the_export() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    assert!(chat(home, "first").status.success());
    // A lock file is created by any writer. An export is a reader.
    fs::remove_file(home.join("chat.jsonl.lock")).unwrap();
    let before = names(home);
    let out = run(home, 9, &["--export", "chat.jsonl"]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{out:?}");
    let mut expected = before.clone();
    expected.push("chat.html".into());
    expected.sort();
    assert_eq!(names(home), expected);

    // The same from a folder that cannot be written.
    fs::remove_file(home.join("chat.html")).unwrap();
    let dest = tempfile::tempdir().unwrap();
    let html = dest.path().join("chat.html");
    fs::set_permissions(home, fs::Permissions::from_mode(0o500)).unwrap();
    let out = run(home, 9, &["--export", "chat.jsonl", html.to_str().unwrap()]);
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stderr), "", "{out:?}");
    assert!(html.exists());
    assert_eq!(names(home), before);
}

/// K4 and the upgrade case. A recovery folder with no owner record, as every
/// build before this one wrote, is not this build's to open: it is named with
/// advice, left exactly as it was, and the chat opens.
#[test]
fn a_folder_without_an_owner_record_is_named_and_kept() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    die_mid_turn(home, "cut off");
    let left = folders(home);
    assert_eq!(left.len(), 1, "{:?}", names(home));
    // What an earlier build left: the same folder without the record.
    fs::remove_file(left[0].join("owner.json")).unwrap();
    let before = tree(&left[0]);

    for round in 0..2 {
        let out = chat(home, "next");
        assert!(out.status.success(), "{round}: {out:?}");
        assert_eq!(tree(&left[0]), before, "{round}");
        assert_eq!(named(&out, &left[0]), 1, "{round}: {out:?}");
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("earlier"),
            "{round}: {out:?}"
        );
    }
    let text = fs::read_to_string(home.join("chat.jsonl")).unwrap();
    assert!(!text.contains("native_interrupted_turn"), "{text}");
    assert!(!text.contains("[REDACTED]"), "{text}");
    assert_eq!(folders(home), left);
}
