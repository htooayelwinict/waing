//! One resolution per model stream, as in waing/ai/models.py:348–395.
//! Lookup and renewal finish under Store's lock before a client is built.
//! The model never holds the lock across a stream or a tool call.
use crate::compose::Secrets;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc, RwLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};
use waing_host::{
    contracts::Message,
    credentials::{
        Clock, Endpoints, Error, Net, RefreshFailed, Request, Resolved, Source, Store, SystemClock,
    },
    r#loop::Response,
    runtime::{Call, Measurements, Model},
};
use waing_host::openai::{Bedrock, CredentialHttp, OpenAi, anthropic::Anthropic};
use waing_host::openai::providers::{Protocol, prepare::Target};

pub(crate) struct Identity {
    pub provider: String,
    pub route: Option<Arc<crate::compose::registry::Route>>,
    pub profile: Option<(PathBuf, PathBuf)>,
    pub fallback: Option<String>,
    pub file_model: Option<String>,
    pub subscriptions: bool,
    pub secrets: Secrets,
    pub protected: Secrets,
}

enum Auth {
    Key(String),
    Configured(String, Vec<String>),
    Subscription(Resolved),
}

impl Auth {
    fn secret(&self) -> &str {
        match self {
            Self::Key(key) | Self::Configured(key, _) => key,
            Self::Subscription(grant) => grant.secret().expect("validated grant").expose(),
        }
    }
}

pub(crate) fn remember(list: &Secrets, key: &str) {
    if key.len() < 8 {
        return;
    }
    let mut known = list
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !known.iter().any(|v| v == key) {
        known.push(key.to_owned());
        known.sort_by_key(|s| std::cmp::Reverse(s.len()));
    }
}

/// Retain earlier keys too. Unused environment values enter just the output
/// filter, while each key used or entered must also guard file reads.
pub(crate) fn protect(secrets: &Secrets, protected: &Secrets, key: &str) {
    remember(secrets, key);
    remember(protected, key);
}

impl Identity {
    fn missing(&self) -> &'static str {
        match self.provider.as_str() {
            "openai" => "Set OPENAI_API_KEY to use OpenAI.",
            "anthropic" => "Set ANTHROPIC_API_KEY to use Anthropic.",
            "amazon-bedrock" => "Set AWS_BEARER_TOKEN_BEDROCK to use Amazon Bedrock.",
            _ => "Sign in to this provider with /login before using it.",
        }
    }

    fn stored(&self, network: Option<&Net<'_>>) -> Result<Resolved, Error> {
        let (home, agent) = self.profile.as_ref().ok_or(Error::Missing)?;
        if std::fs::symlink_metadata(agent.join("auth.json"))
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(Error::Missing);
        }
        let store = Store::at_agent(home, agent);
        let req = Request {
            provider: &self.provider,
            ..Default::default()
        };
        if self.subscriptions
            && let Some(net) = network
        {
            store.credential(req, net)
        } else {
            store.resolve(
                Request {
                    offline: true,
                    ..req
                },
                || SystemClock.now_ms(),
                |_| Err(RefreshFailed),
            )
        }
    }

    fn read(&self, network: Option<&Net<'_>>, startup: bool) -> Result<Auth, Error> {
        if let Some(route) = &self.route {
            let mut parts = Vec::new();
            let fallback = route.fallback(&mut parts);
            for value in &parts {
                remember(&self.secrets, value);
            }
            if let Some(value) = &fallback {
                remember(&self.secrets, value);
            }
            let stored = if route.use_store { self.stored(None) } else { Err(Error::Missing) };
            let key = match stored {
                Ok(grant) if grant.source() == Source::Stored => {
                    let template = grant.secret().ok_or(Error::Missing)?.expose();
                    route.expand(template, &mut parts).ok_or(Error::Malformed)?
                }
                Ok(_) => return Err(Error::Unsupported),
                Err(Error::Missing) => fallback.ok_or(Error::Missing)?,
                Err(e) => return Err(e),
            };
            protect(&self.secrets, &self.protected, &key);
            return Ok(Auth::Configured(key, parts));
        }
        let allow_key = matches!(self.provider.as_str(), "openai" | "anthropic" | "amazon-bedrock");
        let result = match self.stored(network) {
            Ok(grant) if grant.source() == Source::OAuth => {
                if self.subscriptions && grant.oauth_provider() == Some(&self.provider) {
                    Ok(Auth::Subscription(grant))
                } else {
                    Err(Error::Unsupported)
                }
            }
            Ok(grant) if allow_key => grant
                .secret()
                .map(|s| Auth::Key(s.expose().to_owned()))
                .ok_or(Error::Missing),
            Ok(_) => Err(Error::Unsupported),
            Err(e) => Err(e),
        };
        let auth = match result {
            Ok(auth) => auth,
            // The default API-key path keeps the CLI's established fallback.
            // An opted-in OAuth failure must not switch the billed account.
            Err(e) if allow_key && (e == Error::Missing || !self.subscriptions) => {
                let Some(key) = &self.fallback else {
                    return Err(e);
                };
                if startup && e != Error::Missing {
                    eprintln!("Warning: saved credentials were not used: {e}");
                }
                Auth::Key(key.clone())
            }
            Err(e) => return Err(e),
        };
        protect(&self.secrets, &self.protected, auth.secret());
        Ok(auth)
    }

    fn explain(&self, e: Error) -> String {
        match e {
            Error::Missing => self.missing().into(),
            Error::Unsupported | Error::Expired if !self.subscriptions => format!(
                "The saved credentials could not be used: {e} {}",
                self.missing()
            ),
            _ => format!("The saved credentials could not be used: {e}"),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Live {
    identity: Arc<Identity>,
    model: String,
    port: Option<u16>,
    tools: Vec<Value>,
    instructions: Arc<RwLock<String>>,
    turn: crate::compose::Turn,
    session: Option<String>,
    bare: bool,
    generation:Option<Value>,
    // The worker factory is cloned before per-turn generation settings are applied.
    worker_output: Arc<AtomicU64>,
    limit: Arc<AtomicU64>,
}

// All three SDK clients enforce the same source and process policy.
// A local fixture never receives a real grant. Never fall through from a
// disabled test transport to the official service in a release binary.
macro_rules! signed {
    ($name:ident, $this:expr, $grant:expr) => {{
        use waing_host::openai::$name;
        match $this.port {
            #[cfg(debug_assertions)]
            Some(port) => $name::loopback(&$this.model, port),
            #[cfg(not(debug_assertions))]
            Some(_) => return Err("Subscription test transport unavailable."),
            None => $name::new(&$this.model, $grant),
        }
        .map_err(|_| "The subscription or model could not be used.")?
    }};
}

impl Live {
    /// Preflight validates settings and keeps existing missing-key diagnostics.
    /// Renewals belong only to an actual stream, never opening a chat.
    pub(crate) fn prepare(
        identity: Identity,
        model: &str,
        port: Option<u16>,
    ) -> Result<(Self, Option<String>), String> {
        let client = Self {
            identity: Arc::new(identity),
            model: model.to_owned(),
            port,
            tools: vec![],
            instructions: Default::default(),
            turn: Default::default(),
            session: None,
            bare: true,
            generation:None,
            worker_output: Default::default(),
            limit: Arc::new(AtomicU64::new(u64::MAX)),
        };
        let key = match client.identity.read(None, true) {
            Ok(grant) => {
                // A local preflight has offline=true. Production OAuth clients
                // require a fresh online snapshot at the actual model call.
                if matches!(grant, Auth::Key(_) | Auth::Configured(..)) {
                    client.build(&grant, None, false)?;
                }
                Some(grant.secret().to_owned())
            }
            Err(Error::Expired) if client.identity.subscriptions && port.is_none() => None,
            Err(e) => return Err(client.identity.explain(e)),
        };
        Ok((client, key))
    }

    pub(crate) fn set_worker_output(&self, limit: Option<u64>) {
        self.worker_output.store(limit.unwrap_or(0), Ordering::SeqCst);
    }

    /// Keep the approved identity and transport. A child cannot change
    /// provider or update the parent's retry limit.
    pub(crate) fn child_model(&self, model: &str) -> Self {
        let ceiling = self.worker_output.load(Ordering::SeqCst);
        Self {
            model: model.to_owned(),
            generation: (ceiling != 0).then(|| serde_json::json!({"max_tokens": ceiling})),
            worker_output: Default::default(),
            limit: Arc::new(AtomicU64::new(u64::MAX)),
            ..self.clone()
        }
    }

    pub(crate) fn configured(&self, tools: Vec<Value>, instructions: Arc<RwLock<String>>) -> Self {
        Self {
            tools,
            instructions,
            bare: false,
            ..self.clone()
        }
    }

    pub(crate) fn with_turn(mut self, turn: crate::compose::Turn) -> Self {
        self.turn = turn;
        self
    }

    pub(crate) fn with_generation(mut self,params:Value)->Self {
        self.generation=Some(params);
        self
    }

    pub(crate) fn bind_session(&mut self, id: &str) {
        self.session = Some(id.to_owned());
    }

    /// The session chooses a supported level before the first model call.
    pub(crate) fn thinking(&self, level: &str) -> Option<&'static str> {
        if let Some(route) = &self.identity.route {
            let model = route.model(&self.model).ok()?;
            let protocol = Protocol::new(model.extra.get("api")?.as_str()?).ok()?;
            if !matches!(protocol, Protocol::Responses | Protocol::Azure) {
                return None;
            }
            let target = Target::from_model(protocol, model);
            // Keep Azure's existing off behavior, including when off maps to null.
            return (protocol == Protocol::Responses || target.thinks(level))
                .then(|| target.clamp_thinking(level));
        }
        let provider = self.identity.provider.as_str();
        let protocol = match provider {
            "openai" => Protocol::Responses,
            "anthropic" => Protocol::Anthropic,
            _ => return None,
        };
        Some(Target::new(protocol, provider, &self.model).clamp_thinking(level))
    }

    fn build(
        &self,
        auth: &Auth,
        thinking: Option<&str>,
        rpc: bool,
    ) -> Result<Box<dyn Model>, &'static str> {
        if self.identity.file_model.as_ref().is_some_and(|name| name != &self.model) {
            return Err("The selected --dotenv key is bound to the original model.");
        }
        let (tools, text) = crate::compose::turned(&self.turn).unwrap_or_else(|| {
            let text = self
                .instructions
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (self.tools.clone(), text.clone())
        });
        if let Some(route) = &self.identity.route {
            let Auth::Configured(key, components) = auth else {
                return Err("Configured providers require an API key.");
            };
            let model = route.model(&self.model)?;
            let mut parts = components.clone();
            let headers = route.headers(model, &mut parts)?;
            for value in &parts {
                protect(&self.identity.secrets, &self.identity.protected, value);
            }
            for (_, value) in &headers {
                protect(&self.identity.secrets, &self.identity.protected, value);
            }
            let client = waing_host::openai::Configured::new(model, key, &headers, parts, tools, text)
                .map_err(|_| "Invalid configured provider request.")?;
            let client=match &self.generation {
                Some(params)=>client.with_generation_params(params.clone()).map_err(|_|"Invalid generation parameters.")?,
                None=>client,
            };
            return Ok(Box::new(client));
        }
        let invalid = |_| "Tool definitions are not valid.";
        match (self.identity.provider.as_str(), auth) {
            ("amazon-bedrock", Auth::Key(key)) => {
                // Validate the regional endpoint even in the binary tests.
                // A local fixture always receives the SDK's fixed dummy bearer.
                let regional = Bedrock::new(&self.model, &crate::compose::bedrock_region(), key)
                    .map_err(|_| "Invalid Bedrock model, region or bearer credential.")?;
                let api = match self.port {
                    None => regional,
                    #[cfg(debug_assertions)]
                    Some(port) => Bedrock::loopback(&self.model, port)
                        .map_err(|_| "Invalid Bedrock test configuration.")?,
                    #[cfg(not(debug_assertions))]
                    Some(_) => return Err("Bedrock test transport unavailable."),
                };
                let api=if let Some(params)=&self.generation {
                    api.with_generation_params(params.clone()).map_err(|_|"Invalid generation parameters.")?
                } else { api };
                Ok(Box::new(api.with_tools(tools).map_err(invalid)?.with_instructions(&text)))
            }
            ("openai", Auth::Key(key)) => {
                let mut api = match self.port {
                    Some(port) => OpenAi::loopback(&self.model, port),
                    None => OpenAi::new(&self.model, key),
                }
                .map_err(|_| "The model name or OPENAI_API_KEY is not valid.")?;
                if self.bare {
                    api = api.without_output_limit();
                }
                if let Some(params)=&self.generation {
                    api=api.with_generation_params(params.clone()).map_err(|_|"Invalid generation parameters.")?;
                }
                if rpc {
                    api = api.with_rpc_publication();
                }
                if let Some(level) = thinking {
                    api = api.with_thinking(level);
                }
                if let Some(id) = &self.session
                    && let Ok(keyed) = api.clone().with_session(id)
                {
                    api = keyed;
                }
                Ok(Box::new(
                    api.with_tools(tools)
                        .map_err(invalid)?
                        .with_instructions(&text),
                ))
            }
            ("anthropic", Auth::Key(key)) => {
                let api = match self.port {
                    Some(port) => Anthropic::loopback(&self.model, port),
                    None => Anthropic::new(&self.model, key),
                }.map_err(|e| match e {
                    waing_host::Error::Unsupported => "Anthropic needs an API key here; a subscription token cannot be used. Set ANTHROPIC_API_KEY.",
                    _ => "The model name or ANTHROPIC_API_KEY is not valid.",
                })?;
                let api = match thinking {
                    Some(level) => api.with_thinking(level),
                    None => api,
                };
                Ok(Box::new(api.with_tools(tools).with_instructions(&text)))
            }
            ("anthropic", Auth::Subscription(grant)) => {
                let api = signed!(AnthropicOAuth, self, grant);
                Ok(Box::new(
                    api.with_tools(tools)
                        .map_err(invalid)?
                        .with_instructions(&text),
                ))
            }
            ("openai-codex", Auth::Subscription(grant)) => {
                if grant.account_id().is_none() {
                    return Err("The signed-in Codex account could not be verified.");
                }
                let mut api = signed!(Codex, self, grant);
                if let Some(id) = &self.session {
                    api = api
                        .with_session(id)
                        .map_err(|_| "The chat ID is invalid.")?;
                }
                let api=if let Some(params)=&self.generation {
                    api.with_generation_params(params.clone()).map_err(|_|"Invalid generation parameters.")?
                } else { api };
                Ok(Box::new(
                    api.with_tools(tools)
                        .map_err(invalid)?
                        .with_instructions(&text),
                ))
            }
            ("github-copilot", Auth::Subscription(grant)) => {
                let api = signed!(Copilot, self, grant);
                let api=if let Some(params)=&self.generation {
                    api.with_generation_params(params.clone()).map_err(|_|"Invalid generation parameters.")?
                } else { api };
                Ok(Box::new(
                    api.with_tools(tools)
                        .map_err(invalid)?
                        .with_instructions(&text),
                ))
            }
            _ => Err("This provider does not support the selected credential."),
        }
    }
    fn failure(&self, why: String) -> Response {
        Response {
            message: Message {
                role: "assistant".into(),
                fields: serde_json::Map::from_iter([
                    ("content".into(), json!([])),
                    ("stop_reason".into(), json!("error")),
                    ("error_message".into(), json!(why)),
                    ("provider".into(), json!(self.identity.provider)),
                    ("model".into(), json!(self.model)),
                    ("retryable".into(), json!(false)),
                ]),
            },
            events: vec!["start", "error"],
        }
    }

    fn measured_request(
        &self,
        call: Call<'_>,
        instructions: Option<&str>,
        rpc: bool,
    ) -> (Response, Option<Measurements>) {
        let mut usage = None;
        let response = self.request(call.abort, call.thinking, rpc, |api| {
            let (answer, measured) = api.stream_measured(call, instructions);
            usage = measured;
            answer
        });
        (response, usage)
    }

    fn request(
        &self,
        abort: &AtomicBool,
        thinking: Option<&str>,
        rpc: bool,
        send: impl FnOnce(&dyn Model) -> Response,
    ) -> Response {
        if abort.load(Ordering::SeqCst) {
            let mut response = self.failure("Cancelled".into());
            response
                .message
                .fields
                .insert("stop_reason".into(), json!("aborted"));
            return response;
        }
        let network = Net {
            http: &CredentialHttp::new(),
            clock: &SystemClock,
            endpoints: &Endpoints::default(),
        };
        // Loopback can never refresh with a production authorization server.
        let grant = match self
            .identity
            .read(self.port.is_none().then_some(&network), false)
        {
            Ok(auth) => auth,
            Err(e) => return self.failure(self.identity.explain(e)),
        };
        let api = match self.build(&grant, thinking, rpc) {
            Ok(api) => api,
            Err(e) => return self.failure(e.to_owned()),
        };
        let limit = self.limit.load(Ordering::SeqCst);
        if limit != u64::MAX {
            api.limit_output(limit);
        }
        send(api.as_ref())
    }
}

impl Model for Live {
    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        self.request(abort, None, false, |api| api.respond(history, abort, emit))
    }

    fn stream(&self, call: Call<'_>) -> Response {
        self.request(call.abort, call.thinking, false, |api| api.stream(call))
    }

    fn stream_constrained(&self, call: Call<'_>, instructions: &str) -> Response {
        self.request(call.abort, call.thinking, false, |api| {
            api.stream_constrained(call, instructions)
        })
    }

    fn stream_measured(
        &self,
        call: Call<'_>,
        instructions: Option<&str>,
    ) -> (Response, Option<Measurements>) {
        self.measured_request(call, instructions, false)
    }

    fn limit_output(&self, tokens: u64) -> bool {
        // Copilot mixes protocols, even within the Claude family. Only
        // Messages clients can lower max_tokens on a context retry.
        let messages = match self.identity.provider.as_str() {
            "anthropic" => true,
            "github-copilot" => waing_host::models::catalog().iter().any(|entry| {
                entry.provider == "github-copilot"
                    && entry.id == self.model
                    && entry.extra.get("api").and_then(Value::as_str) == Some("anthropic-messages")
            }),
            _ => false,
        };
        if !messages {
            return false;
        }
        let tokens = tokens.max(1);
        self.limit.fetch_min(tokens, Ordering::SeqCst) > tokens
    }
}

/// RPC's primary model. Credential resolution and output limits still
/// belong to the same client used by the other CLI modes.
pub(crate) struct Rpc<'a>(pub &'a Live);

impl Model for Rpc<'_> {
    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        self.0.respond(history, abort, emit)
    }

    fn stream(&self, call: Call<'_>) -> Response {
        self.0
            .request(call.abort, call.thinking, true, |api| api.stream(call))
    }

    fn stream_constrained(&self, call: Call<'_>, instructions: &str) -> Response {
        self.0.request(call.abort, call.thinking, true, |api| {
            api.stream_constrained(call, instructions)
        })
    }

    fn stream_measured(
        &self,
        call: Call<'_>,
        instructions: Option<&str>,
    ) -> (Response, Option<Measurements>) {
        self.0.measured_request(call, instructions, true)
    }

    fn limit_output(&self, tokens: u64) -> bool {
        self.0.limit_output(tokens)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_provider::{Fake, FakeClock, MARK};
    use super::*;
    use waing_host::credentials::{DeviceCode, SignIn, SignInUi};

    #[test]
    fn cli_and_rpc_forward_constraints_after_credential_resolution() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;
        use std::time::{Duration, Instant};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let identity = Identity {
            provider: "openai".into(),
            profile: None,
            file_model: None,
            fallback: Some("synthetic-marker".into()),
            route: None,
            subscriptions: false,
            secrets: Default::default(),
            protected: Default::default(),
        };
        let (live, _) = Live::prepare(
            identity,
            "gpt-6-luna",
            Some(listener.local_addr().unwrap().port()),
        )
        .unwrap();
        let live = live.configured(vec![], Arc::new(RwLock::new("base".into())));
        let server = std::thread::spawn(move || {
            listener.set_nonblocking(true).unwrap();
            for (index, rule) in ["local restriction", "rpc restriction"]
                .into_iter()
                .cycle()
                .take(4)
                .enumerate()
            {
                let start = Instant::now();
                let mut socket = loop {
                    if let Ok((s, _)) = listener.accept() {
                        break s;
                    }
                    assert!(start.elapsed() < Duration::from_secs(5));
                    std::thread::sleep(Duration::from_millis(5));
                };
                socket.set_nonblocking(false).unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&socket).take(16 * 1024);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).unwrap() > 0);
                }
                let len = headers
                    .to_ascii_lowercase()
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: ")?.parse().ok())
                    .unwrap();
                assert!(len <= 64 * 1024);
                let mut body = vec![0; len];
                reader.into_inner().read_exact(&mut body).unwrap();
                let body: Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(body["input"][0]["content"], format!("base\n\n{rule}"));
                if index >= 2 {
                    let usage = if index == 2 {
                        json!({"input_tokens":41,"output_tokens":3})
                    } else {
                        json!({"output_tokens":3})
                    };
                    let done = json!({"type":"response.completed","response":{
                        "id":"r","status":"completed","usage":usage,
                        "output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]
                    }});
                    let data = format!("data: {done}\n\n");
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}", data.len()).unwrap();
                    continue;
                }
                write!(
                    socket,
                    "HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
        });
        let rpc = Rpc(&live);
        for (model, rule) in [
            (&live as &dyn Model, "local restriction"),
            (&rpc, "rpc restriction"),
        ] {
            let message: Message =
                serde_json::from_value(serde_json::json!({"role":"user","content":"test"}))
                    .unwrap();
            let _ = model.stream_constrained(
                Call {
                    history: &[message],
                    abort: &AtomicBool::new(false),
                    text: &mut |_| {},
                    thinking: None,
                    event: &mut |_| {},
                },
                rule,
            );
        }
        for (model, rule, expected) in [
            (&live as &dyn Model, "local restriction", Some(41)),
            (&rpc, "rpc restriction", None),
        ] {
            let message = serde_json::from_value(json!({"role":"user","content":"test"})).unwrap();
            let (answer, usage) = model.stream_measured(
                Call {
                    history: &[message],
                    abort: &AtomicBool::new(false),
                    text: &mut |_| {},
                    thinking: None,
                    event: &mut |_| {},
                },
                Some(rule),
            );
            assert_eq!(answer.message.text(), "ok");
            let usage = usage.expect("resolved model lost usage");
            assert_eq!(usage.prompt, expected);
            assert_eq!(usage.output, Some(3));
        }
        server.join().unwrap();
        assert_eq!(*live.instructions.read().unwrap(), "base");
    }

    #[test]
    fn current_identity_follows_replacement_logout_and_environment_fallback() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path());
        let identity = Identity {
            provider: "openai".into(),
            profile: Some((home.path().into(), home.path().join(".waing/agent"))),
            file_model: None,
            fallback: Some("synthetic-fallback".into()),
            route: None,
            subscriptions: false,
            secrets: Default::default(),
            protected: Default::default(),
        };
        for key in ["synthetic-first", "synthetic-second"] {
            store.set_key("openai", key).unwrap();
            assert!(identity.read(None, false).unwrap().secret() == key);
        }
        store.logout("openai").unwrap();
        assert!(identity.read(None, false).unwrap().secret() == "synthetic-fallback");
        for list in [&identity.protected, &identity.secrets] {
            let keys = crate::compose::known(list);
            for expected in ["synthetic-first", "synthetic-second", "synthetic-fallback"] {
                assert!(keys.iter().any(|key| key == expected));
            }
        }
    }

    fn fixture_live(provider: &str, model: &str) -> Live {
            Live {
                identity: Arc::new(Identity {
                    provider: provider.into(),
                    profile: None,
                    file_model: None,
                    fallback: None,
                    route: None,
                    subscriptions: true,
                    secrets: Default::default(),
                    protected: Default::default(),
                }),
                model: model.into(),
                port: None,
                tools: vec![],
                instructions: Default::default(),
                turn: Default::default(),
                session: None,
                bare: false,
                generation:None,
                worker_output: Default::default(),
                limit: Arc::new(AtomicU64::new(u64::MAX)),
            }
    }

    #[test]
    fn worker_inherits_only_the_turn_output_ceiling() {
        let parent = fixture_live("amazon-bedrock", "global.xai.grok-4.7");
        let base = parent.clone();
        let adjusted = parent.with_generation(serde_json::json!({"max_tokens":2048,"stop":["end"]}));
        adjusted.set_worker_output(Some(2048));
        let worker = base.child_model("us.amazon.nova-pro-v1:0");
        adjusted.set_worker_output(None);
        assert!(base.child_model("us.amazon.nova-pro-v1:0").generation.is_none());
        assert_eq!(worker.generation, Some(serde_json::json!({"max_tokens":2048})));
        assert!(!Arc::ptr_eq(&worker.limit, &adjusted.limit));
    }

    #[test]
    fn copilot_output_limit_tracks_the_catalog_protocol() {
        for (model, supported) in [
            ("claude-haiku-4.5", true),
            ("claude-fable-5", false),
            ("gpt-5.4-nano", false),
        ] {
            let live = fixture_live("github-copilot", model);
            assert_eq!(live.limit_output(2048), supported);
            assert!(!live.clone().limit_output(4096));
        }
    }

    struct Browser;
    impl SignInUi for Browser {
        fn open_browser(&mut self, _: &str) {}
        fn paste_code(&mut self) -> Option<String> {
            Some("synthetic".into())
        }
        fn show_device_code(&mut self, _: &DeviceCode) {
            unreachable!()
        }
    }

    #[test]
    fn model_lookup_refreshes_only_when_expired_and_remembers_both_secrets() {
        let home = tempfile::tempdir().unwrap();
        let server = Fake::start(|_, n| {
            if n > 1 {
                return (401, json!({"error": MARK}).to_string());
            }
            (200,json!({"access_token":format!("{MARK}-{n}"),"refresh_token":MARK,"expires_in":3600,"scope":"user:inference"}).to_string())
        });
        let mut endpoints = server.endpoints();
        endpoints.callback_wait_ms = 0;
        let http =
            CredentialHttp::loopback(server.url().rsplit(':').next().unwrap().parse().unwrap())
                .unwrap();
        let clock = FakeClock::new();
        let net = Net {
            clock: &clock,
            http: &http,
            endpoints: &endpoints,
        };
        let store = Store::new(home.path());
        store
            .sign_in(SignIn::Anthropic, &net, &mut Browser)
            .unwrap();
        let mut identity = Identity {
            provider: "anthropic".into(),
            profile: Some((home.path().into(), home.path().join(".waing/agent"))),
            file_model: None,
            fallback: Some("do-not-switch-accounts".into()),
            route: None,
            subscriptions: true,
            secrets: Default::default(),
            protected: Default::default(),
        };
        assert!(
            identity
                .read(Some(&net), false)
                .unwrap()
                .secret()
                .ends_with("-0")
        );
        clock.sleep_ms(3_600_000);
        identity.subscriptions = false;
        assert!(matches!(identity.read(Some(&net), false), Ok(Auth::Key(_))));
        assert_eq!(server.hits().len(), 1);
        identity.subscriptions = true;
        for _ in 0..2 {
            assert!(
                identity
                    .read(Some(&net), false)
                    .unwrap()
                    .secret()
                    .ends_with("-1")
            );
        }
        assert_eq!(server.hits().len(), 2);
        let saved = crate::compose::known(&identity.secrets);
        for n in [0, 1] {
            assert!(saved.contains(&format!("{MARK}-{n}")));
        }
        clock.sleep_ms(3_600_000);
        let Err(e) = identity.read(Some(&net), false) else {
            panic!("failed renewal changed account")
        };
        assert!(!identity.explain(e).contains(MARK));
        assert_eq!(server.hits().len(), 3);
    }
}
