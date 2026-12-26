//! Native MCP tool boundary. The host supplies a trusted, optional server
//! and the session policy. No package discovery or process startup occurs here.
pub mod config;
#[cfg(unix)]
pub mod proxy;

use crate::policy::{Effect, Policy, Scope};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

pub use waing_connectors::mcp::{Error, McpServer, Output, Page, Reconnect, Reply, Request, Revocation, Tool};

/// Compatibility adapter for callers that use the workspace policy broker.
pub struct Boundary<S: McpServer>(waing_connectors::mcp::Boundary<S>);

impl<S: McpServer> Boundary<S> {
    pub fn new(id: &str, server: Option<S>, trusted: bool) -> Result<Self, Error> {
        waing_connectors::mcp::Boundary::new(id, server, trusted).map(Self)
    }

    pub fn with_reconnect(
        self,
        bounds: Reconnect,
        factory: impl FnMut() -> Result<S, Error> + Send + 'static,
    ) -> Self {
        Self(self.0.with_reconnect(bounds, factory))
    }

    pub fn revocation(&self) -> Revocation {
        self.0.revocation()
    }

    pub fn restrict(&mut self, server: &str, ops: &[&str]) -> Result<(), Error> {
        self.0.restrict(server, ops)
    }

    pub fn disconnect(&mut self) {
        self.0.disconnect()
    }

    pub fn reconnect(&mut self, server: S) {
        self.0.reconnect(server)
    }

    pub fn dispatch(
        &mut self,
        request: Request,
        policy: &mut Policy,
        signal: &AtomicBool,
        broker: impl FnOnce(&str) -> Option<Scope>,
    ) -> Result<Reply, Error> {
        self.0.dispatch(request, signal, |key, arguments| {
            let effects = BTreeSet::from([
                Effect::Read,
                Effect::Write,
                Effect::Execute,
                Effect::Network,
            ]);
            policy.authorize(key, &effects, arguments, signal, broker).0
        })
    }
}

#[cfg(unix)]
use {
    crate::processes::native::Rpc,
    std::{
        fs::File,
        io,
        path::{Path, PathBuf},
    },
};

/// Lazy stdio transport. Only a trusted host may provide the launch command.
/// Boundary performs authorization before the first discovery can spawn it.
#[cfg(unix)]
pub struct StdioServer {
    directory: File,
    program: PathBuf,
    args: Vec<String>,
    timeout: Duration,
    child: Option<Rpc>,
    pending: Vec<u8>,
    sequence: u64,
    busy: bool,
}
#[cfg(unix)]
impl StdioServer {
    pub fn new(
        root: &Path,
        program: &Path,
        args: Vec<String>,
        timeout: Duration,
    ) -> Result<Self, Error> {
        if !program.is_absolute()
            || !root.is_dir()
            || timeout.is_zero()
            || timeout > Duration::from_secs(300)
        {
            return Err(Error::Arguments);
        }
        Ok(Self {
            directory: File::open(root).map_err(|_| Error::Unavailable)?,
            program: program.into(),
            args,
            timeout,
            child: None,
            pending: Vec::new(),
            sequence: 0,
            busy: false,
        })
    }
    fn check(deadline: Instant, signal: &AtomicBool) -> Result<(), Error> {
        if signal.load(Ordering::SeqCst) {
            Err(Error::Cancelled)
        } else if Instant::now() >= deadline {
            Err(Error::Disconnected)
        } else {
            Ok(())
        }
    }
    fn send(
        &mut self,
        message: Value,
        deadline: Instant,
        signal: &AtomicBool,
    ) -> Result<(), Error> {
        let mut bytes = serde_json::to_vec(&message).map_err(|_| Error::Arguments)?;
        if bytes.len() > 1 << 20 {
            return Err(Error::Arguments);
        }
        bytes.push(b'\n');
        let mut data = &bytes[..];
        while !data.is_empty() {
            Self::check(deadline, signal)?;
            let child = self.child.as_mut().ok_or(Error::Disconnected)?;
            match child.send(data) {
                Ok(0) => return Err(Error::Disconnected),
                Ok(n) => {
                    self.busy = true;
                    data = &data[n..];
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                Err(_) => return Err(Error::Disconnected),
            }
        }
        Ok(())
    }
    fn receive(&mut self, deadline: Instant, signal: &AtomicBool) -> Result<Value, Error> {
        let mut buf = [0; 8192];
        let mut start = 0;
        loop {
            Self::check(deadline, signal)?;
            if let Some(n) = self.pending[start..].iter().position(|&b| b == b'\n') {
                let end = start + n;
                if end > 1 << 20 {
                    return Err(Error::Disconnected);
                }
                let msg = serde_json::from_slice(&self.pending[..end])
                    .map_err(|_| Error::Disconnected)?;
                self.pending.drain(..=end);
                return Ok(msg);
            }
            start = self.pending.len();
            if start > 1 << 20 {
                return Err(Error::Disconnected);
            }
            let child = self.child.as_mut().ok_or(Error::Disconnected)?;
            match child.receive(&mut buf) {
                Ok(Some(n @ 1..)) => self.pending.extend_from_slice(&buf[..n]),
                Ok(None) => std::thread::sleep(Duration::from_millis(2)),
                _ => return Err(Error::Disconnected),
            }
        }
    }
    fn request(
        &mut self,
        method: &str,
        params: Value,
        signal: &AtomicBool,
    ) -> Result<Value, Error> {
        let deadline = Instant::now() + self.timeout;
        self.sequence = self.sequence.checked_add(1).ok_or(Error::Disconnected)?;
        let id = self.sequence;
        self.send(
            json!({"jsonrpc":"2.0","method":method,"id":id,"params":params}),
            deadline,
            signal,
        )?;
        for _ in 0..128 {
            let msg = self.receive(deadline, signal)?;
            if msg["jsonrpc"] != "2.0" {
                return Err(Error::Disconnected);
            }
            if msg.get("id").is_none()
                && msg["method"]
                    .as_str()
                    .is_some_and(|s| s.starts_with("notifications/"))
            {
                continue;
            }
            if let (Some(method), Some(request)) = (msg["method"].as_str(), msg.get("id")) {
                // Only liveness is supported. Nothing else is delegated to a server.
                let mut reply = json!({"jsonrpc":"2.0","id":request});
                if method == "ping" {
                    reply["result"] = json!({});
                } else {
                    reply["error"] = json!({"code":-32601,"message":"Method not found"});
                }
                self.send(reply, deadline, signal)?;
                continue;
            }
            if msg["id"] != id
                || msg.get("method").is_some()
                || msg.get("error").is_some()
                || !msg["result"].is_object()
            {
                return Err(Error::Disconnected);
            }
            self.busy = false;
            return Ok(msg["result"].clone());
        }
        Err(Error::Disconnected)
    }
    fn initialize(&mut self, signal: &AtomicBool) -> Result<(), Error> {
        if self.child.is_some() {
            return Ok(());
        }
        if self.sequence != 0 {
            return Err(Error::Disconnected);
        }
        if signal.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        let args: Vec<_> = self.args.iter().map(String::as_str).collect();
        self.child = Some(
            Rpc::spawn(&self.directory, &self.program, &args).map_err(|_| Error::Unavailable)?,
        );
        let init=self.request("initialize",json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"waing","version":env!("CARGO_PKG_VERSION")}}),signal)?;
        if init["protocolVersion"] != "2024-11-05" || !init["capabilities"]["tools"].is_object() {
            return Err(Error::Disconnected);
        }
        self.send(
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            Instant::now() + self.timeout,
            signal,
        )
    }
}
#[cfg(unix)]
impl McpServer for StdioServer {
    fn list_tools(&mut self, cursor: Option<&str>, signal: &AtomicBool) -> Result<Page, Error> {
        self.initialize(signal)?;
        let params = cursor
            .map(|c| json!({"cursor":c}))
            .unwrap_or_else(|| json!({}));
        let result = self.request("tools/list", params, signal)?;
        let mut tools = Vec::new();
        for tool in result["tools"].as_array().ok_or(Error::Catalog)? {
            let name = tool["name"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 256)
                .ok_or(Error::Catalog)?;
            if !tool["inputSchema"].is_object() {
                return Err(Error::Catalog);
            }
            tools.push(Tool {
                name: name.into(),
                input_schema: tool["inputSchema"].clone(),
            });
        }
        let next = match result.get("nextCursor") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
            _ => return Err(Error::Catalog),
        };
        Ok(Page { tools, next })
    }
    fn call_tool(
        &mut self,
        name: &str,
        args: &Value,
        signal: &AtomicBool,
    ) -> Result<Output, Error> {
        let result = self.request("tools/call", json!({"name":name,"arguments":args}), signal)?;
        if result.get("isError").is_some_and(|v| v != false) {
            return Err(Error::Output);
        }
        let mut chunks = Vec::new();
        for item in result["content"].as_array().ok_or(Error::Output)? {
            if item["type"] != "text" {
                return Err(Error::Output);
            }
            chunks.push(item["text"].as_str().ok_or(Error::Output)?);
        }
        let text = chunks.join("\n");
        let out = Output {
            source_bytes: text.len(),
            text,
            artifact_id: None,
        };
        out.validate(args)?;
        Ok(out)
    }
    fn shutdown(&mut self) {
        // A server that still owes a reply is stopped at once.
        if let Some(mut child) = self.child.take()
            && !self.busy
        {
            child.finish(Duration::from_secs(2));
        }
        self.pending.clear();
    }
    fn lost(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| !matches!(child.exit(), Ok(None)))
    }
}
