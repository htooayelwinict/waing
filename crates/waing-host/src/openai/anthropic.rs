//! Native Anthropic Messages. A production client reaches one official HTTPS endpoint
//! with an API key. A loopback client reaches only 127.0.0.1 with a fixed dummy key,
//! and the two can never turn into each other. Request conversion and stream
//! decoding are shared with the synthetic profiles.
use super::{
    providers::{
        Decoder, Protocol,
        prepare::{Target, prepare_for},
    },
    transport::contained,
    *,
};
use std::{ffi::c_long, sync::atomic::AtomicU64};
use crate::{
    credentials::{RefreshFailed, Request, Source, Store},
    models::providers::normalize,
};

const ENDPOINT: &str = "https://api.anthropic.com/v1/messages";
const PROTOCOL: Protocol = Protocol::Anthropic;
const FRAME: &str = "anthropic-v1";
const WITHHELD: &str = "Anthropic response withheld";
const OBSERVER: &str = "Anthropic text observer failed";
/// Seconds a response may go without sending a byte. Tests shorten it.
const STALL: c_long = 120;
/// Seconds any one request may take, however busy the stream looks.
const TOTAL: c_long = 1800;
/// The only key a loopback client sends. A production client refuses it.
const LOOPBACK_KEY: &str = "dummy-test";

/// Why a request failed. Only a refusal leaves Anthropic with nothing done.
struct Failure {
    text: String,
    refused: bool,
}
impl<T: Into<String>> From<T> for Failure {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            refused: false,
        }
    }
}

#[derive(Clone)]
pub struct Anthropic {
    model: String,
    pub(super) key: Arc<str>,
    /// Set only for a loopback client.
    port: Option<u16>,
    tools: Vec<Value>,
    /// Sent as the system text of every request. Empty: none.
    instructions: Arc<str>,
    observer: Option<Observer>,
    max_retries: u8,
    /// The thinking level of every request. Empty: off.
    thinking: Arc<str>,
    /// The most output a request asks for, shared by every copy of this
    /// client: the model's ceiling until a provider's refusal lowers it.
    /// Nothing raises it. A request asks for less when its context is nearly full.
    output_limit: Arc<AtomicU64>,
    /// Unit tests only: lets the TLS test point a production client at a local
    /// HTTPS server it does not trust. Runner and SDK builds have no such field.
    #[cfg(test)]
    endpoint: Option<String>,
    #[cfg(test)]
    stall: Option<c_long>,
    #[cfg(test)]
    total: Option<c_long>,
}
impl Anthropic {
    /// Accepts an API key. Subscription tokens are not API keys and are refused.
    pub fn new(model: &str, key: &str) -> Result<Self, Error> {
        let plain = |s: &str, extra: &[u8]| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
        };
        if model.len() > 128 || !plain(model, b".-_:") || key.len() > 4096 || !plain(key, b"-_") {
            return Err(Error::Invalid);
        }
        if key.contains("sk-ant-oat") {
            return Err(Error::Unsupported);
        }
        // A test credential must never reach the official endpoint.
        if key == LOOPBACK_KEY {
            return Err(Error::Invalid);
        }
        Ok(Self {
            model: model.into(),
            key: key.into(),
            port: None,
            tools: vec![],
            instructions: "".into(),
            observer: None,
            max_retries: 1,
            thinking: "".into(),
            output_limit: Arc::new(AtomicU64::new(
                Target::new(PROTOCOL, "anthropic", model).ceiling(),
            )),
            #[cfg(test)]
            endpoint: None,
            #[cfg(test)]
            stall: None,
            #[cfg(test)]
            total: None,
        })
    }
    /// A local fake on this port. Nothing else is reachable, and no real key is sent.
    pub fn loopback(model: &str, port: u16) -> Result<Self, Error> {
        if port == 0 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            key: LOOPBACK_KEY.into(),
            port: Some(port),
            ..Self::new(model, "loopback")?
        })
    }
    /// Use only the Anthropic credential entry. The caller supplies the environment value.
    pub fn from_credentials(
        model: &str,
        home: &std::path::Path,
        runtime: Option<&str>,
        env: Option<&str>,
    ) -> Result<Self, Error> {
        let id = match model.split_once('/') {
            Some((provider, id)) if normalize(provider) == "anthropic" => id,
            Some(_) => return Err(Error::Invalid),
            None => model,
        };
        let auth = Store::new(home)
            .resolve(
                Request {
                    provider: "anthropic",
                    runtime,
                    env: &[("ANTHROPIC_API_KEY", env.unwrap_or_default())],
                    offline: true,
                    ..Request::default()
                },
                || 0,
                |_| Err(RefreshFailed),
            )
            .map_err(|_| Error::Unavailable)?;
        if auth.source() == Source::OAuth {
            return Err(Error::Unsupported);
        }
        Self::new(id, auth.secret().ok_or(Error::Unavailable)?.expose())
    }
    /// Declare tools for a local driver that can run them. Bots turns have none.
    pub fn with_tools(mut self, tools: Vec<Value>) -> Self {
        self.tools = tools;
        self
    }
    /// Waing's instructions, sent as the system text. A history that already
    /// begins with a system message keeps its own.
    pub fn with_instructions(mut self, text: &str) -> Self {
        self.instructions = text.into();
        self
    }
    /// The engine's retry budget for one turn. Only complete 429 and 529 refusals use it.
    /// The thinking level of the requests that follow. The caller passes one
    /// of the reference's seven lower-case words ("off", "minimal", "low",
    /// "medium", "high", "xhigh", "max"), already clamped to the model with
    /// `Target::clamp_thinking`, as the session does in the reference. Any
    /// other text is outside the contract (W5B-K25).
    pub fn with_thinking(mut self, level: &str) -> Self {
        self.thinking = level.into();
        self
    }
    pub fn with_max_retries(mut self, retries: u8) -> Self {
        self.max_retries = retries;
        self
    }
    /// Provisional text only. A failed turn never commits this as assistant content.
    pub fn on_text(mut self, observer: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.observer = Some(Arc::new(observer));
        self
    }
    /// Used for both the host attachment fence and the signed runner identity.
    pub fn route(&self) -> String {
        format!(
            "rust-anthropic-v1/{}/{}",
            self.port.unwrap_or_default(),
            self.model
        )
    }
    pub fn binding(&self) -> (&str, Option<u16>) {
        (&self.model, self.port)
    }
    fn url(&self) -> String {
        #[cfg(test)]
        if let Some(url) = &self.endpoint {
            return url.clone();
        }
        match self.port {
            Some(port) => format!("http://127.0.0.1:{port}/v1/messages"),
            None => ENDPOINT.into(),
        }
    }
    pub(super) fn bootstrap(&self, mut out: impl Write) -> std::io::Result<()> {
        for s in [FRAME, &self.model, &self.key] {
            out.write_all(&(s.len() as u16).to_be_bytes())?;
            out.write_all(s.as_bytes())?;
        }
        out.write_all(&self.port.unwrap_or_default().to_be_bytes())?;
        out.write_all(&[self.max_retries])
    }
    pub(super) fn receive(mut input: impl Read) -> std::io::Result<Self> {
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        let mut field = |limit: usize| {
            let mut size = [0; 2];
            input.read_exact(&mut size)?;
            let size = u16::from_be_bytes(size) as usize;
            if size > limit {
                return Err(invalid());
            }
            let mut bytes = vec![0; size];
            input.read_exact(&mut bytes)?;
            String::from_utf8(bytes).map_err(|_| invalid())
        };
        if field(FRAME.len())? != FRAME {
            return Err(invalid());
        }
        let (model, key) = (field(128)?, field(4096)?);
        let mut port = [0; 2];
        input.read_exact(&mut port)?;
        // new() refuses the dummy key, and a loopback frame must carry exactly it.
        let client = match u16::from_be_bytes(port) {
            0 => Self::new(&model, &key),
            _ if key != LOOPBACK_KEY => Err(Error::Invalid),
            port => Self::loopback(&model, port),
        }
        .map_err(|_| invalid())?;
        let mut retries = [0];
        input.read_exact(&mut retries)?;
        Ok(client.with_max_retries(retries[0]))
    }

    /// Runtime callback. Sends at most one request. The engine owns any retry, and
    /// reads the verdict that every failure carries instead of judging its wording.
    /// The caller owns cancellation and any declared tools.
    pub fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        let (mut response, refused) = match self.post(history, abort, emit) {
            Ok(response) => (response, false),
            Err(failure) => (self.failed(abort, failure.text), failure.refused),
        };
        let fields = &mut response.message.fields;
        if fields.contains_key("error_message") {
            let retryable = refused && !abort.load(Ordering::SeqCst);
            fields.insert("retryable".into(), json!(retryable));
        }
        transport::mask_error(fields, &self.key);
        response
    }
    fn failed(&self, abort: &AtomicBool, error: String) -> Response {
        let (reason, error) = if abort.load(Ordering::SeqCst) {
            ("aborted", "Cancelled".into())
        } else {
            ("error", error)
        };
        Response {
            message: Message {
                role: "assistant".into(),
                fields: serde_json::Map::from_iter([
                    ("content".into(), json!([])),
                    ("stop_reason".into(), json!(reason)),
                    ("error_message".into(), json!(error)),
                    ("api".into(), json!(PROTOCOL.api())),
                    ("provider".into(), json!("anthropic")),
                    ("model".into(), json!(self.model)),
                ]),
            },
            events: vec!["start", "error"],
        }
    }
    fn post(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Result<Response, Failure> {
        let target = Target::new(PROTOCOL, "anthropic", &self.model);
        let instructed: Vec<Message>;
        let history = if self.instructions.is_empty()
            || history.first().is_some_and(|m| m.role == "system")
        {
            history
        } else {
            let system = Message {
                role: "system".into(),
                fields: serde_json::Map::from_iter([(
                    "content".into(),
                    json!(&*self.instructions),
                )]),
            };
            instructed = std::iter::once(system).chain(history.iter().cloned()).collect();
            &instructed
        };
        let mut body =
            prepare_for(&target, history, &self.tools).map_err(|_| "Invalid Anthropic request")?;
        // The context may leave less room than the client's own limit.
        let room = body["max_tokens"].as_u64().unwrap_or(u64::MAX);
        let max_tokens = room.min(self.output_limit());
        body["max_tokens"] = json!(max_tokens);
        // The thinking level, as the reference sends it; a budget that has no
        // room is refused here, before anything is sent.
        let (thinking, interleaved) = target.anthropic_thinking(&self.thinking, max_tokens)?;
        for (name, value) in thinking {
            body[name] = value;
        }
        let mut request = self.request();
        if interleaved {
            request.headers.push("anthropic-beta: interleaved-thinking-2025-05-14".into());
        }
        let body = body.to_string();
        let mut deliver = |text: &str| {
            if !abort.load(Ordering::SeqCst) {
                emit(text);
            }
            if let Some(observer) = &self.observer
                && !abort.load(Ordering::SeqCst)
            {
                observer(text)
            }
        };
        let mut transfer = Transfer {
            abort,
            decoder: Decoder::default(),
            failure: None,
            text: Guard::new(&self.key),
            deliver: &mut deliver,
        };
        let (verdict, said) = transport::post(&request, &body, abort, &mut |bytes| {
            if contained(|| transfer.push(bytes)) {
                return true;
            }
            transfer.failure.get_or_insert(OBSERVER);
            false
        });
        let Transfer {
            decoder,
            failure,
            text: Guard { held, seen, .. },
            ..
        } = transfer;
        match verdict {
            Verdict::Answered => {}
            // The client stopped reading an accepted response, and says why.
            Verdict::Stopped if failure.is_some() => {}
            Verdict::NotSent => return Err("Anthropic connection failed; nothing was sent".into()),
            Verdict::Refused { status, .. } => {
                return Err(Failure {
                    text: transport::refusal_text(None, status, &said, &self.key),
                    refused: verdict.retryable(),
                });
            }
            _ => return Err("Anthropic transfer interrupted; outcome unknown".into()),
        }
        let response = decoder.finish(PROTOCOL, "anthropic", &self.model, abort, failure);
        let fields = &response.message.fields;
        if fields.contains_key("error_message") {
            return Ok(response);
        }
        // Keys contain no character that JSON escapes, so this search is exact.
        if fields["content"].to_string().contains(&*self.key) {
            return Err(WITHHELD.into());
        }
        // The guard saw text as it arrived. Any other order could rebuild the key.
        if response.message.text() != seen {
            return Err("Anthropic text arrived out of order".into());
        }
        if self.tools.is_empty() && fields["stop_reason"] == "toolUse" {
            return Err("Anthropic returned an undeclared tool call".into());
        }
        if !held.is_empty()
            && !contained(|| {
                deliver(&held);
                true
            })
        {
            return Err(OBSERVER.into());
        }
        if abort.load(Ordering::SeqCst) {
            return Err("Cancelled".into());
        }
        Ok(response)
    }
    /// The most output the next request asks for.
    fn output_limit(&self) -> u64 {
        self.output_limit.load(Ordering::SeqCst)
    }
    /// The Anthropic framing of the shared transport.
    pub(super) fn request(&self) -> transport::Request {
        #[cfg(not(test))]
        let (stall, total) = (STALL, TOTAL);
        #[cfg(test)]
        let (stall, total) = (self.stall.unwrap_or(STALL), self.total.unwrap_or(TOTAL));
        transport::Request {
            url: self.url(),
            headers: vec![
                format!("x-api-key: {}", self.key),
                "anthropic-version: 2023-06-01".into(),
            ],
            limits: transport::Limits {
                connect: 10,
                stall,
                total,
                refusal: transport::REFUSAL,
            },
        }
    }
    /// Run one session turn without tools.
    pub fn run_notifying(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
    ) -> Result<Receipt, Error> {
        if !self.tools.is_empty() {
            return Err(Error::Invalid);
        }
        let mut driver = runtime::Driver::new(self, &NoTools);
        driver.allow_images = true;
        driver.max_retries = self.max_retries.into();
        driver.run_notifying(handle, epoch, request, context, started)
    }
}
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("No tools registered".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("No tools registered".into())
    }
}
impl runtime::Model for Anthropic {
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        let mut client = self.clone();
        client.tools.clear();
        client.instructions = "".into();
        client.observer = None;
        client.thinking = "".into();
        client.respond(&[summary_input(call)], call.cancel, &mut |_| {})
    }

    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        Anthropic::respond(self, history, abort, emit)
    }
    /// Later requests ask for at most `tokens` of output. False when that would
    /// not lower what this client already asks for, so the same request is not
    /// sent again to be refused again.
    fn limit_output(&self, tokens: u64) -> bool {
        let tokens = tokens.max(1);
        // One step, so two callers cannot leave the larger of their limits.
        self.output_limit.fetch_min(tokens, Ordering::SeqCst) > tokens
    }
}
impl Session {
    /// Blocking native turn. Call from a worker when driving an async UI.
    pub fn execute_anthropic(
        &self,
        provider: &Anthropic,
        request: TurnRequest,
    ) -> Result<Receipt, Error> {
        provider.run_notifying(self.automation_handle(), self.epoch(), request, None, |_| {})
    }
}

/// Holds back text that could be the start of an echoed key.
struct Guard<'a> {
    key: &'a str,
    held: String,
    /// All text in arrival order.
    seen: String,
}
impl<'a> Guard<'a> {
    fn new(key: &'a str) -> Self {
        Self {
            key,
            held: String::new(),
            seen: String::new(),
        }
    }
    /// Text that is safe to show now, or None once the key has appeared.
    fn release(&mut self, text: &str) -> Option<String> {
        self.seen.push_str(text);
        self.held.push_str(text);
        if self.held.contains(self.key) {
            return None;
        }
        let keep = (1..self.key.len())
            .rev()
            .find(|&n| self.held.ends_with(&self.key[..n]))
            .unwrap_or(0);
        let rest = self.held.split_off(self.held.len() - keep);
        Some(std::mem::replace(&mut self.held, rest))
    }
}
struct Transfer<'a> {
    abort: &'a AtomicBool,
    decoder: Decoder,
    failure: Option<&'static str>,
    text: Guard<'a>,
    deliver: &'a mut dyn FnMut(&str),
}
impl Transfer<'_> {
    fn push(&mut self, bytes: &[u8]) -> bool {
        let (text, deliver) = (&mut self.text, &mut self.deliver);
        let mut leaked = false;
        let decoded = self
            .decoder
            .push(PROTOCOL, bytes, self.abort, &mut |delta| {
                if leaked {
                    return;
                }
                match text.release(delta) {
                    Some(safe) if !safe.is_empty() => deliver(&safe),
                    Some(_) => {}
                    None => leaked = true,
                }
            });
        self.failure = if leaked {
            Some(WITHHELD)
        } else {
            decoded.err()
        };
        self.failure.is_none()
    }
}
#[cfg(test)]
mod tests;
