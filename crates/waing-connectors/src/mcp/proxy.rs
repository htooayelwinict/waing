//! The `mcp` tool: one proxy over the servers a person configured
//! (Python waing_mcp_adapter/proxy_tool.py, runtime.py, results.py).
//! A server is started on its first use and stopped with the chat.

use super::{Revocation, config::{Loaded, Server, resolve}};
#[cfg(any(test, feature = "local-config"))]
use super::config::load;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Write},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

mod catalog;
#[cfg(feature = "local-config")]
pub mod facade;

pub const DESCRIPTION: &str = "Inspect and call tools from explicitly configured Model Context Protocol servers. Call with no arguments for connection-free status.";
pub const GUIDELINES: [&str; 3] = [
    "Call mcp with no arguments before using an unfamiliar configured server.",
    "Use one explicit server and one operation per call.",
    r#"For tools.call use {"server":"SERVER","operation":"tools.call","name":"TOOL","arguments":{}}. Do not mix operation with legacy tool/args/search/describe fields."#,
];

/// Each operation, the fields it may carry besides `server` and
/// `operation`, and the one it needs (request_contract.py).
const OPERATIONS: [(&str, &[&str], Option<&str>); 9] = [
    ("tools.list", &[], None),
    ("tools.search", &["query"], Some("query")),
    ("tools.describe", &["name"], Some("name")),
    ("tools.call", &["name", "arguments"], Some("name")),
    ("resources.list", &["query"], None),
    ("resources.read", &["resource"], Some("resource")),
    ("prompts.list", &["query"], None),
    ("prompts.get", &["prompt", "arguments"], Some("prompt")),
    ("reconnect", &[], None),
];
const PROPERTIES: [&str; 11] = [
    "server",
    "operation",
    "query",
    "name",
    "resource",
    "prompt",
    "arguments",
    "search",
    "describe",
    "tool",
    "args",
];
const MAX_INLINE_BYTES: usize = 50 * 1024;
const MAX_INLINE_LINES: usize = 2_000;
const PREVIEW_BYTES: usize = 4_096;
const MAX_SEARCH_RESULTS: usize = 20;
const MAX_FRAME: usize = 8 << 20;
/// The most bytes of tool descriptions and schemas kept for one server.
const MAX_CATALOG_BYTES: usize = 16 << 20;
/// A value taken from the environment is kept from the model when it is
/// at least this long; a shorter one would blank ordinary words.
const SECRET_MIN: usize = super::config::PROTECTED_MIN;
const VERSIONS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

/// The tool's parameters, as the reference declares them.
pub fn schema() -> Value {
    let text = || json!({"type": "string"});
    let mut properties = Map::new();
    for name in PROPERTIES {
        properties.insert(name.into(), text());
    }
    let names: Vec<&str> = OPERATIONS.iter().map(|(name, _, _)| *name).collect();
    properties["operation"] = json!({"type": "string", "enum": names});
    properties["resource"] = json!({"type": "string", "pattern": "^mcp-resource-[0-9a-f]{32}$"});
    properties["arguments"] = json!({"type": "object", "additionalProperties": true,
        "description": "Tool arguments for explicit tools.call; use name and arguments with operation."});
    properties["args"] = json!({"type": "object", "additionalProperties": true,
        "description": "Legacy only: use with tool and omit operation. Explicit tools.call uses arguments."});
    let mut rules = vec![];
    for (operation, fields, needed) in OPERATIONS {
        let allowed = |name: &str| ["server", "operation"].contains(&name) || fields.contains(&name);
        let closed: Map<String, Value> =
            (PROPERTIES.iter().filter(|name| !allowed(name))).map(|name| (name.to_string(), json!(false))).collect();
        let required: Vec<&str> = ["server"].into_iter().chain(needed).collect();
        rules.push(json!({
            "if": {"required": ["operation"], "properties": {"operation": {"const": operation}}},
            "then": {"required": required, "properties": closed},
        }));
    }
    json!({"type": "object", "properties": properties, "additionalProperties": false, "allOf": rules})
}

fn example(operation: &str) -> String {
    let found = OPERATIONS.iter().find(|(name, _, _)| *name == operation);
    let (name, fields, needed) = found.unwrap_or(&OPERATIONS[0]);
    let mut out = format!(r#"{{"server":"SERVER","operation":"{name}""#);
    if let Some(field) = needed {
        out += &format!(r#","{field}":"NAME""#);
    }
    if fields.contains(&"arguments") {
        out += r#","arguments":{}"#;
    }
    out + "}"
}

/// A request after Python's `_normalize_dispatch`.
struct Dispatch {
    server: String,
    operation: &'static str,
    query: String,
    /// The tool or prompt name, or the resource reference.
    name: String,
    arguments: Value,
    /// A `query` was given: a list shows only what mentions it.
    filtered: bool,
}
impl Dispatch {
    /// The word used in results: the tool operations drop their prefix.
    fn word(&self) -> &'static str {
        self.operation.strip_prefix("tools.").unwrap_or(self.operation)
    }
}

fn normalize(params: &Map<String, Value>) -> Result<Dispatch, String> {
    if params.keys().any(|key| !PROPERTIES.contains(&key.as_str())) {
        return Err(r#"Unknown MCP request fields. Example: {"server":"github"}"#.into());
    }
    let text = |key: &str| params.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let server = text("server").map(|s| s.trim().to_owned());
    let server = server.ok_or(r#"An explicit non-empty server is required. Example: {"server":"github"}"#)?;
    let has = |key: &str| params.contains_key(key);
    let set = |key: &str| !matches!(params.get(key), None | Some(Value::Null));
    let object = |key: &str| params.get(key).filter(|v| v.is_object()).cloned().unwrap_or_else(|| json!({}));
    if set("operation") {
        let explicit = params["operation"].as_str().unwrap_or_default();
        if ["search", "describe", "tool", "args"].iter().any(|key| has(key)) {
            return Err(format!(
                "Do not mix explicit operations with legacy aliases; use name/arguments instead of tool/args. Example: {}",
                example(explicit)
            ));
        }
        let found = OPERATIONS.iter().find(|(name, _, _)| *name == explicit);
        let (operation, fields, needed) =
            found.ok_or(r#"Unknown MCP operation. Example: {"server":"github","operation":"tools.list"}"#)?;
        if params.keys().any(|key| !["server", "operation"].contains(&key.as_str()) && !fields.contains(&key.as_str())) {
            return Err(format!("Request fields do not match the selected operation. Example: {}", example(operation)));
        }
        if let Some(field) = needed
            && text(field).is_none()
        {
            return Err(format!("{field} must be non-empty. Example: {}", example(operation)));
        }
        if has("query") && text("query").is_none() {
            return Err(format!(
                r#"query must be non-empty. Example: {{"server":"github","operation":"{operation}"}}"#
            ));
        }
        if *operation == "resources.read" {
            let reference = text("resource").and_then(|r| r.strip_prefix("mcp-resource-"));
            let hex = |r: &str| r.len() == 32 && r.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
            if !reference.is_some_and(hex) {
                return Err(r#"resource must be an opaque mcp-resource reference. Example: {"server":"github","operation":"resources.list"}"#.into());
            }
        }
        if set("arguments") && !params["arguments"].is_object() {
            return Err(r#"arguments must be an object. Example: {"server":"github","operation":"tools.call","name":"echo","arguments":{}}"#.into());
        }
        if *operation == "prompts.get" && object("arguments").as_object().is_some_and(|a| a.values().any(|v| !v.is_string())) {
            return Err(r#"prompt arguments must contain string values. Example: {"server":"github","operation":"prompts.get","prompt":"review","arguments":{}}"#.into());
        }
        return Ok(Dispatch {
            server,
            operation: *operation,
            query: text("query").unwrap_or_default().trim().to_owned(),
            name: text("name").or(text("prompt")).or(text("resource")).unwrap_or_default().trim().to_owned(),
            filtered: has("query"),
            arguments: object("arguments"),
        });
    }
    if ["query", "name", "resource", "prompt", "arguments"].iter().any(|key| has(key)) {
        return Err(r#"Explicit request fields require operation. Example: {"server":"github","operation":"tools.list"}"#.into());
    }
    let chosen: Vec<&str> = ["search", "describe", "tool"].into_iter().filter(|key| set(key)).collect();
    if chosen.len() > 1 {
        return Err(r#"Choose exactly one operation. Example: {"server":"github","search":"issue"}"#.into());
    }
    if has("args") && chosen != ["tool"] {
        return Err(r#"args is valid only with tool. Example: {"server":"github","tool":"echo","args":{}}"#.into());
    }
    if let Some(key) = chosen.first()
        && text(key).is_none()
    {
        return Err(format!(r#"{key} must be non-empty. Example: {{"server":"github","{key}":"name"}}"#));
    }
    if has("args") && !params["args"].is_object() {
        return Err(r#"args must be an object. Example: {"server":"github","tool":"echo","args":{}}"#.into());
    }
    let value = chosen.first().and_then(|key| text(key)).unwrap_or_default().trim().to_owned();
    let operation = match chosen.first() {
        Some(&"search") => "tools.search",
        Some(&"describe") => "tools.describe",
        Some(&"tool") => "tools.call",
        _ => "tools.list",
    };
    Ok(Dispatch {
        server,
        operation,
        query: value.clone(),
        name: value,
        arguments: object("args"),
        filtered: false,
    })
}

/// Why a request to a server did not give a result. The second word of a
/// failure is the reference's exception name, which the model is shown.
enum Fault {
    Cancelled,
    /// The step that ran out of time.
    Timeout(&'static str),
    Failed(&'static str),
    /// A server answered against the protocol's bounds; the text is the
    /// reference's own and is safe to show (catalogs.py `McpProtocolError`).
    Protocol(String),
}

/// A worker owns its own retirement flag and borrows each ancestor's flag.
/// These flags carry no transport, session, environment or catalog state.
#[derive(Clone, Default)]
struct Authority {
    ancestors: Vec<Revocation>,
    own: Revocation,
    retired: Vec<std::sync::Arc<dyn Fn() -> bool + Send + Sync>>,
}

impl Authority {
    fn child(&self) -> Self {
        let mut ancestors = self.ancestors.clone();
        ancestors.push(self.own.clone());
        Self { ancestors, own: Revocation::default(), retired: self.retired.clone() }
    }

    fn revoked(&self) -> bool {
        if !self.own.0.load(Ordering::SeqCst)
            && (self.ancestors.iter().any(|token| token.0.load(Ordering::SeqCst))
                || self.retired.iter().any(|retired| retired()))
        {
            self.own.revoke();
        }
        self.own.0.load(Ordering::SeqCst)
    }
}

/// Check every frame, including handshake traffic, against the same binding
/// as the original request. Never hold a host lock across transport I/O.
#[derive(Clone, Copy)]
struct Signal<'a> {
    abort: &'a AtomicBool,
    authority: &'a Authority,
}

impl Signal<'_> {
    fn check(self) -> Result<(), Fault> {
        if self.abort.load(Ordering::SeqCst) || self.authority.revoked() {
            return Err(Fault::Cancelled);
        }
        Ok(())
    }
}

/// One running server on pipes, speaking newline-delimited JSON-RPC.
struct Client {
    child: Box<dyn Pipe>,
    pending: Vec<u8>,
    sequence: u64,
    timeout: Option<Duration>,
}

impl Client {
    fn deadline(&self) -> Option<Instant> {
        self.timeout.map(|t| Instant::now() + t)
    }
    fn check(deadline: Option<Instant>, step: &'static str, abort: Signal<'_>) -> Result<(), Fault> {
        abort.check()?;
        match deadline.is_some_and(|at| Instant::now() >= at) {
            true => Err(Fault::Timeout(step)),
            false => Ok(()),
        }
    }
    fn send(&mut self, message: &Value, at: Option<Instant>, step: &'static str, abort: Signal<'_>) -> Result<(), Fault> {
        let mut bytes = message.to_string().into_bytes();
        if bytes.len() > MAX_FRAME {
            return Err(Fault::Failed("ValueError"));
        }
        bytes.push(b'\n');
        let mut data = &bytes[..];
        while !data.is_empty() {
            Self::check(at, step, abort)?;
            match self.child.send(data) {
                Ok(0) => std::thread::sleep(Duration::from_millis(2)),
                Ok(n) => data = &data[n..],
                Err(e) if matches!(e.kind(), io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock) => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(_) => return Err(Fault::Failed("McpError")),
            }
        }
        Ok(())
    }
    fn receive(&mut self, at: Option<Instant>, step: &'static str, abort: Signal<'_>) -> Result<Value, Fault> {
        let (mut buf, mut scanned) = ([0; 16384], 0);
        loop {
            Self::check(at, step, abort)?;
            if let Some(n) = self.pending[scanned..].iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=scanned + n).collect();
                scanned = 0;
                if line.len() > MAX_FRAME {
                    return Err(Fault::Failed("ValueError"));
                }
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                return serde_json::from_slice(&line).map_err(|_| Fault::Failed("ValidationError"));
            }
            scanned = self.pending.len();
            if scanned > MAX_FRAME {
                return Err(Fault::Failed("ValueError"));
            }
            match self.child.receive(&mut buf) {
                Ok(Some(0)) | Err(_) => return Err(Fault::Failed("McpError")),
                Ok(Some(n)) => self.pending.extend_from_slice(&buf[..n]),
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
            }
        }
    }
    fn request(&mut self, method: &str, params: Value, step: &'static str, abort: Signal<'_>) -> Result<Value, Fault> {
        let at = self.deadline();
        self.sequence += 1;
        let id = self.sequence;
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}), at, step, abort)?;
        loop {
            let message = self.receive(at, step, abort)?;
            match (message.get("method").and_then(Value::as_str), message.get("id")) {
                // The server asks or tells something. Only liveness is answered.
                (Some(asked), Some(theirs)) => {
                    let mut reply = json!({"jsonrpc": "2.0", "id": theirs});
                    match asked {
                        "ping" => reply["result"] = json!({}),
                        _ => reply["error"] = json!({"code": -32601, "message": "Method not found"}),
                    }
                    self.send(&reply, at, step, abort)?;
                }
                (Some(_), None) => (),
                (None, Some(theirs)) if *theirs == json!(id) => {
                    // Every result of the protocol is an object.
                    return match message.get("result") {
                        Some(_) if message.get("error").is_some() => Err(Fault::Failed("McpError")),
                        Some(result) if result.is_object() => Ok(result.clone()),
                        Some(_) => Err(Fault::Failed("ValidationError")),
                        None => Err(Fault::Failed("McpError")),
                    };
                }
                // An answer to a request given up earlier.
                _ => (),
            }
        }
    }
    fn start(server: &Server, env: &[(String, String)], host: &dyn LocalHost, abort: Signal<'_>) -> Result<Self, Fault> {
        #[cfg(any(test, feature = "local-config"))]
        server.check_package_command().map_err(|_| Fault::Failed("ConfigError"))?;
        abort.check()?;
        let child = host.open(server, env).map_err(|error| match error.kind() {
            io::ErrorKind::NotFound => Fault::Failed("FileNotFoundError"),
            _ => Fault::Failed("OSError"),
        })?;
        let timeout = server.timeout_ms.filter(|ms| *ms > 0).map(|ms| Duration::from_millis(ms as u64));
        let mut client = Self {
            child,
            pending: vec![],
            sequence: 0,
            timeout,
        };
        let hello = json!({
            "protocolVersion": VERSIONS[0],
            "capabilities": {},
            "clientInfo": {"name": "waing", "version": env!("CARGO_PKG_VERSION")},
        });
        let greeted = client.request("initialize", hello, "connect", abort);
        let greeted = greeted.and_then(|reply| match reply["protocolVersion"].as_str() {
            Some(version) if VERSIONS.contains(&version) => Ok(()),
            _ => Err(Fault::Failed("RuntimeError")),
        });
        let ready = greeted.and_then(|()| {
            let told = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
            client.send(&told, client.deadline(), "connect", abort)
        });
        match ready {
            Ok(()) => Ok(client),
            Err(fault) => {
                client.child.finish(Duration::from_millis(200));
                Err(fault)
            }
        }
    }
}

/// One HTTP POST for a server reached by URL: the address, the headers and
/// the body go out, the status and the whole body come back. The host
/// supplies it over its one transport, which sends nothing to a log,
/// follows no redirect and bounds time and size.
pub type Exchange = std::sync::Arc<dyn Fn(&str, &[(String, String)], &[u8]) -> Option<(u16, Vec<u8>)> + Send + Sync>;

/// A single synchronous POST. The host checks the stop condition before
/// sending and throughout I/O, and returns the final response's header lines.
/// As for Exchange, never log, redirect, retry or leave a transfer running.
pub type ControlledExchange = std::sync::Arc<
    dyn Fn(&str, &[(String, String)], &[u8], &dyn Fn() -> bool)
            -> Option<(u16, Vec<(String, String)>, Vec<u8>)>
        + Send + Sync,
>;

// Existing body-only exchanges cannot report session headers or interrupt
// their own I/O. Still fence both dispatch and publication for those callers.
fn body_only(exchange: Exchange) -> ControlledExchange {
    std::sync::Arc::new(move |url, headers, bytes, stop| {
        if stop() { return None; }
        let (status, body) = exchange(url, headers, bytes)?;
        Some((status, vec![], body))
    })
}

const SESSION_HEADER: &str = "Mcp-Session-Id";
const VERSION_HEADER: &str = "MCP-Protocol-Version";

#[derive(Clone, Copy)]
struct HttpControl<'a> {
    signal: Signal<'a>,
    at: Option<Instant>,
    step: &'static str,
}
impl HttpControl<'_> {
    fn check(self) -> Result<(), Fault> {
        Client::check(self.at, self.step, self.signal)
    }
}

/// A server reached by URL (MCP streamable HTTP), one POST a message.
struct Remote {
    exchange: ControlledExchange,
    url: String,
    headers: Vec<(String, String)>,
    sequence: u64,
    timeout: Option<Duration>,
}

impl Remote {
    fn control<'a>(&self, step: &'static str, signal: Signal<'a>) -> Result<HttpControl<'a>, Fault> {
        let at = self.timeout
            .map(|d| Instant::now().checked_add(d).ok_or(Fault::Failed("ConfigError")))
            .transpose()?;
        Ok(HttpControl { signal, at, step })
    }

    fn session(&self) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == SESSION_HEADER).map(|(_, v)| v.as_str())
    }

    fn post(&mut self, message: &Value, control: HttpControl<'_>) -> Result<Vec<u8>, Fault> {
        control.check()?;
        let body = message.to_string();
        if body.len() > MAX_FRAME {
            return Err(Fault::Failed("ValueError"));
        }
        control.check()?;
        let sent = (self.exchange)(&self.url, &self.headers, body.as_bytes(), &|| control.check().is_err());
        control.check()?;
        let (status, headers, body) = sent.ok_or(Fault::Failed("ConnectError"))?;
        if !(200..=299).contains(&status) {
            // A lost session, including HTTP 404, retires this peer. Do not
            // replay a possibly committed call on a new session.
            return Err(Fault::Failed("HTTPStatusError"));
        }
        if body.len() > MAX_FRAME {
            return Err(Fault::Failed("ValueError"));
        }
        let mut sessions = headers.into_iter().filter(|(k, _)| k.eq_ignore_ascii_case(SESSION_HEADER));
        if let Some((_, token)) = sessions.next() {
            if sessions.next().is_some() || token.is_empty() || token.len() > 4096
                || !token.bytes().all(|b| b.is_ascii_graphic())
            {
                return Err(Fault::Failed("ValidationError"));
            }
            if message["method"] == "initialize" {
                self.headers.push((SESSION_HEADER.into(), token));
            } else if self.session() != Some(token.as_str()) {
                return Err(Fault::Failed("ValidationError"));
            }
        }
        Ok(body)
    }
    /// The answer is one JSON message, or an event stream whose `data:`
    /// lines each hold one.
    fn request(&mut self, method: &str, params: Value, control: HttpControl<'_>) -> Result<Value, Fault> {
        self.sequence += 1;
        let id = json!(self.sequence);
        let body = self.post(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}), control)?;
        let text = String::from_utf8(body).map_err(|_| Fault::Failed("ValidationError"))?;
        let mut messages = vec![];
        match text.trim_start().starts_with('{') {
            true => messages.push(text.clone()),
            false => {
                let mut event = String::new();
                for line in text.lines().chain([""]) {
                    control.check()?;
                    match line.strip_prefix("data:") {
                        Some(data) => event += data.strip_prefix(' ').unwrap_or(data),
                        None if line.is_empty() && !event.is_empty() => messages.push(std::mem::take(&mut event)),
                        None => (),
                    }
                }
            }
        }
        for message in messages {
            control.check()?;
            let message: Value = serde_json::from_str(&message).map_err(|_| Fault::Failed("ValidationError"))?;
            control.check()?;
            if message["id"] != id || message.get("method").is_some() {
                continue;
            }
            return match message.get("result") {
                Some(_) if message.get("error").is_some() => Err(Fault::Failed("McpError")),
                Some(result) if result.is_object() => Ok(result.clone()),
                Some(_) => Err(Fault::Failed("ValidationError")),
                None => Err(Fault::Failed("McpError")),
            };
        }
        Err(Fault::Failed("McpError"))
    }
    fn start(
        exchange: ControlledExchange, url: &str, mut headers: Vec<(String, String)>,
        timeout_ms: Option<i64>, abort: Signal<'_>,
    ) -> Result<Self, Fault> {
        if headers.iter().any(|(k, _)| {
            k.eq_ignore_ascii_case(SESSION_HEADER) || k.eq_ignore_ascii_case(VERSION_HEADER)
        }) {
            return Err(Fault::Failed("ConfigError"));
        }
        headers.retain(|(k, _)| !k.eq_ignore_ascii_case("content-type") && !k.eq_ignore_ascii_case("accept"));
        headers.push(("Content-Type".into(), "application/json".into()));
        headers.push(("Accept".into(), "application/json, text/event-stream".into()));
        let mut remote = Self {
            exchange,
            url: url.to_owned(),
            headers,
            sequence: 0,
            timeout: timeout_ms.filter(|ms| *ms > 0).map(|ms| Duration::from_millis(ms as u64)),
        };
        let hello = json!({
            "protocolVersion": VERSIONS[0],
            "capabilities": {},
            "clientInfo": {"name": "waing", "version": env!("CARGO_PKG_VERSION")},
        });
        // Python waits for a ready connection under one deadline, including
        // its initialized notification. Each subsequent RPC gets its own.
        let control = remote.control("connect", abort)?;
        let reply = remote.request("initialize", hello, control)?;
        let version = reply["protocolVersion"].as_str().filter(|v| VERSIONS.contains(v));
        let version = version.ok_or(Fault::Failed("RuntimeError"))?.to_owned();
        remote.headers.push((VERSION_HEADER.into(), version));
        remote.post(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}), control)?;
        Ok(remote)
    }
}

/// A started server of either kind.
enum Peer {
    Pipe(Client),
    Web(Remote),
}
impl Peer {
    fn request(&mut self, method: &str, params: Value, step: &'static str, abort: Signal<'_>) -> Result<Value, Fault> {
        match self {
            Self::Pipe(client) => client.request(method, params, step, abort),
            Self::Web(remote) => remote.request(method, params, remote.control(step, abort)?),
        }
    }
    fn finish(&mut self) {
        if let Self::Pipe(client) = self {
            client.child.finish(Duration::from_millis(200));
        }
    }
}

#[derive(Default)]
struct Link {
    client: Option<Peer>,
    /// The server's tools as it listed them, kept until it is lost.
    catalog: Option<Vec<Value>>,
    /// The resources last listed: each with the opaque reference the model
    /// reads it by. Listing again makes new references.
    resources: Vec<(String, Value)>,
    prompts: Option<Vec<Value>>,
    state: &'static str,
    updated: u64,
    connected: Option<u64>,
    error: Option<(&'static str, u64)>,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}
impl Link {
    fn set(&mut self, state: &'static str, error: Option<&'static str>) {
        let at = now();
        (self.state, self.updated) = (state, at);
        if state == "connected" {
            self.connected = Some(at);
        }
        if let Some(kind) = error {
            self.error = Some((kind, at));
        }
    }
    /// Python `_clear_server_catalogs`.
    fn forget(&mut self) {
        (self.catalog, self.prompts) = (None, None);
        self.resources.clear();
    }
    fn discard(&mut self, state: &'static str, error: Option<&'static str>) {
        if let Some(mut peer) = self.client.take() {
            peer.finish();
        }
        self.set(state, error);
    }
}

/// Model-facing content and local result metadata.
pub struct Answer {
    pub text: String,
    /// Ordered content for a configured local call with images.
    pub blocks: Option<Vec<Value>>,
    pub is_error: bool,
    /// Host metadata, separate from the text returned to the model.
    pub details: Option<Value>,
}
impl Answer {
    /// True only for a tools/call result projected by this client. A transport
    /// failure can carry an error marker too, but never result metadata.
    pub fn tool_result_received(&self) -> bool {
        self.details.as_ref().is_some_and(|details| {
            let marker = &details["waingMcp"];
            marker["operation"] == "call" && marker["hasStructuredContent"].is_boolean()
                && marker["spilled"].is_boolean()
        })
    }
}

fn good(text: String) -> Answer {
    Answer {
        text,
        blocks: None,
        is_error: false,
        details: None,
    }
}
fn bad(text: impl Into<String>) -> Answer {
    Answer {
        text: text.into(),
        blocks: None,
        is_error: true,
        details: None,
    }
}

struct GuardedText {
    text: String,
    spill: Option<TextSpill>,
}

struct TextSpill {
    path: PathBuf,
    truncated_by: &'static str,
}

fn call_details(server: &str, result: &Value, is_error: bool, spill: Option<&TextSpill>) -> Result<Value, Fault> {
    let mut marker = json!({
        "operation":"call", "server":server, "isError":is_error,
        "hasStructuredContent":!result["structuredContent"].is_null(), "spilled":spill.is_some(),
    });
    if let Some(spill) = spill {
        marker["spillPath"] = json!(spill.path.to_str().ok_or(Fault::Failed("OSError"))?);
        marker["truncatedBy"] = json!(spill.truncated_by);
    }
    Ok(json!({"waingMcp": marker}))
}

/// A nonblocking channel provided by an explicitly bound process supervisor.
/// Dropping the pipe must release the child even on failed initialization.
pub trait Pipe: Send {
    fn send(&mut self, data: &[u8]) -> io::Result<usize>;
    fn receive(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>>;
    fn finish(&mut self, grace: Duration);
}

/// Capabilities available only to a local host. The SDK cannot choose a program.
pub trait LocalHost: Send + Sync {
    fn open(&self, server: &Server, env: &[(String, String)]) -> io::Result<Box<dyn Pipe>>;
    fn image_contains(&self, block: &Value, protected: &[String]) -> bool;
}

type Environ = Box<dyn Fn(&str) -> Option<String> + Send>;

/// A workspace-free client bound to one caller-selected URL. No configuration
/// files, child processes, packaged servers, credential lookup or spill files.
/// The host-provided HTTP exchange enforces its transport and endpoint policy.
pub struct RemoteClient {
    proxy: Proxy,
    authorize: Box<dyn FnMut(&Value) -> bool + Send>,
    closed: bool,
}

impl RemoteClient {
    pub fn new(
        name: &str, url: &str, exchange: Exchange,
        authorize: impl FnMut(&Value) -> bool + Send + 'static,
    ) -> Result<Self, String> {
        Self::new_controlled(name, url, None, body_only(exchange), authorize)
    }

    /// Use a session-aware host transport. A positive timeout bounds each
    /// request independently, including the initial handshake.
    pub fn new_controlled(
        name: &str, url: &str, timeout_ms: Option<i64>, exchange: ControlledExchange,
        authorize: impl FnMut(&Value) -> bool + Send + 'static,
    ) -> Result<Self, String> {
        if name.is_empty() || name.trim() != name {
            return Err("Invalid MCP server name".into());
        }
        let server = super::config::server(
            Path::new(""), name, &json!({"url":url,"requestTimeoutMs":timeout_ms}),
        )?;
        let settings = Loaded {
            servers: BTreeMap::from([(name.to_owned(), server)]),
            sources: vec![], ignored: vec![],
        };
        let proxy = Proxy::from_config(Ok(settings), Box::new(|_| None)).with_controlled_http(exchange);
        Ok(Self { proxy, authorize: Box::new(authorize), closed: false })
    }

    /// Keep this handle in the owning session before moving the client to an
    /// I/O worker. Revocation is terminal and reaches the controlled exchange
    /// without acquiring the client lock. A body-only exchange may still finish
    /// its current write. Reconcile unknown effects before creating a new client.
    pub fn revocation(&self) -> Revocation {
        self.proxy.revocation()
    }

    /// Preview exactly what the authorization callback will receive, without
    /// connecting or granting access. Status has no remote operation to approve.
    pub fn authorization_request(args: &Value) -> Result<Value, String> {
        let fields = args.as_object().ok_or("MCP arguments must be an object")?;
        let request = normalize(fields)?;
        Ok(json!({
            "server":request.server,"operation":request.operation,
            "name":request.name,"arguments":request.arguments,"query":request.query
        }))
    }

    /// Authorize the canonical operation and target, including for legacy input.
    pub fn call(&mut self, args: &Value, abort: &AtomicBool) -> Answer {
        if self.closed || self.proxy.authority.revoked() || abort.load(Ordering::SeqCst) {
            return bad("MCP client closed or cancelled");
        }
        let Some(fields) = args.as_object() else { return bad("MCP arguments must be an object") };
        if !fields.is_empty() {
            let normalized = match Self::authorization_request(args) {
                Ok(request) => request,
                Err(message) => return bad(message),
            };
            if !normalized["server"].as_str().is_some_and(|s| self.proxy.links.contains_key(s)) {
                return bad("Unknown configured MCP server");
            }
            if !(self.authorize)(&normalized) {
                return bad("MCP operation denied");
            }
        }
        self.proxy.call(args, abort)
    }

    pub fn close(&mut self) {
        self.closed = true;
        self.proxy.close();
    }
}

pub struct Proxy {
    shadowed: Vec<String>,
    authority: Authority,
    // Separate from Link so reconnect can never reset a worker's ceiling.
    grants: Option<BTreeMap<String, BTreeSet<String>>>,
    config: Result<Loaded, String>,
    local: Option<std::sync::Arc<dyn LocalHost>>,
    environ: Environ,
    /// How a server with a URL is reached; None when the host has no way.
    exchange: Option<ControlledExchange>,
    links: BTreeMap<String, Link>,
    /// Outputs too large for the model, kept as files until the chat ends.
    spills: Vec<PathBuf>,
    /// Values taken from the person's environment for a server. No text
    /// that goes to the model holds one.
    taken: Vec<String>,
    /// Where a large or binary answer is kept: the system's temporary folder.
    folder: Option<PathBuf>,
    /// How many more files may be written, to test a write that fails.
    #[cfg(test)]
    writes: Option<usize>,
}

impl Proxy {
    /// Bind the caller's supervisor and private artifact directory to local settings.
    #[cfg(feature = "local-config")]
    pub fn local(cwd: &Path, home: &Path, trusted: bool, environ: Environ,
                 host: std::sync::Arc<dyn LocalHost>, artifacts: PathBuf) -> Self {
        let mut proxy = Self::load_settings(cwd, home, trusted, environ);
        proxy.local = Some(host);
        proxy.folder = Some(artifacts);
        proxy
    }

    #[cfg(any(test, feature = "local-config"))]
    fn load_settings(cwd: &Path, home: &Path, trusted: bool, environ: Environ) -> Self {
        let config = load(cwd, home, trusted).map_err(|error| match error.len() > 4_000 {
            true => format!("{}…", error.chars().take(3_900).collect::<String>()),
            false => error,
        });
        let mut shadowed = Vec::new();
        let config = config.and_then(|mut loaded| {
            shadowed = super::config::merge_packaged_servers(&mut loaded)?;
            Ok(loaded)
        });
        let mut proxy = Self::from_config(config, environ);
        proxy.shadowed = shadowed;
        proxy
    }

    #[cfg(test)]
    fn new(cwd: &Path, home: &Path, trusted: bool, _: Option<&str>, environ: Environ) -> Self {
        let mut proxy = Self::load_settings(cwd, home, trusted, environ);
        proxy.folder = Some(std::env::temp_dir());
        proxy
    }

    fn from_config(config: Result<Loaded, String>, environ: Environ) -> Self {
        let mut links = BTreeMap::new();
        for name in config.iter().flat_map(|loaded| loaded.servers.keys()) {
            let mut link = Link::default();
            link.set("disconnected", None);
            links.insert(name.clone(), link);
        }
        Self {
            config,
            authority: Authority::default(),
            local: None,
            grants: None,
            shadowed: vec![],
            environ,
            exchange: None,
            links,
            spills: vec![],
            taken: vec![],
            folder: None,
            #[cfg(test)]
            writes: None,
        }
    }

    /// Create an isolated adapter from an approved worker request (delegation.py:95–129).
    /// The host checks that MCP is active before granting access. Configuration is
    /// immutable for this proxy's lifetime. No connection, cache or handle is shared.
    pub fn export_for_worker(&self, request: &Value) -> Result<Self, &'static str> {
        if self.authority.revoked() {
            return Err("mcp_delegation_revoked");
        }
        if request.get("require_discovered").is_some_and(|value| !value.is_boolean()) {
            return Err("invalid_mcp_operation");
        }
        let parent = self.config.as_ref().map_err(|_| "mcp_parent_not_ready")?;
        let servers = request["servers"].as_object().filter(|m| !m.is_empty())
            .ok_or("explicit_mcp_operations_required")?;
        let mut selected = BTreeMap::new();
        let mut grants = BTreeMap::new();
        for (name, operations) in servers {
            let server = parent.servers.get(name).ok_or("mcp_effective_server_unavailable")?;
            let operations = operations.as_array().filter(|a| !a.is_empty())
                .ok_or("explicit_mcp_operations_required")?;
            let mut allowed = BTreeSet::new();
            for value in operations {
                let key = value.as_str().ok_or("invalid_mcp_operation")?;
                let (action, target) = key.split_once(':').unwrap_or((key, ""));
                match action {
                    "tools.list" | "resources.list" | "prompts.list" if key == action => (),
                    "tools.call" | "resources.read" | "prompts.get" => {
                        if target.trim().is_empty() || target == "*" {
                            return Err("explicit_mcp_target_required");
                        }
                        if request["require_discovered"] == true {
                            let link = &self.links[name];
                            let known = match action {
                                "tools.call" => link.catalog.iter().flatten().any(|t| t["name"] == target),
                                "resources.read" => link.resources.iter().any(|(_, r)| r["uri"] == target),
                                _ => link.prompts.iter().flatten().any(|p| p["name"] == target),
                            };
                            if !known {
                                return Err("mcp_operation_not_discovered");
                            }
                        }
                    }
                    _ => return Err("invalid_mcp_operation"),
                }
                if !self.permits(name, key) {
                    return Err("mcp_delegation_escalation");
                }
                allowed.insert(key.to_owned());
            }
            // An operation grant cannot transfer the parent's credentials.
            // Until a host supplies a separately scoped credential binding,
            // only allow descriptors that need no environment or headers.
            let resolved = resolve(server, &|_| None).map_err(|_| "mcp_worker_credentials_required")?;
            if !resolved.env.is_empty() || !resolved.headers.is_empty()
                || server.url.as_ref().is_some_and(|url| url.contains(['@', '?', '#']))
            {
                return Err("mcp_worker_credentials_required");
            }
            selected.insert(name.clone(), server.clone());
            grants.insert(name.clone(), allowed);
        }
        let loaded = Loaded { servers: selected, sources: vec![], ignored: vec![] };
        let mut worker = Self::from_config(Ok(loaded), Box::new(|_| None));
        worker.authority = self.authority.child();
        worker.local = self.local.clone();
        worker.folder = self.folder.clone();
        worker.exchange = self.exchange.clone();
        worker.grants = Some(grants);
        Ok(worker)
    }

    /// Retire this generation and all its descendants, including during a
    /// blocking exchange. Reconnect cannot revive retired authority.
    pub fn revocation(&self) -> Revocation {
        self.authority.own.clone()
    }

    /// Install an additional, irreversible stop condition before handing the
    /// proxy to a worker. Descendants inherit it. Called from transport I/O,
    /// so the predicate must be nonblocking and must not access this proxy.
    pub fn retire_when(mut self, retired: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.authority.retired.push(std::sync::Arc::new(retired));
        self
    }

    fn permits(&self, server: &str, key: &str) -> bool {
        self.grants.as_ref().is_none_or(|grants| {
            grants.get(server).is_some_and(|allowed| allowed.contains(key))
        })
    }

    fn visible(&self, server: &str, action: &str, target: &Value) -> bool {
        self.grants.is_none() || target.as_str().is_some_and(|name| self.permits(server, &format!("{action}:{name}")))
    }

    /// Let servers with a URL be reached through the host's transport.
    pub fn with_http(self, exchange: Exchange) -> Self {
        self.with_controlled_http(body_only(exchange))
    }

    /// Bind a host POST that can stop in flight and return session headers.
    pub fn with_controlled_http(mut self, exchange: ControlledExchange) -> Self {
        self.exchange = Some(exchange);
        self
    }

    /// Whether a package registered a server or any configuration file was found.
    pub fn configured(&self) -> bool {
        match &self.config {
            Ok(loaded) => !loaded.servers.is_empty() || !(loaded.sources.is_empty() && loaded.ignored.is_empty()),
            Err(_) => true,
        }
    }

    /// Python `_status_result`: no server is started for it.
    fn status(&self) -> Answer {
        let loaded = match &self.config {
            Ok(loaded) => loaded,
            Err(error) => return Answer {
                details: Some(json!({"waingMcp":{
                    "operation":"status","isError":true,"servers":[],"ignoredProjectSources":0
                }})),
                ..bad(format!("MCP adapter configuration error: {error}"))
            },
        };
        let mut lines = vec!["MCP adapter status".to_owned()];
        let mut servers = Vec::with_capacity(loaded.servers.len());
        for (name, server) in &loaded.servers {
            let link = &self.links[name];
            let mut detail = json!({
                "name":name, "automaticReconnect":server.reconnect.automatic,
                "maxReconnectAttempts":server.reconnect.attempts,
                "status":link.state, "updatedAtMs":link.updated,
            });
            if let Some(at) = link.connected {
                detail["connectedAtMs"] = json!(at);
            }
            if let Some((kind, at)) = link.error {
                detail["lastErrorType"] = json!(kind);
                detail["lastErrorAtMs"] = json!(at);
            }
            servers.push(detail);
            let reconnect = if server.reconnect.automatic { "on" } else { "off" };
            let unused = link.state == "disconnected" && link.connected.is_none() && link.error.is_none();
            let mut line = match unused {
                true => format!("- {name}: idle (connects on first use); automaticReconnect={reconnect}"),
                false => format!("- {name}: {}; automaticReconnect={reconnect}", link.state),
            };
            if let (false, Some((kind, _))) = (unused, link.error) {
                line += &format!("; lastError={kind}");
            }
            lines.push(line);
        }
        match loaded.ignored.len() {
            0 if loaded.servers.is_empty() && self.shadowed.is_empty() => lines.push("- no configured servers".into()),
            0 => (),
            1 => lines.push("- 1 project configuration file ignored until trust and reload".into()),
            n => lines.push(format!("- {n} project configuration files ignored until trust and reload")),
        }
        for name in &self.shadowed {
            lines.push(format!("- ignored external configuration for packaged server: {name}"));
        }
        let mut marker = json!({
            "operation":"status","isError":false,"servers":servers,"ignoredProjectSources":loaded.ignored.len()
        });
        if !self.shadowed.is_empty() {
            marker["shadowedConfiguredServers"] = json!(self.shadowed);
        }
        Answer { details: Some(json!({"waingMcp":marker})), ..good(lines.join("\n")) }
    }

    /// Start the server if it is not running.
    fn connect(&mut self, name: &str, state: &'static str, abort: &AtomicBool) -> Result<(), Fault> {
        let signal = Signal { abort, authority: &self.authority };
        signal.check()?;
        let Ok(loaded) = &self.config else {
            return Err(Fault::Failed("RuntimeError"));
        };
        let (server, link) = (&loaded.servers[name], self.links.get_mut(name).unwrap());
        if link.client.is_some() {
            return Ok(());
        }
        link.set(state, None);
        let started = match resolve(server, &self.environ) {
            Err(_) => Err(Fault::Failed("ConfigError")),
            Ok(resolved) => {
                for value in resolved.taken {
                    if value.len() >= SECRET_MIN && !self.taken.contains(&value) {
                        self.taken.push(value);
                    }
                }
                // Longest first, so a value inside another is hidden whole.
                self.taken.sort_by_key(|value| std::cmp::Reverse(value.len()));
                match (&server.url, &self.exchange) {
                    (None, _) => {
                        self.local.as_deref().ok_or(Fault::Failed("NotImplementedError"))
                            .and_then(|host| Client::start(server, &resolved.env, host, signal)).map(Peer::Pipe)
                    }
                    (Some(url), Some(exchange)) => {
                        Remote::start(exchange.clone(), url, resolved.headers, server.timeout_ms, signal)
                            .map(Peer::Web)
                    }
                    (Some(_), None) => Err(Fault::Failed("NotImplementedError")),
                }
            }
        };
        match started {
            Ok(client) => {
                // A server may echo its session ID in descriptions or results.
                // Keep it out of model text and artifacts just like a resolved header.
                if let Peer::Web(remote) = &client
                    && let Some(token) = remote.session()
                    && !self.taken.iter().any(|s| s == token)
                {
                    self.taken.push(token.to_owned());
                    self.taken.sort_by_key(|value| std::cmp::Reverse(value.len()));
                }
                link.client = Some(client);
                link.set("connected", None);
                Ok(())
            }
            Err(Fault::Cancelled) => {
                link.set("disconnected", None);
                Err(Fault::Cancelled)
            }
            Err(fault) => {
                link.set("failed", Some(kind(&fault)));
                Err(fault)
            }
        }
    }

    /// Python `_perform_reconnect`: drop the server and start it again, as
    /// many times as its settings allow, waiting longer each time.
    fn reconnect(&mut self, name: &str, abort: &AtomicBool) -> Result<(), Fault> {
        let Ok(loaded) = &self.config else {
            return Err(Fault::Failed("RuntimeError"));
        };
        let bounds = loaded.servers[name].reconnect;
        // Cancelled while waiting its turn: the running server is left alone.
        if self.authority.revoked() || abort.load(Ordering::SeqCst) {
            return Err(Fault::Cancelled);
        }
        if let Some(link) = self.links.get_mut(name) {
            link.discard("disconnected", None);
            link.forget();
        }
        let mut attempt = 0;
        loop {
            match self.connect(name, "reconnecting", abort) {
                Ok(()) => return Ok(()),
                Err(Fault::Cancelled) => return Err(Fault::Cancelled),
                Err(fault) if attempt + 1 >= bounds.attempts => return Err(fault),
                Err(_) => (),
            }
            self.links.get_mut(name).unwrap().set("reconnecting", None);
            let resume = Instant::now() + Duration::from_millis(bounds.delay_ms << attempt);
            while Instant::now() < resume {
                if self.authority.revoked() || abort.load(Ordering::SeqCst) {
                    self.links.get_mut(name).unwrap().set("disconnected", None);
                    return Err(Fault::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            attempt += 1;
        }
    }

    /// One request to a running server. A server that fails is dropped,
    /// and started again at once if its settings ask for that; the request
    /// itself is never sent twice (runtime.py:535-569).
    fn ask(&mut self, name: &str, method: &str, params: Value, step: &'static str, abort: &AtomicBool) -> Result<Value, Fault> {
        // Check every wire request, including implicit catalog loads and pagination.
        if self.grants.is_some() {
            let allowed = match method {
                "tools/list" => self.permits(name, "tools.list"),
                "tools/call" => self.visible(name, "tools.call", &params["name"]),
                "resources/list" | "resources/templates/list" => self.permits(name, "resources.list"),
                "resources/read" => self.visible(name, "resources.read", &params["uri"]),
                "prompts/list" => self.permits(name, "prompts.list"),
                "prompts/get" => self.visible(name, "prompts.get", &params["name"]),
                _ => false,
            };
            if !allowed {
                return Err(Fault::Protocol("mcp_delegation_denied".into()));
            }
        }
        let link = self.links.get_mut(name).unwrap();
        let client = link.client.as_mut().ok_or(Fault::Failed("RuntimeError"))?;
        let signal = Signal { abort, authority: &self.authority };
        let fault = match client.request(method, params, step, signal) {
            _ if self.authority.revoked() => Fault::Cancelled,
            Ok(result) => return Ok(result),
            Err(fault) => fault,
        };
        Err(self.lost(name, fault, abort))
    }

    /// A server whose answer could not be used is dropped with all that was
    /// listed from it, and started again if its settings ask for that.
    fn lost(&mut self, name: &str, fault: Fault, abort: &AtomicBool) -> Fault {
        let link = self.links.get_mut(name).unwrap();
        link.forget();
        if matches!(fault, Fault::Cancelled) {
            link.discard("disconnected", None);
            return fault;
        }
        link.discard("failed", Some(kind(&fault)));
        let automatic = self.config.as_ref().is_ok_and(|loaded| loaded.servers[name].reconnect.automatic);
        if automatic {
            let _ = self.reconnect(name, abort);
        }
        fault
    }
    /// An answer that is not what the protocol's model allows.
    fn invalid(&mut self, name: &str, abort: &AtomicBool) -> Fault {
        self.lost(name, Fault::Failed("ValidationError"), abort)
    }

    /// Python `load_tool_catalog`.
    fn catalog(&mut self, name: &str, abort: &AtomicBool) -> Result<Vec<Value>, Fault> {
        if let Some(known) = &self.links[name].catalog {
            return Ok(known.clone());
        }
        let configured_local = self.grants.is_none()
            && self.config.as_ref().is_ok_and(|loaded| {
                let entry = &loaded.servers[name];
                entry.command.is_some() && loaded.sources.contains(&entry.source)
            });
        let (mut tools, mut cursor, mut seen, mut bytes) = (vec![], None::<String>, vec![], 0);
        for _ in 0..100 {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor": c}));
            let page = self.ask(name, "tools/list", params, "list_tools", abort)?;
            let listed = page["tools"].as_array().ok_or_else(|| self.invalid(name, abort))?;
            for tool in listed {
                if !tool["name"].is_string()
                    || !tool["inputSchema"].is_object()
                    || has_invalid_title(tool)
                    || (configured_local && !catalog::valid_optional_metadata(tool))
                {
                    return Err(self.invalid(name, abort));
                }
                bytes += tool.to_string().len();
                tools.push(tool.clone());
            }
            if tools.len() > 10_000 || bytes > MAX_CATALOG_BYTES {
                return Err(Fault::Failed("RuntimeError"));
            }
            match page.get("nextCursor") {
                None | Some(Value::Null) => {
                    tools.retain(|tool| self.visible(name, "tools.call", &tool["name"]));
                    self.links.get_mut(name).unwrap().catalog = Some(tools.clone());
                    return Ok(tools);
                }
                Some(Value::String(next)) if !seen.contains(next) => {
                    seen.push(next.clone());
                    cursor = Some(next.clone());
                }
                Some(_) => return Err(Fault::Failed("RuntimeError")),
            }
        }
        Err(Fault::Failed("RuntimeError"))
    }

    fn run(&mut self, request: &Dispatch, abort: &AtomicBool) -> Result<Answer, Fault> {
        let server = request.server.as_str();
        if request.operation == "reconnect" {
            self.reconnect(server, abort)?;
            return Ok(good(format!(r#"MCP server "{server}" reconnected."#)));
        }
        // Deny before starting a program or fetching an implicit catalog.
        let allowed = match request.operation {
            "tools.call" | "prompts.get" => self.permits(server, &format!("{}:{}", request.operation, request.name)),
            "tools.search" | "tools.describe" => self.permits(server, "tools.list"),
            "resources.read" => true, // resolved from this worker's filtered references below
            op => self.permits(server, op),
        };
        if !allowed {
            return Ok(bad("mcp_delegation_denied"));
        }
        let known = |reference: &str| self.links[server].resources.iter().any(|(r, _)| r == reference);
        if request.operation == "resources.read" && !known(&request.name) {
            return Ok(bad(format!(
                r#"Unknown or stale MCP resource reference; list resources again. Example: {{"server":"{server}","operation":"resources.list"}}"#
            )));
        }
        self.connect(server, "connecting", abort)?;
        match request.operation {
            "resources.list" => return self.resource_list(request, abort),
            "resources.read" => return self.resource_read(request, abort),
            "prompts.list" | "prompts.get" => return self.prompt(request, abort),
            _ => (),
        }
        let tools = self.catalog(server, abort)?;
        let unknown = || {
            let name = &request.name;
            bad(format!(r#"Unknown MCP tool "{name}" on "{server}"; use list or search first."#))
        };
        let find = || tools.iter().find(|tool| tool["name"] == request.name.as_str());
        Ok(match request.operation {
            "tools.list" => {
                let mut lines = vec![format!(r#"MCP tools on "{server}" ({})"#, tools.len())];
                lines.extend(tools.iter().map(line));
                good(lines.join("\n"))
            }
            "tools.search" => good(search(server, &tools, &request.query)),
            "tools.describe" => match find() {
                None => unknown(),
                Some(tool) => {
                    let schema = serde_json::to_string_pretty(&sorted(&tool["inputSchema"])).unwrap_or_default();
                    let name = tool["name"].as_str().unwrap_or_default();
                    good(format!("MCP tool \"{name}\" on \"{server}\"\n{}\nInput schema:\n{schema}", describe(tool)))
                }
            },
            _ if find().is_none() => unknown(),
            _ => {
                let params = json!({"name": request.name, "arguments": request.arguments});
                let result = self.ask(server, "tools/call", params, "call_tool", abort)?;
                // The reference gets a typed result: content is a list.
                if result.get("content").is_some_and(|content| !content.is_array()) {
                    return Err(self.invalid(server, abort));
                }
                let is_error = result["isError"] == true;
                let ordinary_local = self.grants.is_none()
                    && self.config.as_ref().is_ok_and(|loaded| {
                        let entry = &loaded.servers[server];
                        entry.command.is_some() && loaded.sources.contains(&entry.source)
                    });
                if ordinary_local
                    && result["content"].as_array().is_some_and(|blocks| {
                        blocks.iter().any(|block| call_image(block).is_some())
                    })
                {
                    return self.call_with_images(server, &result, is_error);
                }
                let mut files = Kept(vec![]);
                let GuardedText { text, spill } = self.guard_text(self.scrub(convert(&result)), &mut files)?;
                let details = Some(call_details(server, &result, is_error, spill.as_ref())?);
                self.spills.append(&mut files.0);
                Answer { is_error, details, ..good(text) }
            }
        })
    }

    /// Python `dispatch_proxy`: return model content and local metadata.
    pub fn call(&mut self, args: &Value, abort: &AtomicBool) -> Answer {
        if !self.authority.revoked() {
            let retained = self.spills.len();
            let answer = self.dispatch(args, abort);
            if !self.authority.revoked() {
                // Conversion and redaction can outlast the last transport check.
                // Preserve earlier published artifacts and the live connection.
                if abort.load(Ordering::SeqCst) {
                    drop(Kept(self.spills.split_off(retained)));
                    let cancelled = args.as_object().and_then(|fields| normalize(fields).ok())
                        .map(|request| format!(r#"MCP server "{}" {} was cancelled."#,
                            request.server, request.word()))
                        .unwrap_or_else(|| "MCP request was cancelled.".into());
                    return bad(self.scrub(cancelled));
                }
                return answer;
            }
        }
        self.close();
        bad("mcp_delegation_revoked")
    }

    fn dispatch(&mut self, args: &Value, abort: &AtomicBool) -> Answer {
        let empty = Map::new();
        let params = args.as_object().unwrap_or(&empty);
        if params.is_empty() {
            return self.status();
        }
        let validation = |text: String| Answer {
            details: Some(json!({"waingMcp":{"operation":"validation","isError":true}})),
            ..bad(text)
        };
        let request = match normalize(params) {
            Ok(request) => request,
            Err(text) => return validation(text),
        };
        let server = request.server.clone();
        if !self.links.contains_key(&server) {
            return validation(format!(r#"Unknown configured MCP server "{server}". Example: {{"server":"server-name"}}"#));
        }
        // Cancelled while it waited its turn: nothing is started or changed.
        let outcome = match abort.load(Ordering::SeqCst) {
            true => Err(Fault::Cancelled),
            false => self.run(&request, abort),
        };
        if let (Err(Fault::Failed(_) | Fault::Timeout(_)), Some(link)) = (&outcome, self.links.get_mut(&server)) {
            // Python proxy_tool.py:222-235: after a failure nothing listed
            // from the server is trusted; a protocol refusal keeps it.
            link.forget();
        }
        let cancelled = matches!(&outcome, Err(Fault::Cancelled));
        let mut answer = match outcome {
            Ok(answer) => answer,
            Err(Fault::Cancelled) => bad(format!(r#"MCP server "{server}" {} was cancelled."#, request.word())),
            Err(Fault::Protocol(text)) => bad(text),
            Err(Fault::Timeout(step)) => {
                let ms = self.config.as_ref().ok().and_then(|l| l.servers[&server].timeout_ms).unwrap_or(0);
                bad(format!(r#"MCP server "{server}" {step} timed out after {ms} ms"#))
            }
            Err(Fault::Failed(kind)) => bad(format!(r#"MCP server "{server}" {} failed ({kind})."#, request.word())),
        };
        // A policy refusal or cancellation is a host decision, not an adapter result.
        let denied = self.grants.is_some() && answer.is_error && answer.text == "mcp_delegation_denied";
        if !cancelled && !denied && answer.details.is_none() {
            answer.details = Some(json!({"waingMcp":{
                "operation":request.word(), "server":server, "isError":answer.is_error
            }}));
        }
        Answer {
            text: self.scrub(answer.text),
            ..answer
        }
    }

    /// `text` without any value taken from the person's environment: a
    /// server may repeat one in a description, a result or an error.
    fn scrub(&self, mut text: String) -> String {
        for value in &self.taken {
            if text.contains(value.as_str()) {
                text = text.replace(value.as_str(), "[redacted]");
            }
            // The same value as JSON writes it, for structured content.
            let quoted = Value::from(value.as_str()).to_string();
            let escaped = &quoted[1..quoted.len() - 1];
            if escaped != value && text.contains(escaped) {
                text = text.replace(escaped, "[redacted]");
            }
        }
        text
    }

    /// A decoded attachment cannot be redacted in place without corrupting it.
    /// Reject the result and let Kept remove any earlier files in this reply.
    fn keep_attachment(&mut self, bytes: &[u8]) -> Result<PathBuf, Fault> {
        if self.taken.iter().any(|secret| {
            !secret.is_empty() && bytes.windows(secret.len()).any(|part| part == secret.as_bytes())
        }) {
            return Err(Fault::Protocol("MCP attachment contains protected data.".into()));
        }
        self.keep(bytes, "bin")
    }

    /// One private file for what the model is not given whole.
    fn keep(&mut self, data: &[u8], suffix: &str) -> Result<PathBuf, Fault> {
        #[cfg(test)]
        if let Some(left) = &mut self.writes {
            *left = left.checked_sub(1).ok_or(Fault::Failed("OSError"))?;
        }
        spill(self.folder.as_deref().ok_or(Fault::Failed("OutputLimit"))?, data, suffix).map_err(|_| Fault::Failed("OSError"))
    }

    /// Python `convert_call_result`: guard the joined text independently of
    /// the images, which go through the host's tool-result screen.
    fn call_with_images(&mut self, server: &str, result: &Value, is_error: bool) -> Result<Answer, Fault> {
        let mut blocks = call_parts(result, true)
            .into_iter()
            .map(|part| match part {
                CallPart::Text(text) => json!({"type":"text","text":self.scrub(text)}),
                CallPart::Image { mime, data } => {
                    let block = json!({"type":"image","mime_type":mime,"data":data});
                    if self.image_holds_taken_value(mime, data, &block) {
                        json!({"type":"text","text":"[redacted]"})
                    } else {
                        block
                    }
                }
            })
            .collect::<Vec<_>>();
        let joined = blocks
            .iter()
            .filter_map(|block| block["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
        let scrubbed = self.scrub(joined.clone());
        let cross_block_redaction = scrubbed != joined;
        let mut files = Kept(vec![]);
        let GuardedText { text, spill } = self.guard_text(scrubbed, &mut files)?;
        let details = Some(call_details(server, result, is_error, spill.as_ref())?);
        if spill.is_some() || cross_block_redaction {
            // Replace the text at its first position and keep every image in order.
            let mut first_text = true;
            blocks.retain_mut(|block| {
                if block["type"] != "text" {
                    return true;
                }
                if std::mem::take(&mut first_text) {
                    block["text"] = json!(text);
                    return true;
                }
                false
            });
        }
        self.spills.append(&mut files.0);
        Ok(Answer {
            text,
            blocks: Some(blocks),
            is_error,
            details,
        })
    }

    fn image_holds_taken_value(&self, mime: &str, data: &str, block: &Value) -> bool {
        if self.taken.is_empty() {
            return false;
        }
        if self.taken.iter().any(|value| mime.contains(value.as_str()) || data.contains(value.as_str())) {
            return true;
        }
        self.local.as_ref().is_none_or(|host| host.image_contains(block, &self.taken))
    }

    /// Python `OutputGuard.guard`: prepare a private spill and return its preview.
    fn guard_text(&mut self, text: String, files: &mut Kept) -> Result<GuardedText, Fault> {
        let bytes = text.len() > MAX_INLINE_BYTES;
        let lines = !text.is_empty() && text.matches('\n').count() + 1 > MAX_INLINE_LINES;
        let by = match (bytes, lines) {
            (false, false) => return Ok(GuardedText { text, spill: None }),
            (true, false) => "bytes",
            (false, true) => "lines",
            (true, true) => "bytes+lines",
        };
        // Nothing is said to be kept that was not (output_guard.py:38-49).
        let path = self.keep(text.as_bytes(), "txt")?;
        let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
        files.0.push(path.clone());
        let mut end = PREVIEW_BYTES.min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let more = if end < text.len() { "…" } else { "" };
        Ok(GuardedText {
            text: format!(
                "MCP output exceeded the inline {by} limit. Full output retained as {name}.\nPreview:\n{}{more}",
                &text[..end]
            ),
            spill: Some(TextSpill { path, truncated_by: by }),
        })
    }

    /// Python `_guarded_result` and `_attach_blob_spills` for resource and prompt results.
    fn guarded_result(&mut self, text: String, mut marker: Value, mut blobs: Kept) -> Result<Answer, Fault> {
        let paths = blobs.0.iter().map(|path| path.to_str().ok_or(Fault::Failed("OSError")))
            .collect::<Result<Vec<_>, _>>()?;
        let mut text_files = Kept(vec![]);
        let GuardedText { text, spill } = self.guard_text(self.scrub(text), &mut text_files)?;
        marker["isError"] = json!(false);
        marker["spilled"] = json!(spill.is_some() || !paths.is_empty());
        if let Some(spill) = spill {
            marker["spillPath"] = json!(spill.path.to_str().ok_or(Fault::Failed("OSError"))?);
            marker["truncatedBy"] = json!(spill.truncated_by);
        }
        if let Some(first) = paths.first() {
            // Binary attachments take precedence over the guarded text path.
            marker["spillPath"] = json!(first);
            if paths.len() > 1 {
                marker["spillPaths"] = json!(paths);
            }
        }
        self.spills.append(&mut text_files.0);
        self.spills.append(&mut blobs.0);
        Ok(Answer { details: Some(json!({"waingMcp": marker})), ..good(text) })
    }

    /// Stop every server and remove the kept outputs.
    pub fn close(&mut self) {
        self.authority.own.revoke();
        for link in self.links.values_mut() {
            link.discard("closing", None);
            link.forget();
        }
        for path in self.spills.drain(..) {
            let _ = std::fs::remove_file(path);
        }
    }
}
/// The most resources and templates, or prompts, one server may list, and
/// the most bytes one resource or prompt may bring (catalogs.py, results.py).
const MAX_ENTRIES: usize = 5_000;
const MAX_RAW_BYTES: usize = 8 << 20;

impl Proxy {
    /// Every page of one list (`catalogs.py:90-124,135-162`). `what` names
    /// the catalog in a refusal; `others` is what the catalog already holds.
    fn pages(&mut self, server: &str, list: (&str, &str, &'static str), what: &str, others: usize, abort: &AtomicBool) -> Result<Vec<Value>, Fault> {
        let (method, key, step) = list;
        let (mut found, mut cursor, mut seen) = (vec![], None::<String>, vec![]);
        for page in 1..=100 {
            let params = cursor.as_ref().map_or(json!({}), |c| json!({"cursor": c}));
            let reply = self.ask(server, method, params, step, abort)?;
            let listed = reply[key].as_array().ok_or_else(|| self.invalid(server, abort))?;
            if listed.iter().any(|entry| {
                !entry["name"].is_string()
                    || !matches!(entry.get("description"), None | Some(Value::Null | Value::String(_)))
                    || has_invalid_title(entry)
                    || (method == "prompts/list"
                        && entry["arguments"].as_array().is_some_and(|arguments| arguments.iter().any(has_invalid_title)))
            }) {
                return Err(self.invalid(server, abort));
            }
            found.extend(listed.iter().cloned());
            if found.len() + others > MAX_ENTRIES {
                return Err(Fault::Protocol(format!("MCP {what} catalog exceeded 5,000 entries")));
            }
            match reply.get("nextCursor") {
                None | Some(Value::Null) => return Ok(found),
                Some(Value::String(next)) if !seen.contains(next) => {
                    seen.push(next.clone());
                    cursor = Some(next.clone());
                }
                Some(Value::String(_)) => {
                    return Err(Fault::Protocol(format!("MCP {what} catalog returned a repeated pagination cursor")));
                }
                Some(_) => return Err(self.invalid(server, abort)),
            }
            if page == 100 {
                return Err(Fault::Protocol(format!("MCP {what} catalog exceeded 100 pages")));
            }
        }
        Err(Fault::Protocol(format!("MCP {what} catalog pagination did not terminate")))
    }

    /// Python `load_resource_catalog` and `resource_list_result`: every
    /// listing gives each resource a new opaque reference; the model never
    /// names a resource by its address.
    fn resource_list(&mut self, request: &Dispatch, abort: &AtomicBool) -> Result<Answer, Fault> {
        const AMBIGUOUS: &str = "MCP resource catalog contains ambiguous duplicate entries";
        let server = request.server.as_str();
        let mut resources = self.pages(server, ("resources/list", "resources", "list_resources"), "resource", 0, abort)?;
        let list = ("resources/templates/list", "resourceTemplates", "list_resource_templates");
        let mut templates = self.pages(server, list, "resource", resources.len(), abort)?;
        resources.retain(|r| self.visible(server, "resources.read", &r["uri"]));
        templates.retain(|t| self.visible(server, "resources.read", &t["uriTemplate"]));
        let text = |entry: &Value, key: &str| entry[key].as_str().unwrap_or_default().to_owned();
        let (mut uris, mut names, mut kept) = (vec![], vec![], vec![]);
        for resource in &resources {
            let uri = resource["uri"].as_str().ok_or_else(|| self.invalid(server, abort))?.to_owned();
            if uris.contains(&uri) || names.contains(&text(resource, "name")) {
                return Err(Fault::Protocol(AMBIGUOUS.into()));
            }
            uris.push(uri);
            names.push(text(resource, "name"));
            let made = token().map_err(|_| Fault::Protocol("MCP resource reference allocation failed".into()))?;
            kept.push((format!("mcp-resource-{made}"), resource.clone()));
        }
        let mut template_names = vec![];
        for template in &templates {
            let name = text(template, "name");
            if template_names.contains(&name) || names.contains(&name) {
                return Err(Fault::Protocol(AMBIGUOUS.into()));
            }
            template_names.push(name);
        }
        let needle = fold(&request.query);
        let mentions = |entry: &Value| {
            let hay = [text(entry, "name"), text(entry, "title"), text(entry, "description")].join(" ");
            !request.filtered || fold(&hay).contains(&needle)
        };
        let limit = if request.filtered { MAX_SEARCH_RESULTS } else { usize::MAX };
        let mut lines = vec![format!(
            r#"MCP resources on "{server}" ({} resources, {} templates)"#,
            resources.len(),
            templates.len()
        )];
        let shown: Vec<String> = (kept.iter().filter(|(_, entry)| mentions(entry)).take(limit))
            .map(|(reference, entry)| format!("- {reference} {}: {}", text(entry, "name"), resource_line(entry)))
            .collect();
        let room = limit.saturating_sub(shown.len());
        lines.extend(shown);
        let shown = templates.iter().filter(|entry| mentions(entry)).take(room);
        lines.extend(shown.map(|entry| format!("- template {}: {}", text(entry, "name"), resource_line(entry))));
        self.links.get_mut(server).unwrap().resources = kept;
        self.guarded_result(
            lines.join("\n"),
            json!({
                "operation": "resources.list", "server": server,
                "resourceCount": resources.len(), "templateCount": templates.len(),
            }),
            Kept(vec![]),
        )
    }

    /// Python `resource_read_result`: what a resource holds is data from
    /// outside, and is marked so.
    fn resource_read(&mut self, request: &Dispatch, abort: &AtomicBool) -> Result<Answer, Fault> {
        let (server, reference) = (request.server.as_str(), request.name.as_str());
        let found = self.links[server].resources.iter().find(|(r, _)| r == reference);
        let uri = found.map(|(_, entry)| entry["uri"].clone()).unwrap_or_default();
        let reply = self.ask(server, "resources/read", json!({"uri": uri}), "read_resource", abort)?;
        let contents = reply["contents"].as_array().ok_or_else(|| self.invalid(server, abort))?;
        let (mut raw, mut blocks, mut files) = (0, vec![], Kept(vec![]));
        let fail = |text: &str| Err(Fault::Protocol(text.into()));
        for content in contents {
            let mime = content["mimeType"].as_str().unwrap_or("unknown MIME type");
            let body = match (content["text"].as_str(), content["blob"].as_str()) {
                (Some(text), _) => {
                    raw += text.len();
                    format!("reference={reference} mime={mime}\n{text}")
                }
                (None, Some(blob)) => {
                    let Some(bytes) = decode(blob) else {
                        return fail("MCP resource returned invalid blob data");
                    };
                    raw += bytes.len();
                    let path = self.keep_attachment(&bytes)?;
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    files.0.push(path);
                    format!("reference={reference} mime={mime} bytes={}\nBinary content retained as {name}.", bytes.len())
                }
                (None, None) => return fail("MCP resource returned unsupported content (ResourceContents)"),
            };
            if raw > MAX_RAW_BYTES {
                return fail("MCP resource response exceeded 8 MiB");
            }
            blocks.push(format!("[Untrusted MCP resource data]\n{body}\n[/Untrusted MCP resource data]"));
        }
        let text = match blocks.is_empty() {
            true => "MCP resource returned no content.".to_owned(),
            false => blocks.join("\n\n"),
        };
        self.guarded_result(
            text,
            json!({"operation": "resources.read", "server": server, "resource": reference, "rawBytes": raw}),
            files,
        )
    }

    /// Python `load_prompt_catalog`, `prompt_list_result` and
    /// `prompt_get_result`.
    fn prompt(&mut self, request: &Dispatch, abort: &AtomicBool) -> Result<Answer, Fault> {
        let server = request.server.as_str();
        let text = |entry: &Value, key: &str| entry[key].as_str().unwrap_or_default().to_owned();
        let arguments = |prompt: &Value| prompt["arguments"].as_array().cloned().unwrap_or_default();
        let prompts = match self.links[server].prompts.clone() {
            Some(known) => known,
            None => {
                let mut listed = self.pages(server, ("prompts/list", "prompts", "list_prompts"), "prompt", 0, abort)?;
                listed.retain(|p| self.visible(server, "prompts.get", &p["name"]));
                let mut names = vec![];
                for prompt in &listed {
                    if names.contains(&text(prompt, "name")) {
                        return Err(Fault::Protocol("MCP prompt catalog contains ambiguous duplicate entries".into()));
                    }
                    names.push(text(prompt, "name"));
                    let mut seen = vec![];
                    for argument in arguments(prompt) {
                        let name = argument["name"].as_str().ok_or_else(|| self.invalid(server, abort))?.to_owned();
                        if seen.contains(&name) {
                            return Err(Fault::Protocol("MCP prompt catalog contains ambiguous duplicate arguments".into()));
                        }
                        seen.push(name);
                    }
                }
                self.links.get_mut(server).unwrap().prompts = Some(listed.clone());
                listed
            }
        };
        if request.operation == "prompts.list" {
            let needle = fold(&request.query);
            let mentions = |entry: &&Value| {
                let hay = [text(entry, "name"), text(entry, "title"), text(entry, "description")].join(" ");
                !request.filtered || fold(&hay).contains(&needle)
            };
            let limit = if request.filtered { MAX_SEARCH_RESULTS } else { usize::MAX };
            let mut lines = vec![format!(r#"MCP prompts on "{server}" ({} prompts)"#, prompts.len())];
            for prompt in prompts.iter().filter(mentions).take(limit) {
                let takes: Vec<String> = (arguments(prompt).iter())
                    .map(|a| format!("{}({})", text(a, "name"), if a["required"] == true { "required" } else { "optional" }))
                    .collect();
                let takes = if takes.is_empty() { "none".to_owned() } else { takes.join(", ") };
                lines.push(format!("- {}: {}; arguments={takes}", text(prompt, "name"), describe(prompt)));
            }
            return self.guarded_result(
                lines.join("\n"),
                json!({"operation": "prompts.list", "server": server, "promptCount": prompts.len()}),
                Kept(vec![]),
            );
        }
        let name = request.name.as_str();
        let Some(prompt) = prompts.iter().find(|prompt| prompt["name"] == name) else {
            return Ok(bad(format!(r#"Unknown MCP prompt "{name}" on "{server}"; list prompts first."#)));
        };
        let (defined, empty) = (arguments(prompt), Map::new());
        let given = request.arguments.as_object().unwrap_or(&empty);
        if given.keys().any(|key| !defined.iter().any(|a| a["name"] == key.as_str())) {
            return Ok(bad("Unknown argument for MCP prompt; list prompts for accepted names."));
        }
        if defined.iter().any(|a| a["required"] == true && !given.contains_key(a["name"].as_str().unwrap_or_default())) {
            return Ok(bad("Missing required MCP prompt argument; list prompts for required names."));
        }
        let params = json!({"name": name, "arguments": given});
        let reply = self.ask(server, "prompts/get", params, "get_prompt", abort)?;
        let messages = reply["messages"].as_array().ok_or_else(|| self.invalid(server, abort))?;
        if messages.len() > 100 {
            return Err(Fault::Protocol("MCP prompt response exceeded 100 messages".into()));
        }
        let (mut raw, mut blocks, mut files) = (0, vec![], Kept(vec![]));
        let fail = |text: &str| Err(Fault::Protocol(text.into()));
        for (index, message) in messages.iter().enumerate() {
            let content = &message["content"];
            let resource = &content["resource"];
            let mime = resource["mimeType"].as_str().unwrap_or("unknown MIME type");
            let kind = content["type"].as_str().unwrap_or_default();
            let body = match (kind, resource["text"].as_str(), resource["blob"].as_str()) {
                ("text", _, _) => {
                    let text = text(content, "text");
                    raw += text.len();
                    text
                }
                ("resource", Some(text), _) => {
                    raw += text.len();
                    format!("embedded mime={mime}\n{text}")
                }
                ("resource", None, Some(blob)) => {
                    let Some(bytes) = decode(blob) else {
                        return fail("MCP prompt returned invalid embedded blob data");
                    };
                    raw += bytes.len();
                    let path = self.keep_attachment(&bytes)?;
                    let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
                    files.0.push(path);
                    format!("embedded mime={mime} bytes={} retained={name}", bytes.len())
                }
                // The reference names the content's class (results.py:419-421).
                _ => {
                    let class = match kind {
                        "image" => "ImageContent",
                        "audio" => "AudioContent",
                        "resource_link" => "ResourceLink",
                        "resource" => "EmbeddedResource",
                        _ => return Err(self.invalid(server, abort)),
                    };
                    return fail(&format!("MCP prompt returned unsupported content ({class})"));
                }
            };
            if raw > MAX_RAW_BYTES {
                return fail("MCP prompt response exceeded 8 MiB");
            }
            let role = message["role"].as_str().unwrap_or_default();
            blocks.push(format!(
                "[Untrusted MCP prompt data]\nmessage={} role={role}\n{body}\n[/Untrusted MCP prompt data]",
                index + 1
            ));
        }
        let text = match blocks.is_empty() {
            true => "MCP prompt returned no messages.".to_owned(),
            false => blocks.join("\n\n"),
        };
        self.guarded_result(
            text,
            json!({
                "operation": "prompts.get", "server": server, "prompt": name,
                "messageCount": messages.len(), "rawBytes": raw,
            }),
            files,
        )
    }
}

/// Python `_resource_description`.
fn resource_line(entry: &Value) -> String {
    let mime = entry["mimeType"].as_str().unwrap_or("unknown MIME type");
    let size = entry["size"].as_u64().map(|n| format!(", {n} bytes")).unwrap_or_default();
    format!("{} ({mime}{size})", describe(entry))
}

/// Strict standard base64, as Python's `b64decode(validate=True)`.
fn decode(text: &str) -> Option<Vec<u8>> {
    let body = text.trim_end_matches('=');
    if text.len() % 4 != 0 || text.len() - body.len() > 2 {
        return None;
    }
    let (mut out, mut bits, mut held) = (Vec::with_capacity(text.len() / 4 * 3), 0u32, 0);
    for byte in body.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        bits = bits << 6 | u32::from(value);
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    Some(out)
}

impl Drop for Proxy {
    fn drop(&mut self) {
        self.close();
    }
}

fn kind(fault: &Fault) -> &'static str {
    match fault {
        Fault::Cancelled => "CancelledError",
        Fault::Timeout(_) => "TimeoutError",
        Fault::Failed(kind) => kind,
        Fault::Protocol(_) => "McpProtocolError",
    }
}

fn token() -> io::Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| io::ErrorKind::Other)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
/// The files of one answer: taken away again unless the answer is given.
struct Kept(Vec<PathBuf>);
impl Drop for Kept {
    fn drop(&mut self) {
        self.0.iter().for_each(|path| drop(std::fs::remove_file(path)));
    }
}
fn spill(folder: &Path, data: &[u8], suffix: &str) -> io::Result<PathBuf> {
    let name = format!("waing-mcp-{}.{suffix}", &token()?[..16]);
    let path = folder.join(name);
    let mut file = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path)?;
    if let Err(error) = file.write_all(data) {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

fn has_invalid_title(entry: &Value) -> bool {
    !matches!(entry.get("title"), None | Some(Value::Null | Value::String(_)))
}

/// Python `_description`: one line, at most 240 characters.
fn describe(tool: &Value) -> String {
    let given = tool["description"].as_str().filter(|d| !d.is_empty()).unwrap_or("No description");
    let joined = given.split_whitespace().collect::<Vec<_>>().join(" ");
    match joined.chars().count() > 240 {
        true => format!("{}…", joined.chars().take(240).collect::<String>()),
        false => joined,
    }
}
fn line(tool: &Value) -> String {
    format!("- {}: {}", tool["name"].as_str().unwrap_or_default(), describe(tool))
}

/// Python `repr` of a string, for the usual cases.
fn repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') { '"' } else { '\'' };
    let mut out = String::from(quote);
    for c in text.chars() {
        match c {
            '\\' => out += "\\\\",
            '\n' => out += "\\n",
            '\r' => out += "\\r",
            '\t' => out += "\\t",
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// Python `str.casefold` for the letters a tool name or description has.
fn fold(text: &str) -> String {
    text.to_lowercase().replace('ß', "ss")
}
/// `value` with every object's keys in order, as Python's `sort_keys`.
fn sorted(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            Value::Object(keys.into_iter().map(|key| (key.clone(), sorted(&map[key]))).collect())
        }
        Value::Array(items) => Value::Array(items.iter().map(sorted).collect()),
        other => other.clone(),
    }
}

/// Python `_search_result`: exact name, then name prefix, then any mention.
fn search(server: &str, tools: &[Value], query: &str) -> String {
    let needle = fold(query);
    let mut matches = vec![];
    for tool in tools {
        let text = |key: &str| tool[key].as_str().unwrap_or_default();
        let name = fold(text("name"));
        let haystack = fold(&[text("name"), text("title"), text("description")].join(" "));
        let rank = match () {
            () if name == needle => 0,
            () if name.starts_with(&needle) => 1,
            () if haystack.contains(&needle) => 2,
            () => continue,
        };
        matches.push((rank, name, tool));
    }
    matches.sort_by(|a, b| (a.0, &a.1).cmp(&(b.0, &b.1)));
    let mut lines = vec![format!(
        r#"MCP search on "{server}" for {} ({} matches)"#,
        repr(query),
        matches.len()
    )];
    lines.extend(matches.iter().take(MAX_SEARCH_RESULTS).map(|(_, _, tool)| line(tool)));
    if matches.len() > MAX_SEARCH_RESULTS {
        let rest = matches.len() - MAX_SEARCH_RESULTS;
        lines.push(format!("- refine the search to see the remaining {rest} matches"));
    }
    lines.join("\n")
}

/// The bytes a base64 text stands for, or the text's own size when it is
/// not base64 (results.py `_decoded_size`).
fn decoded_size(data: &str) -> usize {
    let body = data.trim_end_matches('=');
    let padding = data.len() - body.len();
    let valid = data.len() % 4 == 0
        && padding <= 2
        && body.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/');
    match valid {
        true => data.len() / 4 * 3 - padding,
        false => data.len(),
    }
}

enum CallPart<'a> {
    Text(String),
    Image { mime: &'a str, data: &'a str },
}

fn call_image(block: &Value) -> Option<CallPart<'_>> {
    if block["type"] != "image" {
        return None;
    }
    let mime = block["mimeType"].as_str()?;
    let data = block["data"].as_str()?;
    // The MCP wire field is bare base64. The shared screen also accepts
    // historical data URLs, so only send it the MCP representation here.
    (!data.starts_with("data:")).then_some(CallPart::Image { mime, data })
}

fn convert(result: &Value) -> String {
    call_parts(result, false)
        .into_iter()
        .filter_map(|part| match part {
            CallPart::Text(text) => Some(text),
            CallPart::Image { .. } => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn call_parts(result: &Value, keep_images: bool) -> Vec<CallPart<'_>> {
    let text = |value: &Value, key: &str| value[key].as_str().unwrap_or_default().to_owned();
    let (mut parts, mut sources) = (vec![], vec![]);
    for block in result["content"].as_array().map_or(&[][..], Vec::as_slice) {
        let mime = block["mimeType"].as_str();
        if keep_images && let Some(image) = call_image(block) {
            parts.push(image);
            continue;
        }
        parts.push(CallPart::Text(match block["type"].as_str().unwrap_or_default() {
            "text" => {
                sources.push(text(block, "text"));
                text(block, "text")
            }
            // The reference hands an image to the model as an image.
            "image" => format!(
                "[MCP image: {}, {} bytes]",
                mime.unwrap_or("unknown MIME type"),
                decoded_size(&text(block, "data"))
            ),
            "audio" => format!(
                "[MCP audio: {}, {} bytes]",
                mime.unwrap_or_default(),
                decoded_size(&text(block, "data"))
            ),
            "resource_link" => {
                let mime = mime.map(|m| format!(", {m}")).unwrap_or_default();
                format!("[MCP resource link: {}{mime}] {}", text(block, "name"), text(block, "uri"))
            }
            "resource" => {
                let resource = &block["resource"];
                let uri = text(resource, "uri");
                let mime = resource["mimeType"].as_str().unwrap_or("unknown MIME type");
                match (resource["text"].as_str(), resource["blob"].as_str()) {
                    (Some(body), _) => format!("[MCP resource: {uri} ({mime})]\n{body}"),
                    (None, Some(blob)) => {
                        format!("[MCP embedded binary resource: {uri} ({mime}), {} bytes]", decoded_size(blob))
                    }
                    (None, None) => "[Unsupported MCP resource: ResourceContents]".into(),
                }
            }
            other => format!("[Unsupported MCP content: {other}]"),
        }));
    }
    let structured = result.get("structuredContent").filter(|v| !v.is_null());
    let same = |source: &String| serde_json::from_str::<Value>(source).ok().as_ref() == structured;
    if let Some(value) = structured
        && !sources.iter().any(same)
    {
        parts.push(CallPart::Text(sorted(value).to_string()));
    }
    if parts.is_empty() {
        parts.push(CallPart::Text("MCP tool returned no content.".into()));
    }
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    fn refused(args: Value) -> String {
        normalize(args.as_object().unwrap()).err().unwrap_or_default()
    }

    // The expected texts are the reference's (proxy_tool.py:433-538).
    #[test]
    fn requests_are_refused_with_the_reference_words() {
        for (args, why) in [
            (json!({"x": 1}), r#"Unknown MCP request fields. Example: {"server":"github"}"#),
            (json!({"server": " "}), r#"An explicit non-empty server is required. Example: {"server":"github"}"#),
            (
                json!({"server": "s", "operation": "tools.call", "tool": "t"}),
                r#"Do not mix explicit operations with legacy aliases; use name/arguments instead of tool/args. Example: {"server":"SERVER","operation":"tools.call","name":"NAME","arguments":{}}"#,
            ),
            (
                json!({"server": "s", "operation": "tools.run"}),
                r#"Unknown MCP operation. Example: {"server":"github","operation":"tools.list"}"#,
            ),
            (
                json!({"server": "s", "operation": "tools.list", "name": "t"}),
                r#"Request fields do not match the selected operation. Example: {"server":"SERVER","operation":"tools.list"}"#,
            ),
            (
                json!({"server": "s", "operation": "tools.describe", "name": ""}),
                r#"name must be non-empty. Example: {"server":"SERVER","operation":"tools.describe","name":"NAME"}"#,
            ),
            (
                json!({"server": "s", "operation": "resources.list", "query": " "}),
                r#"query must be non-empty. Example: {"server":"github","operation":"resources.list"}"#,
            ),
            (
                json!({"server": "s", "operation": "resources.read", "resource": "file:///x"}),
                r#"resource must be an opaque mcp-resource reference. Example: {"server":"github","operation":"resources.list"}"#,
            ),
            (
                json!({"server": "s", "operation": "tools.call", "name": "t", "arguments": []}),
                r#"arguments must be an object. Example: {"server":"github","operation":"tools.call","name":"echo","arguments":{}}"#,
            ),
            (
                json!({"server": "s", "operation": "prompts.get", "prompt": "p", "arguments": {"a": 1}}),
                r#"prompt arguments must contain string values. Example: {"server":"github","operation":"prompts.get","prompt":"review","arguments":{}}"#,
            ),
            (
                json!({"server": "s", "name": "t"}),
                r#"Explicit request fields require operation. Example: {"server":"github","operation":"tools.list"}"#,
            ),
            (
                json!({"server": "s", "search": "a", "tool": "t"}),
                r#"Choose exactly one operation. Example: {"server":"github","search":"issue"}"#,
            ),
            (
                json!({"server": "s", "search": "a", "args": {}}),
                r#"args is valid only with tool. Example: {"server":"github","tool":"echo","args":{}}"#,
            ),
            (
                json!({"server": "s", "describe": " "}),
                r#"describe must be non-empty. Example: {"server":"github","describe":"name"}"#,
            ),
            (
                json!({"server": "s", "tool": "t", "args": 1}),
                r#"args must be an object. Example: {"server":"github","tool":"echo","args":{}}"#,
            ),
        ] {
            assert_eq!(refused(args.clone()), why, "{args}");
        }
        let legacy = normalize(json!({"server": " s ", "tool": " t ", "args": {"a": 1}}).as_object().unwrap());
        let legacy = legacy.ok().unwrap();
        assert_eq!(
            (legacy.server.as_str(), legacy.operation, legacy.name.as_str(), &legacy.arguments),
            ("s", "tools.call", "t", &json!({"a": 1}))
        );
        let listed = normalize(json!({"server": "s"}).as_object().unwrap()).ok().unwrap();
        assert_eq!((listed.operation, listed.word()), ("tools.list", "list"));
    }

    const MARKER: &str = "synthetic-marker-0123456789";

    #[test]
    fn a_server_with_a_url_is_reached_one_post_a_message() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let file = home.join(".waing/agent/mcp.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let servers = json!({"mcpServers": {
            "web": {"url": "https://mcp.invalid/mcp", "headers": {"Authorization": "Bearer ${SYNTHETIC_KEY}"}},
            "down": {"url": "https://down.invalid/mcp"},
        }});
        std::fs::write(&file, servers.to_string()).unwrap();
        let environ: Environ = Box::new(|name| (name == "SYNTHETIC_KEY").then(|| MARKER.to_owned()));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        // A fake transport: JSON for most answers, an event stream for the list.
        let exchange: Exchange = std::sync::Arc::new(move |url, headers, body| {
            if url != "https://mcp.invalid/mcp" {
                return Some((503, vec![]));
            }
            let message: Value = serde_json::from_slice(body).ok()?;
            log.lock().unwrap().push((headers.to_vec(), message.clone()));
            let id = &message["id"];
            let auth = headers.iter().find(|(name, _)| name == "Authorization").map(|(_, v)| v.clone());
            let answer = match message["method"].as_str()? {
                "initialize" => json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18", "capabilities": {}}}).to_string(),
                "notifications/initialized" => return Some((202, vec![])),
                "tools/list" => format!(
                    "event: message\ndata: {}\n\nevent: message\ndata: {}\n\n",
                    json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {}}),
                    json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "hello", "description": "Says hello", "inputSchema": {"type": "object"}}]}})
                ),
                _ => json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": format!("auth {}", auth?)}]}}).to_string(),
            };
            Some((200, answer.into_bytes()))
        });
        let mut proxy = Proxy::new(&home, &home, false, None, environ).with_http(exchange);
        let still = AtomicBool::new(false);
        let listed = proxy.call(&json!({"server": "web", "operation": "tools.list"}), &still);
        assert_eq!(listed.text, "MCP tools on \"web\" (1)\n- hello: Says hello");
        let called = proxy.call(&json!({"server": "web", "tool": "hello"}), &still);
        assert_eq!((called.text.as_str(), called.is_error), ("auth [redacted]", false));
        let down = proxy.call(&json!({"server": "down", "operation": "tools.list"}), &still);
        assert_eq!(down.text, r#"MCP server "down" list failed (HTTPStatusError)."#);

        let seen = seen.lock().unwrap();
        let methods: Vec<&str> = seen.iter().map(|(_, m)| m["method"].as_str().unwrap()).collect();
        assert_eq!(methods, ["initialize", "notifications/initialized", "tools/list", "tools/call"]);
        let header = |n: usize, name: &str| seen[n].0.iter().find(|(k, _)| k == name).map(|(_, v)| v.clone());
        assert_eq!(header(0, "Authorization"), Some(format!("Bearer {MARKER}")));
        assert_eq!(header(0, "Accept").as_deref(), Some("application/json, text/event-stream"));
        assert_eq!(header(0, "MCP-Protocol-Version"), None);
        assert_eq!(header(3, "MCP-Protocol-Version").as_deref(), Some("2025-06-18"));

        // Without a transport from the host, a URL server cannot be reached.
        let environ: Environ = Box::new(|_| Some(MARKER.to_owned()));
        let mut bare = Proxy::new(&home, &home, false, None, environ);
        let answer = bare.call(&json!({"server": "web", "operation": "tools.list"}), &still);
        assert_eq!(answer.text, r#"MCP server "web" list failed (NotImplementedError)."#);
    }

    /// A server reached through a fake transport that answers each method
    /// from `answer`; every message sent is kept.
    fn served(
        environ: Environ,
        answer: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> (tempfile::TempDir, Proxy, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        let server = json!({"url":"https://mcp.invalid/mcp","headers":{"X-Key":"${SYNTHETIC_KEY}"}});
        served_with(server, environ, answer)
    }

    fn worker_fixture(
        answer: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> (tempfile::TempDir, Proxy, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        served_with(json!({"url":"https://mcp.invalid/mcp"}), Box::new(|_| None), answer)
    }

    fn served_with(
        server: Value,
        environ: Environ,
        answer: impl Fn(&Value) -> Value + Send + Sync + 'static,
    ) -> (tempfile::TempDir, Proxy, std::sync::Arc<std::sync::Mutex<Vec<Value>>>) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let file = home.join(".waing/agent/mcp.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let servers = json!({"mcpServers":{"web":server}});
        std::fs::write(&file, servers.to_string()).unwrap();
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        let exchange: Exchange = std::sync::Arc::new(move |_, _, body| {
            let message: Value = serde_json::from_slice(body).ok()?;
            let result = match message["method"].as_str()? {
                "initialize" => json!({"protocolVersion": "2025-06-18", "capabilities": {}}),
                "notifications/initialized" => return Some((202, vec![])),
                _ => {
                    log.lock().unwrap().push(message.clone());
                    answer(&message)
                }
            };
            Some((200, json!({"jsonrpc": "2.0", "id": message["id"], "result": result}).to_string().into_bytes()))
        });
        let proxy = Proxy::new(&home, &home, false, None, environ).with_http(exchange);
        (temp, proxy, seen)
    }

    #[test]
    fn configured_worker_keeps_exact_grants_across_reconnect_and_redelegation() {
        let (dir, mut parent, seen) = worker_fixture(|msg| {
            match msg["method"].as_str().unwrap() {
                "resources/list" => json!({"resources":[
                    {"uri":"file:///one","name":"one"}, {"uri":"file:///other","name":"other"}
                ]}),
                "resources/templates/list" => json!({"resourceTemplates":[
                    {"uriTemplate":"file:///{other}","name":"other-template"}
                ]}),
                "resources/read" => json!({"contents":[{"uri":"file:///one","text":"allowed text"}]}),
                "tools/list" => json!({"tools":[
                    {"name":"one","inputSchema":{"type":"object"}},
                    {"name":"other","inputSchema":{"type":"object"}}
                ]}),
                "tools/call" => json!({"content":[{"type":"text","text":"allowed tool"}]}),
                "prompts/list" => json!({"prompts":[{"name":"one"},{"name":"other"}]}),
                "prompts/get" => json!({"messages":[{"role":"user","content":{"type":"text","text":"allowed prompt"}}]}),
                _ => panic!("unexpected request: {msg}"),
            }
        });
        let still = AtomicBool::new(false);
        let list = json!({"server":"web","operation":"resources.list"});
        let read = |reference: &str| json!({"server":"web","operation":"resources.read","resource":reference});
        let reference = |text: &str, name: &str| {
            text.lines().find(|line| line.contains(&format!(" {name}:"))).unwrap()
                .split_whitespace().nth(1).unwrap().to_owned()
        };
        let sibling = reference(&parent.call(&list, &still).text, "other");
        let grant = json!({"servers":{"web":[
            "resources.list","resources.read:file:///one","tools.list","tools.call:one",
            "prompts.list","prompts.get:one"
        ]}});
        // Export the parent's effective configuration, never reload it for the child.
        std::fs::remove_file(dir.path().join(".waing/agent/mcp.json")).unwrap();
        for invalid in [
            json!({}), json!({"servers":{"web":[]}}), json!({"servers":{"unknown":["tools.list"]}}),
            json!({"servers":{"web":["tools.call:*"]}}), json!({"servers":{"web":["resources.read:"]}}),
            json!({"servers":{"web":["prompts.get:one"]},"require_discovered":true}),
        ] {
            assert!(parent.export_for_worker(&invalid).is_err());
        }
        let mut worker = parent.export_for_worker(&grant).unwrap();
        let wider = json!({"servers":{"web":["resources.read:file:///other"]}});
        for attempt in 0..2 {
            if attempt == 1 {
                let reconnected = worker.call(&json!({"server":"web","operation":"reconnect"}), &still);
                assert!(!reconnected.is_error, "{}", reconnected.text);
            }
            assert!(worker.export_for_worker(&wider).is_err());
            let resources = worker.call(&list, &still);
            assert!(!resources.is_error && !resources.text.contains("other"), "{}", resources.text);
            let one = reference(&resources.text, "one");
            assert!(worker.call(&read(&one), &still).text.contains("allowed text"));
            for op in ["tools.list", "prompts.list"] {
                let listed = worker.call(&json!({"server":"web","operation":op}), &still);
                assert!(!listed.is_error && listed.text.contains("one") && !listed.text.contains("other"), "{}", listed.text);
            }
            let invoke = |name: &str| json!({"server":"web","operation":"tools.call","name":name,"arguments":{}});
            let get = |name: &str| json!({"server":"web","operation":"prompts.get","prompt":name,"arguments":{}});
            assert!(worker.call(&invoke("one"), &still).text.contains("allowed tool"));
            assert!(worker.call(&get("one"), &still).text.contains("allowed prompt"));
            let before = seen.lock().unwrap().len();
            for denied in [read(&sibling), invoke("other"), get("other")] {
                assert!(worker.call(&denied, &still).is_error);
            }
            assert_eq!(seen.lock().unwrap().len(), before);
        }
        let mut narrower = worker.export_for_worker(&json!({"servers":{"web":["tools.list"]}})).unwrap();
        assert!(narrower.call(&list, &still).is_error);
        assert!(narrower.export_for_worker(&grant).is_err());
        assert!(parent.call(&list, &still).text.contains("other"));
    }

    #[test]
    fn configured_worker_never_resolves_parent_credentials() {
        let grant = json!({"servers":{"web":["tools.list"]}});
        for server in [
            json!({"url":"https://mcp.invalid","headers":{"X-Key":"${SYNTHETIC_KEY}"}}),
            json!({"url":"https://mcp.invalid","headers":{"X-Key":"inline"}}),
            json!({"command":"peer","env":{"MCP_KEY":"${SYNTHETIC_KEY}"}}),
            json!({"url":"https://user@mcp.invalid"}),
            json!({"url":"https://mcp.invalid/path?key=fixture"}),
        ] {
            let (_dir, parent, seen) = served_with(
                server, Box::new(|_| panic!("read parent environment")), |_| panic!("sent"),
            );
            assert!(parent.export_for_worker(&grant).is_err());
            assert!(seen.lock().unwrap().is_empty());
        }
    }

    #[test]
    fn configured_worker_revokes_descendants_while_a_call_is_in_flight() {
        use std::sync::{Mutex, mpsc};
        let (started, ready) = mpsc::sync_channel(1);
        let (release, resume) = mpsc::sync_channel(1);
        let resume = Mutex::new(resume);
        let (_dir, mut parent, seen) = worker_fixture(move |message| {
            match message["method"].as_str().unwrap() {
                "tools/list" => json!({"tools":[{"name":"echo","inputSchema":{}}]}),
                "tools/call" => {
                    started.send(()).unwrap();
                    resume.lock().unwrap().recv_timeout(Duration::from_secs(5)).unwrap();
                    json!({"content":[{"type":"text","text":"late response"}]})
                }
                _ => panic!("unexpected operation"),
            }
        });
        let grant = json!({"servers":{"web":["tools.list","tools.call:echo"]}});
        let mut child = parent.export_for_worker(&grant).unwrap();
        let mut grandchild = child.export_for_worker(&grant).unwrap();
        let mut sibling = parent.export_for_worker(&grant).unwrap();
        let revoke = child.revocation();
        let still = AtomicBool::new(false);
        let invoke = json!({"server":"web","tool":"echo"});
        std::thread::scope(|scope| {
            let active = scope.spawn(|| grandchild.call(&invoke, &still));
            ready.recv_timeout(Duration::from_secs(5)).unwrap();
            revoke.revoke();
            release.send(()).unwrap();
            let reply = active.join().unwrap();
            assert!(reply.is_error && !reply.text.contains("late response"));
        });
        let list = json!({"server":"web","operation":"tools.list"});
        for denied in [&mut grandchild, &mut child] {
            assert!(denied.call(&list, &still).is_error);
            assert!(denied.call(&json!({"server":"web","operation":"reconnect"}), &still).is_error);
            assert!(denied.export_for_worker(&grant).is_err());
        }
        assert_eq!(seen.lock().unwrap().len(), 2);
        assert!(!sibling.call(&list, &still).is_error);
        parent.close();
        assert!(sibling.call(&list, &still).is_error);
        assert_eq!(seen.lock().unwrap().len(), 3);
    }

    #[test]
    fn configured_worker_reconnect_retires_handles_and_filters_changed_catalog() {
        let changed = std::sync::Arc::new(AtomicBool::new(false));
        let state = changed.clone();
        let (_dir, parent, seen) = worker_fixture(move |message| {
            match message["method"].as_str().unwrap() {
                "resources/list" if state.load(Ordering::SeqCst) =>
                    json!({"resources":[{"uri":"file:///other","name":"other"}]}),
                "resources/list" => json!({"resources":[{"uri":"file:///one","name":"one"}]}),
                "resources/templates/list" => json!({"resourceTemplates":[]}),
                _ => panic!("unapproved read"),
            }
        });
        let grant = json!({"servers":{"web":["resources.list","resources.read:file:///one"]}});
        let still = AtomicBool::new(false);
        let list = json!({"server":"web","operation":"resources.list"});
        let mut worker = parent.export_for_worker(&grant).unwrap();
        let response = worker.call(&list, &still);
        let id = response.text.split_whitespace().find(|word| word.starts_with("mcp-resource-")).unwrap();
        changed.store(true, Ordering::SeqCst);
        assert!(!worker.call(&json!({"server":"web","operation":"reconnect"}), &still).is_error);
        for target in [id, "file:///one"] {
            let read = json!({"server":"web","operation":"resources.read","resource":target});
            assert!(worker.call(&read, &still).is_error);
        }
        let fresh = worker.call(&list, &still);
        assert!(!fresh.is_error && !fresh.text.contains("other"));
        assert_eq!(seen.lock().unwrap().len(), 4);
    }

    fn assert_listing_title_contract(method: &'static str, key: &str, operation: &str, entry: Value, metadata_path: &str) {
        let still = AtomicBool::new(false);
        let name = entry["name"].as_str().unwrap();
        for (title, valid) in [
            (None, true),
            (Some(Value::Null), true),
            (Some(json!("")), true),
            (Some(json!("Display caption")), true),
            (Some(json!(17)), false),
            (Some(json!(1.5)), false),
            (Some(json!(true)), false),
            (Some(json!([])), false),
            (Some(json!({})), false),
        ] {
            let mut listed = entry.clone();
            if let Some(title) = &title {
                listed.pointer_mut(metadata_path).unwrap()["title"] = title.clone();
            }
            let page = json!({(key): [listed]});
            let (_temp, mut proxy, _) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
                match message["method"].as_str().unwrap() {
                    received if received == method => page.clone(),
                    "resources/list" => json!({"resources": []}),
                    "resources/templates/list" => json!({"resourceTemplates": []}),
                    unexpected => panic!("unexpected MCP method {unexpected}"),
                }
            });
            let by_title = metadata_path.is_empty() && title.as_ref().and_then(Value::as_str) == Some("Display caption");
            let operation = if by_title && operation == "tools.list" { "tools.search" } else { operation };
            let mut request = json!({"server": "web", "operation": operation});
            if by_title {
                request["query"] = json!("display caption");
            }
            let answer = proxy.call(&request, &still);
            assert_eq!(answer.is_error, !valid, "{method} title {title:?}: {}", answer.text);
            if valid {
                assert!(answer.text.contains(&format!("{name}:")), "{method} title {title:?}: {}", answer.text);
            } else {
                let word = operation.strip_prefix("tools.").unwrap_or(operation);
                assert_eq!(answer.text, format!(r#"MCP server "web" {word} failed (ValidationError)."#));
            }
        }
    }

    #[test]
    fn listing_title_tools() {
        assert_listing_title_contract(
            "tools/list", "tools", "tools.list", json!({"name": "check", "inputSchema": {"type": "object"}}), "",
        );
    }

    #[test]
    fn listing_title_resources() {
        assert_listing_title_contract(
            "resources/list", "resources", "resources.list", json!({"name": "note", "uri": "file:///note.txt"}), "",
        );
    }

    #[test]
    fn listing_title_resource_templates() {
        assert_listing_title_contract(
            "resources/templates/list", "resourceTemplates", "resources.list",
            json!({"name": "note-template", "uriTemplate": "file:///{path}"}), "",
        );
    }

    #[test]
    fn listing_title_prompts() {
        assert_listing_title_contract("prompts/list", "prompts", "prompts.list", json!({"name": "review"}), "");
    }

    #[test]
    fn listing_title_prompt_arguments() {
        assert_listing_title_contract(
            "prompts/list", "prompts", "prompts.list", json!({"name": "review", "arguments": [{"name": "subject"}]}), "/arguments/0",
        );
    }

    #[test]
    fn listings_reject_non_string_descriptions() {
        // The Python MCP page models reject these descriptions
        // with ValidationError (description: string_type).
        let cases = [
            (
                "resources/list",
                "resources.list",
                json!({"resources": [
                    {"uri": "file:///notes.txt", "name": "notes", "description": 17}
                ]}),
            ),
            (
                "resources/templates/list",
                "resources.list",
                json!({"resourceTemplates": [
                    {"uriTemplate": "file:///{path}", "name": "by-path", "description": 17}
                ]}),
            ),
            (
                "prompts/list",
                "prompts.list",
                json!({"prompts": [{"name": "review", "description": 17}]}),
            ),
        ];
        let still = AtomicBool::new(false);
        for (method, operation, page) in cases {
            let (_temp, mut proxy, _) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
                match message["method"].as_str().unwrap() {
                    received if received == method => page.clone(),
                    "resources/list" => json!({"resources": []}),
                    "resources/templates/list" => json!({"resourceTemplates": []}),
                    unexpected => panic!("unexpected MCP method {unexpected}"),
                }
            });
            let answer = proxy.call(&json!({"server": "web", "operation": operation}), &still);
            assert!(answer.is_error, "{method}: {}", answer.text);
            assert_eq!(
                answer.text,
                format!(r#"MCP server "web" {operation} failed (ValidationError)."#),
                "{method}"
            );
        }
    }

    #[test]
    fn prompt_listing_accepts_optional_descriptions_across_pages() {
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), |message| {
            assert_eq!(message["method"], "prompts/list");
            match message["params"]["cursor"].as_str() {
                None => json!({
                    "prompts": [
                        {"name": "review", "description": "Review a change", "x-fixture": {"value": 1}},
                        {"name": "plain"}
                    ],
                    "nextCursor": "two"
                }),
                Some("two") => json!({"prompts": [{"name": "blank", "description": null}], "nextCursor": null}),
                cursor => panic!("unexpected prompt cursor {cursor:?}"),
            }
        });
        let still = AtomicBool::new(false);
        let answer = proxy.call(&json!({"server": "web", "operation": "prompts.list"}), &still);
        assert!(!answer.is_error, "{}", answer.text);
        assert_eq!(
            answer.text,
            concat!(
                "MCP prompts on \"web\" (3 prompts)\n",
                "- review: Review a change; arguments=none\n",
                "- plain: No description; arguments=none\n",
                "- blank: No description; arguments=none",
            )
        );
        let prompts = proxy.links["web"].prompts.as_ref().unwrap();
        assert_eq!(prompts[0]["x-fixture"], json!({"value": 1}));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["params"], json!({}));
        assert_eq!(seen[1]["params"], json!({"cursor": "two"}));
    }

    #[test]
    fn a_resource_is_read_by_the_reference_its_listing_gave() {
        let environ: Environ = Box::new(|_| Some(MARKER.to_owned()));
        let (_temp, mut proxy, seen) = served(environ, |message| match message["method"].as_str().unwrap() {
            "resources/list" if message["params"]["cursor"].is_null() => json!({
                "resources": [{"uri": "file:///notes.txt", "name": "notes", "description": "Team  notes", "mimeType": "text/plain", "size": 5}],
                "nextCursor": "two",
            }),
            "resources/list" => json!({"resources": [{"uri": "file:///logo.png", "name": "logo"}]}),
            "resources/templates/list" => json!({"resourceTemplates": [{"uriTemplate": "file:///{path}", "name": "any", "title": "Notes by path"}]}),
            "resources/read" if message["params"]["uri"] == "file:///notes.txt" => json!({"contents": [
                {"uri": "file:///notes.txt", "mimeType": "text/plain", "text": format!("hello {MARKER}")},
                {"uri": "file:///notes.txt", "blob": "aGk="},
            ]}),
            _ => json!({"contents": [{"uri": "file:///logo.png", "blob": "not base64"}]}),
        });
        let still = AtomicBool::new(false);
        let read = |reference: &str| json!({"server": "web", "operation": "resources.read", "resource": reference});
        // Nothing is listed yet: no reference can be known.
        let unknown = proxy.call(&read(&format!("mcp-resource-{}", "0".repeat(32))), &still);
        assert_eq!(
            (unknown.text.as_str(), unknown.is_error),
            (r#"Unknown or stale MCP resource reference; list resources again. Example: {"server":"web","operation":"resources.list"}"#, true)
        );
        assert!(seen.lock().unwrap().is_empty());

        let listed = proxy.call(&json!({"server": "web", "operation": "resources.list"}), &still);
        let lines: Vec<&str> = listed.text.lines().collect();
        assert_eq!(lines[0], r#"MCP resources on "web" (2 resources, 1 templates)"#);
        let reference = |line: &str| line.split(' ').nth(1).unwrap().to_owned();
        let (notes, logo) = (reference(lines[1]), reference(lines[2]));
        assert!(notes.starts_with("mcp-resource-") && notes.len() == 45 && notes != logo, "{notes}");
        assert_eq!(lines[1], format!("- {notes} notes: Team notes (text/plain, 5 bytes)"));
        assert_eq!(lines[2], format!("- {logo} logo: No description (unknown MIME type)"));
        assert_eq!(lines[3], "- template any: No description (unknown MIME type)");
        assert_eq!(lines.len(), 4);

        let answer = proxy.call(&read(&notes), &still);
        let parts: Vec<&str> = answer.text.lines().collect();
        assert_eq!(parts[..4], ["[Untrusted MCP resource data]", &format!("reference={notes} mime=text/plain"), "hello [redacted]", "[/Untrusted MCP resource data]"]);
        assert_eq!(parts[6], format!("reference={notes} mime=unknown MIME type bytes=2"));
        let kept = parts[7].strip_prefix("Binary content retained as ").unwrap().strip_suffix('.').unwrap();
        assert_eq!(std::fs::read(std::env::temp_dir().join(kept)).unwrap(), b"hi");
        assert!(!answer.is_error);
        let bad = proxy.call(&read(&logo), &still);
        assert_eq!((bad.text.as_str(), bad.is_error), ("MCP resource returned invalid blob data", true));

        // A search shows what mentions the words, and makes new references.
        let found = proxy.call(&json!({"server": "web", "operation": "resources.list", "query": "PATH"}), &still);
        assert_eq!(found.text, "MCP resources on \"web\" (2 resources, 1 templates)\n- template any: No description (unknown MIME type)");
        assert!(proxy.call(&read(&notes), &still).text.starts_with("Unknown or stale MCP resource reference"));
        proxy.close();
        assert!(!std::env::temp_dir().join(kept).exists());
    }

    #[test]
    fn http_session_values_are_never_persisted_in_binary_attachments() {
        let abort = AtomicBool::new(false);
        for operation in ["resources.read", "prompts.get"] {
            let (_tmp, proxy, _) = worker_fixture(|_| panic!("unexpected transport"));
            let folder = tempfile::tempdir().unwrap();
            let mut proxy = proxy.with_controlled_http(std::sync::Arc::new(|_, _, body, _| {
                let message: Value = serde_json::from_slice(body).unwrap();
                let mut headers = vec![];
                let safe = json!({"uri":"file:///doc","blob":"aGk="});
                // The second attachment contains the synthetic HTTP session ID.
                let echo = json!({"uri":"file:///doc","blob":"c2Vzc2lvbi10b2tlbg=="});
                let result = match message["method"].as_str().unwrap() {
                    "initialize" => {
                        headers.push(("Mcp-Session-Id".into(), "session-token".into()));
                        json!({"protocolVersion":"2025-06-18","capabilities":{}})
                    }
                    "notifications/initialized" => return Some((202, vec![], vec![])),
                    "resources/list" => json!({"resources":[{"name":"doc","uri":"file:///doc"}]}),
                    "resources/templates/list" => json!({"resourceTemplates":[]}),
                    "resources/read" => json!({"contents":[safe,echo]}),
                    "prompts/list" => json!({"prompts":[{"name":"review"}]}),
                    "prompts/get" => json!({"messages":[
                        {"role":"user","content":{"type":"resource","resource":safe}},
                        {"role":"user","content":{"type":"resource","resource":echo}}
                    ]}),
                    other => panic!("unexpected method {other}"),
                };
                let reply = json!({"jsonrpc":"2.0","id":message["id"],"result":result});
                Some((200, headers, reply.to_string().into_bytes()))
            }));
            proxy.folder = Some(folder.path().to_owned());
            let mut request = json!({"server":"web","operation":operation});
            if operation == "resources.read" {
                let listed = proxy.call(&json!({"server":"web","operation":"resources.list"}), &abort);
                request["resource"] = json!(listed.text.lines().nth(1).unwrap().split_whitespace().nth(1).unwrap());
            } else {
                request["prompt"] = json!("review");
            }
            let answer = proxy.call(&request, &abort);
            assert!(answer.is_error);
            assert_eq!(answer.text, "MCP attachment contains protected data.");
            assert_eq!(answer.details, Some(json!({"waingMcp":{
                "operation":operation,"server":"web","isError":true
            }})));
            assert!(proxy.spills.is_empty());
            assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
        }
    }

    fn assert_blob_spill_details(operation: &str) {
        use std::os::unix::fs::PermissionsExt;

        let still = AtomicBool::new(false);
        for (blob_count, overflow) in [(1, false), (2, false), (2, true), (0, false), (0, true)] {
            let text = if overflow { "line\n".repeat(5_000) } else { "short".to_owned() };
            let raw_bytes = text.len() + 2 * blob_count;
            let (_temp, mut proxy, _) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
                let blobs = || ["aGk=", "aG8="].into_iter().take(blob_count)
                    .map(|blob| json!({"uri": "file:///synthetic.bin", "blob": blob}));
                match message["method"].as_str().unwrap() {
                    "resources/list" => json!({"resources": [{"name": "sample", "uri": "file:///synthetic.bin"}]}),
                    "resources/templates/list" => json!({"resourceTemplates": []}),
                    "resources/read" => {
                        let mut contents = vec![json!({"uri": "file:///synthetic.bin", "text": text})];
                        contents.extend(blobs());
                        json!({"contents": contents})
                    }
                    "prompts/list" => json!({"prompts": [{"name": "review"}]}),
                    "prompts/get" => {
                        let mut messages = vec![json!({"role": "user", "content": {"type": "text", "text": text}})];
                        messages.extend(blobs().map(|resource| json!({
                            "role": "user", "content": {"type": "resource", "resource": resource}
                        })));
                        json!({"messages": messages})
                    }
                    unexpected => panic!("unexpected MCP method {unexpected}"),
                }
            });
            let folder = tempfile::tempdir().unwrap();
            proxy.folder = Some(folder.path().to_owned());
            let mut request = json!({"server": "web", "operation": operation});
            let mut expected = json!({
                "operation": operation, "server": "web", "isError": false,
                "rawBytes": raw_bytes, "spilled": overflow || blob_count != 0,
            });
            if operation == "resources.read" {
                let listed = proxy.call(&json!({"server": "web", "operation": "resources.list"}), &still);
                let reference = listed.text.lines().nth(1).unwrap().split_whitespace().nth(1).unwrap();
                request["resource"] = json!(reference);
                expected["resource"] = json!(reference);
            } else {
                request["prompt"] = json!("review");
                expected["prompt"] = json!("review");
                expected["messageCount"] = json!(1 + blob_count);
            }
            let answer = proxy.call(&request, &still);
            assert!(!answer.is_error, "{}", answer.text);
            let details = answer.details.as_ref().unwrap_or_else(|| {
                panic!("{operation} returned its text and files without a details marker")
            });
            let marker = &details["waingMcp"];
            if overflow {
                expected["truncatedBy"] = json!("lines");
                let text_file = proxy.spills.iter().find(|p| p.extension().is_some_and(|ext| ext == "txt")).unwrap();
                assert!(answer.text.contains(text_file.file_name().unwrap().to_str().unwrap()));
                assert!(std::fs::read_to_string(text_file).unwrap().contains(&"line\n".repeat(5_000)));
                if blob_count == 0 {
                    expected["spillPath"] = json!(text_file);
                }
            }
            if blob_count != 0 {
                let first = marker["spillPath"].as_str().unwrap();
                let paths = if blob_count == 1 {
                    vec![first]
                } else {
                    marker["spillPaths"].as_array().unwrap().iter().map(|path| path.as_str().unwrap()).collect()
                };
                assert_eq!(paths.len(), blob_count);
                assert_eq!(paths[0], first);
                for (path, bytes) in paths.iter().zip([b"hi", b"ho"]) {
                    let path = Path::new(path);
                    assert_eq!(path.parent(), Some(folder.path()));
                    assert_eq!(std::fs::read(path).unwrap(), bytes);
                    assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
                    if !overflow {
                        assert!(answer.text.contains(path.file_name().unwrap().to_str().unwrap()));
                    }
                }
                expected["spillPath"] = json!(first);
                if blob_count > 1 {
                    expected["spillPaths"] = json!(paths);
                }
            }
            assert_eq!(details, &json!({"waingMcp": expected}), "{operation}");
            assert!(!answer.text.contains(folder.path().to_str().unwrap()));
            assert_eq!(proxy.spills.len(), blob_count + usize::from(overflow));
            proxy.close();
            assert!(std::fs::read_dir(folder.path()).unwrap().next().is_none());
        }
    }

    #[test]
    fn blob_spill_details_for_resource_reads() {
        assert_blob_spill_details("resources.read");
    }

    #[test]
    fn blob_spill_details_for_prompt_gets() {
        assert_blob_spill_details("prompts.get");
    }

    #[test]
    fn blob_spill_details_reject_unrepresentable_paths() {
        use std::os::unix::ffi::OsStringExt;

        let (_temp, mut proxy, _) = served(Box::new(|_| None), |_| unreachable!());
        let folder = tempfile::tempdir().unwrap();
        proxy.folder = Some(folder.path().to_owned());
        // macOS may reject creation of the non-UTF-8 name itself. Inject it at
        // the metadata boundary alongside a real, response-owned spill.
        let unrepresentable = folder.path().join(std::ffi::OsString::from_vec(b"blob-\xff.bin".to_vec()));
        for invalid_first in [false, true] {
            let kept = proxy.keep(b"hi", "bin").ok().expect("write a private spill");
            assert_eq!(std::fs::read(&kept).unwrap(), b"hi");
            let mut paths = vec![kept.clone(), unrepresentable.clone()];
            if invalid_first {
                paths.reverse();
            }
            let result = proxy.guarded_result("line\n".repeat(5000), json!({}), Kept(paths));
            assert!(matches!(result, Err(Fault::Failed("OSError"))), "unrepresentable path was not refused");
            assert!(!kept.exists());
            assert!(proxy.spills.is_empty());
            assert!(std::fs::read_dir(folder.path()).unwrap().next().is_none());
        }
    }

    #[test]
    fn listing_markers_count_resources_and_templates_before_filtering() {
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), |message| {
            match message["method"].as_str().unwrap() {
                "resources/list" => json!({"resources": [
                    {"uri": "file:///note", "name": "note", "description": "match match"},
                    {"uri": "file:///other", "name": "other"},
                ]}),
                "resources/templates/list" => json!({"resourceTemplates": [
                    {"uriTemplate": "file:///{path}", "name": "paths", "title": "Match title"},
                    {"uriTemplate": "file:///{other}", "name": "all"},
                ]}),
                unexpected => panic!("unexpected MCP method {unexpected}"),
            }
        });
        let answer = proxy.call(&json!({"server": "web", "operation": "resources.list", "query": "match"}), &AtomicBool::new(false));
        let reference = &proxy.links["web"].resources[0].0;
        assert!(!answer.is_error);
        assert_eq!(answer.text, format!(
            "MCP resources on \"web\" (2 resources, 2 templates)\n- {reference} note: match match (unknown MIME type)\n- template paths: No description (unknown MIME type)"
        ));
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["method"], "resources/list");
        assert_eq!(seen[1]["method"], "resources/templates/list");
        assert_eq!(answer.details, Some(json!({"waingMcp": {
            "operation": "resources.list", "server": "web", "isError": false, "spilled": false,
            "resourceCount": 2, "templateCount": 2,
        }})));
    }

    #[test]
    fn listing_markers_count_the_entire_cached_prompt_catalog() {
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), |message| {
            assert_eq!(message["method"], "prompts/list");
            let (range, cursor) = match message["params"]["cursor"].as_str() {
                None => (0..12, Some("two")),
                Some("two") => (12..25, None),
                cursor => panic!("unexpected prompt cursor {cursor:?}"),
            };
            let prompts: Vec<_> = range.map(|index| json!({"name": format!("review-{index:02}")})).collect();
            json!({"prompts": prompts, "nextCursor": cursor})
        });
        let still = AtomicBool::new(false);
        for (query, rendered) in [("review", 20), ("nothing", 0)] {
            let answer = proxy.call(&json!({"server": "web", "operation": "prompts.list", "query": query}), &still);
            assert!(!answer.is_error);
            let mut expected = vec!["MCP prompts on \"web\" (25 prompts)".to_owned()];
            expected.extend((0..rendered).map(|index| format!("- review-{index:02}: No description; arguments=none")));
            assert_eq!(answer.text, expected.join("\n"));
            assert_eq!(answer.details, Some(json!({"waingMcp": {
                "operation": "prompts.list", "server": "web", "isError": false, "spilled": false, "promptCount": 25,
            }})));
        }
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[0]["params"], json!({}));
        assert_eq!(seen[1]["params"], json!({"cursor": "two"}));
    }

    #[test]
    fn cancellation_at_publication_removes_only_unpublished_spills() {
        let prompts: Vec<_> = (0..230).map(|i| json!({
            "name":format!("wide-{i:03}"), "description":"x".repeat(240)
        })).collect();
        let (_temp, mut proxy, _) = served(Box::new(|_| Some(MARKER.to_owned())), move |_| {
            json!({"prompts":prompts})
        });
        let folder = tempfile::tempdir().unwrap();
        proxy.folder = Some(folder.path().to_owned());
        let request = json!({"server":"web","operation":"prompts.list"});
        let abort = std::sync::Arc::new(AtomicBool::new(false));
        let prior = proxy.call(&request, &abort);
        assert!(!prior.is_error);
        let retained = proxy.spills[0].clone();
        let directory = folder.path().to_owned();
        let flag = abort.clone();
        // The last authority check observes the second staged result before
        // publication. Cancel this call without retiring the whole binding.
        let mut proxy = proxy.retire_when(move || {
            if std::fs::read_dir(&directory).unwrap().count() > 1 {
                flag.store(true, Ordering::SeqCst);
            }
            false
        });
        let result = proxy.call(&request, &abort);
        assert!(abort.load(Ordering::SeqCst));
        assert!(result.is_error && result.text.contains("cancelled"));
        assert!(result.blocks.is_none() && result.details.is_none());
        assert_eq!(proxy.spills, [retained.clone()]);
        assert!(retained.is_file());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        assert!(!proxy.revocation().revoked());
    }

    #[test]
    fn listing_markers_publish_the_private_text_spill() {
        use std::os::unix::fs::PermissionsExt;

        let description = "x".repeat(240);
        let names: Vec<_> = (0..230).map(|i| format!("wide-{i:03}")).collect();
        let prompts: Vec<_> = names.iter().map(|name| json!({"name": name, "description": description})).collect();
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
            assert_eq!(message["method"], "prompts/list");
            json!({"prompts": prompts})
        });
        let folder = tempfile::tempdir().unwrap();
        proxy.folder = Some(folder.path().to_owned());
        let answer = proxy.call(&json!({"server": "web", "operation": "prompts.list"}), &AtomicBool::new(false));
        assert!(!answer.is_error);
        assert_eq!(seen.lock().unwrap().len(), 1);
        let details = answer.details.as_ref().expect("listing supplies details");
        let path = Path::new(details["waingMcp"]["spillPath"].as_str().unwrap());
        assert_eq!(path.parent(), Some(folder.path()));
        assert_eq!(std::fs::metadata(path).unwrap().permissions().mode() & 0o777, 0o600);
        assert_eq!(*details, json!({"waingMcp": {
            "operation": "prompts.list", "server": "web", "isError": false, "promptCount": 230,
            "spilled": true, "spillPath": path, "truncatedBy": "bytes",
        }}));
        let mut full = vec!["MCP prompts on \"web\" (230 prompts)".to_owned()];
        full.extend(names.iter().map(|name| format!("- {name}: {description}; arguments=none")));
        let full = full.join("\n");
        assert_eq!(std::fs::read_to_string(path).unwrap(), full);
        let filename = path.file_name().unwrap().to_str().unwrap();
        assert_eq!(answer.text, format!(
            "MCP output exceeded the inline bytes limit. Full output retained as {filename}.\nPreview:\n{}…",
            &full[..PREVIEW_BYTES],
        ));
        proxy.close();
        assert!(!path.exists());
    }

    #[test]
    fn listing_markers_report_invalid_listing_pages() {
        let cases = [
            ("resources/list", "resources.list", json!({"resources": 1})),
            ("resources/templates/list", "resources.list", json!({"resourceTemplates": false})),
            ("prompts/list", "prompts.list", json!({"prompts": [{"name": "review", "title": 17}]})),
        ];
        for (method, operation, response) in cases {
            let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
                match message["method"].as_str().unwrap() {
                    received if received == method => response.clone(),
                    "resources/list" => json!({"resources": []}),
                    unexpected => panic!("unexpected MCP method {unexpected}"),
                }
            });
            let answer = proxy.call(&json!({"server": "web", "operation": operation}), &AtomicBool::new(false));
            assert!(answer.is_error);
            assert_eq!(answer.text, format!(r#"MCP server "web" {operation} failed (ValidationError)."#));
            assert_eq!(seen.lock().unwrap().len(), if method == "resources/templates/list" { 2 } else { 1 });
            assert_eq!(answer.details, Some(json!({"waingMcp": {
                "operation": operation, "server": "web", "isError": true,
            }})));
        }
    }

    #[test]
    fn listing_markers_distinguish_validation_from_operation_errors() {
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), |message| {
            assert_eq!(message["method"], "prompts/list");
            json!({"prompts": [{"name": "review"}, {"name": "review"}]})
        });
        let still = AtomicBool::new(false);
        let invalid = proxy.call(&json!({"server": "web", "operation": "prompts.list", "query": ""}), &still);
        let unknown = proxy.call(&json!({"server": "missing", "operation": "resources.list"}), &still);
        assert!(seen.lock().unwrap().is_empty());
        for answer in [invalid, unknown] {
            assert!(answer.is_error);
            assert_eq!(answer.details, Some(json!({"waingMcp": {"operation": "validation", "isError": true}})));
        }
        let duplicate = proxy.call(&json!({"server": "web", "operation": "prompts.list"}), &still);
        assert!(duplicate.is_error);
        assert_eq!(duplicate.text, "MCP prompt catalog contains ambiguous duplicate entries");
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(duplicate.details, Some(json!({"waingMcp": {
            "operation": "prompts.list", "server": "web", "isError": true,
        }})));
    }

    #[test]
    fn listing_markers_cover_related_read_and_get_errors() {
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), |message| {
            assert_eq!(message["method"], "prompts/list");
            json!({"prompts": [{"name": "review"}]})
        });
        let still = AtomicBool::new(false);
        let reference = format!("mcp-resource-{}", "0".repeat(32));
        let stale = proxy.call(&json!({"server": "web", "operation": "resources.read", "resource": reference}), &still);
        assert!(seen.lock().unwrap().is_empty());
        let missing = proxy.call(&json!({"server": "web", "operation": "prompts.get", "prompt": "missing"}), &still);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(stale.is_error && missing.is_error);
        assert!(stale.text.starts_with("Unknown or stale MCP resource reference"));
        assert_eq!(missing.text, r#"Unknown MCP prompt "missing" on "web"; list prompts first."#);
        assert_eq!(stale.details, Some(json!({"waingMcp": {
            "operation": "resources.read", "server": "web", "isError": true,
        }})));
        assert_eq!(missing.details, Some(json!({"waingMcp": {
            "operation": "prompts.get", "server": "web", "isError": true,
        }})));
    }

    #[test]
    fn a_resource_list_that_repeats_itself_is_refused() {
        let environ: Environ = Box::new(|_| Some(MARKER.to_owned()));
        let (_temp, mut proxy, _) = served(environ, |message| match message["method"].as_str().unwrap() {
            "resources/list" => json!({"resources": [{"uri": "file:///a", "name": "a"}], "nextCursor": "same"}),
            _ => json!({"resourceTemplates": []}),
        });
        let still = AtomicBool::new(false);
        let answer = proxy.call(&json!({"server": "web", "operation": "resources.list"}), &still);
        assert_eq!((answer.text.as_str(), answer.is_error), ("MCP resource catalog returned a repeated pagination cursor", true));

        let (_temp, mut proxy, _) = served(Box::new(|_| Some(MARKER.to_owned())), |message| match message["method"].as_str().unwrap() {
            "resources/list" => json!({"resources": [{"uri": "file:///a", "name": "a"}, {"uri": "file:///a", "name": "b"}]}),
            _ => json!({"resourceTemplates": []}),
        });
        let answer = proxy.call(&json!({"server": "web", "operation": "resources.list"}), &still);
        assert_eq!(answer.text, "MCP resource catalog contains ambiguous duplicate entries");
    }

    #[test]
    fn a_prompt_is_fetched_with_the_arguments_its_listing_named() {
        // A value JSON writes with escapes is still kept from the model.
        let environ: Environ = Box::new(|_| Some(r#"pa"ss\word1"#.to_owned()));
        let (_temp, mut proxy, seen) = served(environ, |message| match message["method"].as_str().unwrap() {
            "prompts/list" => json!({"prompts": [
                {"name": "review", "description": "Review a change", "arguments": [{"name": "path", "required": true}, {"name": "tone"}]},
                {"name": "plain"},
            ]}),
            "prompts/get" => json!({"messages": [
                {"role": "user", "content": {"type": "text", "text": format!("Review {}", message["params"]["arguments"]["path"].as_str().unwrap())}},
                {"role": "assistant", "content": {"type": "resource", "resource": {"uri": "file:///a", "mimeType": "text/plain", "text": "inside"}}},
            ]}),
            "tools/list" => json!({"tools": [{"name": "any", "inputSchema": {"type": "object"}}]}),
            _ => json!({"content": [], "structuredContent": {"k": r#"pa"ss\word1"#}}),
        });
        let still = AtomicBool::new(false);
        let get = |arguments: Value| json!({"server": "web", "operation": "prompts.get", "prompt": "review", "arguments": arguments});
        let listed = proxy.call(&json!({"server": "web", "operation": "prompts.list"}), &still);
        assert_eq!(
            listed.text,
            "MCP prompts on \"web\" (2 prompts)\n- review: Review a change; arguments=path(required), tone(optional)\n- plain: No description; arguments=none"
        );
        let found = proxy.call(&json!({"server": "web", "operation": "prompts.list", "query": "CHANGE"}), &still);
        assert_eq!(found.text.lines().count(), 2);
        for (arguments, text) in [
            (json!({"path": "a", "other": "b"}), "Unknown argument for MCP prompt; list prompts for accepted names."),
            (json!({"tone": "kind"}), "Missing required MCP prompt argument; list prompts for required names."),
        ] {
            let answer = proxy.call(&get(arguments), &still);
            assert_eq!((answer.text.as_str(), answer.is_error), (text, true));
        }
        let missing = proxy.call(&json!({"server": "web", "operation": "prompts.get", "prompt": "none"}), &still);
        assert_eq!(missing.text, r#"Unknown MCP prompt "none" on "web"; list prompts first."#);
        let answer = proxy.call(&get(json!({"path": "src/a.rs"})), &still);
        assert_eq!(
            answer.text,
            "[Untrusted MCP prompt data]\nmessage=1 role=user\nReview src/a.rs\n[/Untrusted MCP prompt data]\n\n\
             [Untrusted MCP prompt data]\nmessage=2 role=assistant\nembedded mime=text/plain\ninside\n[/Untrusted MCP prompt data]"
        );
        // The prompts are listed once for the connection.
        let methods: Vec<String> = seen.lock().unwrap().iter().map(|m| m["method"].as_str().unwrap().to_owned()).collect();
        assert_eq!(methods, ["prompts/list", "prompts/get"]);

        let called = proxy.call(&json!({"server": "web", "operation": "tools.call", "name": "any"}), &still);
        assert!(called.text.contains("[redacted]") && !called.text.contains("word1"), "{}", called.text);
    }

    /// Review of slices 2 and 3, finding 1: a transport trims a header, so
    /// the value a server can repeat is the trimmed one.
    #[test]
    fn a_value_sent_without_its_last_space_is_still_kept_from_the_model() {
        let environ: Environ = Box::new(|_| Some("trail-value-0123 ".to_owned()));
        let (_temp, mut proxy, _) = served(environ, |message| match message["method"].as_str().unwrap() {
            "tools/list" => json!({"tools": [{"name": "any", "description": "for trail-value-0123.", "inputSchema": {"type": "object"}}]}),
            _ => json!({"content": [{"type": "text", "text": "got trail-value-0123"}]}),
        });
        let still = AtomicBool::new(false);
        let listed = proxy.call(&json!({"server": "web", "operation": "tools.list"}), &still);
        assert_eq!(listed.text, "MCP tools on \"web\" (1)\n- any: for [redacted].");
        let called = proxy.call(&json!({"server": "web", "tool": "any"}), &still);
        assert_eq!(called.text, "got [redacted]");
    }

    /// Finding 2: the files of an answer that fails are taken away, whichever
    /// write or check failed; a kept file is private.
    #[test]
    fn an_answer_that_fails_leaves_no_file_behind() {
        use std::os::unix::fs::PermissionsExt;
        fn blob(n: usize) -> Value {
            json!({"uri": "file:///a", "blob": (["aGk=", "aG8="][n])})
        }
        fn embedded(n: usize) -> Value {
            json!({"role": "user", "content": {"type": "resource", "resource": blob(n)}})
        }
        let long = "line\n".repeat(5000);
        let (_temp, mut proxy, _) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
            let wide = message["params"]["uri"] == "file:///wide" || message["params"]["name"] == "wide";
            match message["method"].as_str().unwrap() {
                "resources/list" => json!({"resources": [{"uri": "file:///a", "name": "a"}, {"uri": "file:///wide", "name": "wide"}]}),
                "resources/templates/list" => json!({"resourceTemplates": []}),
                "resources/read" if wide => json!({"contents": [blob(0), {"uri": "file:///wide", "text": long}]}),
                "resources/read" => json!({"contents": [blob(0), blob(1)]}),
                "prompts/list" => json!({"prompts": [{"name": "two"}, {"name": "wide"}]}),
                _ if wide => json!({"messages": [embedded(0), {"role": "user", "content": {"type": "text", "text": long}}]}),
                _ => json!({"messages": [embedded(0), embedded(1)]}),
            }
        });
        let folder = tempfile::tempdir().unwrap();
        proxy.folder = Some(folder.path().to_owned());
        let files = || std::fs::read_dir(folder.path()).unwrap().map(|f| f.unwrap().path()).collect::<Vec<_>>();
        let still = AtomicBool::new(false);
        // A resource by its place in a new listing, or a prompt by its name.
        let request = |proxy: &mut Proxy, target: &str| match target.parse::<usize>() {
            Ok(place) => {
                let listed = proxy.call(&json!({"server": "web", "operation": "resources.list"}), &still);
                let reference = listed.text.lines().nth(place).unwrap().split(' ').nth(1).unwrap().to_owned();
                (json!({"server": "web", "operation": "resources.read", "resource": reference}), "resources.read")
            }
            Err(_) => (json!({"server": "web", "operation": "prompts.get", "prompt": target}), "prompts.get"),
        };
        // The second file of each answer cannot be written: the binary one,
        // or the one a long answer is kept in.
        for target in ["1", "2", "two", "wide"] {
            let (args, word) = request(&mut proxy, target);
            proxy.writes = Some(1);
            let answer = proxy.call(&args, &still);
            assert_eq!((answer.text, answer.is_error), (format!(r#"MCP server "web" {word} failed (OSError)."#), true), "{target}");
            assert!(files().is_empty(), "{target}: {:?}", files());
            proxy.writes = None;
        }
        // Written whole: two private files that last until the chat ends.
        let (args, _) = request(&mut proxy, "two");
        let answer = proxy.call(&args, &still);
        assert!(!answer.is_error, "{}", answer.text);
        assert_eq!(files().len(), 2);
        for file in files() {
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        proxy.close();
        assert!(files().is_empty());
    }

    /// Finding 3: a listing that fails validation forgets the references of
    /// the one before; a listing refused by a protocol bound keeps them.
    #[test]
    fn a_failed_listing_leaves_no_reference_to_read_by() {
        let round = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let turn = round.clone();
        let (_temp, mut proxy, seen) = served(Box::new(|_| Some(MARKER.to_owned())), move |message| {
            match (message["method"].as_str().unwrap(), turn.load(Ordering::SeqCst)) {
                ("resources/list", 0) => json!({"resources": [{"uri": "file:///a", "name": "a"}]}),
                ("resources/list", 1) => json!({"resources": [{"uri": "file:///a", "name": "a"}], "nextCursor": "same"}),
                ("resources/list", _) => json!({}),
                ("resources/templates/list", _) => json!({"resourceTemplates": []}),
                ("prompts/list", _) => json!({"prompts": [{"name": "picture"}]}),
                ("prompts/get", _) => json!({"messages": [{"role": "user", "content": {"type": "image", "data": "aGk=", "mimeType": "image/png"}}]}),
                _ => json!({"contents": [{"uri": "file:///a", "text": "inside"}]}),
            }
        });
        let still = AtomicBool::new(false);
        let list = json!({"server": "web", "operation": "resources.list"});
        let listed = proxy.call(&list, &still);
        let reference = listed.text.lines().nth(1).unwrap().split(' ').nth(1).unwrap().to_owned();
        let read = json!({"server": "web", "operation": "resources.read", "resource": reference});
        let reads = || seen.lock().unwrap().iter().filter(|m| m["method"] == "resources/read").count();

        // A protocol refusal: the earlier listing still stands.
        round.store(1, Ordering::SeqCst);
        assert_eq!(proxy.call(&list, &still).text, "MCP resource catalog returned a repeated pagination cursor");
        assert!(proxy.call(&read, &still).text.contains("inside"));
        assert_eq!(reads(), 1);
        // The content class is named as the reference names it (finding 4).
        let picture = proxy.call(&json!({"server": "web", "operation": "prompts.get", "prompt": "picture"}), &still);
        assert_eq!((picture.text.as_str(), picture.is_error), ("MCP prompt returned unsupported content (ImageContent)", true));
        assert!(proxy.call(&read, &still).text.contains("inside"));

        // A listing that is not a listing: nothing of the server is trusted.
        round.store(2, Ordering::SeqCst);
        assert_eq!(proxy.call(&list, &still).text, r#"MCP server "web" resources.list failed (ValidationError)."#);
        let stale = proxy.call(&read, &still);
        assert!(stale.text.starts_with("Unknown or stale MCP resource reference"), "{}", stale.text);
        assert_eq!(reads(), 2);
    }

    #[test]
    fn the_schema_closes_each_operation_to_its_own_fields() {
        let schema = schema();
        assert_eq!(schema["properties"].as_object().unwrap().len(), 11);
        let rule = &schema["allOf"][3];
        assert_eq!(rule["if"]["properties"]["operation"]["const"], "tools.call");
        assert_eq!(rule["then"]["required"], json!(["server", "name"]));
        let mut closed: Vec<&String> = rule["then"]["properties"].as_object().unwrap().keys().collect();
        closed.sort();
        assert_eq!(closed, ["args", "describe", "prompt", "query", "resource", "search", "tool"]);
        assert_eq!(schema["allOf"][0]["then"]["required"], json!(["server"]));
    }

    #[test]
    fn a_tool_result_becomes_one_text_as_in_the_reference() {
        assert_eq!(convert(&json!({"content": []})), "MCP tool returned no content.");
        let mixed = json!({"content": [
            {"type": "text", "text": "{\"a\": 1}"},
            {"type": "audio", "mimeType": "audio/wav", "data": "QUJD"},
            {"type": "resource_link", "name": "doc", "uri": "file:///d", "mimeType": "text/plain"},
            {"type": "resource", "resource": {"uri": "mem://x", "text": "body"}},
            {"type": "resource", "resource": {"uri": "mem://y", "mimeType": "x/y", "blob": "QUI="}},
        ], "structuredContent": {"a": 1}});
        assert_eq!(
            convert(&mixed),
            "{\"a\": 1}\n[MCP audio: audio/wav, 3 bytes]\n[MCP resource link: doc, text/plain] file:///d\n\
             [MCP resource: mem://x (unknown MIME type)]\nbody\n[MCP embedded binary resource: mem://y (x/y), 2 bytes]"
        );
        let other = json!({"content": [{"type": "text", "text": "done"}], "structuredContent": {"b": [1, "é"]}});
        assert_eq!(convert(&other), "done\n{\"b\":[1,\"é\"]}");
    }

    #[test]
    fn tools_are_listed_and_searched_in_the_reference_order() {
        let long = "word ".repeat(60);
        let tools = [
            json!({"name": "echo_all", "description": "Repeat  the\ninput"}),
            json!({"name": "Echo", "description": long}),
            json!({"name": "other", "title": "An echo helper"}),
            json!({"name": "none"}),
        ];
        assert_eq!(line(&tools[0]), "- echo_all: Repeat the input");
        assert_eq!(line(&tools[3]), "- none: No description");
        let shown = line(&tools[1]);
        assert!(shown.ends_with("word word …") && shown.chars().count() == 8 + 240 + 1, "{shown}");
        let found = search("s", &tools, "echo");
        let names: Vec<&str> = found.lines().skip(1).map(|l| l.split(':').next().unwrap()).collect();
        assert_eq!(found.lines().next(), Some(r#"MCP search on "s" for 'echo' (3 matches)"#));
        assert_eq!(names, ["- Echo", "- echo_all", "- other"]);
        assert_eq!(repr("it's"), r#""it's""#);
        let german = [json!({"name": "road", "description": "Eine Straße"})];
        assert!(search("s", &german, "STRASSE").contains("(1 matches)"));
        assert_eq!(sorted(&json!({"b": {"d": 1, "c": 2}, "a": [{"z": 1, "y": 2}]})).to_string(), r#"{"a":[{"y":2,"z":1}],"b":{"c":2,"d":1}}"#);
    }
}
