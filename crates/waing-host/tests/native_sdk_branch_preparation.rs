//! Exercise saved-session branch preparation through the SDK's native Responses binding.
#![cfg(any(target_os = "linux", target_os = "macos"))]

use serde_json::{Value, json};
use std::{
    ffi::{c_int, c_short},
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, TcpListener, TcpStream},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering::SeqCst},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use waing_host::compaction::{BranchPlan, BranchPlanError, Failure};
use waing_host::{
    BranchPreparationError, BranchSummaryOptions, Config, Sdk, SessionId, SessionKey, SessionSpec,
    models::Model, openai::OpenAi, sessions,
};

const MODEL: &str = "gpt-5.4";
const SESSION_ID: &str = "sibling-fixture";
const ROOT: &str = "11111111";
const DESTINATION: &str = "22222222";
const SOURCE: &str = "33333333";
const SUMMARY: &str = "The departed branch recorded its result.";
const FAILURE: &str = "OpenAI response failed";
const IO_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_BYTES: usize = 16 * 1024;
const POLLIN: c_short = 1;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

#[cfg(target_os = "linux")]
type Nfds = std::ffi::c_ulong;
#[cfg(target_os = "macos")]
type Nfds = std::ffi::c_uint;

unsafe extern "C" {
    fn poll(fds: *mut PollFd, count: Nfds, timeout_ms: c_int) -> c_int;
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        return Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Responses fixture deadline",
        ));
    }
    Ok(left)
}

fn capture_responses(
    listener: &TcpListener,
    completion: &UnixStream,
    body: &str,
    deadline: Instant,
) -> io::Result<Vec<Value>> {
    listener.set_nonblocking(true)?;
    let mut fds = [
        PollFd {
            fd: listener.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
        PollFd {
            fd: completion.as_raw_fd(),
            events: POLLIN,
            revents: 0,
        },
    ];
    let mut requests = Vec::new();
    loop {
        let millis = remaining(deadline)?.as_nanos().div_ceil(1_000_000);
        let timeout_ms = c_int::try_from(millis).unwrap_or(c_int::MAX);
        // SAFETY: two writable pollfd records and their borrowed sockets live
        // throughout the blocking readiness wait.
        let ready = unsafe { poll(fds.as_mut_ptr(), 2, timeout_ms) };
        if ready < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if ready == 0 {
            continue;
        }
        remaining(deadline)?;
        if fds[0].revents != 0 {
            match listener.accept() {
                Ok((socket, _)) => {
                    socket.set_nonblocking(false)?;
                    let mut socket = DeadlineSocket { socket, deadline };
                    requests.push(read_request(&mut socket)?);
                    write!(
                        socket,
                        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len(),
                    )?;
                    // Drain any queued SDK requests before honoring completion.
                    continue;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                Err(error) => return Err(error),
            }
        }
        // The client closes its endpoint on return or panic. A missing close
        // still leaves the absolute deadline as a backstop.
        if fds[1].revents != 0 {
            return Ok(requests);
        }
    }
}

struct DeadlineSocket {
    socket: TcpStream,
    deadline: Instant,
}

impl Read for DeadlineSocket {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        self.socket
            .set_read_timeout(Some(remaining(self.deadline)?))?;
        self.socket.read(buffer)
    }
}

impl Write for DeadlineSocket {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        self.socket
            .set_write_timeout(Some(remaining(self.deadline)?))?;
        self.socket.write(buffer)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, SeqCst);
    }
}

fn read_request(socket: &mut DeadlineSocket) -> io::Result<Value> {
    let mut reader = BufReader::new(socket.take(MAX_REQUEST_BYTES as u64));
    let mut line = String::new();
    reader.read_line(&mut line)?;
    assert_eq!(line, "POST /v1/responses HTTP/1.1\r\n");
    let mut length = None;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "Responses request headers",
            ));
        }
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            length = Some(value.trim().parse::<usize>().map_err(io::Error::other)?);
        }
    }
    let length = length
        .filter(|length| *length <= MAX_REQUEST_BYTES)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Responses request content length",
            )
        })?;
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes)?;
    serde_json::from_slice(&bytes).map_err(io::Error::other)
}

fn expected_sibling_request() -> Value {
    // Reuse the captured Python template and system prompt. The sibling oracle
    // has no focus and only the departing answer in its conversation.
    let oracle: Value =
        serde_json::from_str(include_str!("fixtures/branch_composition.json")).unwrap();
    let reference = &oracle["summary_requests"][0];
    let (_, instructions) = reference["messages"][0]["text"]
        .as_str()
        .unwrap()
        .split_once("\n</conversation>\n\n")
        .unwrap();
    let instructions = instructions
        .strip_suffix("\n\nAdditional focus: Record the detour's result.")
        .unwrap();
    json!({
        "model": MODEL,
        "input": [
            {"role":"developer", "content":reference["system"]},
            {"role":"user", "content":[{
                "type":"input_text",
                "text":format!("<conversation>\n[Assistant]: Departing answer.\n</conversation>\n\n{instructions}"),
            }]},
        ],
        "stream": true, "store": false, "max_output_tokens": 2048,
        "reasoning": {"effort":"none"},
    })
}

fn assert_native_preparation(
    events: &[Value],
    check: impl for<'a> FnOnce(Result<BranchPlan<'a>, BranchPreparationError>) + Send + 'static,
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("session.jsonl");
    let row = |id: &str, parent: Option<&str>, role: &str, content: Value| {
        json!({"type":"message", "id":id, "parentId":parent, "message":{
            "role":role, "content":content, "model":"faux-model", "timestamp":1,
        }})
    };
    let rows = [
        json!({"type":"session", "version":3, "id":SESSION_ID, "cwd":"."}),
        row(ROOT, None, "user", json!("Base question.")),
        row(
            DESTINATION,
            Some(ROOT),
            "assistant",
            json!([{"type":"text","text":"Sibling answer."}]),
        ),
        row(
            SOURCE,
            Some(ROOT),
            "assistant",
            json!([{"type":"text","text":"Departing answer."}]),
        ),
    ];
    let before: String = rows.iter().map(|row| format!("{row}\n")).collect();
    fs::write(&path, &before).unwrap();
    let snapshot = sessions::Session::read(&path).unwrap();
    assert_eq!(snapshot.leaf.as_deref(), Some(SOURCE));
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let session = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new(SESSION_ID).unwrap(),
            generation: 1,
        }))
        .unwrap();

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let client = OpenAi::loopback(MODEL, listener.local_addr().unwrap().port()).unwrap();
    let body: String = events
        .iter()
        .map(|event| format!("data: {event}\n\n"))
        .collect();
    let (completion, worker_completion) = UnixStream::pair().unwrap();
    let (settled, result) = mpsc::channel();
    let cancel = CancelOnDrop(Arc::new(AtomicBool::new(false)));
    let worker_cancel = Arc::clone(&cancel.0);
    let deadline = Instant::now() + IO_TIMEOUT;
    drop(thread::spawn(move || {
        let _completion = worker_completion;
        let _directory = dir;
        let active = Model {
            context_window: 272_000,
            max_tokens: 8192,
            ..Model::new("openai", client.binding().0)
        };
        let prepared = session.prepare_branch_summary(
            &snapshot,
            DESTINATION,
            (&active, &client),
            BranchSummaryOptions::default(),
            &worker_cancel,
        );
        assert_eq!(fs::read(&path).unwrap(), before.as_bytes());
        assert_eq!(
            sessions::Session::read(&path).unwrap().leaf.as_deref(),
            Some(SOURCE)
        );
        assert_eq!(snapshot.leaf.as_deref(), Some(SOURCE));
        assert_eq!(snapshot.entries.as_slice(), &rows[1..]);
        check(prepared);
        let _ = settled.send(());
    }));

    let requests = capture_responses(&listener, &completion, &body, deadline)
        .expect("capture all native Responses requests before the fixture deadline");
    assert_eq!(requests, [expected_sibling_request()]);
    result
        .recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .expect("SDK assertions must settle before the fixture deadline");
}

#[test]
fn responses_fixture_bounds_absent_or_partial_requests() {
    for partial in [
        None,
        Some("POST /v1/responses HTTP/1.1\r\nContent-Length: 8\r\n\r\n{"),
    ] {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let (completion, worker) = UnixStream::pair().unwrap();
        let _connection = partial.map(|request| {
            let mut socket =
                TcpStream::connect_timeout(&listener.local_addr().unwrap(), IO_TIMEOUT).unwrap();
            socket.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
            socket.write_all(request.as_bytes()).unwrap();
            socket
        });
        let deadline = Instant::now() + Duration::from_millis(100);
        let result = capture_responses(&listener, &completion, "", deadline);
        assert!(matches!(
            result.unwrap_err().kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        drop(worker);
    }

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (completion, worker) = UnixStream::pair().unwrap();
    drop(worker);
    let deadline = Instant::now() + IO_TIMEOUT;
    assert!(
        capture_responses(&listener, &completion, "", deadline)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn native_responses_prepares_sibling_summary_on_the_active_model() {
    let events = [
        json!({"type":"response.output_item.added", "output_index":0, "item":{"type":"message"}}),
        json!({"type":"response.output_text.delta", "output_index":0, "delta":SUMMARY}),
        json!({"type":"response.completed", "response":{"status":"completed", "output":[
            {"type":"message", "role":"assistant", "content":[{"type":"output_text", "text":SUMMARY}]}
        ]}}),
    ];
    assert_native_preparation(&events, |prepared| {
        let BranchPlan::Move(candidate) = prepared.unwrap() else {
            panic!("a sibling destination must yield a branch candidate");
        };
        assert_eq!(candidate.old_leaf, Some(SOURCE));
        assert_eq!(candidate.target, DESTINATION);
        assert_eq!(candidate.parent, Some(DESTINATION));
        assert_eq!(candidate.editor, None);
        let [departing] = candidate.departing.as_slice() else {
            panic!("expected one departing row");
        };
        assert_eq!(departing["id"], SOURCE);
        assert_eq!(
            candidate.append,
            Some(json!({
                "type":"branch_summary", "fromId":DESTINATION, "parentId":DESTINATION,
                "summary":format!("The user explored a different conversation branch before returning here.\nSummary of that exploration:\n\n{SUMMARY}"),
                "details":{"readFiles":[], "modifiedFiles":[]}, "fromHook":false,
            })),
        );
    });
}

#[test]
fn native_responses_failure_preserves_sibling_source() {
    let events = [json!({"type":"response.failed", "response":{
        "status":"failed", "error":{"message":FAILURE},
    }})];
    assert_native_preparation(&events, |prepared| {
        assert_eq!(
            prepared,
            Err(BranchPreparationError::Plan(BranchPlanError::Summary(
                Failure::Unavailable(FAILURE.into())
            )))
        );
    });
}
