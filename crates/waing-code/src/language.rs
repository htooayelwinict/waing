//! Language service selection and per-connection JSON-RPC state.
//! The transport owner supplies validated configuration, document snapshots,
//! and decoded frames. Drain the ordered outbox after each operation.
#[cfg(unix)]
mod edits;
#[cfg(unix)]
mod service;
#[cfg(unix)]
pub use service::{MAX_INLINE, ServerConfig, Service, layered, parse, validate};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

pub struct Server<'a> {
    pub name: &'a str,
    pub extensions: &'a [&'a str],
    pub markers: &'a [&'a str],
}

pub fn select<'a>(
    servers: &[Server<'a>],
    workspace: &Path,
    path: &Path,
) -> Result<(&'a str, PathBuf), String> {
    let workspace = workspace.canonicalize().map_err(|e| e.to_string())?;
    let candidate = workspace.join(path);
    let source = match candidate.canonicalize() {
        Ok(path) => path,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let parent = candidate.parent().ok_or_else(|| e.to_string())?;
            parent
                .canonicalize()
                .map_err(|e| e.to_string())?
                .join(candidate.file_name().ok_or_else(|| e.to_string())?)
        }
        Err(e) => return Err(e.to_string()),
    };
    if !source.starts_with(&workspace) {
        return Err("language-service path escapes the workspace".into());
    }
    let suffix = source
        .extension()
        .and_then(|x| x.to_str())
        .map(|x| format!(".{}", x.to_lowercase()))
        .unwrap_or_default();
    let mut best = None;
    for server in servers
        .iter()
        .filter(|s| s.extensions.contains(&suffix.as_str()))
    {
        let root = source
            .ancestors()
            .skip(1)
            .take_while(|p| *p != workspace)
            .find(|p| server.markers.iter().any(|m| p.join(m).exists()))
            .unwrap_or(&workspace);
        if best.is_none_or(|(_, previous): (&str, &Path)| {
            root.components().count() > previous.components().count()
        }) {
            best = Some((server.name, root))
        }
    }
    best.map(|(name, root)| (name, root.to_owned()))
        .ok_or_else(|| {
            format!(
                "no configured language server matches {}",
                if suffix.is_empty() {
                    "<no suffix>"
                } else {
                    &suffix
                }
            )
        })
}

#[derive(Debug, PartialEq)]
pub struct RequestError {
    pub code: Option<i64>,
    pub message: String,
}

struct Pending {
    original: u64,
    generation: u64,
    method: String,
}

struct Document {
    version: u64,
    language: String,
    text: String,
}

fn opening(uri: &str, language: &str, version: u64, text: &str) -> Value {
    json!({
        "textDocument": {"uri": uri, "languageId": language, "version": version, "text": text}
    })
}

fn frame(id: u64, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method,"params":params})
}

#[derive(Default)]
pub struct Session {
    out: Vec<Value>,
    last_id: u64,
    generation: u64,
    pending: HashMap<u64, Pending>,
    documents: BTreeMap<String, Document>,
    shutdown_id: Option<u64>,
}

impl Session {
    pub fn drain(&mut self) -> Vec<Value> {
        std::mem::take(&mut self.out)
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.out
            .push(json!({"jsonrpc":"2.0","method":method,"params":params}));
    }

    pub fn request(&mut self, method: &str, params: Value) -> Option<u64> {
        if self.shutdown_id.is_some() {
            return None;
        }
        self.last_id = self.last_id.checked_add(1)?;
        let id = self.last_id;
        self.out.push(frame(id, method, params));
        self.pending.insert(
            id,
            Pending {
                original: id,
                generation: self.generation,
                method: method.into(),
            },
        );
        Some(id)
    }

    pub fn cancel(&mut self, original: u64) {
        if let Some(id) = self
            .pending
            .iter()
            .find_map(|(&id, p)| (p.original == original).then_some(id))
        {
            self.pending.remove(&id);
            let before = self.out.len();
            self.out.retain(|m| m.get("method").is_none() || m["id"] != id);
            if self.out.len() == before {
                self.notify("$/cancelRequest", json!({"id":id}));
            } else if self.shutdown_id == Some(id) {
                // The shutdown was never written: the session goes on.
                self.shutdown_id = None;
            }
        }
    }

    pub fn sync(&mut self, uri: &str, language: &str, text: &str) {
        if self.shutdown_id.is_some() {
            return;
        }
        if let Some(document) = self.documents.get_mut(uri) {
            if document.text == text {
                return;
            }
            document.version += 1;
            document.text = text.into();
            let version = document.version;
            self.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": {"uri": uri, "version": version},
                    "contentChanges": [{"text": text}]
                }),
            );
            return;
        }
        let document = Document {
            version: 1,
            language: language.into(),
            text: text.into(),
        };
        self.open(uri, &document);
        self.documents.insert(uri.into(), document);
    }

    fn open(&mut self, uri: &str, document: &Document) {
        self.notify(
            "textDocument/didOpen",
            opening(uri, &document.language, document.version, &document.text),
        );
    }

    /// The size of the message that would announce this text after a restart.
    /// A tracked document keeps the language it was opened with.
    #[cfg(unix)]
    fn opening_size(&self, uri: &str, language: &str, text: &str) -> usize {
        let language = self.documents.get(uri).map_or(language, |d| &d.language);
        opening(uri, language, u64::MAX, text).to_string().len()
    }

    /// Announce every tracked document to a replacement server.
    #[cfg(unix)]
    fn reopen(&mut self) {
        let documents = std::mem::take(&mut self.documents);
        for (uri, document) in &documents {
            self.open(uri, document);
        }
        self.documents = documents;
    }

    /// Mark outstanding requests stale while retaining this connection’s ID sequence.
    pub fn advance_generation(&mut self) {
        self.generation += 1;
    }

    /// Settle the request a reply answers, under the caller's ID.
    pub fn receive(&mut self, msg: Value) -> Option<(u64, Result<Value, RequestError>)> {
        if msg.get("method").is_some() {
            return None;
        }
        let id = msg.get("id")?.as_u64()?;
        let p = self.pending.remove(&id)?;
        if self.shutdown_id == Some(id) {
            self.pending.clear();
            self.notify("exit", Value::Null);
            return None;
        }
        if let Some(error) = msg.get("error").filter(|e| e.is_object()) {
            return Some((
                p.original,
                Err(RequestError {
                    code: error["code"].as_i64(),
                    message: error["message"]
                        .as_str()
                        .unwrap_or("unknown error")
                        .chars()
                        .take(1000)
                        .collect(),
                }),
            ));
        }
        // Python manager.py:139-140,231-232: a reply from before the
        // generation moved is refused. The request may have had effects, so
        // it is never sent again here; the caller decides.
        if p.generation != self.generation {
            return Some((
                p.original,
                Err(RequestError {
                    code: None,
                    message: "stale language server generation".into(),
                }),
            ));
        }
        let result = msg.get("result")?;
        if p.method == "initialize" {
            self.notify("initialized", json!({}));
        }
        Some((p.original, Ok(result.clone())))
    }

    pub fn shutdown(&mut self) {
        if self.shutdown_id.is_some() {
            return;
        }
        for uri in std::mem::take(&mut self.documents).into_keys() {
            self.notify("textDocument/didClose", json!({"textDocument":{"uri":uri}}));
        }
        self.shutdown_id = self.request("shutdown", Value::Null);
    }
}

#[cfg(unix)]
use {
    crate::processes::native::Rpc,
    std::{
        collections::VecDeque,
        fs::File,
        io,
        os::unix::ffi::OsStrExt,
        sync::atomic::{AtomicBool, Ordering},
        time::{Duration, Instant},
    },
};

const MAX_FRAME: usize = 4 << 20;

/// The next whole message after `parsed`, or None until more bytes arrive.
/// The read position moves instead of the bytes, so a backlog of small
/// messages is parsed in linear time; the delivered part is dropped once it
/// is the larger half.
fn next_message(buffer: &mut Vec<u8>, parsed: &mut usize) -> Result<Option<Value>, &'static str> {
    let data = &buffer[*parsed..];
    let Some(end) = data.windows(4).position(|s| s == b"\r\n\r\n") else {
        return match data.len() > 8192 {
            true => Err("Oversized LSP header"),
            false => Ok(None),
        };
    };
    if end > 8192 {
        return Err("Oversized LSP header");
    }
    let mut length = None;
    for line in std::str::from_utf8(&data[..end])
        .map_err(|_| "Bad LSP header")?
        .split("\r\n")
    {
        let (key, value) = line.split_once(':').ok_or("Bad LSP header")?;
        if key.eq_ignore_ascii_case("content-length") {
            if length.is_some() {
                return Err("Duplicate LSP length");
            }
            length = Some(value.trim().parse::<usize>().map_err(|_| "Bad LSP length")?);
        }
    }
    let size = length.filter(|n| *n <= MAX_FRAME).ok_or("Invalid LSP length")?;
    let total = end + 4 + size;
    if data.len() < total {
        return Ok(None);
    }
    let msg: Value = serde_json::from_slice(&data[end + 4..total]).map_err(|_| "Bad LSP response")?;
    *parsed += total;
    if *parsed == buffer.len() {
        buffer.clear();
        *parsed = 0;
    } else if *parsed >= 1 << 16 && *parsed * 2 >= buffer.len() {
        buffer.drain(..*parsed);
        *parsed = 0;
    }
    if msg["jsonrpc"] != "2.0" {
        return Err("Bad LSP version");
    }
    Ok(Some(msg))
}
#[cfg(unix)]
const MAX_RESTARTS: usize = 2;
#[cfg(unix)]
const RESTART_WINDOW: Duration = Duration::from_secs(60);

/// A failure is fatal when the byte stream can no longer be trusted.
#[cfg(unix)]
struct Failure {
    message: String,
    fatal: bool,
}
#[cfg(unix)]
impl From<&str> for Failure {
    fn from(message: &str) -> Self {
        Self {
            message: message.into(),
            fatal: true,
        }
    }
}

#[cfg(unix)]
fn file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for &byte in path.as_os_str().as_bytes() {
        if byte.is_ascii_alphanumeric() || b"/-._~".contains(&byte) {
            uri.push(byte.into());
        } else {
            uri.push_str(&format!("%{byte:02X}"));
        }
    }
    uri
}

/// The approved command. A restart can only repeat it in the same directory.
#[cfg(unix)]
struct Launch {
    directory: File,
    root: PathBuf,
    program: PathBuf,
    args: Vec<String>,
    /// `initializationOptions`, as the settings give them.
    options: Value,
}
#[cfg(unix)]
impl Launch {
    fn spawn(&self) -> Result<Rpc, String> {
        let args: Vec<_> = self.args.iter().map(String::as_str).collect();
        Rpc::spawn(&self.directory, &self.program, &args).map_err(|_| "Server launch failed".into())
    }
}

/// One explicitly trusted server, one outstanding request. The host selects
/// and approves the executable before launch. Lost replies are not replayed.
/// The next use of a lost server restarts it within a fixed budget.
#[cfg(unix)]
pub struct Client {
    launch: Launch,
    wire: Rpc,
    session: Session,
    diagnostics: HashMap<String, Value>,
    /// Bytes received; everything before `parsed` was already delivered.
    buffer: Vec<u8>,
    parsed: usize,
    timeout: Duration,
    encoding: String,
    generation: u64,
    restarts: VecDeque<Instant>,
}
#[cfg(unix)]
impl Client {
    pub fn start(
        root: &Path,
        program: &Path,
        args: &[&str],
        timeout: Duration,
        abort: &AtomicBool,
    ) -> Result<Self, String> {
        Self::start_with(root, program, args, json!({}), timeout, abort)
    }
    /// Start with the server's configured `initializationOptions`
    /// (Python `manager.py:196`).
    pub fn start_with(
        root: &Path,
        program: &Path,
        args: &[&str],
        options: Value,
        timeout: Duration,
        abort: &AtomicBool,
    ) -> Result<Self, String> {
        if timeout.is_zero() || timeout > Duration::from_secs(300) || abort.load(Ordering::SeqCst) {
            return Err("Language server unavailable".into());
        }
        let root = root
            .canonicalize()
            .map_err(|_| "Missing language workspace")?;
        let launch = Launch {
            directory: File::open(&root).map_err(|_| "Missing language workspace")?,
            root,
            program: program.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
            options,
        };
        let mut client = Self {
            wire: launch.spawn()?,
            launch,
            session: Session::default(),
            diagnostics: HashMap::new(),
            buffer: vec![],
            parsed: 0,
            timeout,
            encoding: String::new(),
            generation: 0,
            restarts: VecDeque::new(),
        };
        client.initialize(abort)?;
        Ok(client)
    }
    /// Increases whenever a replacement server has been initialized.
    pub fn generation(&self) -> u64 {
        self.generation
    }
    /// Whether the server process is alive now.
    pub fn running(&mut self) -> bool {
        self.wire.running()
    }
    /// Whether the next use would be refused: the server is gone and its
    /// restarts within the window are spent.
    pub fn exhausted(&mut self) -> bool {
        let recent = self.restarts.iter().filter(|at| at.elapsed() <= RESTART_WINDOW).count();
        !self.wire.running() && recent >= MAX_RESTARTS
    }
    /// Unit the server uses for character offsets.
    pub fn position_encoding(&self) -> &str {
        &self.encoding
    }
    fn initialize(&mut self, abort: &AtomicBool) -> Result<(), String> {
        let uri = file_uri(&self.launch.root);
        let name = self.launch.root.file_name().unwrap_or_default();
        let params = json!({
            "processId": null,
            "rootUri": uri,
            "workspaceFolders": [{"uri": uri, "name": name.to_string_lossy()}],
            "capabilities": {
                "general": {"positionEncodings": ["utf-16", "utf-8", "utf-32"]},
                "textDocument": {"synchronization": {"dynamicRegistration": false}},
                "workspace": {"workspaceFolders": true}
            },
            "initializationOptions": self.launch.options
        });
        let init = self.send("initialize", params, abort)?;
        if !init["capabilities"].is_object() {
            return Err("Invalid initialize result".into());
        }
        self.encoding = init["capabilities"]["positionEncoding"]
            .as_str()
            .filter(|unit| matches!(*unit, "utf-8" | "utf-16" | "utf-32"))
            .unwrap_or("utf-16")
            .into();
        self.generation += 1;
        Ok(())
    }
    /// Check cancellation before any state changes, then replace a lost server.
    fn ready(&mut self, abort: &AtomicBool) -> Result<(), String> {
        if abort.load(Ordering::SeqCst) {
            return Err("Language request cancelled".into());
        }
        if self.wire.running() {
            return Ok(());
        }
        self.wire.close();
        while self
            .restarts
            .front()
            .is_some_and(|at| at.elapsed() > RESTART_WINDOW)
        {
            self.restarts.pop_front();
        }
        if self.restarts.len() >= MAX_RESTARTS {
            return Err("language server exhausted its restart budget".into());
        }
        self.restarts.push_back(Instant::now());
        self.wire = self.launch.spawn()?;
        self.buffer.clear();
        self.parsed = 0;
        self.diagnostics.clear();
        self.session = Session {
            documents: std::mem::take(&mut self.session.documents),
            ..Session::default()
        };
        if let Err(e) = self.initialize(abort) {
            self.wire.close();
            return Err(e);
        }
        self.session.reopen();
        self.deliver(abort)
    }
    fn check(deadline: Instant, abort: &AtomicBool) -> Result<(), Failure> {
        let message = if abort.load(Ordering::SeqCst) {
            "Language request cancelled"
        } else if Instant::now() >= deadline {
            "Language server timed out"
        } else {
            return Ok(());
        };
        Err(Failure {
            message: message.into(),
            fatal: false,
        })
    }
    fn deliver(&mut self, abort: &AtomicBool) -> Result<(), String> {
        self.flush(Instant::now() + self.timeout, abort)
            .map_err(|e| {
                // What was not started stays in the outbox for the next use.
                if e.fatal {
                    self.wire.close();
                }
                e.message
            })
    }
    /// A failure is fatal once part of a frame was written: the stream can
    /// no longer be trusted. A cancel between two frames costs nothing: the
    /// frames not yet started stay in the outbox.
    fn flush(&mut self, deadline: Instant, abort: &AtomicBool) -> Result<(), Failure> {
        let mut buf = [0; 8192];
        let mut waiting: VecDeque<Value> = self.session.drain().into();
        while let Some(msg) = waiting.front() {
            let body = msg.to_string();
            if body.len() > MAX_FRAME {
                return Err("Language request too large".into());
            }
            let frame = format!("Content-Length: {}\r\n\r\n{body}", body.len());
            let mut data = frame.as_bytes();
            while !data.is_empty() {
                let started = data.len() < frame.len();
                if let Err(e) = Self::check(deadline, abort) {
                    // A server that took nothing until the deadline is stuck
                    // and is replaced; a cancel says nothing about it.
                    let kept = !started && abort.load(Ordering::SeqCst);
                    if kept {
                        drop(self.session.out.splice(0..0, waiting));
                    }
                    return Err(Failure { fatal: !kept, ..e });
                }
                match self.wire.send(data) {
                    Ok(n) if n > 0 => data = &data[n..],
                    // The server may itself be blocked until we read.
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                        match self.wire.receive(&mut buf) {
                            Ok(Some(n @ 1..)) if self.buffer.len() - self.parsed < 4 * MAX_FRAME => {
                                self.buffer.extend_from_slice(&buf[..n]);
                            }
                            Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                            _ => return Err("Server input failed".into()),
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    _ => return Err("Server input failed".into()),
                }
            }
            waiting.pop_front();
        }
        Ok(())
    }
    fn read_more(&mut self, deadline: Instant, abort: &AtomicBool) -> Result<(), Failure> {
        let mut buf = [0; 8192];
        loop {
            Self::check(deadline, abort)?;
            match self.wire.receive(&mut buf) {
                Ok(Some(n @ 1..)) => {
                    self.buffer.extend_from_slice(&buf[..n]);
                    return Ok(());
                }
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                _ => return Err("Server disconnected".into()),
            }
        }
    }
    fn read(&mut self, deadline: Instant, abort: &AtomicBool) -> Result<Value, Failure> {
        loop {
            if let Some(msg) = next_message(&mut self.buffer, &mut self.parsed)? {
                return Ok(msg);
            }
            self.read_more(deadline, abort)?;
        }
    }
    /// The version the server holds, or would be sent, of a document with
    /// this text: 1 when it was never opened, one more when the text changed.
    pub fn version(&self, uri: &str, text: &str) -> u64 {
        match self.session.documents.get(uri) {
            Some(document) if document.text == text => document.version,
            Some(document) => document.version + 1,
            None => 1,
        }
    }
    pub fn diagnostics(&self, uri: &str) -> Option<&Value> {
        self.diagnostics.get(uri)
    }
    pub fn sync(
        &mut self,
        uri: &str,
        language: &str,
        text: &str,
        abort: &AtomicBool,
    ) -> Result<(), String> {
        // Tracking a document that cannot be framed would fail every restart.
        if self.session.opening_size(uri, language, text) + 512 > MAX_FRAME {
            return Err("Language document too large".into());
        }
        self.ready(abort)?;
        if self
            .session
            .documents
            .get(uri)
            .is_none_or(|document| document.text != text)
        {
            self.diagnostics.remove(uri);
        }
        self.session.sync(uri, language, text);
        self.deliver(abort)
    }
    pub fn request(
        &mut self,
        method: &str,
        params: Value,
        abort: &AtomicBool,
    ) -> Result<Value, String> {
        self.ready(abort)?;
        self.send(method, params, abort)
    }
    fn send(&mut self, method: &str, params: Value, abort: &AtomicBool) -> Result<Value, String> {
        // Refused before it has an ID: nothing was sent, the server stays.
        // 44 bytes of frame and at most 20 digits of ID around the two values.
        if json!(method).to_string().len() + params.to_string().len() + 64 > MAX_FRAME {
            return Err("Language request too large".into());
        }
        let id = self
            .session
            .request(method, params)
            .ok_or("Server closed")?;
        let failure = match self.exchange(id, abort) {
            Ok(reply) => {
                return reply.map_err(|e| {
                    let code = e.code.map_or("unknown".into(), |code| code.to_string());
                    format!("language server request failed ({code}): {}", e.message)
                });
            }
            Err(failure) => failure,
        };
        self.session.cancel(id);
        let limit = Instant::now() + Duration::from_millis(50);
        if failure.fatal || self.flush(limit, &AtomicBool::new(false)).is_err() {
            self.wire.close();
        }
        Err(failure.message)
    }
    /// Requests from the server and replies to abandoned requests are ignored.
    fn exchange(
        &mut self,
        id: u64,
        abort: &AtomicBool,
    ) -> Result<Result<Value, RequestError>, Failure> {
        let deadline = Instant::now() + self.timeout;
        self.flush(deadline, abort)?;
        loop {
            Self::check(deadline, abort)?;
            let msg = self.read(deadline, abort)?;
            if msg.get("method").is_some() {
                self.notified(&msg);
                continue;
            }
            if msg["id"] != id {
                continue;
            }
            if msg.get("result").is_none() && !msg["error"].is_object() {
                return Err("Language request failed".into());
            }
            let reply = self.session.receive(msg);
            self.flush(deadline, abort)?;
            // Only the shutdown acknowledgement settles without a reply.
            return Ok(reply.map_or(Ok(Value::Null), |(_, result)| result));
        }
    }
    fn notified(&mut self, msg: &Value) {
        let p = &msg["params"];
        if msg.get("id").is_none()
            && msg["method"] == "textDocument/publishDiagnostics"
            && let Some(uri) = p["uri"].as_str()
            && let Some(document) = self.session.documents.get(uri)
            && p["version"] == document.version
            && p["diagnostics"].is_array()
        {
            self.diagnostics
                .insert(uri.into(), p["diagnostics"].clone());
        }
    }
    pub fn shutdown(self) -> Result<(), String> {
        let limit = self.timeout;
        self.shutdown_within(limit, &AtomicBool::new(false))
    }
    /// `shutdown` that waits no longer than `limit` for the answer and again
    /// for the exit, and gives up at once when `abort` is set. A server that
    /// did not leave is killed when the client is dropped (LSP-3).
    pub fn shutdown_within(mut self, limit: Duration, abort: &AtomicBool) -> Result<(), String> {
        self.timeout = self.timeout.min(limit);
        self.session.shutdown();
        let id = self.session.shutdown_id.ok_or("No shutdown ID")?;
        self.exchange(id, abort)
            .map_err(|e| e.message)?
            .map_err(|_| "Language request failed")?;
        self.wire.close_input();
        let deadline = Instant::now() + self.timeout;
        while self
            .wire
            .exit()
            .map_err(|_| "Server settlement failed")?
            .is_none()
        {
            if Instant::now() >= deadline || abort.load(Ordering::SeqCst) {
                return Err("Server shutdown timed out".into());
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // TL-10: 100,000 small messages already received. Moving the rest of the
    // buffer to the front after each one took minutes here (285 s for
    // 150,000 against 9 s).
    #[test]
    fn a_backlog_of_small_messages_is_parsed_in_linear_time() {
        let body = r#"{"jsonrpc":"2.0","method":"window/logMessage","params":{"message":"m"}}"#;
        let one = format!("Content-Length: {}\r\n\r\n{body}", body.len());
        let count = 100_000;
        let (mut buffer, mut parsed) = (one.repeat(count).into_bytes(), 0);
        buffer.extend_from_slice(b"Content-Length: 5\r\n\r\n{\"");
        let started = std::time::Instant::now();
        for _ in 0..count {
            let msg = next_message(&mut buffer, &mut parsed).unwrap().unwrap();
            assert_eq!(msg["method"], "window/logMessage");
        }
        assert!(started.elapsed() < std::time::Duration::from_secs(40), "{:?}", started.elapsed());
        // The unfinished message stays for the next read.
        assert_eq!(next_message(&mut buffer, &mut parsed), Ok(None));
        assert_eq!(&buffer[parsed..], b"Content-Length: 5\r\n\r\n{\"");
    }

    #[test]
    fn a_bad_frame_is_refused() {
        let frame = |text: &str| next_message(&mut text.as_bytes().to_vec(), &mut 0);
        assert_eq!(frame("Content-Length: 2\r\nContent-Length: 2\r\n\r\n{}"), Err("Duplicate LSP length"));
        assert_eq!(frame("Content-Length: 2\r\n\r\n{}"), Err("Bad LSP version"));
        assert_eq!(frame("Length\r\n\r\n{}"), Err("Bad LSP header"));
        assert_eq!(frame(&"x".repeat(9000)), Err("Oversized LSP header"));
        assert_eq!(frame("Content-Length: 99999999\r\n\r\n"), Err("Invalid LSP length"));
    }
}
