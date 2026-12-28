#![cfg(any(target_os = "macos", target_os = "linux"))]

//! Exercise the installed layout and real exchange helper. Only the remote
//! provider is replaced, at the HTTP boundary, by an isolated loopback peer.
use serde_json::{Value, json};
use std::{
    io::{ErrorKind, Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

const HOST: &str = env!("CARGO_BIN_EXE_waing-bots-host");
const WAIT: Duration = Duration::from_secs(10);

struct Process(Child);
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn exchange(root: &Path, frame: &Value) -> Process {
    let mut cmd = Command::new(HOST);
    cmd.env_clear();
    if let Some(id) = frame["roster"].as_str() {
        cmd.arg("exchange-roster").arg(root).arg(id);
    } else {
        cmd.arg("exchange").arg(root);
    }
    let mut child = Process(
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let bytes = waing_bots_wire::canonical(frame).into_bytes();
    let mut input = child.0.stdin.take().unwrap();
    // A readiness probe may encounter a host that has not yet published.
    let _ = input.write_all(&[&(bytes.len() as u32).to_be_bytes()[..], &bytes].concat());
    child
}

fn receive(mut child: Process) -> Option<Value> {
    let end = Instant::now() + WAIT;
    while child.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < end, "exchange did not finish");
        thread::sleep(Duration::from_millis(10));
    }
    if !child.0.wait().unwrap().success() {
        return None;
    }
    let mut out = Vec::new();
    child
        .0
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut out)
        .unwrap();
    assert_eq!(
        u32::from_be_bytes(out[..4].try_into().unwrap()) as usize,
        out.len() - 4
    );
    Some(serde_json::from_slice(&out[4..]).unwrap())
}
fn call(root: &Path, frame: &Value) -> Value {
    receive(exchange(root, frame)).expect("exchange failed")
}
fn list() -> Value {
    json!({"major":1,"action":"bots.list","target":"local","operation_id":"list","expected_revision":0})
}
fn serve(root: &Path, provider: &TcpListener) -> Process {
    let mut host = Process(
        Command::new(HOST)
            .env_clear()
            .env(
                "WAING_TEST_LOOPBACK_PORT",
                provider.local_addr().unwrap().port().to_string(),
            )
            .arg("serve-app")
            .arg(root)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let end = Instant::now() + WAIT;
    loop {
        assert!(
            host.0.try_wait().unwrap().is_none(),
            "serve-app exited before accepting requests"
        );
        if receive(exchange(root, &list())).is_some() {
            return host;
        }
        assert!(Instant::now() < end, "host did not publish");
        thread::sleep(Duration::from_millis(15));
    }
}

fn setup(root: &Path) -> (TcpListener, Process, Value, Value) {
    assert!(
        Path::new(HOST).with_file_name("waing-runner").is_file(),
        "build the sibling waing-runner"
    );
    std::fs::set_permissions(root, std::fs::Permissions::from_mode(0o700)).unwrap();
    let provider = TcpListener::bind("127.0.0.1:0").unwrap();
    provider.set_nonblocking(true).unwrap();
    let host = serve(root, &provider);
    let created = call(
        root,
        &json!({"major":1,"action":"bots.create","target":"local",
        "operation_id":"create","expected_revision":0,"name":"Atlas"}),
    );
    assert_eq!(created["receipt"]["status"], "accepted");
    let roster = call(root, &list());
    let home = json!({"panel":"home","bot":roster["view"]["bots"][0]["id"],
        "roster":roster["view"]["roster_id"]});
    let opened = call(root, &home);
    assert_eq!(opened["panel"], "home", "{opened}");
    let mut send = home.clone();
    send["panel"] = json!("send");
    send["session"] = opened["data"]["id"].clone();
    assert_eq!(send["session"].as_str().unwrap().len(), 32);
    send["text"] = json!("remember cobalt");
    send["op"] = json!("a".repeat(32));
    (provider, host, home, send)
}

fn request(provider: &TcpListener, helper: &mut Process) -> (TcpStream, Value) {
    let end = Instant::now() + WAIT;
    let mut socket = loop {
        match provider.accept() {
            Ok((socket, _)) => break socket,
            Err(e) if e.kind() == ErrorKind::WouldBlock => (),
            Err(e) => panic!("{e}"),
        }
        assert!(
            helper.0.try_wait().unwrap().is_none(),
            "send ended before a provider request"
        );
        assert!(Instant::now() < end, "no loopback request");
        thread::sleep(Duration::from_millis(10));
    };
    socket.set_nonblocking(false).unwrap();
    socket.set_read_timeout(Some(WAIT)).unwrap();
    let (mut header, mut byte) = (Vec::new(), [0]);
    while !header.ends_with(b"\r\n\r\n") {
        socket.read_exact(&mut byte).unwrap();
        header.push(byte[0]);
    }
    let header = String::from_utf8(header).unwrap().to_lowercase();
    assert!(header.starts_with("post /v1/responses "));
    let length = header
        .lines()
        .find_map(|line| line.strip_prefix("content-length: "))
        .unwrap();
    let mut body = vec![0; length.parse().unwrap()];
    socket.read_exact(&mut body).unwrap();
    (socket, serde_json::from_slice(&body).unwrap())
}
fn respond(mut socket: TcpStream, text: &str) {
    write!(
        socket,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    for event in [
        json!({"type":"response.created","response":{"id":"resp_test"}}),
        json!({"type":"response.output_text.delta","delta":text}),
        json!({"type":"response.completed","response":{"id":"resp_test","status":"completed",
            "output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}}),
    ] {
        write!(socket, "data: {event}\n\n").unwrap();
    }
}
fn no_more_requests(provider: &TcpListener) {
    assert_eq!(provider.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
}

#[test]
fn reopened_home_continues_the_conversation_and_replays_only_the_matching_operation() {
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    let (provider, host, home, mut send) = setup(root);
    let mut first = exchange(root, &send);
    let (socket, body) = request(&provider, &mut first);
    assert_eq!(body["input"][0]["content"][0]["text"], "remember cobalt");
    respond(socket, "saved the color");
    let answer = receive(first).unwrap();
    assert_eq!(answer["panel"], "send");
    assert_eq!(answer["data"]["reply"], "saved the color");
    drop(host);

    let _host = serve(root, &provider);
    assert_eq!(call(root, &home)["data"]["id"], send["session"]);
    assert_eq!(call(root, &send)["data"]["reply"], "saved the color");
    send["text"] = json!("what color?");
    assert_eq!(call(root, &send)["error"], "operation_conflict");
    no_more_requests(&provider);
    send["op"] = json!("b".repeat(32));
    let mut second = exchange(root, &send);
    let (socket, body) = request(&provider, &mut second);
    assert_eq!(
        body["input"],
        json!([
            {"role":"user","content":[{"type":"input_text","text":"remember cobalt"}]},
            // An answer goes back as an item, as the reference sends it (W5B-K19).
            {"type":"message","role":"assistant","status":"completed","id":"msg_waing_1",
             "content":[{"type":"output_text","text":"saved the color","annotations":[]}]},
            {"role":"user","content":[{"type":"input_text","text":"what color?"}]}
        ])
    );
    respond(socket, "cobalt");
    assert_eq!(receive(second).unwrap()["data"]["reply"], "cobalt");
    no_more_requests(&provider);
}

#[test]
fn losing_the_exchange_helper_after_dispatch_does_not_send_twice() {
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    let (provider, _host, _, send) = setup(root);
    let mut first = exchange(root, &send);
    let (socket, _) = request(&provider, &mut first);
    drop(first);
    respond(socket, "only once");
    let end = Instant::now() + WAIT;
    loop {
        let observed = call(root, &send);
        if observed["error"] != "session_busy" {
            assert_eq!(observed["data"]["reply"], "only once", "{observed}");
            break;
        }
        assert!(Instant::now() < end);
        thread::sleep(Duration::from_millis(20));
    }
    no_more_requests(&provider);
}

#[test]
fn a_different_bot_cannot_read_or_replace_a_settled_home_turn() {
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    let (provider, _host, _, mut send) = setup(root);
    let mut first = exchange(root, &send);
    let (socket, _) = request(&provider, &mut first);
    respond(socket, "private answer");
    assert_eq!(receive(first).unwrap()["data"]["reply"], "private answer");

    let created = call(
        root,
        &json!({"major":1,"action":"bots.create","target":"local",
        "operation_id":"create_two","expected_revision":1,"name":"Other"}),
    );
    let other = created["view"]["bot"]["id"].as_str().unwrap();
    send["bot"] = json!(other);
    let refused = call(root, &send);
    assert!(refused["error"].is_string(), "{refused}");
    assert!(!refused.to_string().contains("private answer"));
    no_more_requests(&provider);
}

#[test]
fn a_dropped_http_response_never_becomes_a_second_provider_call() {
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    let (provider, host, _, send) = setup(root);
    let mut first = exchange(root, &send);
    let (socket, _) = request(&provider, &mut first);
    drop(socket);
    assert_eq!(receive(first).unwrap()["error"], "provider_error");
    drop(host);
    let _host = serve(root, &provider);
    assert_eq!(call(root, &send)["error"], "provider_error");
    no_more_requests(&provider);
}

#[test]
fn a_secret_like_result_is_redacted_before_display_replay_and_chat_storage() {
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    let (provider, host, _, send) = setup(root);
    let mut first = exchange(root, &send);
    let (socket, _) = request(&provider, &mut first);
    let sensitive = "api_key=synthetic-reply-only";
    respond(socket, sensitive);
    assert_eq!(receive(first).unwrap()["data"]["reply"], "[redacted]");
    assert_eq!(call(root, &send)["data"]["reply"], "[redacted]");
    no_more_requests(&provider);
    drop(host);
    let h = waing_bots_host::open(root).unwrap();
    let rows = h
        .chats(
            send["bot"].as_str().unwrap(),
            waing_bots_host::turns::Audience::Owner,
        )
        .messages(send["session"].as_str().unwrap())
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert!(!rows[0].result.as_deref().unwrap().contains(sensitive));
}

#[test]
fn a_pre_admission_claim_can_only_resume_after_confirmation_with_its_original_operation() {
    use waing_bots_host::{
        supervisor::Supervisor,
        turns::{Audience, Card},
    };
    use waing_host::openai::OpenAi;
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    let root = dir.path();
    let (provider, host, mut detail, send) = setup(root);
    drop(host);
    {
        let h = waing_bots_host::open(root).unwrap();
        let actor = waing_bots_wire::Actor {
            bot: send["bot"].as_str().unwrap().into(),
            host: "local".into(),
            origin: "terminal".into(),
            tenant: "local".into(),
            person: "owner".into(),
            role: "owner".into(),
            grant_revision: 0,
            policy_revision: 0,
        };
        let chats = h.chats(&actor.bot, Audience::Owner);
        let session = send["session"].as_str().unwrap();
        let client = OpenAi::loopback("gpt-5.4", provider.local_addr().unwrap().port())
            .unwrap()
            .with_max_retries(0);
        let sup = Supervisor::openai(&h, client).unwrap();
        let (_, mut child) = sup
            .launch_chat(
                &Path::new(HOST).with_file_name("waing-runner"),
                &actor,
                session,
            )
            .unwrap();
        let card = Card {
            id: send["op"].as_str().unwrap(),
            text: send["text"].as_str().unwrap(),
            sender: "owner",
            ..Default::default()
        };
        chats.enqueue(session, &card, false, false).unwrap();
        assert!(chats.claim(session, card.id).unwrap().is_some());
        child.kill().unwrap();
        child.wait().unwrap();
    }
    let _host = serve(root, &provider);
    detail["panel"] = json!("detail");
    let row = call(root, &detail)["data"]["chats"][0].clone();
    assert_eq!(row["resume"], send["op"]);
    no_more_requests(&provider);
    let mut resume = detail.clone();
    resume["panel"] = json!("resume");
    resume["session"] = send["session"].clone();
    resume["op"] = row["resume"].clone();
    let mut first = exchange(root, &resume);
    let (socket, _) = request(&provider, &mut first);
    respond(socket, "resumed once");
    assert_eq!(receive(first).unwrap()["data"]["reply"], "resumed once");
    assert!(
        call(root, &detail)["data"]["chats"][0]
            .get("resume")
            .is_none()
    );
    assert!(call(root, &resume)["error"].is_string());
    no_more_requests(&provider);
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
