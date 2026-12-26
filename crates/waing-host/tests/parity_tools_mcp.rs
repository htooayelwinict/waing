//! Optional MCP reconnect and stdio lifecycle with disposable shell servers.
#![cfg(unix)]
#[allow(dead_code)]
mod parity_tools_support;
use parity_tools_support::Held;
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use waing_host::{
    integrations::{Boundary, Error, Reconnect, Reply, Request, StdioServer},
    policy::{Effect, Mode, Policy},
};

/// `lose` exits during a call. `echo` answers it. `$EXTRA` runs before the list reply.
const SERVER: &str = r#"
echo start >> starts
field() { printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p'; }
reply() { echo "{\"jsonrpc\":\"2.0\",\"id\":$(field),\"result\":$1}"; }
while IFS= read -r line; do
 case "$line" in
 *'"method":"initialize"'*) reply '{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}' ;;
 *'"method":"tools/list"'*) EXTRA
  reply '{"tools":[{"name":"echo","inputSchema":{"type":"object"}},{"name":"lose","inputSchema":{"type":"object"}}]}' ;;
 *'"method":"tools/call"'*)
  echo call >> calls
  case "$line" in *'"name":"lose"'*) exit 7 ;; esac
  reply '{"content":[{"type":"text","text":"ok"}]}'
  case "$line" in *'"last"'*) exit 0 ;; esac ;;
 *'"method"'*) ;;
 *) printf '%s\n' "$line" >> replies ;;
 esac
done
AFTER
"#;
fn server(dir: &Path, extra: &str, after: &str) -> StdioServer {
    let script = SERVER.replace("EXTRA", extra).replace("AFTER", after);
    StdioServer::new(
        dir,
        Path::new("/bin/sh"),
        vec!["-c".into(), script],
        Duration::from_secs(3),
    )
    .unwrap()
}
fn lines(dir: &Path, name: &str) -> usize {
    fs::read_to_string(dir.join(name))
        .unwrap_or_default()
        .lines()
        .count()
}

struct Fixture {
    dir: tempfile::TempDir,
    built: Arc<AtomicUsize>,
    policy: Policy,
    signal: AtomicBool,
}
impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            built: Arc::default(),
            policy: Policy::new(Mode::Disabled, []),
            signal: AtomicBool::new(false),
        }
    }
    /// The factory fails for its first `failures` uses.
    fn boundary(&self, attempts: u32, failures: usize) -> Boundary<StdioServer> {
        let dir: PathBuf = self.dir.path().into();
        let built = self.built.clone();
        Boundary::new("fixture", Some(server(&dir, ":", ":")), true)
            .unwrap()
            .with_reconnect(Reconnect::new(attempts, 100).unwrap(), move || {
                if built.fetch_add(1, Ordering::SeqCst) < failures {
                    return Err(Error::Unavailable);
                }
                Ok(server(&dir, ":", ":"))
            })
    }
    fn call(&mut self, b: &mut Boundary<StdioServer>, tool: &str) -> Result<String, Error> {
        match b.dispatch(
            Request::Call(tool, json!({})),
            &mut self.policy,
            &self.signal,
            |_| None,
        )? {
            Reply::Result(output) => Ok(output.text),
            other => panic!("{other:?}"),
        }
    }
    fn built(&self) -> usize {
        self.built.load(Ordering::SeqCst)
    }
}

#[test]
fn lost_server_reconnects_on_next_use_without_replaying_the_call() {
    let mut f = Fixture::new();
    let mut b = f.boundary(1, 0);
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Disconnected));
    assert_eq!(f.built(), 0, "no launch before another authorized use");
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    assert_eq!(f.built(), 1);
    assert_eq!(lines(f.dir.path(), "calls"), 2);
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    assert_eq!(lines(f.dir.path(), "starts"), 2);
}

#[test]
fn reconnect_preserves_policy_ceiling_and_revocation() {
    let mut f = Fixture::new();
    let mut b = f.boundary(3, 0);
    b.restrict("fixture", &["tools.list", "tools.call:lose"])
        .unwrap();
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Disconnected));
    assert_eq!(f.call(&mut b, "echo"), Err(Error::Denied));
    f.policy = Policy::new(Mode::Enforce, [Effect::Read]);
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Denied));
    f.policy = Policy::new(Mode::Disabled, []);
    b.revocation().revoke();
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Denied));
    assert_eq!(f.built(), 0);
    assert_eq!(lines(f.dir.path(), "starts"), 1);
}

#[test]
fn reconnect_backs_off_within_its_attempt_limit() {
    let mut f = Fixture::new();
    let mut b = f.boundary(3, 2);
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Disconnected));
    let start = Instant::now();
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    assert!(start.elapsed() >= Duration::from_millis(300));
    assert_eq!(f.built(), 3);

    let mut f = Fixture::new();
    let mut b = f.boundary(2, 9);
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Disconnected));
    assert_eq!(f.call(&mut b, "echo"), Err(Error::Unavailable));
    assert_eq!(f.built(), 2);
}

#[test]
fn cancelled_backoff_stops_reconnecting() {
    let mut f = Fixture::new();
    let mut b = f.boundary(3, 9);
    assert_eq!(f.call(&mut b, "lose"), Err(Error::Disconnected));
    let signal = AtomicBool::new(false);
    let built = f.built.clone();
    std::thread::scope(|s| {
        s.spawn(|| {
            let end = Instant::now() + Duration::from_secs(2);
            while built.load(Ordering::SeqCst) == 0 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(1));
            }
            signal.store(true, Ordering::SeqCst);
        });
        assert_eq!(
            b.dispatch(Request::List, &mut f.policy, &signal, |_| None),
            Err(Error::Cancelled)
        );
    });
    assert_eq!(f.built(), 1);
}

#[test]
fn explicit_disconnect_is_final_and_limits_are_validated() {
    let mut f = Fixture::new();
    let mut b = f.boundary(3, 0);
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    b.disconnect();
    assert_eq!(f.call(&mut b, "echo"), Err(Error::Disconnected));
    assert_eq!(f.built(), 0);
    for (attempts, delay) in [(0, 100), (4, 100), (1, 99), (1, 501)] {
        assert!(Reconnect::new(attempts, delay).is_err());
    }
}

#[test]
fn server_requests_are_answered_without_losing_the_connection() {
    let mut f = Fixture::new();
    let ask = r#"echo '{"jsonrpc":"2.0","id":"p1","method":"ping"}'
  echo '{"jsonrpc":"2.0","id":9,"method":"roots/list"}'"#;
    let mut b = Boundary::new("fixture", Some(server(f.dir.path(), ask, ":")), true).unwrap();
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    drop(b);
    let replies = fs::read_to_string(f.dir.path().join("replies")).unwrap();
    let replies: Vec<serde_json::Value> = replies
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(replies[0], json!({"jsonrpc":"2.0","id":"p1","result":{}}));
    assert_eq!(replies[1]["id"], 9);
    assert_eq!(replies[1]["error"]["code"], -32601);
}

#[test]
fn idle_server_may_finish_after_its_input_closes() {
    let mut f = Fixture::new();
    let after = "sleep 0.2; echo saved > state";
    let mut b = Boundary::new("fixture", Some(server(f.dir.path(), ":", after)), true).unwrap();
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    b.disconnect();
    assert_eq!(lines(f.dir.path(), "state"), 1);
}

#[test]
fn stubborn_idle_server_is_stopped_within_bounds() {
    let mut f = Fixture::new();
    let after = "trap '' TERM; while :; do echo noise; done";
    let mut b = Boundary::new("fixture", Some(server(f.dir.path(), ":", after)), true).unwrap();
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    let start = Instant::now();
    b.disconnect();
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(1), "no grace: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(6), "unbounded: {elapsed:?}");
}

#[test]
fn lost_or_closed_server_leaves_no_descendant() {
    for lose in [true, false] {
        let mut f = Fixture::new();
        let mut alive = Held::new(f.dir.path(), "alive");
        // The helper already holds the pipe when the server starts to answer.
        let extra = "exec 9>alive; printf x >&9; sleep 30 >/dev/null 2>&1 & exec 9>&-";
        let mut b = Boundary::new("fixture", Some(server(f.dir.path(), extra, ":")), true).unwrap();
        if lose {
            assert_eq!(f.call(&mut b, "lose"), Err(Error::Disconnected));
        } else {
            assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
            alive.started(1);
            b.disconnect();
        }
        assert!(alive.released(1), "descendant survived, lose={lose}");
    }
}

#[test]
fn server_that_exited_while_idle_is_replaced_before_the_call() {
    let mut f = Fixture::new();
    let mut b = f.boundary(1, 0);
    let last = Request::Call("echo", json!({"last": 1}));
    assert!(b.dispatch(last, &mut f.policy, &f.signal, |_| None).is_ok());
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    assert_eq!(f.built(), 1);
    assert_eq!(lines(f.dir.path(), "calls"), 2);
}

#[test]
fn unsent_oversized_call_keeps_the_orderly_shutdown() {
    let mut f = Fixture::new();
    let after = "sleep 0.2; echo saved > state";
    let mut b = Boundary::new("fixture", Some(server(f.dir.path(), ":", after)), true).unwrap();
    assert_eq!(f.call(&mut b, "echo").as_deref(), Ok("ok"));
    let huge = Request::Call("echo", json!({"text": "x".repeat(2 << 20)}));
    assert_eq!(
        b.dispatch(huge, &mut f.policy, &f.signal, |_| None),
        Err(Error::Arguments)
    );
    b.disconnect();
    assert_eq!(lines(f.dir.path(), "state"), 1);
}
