//! Native OpenAI Responses. Credentials exist only in memory and private bootstrap.
use crate::{
    r#loop::{Response, ToolResult},
    *,
};
use providers::{
    Protocol,
    prepare::{Target, prepare_for},
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use waing_ai::responses::{self as stream, Live, Stream};

// Use only public capacity fields for a new compaction binding. Endpoint
// configuration, credentials and the chat tool list belong to the client.
fn summary_model(provider: &str, id: &str) -> models::Model {
    static CATALOG: std::sync::OnceLock<Vec<models::Model>> = std::sync::OnceLock::new();
    let mut model = models::Model::new(provider, id);
    if let Some(entry) = CATALOG
        .get_or_init(models::catalog)
        .iter()
        .find(|entry| entry.provider == provider && entry.id == id)
    {
        model.context_window = entry.context_window;
        model.max_tokens = entry.max_tokens;
    }
    model
}
use crate::r#loop::StreamEvent;

use transport::{Cause, Limits, Stage, Verdict};

fn summary_input(call: &crate::compaction::Call<'_>) -> Message {
    let prompt = match call.system {
        Some(system) => format!("{system}\n\n{}", call.prompt),
        None => call.prompt.to_owned(),
    };
    Message {
        role: "user".into(),
        fields: serde_json::Map::from_iter([("content".into(), Value::String(prompt))]),
    }
}

type Observer = Arc<dyn Fn(&str) + Send + Sync>;

use waing_ai::projection::{output_room, responses_room};
fn mandatory_instructions(base: &str, rules: &str, history: &[Message]) -> Option<Arc<str>> {
    // An existing system row can shadow the configured instructions on some
    // protocols. Only the host may supply that section on a constrained call.
    if rules.trim().is_empty()
        || history
            .iter()
            .any(|m| matches!(m.role.as_str(), "system" | "developer"))
    {
        return None;
    }
    Some(if base.is_empty() {
        rules.into()
    } else {
        format!("{base}\n\n{rules}").into()
    })
}

fn refused_constraints() -> Response {
    Response {
        message: Message {
            role: "assistant".into(),
            fields: serde_json::Map::from_iter([
                ("content".into(), json!([])),
                ("stop_reason".into(), json!("error")),
                ("retryable".into(), json!(false)),
                (
                    "error_message".into(),
                    json!("Cannot apply mandatory constraints"),
                ),
            ]),
        },
        events: vec!["start", "error"],
    }
}

#[derive(Clone, Copy)]
enum OutputLimit {
    Listed,
    Omitted,
    Explicit { requested: u64, context_window: u64 },
}

#[derive(Clone)]
pub struct OpenAi {
    model: String,
    bearer: Arc<str>,
    port: Option<u16>,
    observer: Option<Observer>,
    // Synthetic loopback protocol. Absent for ordinary OpenAI Responses.
    profile: Option<replay::Profile>,
    max_retries: u8,
    // Offered to the model. A call to anything else is refused by the caller's
    // tool boundary. Neither is forwarded to the runner.
    tools: Arc<[Value]>,
    instructions: Arc<str>,
    /// The chat's ID: the prompt cache key and the affinity headers. None: neither.
    session: Option<Arc<str>>,
    output_limit: OutputLimit,
    /// The thinking level of every request. Empty: off.
    thinking: Arc<str>,
    /// Validated session overrides, serialized for this protocol per request.
    generation: Value,
    rpc_publication: bool,
}
impl OpenAi {
    pub(crate) fn constrained(
        &self,
        call: runtime::Call<'_>,
        rules: &str,
    ) -> (Response, Option<runtime::Measurements>) {
        let Some(instructions) = mandatory_instructions(&self.instructions, rules, call.history)
        else {
            return (refused_constraints(), None);
        };
        if self.profile.is_some() {
            return (refused_constraints(), None);
        }
        let mut client = self.clone();
        client.instructions = instructions;
        runtime::Model::stream_measured(&client, call, None)
    }
    pub fn new(model: &str, bearer: &str) -> Result<Self, Error> {
        if !waing_ai::registered::valid_openai(model, bearer) {
            return Err(Error::Invalid);
        }
        Ok(Self {
            model: model.into(),
            bearer: bearer.into(),
            port: None,
            observer: None,
            profile: None,
            max_retries: 1,
            tools: Arc::new([]),
            instructions: "".into(),
            session: None,
            output_limit: OutputLimit::Listed,
            thinking: "".into(),
            generation: json!({}),
            rpc_publication: false,
        })
    }
    /// Local replay cannot be combined with a production credential.
    pub fn loopback(model: &str, port: u16) -> Result<Self, Error> {
        if port == 0 {
            return Err(Error::Invalid);
        }
        Ok(Self {
            port: Some(port),
            ..Self::new(model, "dummy-test")?
        })
    }
    /// Provisional text only. A failed turn never commits this as assistant content.
    pub fn on_text(mut self, observer: impl Fn(&str) + Send + Sync + 'static) -> Self {
        self.observer = Some(Arc::new(observer));
        self
    }
    /// Extra requests allowed for a retryable failure. Defaults to 1.
    /// Timeouts and missing terminal events may repeat work. Cut transfers are final.
    pub fn with_max_retries(mut self, limit: u8) -> Self {
        self.max_retries = limit;
        self
    }
    pub fn max_retries(&self) -> u8 {
        self.max_retries
    }
    /// Offer these definitions. Names must be unique and each needs an object
    /// schema. A call is accepted only when at least one tool was offered.
    pub fn with_tools(mut self, tools: Vec<Value>) -> Result<Self, Error> {
        providers::prepare::check_tools(&tools)?;
        self.tools = tools.into();
        Ok(self)
    }
    /// The system instructions sent first in every request.
    pub fn with_instructions(mut self, text: &str) -> Self {
        self.instructions = text.into();
        self
    }
    /// The chat's ID, as the reference sends it: the first 64 characters are the
    /// prompt cache key, and the whole ID goes in the `x-client-request-id` and
    /// `session_id` headers, so that the provider serves one chat from one cache.
    pub fn with_session(mut self, id: &str) -> Result<Self, Error> {
        // A replay profile stands for another provider, which takes no such headers.
        if id.is_empty()
            || id.len() > 128
            || !id.bytes().all(|b| b.is_ascii_graphic())
            || self.profile.is_some()
        {
            return Err(Error::Invalid);
        }
        self.session = Some(id.into());
        Ok(self)
    }
    /// For ordinary compaction, which omits the output limit and chat affinity
    /// (`app.py`, `omit_max_tokens`).
    pub fn without_output_limit(mut self) -> Self {
        self.output_limit = OutputLimit::Omitted;
        self.session = None;
        self.thinking = "".into();
        self.generation = json!({});
        self
    }
    /// The thinking level of the requests that follow. The caller passes one
    /// of the reference's seven lower-case words ("off", "minimal", "low",
    /// "medium", "high", "xhigh", "max"), already clamped to the model with
    /// `Target::clamp_thinking`, as the session does in the reference. Any
    /// other text is outside the contract (W5B-K25).
    /// A summary request stays without one (`without_output_limit`).
    pub fn with_thinking(mut self, level: &str) -> Self {
        if matches!(self.output_limit, OutputLimit::Listed) {
            self.thinking = level.into();
        }
        self
    }
    /// Store normalized session generation overrides. They are filtered for
    /// the Responses protocol at request construction, after tool selection.
    pub fn with_generation_params(mut self, raw: Value) -> Result<Self, Error> {
        if !raw.is_object() { return Err(Error::Invalid); }
        self.generation = raw;
        Ok(self)
    }
    /// Publish Responses model events in the CLI RPC order.
    #[doc(hidden)]
    pub fn with_rpc_publication(mut self) -> Self {
        self.rpc_publication = true;
        self
    }
    /// Used for both the host attachment fence and the signed runner identity.
    pub fn route(&self) -> String {
        format!(
            "rust-openai-v1/{}/{}",
            self.port.unwrap_or_default(),
            self.model
        )
    }
    pub fn binding(&self) -> (&str, Option<u16>) {
        (&self.model, self.port)
    }
    /// Protect tool results for the lifetime of the in-process session.
    #[cfg(feature = "coding")]
    pub(crate) fn protect_tool_key(&self, keys: &std::sync::RwLock<Vec<String>>) {
        let mut keys = keys
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !self.bearer.is_empty() && !keys.iter().any(|key| key == self.bearer.as_ref()) {
            keys.push(self.bearer.to_string());
        }
    }
    #[doc(hidden)]
    pub fn bootstrap(&self, mut out: impl Write) -> std::io::Result<()> {
        out.write_all(&self.port.unwrap_or_default().to_be_bytes())?;
        out.write_all(&[self.max_retries])?;
        for s in [self.model.as_str(), &self.bearer] {
            out.write_all(&(s.len() as u16).to_be_bytes())?;
            out.write_all(s.as_bytes())?;
        }
        Ok(())
    }
    #[doc(hidden)]
    pub fn receive(mut input: impl Read) -> std::io::Result<Self> {
        let mut word = [0; 2];
        input.read_exact(&mut word)?;
        let port = u16::from_be_bytes(word);
        let mut limit = [0];
        input.read_exact(&mut limit)?;
        let mut field = || -> std::io::Result<String> {
            input.read_exact(&mut word)?;
            let mut bytes = vec![0; u16::from_be_bytes(word) as usize];
            input.read_exact(&mut bytes)?;
            String::from_utf8(bytes).map_err(|_| std::io::ErrorKind::InvalidData.into())
        };
        let model = field()?;
        let bearer = field()?;
        // A profile marker is never valid without a loopback port.
        match model.strip_prefix('@').and_then(|m| m.split_once('/')) {
            Some((provider, id)) => Self::profile_loopback(provider, id, port),
            None if port == 0 => Self::new(&model, &bearer),
            None => Self::loopback(&model, port),
        }
        .map(|client| client.with_max_retries(limit[0]))
        .map_err(|_| std::io::ErrorKind::InvalidData.into())
    }
    pub fn run(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
    ) -> Result<Receipt, Error> {
        self.run_notifying(handle, epoch, request, context, |_| {})
    }
    /// A single active owner turn can accept bounded steering while its
    /// private runner is alive. Reopening a session never restores the inbox.
    pub fn run_notifying_with_inbox(
        &self, handle:&Handle, epoch:u64, request:TurnRequest, context:Option<Value>,
        started:impl FnOnce(&Receipt), inbox:&runtime::Inbox,
    ) -> Result<Receipt,Error> {
        let mut driver=runtime::Driver::new(self,&NoTools);
        driver.allow_images=true;
        driver.max_retries=self.max_retries.into();
        driver.inbox=Some(inbox);
        driver.run_notifying_for_reply(handle,epoch,request,context,started)
    }

    pub fn run_notifying(
        &self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Option<Value>,
        started: impl FnOnce(&Receipt),
    ) -> Result<Receipt, Error> {
        // One loop for every provider: the shared driver converts summary roles
        // and runs the session's hooks. Images are this provider's to send.
        let mut driver = runtime::Driver::new(self, &NoTools);
        driver.allow_images = true;
        driver.max_retries = self.max_retries.into();
        driver.run_notifying_for_reply(handle, epoch, request, context, started)
    }
}
/// Offered tools are answered by the caller's tool boundary; a turn run here has none.
struct NoTools;
impl runtime::Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("No tools registered".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("No tools registered".into())
    }
}
impl OpenAi {
    /// Bind only OpenAI Responses to this credential namespace. No environment lookup
    /// or model-dependent redirect is permitted here.
    pub fn from_credentials(
        model: &str,
        home: &std::path::Path,
        runtime: Option<&str>,
        env: Option<&str>,
    ) -> Result<Self, Error> {
        let id = match model.split_once('/') {
            Some((p, id)) if p.eq_ignore_ascii_case("openai") => id,
            Some(_) => return Err(Error::Invalid),
            None => model,
        };
        let auth = crate::credentials::Store::new(home)
            .openai(runtime, env)
            .map_err(|_| Error::Unavailable)?;
        Self::new(id, auth.secret().ok_or(Error::Unavailable)?.expose())
    }
    /// Runtime callback. The caller owns cancellation and any delegated tools.
    pub fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        self.answer(history, abort, emit, None).0
    }
    /// One request. With `event`, each stream event but the last is told
    /// there while the call runs, and the response lists only the last
    /// (`done` or `error`); without it, and for a replay profile, the
    /// response lists them all. A failed live response keeps the last
    /// content preview accepted by the callback.
    pub(crate) fn answer(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
        mut event: Option<&mut dyn FnMut(StreamEvent<'_>)>,
    ) -> (Response, Option<runtime::Measurements>) {
        let told = event.is_some() && self.profile.is_none();
        let mut observed = vec!["start"];
        let mut decision = None;
        let mut visible_content = json!([]);
        let mut measured = None;
        let outcome = match &self.profile {
            _ if abort.load(Ordering::SeqCst) => Err("Request cancelled".into()),
            Some(profile) => self.replay(profile, history, abort, emit),
            None => {
                let mut deliver = |text: &str| {
                    if abort.load(Ordering::SeqCst) {
                        return;
                    }
                    emit(text);
                    if let Some(observer) = &self.observer
                        && !abort.load(Ordering::SeqCst)
                    {
                        observer(text)
                    }
                };
                let mut publish = |update: StreamEvent<'_>| {
                    if let Some(callback) = event.as_deref_mut() {
                        let partial = update.partial;
                        callback(update);
                        // A panicking callback leaves the previous preview intact.
                        if let Some(content) = partial.and_then(|m| m.fields.get("content")) {
                            visible_content = content.clone();
                        }
                    }
                };
                let about = ("openai-responses", "openai", &*self.model);
                let mut live = Live::new(&self.bearer, abort, about, &mut deliver, &mut publish);
                self.post(
                    history,
                    &mut observed,
                    abort,
                    &mut live,
                    told && self.rpc_publication,
                )
            }
        };
        let mut response = outcome
            .map(|(answer, usage)| {
                measured = Some(usage);
                answer
            })
            .unwrap_or_else(|Failure { error, settled }| {
                decision = settled;
                Response {
                    message: Message {
                        role: "assistant".into(),
                        fields: serde_json::Map::from_iter([
                            ("content".into(), visible_content),
                            (
                                "stop_reason".into(),
                                json!(if abort.load(Ordering::SeqCst) {
                                    "aborted"
                                } else {
                                    "error"
                                }),
                            ),
                            ("error_message".into(), json!(error)),
                        ]),
                    },
                    events: {
                        observed.push("error");
                        observed
                    },
                }
            });
        let fields = &mut response.message.fields;
        if let Some(again) = decision {
            // The turn loop consults words only when the transport did not settle it.
            fields.insert("retryable".into(), json!(again));
        }
        transport::mask_error(fields, &self.bearer);
        if told {
            response.events.retain(|kind| matches!(*kind, "done" | "error"));
        }
        (response, measured)
    }

    pub(crate) fn answer_summary(&self, call: &crate::compaction::Call<'_>) -> Response {
        let mut client = self.clone();
        client.tools = Arc::new([]);
        client.observer = None;
        client.session = None;
        client.instructions = "".into();
        client.thinking = "".into();
        client.generation = json!({});
        let mut input = summary_input(call);
        if let Some(profile) = client.profile.as_mut() {
            profile.tools.clear();
        } else if let Some(system) = call.system {
            client.instructions = system.into();
            client.output_limit = OutputLimit::Explicit {
                requested: call.max_tokens,
                context_window: call.model.context_window,
            };
            input.fields.insert("content".into(), json!(call.prompt));
        }
        client.respond(&[input], call.cancel, &mut |_| {})
    }

    fn post(
        &self,
        history: &[Message],
        observed: &mut Vec<&'static str>,
        abort: &AtomicBool,
        live: &mut Live<'_>,
        rpc_publication: bool,
    ) -> Result<(Response, runtime::Measurements), Failure> {
        let p = self;
        let target = Target::new(Protocol::Responses, "openai", &p.model);
        let mut messages = Vec::with_capacity(history.len() + 1);
        if !p.instructions.is_empty() {
            messages.push(Message {
                role: "system".into(),
                fields: serde_json::Map::from_iter([(
                    "content".into(),
                    json!(&*p.instructions),
                )]),
            });
        }
        messages.extend_from_slice(history);
        // One builder for every chat, the reference's: answers go back as
        // items, a failed answer's question is not sent again (W5B-K19).
        let mut body =
            prepare_for(&target, &messages, &p.tools).map_err(|_| "Unsupported OpenAI message")?;
        let generation = waing_ai::models::providers::serialize_generation(
            "openai", "openai_responses", &p.generation, !p.tools.is_empty(),
        ).map_err(|_| "Invalid generation parameters")?;
        if !generation.temperature.is_null() { body["temperature"] = generation.temperature.clone(); }
        if let Some(overrides) = generation.overrides.as_object() {
            for (name, value) in overrides { body[name] = value.clone(); }
        }
        let output_limit = match p.output_limit {
            OutputLimit::Listed => target.listed_output_limit(&messages, &p.tools),
            OutputLimit::Omitted => None,
            OutputLimit::Explicit {
                requested,
                context_window,
            } => Some(Target::responses_output_limit(
                context_window,
                requested,
                &messages,
                &p.tools,
            )),
        };
        let window = match p.output_limit {
            OutputLimit::Explicit { context_window, .. } if context_window > 0 => context_window,
            _ => target.context_window(),
        };
        let (room, dense) = responses_room(&body, window).ok_or("Invalid OpenAI request")?;
        if room < 16 {
            return Err("Request exceeds the context window".into());
        }
        // Reserve the same margin against the projected wire input as against
        // history. Taking the smaller ceiling below charges the margin once.
        let room = if dense { room.saturating_sub(4096).max(16) } else { room };
        let requested_generation_limit = generation.max_tokens.as_u64();
        if let Some(limit) = output_limit {
            let limit = requested_generation_limit.map_or(limit, |requested| limit.min(requested));
            body["max_output_tokens"] = json!(limit.min(room));
        } else if let Some(limit) = requested_generation_limit {
            body["max_output_tokens"] = json!(limit.min(room));
        }
        for (name, value) in target.responses_reasoning(&p.thinking) {
            body[name] = value;
        }
        if let Some(id) = &p.session {
            body["prompt_cache_key"] = json!(id.chars().take(64).collect::<String>());
        }
        let url = match p.port {
            Some(port) => format!("http://127.0.0.1:{port}/v1/responses"),
            None => "https://api.openai.com/v1/responses".into(),
        };
        let mut stream = Stream::keeping(target.thinks(&p.thinking));
        if rpc_publication {
            stream = stream.for_rpc();
        }
        let mut read = ResponsesRead::OpenEnded;
        let (verdict, said, cause) = transport::responses_deadline(
            &p.request(url),
            &body.to_string(),
            abort,
            RESPONSES_IDLE_TIMEOUT,
            generation_deadline(&p.generation),
            &mut |part, length_delimited| match part {
                transport::Part::Accepted => {
                    live.start();
                    stream.watch_sse_idle(RESPONSES_IDLE_TIMEOUT);
                    true
                }
                transport::Part::Body(bytes) => {
                    let keep_reading = stream.push(bytes, abort, live);
                    // A declared length completes as soon as libcurl reads it,
                    // even with the connection open. Let libcurl check for a cut.
                    read = if length_delimited {
                        ResponsesRead::ContentLength
                    } else if keep_reading && stream.received_terminal() {
                        ResponsesRead::StoppedAtTerminal
                    } else {
                        ResponsesRead::OpenEnded
                    };
                    keep_reading && !matches!(read, ResponsesRead::StoppedAtTerminal)
                }
            },
        );
        observed.append(&mut stream.events);
        let cancelled = abort.load(Ordering::SeqCst);
        let transfer_failure = || Failure::transfer(verdict, cause, "OpenAI transfer interrupted");
        match (verdict, cause, read) {
            (Verdict::Answered, _, _) | (Verdict::Stopped, _, ResponsesRead::StoppedAtTerminal) => {
                if cancelled {
                    return Err("Cancelled".into());
                }
                let offered = !p.tools.is_empty();
                let response = stream.finish_measured(&p.model, &p.bearer, offered, observed, live)?;
                if abort.load(Ordering::SeqCst) {
                    return Err("Cancelled".into());
                }
                Ok(response)
            }
            (Verdict::Stopped, _, _) if !cancelled => Err(stream
                .sse_idle_error()
                .map(Failure::from)
                .unwrap_or_else(transfer_failure)),
            // An outstanding length keeps a genuine read timeout in the
            // transport path. Open-ended streams retain a latched rejection.
            (
                Verdict::Incomplete { at: Stage::InBody },
                Cause::TimedOut,
                ResponsesRead::OpenEnded,
            ) if !cancelled => Err(stream
                .rejected_read_error()
                .map(Failure::from)
                .unwrap_or_else(transfer_failure)),
            (Verdict::Refused { status, .. }, _, _) => Err(Failure {
                // The reference names this API in its error text.
                error: transport::refusal_text(Some("OpenAI"), status, &said, &p.bearer),
                settled: verdict.settled(cause),
            }),
            // The reference's words for the failure, when it has them.
            _ => Err(transfer_failure()),
        }
    }
    /// The OpenAI framing of the shared transport. Replay profiles use it too.
    fn request(&self, url: String) -> transport::Request {
        waing_ai::registered::openai_request(url, &self.bearer, self.session.as_deref())
    }
}
/// The Python Responses default applies separately to reads and SSE activity.
fn generation_deadline(params:&Value)->Option<Duration> {
    let seconds=params.get("timeout_seconds")?.as_f64()?;
    if !seconds.is_finite() || seconds<=0.0 { return None; }
    Some(Duration::from_millis((seconds*1000.0).ceil().max(1.0) as u64))
}

const RESPONSES_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
use waing_ai::registered::LIMITS;
enum ResponsesRead {
    OpenEnded,
    ContentLength,
    StoppedAtTerminal,
}

/// Why a request gave no answer, and whether it may be sent again when the
/// transfer settled that (`Verdict::settled`).
struct Failure {
    error: String,
    settled: Option<bool>,
}
impl Failure {
    fn transfer(verdict: Verdict, cause: transport::Cause, fallback: &str) -> Self {
        Self {
            error: cause.text().unwrap_or_else(|| fallback.to_owned()),
            settled: verdict.settled(cause),
        }
    }
}
impl<T: Into<String>> From<T> for Failure {
    fn from(error: T) -> Self {
        Self {
            error: error.into(),
            settled: None,
        }
    }
}
pub mod anthropic;
pub mod client;
pub mod providers;
mod credential_http;
mod catalog;
mod configured;
pub use configured::Configured;
mod bedrock;
#[cfg(test)]
use waing_ai::registered;
pub use waing_ai::dispatch_registered;
mod copilot;
mod codex;
mod anthropic_oauth;
mod replay;
mod transport;
pub use credential_http::CredentialHttp;
pub use catalog::ModelCatalog;
pub use bedrock::Bedrock;
pub use copilot::Copilot;
pub use codex::Codex;
pub use anthropic_oauth::AnthropicOAuth;

#[cfg(test)]
mod observer_tests {
    use super::*;
    fn delta(s: &str) -> String {
        format!(
            "data: {}\n\n",
            json!({"type":"response.output_text.delta","delta":s})
        )
    }

    #[test]
    fn split_bearer_never_reaches_either_observer() {
        for i in 1..10 {
            let seen = Arc::new(std::sync::Mutex::new(String::new()));
            let observer = seen.clone();
            let p = OpenAi::loopback("fixture", 1)
                .unwrap()
                .on_text(move |s| observer.lock().unwrap().push_str(s));
            let mut stream = Stream::default();
            let mut output = String::new();
            let abort = AtomicBool::new(false);
            let mut text = |t: &str| {
                output.push_str(t);
                p.observer.as_ref().unwrap()(t)
            };
            let mut nobody = |_: StreamEvent<'_>| {};
            let mut live = Live::new(
                &p.bearer,
                &abort,
                ("openai-responses", "openai", "model"),
                &mut text,
                &mut nobody,
            );
            for s in ["safe ", &p.bearer[..i], &p.bearer[i..]] {
                stream.push(delta(s).as_bytes(), &abort, &mut live);
            }
            assert!(output == "safe " && *seen.lock().unwrap() == "safe ");
        }
    }
}
