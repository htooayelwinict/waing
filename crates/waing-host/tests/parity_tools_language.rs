//! Language client lifecycle against disposable shell servers.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use waing_host::language::Client;

/// Replies use the request's own ID. Every request body is appended to `log`.
const SERVER: &str = r#"
echo start >> starts
PAD=$(printf '%0100d' 0)
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
reply() { send "{\"jsonrpc\":\"2.0\",\"id\":$id,$1}"; }
while IFS= read -r header; do
 n=$(printf %s "$header" | tr -cd '0-9')
 IFS= read -r empty
 body=$(dd bs=1 count="$n" 2>/dev/null)
 printf '%s\n' "$body" >> log
 id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 case "$body" in
 *'"method":"initialize"'*) reply '"result":{"capabilities":{"positionEncoding":"utf-8"}}' ;;
 *'"method":"asks"'*)
  send '{"jsonrpc":"2.0","id":"srv-1","method":"workspace/configuration","params":{"items":[]}}'
  send '{"jsonrpc":"2.0","id":77,"method":"workspace/applyEdit","params":{}}'
  reply '"result":"answered"' ;;
 *'"method":"fails"'*) reply '"error":{"code":-32001,"message":"fixture failure"}' ;;
 *'"method":"slow"'*) slow=$id ;;
 *'$/cancelRequest'*) id=$slow; reply '"result":"late"' ;;
 *'"method":"crash"'*) exit 9 ;;
 *'"method":"flood"'*) reply '"result":"ok"'
  i=0; while [ $i -lt 2000 ]; do
   send "{\"jsonrpc\":\"2.0\",\"method\":\"window/logMessage\",\"params\":{\"message\":\"$PAD\"}}"
   i=$((i+1)); done ;;
 *'"method":"ok"'*) reply '"result":"ok"' ;;
 *'"method":"shutdown"'*) reply '"result":null' ;;
 *'"method":"exit"'*) exit 0 ;;
 esac
done
"#;

struct Fixture {
    dir: tempfile::TempDir,
    signal: AtomicBool,
}
impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            signal: AtomicBool::new(false),
        }
    }
    fn start(&self, timeout: u64) -> Client {
        Client::start(
            self.dir.path(),
            Path::new("/bin/bash"),
            &["-c", SERVER],
            Duration::from_millis(timeout),
            &self.signal,
        )
        .unwrap()
    }
    fn sent(&self, method: &str) -> Vec<Value> {
        fs::read_to_string(self.dir.path().join("log"))
            .unwrap_or_default()
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .filter(|v| v["method"] == method)
            .collect()
    }
    fn starts(&self) -> usize {
        fs::read_to_string(self.dir.path().join("starts"))
            .unwrap()
            .lines()
            .count()
    }
    fn ask(&self, client: &mut Client, method: &str) -> Result<Value, String> {
        client.request(method, json!({}), &self.signal)
    }
}

#[test]
fn initialize_identifies_the_workspace_and_negotiates_encoding() {
    let f = Fixture::new();
    let root = f.dir.path().join("sp ace#é");
    fs::create_dir(&root).unwrap();
    let client = Client::start(
        &root,
        Path::new("/bin/bash"),
        &["-c", SERVER],
        Duration::from_secs(3),
        &f.signal,
    )
    .unwrap();
    assert_eq!(client.position_encoding(), "utf-8");
    let log = fs::read_to_string(root.join("log")).unwrap();
    let init: Value = serde_json::from_str(log.lines().next().unwrap()).unwrap();
    let uri = init["params"]["rootUri"].as_str().unwrap_or_default();
    assert!(uri.starts_with("file:///"), "{uri:?}");
    assert!(uri.ends_with("/sp%20ace%23%C3%A9"), "{uri}");
    assert_eq!(
        init["params"]["workspaceFolders"],
        json!([{"uri": uri, "name": "sp ace#é"}])
    );
    assert_eq!(
        init["params"]["capabilities"]["general"]["positionEncodings"],
        json!(["utf-16", "utf-8", "utf-32"])
    );
}

#[test]
fn server_initiated_requests_do_not_abort_the_client_request() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    assert_eq!(f.ask(&mut client, "asks"), Ok(json!("answered")));
    client.shutdown().unwrap();
}

#[test]
fn server_error_is_reported_and_keeps_the_connection() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    assert_eq!(
        f.ask(&mut client, "fails"),
        Err("language server request failed (-32001): fixture failure".into())
    );
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert_eq!(f.starts(), 1);
}

#[test]
fn cancelled_request_notifies_the_server_and_ignores_its_late_reply() {
    let f = Fixture::new();
    let mut client = f.start(5000);
    std::thread::scope(|s| {
        s.spawn(|| {
            let end = Instant::now() + Duration::from_secs(4);
            while f.sent("slow").is_empty() && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(5));
            }
            f.signal.store(true, Ordering::SeqCst);
        });
        assert_eq!(
            client.request("slow", json!({}), &f.signal),
            Err("Language request cancelled".into())
        );
    });
    f.signal.store(false, Ordering::SeqCst);
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    let slow = f.sent("slow")[0]["id"].clone();
    assert_eq!(f.sent("$/cancelRequest")[0]["params"]["id"], slow);
    assert_eq!(f.starts(), 1);
}

#[test]
fn timed_out_request_is_cancelled_and_the_server_stays_usable() {
    let f = Fixture::new();
    let mut client = f.start(1500);
    assert_eq!(
        f.ask(&mut client, "slow"),
        Err("Language server timed out".into())
    );
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert_eq!(f.sent("$/cancelRequest").len(), 1);
    assert_eq!(f.starts(), 1);
}

#[test]
fn pre_cancelled_work_is_never_sent() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    f.signal.store(true, Ordering::SeqCst);
    assert!(f.ask(&mut client, "slow").is_err());
    assert!(client.sync("file:///a", "rust", "a", &f.signal).is_err());
    f.signal.store(false, Ordering::SeqCst);
    client.sync("file:///a", "rust", "a", &f.signal).unwrap();
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert!(f.sent("slow").is_empty());
    assert_eq!(f.sent("textDocument/didOpen").len(), 1);
    assert_eq!(f.starts(), 1);
}

#[test]
fn crash_restarts_on_next_use_with_documents_and_without_replay() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    client.sync("file:///a", "rust", "one", &f.signal).unwrap();
    client.sync("file:///a", "rust", "two", &f.signal).unwrap();
    assert_eq!(client.generation(), 1);
    assert!(f.ask(&mut client, "crash").is_err());
    assert_eq!(f.starts(), 1, "restart must wait for new work");
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert_eq!((client.generation(), f.starts()), (2, 2));
    assert_eq!(f.sent("crash").len(), 1);
    let opened = f.sent("textDocument/didOpen");
    assert_eq!(opened.len(), 2);
    assert_eq!(
        opened[1]["params"]["textDocument"],
        json!({"uri":"file:///a","languageId":"rust","version":2,"text":"two"})
    );
}

#[test]
fn restart_budget_is_bounded() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    for _ in 0..3 {
        assert!(f.ask(&mut client, "crash").is_err());
    }
    assert_eq!(
        f.ask(&mut client, "ok"),
        Err("language server exhausted its restart budget".into())
    );
    assert_eq!(f.starts(), 3);
}

#[test]
fn oversized_document_is_refused_without_losing_the_server() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    client.sync("file:///a", "rust", "one", &f.signal).unwrap();
    let huge = "x".repeat(5 << 20);
    assert!(client.sync("file:///a", "rust", &huge, &f.signal).is_err());
    assert!(client.sync("file:///b", "rust", &huge, &f.signal).is_err());
    client.sync("file:///a", "rust", "two", &f.signal).unwrap();
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert_eq!(f.starts(), 1);
    let changed = f.sent("textDocument/didChange");
    assert_eq!(changed.len(), 1);
    assert_eq!(changed[0]["params"]["textDocument"]["version"], 2);
}

#[test]
fn large_document_is_sent_while_the_server_is_writing() {
    let f = Fixture::new();
    let mut client = f.start(20_000);
    assert_eq!(f.ask(&mut client, "flood"), Ok(json!("ok")));
    let text = "x".repeat(200_000);
    let start = Instant::now();
    client.sync("file:///a", "rust", &text, &f.signal).unwrap();
    assert!(start.elapsed() < Duration::from_secs(10));
    assert_eq!(f.starts(), 1);
}

#[test]
fn changed_document_cannot_outgrow_its_retained_language() {
    let f = Fixture::new();
    let mut client = f.start(10_000);
    let uri = "file:///fixture";
    client
        .sync(uri, &"l".repeat(1 << 20), "small", &f.signal)
        .unwrap();
    let large = "x".repeat(3_500_000);
    assert_eq!(
        client.sync(uri, "rust", &large, &f.signal),
        Err("Language document too large".into())
    );
    assert!(f.ask(&mut client, "crash").is_err());
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert_eq!(f.starts(), 2);
}

// TL-9: a request too large to frame was never sent, so the server stays.
#[test]
fn oversized_request_is_refused_without_losing_the_server() {
    let f = Fixture::new();
    let mut client = f.start(3000);
    let huge = json!({"text": "x".repeat(5 << 20)});
    assert_eq!(
        client.request("ok", huge, &f.signal),
        Err("Language request too large".into())
    );
    assert_eq!(f.ask(&mut client, "ok"), Ok(json!("ok")));
    assert_eq!(f.starts(), 1);
    assert_eq!(f.sent("ok").len(), 1);
    assert!(f.sent("$/cancelRequest").is_empty());
}
