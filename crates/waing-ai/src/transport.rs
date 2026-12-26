//! The one HTTP transport for model providers, and the one place that decides what a
//! transfer proved. `http.c` only drives libcurl and reports raw facts; providers
//! supply their URL, headers and limits and map the [`Verdict`] to their own errors.
use std::{
    ffi::{CString, c_char, c_int, c_long, c_void},
    sync::{
        OnceLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Seconds. A zero stall turns the silence limit off.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub connect: c_long,
    pub stall: c_long,
    pub total: c_long,
    /// How long a refusal's body is waited for after its headers end.
    pub refusal: Duration,
}
/// The refusal wait of every provider. A refusal body is read to its end, whatever
/// its size, to prove the answer complete, but it is not waited for longer than this.
pub const REFUSAL: Duration = Duration::from_secs(10);
/// A provider's framing: where to send, its own headers (authentication included)
/// and its limits. The transport adds the headers every provider shares.
pub struct Request {
    pub url: String,
    pub headers: Vec<String>,
    pub limits: Limits,
}
/// Where an answer stopped arriving.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    /// The request may have left; no response line arrived.
    BeforeStatus,
    /// A status arrived, but the headers never ended.
    InHeaders,
    /// The headers ended, but the body did not.
    InBody,
}
/// What one transfer proved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// A complete accepted response: headers ended and the body was read to its end. Every body
    /// byte went to the receiver.
    Answered,
    /// A complete answer with any other status: headers ended and the body was read
    /// to its end. Never delivered to the receiver; `post` returns its first bytes.
    Refused {
        status: u16,
        retry_after: Option<Duration>,
    },
    /// No request byte left this process.
    NotSent,
    /// The answer did not finish. The provider may have acted on the request.
    Incomplete { at: Stage },
    /// The receiver declined more of an accepted answer.
    Stopped,
    /// The caller cancelled during the transfer.
    Cancelled,
}
/// Whether the same request may be sent again.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resend {
    /// Nothing left this process.
    Safe,
    /// The provider said in full that it did not run the request: 429 or 529.
    AfterWait,
    /// A complete answer. Sending again repeats the work or the refusal.
    Never,
    /// The provider may have run it. Never send it again.
    Unknown,
}
impl Verdict {
    pub fn resend(self) -> Resend {
        match self {
            Verdict::NotSent => Resend::Safe,
            Verdict::Refused {
                status: 429 | 529, ..
            } => Resend::AfterWait,
            // A proxy may answer this after the provider already began.
            Verdict::Refused { status: 500.., .. } => Resend::Unknown,
            Verdict::Refused { .. } | Verdict::Answered => Resend::Never,
            Verdict::Incomplete { .. } | Verdict::Stopped | Verdict::Cancelled => Resend::Unknown,
        }
    }
    /// True only for a complete 429 or 529.
    pub fn retryable(self) -> bool {
        self.resend() == Resend::AfterWait
    }
    /// An explicit false takes precedence over the Driver's word match.
    /// A22: a cut is final even when a byte count looks like an HTTP status.
    /// Timeouts can also be incomplete, so the stage alone is insufficient.
    pub fn settled(self, cause: Cause) -> Option<bool> {
        match (self, cause) {
            (Verdict::Refused { status: 400 | 401 | 403, .. }, _)
            | (Verdict::Incomplete { .. }, Cause::Cut { .. }) => Some(false),
            _ => None,
        }
    }
}

/// Why a transfer gave no whole answer. A cut and a timeout may share a stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Cause {
    #[default]
    Unknown,
    /// No connection was made. `errno` is the system's number, or 0.
    Connect { errno: i32 },
    /// The host name did not resolve.
    Resolve,
    Tls,
    /// A limit of this client ran out: connecting, silence, or the whole request.
    TimedOut,
    /// The connection ended early. `body` is how much of a body with a stated
    /// length had arrived, and that length.
    Cut { at: Stage, body: Option<(u64, u64)> },
}
impl Cause {
    /// The words the Python reference shows for this failure: the text of the
    /// httpx exception (`lazy_stream.py` `_push_error`, `str(error)`), which
    /// the retry word list then reads (`session_types.py`
    /// `_RETRYABLE_ERROR_MARKERS`). None: the reference has no fixed words.
    pub fn text(self) -> Option<String> {
        Some(match self {
            Cause::Unknown | Cause::Tls => return None,
            // `[Errno 61] Connection refused`, as Python writes an OSError.
            Cause::Connect { errno } if errno > 0 => {
                let said = std::io::Error::from_raw_os_error(errno).to_string();
                let said = said.split(" (os error").next().unwrap_or(&said);
                format!("[Errno {errno}] {said}")
            }
            // httpx when no address of the host took the connection.
            Cause::Connect { .. } => "All connection attempts failed".into(),
            // socket.gaierror, in the words of each system's resolver.
            Cause::Resolve if cfg!(target_os = "macos") => {
                "[Errno 8] nodename nor servname provided, or not known".into()
            }
            Cause::Resolve => "[Errno -2] Name or service not known".into(),
            Cause::TimedOut => "timed out".into(),
            // h11's two texts for a body that stopped short.
            Cause::Cut { at: Stage::InBody, body } => format!(
                "peer closed connection without sending complete message body ({})",
                match body {
                    Some((got, stated)) => format!("received {got} bytes, expected {stated}"),
                    None => "incomplete chunked read".into(),
                }
            ),
            Cause::Cut { .. } => "Server disconnected without sending a response.".into(),
        })
    }
}

const SHARED: [&str; 3] = [
    "Content-Type: application/json",
    "Accept: text/event-stream",
    "Expect:",
];
// libcurl result codes. http.c fails to build if any of these changes.
const CURLE_OK: c_int = 0;
const CURLE_COULDNT_RESOLVE_HOST: c_int = 6;
const CURLE_COULDNT_CONNECT: c_int = 7;
const CURLE_OPERATION_TIMEDOUT: c_int = 28;
const CURLE_SSL_CONNECT_ERROR: c_int = 35;
const CURLE_PEER_FAILED_VERIFICATION: c_int = 60;
/// Codes that come only from the phases before libcurl writes a request on a fresh
/// connection. This list is the proof; the timer is only an extra check, because
/// libcurl stamps it when the request phase ends, so zero alone proves nothing.
const UNSENT: [c_int; 4] = [
    CURLE_COULDNT_RESOLVE_HOST,
    CURLE_COULDNT_CONNECT,
    CURLE_SSL_CONNECT_ERROR,
    CURLE_PEER_FAILED_VERIFICATION,
];

/// Only protocols verified against Python's stream_recovery._stream_once
/// opt into httpx.is_success. Credential exchanges preserve the actual status.
#[derive(Clone, Copy, Debug, Default)]
pub enum Acceptance {
    #[default]
    OkOnly,
    Success,
}
impl Acceptance {
    pub fn accepts(self, status: u16) -> bool {
        match self {
            Self::OkOnly => status == 200,
            Self::Success => (200..300).contains(&status),
        }
    }

    pub fn for_protocol(protocol: impl Into<super::Protocol>) -> Self {
        match protocol.into() {
            super::Protocol::Chat | super::Protocol::Responses => Self::Success,
            _ => Self::OkOnly,
        }
    }
}

/// What the response's header lines showed.
#[derive(Clone, Copy, Debug, Default)]
struct Head {
    acceptance: Acceptance,
    /// A header line of the response arrived.
    began: bool,
    /// The status libcurl read for this response. Never parsed here: libcurl frames
    /// and delivers the body from its own reading, so no other reading may decide.
    status: Option<u16>,
    /// The blank line that ends the final response's headers arrived.
    ended: bool,
    seconds: Option<Duration>,
    millis: Option<Duration>,
    /// The response said where its body ends: a length, or chunks. Without either
    /// the body ends when the connection closes, so a cut cannot be told from an end.
    framed: bool,
    /// The body's stated length, when the response gave one and no chunks.
    length: Option<u64>,
    chunked: bool,
}
impl Head {
    fn accepted(&self) -> bool {
        self.status.is_some_and(|status| self.acceptance.accepts(status))
    }

    /// One header line, with the status libcurl holds for the response it is part of.
    fn line(&mut self, code: c_long, line: &[u8]) {
        // Trailers after the body never change the answer.
        if self.ended {
            return;
        }
        self.began = true;
        self.status = u16::try_from(code).ok().filter(|&code| code != 0);
        // libcurl's own rule for the line that ends a header block.
        if matches!(line.first(), Some(b'\r' | b'\n')) {
            // libcurl keeps reading headers after every 1xx except a 101 it did not
            // ask for, which is final. No request here asks for an upgrade.
            if self.status.is_some_and(|s| (100..200).contains(&s) && s != 101) {
                // An interim response. The answer is still to come.
                *self = Head {
                    acceptance: self.acceptance,
                    ..Head::default()
                };
            } else {
                self.ended = true;
            }
        } else if let Some(colon) = line.iter().position(|&b| b == b':') {
            let (name, value) = (&line[..colon], &line[colon + 1..]);
            if name.eq_ignore_ascii_case(b"retry-after") {
                self.seconds = number(value).map(Duration::from_secs);
            } else if name.eq_ignore_ascii_case(b"retry-after-ms") {
                self.millis = number(value).map(Duration::from_millis);
            } else if name.eq_ignore_ascii_case(b"content-length") {
                self.framed = true;
                self.length = number(value).filter(|_| !self.chunked);
            } else if name.eq_ignore_ascii_case(b"transfer-encoding") {
                // Chunks end the body; a stated length beside them is not read.
                (self.framed, self.chunked, self.length) = (true, true, None);
            }
        }
    }
    fn retry_after(&self) -> Option<Duration> {
        self.millis.or(self.seconds)
    }
}
/// A plain decimal count. A date or anything else gives no hint.
fn number(value: &[u8]) -> Option<u64> {
    let value = std::str::from_utf8(value).ok()?.trim();
    (!value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()))
        .then(|| value.parse().ok())?
}

/// Everything a transfer showed. The verdict depends on nothing else.
#[derive(Clone, Copy, Debug, Default)]
struct Facts {
    /// libcurl was asked to perform the transfer.
    performed: bool,
    code: c_int,
    /// Microseconds until the request phase ended, or -1 if unknown.
    pretransfer_us: i64,
    head: Head,
    /// The receiver declined more of an accepted body.
    stopped: bool,
    /// The caller's cancellation ended the transfer.
    cancelled: bool,
}
fn classify(f: &Facts) -> Verdict {
    let h = &f.head;
    if !f.performed || (!h.began && f.pretransfer_us == 0 && UNSENT.contains(&f.code)) {
        return Verdict::NotSent;
    }
    if f.code == CURLE_OK && h.ended && !f.stopped && !f.cancelled {
        return match h.status {
            Some(_) if h.accepted() => Verdict::Answered,
            Some(status) => Verdict::Refused {
                status,
                retry_after: h.retry_after(),
            },
            None => Verdict::Incomplete {
                at: Stage::InHeaders,
            },
        };
    }
    if f.cancelled {
        return Verdict::Cancelled;
    }
    if f.stopped {
        return Verdict::Stopped;
    }
    Verdict::Incomplete {
        at: match (h.began, h.ended) {
            (false, _) => Stage::BeforeStatus,
            (true, false) => Stage::InHeaders,
            (true, true) => Stage::InBody,
        },
    }
}

/// Process-wide libcurl setup, once. Older libcurl cannot initialize concurrently.
pub fn initialize() -> Result<(), String> {
    static INIT: OnceLock<c_int> = OnceLock::new();
    // SAFETY: process-wide initialization, once.
    if *INIT.get_or_init(|| unsafe { waing_http_init() }) != 0 {
        return Err("HTTP initialization failed".into());
    }
    Ok(())
}

/// Send one POST and say what it proved. Only a 200 body reaches `receive`; it
/// returns false to stop reading. A panic in it counts as false.
///
/// The bytes returned are what a complete refusal said, up to [`KEPT`]. They are
/// untrusted: only a redacting host formatter may render them. Every other verdict
/// returns none, so a refusal that was cut off says nothing.
pub fn post(
    request: &Request,
    body: &str,
    abort: &AtomicBool,
    receive: &mut dyn FnMut(&[u8]) -> bool,
) -> (Verdict, Vec<u8>) {
    let (verdict, said, _) = post_told(request, Acceptance::OkOnly, body, abort, receive);
    (verdict, said)
}
/// The same, with why a transfer that gave no whole answer failed.
pub fn post_told(
    request: &Request,
    acceptance: Acceptance,
    body: &str,
    abort: &AtomicBool,
    receive: &mut dyn FnMut(&[u8]) -> bool,
) -> (Verdict, Vec<u8>, Cause) {
    post_stream(request, acceptance, body, abort, &mut |part| match part {
        Part::Accepted => true,
        Part::Body(bytes) => receive(bytes),
    })
}

/// A successful header block opens the decoder before the first body byte.
/// Interim headers, refusals and trailers never open it.
pub enum Part<'a> {
    Accepted,
    Body(&'a [u8]),
}

pub fn post_stream(
    request: &Request,
    acceptance: Acceptance,
    body: &str,
    abort: &AtomicBool,
    receive: &mut dyn FnMut(Part<'_>) -> bool,
) -> (Verdict, Vec<u8>, Cause) {
    post_stream_with_idle(request, acceptance, body, abort, None, None, &mut |part, _| {
        receive(part)
    })
}

/// Native Responses may stop after a protocol terminal. The body callback also
/// sees whether the final headers gave libcurl a Content-Length to enforce.
pub fn post_responses_stream(
    request: &Request,
    body: &str,
    abort: &AtomicBool,
    read_idle: Duration,
    receive: &mut dyn FnMut(Part<'_>, bool) -> bool,
) -> (Verdict, Vec<u8>, Cause) {
    post_stream_with_idle(
        request,
        Acceptance::Success,
        body,
        abort,
        Some(read_idle),
        None,
        receive,
    )
}

/// Optional per-call deadline. An unset deadline preserves the stream's
/// existing timing policy. Explicit values can only shorten a total cap.
pub fn post_deadline(request:&Request,acceptance:Acceptance,body:&str,
    abort:&AtomicBool,deadline:Option<Duration>,receive:&mut dyn FnMut(&[u8])->bool)
    ->(Verdict,Vec<u8>,Cause) {
    post_stream_with_idle(request,acceptance,body,abort,None,deadline,&mut |part,_| match part {
        Part::Accepted=>true,
        Part::Body(bytes)=>receive(bytes),
    })
}

pub fn responses_deadline(request:&Request,body:&str,abort:&AtomicBool,
    idle:Duration,deadline:Option<Duration>,receive:&mut dyn FnMut(Part<'_>,bool)->bool)
    ->(Verdict,Vec<u8>,Cause) {
    post_stream_with_idle(request,Acceptance::Success,body,abort,Some(idle),deadline,receive)
}

/// With an idle limit, time transfer inactivity instead of using curl's
/// whole-transfer or minimum-throughput limits.
fn post_stream_with_idle(
    request: &Request,
    acceptance: Acceptance,
    body: &str,
    abort: &AtomicBool,
    read_idle: Option<Duration>,
    deadline: Option<Duration>,
    receive: &mut dyn FnMut(Part<'_>, bool) -> bool,
) -> (Verdict, Vec<u8>, Cause) {
    // A provider's JSON never holds a zero byte.
    if body.contains('\0') {
        return (classify(&Facts::default()), vec![], Cause::Unknown);
    }
    let (verdict, said, _, cause) = transfer(
        request,
        acceptance,
        Some(body.as_bytes()),
        KEPT,
        abort,
        receive,
        None,
        read_idle,
        deadline,
    );
    match verdict {
        Verdict::Refused { .. } => (verdict, said, cause),
        _ => (verdict, vec![], cause),
    }
}
/// One exchange that is not a model call: sign-in and token refresh. A GET when
/// there is no body. The status and the whole body of any complete answer, of at
/// most `most` bytes; `None` when no complete answer arrived or it was larger. A
/// body whose end only the closing of the connection marks is not proven complete,
/// so it is `None` too, unless it is empty.
/// The transport adds no header but the one that turns `Expect` off, sends once
/// and writes nothing anywhere.
pub fn exchange(
    request: &Request,
    body: Option<&[u8]>,
    most: usize,
) -> Option<(u16, Vec<(String, String)>, Vec<u8>)> {
    exchange_controlled(request, body, most, &|| false)
}

/// The same single synchronous exchange with a caller-owned stop condition.
/// Poll on this thread, including while libcurl waits for more data.
pub fn exchange_controlled(
    request: &Request,
    body: Option<&[u8]>,
    most: usize,
    stop: &dyn Fn() -> bool,
) -> Option<(u16, Vec<(String, String)>, Vec<u8>)> {
    let mut answer = vec![];
    let mut receive = |part: Part<'_>, _| {
        let Part::Body(bytes) = part else { return true };
        let fits = answer.len() + bytes.len() <= most;
        if fits {
            answer.extend_from_slice(bytes);
        }
        fits
    };
    // One byte more than allowed is kept, so that too large can be told from full.
    let mut lines = Lines::default();
    let (verdict, said, framed, _) = transfer(
        request,
        Acceptance::OkOnly,
        body,
        most + 1,
        &StopWhen(stop),
        &mut receive,
        Some(&mut lines),
        None,
        None,
    );
    let (status, body) = match verdict {
        Verdict::Answered => (200, answer),
        Verdict::Refused { status, .. } if said.len() <= most => (status, said),
        _ => return None,
    };
    // More header lines than the bound is a failure, never a shorter list.
    (!lines.over && (framed || body.is_empty()) && !stop()).then_some((status, lines.kept, body))
}
/// The final answer's header lines, for a caller that asked for them: names in
/// lower case, values trimmed, in order. At most `Lines::MOST` field lines and
/// `Lines::BYTES` bytes of them, counted whether or not a line is kept; past
/// either, `over` is set and nothing more is kept. The status line is not one.
/// Nothing here is written or formatted anywhere: a line may hold a secret.
#[derive(Default)]
struct Lines {
    kept: Vec<(String, String)>,
    count: usize,
    bytes: usize,
    over: bool,
}
impl Lines {
    const MOST: usize = 100;
    const BYTES: usize = 64 * 1024;
    fn add(&mut self, line: &[u8]) {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(line.len());
        if self.over || self.count > Self::MOST || self.bytes > Self::BYTES {
            self.over = true;
            return;
        }
        let Some(colon) = line.iter().position(|&b| b == b':') else {
            return;
        };
        let token = |b: &u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(b);
        let name = &line[..colon];
        // A line that is no header a program can use is left out.
        let Ok(value) = std::str::from_utf8(&line[colon + 1..]) else {
            return;
        };
        let value = value.trim_matches([' ', '\t', '\r', '\n']);
        if name.is_empty() || !name.iter().all(token) || value.chars().any(char::is_control) {
            return;
        }
        let name = String::from_utf8_lossy(name).to_ascii_lowercase();
        self.kept.push((name, value.to_owned()));
    }
}
trait Cancellation {
    fn cancelled(&self) -> bool;
}
impl Cancellation for AtomicBool {
    fn cancelled(&self) -> bool {
        self.load(Ordering::SeqCst)
    }
}
struct StopWhen<'a>(&'a dyn Fn() -> bool);
impl Cancellation for StopWhen<'_> {
    fn cancelled(&self) -> bool {
        // A host callback must never unwind through a transport callback.
        !contained(|| !(self.0)())
    }
}

fn transfer(
    request: &Request,
    acceptance: Acceptance,
    body: Option<&[u8]>,
    kept: usize,
    abort: &dyn Cancellation,
    receive: &mut dyn FnMut(Part<'_>, bool) -> bool,
    answered: Option<&mut Lines>,
    read_idle: Option<Duration>,
    deadline: Option<Duration>,
) -> (Verdict, Vec<u8>, bool, Cause) {
    let not_sent = (classify(&Facts::default()), vec![], false, Cause::Unknown);
    if abort.cancelled() || initialize().is_err() {
        return not_sent;
    }
    let shared: &[&str] = if answered.is_some() {
        &["Expect:"]
    } else {
        &SHARED
    };
    let lines: Option<Vec<CString>> = header_lines(&request.headers, shared)
        .into_iter()
        .map(|line| CString::new(line).ok())
        .collect();
    let (Some(lines), Ok(url)) = (lines, CString::new(&*request.url)) else {
        return not_sent;
    };
    let Ok(size) = i64::try_from(body.map_or(0, <[u8]>::len)) else {
        return not_sent;
    };
    let pointers: Vec<*const c_char> = lines.iter().map(|line| line.as_ptr()).collect();
    let mut call = Call {
        abort,
        receive,
        head: Head {
            acceptance,
            ..Head::default()
        },
        lines: answered,
        refusal: request.limits.refusal,
        refusing: None,
        said: vec![],
        kept,
        arrived: 0,
        stopped: false,
        cancelled: false,
        read_idle: read_idle.map(|timeout| ReadIdle {
            timeout,
            last_activity: Instant::now(),
            transferred: (0, 0),
            expired: false,
        }),
    };
    let (mut performed, mut pretransfer_us, mut os_errno) = (0, -1, 0);
    let limits = request.limits;
    let (stall, total) = if read_idle.is_some() {
        (0, 0)
    } else {
        (limits.stall, limits.total)
    };
    let cap_ms=total.saturating_mul(1000);
    let total_ms=match deadline {
        None=>cap_ms,
        Some(duration)=>{
            let requested=duration.as_millis().clamp(1,c_long::MAX as u128) as c_long;
            if cap_ms>0 { requested.min(cap_ms) } else { requested }
        }
    };
    // SAFETY: every pointer outlives this synchronous call, and libcurl runs the
    // callbacks serially, on this thread, before it returns.
    let code = unsafe {
        waing_http_send(
            url.as_ptr(),
            pointers.as_ptr(),
            pointers.len(),
            body.map_or(std::ptr::null(), |b| b.as_ptr().cast()),
            size,
            limits.connect,
            stall,
            total_ms,
            (&raw mut call).cast(),
            on_header,
            on_body,
            on_progress,
            &mut performed,
            &mut pretransfer_us,
            &mut os_errno,
        )
    };
    let verdict = classify(&Facts {
        performed: performed != 0,
        code,
        pretransfer_us,
        head: call.head,
        stopped: call.stopped,
        cancelled: call.cancelled,
    });
    let cause = match (code, verdict) {
        (_, Verdict::Answered | Verdict::Refused { .. } | Verdict::Cancelled | Verdict::Stopped) => {
            Cause::Unknown
        }
        (CURLE_OPERATION_TIMEDOUT, _) => Cause::TimedOut,
        _ if call.read_idle.as_ref().is_some_and(|idle| idle.expired) => Cause::TimedOut,
        (CURLE_COULDNT_RESOLVE_HOST, _) => Cause::Resolve,
        (CURLE_COULDNT_CONNECT, _) => Cause::Connect {
            errno: i32::try_from(os_errno).unwrap_or(0),
        },
        (CURLE_SSL_CONNECT_ERROR | CURLE_PEER_FAILED_VERIFICATION, _) => Cause::Tls,
        // libcurl can return success for a status line without the final blank line.
        (_, Verdict::Incomplete { at }) => Cause::Cut {
            at,
            body: call.head.length.map(|stated| (call.arrived, stated)),
        },
        _ => Cause::Unknown,
    };
    (verdict, call.said, call.head.framed, cause)
}

/// The provider's headers, then each shared header the provider did not set
/// itself: libcurl would send both lines of a name given twice.
fn header_lines<'a>(own: &'a [String], shared: &[&'a str]) -> Vec<&'a str> {
    let name = |line: &'a str| line.split([':', ';']).next().unwrap_or(line).trim();
    let taken = |line: &str| own.iter().any(|o| name(o).eq_ignore_ascii_case(line));
    own.iter()
        .map(String::as_str)
        .chain(shared.iter().copied().filter(|line| !taken(name(line))))
        .collect()
}

/// The state of one transfer. It lives on the stack of `post`.
struct Call<'a> {
    abort: &'a dyn Cancellation,
    receive: &'a mut dyn FnMut(Part<'_>, bool) -> bool,
    head: Head,
    /// Where the final answer's header lines go, when the caller wants them.
    lines: Option<&'a mut Lines>,
    /// How long a refusal's body is waited for.
    refusal: Duration,
    /// When the headers of a refusal ended.
    refusing: Option<Instant>,
    /// The first bytes of the body of a refusal, at most `kept`.
    said: Vec<u8>,
    kept: usize,
    /// The bytes of the body that arrived.
    arrived: u64,
    stopped: bool,
    cancelled: bool,
    read_idle: Option<ReadIdle>,
}

struct ReadIdle {
    timeout: Duration,
    last_activity: Instant,
    transferred: (i64, i64),
    expired: bool,
}

impl Call<'_> {
    fn note_activity(&mut self) {
        if let Some(idle) = &mut self.read_idle {
            idle.last_activity = Instant::now();
        }
    }

    /// One step of reading the headers. False ends the transfer as cut off where it
    /// stood: a failure here is not the receiver's doing, so it never reads as stopped.
    fn header(&mut self, read: impl FnOnce(&mut Head)) -> bool {
        let head = &mut self.head;
        if !contained(|| {
            read(head);
            true
        }) {
            return false;
        }
        if self.refusing.is_none() && self.head.ended && !self.head.accepted() {
            self.refusing = Some(Instant::now());
        }
        true
    }
    fn body(&mut self, bytes: &[u8]) -> bool {
        if self.abort.cancelled() {
            self.cancelled = true;
            return false;
        }
        if !self.head.ended {
            return false;
        }
        self.arrived = self.arrived.saturating_add(bytes.len() as u64);
        if !self.head.accepted() {
            // Untrusted. Read to its end to prove the refusal complete; only the
            // first part is kept, for `refusal_text`.
            let room = self.kept - self.said.len();
            self.said.extend_from_slice(&bytes[..bytes.len().min(room)]);
            return true;
        }
        // The final header block owns framing. libcurl verifies completeness
        // in wire units, independent of how it delivers bytes to this callback.
        let length_delimited = self.head.framed && !self.head.chunked;
        let receive = &mut self.receive;
        if !contained(|| receive(Part::Body(bytes), length_delimited)) {
            self.stopped = true;
            return false;
        }
        true
    }
}
/// How much of a refusal's body is kept. The rest is read and dropped.
pub const KEPT: usize = 64 * 1024;
/// Run caller code that must not unwind into C. A panic reads as false. Its payload
/// is leaked, because dropping it could panic again.
pub fn contained(work: impl FnOnce() -> bool) -> bool {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)).unwrap_or_else(|payload| {
        std::mem::forget(payload);
        false
    })
}
type Header = unsafe extern "C" fn(*mut c_void, c_long, *const u8, usize) -> usize;
type Sink = unsafe extern "C" fn(*mut c_void, *const u8, usize) -> usize;
type Progress = unsafe extern "C" fn(*mut c_void, i64, i64) -> c_int;
unsafe extern "C" {
    fn waing_http_init() -> c_int;
    fn waing_http_send(
        url: *const c_char,
        headers: *const *const c_char,
        count: usize,
        body: *const c_char,
        size: i64,
        connect: c_long,
        stall: c_long,
        total_ms: c_long,
        ctx: *mut c_void,
        on_header: Header,
        on_body: Sink,
        on_progress: Progress,
        performed: *mut c_int,
        pretransfer_us: *mut i64,
        os_errno: *mut c_long,
    ) -> c_int;
}
/// # Safety
/// `ctx` is the `Call` that `post` lent to this transfer, and `bytes` has `size`
/// readable bytes for this callback only. `code` is the status libcurl holds for the
/// response this line is part of.
unsafe extern "C" fn on_header(
    ctx: *mut c_void,
    code: c_long,
    bytes: *const u8,
    size: usize,
) -> usize {
    // libcurl never passes an empty line. Nothing is read from one.
    if size == 0 {
        return 0;
    }
    // SAFETY: as documented above.
    let (call, line) = unsafe {
        (
            &mut *ctx.cast::<Call>(),
            std::slice::from_raw_parts(bytes, size),
        )
    };
    // The first line of a response is its status line, never a field line.
    let (status_line, trailer) = (!call.head.began, call.head.ended);
    if call.header(|head| head.line(code, line)) {
        if !trailer && call.head.ended && call.head.accepted() {
            if call.abort.cancelled() {
                call.cancelled = true;
                return 0;
            }
            if !contained(|| (call.receive)(Part::Accepted, false)) {
                call.stopped = true;
                return 0;
            }
        }
        if let Some(lines) = call.lines.as_deref_mut() {
            if !call.head.began {
                // An interim answer ended: its lines are not the answer's.
                *lines = Lines::default();
            } else if !status_line
                && !trailer
                && !matches!(line.first(), Some(b'\r' | b'\n'))
            {
                lines.add(line);
            }
        }
        call.note_activity();
        size
    } else {
        0
    }
}
/// # Safety
/// As for `on_header`.
unsafe extern "C" fn on_body(ctx: *mut c_void, bytes: *const u8, size: usize) -> usize {
    // SAFETY: as documented above. libcurl never passes a null pointer with data.
    let (call, bytes) = unsafe {
        (
            &mut *ctx.cast::<Call>(),
            if size == 0 {
                &[][..]
            } else {
                std::slice::from_raw_parts(bytes, size)
            },
        )
    };
    if call.body(bytes) {
        if !bytes.is_empty() {
            call.note_activity();
        }
        size
    } else {
        0
    }
}
/// # Safety
/// `ctx` is the `Call` that `post` lent to this transfer.
unsafe extern "C" fn on_progress(ctx: *mut c_void, downloaded: i64, uploaded: i64) -> c_int {
    // SAFETY: as documented above.
    let call = unsafe { &mut *ctx.cast::<Call>() };
    if call.abort.cancelled() {
        call.cancelled = true;
        return 1;
    }
    // A refusal body that does not end in time leaves the answer cut off inside its
    // body. That is not a cancellation.
    let wait = call.refusal;
    if call.refusing.is_some_and(|since| since.elapsed() > wait) {
        return 1;
    }
    let Some(idle) = &mut call.read_idle else {
        return 0;
    };
    let transferred = (downloaded, uploaded);
    if transferred != idle.transferred {
        idle.transferred = transferred;
        idle.last_activity = Instant::now();
    }
    idle.expired = idle.last_activity.elapsed() >= idle.timeout;
    c_int::from(idle.expired)
}
#[cfg(test)]
mod tests;
