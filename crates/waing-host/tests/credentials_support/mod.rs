//! Offline doubles for credential tests. The fake provider is a real HTTP server on
//! 127.0.0.1; the client below speaks plain HTTP to 127.0.0.1 only and refuses
//! every other host, so no test can reach a real provider.
#![allow(dead_code)]
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use waing_host::credentials::*;

/// Every secret a fake hands out starts with this. The hygiene test greps for it.
pub const MARK: &str = "MARKER-SECRET";

#[derive(Clone, Debug)]
pub struct Hit {
    pub method: String,
    pub path: String,
    pub headers: Vec<(String, String)>,
    pub body: String,
}
impl Hit {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }
    pub fn form(&self) -> Vec<(String, String)> {
        self.body
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (decode(k), decode(v))
            })
            .collect()
    }
    pub fn field(&self, name: &str) -> Option<String> {
        if self.header("content-type") == Some("application/json") {
            return self.json()[name].as_str().map(str::to_owned);
        }
        self.form()
            .into_iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v)
    }
}
pub fn decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' if i + 2 < b.len() => {
                out.push(u8::from_str_radix(&s[i + 1..i + 3], 16).unwrap());
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).unwrap()
}

type Route = dyn Fn(&Hit, usize) -> (u16, String) + Send + Sync;
pub struct Fake {
    port: u16,
    hits: Arc<Mutex<Vec<Hit>>>,
}
impl Fake {
    /// `route` gets the request and how many earlier requests had the same path.
    pub fn start(route: impl Fn(&Hit, usize) -> (u16, String) + Send + Sync + 'static) -> Fake {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = Arc::new(Mutex::new(Vec::new()));
        let route: Arc<Route> = Arc::new(route);
        let seen = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let (route, seen) = (route.clone(), seen.clone());
                std::thread::spawn(move || serve(stream, &*route, &seen));
            }
        });
        Fake { port, hits }
    }
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }
    pub fn hits(&self) -> Vec<Hit> {
        self.hits.lock().unwrap().clone()
    }
    pub fn count(&self, path: &str) -> usize {
        self.hits().iter().filter(|h| h.path == path).count()
    }
    /// Endpoints with every provider URL on this fake and an ephemeral callback.
    pub fn endpoints(&self) -> Endpoints {
        Endpoints {
            openai_auth: self.url(),
            anthropic_authorize: format!("{}/anthropic/authorize", self.url()),
            anthropic_token: format!("{}/anthropic/token", self.url()),
            github: Some(self.url()),
            github_api: Some(format!("{}/api", self.url())),
            copilot_api: Some(format!("{}/copilot", self.url())),
            callback_host: "127.0.0.1".into(),
            codex_callback_port: 0,
            anthropic_callback_port: 0,
            callback_wait_ms: 2_000,
        }
    }
}
type RawRequest = (String, Vec<(String, String)>, Vec<u8>);
fn read_request(stream: &mut TcpStream) -> Option<RawRequest> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..end]).to_string();
    let mut lines = head.split("\r\n");
    let start = lines.next()?.to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let len = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = buf[end..].to_vec();
    while body.len() < len {
        let n = stream.read(&mut chunk).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }
    Some((start, headers, body))
}
fn serve(mut stream: TcpStream, route: &Route, seen: &Mutex<Vec<Hit>>) {
    let Some((start, headers, body)) = read_request(&mut stream) else {
        return;
    };
    let mut parts = start.split(' ');
    let method = parts.next().unwrap_or_default().to_owned();
    let path = parts.next().unwrap_or_default().to_owned();
    let hit = Hit {
        method,
        path,
        headers,
        body: String::from_utf8_lossy(&body).into(),
    };
    let prior = {
        let mut seen = seen.lock().unwrap();
        let prior = seen.iter().filter(|h| h.path == hit.path).count();
        seen.push(hit.clone());
        prior
    };
    record_generated_secret(&hit);
    let (status, text) = route(&hit, prior);
    let reply = format!(
        "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(reply.as_bytes());
}

/// Engine-generated secrets (Codex PKCE verifiers) carry no marker, so the fake
/// appends each one it receives to `CRED_SECRETS_FILE` for the hygiene test.
fn record_generated_secret(hit: &Hit) {
    let Ok(path) = std::env::var("CRED_SECRETS_FILE") else {
        return;
    };
    if hit.path != "/oauth/token" {
        return;
    }
    if let Some(v) = hit.field("code_verifier").filter(|v| !v.starts_with(MARK)) {
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .unwrap();
        writeln!(f, "{v}").unwrap();
    }
}

/// Plain HTTP to 127.0.0.1 only. Any other URL is recorded and refused before a
/// socket is opened. Prints each request's and response's `Debug` form so the
/// hygiene test sees what a logging transport would show.
#[derive(Default)]
pub struct Loopback {
    pub refused: Mutex<Vec<String>>,
    pub sent: Mutex<Vec<String>>,
}
impl Http for Loopback {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportFailed> {
        println!("transport {request:?}");
        let Some(rest) = request.url.strip_prefix("http://127.0.0.1:") else {
            self.refused.lock().unwrap().push(request.url.clone());
            return Err(TransportFailed);
        };
        self.sent.lock().unwrap().push(request.url.clone());
        let (port, path) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let path = if path.is_empty() { "/" } else { path };
        let mut stream = TcpStream::connect(("127.0.0.1", port.parse::<u16>().unwrap()))
            .map_err(|_| TransportFailed)?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let method = match request.method {
            Method::Get => "GET",
            Method::Post => "POST",
        };
        let mut head = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nContent-Length: {}\r\n",
            request.body.len()
        );
        for (k, v) in &request.headers {
            head.push_str(&format!("{k}: {v}\r\n"));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .map_err(|_| TransportFailed)?;
        stream
            .write_all(&request.body)
            .map_err(|_| TransportFailed)?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw).map_err(|_| TransportFailed)?;
        let end = raw
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .ok_or(TransportFailed)?;
        let status = String::from_utf8_lossy(&raw[..end])
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .ok_or(TransportFailed)?;
        let response = HttpResponse {
            status,
            headers: vec![],
            body: raw[end + 4..].to_vec(),
        };
        println!("transport {response:?}");
        Ok(response)
    }
}

/// Virtual time: `sleep_ms` advances `now` and is recorded.
pub struct FakeClock {
    pub now: AtomicU64,
    pub sleeps: Mutex<Vec<u64>>,
}
pub const NOW: u64 = 1_900_000_000_000;
impl FakeClock {
    pub fn new() -> Self {
        Self {
            now: AtomicU64::new(NOW),
            sleeps: Mutex::new(Vec::new()),
        }
    }
    pub fn sleeps(&self) -> Vec<u64> {
        self.sleeps.lock().unwrap().clone()
    }
}
impl Clock for FakeClock {
    fn now_ms(&self) -> u64 {
        self.now.load(Ordering::SeqCst)
    }
    fn sleep_ms(&self, ms: u64) {
        self.sleeps.lock().unwrap().push(ms);
        self.now.fetch_add(ms, Ordering::SeqCst);
    }
}

/// What the browser does with the authorize URL.
#[derive(Clone, Copy, PartialEq)]
pub enum Browser {
    /// Never comes back (the paste fallback runs).
    Silent,
    /// Returns the code with the right state.
    Approve,
    /// Returns `error=access_denied` with the right state.
    Deny,
    /// Returns a code with a different state, then nothing.
    WrongState,
    /// Another page sends `error=access_denied` with a different state.
    ForeignDeny,
    /// Local connections stall the listener (one idle, one trickling bytes),
    /// then the browser returns the code.
    StallThenApprove,
}
pub struct Ui {
    pub browser: Browser,
    pub opened: Vec<String>,
    pub codes: Vec<DeviceCode>,
    pub paste: Option<String>,
    pub pasted: usize,
    pub progress: Vec<String>,
    pub cancel: bool,
}
impl Ui {
    pub fn new(browser: Browser) -> Self {
        Self {
            browser,
            opened: Vec::new(),
            codes: Vec::new(),
            paste: None,
            pasted: 0,
            progress: Vec::new(),
            cancel: false,
        }
    }
    pub fn query(&self, name: &str) -> String {
        query(&self.opened[0], name).unwrap()
    }
}
pub fn query(url: &str, name: &str) -> Option<String> {
    let q = url.split_once('?')?.1;
    q.split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == name)
        .map(|(_, v)| decode(v))
}
/// A browser hitting the redirect URI with `query`, as a separate thread.
pub fn visit(redirect: &str, query: String) {
    let rest = redirect.strip_prefix("http://localhost:").unwrap();
    let (port, path) = rest.split_at(rest.find('/').unwrap());
    let (port, path) = (port.parse::<u16>().unwrap(), path.to_owned());
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(50));
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(s, "GET {path}?{query} HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
        let mut page = String::new();
        let _ = s.read_to_string(&mut page);
        println!("callback page {page}");
    });
}
impl SignInUi for Ui {
    fn open_browser(&mut self, url: &str) {
        println!("open {url}");
        self.opened.push(url.to_owned());
        let redirect = query(url, "redirect_uri").unwrap();
        let state = query(url, "state").unwrap();
        let enc = |s: &str| {
            s.replace('%', "%25")
                .replace('&', "%26")
                .replace('+', "%2B")
        };
        match self.browser {
            Browser::Silent => {}
            Browser::Approve => visit(&redirect, format!("code={MARK}-code&state={}", enc(&state))),
            Browser::Deny => visit(
                &redirect,
                format!("error=access_denied&state={}", enc(&state)),
            ),
            Browser::WrongState => visit(&redirect, format!("code={MARK}-code&state=other")),
            Browser::ForeignDeny => visit(&redirect, "error=access_denied&state=other".into()),
            Browser::StallThenApprove => {
                let port = redirect
                    .trim_start_matches("http://localhost:")
                    .split('/')
                    .next()
                    .unwrap()
                    .parse::<u16>()
                    .unwrap();
                std::thread::spawn(move || {
                    let idle = TcpStream::connect(("127.0.0.1", port)).unwrap();
                    std::thread::sleep(Duration::from_secs(8));
                    drop(idle);
                });
                std::thread::spawn(move || {
                    let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) else {
                        return;
                    };
                    for _ in 0..12 {
                        if s.write_all(b"G").is_err() {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                });
                std::thread::sleep(Duration::from_millis(100));
                visit(&redirect, format!("code={MARK}-code&state={}", enc(&state)));
            }
        }
    }
    fn show_device_code(&mut self, code: &DeviceCode) {
        println!("device {code:?}");
        self.codes.push(code.clone());
    }
    fn paste_code(&mut self) -> Option<String> {
        self.pasted += 1;
        self.paste.clone()
    }
    fn progress(&mut self, message: &str) {
        println!("progress {message}");
        self.progress.push(message.to_owned());
    }
    fn cancelled(&self) -> bool {
        self.cancel
    }
}

/// A Codex access token: a JWT carrying the ChatGPT account ID.
pub fn codex_jwt(account: Option<&str>, tag: &str) -> String {
    let b64 = |v: &Value| base64url(v.to_string().as_bytes());
    let claims = match account {
        Some(a) => json!({"https://api.openai.com/auth":{"chatgpt_account_id":a}}),
        None => json!({"sub":"x"}),
    };
    format!(
        "{}.{}.{MARK}-{tag}",
        b64(&json!({"alg":"none"})),
        b64(&claims)
    )
}
pub fn base64url(bytes: &[u8]) -> String {
    const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

/// Print an error the way an app would show it, so the hygiene test sees it.
pub fn shown(e: &Error) -> String {
    let text = format!("{e} / {e:?}");
    println!("error {text}");
    text
}
