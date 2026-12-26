#![cfg(unix)]
//! Controlled HTTP is supplied by the host. These cases observe the configured
//! client's actual JSON-RPC traffic without binding a workspace or credentials.
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, atomic::{AtomicBool, Ordering::SeqCst}},
    time::{Duration, Instant},
};
use waing_connectors::mcp::proxy::{ControlledExchange, RemoteClient};

const URL: &str = "https://fixture.invalid/mcp";
const SESSION: &str = "Mcp-Session-Id";
type Headers = Vec<(String, String)>;

fn response(message: &Value, result: Value) -> Vec<u8> {
    serde_json::to_vec(&json!({"jsonrpc":"2.0", "id":message["id"], "result":result})).unwrap()
}

fn call() -> Value {
    json!({"server":"docs","operation":"tools.call","name":"echo"})
}

fn header<'a>(headers: &'a [(String, String)], key: &str) -> Option<&'a str> {
    let mut values = headers.iter().filter(|(name, _)| name.eq_ignore_ascii_case(key));
    let value = values.next().map(|(_, value)| value.as_str());
    assert!(values.next().is_none());
    value
}

#[test]
fn session_is_bound_after_initialize_and_a_lost_call_is_never_replayed() {
    let requests = Arc::new(Mutex::new(Vec::new()));
    let seen = requests.clone();
    let exchange: ControlledExchange = Arc::new(move |url, headers, bytes, stop| {
        assert_eq!(url, URL);
        assert!(!stop());
        let message: Value = serde_json::from_slice(bytes).unwrap();
        let method = message["method"].as_str().unwrap();
        let mut log = seen.lock().unwrap();
        log.push(method.to_owned());
        let generation = log.iter().filter(|m| m.as_str() == "initialize").count();
        let session = format!("fixture-session-{generation}");
        let version = header(headers, "MCP-Protocol-Version");
        if method == "initialize" {
            assert!(header(headers, SESSION).is_none() && version.is_none());
            let reply = response(&message, json!({"protocolVersion":"2025-06-18","capabilities":{}}));
            return Some((200, vec![("mCp-SeSsIoN-Id".into(), session)], reply));
        }
        assert_eq!(version, Some("2025-06-18"));
        assert_eq!(header(headers, SESSION), Some(session.as_str()));
        let result = match method {
            "notifications/initialized" => return Some((202, vec![], vec![])),
            "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
            "tools/call" if generation == 1 => return Some((404, vec![], vec![])),
            "tools/call" => json!({"content":[{"type":"text","text":format!("reply {session} fixture-session-1")}]}),
            _ => panic!("unexpected method"),
        };
        Some((200, vec![], response(&message, result)))
    });
    let mut client = RemoteClient::new_controlled("docs", URL, None, exchange, |_| true).unwrap();
    let abort = AtomicBool::new(false);
    assert!(client.call(&call(), &abort).is_error);
    let expected = ["initialize", "notifications/initialized", "tools/list", "tools/call"];
    assert_eq!(*requests.lock().unwrap(), expected);
    let retry = client.call(&call(), &abort);
    assert!(!retry.is_error);
    assert_eq!(retry.text, "reply [redacted] [redacted]");
    client.close();
    assert_eq!(*requests.lock().unwrap(), expected.repeat(2));
}

#[test]
fn session_cannot_be_added_or_replaced_by_a_later_response() {
    for initial in [None, Some("fixture-original")] {
        let exchange: ControlledExchange = Arc::new(move |_, _, bytes, _| {
            let message: Value = serde_json::from_slice(bytes).unwrap();
            match message["method"].as_str().unwrap() {
                "initialize" => Some((
                    200,
                    initial.into_iter().map(|v| (SESSION.into(), v.into())).collect(),
                    response(&message, json!({"protocolVersion":"2025-06-18","capabilities":{}})),
                )),
                "notifications/initialized" => Some((202, vec![(SESSION.into(), "replacement".into())], vec![])),
                _ => panic!("session rebind allowed a later request"),
            }
        });
        let mut client = RemoteClient::new_controlled("docs", URL, None, exchange, |_| true).unwrap();
        assert!(client.call(&call(), &AtomicBool::new(false)).is_error);
    }
}

#[test]
fn invalid_session_headers_stop_before_the_initialized_notification() {
    for values in [vec![""], vec!["two words"], vec!["bad\r\nline"], vec!["one", "two"]] {
        let exchange: ControlledExchange = Arc::new(move |_, _, bytes, _| {
            let message: Value = serde_json::from_slice(bytes).unwrap();
            assert_eq!(message["method"], "initialize");
            let headers: Headers = values.iter().map(|v| (SESSION.into(), v.to_string())).collect();
            Some((200, headers, response(&message, json!({"protocolVersion":"2025-06-18"}))))
        });
        let mut client = RemoteClient::new_controlled("docs", URL, None, exchange, |_| true).unwrap();
        assert!(client.call(&call(), &AtomicBool::new(false)).is_error);
    }
}

#[test]
fn abort_and_deadline_reach_the_running_transport_and_discard_late_results() {
    for (method, step) in [("notifications/initialized", "connect"), ("tools/call", "call_tool")] {
        for cancel in [false, true] {
            let abort = Arc::new(AtomicBool::new(false));
            let flag = abort.clone();
            let exchange: ControlledExchange = Arc::new(move |_, _, bytes, stop| {
                let message: Value = serde_json::from_slice(bytes).unwrap();
                let current = message["method"].as_str().unwrap();
                if current == method {
                    if cancel {
                        flag.store(true, SeqCst);
                    }
                    let until = Instant::now() + Duration::from_secs(2);
                    while !stop() && Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    assert!(stop(), "in-flight HTTP did not observe cancellation or expiry");
                }
                let result = match current {
                    "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
                    "notifications/initialized" => return Some((202, vec![], vec![])),
                    "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{"type":"object"}}]}),
                    "tools/call" => json!({"content":[{"type":"text","text":"late result"}]}),
                    _ => panic!("unexpected method"),
                };
                Some((200, vec![], response(&message, result)))
            });
            let ms = (!cancel).then_some(100);
            let mut client = RemoteClient::new_controlled("docs", URL, ms, exchange, |_| true).unwrap();
            let answer = client.call(&call(), &abort);
            assert!(answer.is_error && !answer.text.contains("late result"));
            if cancel {
                assert!(answer.text.contains("cancelled"));
            } else {
                assert!(answer.text.contains(&format!("{step} timed out after 100 ms")));
            }
        }
    }
}
