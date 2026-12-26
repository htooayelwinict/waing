//! Offline only. Every request goes to a fake on 127.0.0.1 through the loopback
//! framing of each provider, so both providers are checked through the same code.
use super::*;
use std::{ffi::c_char,sync::{OnceLock,atomic::{AtomicBool,Ordering}},time::Duration};
use crate::openai::{OpenAi, anthropic::Anthropic};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::Arc,
    thread::JoinHandle,
    time::Instant,
};

/// Each provider's own loopback request, as its module builds it.
fn framings(port: u16) -> Vec<(&'static str, Request)> {
    let openai = OpenAi::loopback("gpt-5.4", port).unwrap();
    let anthropic = Anthropic::loopback("claude-opus-5-5", port).unwrap();
    vec![
        (
            "openai",
            openai.request(format!("http://127.0.0.1:{port}/v1/responses")),
        ),
        ("anthropic", anthropic.request()),
    ]
}
/// Read one whole request, or None when the client closed first.
fn read_request(socket: &mut TcpStream) -> Option<()> {
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0];
        socket.read_exact(&mut byte).ok()?;
        head.push(byte[0]);
    }
    let length: usize = String::from_utf8(head)
        .ok()?
        .lines()
        .find_map(|l| l.to_lowercase().strip_prefix("content-length: ")?.parse().ok())?;
    socket.read_exact(&mut vec![0; length]).ok()
}
/// Answers each request with the reply, holds the connection open for `hold`, then
/// closes it. Returns the number of whole requests it received.
struct Fake {
    port: u16,
    stop: Arc<AtomicBool>,
    job: JoinHandle<usize>,
}
impl Fake {
    fn new(reply: Vec<u8>, hold: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let done = stop.clone();
        let job = std::thread::spawn(move || {
            let mut count = 0;
            loop {
                let finished = done.load(Ordering::SeqCst);
                match listener.accept() {
                    Ok((mut socket, _)) => {
                        socket.set_nonblocking(false).unwrap();
                        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                        if read_request(&mut socket).is_some() {
                            count += 1;
                            let _ = socket.write_all(&reply);
                            // Hold the connection open until the test has its verdict.
                            let until = Instant::now() + hold;
                            while Instant::now() < until && !done.load(Ordering::SeqCst) {
                                std::thread::sleep(Duration::from_millis(5));
                            }
                        }
                    }
                    Err(_) if finished => return count,
                    Err(_) => std::thread::sleep(Duration::from_millis(2)),
                }
            }
        });
        Self { port, stop, job }
    }
    fn requests(self) -> usize {
        self.stop.store(true, Ordering::SeqCst);
        self.job.join().unwrap()
    }
}
/// Post through each framing. Returns each verdict and the bytes the receiver got.
fn verdicts(reply: &[u8]) -> Vec<(&'static str, Verdict, Vec<u8>)> {
    (0..2)
        .map(|i| {
            let fake = Fake::new(reply.to_vec(), Duration::ZERO);
            let (name, request) = framings(fake.port).swap_remove(i);
            let mut got = vec![];
            let (verdict, _) = post(&request, "{}", &AtomicBool::new(false), &mut |b| {
                got.extend_from_slice(b);
                true
            });
            assert_eq!(fake.requests(), 1, "{name}");
            (name, verdict, got)
        })
        .collect()
}
fn expect(reply: &[u8], expected: Verdict) {
    for (name, verdict, got) in verdicts(reply) {
        let label = format!("{name}: {}", String::from_utf8_lossy(reply));
        assert_eq!(verdict, expected, "{label}");
        // A 200 body streams as it arrives; nothing else is ever delivered.
        if !reply.starts_with(b"HTTP/1.1 200") {
            assert!(got.is_empty(), "{label}: a refusal body was delivered");
        }
    }
}
fn refused(status: u16, retry_after: Option<Duration>) -> Verdict {
    Verdict::Refused {
        status,
        retry_after,
    }
}
const SSE: &str = "data: {\"type\":\"message_stop\"}\n\n";

#[test]
fn a_response_cut_inside_its_headers_is_incomplete() {
    for reply in [
        "HTTP/1.1 429 Too Many Requests\r\n",
        "HTTP/1.1 529 Overloaded\r\nRetry-Aft",
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n",
    ] {
        expect(reply.as_bytes(), Verdict::Incomplete { at: Stage::InHeaders });
    }
}
#[test]
fn a_response_cut_inside_its_body_is_incomplete() {
    for reply in [
        "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 9\r\n\r\npri",
        "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 1\r\nContent-Length: 9\r\n\r\n",
        "HTTP/1.1 529 Overloaded\r\nTransfer-Encoding: chunked\r\n\r\n9\r\npri",
        "HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\ndata: {",
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nff\r\ndata: {",
    ] {
        let verdict = Verdict::Incomplete { at: Stage::InBody };
        expect(reply.as_bytes(), verdict);
        assert!(!verdict.retryable());
        assert_eq!(verdict.resend(), Resend::Unknown);
    }
}
#[test]
fn complete_429_and_529_carry_their_retry_hint() {
    for (status, line) in [(429, "429 Too Many Requests"), (529, "529 Overloaded")] {
        for (headers, hint) in [
            ("", None),
            ("Retry-After: 3\r\n", Some(Duration::from_secs(3))),
            ("retry-after-ms: 1500\r\nRetry-After: 9\r\n", Some(Duration::from_millis(1500))),
            ("Retry-After: Wed, 21 Oct 2026 07:28:00 GMT\r\n", None),
            ("Retry-After: -1\r\n", None),
        ] {
            let verdict = refused(status, hint);
            for body in ["", "{\"type\":\"error\",\"error\":{\"message\":\"private\"}}"] {
                let length = body.len();
                let reply = format!("HTTP/1.1 {line}\r\n{headers}Content-Length: {length}\r\n\r\n{body}");
                expect(reply.as_bytes(), verdict);
            }
            // A body that ends when the connection closes is complete too.
            let reply = format!("HTTP/1.1 {line}\r\n{headers}Connection: close\r\n\r\nprivate");
            expect(reply.as_bytes(), verdict);
            assert!(verdict.retryable());
            assert_eq!(verdict.resend(), Resend::AfterWait);
        }
    }
}
#[test]
fn a_refusal_with_a_body_is_complete_and_never_delivered() {
    for (status, resend) in [
        (400, Resend::Never),
        (401, Resend::Never),
        (403, Resend::Never),
        (302, Resend::Never),
        (500, Resend::Unknown),
        (503, Resend::Unknown),
    ] {
        let reply = format!(
            "HTTP/1.1 {status} Whatever\r\nLocation: /elsewhere\r\nRetry-After: 2\r\nConnection: close\r\n\r\ndata: {{\"private\":\"detail\"}}\n\n"
        );
        let verdict = refused(status, Some(Duration::from_secs(2)));
        expect(reply.as_bytes(), verdict);
        assert_eq!(verdict.resend(), resend, "{status}");
        assert!(!verdict.retryable(), "{status}");
    }
}
#[test]
fn a_large_refusal_read_in_full_is_complete() {
    let reply = format!(
        "HTTP/1.1 429 Too Many Requests\r\nConnection: close\r\n\r\n{}",
        "x".repeat(256 << 10)
    );
    expect(reply.as_bytes(), refused(429, None));
}
#[test]
fn a_refusal_body_that_never_ends_stops_soon() {
    // The headers promise 500 bytes. Three arrive, then nothing until the fake closes.
    let reply = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 500\r\n\r\npri";
    for i in 0..2 {
        let fake = Fake::new(reply.to_vec(), Duration::from_secs(6));
        let (name, mut request) = framings(fake.port).swap_remove(i);
        request.limits.refusal = Duration::from_secs(1);
        let start = Instant::now();
        let (verdict, _) = post(&request, "{}", &AtomicBool::new(false), &mut |_| panic!());
        assert_eq!(verdict, Verdict::Incomplete { at: Stage::InBody }, "{name}");
        assert!(start.elapsed() < Duration::from_secs(4), "{name}: {:?}", start.elapsed());
        assert_eq!(fake.requests(), 1);
    }
}
#[test]
fn the_refusal_wait_is_ten_seconds() {
    for (name, request) in framings(1) {
        assert_eq!(request.limits.refusal, Duration::from_secs(10), "{name}");
    }
    let profile = OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", 1).unwrap();
    let request = profile.request("http://127.0.0.1:1/".into());
    assert_eq!(request.limits.refusal, Duration::from_secs(10));
}
#[test]
fn only_the_first_line_of_a_response_is_its_status() {
    // libcurl reads this later line as an ordinary header. So must the transport,
    // or an answer the provider ran would look like a refusal to send again.
    let reply = format!(
        "HTTP/1.1 200 OK\r\nHTTP/1.1 429 x: y\r\nConnection: close\r\n\r\n{SSE}"
    );
    for (name, verdict, got) in verdicts(reply.as_bytes()) {
        assert_eq!(verdict, Verdict::Answered, "{name}");
        assert_eq!(got, SSE.as_bytes(), "{name}");
    }
}
/// The readings of malformed status lines below were observed with libcurl 8.7.1
/// (`evidence/2026-12-18-wp5b/curl-probe-response-code.txt`). The transport follows
/// whatever the linked libcurl reads, and another version may read such a line
/// differently, so only the probed version is held to the exact verdict.
fn probed() -> bool {
    unsafe extern "C" {
        fn curl_version() -> *const c_char;
    }
    // libcurl rewrites one shared buffer on every call, so it is asked once.
    static PROBED: OnceLock<bool> = OnceLock::new();
    *PROBED.get_or_init(|| {
        // SAFETY: a NUL-terminated string that nothing else reads or writes during
        // this one call.
        let version = unsafe { std::ffi::CStr::from_ptr(curl_version()) };
        version.to_bytes().starts_with(b"libcurl/8.7.1")
    })
}
/// A reply whose status line no specification allows. With the probed libcurl the
/// verdict is `expected` and the receiver gets `body`. With every libcurl, nothing
/// reaches the receiver but the whole body of an answer, and nothing may be sent
/// again unless `expected` says so.
fn odd(reply: &[u8], expected: Verdict, body: &[u8]) {
    odd_or(reply, expected, body, None)
}
/// As `odd`, where another libcurl is known to read the reply as `other`.
fn odd_or(reply: &[u8], expected: Verdict, body: &[u8], other: Option<Verdict>) {
    for (name, verdict, got) in verdicts(reply) {
        let label = format!("{name}: {:?}: {verdict:?}", String::from_utf8_lossy(reply));
        if probed() {
            assert_eq!(verdict, expected, "{label}");
            assert_eq!(got, body, "{label}");
        }
        assert!(got.is_empty() || (verdict == Verdict::Answered && got == body), "{label}");
        assert!(
            !verdict.retryable() || verdict == expected || Some(verdict) == other,
            "{label}"
        );
    }
}
#[test]
fn a_later_line_never_turns_an_answer_into_a_refusal() {
    // libcurl matches the `HTTP/` prefix without regard to case, reads these as a
    // 200 and delivers the body. A header line that looks like a status line must
    // not make that answer a refusal to send again.
    for first in ["http/1.1 200 OK", "Http/1.1 200 OK", "HTTP/1.1 200\x0bOK"] {
        for later in ["HTTP/1.1 429 x: y\r\nRetry-After: 1\r\n", "HTTP/1.1 529 x: y\r\n"] {
            for interim in ["", "HTTP/1.1 100 Continue\r\n\r\n"] {
                let reply = format!("{interim}{first}\r\n{later}Connection: close\r\n\r\n{SSE}");
                odd(reply.as_bytes(), Verdict::Answered, SSE.as_bytes());
            }
        }
    }
    // Trailer lines after the body change nothing either.
    let reply = format!(
        "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nTrailer: X\r\n\r\n{:x}\r\n{SSE}\r\n0\r\nHTTP/1.1 429 x: y\r\nRetry-After: 9\r\n\r\n",
        SSE.len()
    );
    for (name, verdict, got) in verdicts(reply.as_bytes()) {
        assert_eq!(verdict, Verdict::Answered, "{name}");
        assert_eq!(got, SSE.as_bytes(), "{name}");
    }
}
#[test]
fn the_status_is_the_one_libcurl_read() {
    // Whatever libcurl reads is the status of the body it delivers.
    for first in ["http/1.1 200 OK", "Http/1.1 200 OK", "HTTP/1.1 200\x0bOK"] {
        let reply = format!("{first}\r\nConnection: close\r\n\r\n{SSE}");
        odd(reply.as_bytes(), Verdict::Answered, SSE.as_bytes());
    }
    // A refusal libcurl reads as one is a refusal, with its own hint.
    let reply = "HTTP/1.1 429\x0bSlow\r\nHTTP/1.1 200 x: y\r\nRetry-After: 2\r\nContent-Length: 0\r\n\r\n";
    odd(reply.as_bytes(), refused(429, Some(Duration::from_secs(2))), b"");
    // A first line that only resembles a status line is a 200 to libcurl, whatever
    // number it holds (its alias rule). libcurl frames the body, so that is the
    // status: an answer, and never a refusal to send again.
    let reply = "http/1.1 429 Slow\r\nRetry-After: 2\r\nContent-Length: 0\r\n\r\n";
    odd(reply.as_bytes(), Verdict::Answered, b"");
}
#[test]
fn status_lines_libcurl_accepts_are_read() {
    // Every libcurl reads a status line without a reason phrase.
    expect(b"HTTP/1.1 429\r\nContent-Length: 0\r\n\r\n", refused(429, None));
    for reply in [
        "HTTP/1.1 429\nContent-Length: 0\n\n",
        "HTTP/1.1 429  Too Many Requests\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1\t429 Too Many Requests\r\nContent-Length: 0\r\n\r\n",
        "HTTP/1.1 429\x0bToo Many Requests\r\nContent-Length: 0\r\n\r\n",
        "HTTP/2 429\r\nContent-Length: 0\r\n\r\n",
    ] {
        odd(reply.as_bytes(), refused(429, None), b"");
    }
}
#[test]
fn a_status_line_libcurl_rejects_is_never_a_refusal() {
    // libcurl 8.7.1 refuses two spaces before the code ("Unsupported HTTP/1
    // subversion") and reports no status. Neither does the transport.
    // A libcurl older than 8 accepts them, and then it is a complete 429.
    let reply = "HTTP/1.1  429  Too Many Requests\r\nContent-Length: 0\r\n\r\n";
    let rejected = Verdict::Incomplete { at: Stage::BeforeStatus };
    odd_or(reply.as_bytes(), rejected, b"", Some(refused(429, None)));
}
#[test]
fn an_upgrade_nobody_asked_for_is_the_answer() {
    // libcurl keeps reading headers after every 1xx but this one: a 101 it did not
    // ask for is final, and what follows is its body. So it is a complete answer
    // that is not a 200, and the line inside its body is not a status.
    let reply = "HTTP/1.1 101 Switching Protocols\r\n\r\nHTTP/1.1 429 Too Many\r\nContent-Length: 0\r\n\r\n";
    odd(reply.as_bytes(), refused(101, None), b"");
    assert_eq!(refused(101, None).resend(), Resend::Never);
    if !probed() {
        return;
    }
    // A 101 has no length: libcurl reads its body until the peer closes. With no
    // byte at all after it, libcurl reports an empty reply.
    let cut = Verdict::Incomplete { at: Stage::InBody };
    expect(b"HTTP/1.1 101 Switching Protocols\r\n\r\n", cut);
    // A peer that holds the connection open, as a real upgrade would, is not waited
    // for longer than a refusal body is.
    for i in 0..2 {
        let reply = b"HTTP/1.1 101 Switching Protocols\r\nContent-Length: 0\r\n\r\n";
        let fake = Fake::new(reply.to_vec(), Duration::from_secs(6));
        let (name, mut request) = framings(fake.port).swap_remove(i);
        request.limits.refusal = Duration::from_secs(1);
        let start = Instant::now();
        let (verdict, _) = post(&request, "{}", &AtomicBool::new(false), &mut |_| panic!());
        assert_eq!(verdict, cut, "{name}");
        assert!(start.elapsed() < Duration::from_secs(4), "{name}: {:?}", start.elapsed());
        assert_eq!(fake.requests(), 1);
    }
}
#[test]
fn no_answer_at_all_is_incomplete_before_the_status() {
    for reply in ["", "HTTP/1.1 100 Continue\r\n\r\n"] {
        expect(reply.as_bytes(), Verdict::Incomplete { at: Stage::BeforeStatus });
    }
}
#[test]
fn an_interim_response_is_not_the_answer() {
    let reply = "HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 429 Too Many Requests\r\nRetry-After: 4\r\nContent-Length: 0\r\n\r\n";
    expect(reply.as_bytes(), refused(429, Some(Duration::from_secs(4))));
}
#[test]
fn a_complete_answer_is_delivered_in_full() {
    for reply in [
        format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{SSE}", SSE.len()),
        format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{SSE}"),
        format!("HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{SSE}\r\n0\r\n\r\n", SSE.len()),
    ] {
        for (name, verdict, got) in verdicts(reply.as_bytes()) {
            assert_eq!(verdict, Verdict::Answered, "{name}");
            assert_eq!(got, SSE.as_bytes(), "{name}");
            assert_eq!(verdict.resend(), Resend::Never);
        }
    }
}
#[test]
fn nothing_sent_to_a_closed_port() {
    // No unprivileged test can listen on port 1, so nothing can answer there.
    for (name, request) in framings(1) {
        let (verdict, _) = post(&request, "{}", &AtomicBool::new(false), &mut |_| panic!());
        assert_eq!(verdict, Verdict::NotSent, "{name}");
        assert_eq!(verdict.resend(), Resend::Safe);
        assert!(!verdict.retryable());
    }
}
#[test]
fn nothing_sent_when_cancelled_first() {
    let fake = Fake::new(b"HTTP/1.1 200 OK\r\n\r\n".to_vec(), Duration::ZERO);
    for (name, request) in framings(fake.port) {
        let (verdict, _) = post(&request, "{}", &AtomicBool::new(true), &mut |_| panic!());
        assert_eq!(verdict, Verdict::NotSent, "{name}");
    }
    assert_eq!(fake.requests(), 0);
}
#[test]
fn a_receiver_that_stops_reading_is_reported() {
    let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{SSE}");
    for panics in [false, true] {
        for i in 0..2 {
            let fake = Fake::new(reply.clone().into_bytes(), Duration::ZERO);
            let (name, request) = framings(fake.port).swap_remove(i);
            let (verdict, _) = post(&request, "{}", &AtomicBool::new(false), &mut |_| {
                assert!(!panics, "expected by this test");
                false
            });
            assert_eq!(verdict, Verdict::Stopped, "{name} {panics}");
            assert_eq!(verdict.resend(), Resend::Unknown);
            assert_eq!(fake.requests(), 1);
        }
    }
}
#[test]
fn cancelling_during_the_answer_is_reported() {
    let reply = format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{SSE}");
    for i in 0..2 {
        let fake = Fake::new(reply.clone().into_bytes(), Duration::from_secs(3));
        let (name, request) = framings(fake.port).swap_remove(i);
        let abort = AtomicBool::new(false);
        let start = Instant::now();
        let (verdict, _) = post(&request, "{}", &abort, &mut |_| {
            abort.store(true, Ordering::SeqCst);
            true
        });
        assert_eq!(verdict, Verdict::Cancelled, "{name}");
        assert!(start.elapsed() < Duration::from_secs(2), "{name}");
        assert_eq!(fake.requests(), 1);
    }
}

/// Error text is masked where it leaves the crate: the client's own key literally,
/// then the engine's credential patterns.
mod masking {
    use super::*;
    use crate::Message;
    use serde_json::json;

    const ECHO: &str = "abc123echo";
    const KEY: &str = "dummy-test";

    #[test]
    fn a_bearer_credential_in_error_text_is_masked() {
        let text = masked(&format!("OpenAI HTTP 401: Authorization: Bearer {ECHO}"), KEY);
        assert!(text.starts_with("OpenAI HTTP 401"), "{text}");
        assert!(!text.contains(ECHO), "{text}");
    }
    #[test]
    fn the_configured_key_is_masked_whatever_its_shape() {
        // Nothing about this key matches a pattern. Only the client knows it.
        let text = masked("the provider sent hunter2plain back, twice: hunter2plain", "hunter2plain");
        assert_eq!(text, "the provider sent [REDACTED] back, twice: [REDACTED]");
    }
    #[test]
    fn the_key_goes_before_a_pattern_can_split_it() {
        // The `sk-` pattern alone would mask the tail and leave `abc` behind.
        let key = "abcsk-ABCDEFGH12345xyz";
        assert_eq!(masked(&format!("got {key}"), key), "got [REDACTED]");
    }
    #[test]
    fn fixed_error_texts_are_left_as_they_are() {
        for text in [
            "429 status code (no body)",
            "OpenAI API error (429): slow down",
            "529: Overloaded",
            "OpenAI transfer interrupted",
            "OpenAI response failed",
            "OpenAI response withheld",
            "Provider transfer interrupted",
            "Provider response failed",
            "Provider stream truncated",
            "Responses stream ended before a terminal response event",
            "Stream ended without finish_reason",
            "Server disconnected without sending a response.",
            "peer closed connection without sending complete message body (incomplete chunked read)",
            "[Errno 61] Connection refused",
            "timed out",
            "Anthropic transfer interrupted; outcome unknown",
            "Anthropic connection failed; nothing was sent",
            "Anthropic response withheld",
            "Response too large",
            "Cancelled",
            // The only fixed texts with a colon, which the engine's patterns look at.
            "Provider returned error: empty turn",
            "Provider returned error: stream lost a content block",
        ] {
            assert_eq!(masked(text, KEY), text);
            assert_eq!(masked(text, ""), text);
        }
    }
    #[test]
    fn a_key_too_short_to_be_a_secret_rewrites_nothing() {
        // Replacing one would rewrite status numbers and fixed words, which callers
        // read. The engine's `trace_text` draws the same line for text.
        for (text, key) in [
            ("401 status code (no body)", "1"),
            ("401 status code (no body)", "401"),
            ("Anthropic transfer interrupted; outcome unknown", "kno"),
            ("OpenAI transfer interrupted", "a"),
        ] {
            assert_eq!(masked(text, key), text, "{key}");
        }
        assert_eq!(masked("the provider sent abcd back", "abcd"), "the provider sent [REDACTED] back");
    }
    #[test]
    fn openai_and_its_profiles_mask_where_the_message_leaves() {
        // A key that is a word of the fixed text shows the mask at the exit itself:
        // without it this text would read "401 status code (no body)".
        let reply = b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\n\r\n";
        let abort = AtomicBool::new(false);
        for profile in [false, true] {
            let fake = Fake::new(reply.to_vec(), Duration::ZERO);
            let mut client = if profile {
                OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", fake.port).unwrap()
            } else {
                OpenAi::loopback("gpt-5.4", fake.port).unwrap()
            };
            client.bearer = "status".into();
            let message = client.respond(&[user()], &abort, &mut |_| {}).message;
            assert_eq!(message.fields["error_message"], "401 [REDACTED] code (no body)");
            assert_eq!(fake.requests(), 1);
        }
    }
    #[test]
    fn only_the_error_text_of_a_message_is_masked() {
        let mut fields = json!({"content": "hunter2plain", "error_message": "saw hunter2plain"});
        mask_error(fields.as_object_mut().unwrap(), "hunter2plain");
        assert_eq!(fields, json!({"content": "hunter2plain", "error_message": "saw [REDACTED]"}));
    }

    pub(super) fn user() -> Message {
        serde_json::from_value(json!({"role":"user","content":"hello"})).unwrap()
    }
    /// One failed turn through each client, against a fake that sends `reply`.
    pub(super) fn failures(reply: &[u8]) -> Vec<(&'static str, Message)> {
        let abort = AtomicBool::new(false);
        (0..3)
            .map(|i| {
                let fake = Fake::new(reply.to_vec(), Duration::ZERO);
                let (name, message) = match i {
                    0 => {
                        let client = OpenAi::loopback("gpt-5.4", fake.port).unwrap();
                        ("openai", client.respond(&[user()], &abort, &mut |_| {}).message)
                    }
                    1 => {
                        let client =
                            OpenAi::profile_loopback("groq", "llama-3.1-8b-instant", fake.port)
                                .unwrap();
                        ("profile", client.respond(&[user()], &abort, &mut |_| {}).message)
                    }
                    _ => {
                        let client = Anthropic::loopback("claude-opus-5-5", fake.port).unwrap();
                        ("anthropic", client.respond(&[user()], &abort, &mut |_| {}).message)
                    }
                };
                assert_eq!(fake.requests(), 1, "{name}");
                (name, message)
            })
            .collect()
    }
    /// The whole failed message, as it leaves the crate, holds neither credential.
    fn nothing_leaves(reply: &str) {
        for (name, message) in failures(reply.as_bytes()) {
            let all = serde_json::to_string(&message.fields).unwrap();
            assert_eq!(message.fields["stop_reason"], "error", "{name}: {all}");
            assert!(message.fields["error_message"].is_string(), "{name}: {all}");
            assert!(!all.contains(ECHO), "{name} let a bearer credential out: {all}");
            assert!(!all.contains(KEY), "{name} let its own key out: {all}");
        }
    }
    #[test]
    fn a_refusal_that_echoes_a_bearer_header_leaves_masked() {
        let body = format!("{{\"error\":{{\"message\":\"bad header Authorization: Bearer {ECHO}\"}}}}");
        let length = body.len();
        nothing_leaves(&format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {length}\r\n\r\n{body}"
        ));
    }
    #[test]
    fn a_refusal_that_echoes_the_configured_key_leaves_masked() {
        let body = format!("{{\"error\":{{\"message\":\"no such credential {KEY}\"}}}}");
        let length = body.len();
        nothing_leaves(&format!(
            "HTTP/1.1 401 Unauthorized\r\nContent-Length: {length}\r\n\r\n{body}"
        ));
    }
    #[test]
    fn a_stream_error_that_echoes_credentials_leaves_masked() {
        let detail = format!("Authorization: Bearer {ECHO} and {KEY}");
        let events = format!(
            "event: error\ndata: {{\"type\":\"error\",\"message\":\"{detail}\",\"error\":{{\"type\":\"invalid_request_error\",\"message\":\"{detail}\"}}}}\n\n"
        );
        nothing_leaves(&format!("HTTP/1.1 200 OK\r\nConnection: close\r\n\r\n{events}"));
    }
}

/// The engine's rule for counts in plain text, which this crate's masking runs on: a
/// count is not a credential. A JSON number after a count name was always kept.
mod counts {
    use super::*;

    const ECHO: &str = "abc123echo";
    const KEY: &str = "dummy-test";
    const CAP: &str =
        "max_tokens: 4096 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000";

    #[test]
    fn the_output_cap_sentence_keeps_its_numbers() {
        assert_eq!(masked(CAP, KEY), CAP);
        let body = format!("{{\"type\":\"error\",\"error\":{{\"message\":\"{CAP}\"}}}}");
        assert_eq!(masked(&body, KEY), body);
        for text in [
            "max_tokens=4096",
            "\"max_tokens\":4096,\"stream\":true",
            "available_tokens: 10,000",
            "total_tokens: 7\nnext line",
        ] {
            assert_eq!(masked(text, KEY), text);
        }
    }
    #[test]
    fn a_count_name_does_not_excuse_a_value_that_is_not_a_count() {
        for (text, expected) in [
            ("max_tokens: abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens: 4096abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens: 4096-abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens: 4096.abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens: 4096/abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens: 4096:abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens: 4096=abc123echo", "max_tokens: [REDACTED]"),
            ("max_tokens:4096abc123echo next", "max_tokens:[REDACTED] next"),
            ("max_tokens=0x4096abc123echo", "max_tokens=[REDACTED]"),
            ("available_tokens: \"4096\"", "available_tokens: \"[REDACTED]\""),
            ("available_tokens: '4096abc123echo'", "available_tokens: '[REDACTED]'"),
            // Digits of another script are not a count this rule knows.
            ("max_tokens: ４０９６", "max_tokens: [REDACTED]"),
        ] {
            assert_eq!(masked(text, KEY), expected, "{text}");
            assert!(!masked(text, KEY).contains(ECHO), "{text}");
        }
    }
    #[test]
    fn digits_after_any_other_sensitive_name_stay_masked() {
        for name in [
            "token",
            "api_token",
            "access_token",
            "refresh_token",
            // Not in the engine's list of count names, whatever they end with.
            "accessTokens",
            "refreshTokenCount",
            "max_tokens_secret",
            "password",
            "secret",
            "api_key",
        ] {
            for separator in [": ", "=", ":"] {
                let text = format!("{name}{separator}12345678");
                assert_eq!(
                    masked(&text, KEY),
                    format!("{name}{separator}[REDACTED]"),
                    "{text}"
                );
            }
        }
        assert_eq!(masked("Authorization: 12345678", KEY), "Authorization: [REDACTED]");
    }
    #[test]
    fn what_follows_a_kept_count_is_masked_as_before() {
        for (text, expected) in [
            ("max_tokens: 4096 Bearer abc123echo", "max_tokens: 4096 [REDACTED]"),
            ("max_tokens: 4096 sk-ABCDEFGH12345", "max_tokens: 4096 [REDACTED]"),
            ("max_tokens: 4096, token: abc123echo", "max_tokens: 4096, token: [REDACTED]"),
            ("max_tokens: 4096 api_key=abc123echo", "max_tokens: 4096 api_key=[REDACTED]"),
            ("max_tokens: 4096\nAuthorization: Basic abc123echo", "max_tokens: 4096\nAuthorization: [REDACTED]"),
        ] {
            assert_eq!(masked(text, KEY), expected, "{text}");
        }
    }
    /// Not part of the count rule. These record what the engine's patterns do today
    /// with two shapes a provider could send, so a change to them is seen.
    #[test]
    fn a_bare_key_name_is_not_a_credential_name_to_the_engine() {
        assert_eq!(masked("key: 12345678", KEY), "key: 12345678");
    }
    /// In what a provider said, the word `Bearer` after a secret name does not
    /// shield the credential that follows it, and a later name still masks its
    /// own value (review findings S1 and S3).
    #[test]
    fn a_bearer_word_does_not_shield_a_credential_in_provider_text() {
        for text in [
            "Invalid token: Bearer abc123echo is expired",
            "token=bearer abc123echo, retry",
            "secret: BEARER\tabc123echo",
            "token: Bearer\nabc123echo",
            "token: Bearer\u{a0}abc123echo",
            "Bearer abc123echo",
            "{\"error\":\"token: Bearer abc123echo\"}",
            "{\"errors\":[{\"detail\":{\"message\":\"token: \\u0042earer abc123echo\"}}]}",
            // A name after the word keeps masking its own value.
            "token_type: Bearer access_token: eyJhbGciOi.abc123echo",
            "auth_token: Bearer password: abc123echo",
            "token: Bearer Authorization: abc123echo",
            "token: basic Bearer abc123echo",
            "token_type: Bearer access_token=abc123echo",
        ] {
            let shown = refusal_text(None, 401, text.as_bytes(), KEY);
            assert!(shown.starts_with("401: "), "{shown}");
            assert!(!shown.contains(ECHO), "{text}: {shown}");
        }
        assert_eq!(
            refusal_text(None, 401, b"Invalid token: Bearer abc123echo is expired", KEY),
            "401: Invalid token: [REDACTED] [REDACTED] is expired"
        );
        // The word alone, or inside another word, changes nothing.
        for text in ["no bearer", "bearer", "Bearer: none", "forbearance is a virtue"] {
            assert_eq!(refusal_text(None, 401, text.as_bytes(), KEY), format!("401: {text}"));
        }
    }
    /// A body longer than what is kept is cut, perhaps inside the key. No part of a
    /// divided key is shown (review finding S2).
    #[test]
    fn a_key_divided_by_the_cut_is_not_shown_in_part() {
        let key = "synthetic-cut-test-0123456789abcdefghijk";
        for padding in [" ", "\0", "x"] {
            for kept in 1..key.len() {
                // The first `kept` characters of the key are the last bytes kept.
                let mut body = padding.repeat(KEPT - kept);
                body.push_str(key);
                body.push_str(" trailing words");
                let shown = refusal_text(None, 401, &body.as_bytes()[..KEPT], key);
                for size in 4..=kept {
                    assert!(!shown.contains(&key[..size]), "{padding:?} {kept}: {shown}");
                }
            }
        }
        // A body that fits is shown whole, and the key in it is masked.
        let body = format!("{}{key}", " ".repeat(100));
        assert_eq!(refusal_text(None, 401, body.as_bytes(), key), "401: [REDACTED]");
    }
}

/// The provider's own words reach the error text, masked and bounded, in the shape the
/// Python reference writes and the engine's overflow rules read.
mod words {
    use super::{masking::{failures, user}, *};
    use crate::context::is_overflow;

    const KEY: &str = "dummy-test";

    fn reply(status: &str, body: &[u8]) -> Vec<u8> {
        let mut reply =
            format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
        reply.extend_from_slice(body);
        reply
    }
    /// The error text of each client for one refusal.
    fn texts(status: &str, body: &[u8]) -> Vec<(&'static str, String)> {
        failures(&reply(status, body))
            .into_iter()
            .map(|(name, message)| {
                assert_eq!(message.fields["stop_reason"], "error", "{name}");
                let text = message.fields["error_message"].as_str().unwrap().to_owned();
                (name, text)
            })
            .collect()
    }
    /// The reference names the API only for OpenAI's own service.
    fn shaped(name: &str, status: u16, said: &str) -> String {
        if name == "openai" {
            format!("OpenAI API error ({status}): {said}")
        } else {
            format!("{status}: {said}")
        }
    }
    fn says(status: &str, body: &[u8], said: &str) {
        let code = status[..3].parse().unwrap();
        for (name, text) in texts(status, body) {
            assert_eq!(text, shaped(name, code, said), "{name}");
        }
    }

    #[test]
    fn a_refusal_says_what_the_provider_said() {
        let body = r#"{"error":{"message":"The model does not exist","type":"invalid_request_error"}}"#;
        says("404 Not Found", body.as_bytes(), body);
    }
    #[test]
    fn a_json_body_is_written_compactly() {
        // Its names leave in sorted order, not in the provider's.
        says(
            "529 Overloaded",
            b"{\n  \"type\": \"error\",\n  \"error\": {\"type\": \"overloaded_error\", \"message\": \"Overloaded\"}\n}\n",
            r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#,
        );
    }
    #[test]
    fn a_plain_body_is_passed_as_text() {
        says(
            "503 Service Unavailable",
            b"  upstream connect error\n",
            "upstream connect error",
        );
    }
    #[test]
    fn an_empty_refusal_reads_as_the_reference_writes_it() {
        for (status, overflow) in [
            ("400 Bad Request", true),
            ("413 Too Large", true),
            ("401 Unauthorized", false),
            ("500 Error", false),
        ] {
            for body in [&b""[..], b" \r\n ", b"\0\x1b"] {
                for (name, text) in texts(status, body) {
                    assert_eq!(text, format!("{} status code (no body)", &status[..3]), "{name}");
                    assert_eq!(is_overflow(&text), overflow, "{name}: {text}");
                }
            }
        }
    }
    #[test]
    fn the_provider_part_is_bounded() {
        says(
            "500 Error",
            "a".repeat(5_000).as_bytes(),
            &format!("{}... [truncated 1000 chars]", "a".repeat(4_000)),
        );
        // Characters are counted, not bytes.
        says(
            "500 Error",
            "é".repeat(4_001).as_bytes(),
            &format!("{}... [truncated 1 chars]", "é".repeat(4_000)),
        );
        says("500 Error", "é".repeat(4_000).as_bytes(), &"é".repeat(4_000));
    }
    #[test]
    fn a_body_of_any_size_is_a_complete_refusal_with_bounded_text() {
        // Only the first 64 KiB are kept, less a key's length where the cut may have
        // divided a key, so a larger JSON body is shown as text.
        let body = format!("{{\"error\":\"{}\"}}", "b".repeat(300_000));
        for (name, text) in texts("400 Bad Request", body.as_bytes()) {
            let shown = shaped(name, 400, &format!("{}... [truncated ", &body[..4_000]));
            let rest = text.strip_prefix(&shown).unwrap_or_else(|| panic!("{name}: {}", &text[..80]));
            let dropped: usize = rest.strip_suffix(" chars]").unwrap().parse().unwrap();
            assert!((KEPT - 4_000 - 4096..=KEPT - 4_000).contains(&dropped), "{name}: {dropped}");
        }
    }
    #[test]
    fn nothing_in_a_plain_body_can_drive_a_terminal() {
        says(
            "502 Bad Gateway",
            "bad\x1b[31m gateway\x07\r\nline two\tend\u{9b}".as_bytes(),
            "bad [31m gateway  \nline two\tend",
        );
        // In a JSON body the same characters leave escaped.
        says(
            "502 Bad Gateway",
            b"{\"error\":\"bad\\u001b[31m gateway\"}",
            "{\"error\":\"bad\\u001b[31m gateway\"}",
        );
    }
    #[test]
    fn bytes_that_are_not_text_do_not_stop_the_report() {
        says(
            "500 Error",
            b"\xff\xfe bad \xc3",
            "\u{fffd}\u{fffd} bad \u{fffd}",
        );
    }
    #[test]
    fn the_key_is_masked_in_what_the_provider_said() {
        says(
            "401 Unauthorized",
            format!("{{\"error\":{{\"message\":\"no such credential {KEY}\"}}}}").as_bytes(),
            r#"{"error":{"message":"no such credential [REDACTED]"}}"#,
        );
        says(
            "401 Unauthorized",
            format!("no such credential {KEY}, {KEY}").as_bytes(),
            "no such credential [REDACTED], [REDACTED]",
        );
        // As a name, where no pattern looks.
        says(
            "401 Unauthorized",
            format!("{{\"{KEY}\":\"unknown\"}}").as_bytes(),
            r#"{"[REDACTED]":"unknown"}"#,
        );
    }
    #[test]
    fn a_json_field_named_like_a_credential_is_masked_whole() {
        says(
            "403 Forbidden",
            br#"{"error":"denied","credentials":{"user":"bob","pass":"hunter2plain"},"api_key":"abc123echo","max_tokens":4096}"#,
            r#"{"error":"denied","credentials":"[REDACTED]","api_key":"[REDACTED]","max_tokens":4096}"#,
        );
    }
    #[test]
    fn a_key_of_any_length_is_masked_in_the_provider_part_only() {
        let abort = AtomicBool::new(false);
        let fake = Fake::new(reply("401 Unauthorized", b"API says 401 for API"), Duration::ZERO);
        let mut client = OpenAi::loopback("gpt-5.4", fake.port).unwrap();
        client.bearer = "API".into();
        let message = client.respond(&[user()], &abort, &mut |_| {}).message;
        assert_eq!(
            message.fields["error_message"],
            "OpenAI API error (401): [REDACTED] says 401 for [REDACTED]"
        );
        assert_eq!(fake.requests(), 1);

        let fake = Fake::new(reply("401 Unauthorized", b"code 40 or 401"), Duration::ZERO);
        let mut client = Anthropic::loopback("claude-opus-5-5", fake.port).unwrap();
        client.key = "40".into();
        let message = client.respond(&[user()], &abort, &mut |_| {}).message;
        assert_eq!(message.fields["error_message"], "401: code [REDACTED] or [REDACTED]1");
        assert_eq!(fake.requests(), 1);
    }
    #[test]
    fn the_engine_reads_overflow_from_what_leaves() {
        for (status, body, overflow) in [
            (
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 213462 tokens > 200000 maximum"}}"#,
                true,
            ),
            (
                "400 Bad Request",
                r#"{"error":{"message":"Your input exceeds the context window of this model.","type":"invalid_request_error","code":"context_length_exceeded"}}"#,
                true,
            ),
            (
                "413 Payload Too Large",
                r#"{"type":"error","error":{"type":"request_too_large","message":"Request exceeds the maximum size"}}"#,
                true,
            ),
            (
                "429 Too Many Requests",
                r#"{"error":{"message":"Rate limit reached for requests","type":"rate_limit_error"}}"#,
                false,
            ),
            (
                "401 Unauthorized",
                r#"{"error":{"message":"Incorrect API key provided","type":"invalid_request_error"}}"#,
                false,
            ),
            (
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 4096 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000"}}"#,
                false,
            ),
        ] {
            for (name, text) in texts(status, body.as_bytes()) {
                assert_eq!(is_overflow(&text), overflow, "{name}: {text}");
            }
        }
    }
    #[test]
    fn the_output_cap_numbers_leave_with_the_text() {
        let said = "max_tokens: 4096 > context_window: 200000 - input_tokens: 198000 = available_tokens: 2000";
        says("400 Bad Request", said.as_bytes(), said);
        let body = format!("{{\"error\":{{\"message\":\"{said}\"}}}}");
        says("400 Bad Request", body.as_bytes(), &body);
    }
    /// The four refusals Anthropic gave on 2026-12-18 (claude-haiku-5-5), as they came.
    /// The reference reads only the long prompt as an overflow and finds an output size
    /// in none of them.
    #[test]
    fn the_refusals_anthropic_really_gives_keep_their_words_and_their_meaning() {
        use crate::context::available_output;
        for (status, body, said, overflow) in [
            (
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 99999999 > 128000, which is the maximum allowed number of output tokens for claude-haiku-5-5"},"request_id":"req_011Ci9VjD9z7yFTXVRDsQTSJ"}"#,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"max_tokens: 99999999 > 128000, which is the maximum allowed number of output tokens for claude-haiku-5-5"},"request_id":"req_011Ci9VjD9z7yFTXVRDsQTSJ"}"#,
                false,
            ),
            (
                "404 Not Found",
                r#"{"type":"error","error":{"type":"not_found_error","message":"model: no-such-model-x"},"request_id":"req_011Ci9VjFMCNnLpS7ypxivZa"}"#,
                r#"{"type":"error","error":{"type":"not_found_error","message":"model: no-such-model-x"},"request_id":"req_011Ci9VjFMCNnLpS7ypxivZa"}"#,
                false,
            ),
            (
                "401 Unauthorized",
                r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"},"request_id":"req_011Ci9VjHMFZBfx4tv5asFug"}"#,
                r#"{"type":"error","error":{"type":"authentication_error","message":"invalid x-api-key"},"request_id":"req_011Ci9VjHMFZBfx4tv5asFug"}"#,
                false,
            ),
            (
                "400 Bad Request",
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 1200057 tokens > 1000000 maximum"},"request_id":"req_011Ci9VjKn6s4huVkuKYQGQR"}"#,
                r#"{"type":"error","error":{"type":"invalid_request_error","message":"prompt is too long: 1200057 tokens > 1000000 maximum"},"request_id":"req_011Ci9VjKn6s4huVkuKYQGQR"}"#,
                true,
            ),
        ] {
            says(status, body.as_bytes(), said);
            for (name, text) in texts(status, body.as_bytes()) {
                assert_eq!(is_overflow(&text), overflow, "{name}: {text}");
                assert_eq!(available_output(&text), None, "{name}: {text}");
            }
        }
    }
    #[test]
    fn a_refusal_cut_off_in_its_body_says_nothing_of_it() {
        // The reference's words for a body that stopped short (h11), by how the
        // body was to end. Neither holds a word of the retry list, and the
        // typed cut also forbids retries for numeric marker collisions (A22).
        for (reply, said) in [
            (
                &b"HTTP/1.1 400 Bad Request\r\nContent-Length: 100\r\n\r\npartial words"[..],
                "peer closed connection without sending complete message body (received 13 bytes, expected 100)",
            ),
            (
                b"HTTP/1.1 429 Too Many Requests\r\nTransfer-Encoding: chunked\r\n\r\n64\r\npartial words",
                "peer closed connection without sending complete message body (incomplete chunked read)",
            ),
        ] {
            for (name, message) in failures(reply) {
                if name == "anthropic" {
                    assert_eq!(message.fields["error_message"], "Anthropic transfer interrupted; outcome unknown");
                    continue;
                }
                assert_eq!(message.fields["error_message"], said, "{name}");
                assert_eq!(message.fields.get("retryable").and_then(|v| v.as_bool()), Some(false), "{name}");
            }
        }
    }
}

#[test]
fn an_actual_timeout_leaves_the_retry_to_the_driver() {
    let fake = Fake::new(vec![], Duration::from_secs(5));
    let client = OpenAi::loopback("gpt-5.4", fake.port).unwrap();
    let mut request = client.request(format!("http://127.0.0.1:{}/v1/responses", fake.port));
    request.limits.total = 1;
    let (verdict, _, cause) = post_told(
        &request,
        Acceptance::OkOnly,
        "{}",
        &AtomicBool::new(false),
        &mut |_| true,
    );
    assert_eq!(fake.requests(), 1);
    assert_eq!(cause, Cause::TimedOut);
    assert_eq!(cause.text().as_deref(), Some("timed out"));
    assert_eq!(verdict.settled(cause), None);
}

#[test]
fn responses_idle_times_out_before_headers_and_in_a_stalled_body() {
    let response =
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: 200\r\n\ndata: {}\n\n";
    for (reply, stage) in [(&[][..], Stage::BeforeStatus), (&response[..], Stage::InBody)] {
        let fake = Fake::new(reply.to_vec(), Duration::from_secs(10));
        let client = OpenAi::loopback("gpt-5.4", fake.port).unwrap();
        let request = client.request(format!("http://127.0.0.1:{}/v1/responses", fake.port));
        let mut read = Vec::new();
        let (verdict, _, cause) = post_responses_stream(
            &request,
            "{}",
            &AtomicBool::new(false),
            Duration::from_secs(2),
            &mut |part, _| {
                if let Part::Body(bytes) = part {
                    read.extend_from_slice(bytes);
                }
                true
            },
        );
        assert_eq!(fake.requests(), 1);
        assert_eq!(verdict, Verdict::Incomplete { at: stage });
        assert_eq!(cause, Cause::TimedOut);
        assert_eq!(verdict.settled(cause), None);
        let expected: &[u8] = if reply.is_empty() {
            b""
        } else {
            b"data: {}\n\n"
        };
        assert_eq!(read.as_slice(), expected);
    }
}
