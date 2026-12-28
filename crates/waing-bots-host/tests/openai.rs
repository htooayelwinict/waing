#![cfg(any(target_os = "linux", target_os = "macos"))]
use waing_bots_host::supervisor::Supervisor;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::TcpListener,
    os::unix::fs::PermissionsExt,
    path::PathBuf,
    time::{Duration, Instant},
};
use waing_host::*;

#[test]
fn openai_both_routes() {
    exercise("success");
}
#[test]
fn http_failure_is_sanitized() {
    exercise("auth");
}
#[test]
fn failed_stream_is_sanitized() {
    exercise("failed");
}
#[test]
fn truncated_stream_fails() {
    exercise("truncated");
}
#[test]
fn incomplete_stream_fails() {
    exercise("incomplete");
}
#[test]
fn delayed_response_outlives_ipc() {
    exercise("slow");
}
#[test]
fn rate_limited_once() {
    exercise("retry");
}
#[test]
fn empty_turn_fails() {
    exercise("empty");
}
#[test]
fn token_limit_preserves_partial_text() {
    exercise("limit");
}
#[test]
fn malformed_suffix_fails() {
    exercise("suffix");
}
#[test]
fn sdk_resume_after_takeover() {
    exercise("takeover");
}
#[test]
fn http_errors_never_publish_deltas() {
    exercise("http_delta");
}
#[test]
fn chat_profile_both_routes() {
    exercise("chat");
}
fn exercise(mode: &'static str) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (stop, done) = std::sync::mpsc::channel();
    let server = std::thread::spawn(move || {
        // Finish when both clients have settled, even if a retry went missing.
        for i in 0usize.. {
            let (mut socket, _) = listener.accept().unwrap();
            if done.try_recv().is_ok() {
                return i;
            }
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut data = Vec::new();
            let mut byte = [0];
            while !data.ends_with(b"\r\n\r\n") {
                socket.read_exact(&mut byte).unwrap();
                data.push(byte[0]);
            }
            let headers = String::from_utf8(data).unwrap().to_lowercase();
            assert!(headers.starts_with(if mode == "chat" {
                "post /v1/chat/completions "
            } else {
                "post /v1/responses "
            }));
            assert!(headers.contains("\r\nauthorization: bearer dummy-test\r\n"));
            let len = headers
                .lines()
                .find_map(|l| l.strip_prefix("content-length: "))
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; len];
            socket.read_exact(&mut body).unwrap();
            let req: Value = serde_json::from_slice(&body).unwrap();
            if mode == "chat" {
                assert_eq!(req["model"], "llama-3.1-8b-instant");
                assert!(req["messages"].to_string().contains("hello"));
                let event = json!({"choices":[{"delta":{"content":"hi 🌷"},"finish_reason":"stop"}],"usage":{"prompt_tokens":7,"completion_tokens":3}});
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {event}\n\n").unwrap();
                continue;
            }
            assert_eq!(req["model"], "gpt-5.4");
            assert_eq!(req["stream"], true);
            assert_eq!(req["store"], false);
            assert_eq!(req["input"][0]["content"][0]["text"], "hello");
            if mode == "slow" && i == 1 {
                std::thread::sleep(Duration::from_millis(3200));
            }
            if mode == "retry" && i % 2 == 0 {
                socket
                    .write_all(
                        b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\ndummy-test",
                    )
                    .unwrap();
                continue;
            }
            if mode == "http_delta" {
                socket.write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"reject\"}\n\n").unwrap();
                continue;
            }
            if mode == "auth" {
                socket
                    .write_all(b"HTTP/1.1 401 Unauthorized\r\nConnection: close\r\n\r\ndummy-test")
                    .unwrap();
                continue;
            }
            if mode == "suffix" {
                let terminal = format!(
                    "data: {}\n\n",
                    json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"untrusted"}]}]}})
                );
                let suffix = b"data: {";
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    terminal.len() + suffix.len()
                )
                .unwrap();
                socket.write_all(terminal.as_bytes()).unwrap();
                socket.write_all(suffix).unwrap();
                continue;
            }
            socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
            if !matches!(mode, "success" | "retry" | "slow" | "takeover") {
                let event = if mode == "limit" {
                    json!({"type":"response.incomplete","response":{"status":"incomplete","incomplete_details":{"reason":"max_output_tokens"},"output":[{"type":"message","content":[{"type":"output_text","text":"partial"}]}]}})
                } else if mode == "empty" {
                    json!({"type":"response.completed","response":{"status":"completed","output":[]}})
                } else if mode == "truncated" {
                    json!({"type":"response.function_call_arguments.delta","delta":"{}","output_index":0})
                } else {
                    json!({"type":format!("response.{mode}"),"response":{"error":{"message":"dummy-test"}}})
                };
                write!(socket, "data: {event}\n\n").unwrap();
                continue;
            }
            for event in [
                json!({"type":"response.created","response":{"id":"resp_x"}}),
                json!({"type":"response.output_text.delta","delta":"hi 🌷"}),
                json!({"type":"response.completed","response":{"id":"resp_x","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"hi 🌷"}]}],"usage":{"input_tokens":7,"output_tokens":3}}}),
            ] {
                for b in format!("data: {event}\r\n\r\n").as_bytes().chunks(3) {
                    socket.write_all(b).unwrap();
                }
            }
        }
        unreachable!()
    });
    paired(
        if mode == "chat" {
            openai::OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", addr.port()).unwrap()
        } else {
            openai::OpenAi::loopback("gpt-5.4", addr.port()).unwrap()
        },
        mode,
    );
    stop.send(()).unwrap();
    let _ = std::net::TcpStream::connect(addr);
    // Both routes have one retry by default, including for a missing terminal event.
    let expected = if matches!(mode, "retry" | "truncated") { 4 } else { 2 };
    assert_eq!(server.join().unwrap(), expected, "{mode}");
}
#[test]
#[ignore = "Requires completed port and explicit authorization for two paid model turns"]
fn live_openai_after_port() {
    assert_eq!(option_env!("WAING_PORT_COMPLETE"), Some("yes"));
    assert_eq!(
        std::env::var("WAING_LIVE_OPENAI").as_deref(),
        Ok("authorized")
    );
    let key = std::env::var("OPENAI_API_KEY").expect("explicit test credential required");
    paired(openai::OpenAi::new("gpt-5.4", &key).unwrap(), "live");
}
fn paired(client: openai::OpenAi, mode: &str) {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
    let host = waing_bots_host::open(root.path()).unwrap();

    let supervisor = Supervisor::openai(&host, client.clone()).unwrap();
    let (a, mut child) = supervisor.launch(&runner).unwrap();
    let key = SessionKey {
        id: SessionId::new(&a.session).unwrap(),
        generation: 1,
    };
    let sdk = ready(Sdk::open(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![Capability::Prompt],
    }))
    .unwrap();
    let session = ready(sdk.session(SessionSpec::Create(key.clone()))).unwrap();
    let actor = waing_bots_wire::Actor {
        bot: "b".repeat(32),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    };
    let req = json!({"generation":1,"method":"submit","operation_id":"op1","turn_id":"turn","expected_revision":0,"major":1,"target":actor.bot,"payload":"hello"});
    let request = TurnRequest {
        operation: OperationId::new("op1").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    };
    let session = if mode == "takeover" {
        sdk.owner().takeover(&key, 2).unwrap();
        assert_eq!(
            session.execute_openai(&client, request.clone()),
            Err(Error::Fenced)
        );
        ready(sdk.session(SessionSpec::Resume(key))).unwrap()
    } else {
        session
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let client = client.on_text(move |_| {
        let _ = tx.send(());
    });
    let direct = session.execute_openai(&client, request);
    if direct.is_err() {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let direct = direct.unwrap();
    let first = supervisor.admit(&a, &actor, &req);
    let end = Instant::now() + Duration::from_secs(if mode == "live" { 130 } else { 10 });
    let stored = loop {
        let _ = supervisor.reconcile(&a);

        if let Ok(Some(r)) = supervisor.settlement(&a, "op1") {
            break Some(r);
        }
        if Instant::now() > end
            || !matches!(
                ready(session.lookup(direct.operation.clone())),
                Ok(OperationState::Terminal { .. })
            )
        {
            break None;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    child.kill().unwrap();
    child.wait().unwrap();
    first.unwrap();
    if mode == "http_delta" {
        assert!(rx.try_recv().is_err());
    }
    let OperationState::Terminal { result, .. } = ready(session.lookup(direct.operation)).unwrap()
    else {
        panic!("SDK did not execute")
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    if mode == "live" {
        for value in [result, stored.expect("missing settlement")] {
            let trace: Value = serde_json::from_str(&value).unwrap();
            assert!(trace["result"].as_str().is_some_and(|s| !s.is_empty()));
            assert!(trace["transcript"][1]["stop_reason"] == "stop");
        }
        return;
    }
    if mode == "limit" {
        assert_eq!(trace["result"], "partial");
        assert_eq!(trace["transcript"][1]["stop_reason"], "length");
        assert_eq!(stored.as_deref(), Some(result.as_str()));
        return;
    }
    assert!(!result.contains("dummy-test"));
    if !matches!(mode, "success" | "retry" | "slow" | "takeover" | "chat") {
        let last = trace["transcript"].as_array().unwrap().last().unwrap();
        assert_eq!(last["stop_reason"], "error");
        assert!(
            last["error_message"]
                .as_str()
                .unwrap()
                .contains(match mode {
                    "auth" | "http_delta" => "401",
                    "truncated" => "Responses stream ended before a terminal response event",
                    other => other,
                })
        );
        assert_eq!(trace["result"], "");
    } else {
        assert_eq!(
            trace["transcript"].as_array().unwrap().last().unwrap()["usage"]["input"],
            7
        );
        assert_eq!(trace["result"], "hi 🌷");
        assert!(
            trace["events"]
                .as_array()
                .unwrap()
                .contains(&json!("message_update"))
        );
    }
    assert_eq!(stored.as_deref(), Some(result.as_str()));
}
fn ready<T>(f: impl std::future::Future<Output = T>) -> T {
    use std::task::{Context, Poll, Waker};
    let Poll::Ready(value) = std::pin::pin!(f).poll(&mut Context::from_waker(Waker::noop())) else {
        panic!("pending")
    };
    value
}

#[test]
fn cannot_attach_different_provider() {
    let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
    let host = waing_bots_host::open(root.path()).unwrap();
    let first =
        Supervisor::openai(&host, openai::OpenAi::loopback("gpt-5.4", 8123).unwrap()).unwrap();
    let (a, mut child) = first.launch(&runner).unwrap();
    let second =
        Supervisor::openai(&host, openai::OpenAi::loopback("gpt-5.4", 8124).unwrap()).unwrap();
    let attached = second.attach(&a.session);
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(attached.is_err());
}

#[test]
fn provisional_delta_precedes_terminal() {
    let failed = receipt_after_provisional_delta(json!({"type":"response.failed"}));
    assert_eq!(failed["result"], "");
    let transcript = failed["transcript"].as_array().unwrap();
    assert_eq!(transcript.len(), 2);
    assert_eq!(transcript[1]["stop_reason"], "error");
    assert_eq!(transcript[1]["error_message"], "OpenAI response failed");
    assert_eq!(
        transcript[1]["content"],
        json!([{"type":"text","text":"first"}])
    );

    let output = json!([{"type":"message","content":[{"type":"output_text","text":"first"}]}]);
    let completed = receipt_after_provisional_delta(json!({
        "type":"response.completed","response":{"status":"completed","output":output}
    }));
    assert_eq!(completed["transcript"][1]["stop_reason"], "stop");
    assert_eq!(completed["result"], "first");

    let limited = receipt_after_provisional_delta(json!({
        "type":"response.incomplete","response":{"status":"incomplete",
            "incomplete_details":{"reason":"max_output_tokens"},"output":output}
    }));
    assert_eq!(limited["transcript"][1]["stop_reason"], "length");
    assert_eq!(limited["result"], "first");
}

fn receipt_after_provisional_delta(terminal: Value) -> Value {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    let server = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        let mut buf = [0; 4096];
        socket.read(&mut buf).unwrap();
        socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"first\"}\n\n").unwrap();
        let visible = rx.recv_timeout(Duration::from_secs(2)).ok();
        write!(socket, "data: {terminal}\n\n").unwrap();
        visible
    });
    let client = openai::OpenAi::loopback("gpt-5.4", addr.port())
        .unwrap()
        .on_text(move |s| {
            let _ = tx.send(s.to_owned());
        });
    let sdk = ready(Sdk::open(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    }))
    .unwrap();
    let session = ready(sdk.session(SessionSpec::Create(SessionKey {
        id: SessionId::new("delta").unwrap(),
        generation: 1,
    })))
    .unwrap();
    let receipt = session
        .execute_openai(
            &client,
            TurnRequest {
                operation: OperationId::new("one").unwrap(),
                turn: Turn::Prompt {
                    text: "hello".into(),
                    images: vec![],
                },
            },
        )
        .unwrap();

    assert_eq!(server.join().unwrap().as_deref(), Some("first"));
    let OperationState::Terminal { result, .. } = ready(session.lookup(receipt.operation)).unwrap()
    else {
        panic!()
    };
    let trace: Value = serde_json::from_str(&result).unwrap();
    assert!(
        trace["events"]
            .as_array()
            .unwrap()
            .contains(&json!("message_update"))
    );
    trace
}

/// Zero must be selectable without changing any source, and the runner must obey it.
#[test]
fn the_runner_uses_the_selected_retry_budget() {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    };
    for budget in 0..3u8 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (seen, stop) = (Arc::<AtomicUsize>::default(), Arc::<AtomicBool>::default());
        let (count, ended) = (seen.clone(), stop.clone());
        let server = std::thread::spawn(move || {
            while let Ok((mut socket, _)) = listener.accept() {
                if ended.load(SeqCst) {
                    break;
                }
                let (mut data, mut byte) = (vec![], [0]);
                while !data.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    data.push(byte[0]);
                }
                let headers = String::from_utf8(data).unwrap().to_lowercase();
                let len = headers
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap();
                socket
                    .read_exact(&mut vec![0; len.parse().unwrap()])
                    .unwrap();
                count.fetch_add(1, SeqCst);
                socket
                    .write_all(b"HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        let root = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let runner = PathBuf::from(std::env::var_os("WAING_TEST_RUNNER").unwrap());
        let host = waing_bots_host::open(root.path()).unwrap();
        let client = openai::OpenAi::loopback("gpt-5.4", addr.port()).unwrap();
        let supervisor =
            Supervisor::openai(&host, client.clone().with_max_retries(budget)).unwrap();
        let (a, mut child) = supervisor.launch(&runner).unwrap();
        let actor = waing_bots_wire::Actor {
            bot: "b".repeat(32),
            grant_revision: 1,
            host: "local".into(),
            origin: "terminal".into(),
            person: "owner".into(),
            policy_revision: 1,
            role: "owner".into(),
            tenant: "local".into(),
        };
        let req = json!({"generation":1,"method":"submit","operation_id":"op1","turn_id":"turn","expected_revision":0,"major":1,"target":actor.bot,"payload":"hello"});
        supervisor.admit(&a, &actor, &req).unwrap();
        let end = Instant::now() + Duration::from_secs(10);
        let settled = loop {
            let _ = supervisor.reconcile(&a);
            if let Ok(Some(result)) = supervisor.settlement(&a, "op1") {
                break Some(result);
            }
            if Instant::now() > end {
                break None;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // The budget is not part of the session, so changing it keeps the session.
        let attached = Supervisor::openai(&host, client)
            .unwrap()
            .attach(&a.session);
        child.kill().unwrap();
        child.wait().unwrap();
        stop.store(true, SeqCst);
        let _ = std::net::TcpStream::connect(addr);
        server.join().unwrap();
        assert!(settled.expect("not settled").contains("429 status code (no body)"));
        assert!(attached.is_ok());
        assert_eq!(seen.load(SeqCst), 1 + usize::from(budget), "{budget}");
    }
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
