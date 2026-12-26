//! Subscription Messages and the single-request boundary shared with the other
//! signed-in clients. A loopback URL and a real credential never coexist.
use super::{providers::Decoder, *};
use std::sync::atomic::AtomicU64;
use crate::credentials::{Resolved, Source};

const PROVIDER: &str = "anthropic";
const PATH: &str = "/v1/messages";
const LOCAL: &str = "dummy-test";

fn enabled() -> Result<(), Error> {
    if std::env::var_os("WAING_SUBSCRIPTION_OAUTH").as_deref() != Some("1".as_ref())
        || std::env::var_os("WAING_OFFLINE").is_some_and(|v| v != "0" && !v.is_empty())
        || std::env::args_os()
            .take_while(|s| s != "--")
            .any(|s| s == "--offline")
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

pub(super) use waing_ai::registered::valid_header;

/// Borrow the resolver's fields together. No second store lookup, and no
/// public way to bind a caller-supplied key or URL.
pub(super) struct Grant<'a> {
    source: Source,
    provider: Option<&'a str>,
    offline: bool,
    value: Option<&'a str>,
}
impl<'a> From<&'a Resolved> for Grant<'a> {
    fn from(c: &'a Resolved) -> Self {
        Self {
            source: c.source(),
            provider: c.oauth_provider(),
            offline: c.offline(),
            value: c.secret().map(|s| s.expose()),
        }
    }
}

#[derive(Clone)]
pub(super) struct Subscription {
    model: String,
    provider: &'static str,
    protocol: Protocol,
    url: String,
    bearer: Arc<str>,
    tools: Arc<[Value]>,
    pub(super) instructions: Arc<str>,
    limit: Arc<AtomicU64>,
    generation: Value,
}

impl Subscription {
    pub(super) fn new(
        provider: &'static str,
        protocol: Protocol,
        model: &str,
        credential: Grant<'_>,
        endpoint: impl FnOnce(&str) -> Result<String, Error>,
    ) -> Result<Self, Error> {
        enabled()?;
        if credential.offline
            || credential.source != Source::OAuth
            || credential.provider != Some(provider)
        {
            return Err(Error::Unsupported);
        }
        let value = credential.value.ok_or(Error::Unavailable)?;
        if value == LOCAL || !valid_header(value, 16384) {
            return Err(Error::Invalid);
        }
        let url = endpoint(value)?;
        if !url.starts_with("https://") {
            return Err(Error::Invalid);
        }
        Self::build(provider, protocol, model, url, value)
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) fn loopback(
        provider: &'static str,
        protocol: Protocol,
        model: &str,
        port: u16,
        path: &str,
    ) -> Result<Self, Error> {
        enabled()?;
        if port == 0 {
            return Err(Error::Invalid);
        }
        Self::build(
            provider,
            protocol,
            model,
            format!("http://127.0.0.1:{port}{path}"),
            LOCAL,
        )
    }

    fn build(
        provider: &'static str,
        protocol: Protocol,
        model: &str,
        url: String,
        bearer: &str,
    ) -> Result<Self, Error> {
        if model.is_empty()
            || model.len() > 128
            || !model
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_:".contains(&b))
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            model: model.into(),
            provider,
            protocol,
            url,
            bearer: bearer.into(),
            tools: Arc::new([]),
            instructions: "".into(),
            limit: Arc::new(AtomicU64::new(
                Target::new(protocol, provider, model).ceiling(),
            )),
            generation: json!({}),
        })
    }

    pub(super) fn for_summary(&self) -> Self {
        let mut client = self.clone();
        client.tools = Arc::new([]);
        client.instructions = "".into();
        client.generation = json!({});
        client
    }

    pub(super) fn set_tools(&mut self, tools: Vec<Value>) -> Result<(), Error> {
        providers::prepare::check_tools(&tools)?;
        self.tools = tools.into();
        Ok(())
    }

    pub(super) fn set_generation_params(&mut self, raw: Value) -> Result<(), Error> {
        if !raw.is_object() { return Err(Error::Invalid); }
        self.generation = raw;
        Ok(())
    }

    pub(super) fn clear_generation_params(&mut self) { self.generation = json!({}); }

    pub(super) fn lower(&self, tokens: u64) -> bool {
        let tokens = tokens.max(1);
        self.protocol == Protocol::Anthropic
            && self.limit.fetch_min(tokens, Ordering::SeqCst) > tokens
    }

    fn body(&self, history: &[Message]) -> Result<Value, &'static str> {
        const INVALID: &str = "Invalid subscription request";
        let target = Target::new(self.protocol, self.provider, &self.model);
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
            instructed = std::iter::once(system)
                .chain(history.iter().cloned())
                .collect();
            &instructed
        };
        let mut body = prepare_for(&target, history, &self.tools).map_err(|_| INVALID)?;
        let mode = match self.protocol {
            Protocol::Codex => "openai_codex_responses",
            Protocol::Responses => "openai_responses",
            Protocol::Chat => "chat_completions",
            Protocol::Anthropic => "anthropic_messages",
            _ => return Err(INVALID),
        };
        let generation = waing_ai::models::providers::serialize_generation(
            self.provider, mode, &self.generation, !self.tools.is_empty(),
        ).map_err(|_| INVALID)?;
        if matches!(self.protocol,Protocol::Chat|Protocol::Responses) &&
            let Some(requested)=generation.max_tokens.as_u64() {
            let cap=target.output_limit(history,&self.tools).min(requested)
                .min(self.limit.load(Ordering::SeqCst));
            body=super::providers::prepare::prepare_limited(&target,history,&self.tools,Some(cap))
                .map_err(|_|INVALID)?;
        }
        if !generation.temperature.is_null() { body["temperature"] = generation.temperature.clone(); }
        if let Some(overrides) = generation.overrides.as_object() {
            for (name, value) in overrides { body[name] = value.clone(); }
        }
        if self.protocol == Protocol::Anthropic {
            let room = body["max_tokens"].as_u64().ok_or(INVALID)?;
            let cap = generation.max_tokens.as_u64().map_or(room, |requested| room.min(requested));
            body["max_tokens"] = json!(cap.min(self.limit.load(Ordering::SeqCst)));
        } else {
            target.checked_openai_room(&body)?;
        }
        Ok(body)
    }

    /// One attempt only. Decode incrementally, but withhold output until all
    /// blocks, including tool arguments, have passed the credential check.
    pub(super) fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
        private: &[&str],
        configure: impl FnOnce(&mut Value, &mut Vec<String>),
    ) -> waing_ai::stream::Outcome {
        let p = self.protocol;
        let fail = |reason: &'static str| {
            let mut outcome = Decoder::default().finish_outcome(
                p,
                self.provider,
                &self.model,
                abort,
                Some(reason),
            );
            outcome
                .response
                .message
                .fields
                .insert("retryable".into(), json!(false));
            outcome
        };
        if enabled().is_err() || abort.load(Ordering::SeqCst) {
            return fail("Subscription disabled");
        }
        let mut body = match self.body(history) {
            Ok(body) => body,
            Err(reason) => return fail(reason),
        };
        let mut headers = vec![format!("Authorization: Bearer {}", self.bearer)];
        configure(&mut body, &mut headers);
        let request = transport::Request {
            url: self.url.clone(),
            headers,
            limits: Limits {
                connect: 10,
                stall: 120,
                total: 1800,
                refusal: transport::REFUSAL,
            },
        };
        let mut decoder = Decoder::default();
        let mut error = None;
        let (verdict, _, _) = transport::post_deadline(&request, transport::Acceptance::OkOnly,
            &body.to_string(), abort, super::generation_deadline(&self.generation), &mut |chunk| {
            error = decoder.push(p, chunk, abort, &mut |_| {}).err();
            error.is_none()
        });
        if abort.load(Ordering::SeqCst) {
            return fail("Cancelled");
        }
        match verdict {
            Verdict::Answered => {}
            Verdict::Stopped if error.is_some() => {}
            Verdict::Refused { status, .. } => {
                let mut r = fail("Subscription request refused");
                let fields = &mut r.response.message.fields;
                // Refusals can echo private prompt text and account labels.
                // Keep only the numeric status and the transport's retry verdict.
                fields.insert(
                    "error_message".into(),
                    json!(transport::refusal_text(
                        p.named(),
                        status,
                        &[],
                        &self.bearer
                    )),
                );
                fields.insert("retryable".into(), json!(verdict.retryable()));
                return r;
            }
            Verdict::NotSent => return fail("Subscription connection failed"),
            _ => return fail("Subscription transfer interrupted, outcome unknown"),
        }
        let mut outcome = decoder.finish_outcome(p, self.provider, &self.model, abort, error);
        let response = &mut outcome.response;
        if response.message.fields.contains_key("error_message") {
            response
                .message
                .fields
                .insert("retryable".into(), json!(false));
            return outcome;
        }
        let text = response.message.text();
        let content = response.message.fields["content"].to_string();
        if std::iter::once(self.bearer.as_ref())
            .chain(private.iter().copied())
            .any(|s| text.contains(s) || content.contains(s))
        {
            return fail("Subscription response withheld");
        }
        if self.tools.is_empty() && response.message.fields["stop_reason"] == "toolUse" {
            return fail("Undeclared subscription tool call");
        }
        if !text.is_empty()
            && !abort.load(Ordering::SeqCst)
            && !transport::contained(|| {
                emit(&text);
                true
            })
        {
            return fail("Subscription text observer failed");
        }
        if abort.load(Ordering::SeqCst) {
            return fail("Cancelled");
        }
        outcome
    }
}

/// Anthropic Messages with the OAuth request shape used by the Python client.
#[derive(Clone)]
pub struct AnthropicOAuth(Subscription);

impl AnthropicOAuth {
    pub fn new(model: &str, credential: &Resolved) -> Result<Self, Error> {
        Self::from_grant(model, credential.into())
    }
    fn from_grant(model: &str, credential: Grant<'_>) -> Result<Self, Error> {
        Subscription::new(PROVIDER, Protocol::Anthropic, model, credential, |_| {
            Ok(format!("https://api.anthropic.com{PATH}"))
        })
        .map(Self)
    }
    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn loopback(model: &str, port: u16) -> Result<Self, Error> {
        Subscription::loopback(PROVIDER, Protocol::Anthropic, model, port, PATH).map(Self)
    }
    pub fn with_tools(mut self, tools: Vec<Value>) -> Result<Self, Error> {
        self.0.set_tools(tools)?;
        Ok(self)
    }
    pub fn with_instructions(mut self, text: &str) -> Self {
        self.0.instructions = text.into();
        self
    }
}

fn normalize_tool(block: &mut Value) {
    const NAMES: &[&str] = &[
        "Read",
        "Write",
        "Edit",
        "Bash",
        "Grep",
        "Glob",
        "AskUserQuestion",
        "EnterPlanMode",
        "ExitPlanMode",
        "KillShell",
        "NotebookEdit",
        "Skill",
        "Task",
        "TaskOutput",
        "TodoWrite",
        "WebFetch",
        "WebSearch",
    ];
    if let Some(name) = block["name"].as_str()
        && let Some(wire) = NAMES.iter().find(|s| s.eq_ignore_ascii_case(name))
    {
        block["name"] = json!(wire);
    }
}

fn configure(body: &mut Value, headers: &mut Vec<String>) {
    let mut beta = "claude-code-20250219,oauth-2025-04-20".to_string();
    if let Some(tools) = body.get_mut("tools").and_then(Value::as_array_mut) {
        if tools
            .first()
            .is_some_and(|t| t.get("eager_input_streaming").is_none())
        {
            beta.push_str(",fine-grained-tool-streaming-2025-05-14");
        }
        tools.iter_mut().for_each(normalize_tool);
    }
    headers.extend([
        "anthropic-version: 2023-06-01".into(),
        format!("anthropic-beta: {beta}"),
        "anthropic-dangerous-direct-browser-access: true".into(),
        "accept: application/json".into(),
        "user-agent: claude-cli/2.1.75".into(),
        "x-app: cli".into(),
    ]);
    let identity = json!({"type":"text","text":"You are Claude Code, Anthropic's official CLI for Claude.","cache_control":{"type":"ephemeral"}});
    if let Some(system) = body["system"].as_array_mut() {
        system.insert(0, identity);
    } else {
        body["system"] = json!([identity]);
    }
    for message in body["messages"].as_array_mut().into_iter().flatten() {
        for block in message["content"].as_array_mut().into_iter().flatten() {
            if block["type"] == "tool_use" {
                normalize_tool(block);
            }
        }
    }
}

impl runtime::Model for AnthropicOAuth {
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        Self(self.0.for_summary()).respond(&[summary_input(call)], call.cancel, &mut |_| {})
    }

    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        let mut response = self
            .0
            .respond(history, abort, emit, &[], configure)
            .response;
        for block in response
            .message
            .fields
            .get_mut("content")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            if block["type"] == "toolCall"
                && let Some(name) = block["name"].as_str()
                && let Some(original) = self
                    .0
                    .tools
                    .iter()
                    .filter_map(|t| t.get("function").unwrap_or(t)["name"].as_str())
                    .find(|s| s.eq_ignore_ascii_case(name))
            {
                block["name"] = json!(original);
            }
        }
        response
    }
    fn limit_output(&self, tokens: u64) -> bool {
        self.0.lower(tokens)
    }
}

#[cfg(test)]
pub(super) mod tests;
