//! MCP tool discovery and dispatch for an explicitly supplied server.
//! The caller binds a server and decides each request before discovery.
//! No workspace, provider, session store or process supervisor is required.

pub mod config;
#[cfg(unix)]
pub mod proxy;

use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Unavailable,
    Disconnected,
    Denied,
    Arguments,
    Unknown,
    Catalog,
    Cancelled,
    Output,
}

#[derive(Debug, Default, PartialEq, Clone)]
pub struct Output {
    pub text: String,
    pub source_bytes: usize,
    pub artifact_id: Option<String>,
}

pub struct Tool {
    pub name: String,
    pub input_schema: Value,
}

pub struct Page {
    pub tools: Vec<Tool>,
    pub next: Option<String>,
}
/// Implementations must observe the cancellation signal during work.
/// Return Disconnected on transport loss. Shutdown releases owned resources.
pub trait McpServer {
    fn list_tools(&mut self, cursor: Option<&str>, signal: &AtomicBool) -> Result<Page, Error>;
    fn call_tool(&mut self, name: &str, args: &Value, signal: &AtomicBool)
    -> Result<Output, Error>;
    fn shutdown(&mut self);
    /// Report an earlier exit, so that it can be replaced before sending work.
    fn lost(&mut self) -> bool {
        false
    }
}

pub enum Request<'a> {
    List,
    Describe(&'a str),
    Call(&'a str, Value),
}

#[derive(Debug, PartialEq)]
pub enum Reply {
    Names(Vec<String>),
    Schema(Value),
    Result(Output),
}

/// A parent can retire a worker generation even during a blocking call.
#[derive(Clone, Default)]
pub struct Revocation(Arc<AtomicBool>);

impl Revocation {
    pub fn revoked(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    pub fn revoke(&self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

/// Bounds for replacing a lost server. The delay doubles after each failure.
pub struct Reconnect {
    attempts: u32,
    delay: Duration,
}

impl Reconnect {
    pub fn new(attempts: u32, delay_ms: u64) -> Result<Self, Error> {
        if !(1..=3).contains(&attempts) || !(100..=500).contains(&delay_ms) {
            return Err(Error::Arguments);
        }
        Ok(Self {
            attempts,
            delay: Duration::from_millis(delay_ms),
        })
    }
}

type Factory<S> = Box<dyn FnMut() -> Result<S, Error> + Send>;

/// One logical server per owner. Exclusive access serializes replacement,
/// catalog publication and calls. A failed request is never replayed.
pub struct Boundary<S: McpServer> {
    id: String,
    server: Option<S>,
    revoked: Revocation,
    operations: Option<BTreeSet<String>>,
    catalog: Option<Vec<Tool>>,
    reconnect: Option<(Reconnect, Factory<S>)>,
    lost: bool,
}

impl<S: McpServer> Boundary<S> {
    pub fn new(id: &str, server: Option<S>, trusted: bool) -> Result<Self, Error> {
        if !trusted || server.is_none() || id.trim().is_empty() {
            return Err(Error::Unavailable);
        }
        Ok(Self {
            id: id.into(),
            server,
            revoked: Default::default(),
            operations: None,
            catalog: None,
            reconnect: None,
            lost: false,
        })
    }

    /// Let the next authorized use replace a server lost during a request.
    /// The trusted host supplies a factory for that same server. It must only
    /// construct the server. Connecting belongs in list_tools, which receives
    /// the cancellation signal.
    pub fn with_reconnect(
        mut self,
        bounds: Reconnect,
        factory: impl FnMut() -> Result<S, Error> + Send + 'static,
    ) -> Self {
        self.reconnect = Some((bounds, Box::new(factory)));
        self
    }

    pub fn revocation(&self) -> Revocation {
        self.revoked.clone()
    }

    fn permits(&self, op: &str) -> bool {
        self.operations.as_ref().is_none_or(|set| set.contains(op))
    }

    /// Narrow this worker's ceiling. Reconnection never resets it.
    pub fn restrict(&mut self, server: &str, ops: &[&str]) -> Result<(), Error> {
        if self.id != server
            || ops.is_empty()
            || !ops.iter().all(|op| {
                self.permits(op)
                    && (*op == "tools.list"
                        || op
                            .strip_prefix("tools.call:")
                            .is_some_and(|name| !name.trim().is_empty() && !name.contains('*')))
            })
        {
            return Err(Error::Denied);
        }
        self.operations = Some(ops.iter().map(|op| op.to_string()).collect());
        Ok(())
    }

    /// Stop the server for good. Only an explicit reconnect replaces it.
    pub fn disconnect(&mut self) {
        self.lost = false;
        self.release();
    }

    fn release(&mut self) {
        self.catalog = None;
        if let Some(mut s) = self.server.take() {
            s.shutdown()
        }
    }

    pub fn reconnect(&mut self, s: S) {
        self.disconnect();
        self.server = Some(s)
    }

    fn check(&self, signal: &AtomicBool) -> Result<(), Error> {
        if self.revoked.0.load(Ordering::SeqCst) {
            return Err(Error::Denied);
        }
        if signal.load(Ordering::SeqCst) {
            return Err(Error::Cancelled);
        }
        Ok(())
    }

    /// Connect and list tools again. No tool call is ever repeated here.
    fn recover(&mut self, signal: &AtomicBool) -> Result<(), Error> {
        let mut failed = 0;
        loop {
            self.check(signal)?;
            let (bounds, factory) = self.reconnect.as_mut().ok_or(Error::Disconnected)?;
            let (attempts, delay) = (bounds.attempts, bounds.delay * (1 << failed));
            let result = factory().and_then(|server| {
                self.server = Some(server);
                self.discover(signal)
            });
            let Err(error) = result else {
                self.lost = false;
                return Ok(());
            };
            self.release();
            failed += 1;
            if failed == attempts || matches!(error, Error::Cancelled | Error::Denied) {
                return Err(error);
            }
            let resume = Instant::now() + delay;
            while Instant::now() < resume {
                self.check(signal)?;
                std::thread::sleep(Duration::from_millis(2));
            }
        }
    }

    fn discover(&mut self, signal: &AtomicBool) -> Result<(), Error> {
        if self.catalog.is_some() {
            return Ok(());
        }
        let mut tools = Vec::new();
        let mut names = BTreeSet::new();
        let mut cursors = BTreeSet::new();
        let mut cursor = None;
        for _ in 0..100 {
            self.check(signal)?;
            let page = self
                .server
                .as_mut()
                .ok_or(Error::Disconnected)?
                .list_tools(cursor.as_deref(), signal)?;
            self.check(signal)?;
            if tools.len() + page.tools.len() > 10_000 {
                return Err(Error::Catalog);
            }
            // A caller can supply its own transport. Validate the entire
            // catalog before filtering by grant or exposing a callable name.
            for tool in page.tools {
                if tool.name.len() > 256
                    || tool.name.trim().is_empty()
                    || !tool.input_schema.is_object()
                    || !names.insert(tool.name.clone())
                {
                    return Err(Error::Catalog);
                }
                tools.push(tool);
            }
            cursor = page.next;
            match &cursor {
                None => {
                    self.check(signal)?;
                    self.catalog = Some(tools);
                    return Ok(());
                }
                Some(key) if key.is_empty() || !cursors.insert(key.clone()) => {
                    return Err(Error::Catalog);
                }
                _ => {}
            }
        }
        Err(Error::Catalog)
    }

    /// Check scope and cancellation before asking the host to authorize
    /// the structured operation key and complete normalized arguments.
    /// A refusal performs no discovery, connection or call.
    pub fn dispatch(
        &mut self,
        r: Request,
        signal: &AtomicBool,
        authorize: impl FnOnce(&str, &Value) -> bool,
    ) -> Result<Reply, Error> {
        self.check(signal)?;
        if self.server.is_none() && !(self.lost && self.reconnect.is_some()) {
            return Err(Error::Disconnected);
        }
        if !self.permits("tools.list") {
            return Err(Error::Denied);
        }
        let (operation, name) = match &r {
            Request::List => ("tools.list", None),
            Request::Describe(name) => ("tools.describe", Some(*name)),
            Request::Call(name, args) => {
                if !args.is_object() {
                    return Err(Error::Arguments);
                }
                ("tools.call", Some(*name))
            }
        };
        let mut args = json!({"server": self.id, "operation": operation});
        if let Some(target) = name {
            if !self.permits(&format!("tools.call:{target}")) {
                return Err(Error::Denied);
            }
            args["name"] = target.into();
        }
        if let Request::Call(_, parameters) = &r {
            args["arguments"] = parameters.clone();
        }
        // A structured key prevents collisions between server and tool names.
        let key = json!(["mcp", self.id, operation, name]).to_string();
        let allowed = authorize(&key, &args);
        self.check(signal)?;
        if !allowed {
            return Err(Error::Denied);
        }
        if self.server.as_mut().is_some_and(|server| server.lost()) {
            self.release();
            self.lost = true;
        }
        if self.server.is_none() {
            self.recover(signal)?;
        }
        let result = self.execute(r, signal);
        if matches!(result, Err(Error::Disconnected | Error::Cancelled)) {
            self.release();
            self.lost = true;
        }
        result
    }

    fn execute(&mut self, r: Request, signal: &AtomicBool) -> Result<Reply, Error> {
        self.discover(signal)?;
        let tools = self.catalog.as_ref().ok_or(Error::Catalog)?;
        let find = |name: &str| tools.iter().find(|t| t.name == name).ok_or(Error::Unknown);
        match r {
            Request::List => Ok(Reply::Names(
                tools
                    .iter()
                    .filter(|t| self.permits(&format!("tools.call:{}", t.name)))
                    .map(|t| t.name.clone())
                    .collect(),
            )),
            Request::Describe(name) => Ok(Reply::Schema(find(name)?.input_schema.clone())),
            Request::Call(name, args) => {
                find(name)?;
                self.check(signal)?;
                let output = self
                    .server
                    .as_mut()
                    .ok_or(Error::Disconnected)?
                    .call_tool(name, &args, signal)?;
                self.check(signal)?;
                output.validate(&args)?;
                Ok(Reply::Result(output))
            }
        }
    }
}

impl<S: McpServer> Drop for Boundary<S> {
    fn drop(&mut self) {
        self.disconnect()
    }
}

impl Output {
    // Match Python splitlines, including bare CR and Unicode separators.
    fn line_count(&self) -> usize {
        self.text
            .replace("\r\n", "\n")
            .split_inclusive([
                '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}',
                '\u{2029}',
            ])
            .count()
    }

    /// Apply the same output limits to direct transport calls and dispatch.
    pub fn validate(&self, args: &Value) -> Result<(), Error> {
        const LIMIT: usize = 50 * 1024;
        let artifact = self
            .artifact_id
            .as_deref()
            .and_then(|id| id.strip_prefix("artifact-"))
            .is_some_and(|id| {
                id.len() == 32
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            });
        if self.text.len() > LIMIT
            || self.line_count() > 2000
            || (self.source_bytes > LIMIT && !artifact)
            || args["secret"].as_str().is_some_and(|s| {
                !s.is_empty()
                    && (self.text.contains(s)
                        || self.artifact_id.as_deref().is_some_and(|id| id.contains(s)))
            })
        {
            return Err(Error::Output);
        }
        Ok(())
    }
}
