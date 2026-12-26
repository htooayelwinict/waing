//! The one place a session is put together.
//!
//! `plan` reads the options, the settings files, the saved credentials and
//! the environment at startup. Model calls check credentials again before each
//! stream. The plan returns everything a chat is built from: the
//! tools, the provider client with its instructions, the clients used for
//! summaries, the retry budget and how the terminal is drawn. `launch.rs`
//! opens the chat file and runs the mode; it decides none of these and reads
//! no environment variable. New wiring (search, sign-in, packages, more
//! providers) is added here.
//!
//! A feature adds its tools, commands, instructions and skills from its own
//! file in `features/` through `Feature`; see `features.rs`.
//!
//! What goes to stderr (one rule, from the reference `waing/cli.py`): a
//! start-up failure as one line that names its cause, warnings and notices
//! about the run (a setting that was ignored, a chat that goes to a test
//! server, an interrupted turn, a call that could not be approved), and in
//! print mode the reason a turn failed. The answer and the JSON and RPC
//! streams go to stdout only, and nothing else does.
pub(crate) mod theme;
mod trust;
mod dotenv;
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use waing_host::{
    cli::{Exit, Options},
    compaction_owner, config,
    contracts::Message,
    r#loop::{ToolExecution, ToolOutcome, ToolResult},
    models,
    policy::{self, Effect},
    resources, runtime,
    terminal,
};
use waing_host::{
    automation::Packages,
    package_api::{Loaded, LocalHost, Profile, Service},
};
use waing_host::openai::OpenAi;
use crate::features::credentials::model::{Identity, Live};

pub(crate) fn error(text: &str) -> Exit {
    Exit {
        code: 1,
        stdout: String::new(),
        stderr: format!("{text}\n"),
    }
}
/// A start-up failure that names what could not be done and why.
pub(crate) fn failed(what: &str, why: impl std::fmt::Display) -> Exit {
    error(&format!("Session unavailable: {what}: {why}"))
}
pub(crate) fn flag<'a>(o: &Options<'a>, key: &str) -> Option<&'a str> {
    o.flags
        .iter()
        .rev()
        .find(|(k, _)| *k == key)
        .and_then(|x| x.1)
}
pub(crate) fn has(o: &Options<'_>, key: &str) -> bool {
    o.flags.iter().any(|(k, _)| *k == key)
}
/// One variable of the process environment. Every read is here.
fn env(name: &str) -> Option<String> {
    std::env::var(name).ok()
}
pub(crate) fn home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
}
/// The person's agent folder: `WAING_CODING_AGENT_DIR`, else
/// `~/.waing/agent` (`config::agent_dir`).
pub(crate) fn agent_dir() -> Option<PathBuf> {
    let named = env("WAING_CODING_AGENT_DIR").filter(|d| !d.is_empty());
    let path = match (home(), named) {
        (Some(home), named) => config::agent_dir(&home, named.as_deref()),
        (None, Some(named)) if !named.starts_with('~') => named.into(),
        _ => return None,
    };
    std::path::absolute(path).ok()
}
/// A configured catalog is shared by all workspaces, with no per-cwd suffix.
pub(crate) fn session_dir() -> Result<Option<PathBuf>, Exit> {
    let Some(path) = env("WAING_CODING_AGENT_SESSION_DIR").filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let expanded = if path == "~" || path.starts_with("~/") {
        let home = home().ok_or_else(|| failed("the session folder", "HOME is not set"))?;
        config::agent_dir(&home, Some(&path))
    } else {
        PathBuf::from(path)
    };
    std::path::absolute(expanded)
        .map(Some)
        .map_err(|e| failed("the session folder", e))
}
/// The port of the local test server, when this run is pointed at one.
fn loopback() -> Result<Option<u16>, Exit> {
    // Only absence permits a production destination. A bad fixture port
    // must stop before any credential lookup, refresh or model request.
    let Some(value) = std::env::var_os("WAING_TEST_LOOPBACK_PORT") else {
        return Ok(None);
    };
    value.to_str()
        .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .map(Some)
        .ok_or_else(|| failed("the test server", "WAING_TEST_LOOPBACK_PORT is not a port"))
}

/// What a feature is told about the session being put together.
pub(crate) struct Context<'a> {
    pub options: &'a Options<'a>,
    /// The session's canonical working folder.
    pub cwd: &'a Path,
    /// The person's agent folder, when there is a home.
    pub agent: Option<&'a Path>,
    /// The merged settings; `settings.get("key")` is null when unset.
    pub settings: &'a Settings,
    /// The project folder may add its own settings and resources.
    pub trusted: bool,
    pub provider: &'a str,
    pub model: &'a str,
    /// One variable of the process environment. Features read it here only.
    pub env: fn(&str) -> Option<String>,
    /// The session may not start programs of its own: it is never offered
    /// `tmux`, `bash` or `process` (`session_runtime_composition.py`). An
    /// ordinary chat is not confined.
    pub confined: bool,
}
/// The open chat, as a running tool call sees it.
pub(crate) struct Chat<'a> {
    /// The chat's ID.
    pub id: &'a str,
    /// The chat's file; None for a chat that is not saved.
    pub file: Option<&'a Path>,
    pub cwd: &'a Path,
    /// The provider key of this run, which no tool result may carry. None
    /// for a session without a key.
    pub secret: Option<&'a str>,
    /// Runs a child session; clone it to keep it after the call returns.
    pub child: &'a Child,
    pub bound: &'a std::sync::RwLock<Bound>,
    /// The lists `keys` reads: the keys given and the ones protected later.
    pub held: [&'a Secrets; 2],
}
impl Chat<'_> {
    /// Freeze the active grant from the same turn offer used by the parent.
    pub(crate) fn delegation(&self) -> (std::sync::Arc<Resources>, Vec<String>) {
        let bound = self.bound.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let offer = bound.turn.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let names = offer.as_ref().map_or(&bound.parent, |o| &o.names);
        (bound.resources.clone(), names.clone())
    }
    /// Every key the run holds now, each once. The lists grow while the
    /// chat runs, so ask at the time of use. What a feature stores or sends
    /// on must hold none of them.
    pub(crate) fn keys(&self) -> Vec<String> {
        let mut keys = known(self.held[0]);
        for key in known(self.held[1]) {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }
}
/// Keep the actual role for approval labels, independently of its model binding.
pub(crate) struct ChildTask<'a> {
    /// Explicit capability for a host-approved handoff. Ordinary subagents have none.
    pub mcp: Option<worker_mcp::Grant>,
    pub submission: Option<std::sync::Arc<waing_host::delegation::Submission>>,
    pub id: &'a str,
    pub model_role: Option<&'static str>,
}

#[cfg(test)]
impl<'a> From<&'a str> for ChildTask<'a> {
    fn from(id: &'a str) -> Self {
        Self { id, model_role: None, submission: None, mcp: None }
    }
}

/// No permitted text model means no child session was launched. Only
/// failures from a selected session use the backend error channel.
type ChildRun = Result<Option<(String, Vec<Value>)>, String>;

/// Run a child session with the selected model: `(role, task, goal, context,
/// tools, stop)` gives the child's final text and its tool trace (objects
/// with `toolName`, `status`, `argsPreview`, `resultPreview`), or why it
/// failed. `goal`, then `context` when it is not empty, is the child's
/// prompt; its instructions are Waing's for the tools it gets. Of `tools`
/// the child of a provider chat gets the built-in ones (`CHILD_TOOLS`); any
/// other chat's child gets those that only read. A call with an effect is
/// asked about in the chat's own panel, which names the child by `role` and
/// `task` (the id the chat shows for it); where nobody can be asked it is
/// refused. `stop` is asked between the child's turns. Safe to call from
/// any thread, until the session ends.
pub(crate) type Child = std::sync::Arc<
    dyn Fn(&str, ChildTask<'_>, &str, &str, &[String], &Stop) -> ChildRun
        + Send
        + Sync,
>;
/// Asks the person about a child's call: `(call, fingerprint, child, guarded)`.
/// None when nobody answered.
pub(crate) type Asker = std::sync::Arc<dyn Fn(&Value, &str, &str, bool) -> Option<policy::Scope> + Send + Sync>;
/// The panel of the running chat, for its children. Empty when the chat has
/// none or is not running.
#[derive(Clone, Default)]
pub(crate) struct Panel {
    current: std::sync::Arc<std::sync::RwLock<Option<OpenPanel>>>,
    workers: std::sync::Arc<worker_mcp::Admission>,
}
struct OpenPanel {
    ask: Asker,
    lease: waing_host::ToolLease,
    generation: std::sync::Arc<()>,
}
/// Takes the panel away from the children when dropped.
pub(crate) struct Asking {
    panel: Panel,
    generation: std::sync::Weak<()>,
}
impl Panel {
    /// Children ask through `asker` until the returned value is dropped.
    pub(crate) fn open(&self, lease: waing_host::ToolLease, ask: Asker) -> Asking {
        let generation = std::sync::Arc::new(());
        let guard = Asking { panel: self.clone(), generation: std::sync::Arc::downgrade(&generation) };
        *self.current.write().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(OpenPanel { ask, lease, generation });
        guard
    }
    fn asker(&self) -> Option<Asker> {
        let panel = self.current.read().ok()?;
        let panel = panel.as_ref()?;
        (!panel.lease.revoked()).then(|| panel.ask.clone())
    }
}
impl Drop for Asking {
    fn drop(&mut self) {
        let mut panel = self.panel.current.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if panel.as_ref().is_some_and(|p| self.generation.ptr_eq(&std::sync::Arc::downgrade(&p.generation))) {
            *panel = None;
        }
    }
}
/// Asked between a child's turns; true ends it. It is called on the thread
/// that runs the child's tools, so it must be `Sync`.
pub(crate) type Stop = dyn Fn() -> bool + Sync;
/// The provider client before tools and instructions are chosen.
#[derive(Clone)]
enum Base {
    Local,
    Profile(u16),
    Live(Live),
}
/// What a child session is built from. Owned, so it outlives a tool call.
#[derive(Clone)]
struct Family {
    features: std::sync::Weak<Features>,
    policy_source: PolicySource,
    base: Base,
    primary: models::Model,
    thinking: String,
    cwd: PathBuf,
    agent: Option<PathBuf>,
    settings: Settings,
    project: bool,
    /// The skill locations in use, as the chat's last reload left them.
    given: std::sync::Arc<std::sync::RwLock<Bound>>,
    secret: Option<String>,
    secrets: Secrets,
    protected: Secrets,
    retry: (usize, u64),
    panel: Panel,
}
/// The tools of a child: built-in ones. Reads run on their own; anything
/// else is asked about in the parent chat's panel.
struct Reads {
    mcp: Option<worker_mcp::Worker>,
    submission: Option<std::sync::Arc<waing_host::delegation::Submission>>,
    local: policy::LocalTools,
    names: Vec<String>,
    secrets: Secrets,
    panel: Panel,
    /// "role (task id)", as the panel names the child.
    child: String,
}
impl Reads {
    fn submission(&self, call: &Value) -> Option<&waing_host::delegation::Submission> {
        self.submission.as_deref().filter(|s| call["name"] == s.name())
    }
}
impl runtime::Tools for Reads {
    fn bind_session(&self, session: &runtime::ToolContext<'_>) -> Result<(), waing_host::Error> {
        self.local.bind_session(session)
    }

    fn authorize(&self, call: &Value) -> Result<(), String> {
        let name = call["name"].as_str().ok_or("Missing tool")?;
        if !self.names.iter().any(|n| n == name) {
            return Err("Tool disabled".into());
        }
        if self.submission(call).is_some() || (name == "mcp" && self.mcp.as_ref().is_some_and(|m| m.current())) {
            return Ok(());
        }
        let Some(ask) = self.panel.asker() else {
            // Nobody can be asked: an effect is refused, as the chat's own.
            return self.local.authorize(call);
        };
        // Cancellation reaches the panel and the turn, not this flag.
        let unused = AtomicBool::new(false);
        self.local.authorize_with_guard(call, &unused, |fingerprint, guarded| {
            ask(call, fingerprint, &self.child, guarded)
        })
    }
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        if let Some(submission) = self.submission(call) {
            return match submission.submit(call["id"].as_str().unwrap_or_default(), &call["arguments"], &|| {
                abort.load(std::sync::atomic::Ordering::SeqCst)
            }) {
                Ok(details) => ToolResult::Detailed {
                    text: "Typed result accepted.".into(),
                    details,
                    terminate: true,
                },
                Err(reason) => ToolResult::Error(reason.into()),
            };
        }
        let result = if call["name"] == "mcp" {
            let Some(worker) = &self.mcp else {
                return ToolResult::Error("Worker MCP unavailable".into());
            };
            worker.execute(&self.panel, &self.child, call, abort)
        } else {
            self.local.execute(call, abort)
        };
        // The same rule as the chat's own tools, pictures included.
        known(&self.secrets)
            .iter()
            .fold(result, |result, key| {
                crate::launch::without_key(result, key)
            })
    }
    fn validate(&self, call: &mut Value) -> Result<(), String> {
        // Submission validates raw output without ordinary argument coercion.
        if self.submission(call).is_some() {
            return Ok(());
        }
        if call["name"] == "mcp" && self.mcp.is_some() {
            return call["arguments"].is_object().then_some(()).ok_or_else(|| "Invalid MCP request".into());
        }
        self.local.validate(call)
    }
}
const READS: [&str; 4] = ["read", "ls", "find", "grep"];
/// The built-in tools a provider chat's child may be given, in the
/// reference's order (`subagents.py:50`). Its `process` and `tmux` are not
/// here: no child can own one yet.
const CHILD_TOOLS: [&str; 7] = ["read", "grep", "find", "ls", "bash", "edit", "write"];
/// Of the names a child is handed, the ones it can run, in the handed
/// order and each once: the reference gives the child exactly its list
/// (`session_subagents.py:605-609`, `active_tool_names=list(task.allowed_tools)`).
fn child_tools(live: bool, handed: &[String]) -> Vec<&'static str> {
    let offered = if live { &CHILD_TOOLS[..] } else { &READS[..] };
    let mut names: Vec<&'static str> = vec![];
    for name in handed {
        if let Some(known) = offered.iter().copied().find(|known| known == name)
            && !names.contains(&known)
        {
            names.push(known);
        }
    }
    names
}
impl Family {
    /// model_roles.py:94-155. A reviewer may use the worker binding, then
    /// either role can use the primary. Only the approved provider has a
    /// transport. Never forward its authorization to another provider.
    fn child_model(&self, role: &str) -> Option<(String, String)> {
        if matches!(self.base, Base::Local) {
            return Some((self.primary.id.clone(), self.thinking.clone()));
        }
        let catalog = registry::catalog(self.agent.as_deref());
        let available = |m: &models::Model| {
            m.provider == self.primary.provider && m.input.iter().any(|input| input == "text")
                && m.provider != "anthropic"
                && !m.id.to_ascii_lowercase().contains("claude")
                && m.extra.get("api").and_then(Value::as_str) != Some("anthropic-messages")
        };
        let routed = if role == "reviewer" { "reviewer" } else { "worker" };
        let roles = &self.settings.get("modelRoles");
        let candidates: &[&str] = if routed == "reviewer" { &["reviewer", "worker"] } else { &["worker"] };
        for &candidate in candidates {
            if let Some(selector) = roles[candidate].as_str().map(str::trim).filter(|s| !s.is_empty())
                && let Some(found) = models::pattern(selector, &catalog)
                && found.warning.is_none()
                && available(found.model)
            {
                return Some((found.model.id.clone(), found.thinking.unwrap_or(&self.thinking).to_owned()));
            }
        }
        available(&self.primary)
            .then(|| (self.primary.id.clone(), self.thinking.clone()))
    }

    fn run(
        &self,
        role: &str,
        task: ChildTask<'_>,
        goal: &str,
        context: &str,
        tools: &[String],
        stop: &Stop,
    ) -> ChildRun {
        use waing_host::{OperationId, OperationState, Sdk, SessionSpec, Turn, TurnRequest};
        // Only a provider chat has a panel; elsewhere a child only reads.
        let Some((model, thinking)) = self.child_model(task.model_role.unwrap_or(role)) else {
            return Ok(None);
        };
        let mcp = if let Some(grant) = task.mcp {
            if role != "worker" || !tools.iter().any(|n| n == "mcp") || stop() {
                return Err("Worker MCP unavailable".into());
            }
            // A caller can narrow a configured parent, never construct a
            // server or copy an address from a handoff description.
            let features = self.features.upgrade().ok_or("Parent session closed")?;
            let parent = features.tool("mcp").and_then(|(part,_)| part.configured_proxy())
                .ok_or("Parent MCP unavailable")?.lock().map_err(|_| "Parent MCP unavailable")?;
            Some(self.admit_worker_mcp(&parent, task.id, grant)?)
        } else {
            None
        };
        let submission = task.submission;
        let task = task.id;
        let live = matches!(self.base, Base::Live(_));
        let mut names: Vec<&str> = child_tools(live, tools);
        let given = self.given.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        let given: Vec<String> = given.skills.clone();
        let given: Vec<&str> = given.iter().map(String::as_str).collect();
        let none = Features::default();
        let system = instructions(
            &given,
            &self.cwd,
            self.agent.as_deref(),
            &self.settings,
            self.project,
            &names,
            &none,
        );
        let mut schemas = definitions(&names, &none);
        if mcp.is_some() {
            names.push("mcp");
            schemas.push(crate::features::mcp::definition());
        }
        if let Some(capture) = &submission {
            names.push(capture.name());
            schemas.push(capture.definition());
        }
        let invalid = |_| "The child's tools are not valid.".to_owned();
        let client = match &self.base {
            Base::Local => Client::Local(runtime::LocalModel),
            Base::Profile(port) => {
                let api = OpenAi::profile_loopback(&self.primary.provider, &model, *port).map_err(invalid)?;
                Client::OpenAi(api.local_schema(schemas).map_err(invalid)?)
            }
            Base::Live(api) => Client::Live(api.child_model(&model).configured(
                schemas,
                std::sync::Arc::new(std::sync::RwLock::new(system)),
            )),
        };
        // A provider chat's child is under the chat's own policy
        // (session_policy_controller.py:78); any other child only reads.
        let (mode, auto) = match live {
            true => self.settings.policy(),
            false => (policy::Mode::Enforce, vec![Effect::Read]),
        };
        let mut local = policy::LocalTools::new(&self.cwd, policy::Policy::new(mode, auto))?;
        if let Some(key) = &self.secret {
            local = local.with_secret(key);
        }
        local = local.with_protected_keys(self.protected.clone());
        if names.contains(&"bash") {
            local = local.with_shell();
        }
        let tools = Reads {
            mcp,
            submission: submission.clone(),
            local,
            names: names.iter().map(|n| (*n).to_owned()).collect(),
            secrets: self.secrets.clone(),
            panel: self.panel.clone(),
            child: format!("{role} ({task})"),
        };
        let down = |e| format!("The child session could not run: {e:?}");
        let id = crate::bots::nonce().map_err(|e| e.to_owned())?;
        let sdk = Sdk::local(crate::recovery::config()).map_err(down)?;
        let key = crate::recovery::key(&format!("child-{id}")).map_err(down)?;
        let scope = self.policy_source.scope(key.clone(), id, task);
        let load = |_: runtime::constraints::Boundary<'_>| self.policy_source.snapshot(&scope);
        let session = sdk.local_session(SessionSpec::Create(key)).map_err(down)?;
        let stopped = |_: &[Message]| stop();
        let mut driver = runtime::Driver::new(client.model(), &tools);
        if let Client::Live(api) = &client {
            driver.thinking = api.thinking(&thinking);
        }
        driver.constraints = Some(runtime::constraints::Binding {
            scope: &scope,
            load: &load,
            reserved_tokens: 0,
        });
        driver.should_stop = Some(&stopped);
        driver.active_tools = Some(&names);
        driver.allow_images = !self.settings.blocks_images();
        (driver.max_retries, driver.retry_delay_ms) = self.retry;
        let operation = OperationId::new("child").map_err(down)?;
        let text = match context.trim() {
            "" => goal.to_owned(),
            context => format!("{goal}\n\n{context}"),
        };
        let turn = Turn::Prompt {
            text,
            images: vec![],
        };
        let request = TurnRequest {
            operation: operation.clone(),
            turn,
        };
        session.run(&driver, request).map_err(down)?;
        let handle = session.automation_handle();
        let Ok(OperationState::Terminal { result, .. }) = handle.lookup(operation) else {
            return Err("The child session did not finish.".into());
        };
        let trace: Value = serde_json::from_str(&result).map_err(|_| "The child's result could not be read.")?;
        if let Some(capture) = submission {
            // Unconfirmed calls settle as validation failures with the child trace.
            let _ = capture.confirm(trace["transcript"].as_array().map_or(&[], Vec::as_slice));
        }
        outcome(&trace).map(Some)
    }
}
/// A finished child's final text and tool trace, from its transcript.
fn outcome(trace: &Value) -> Result<(String, Vec<Value>), String> {
    let cut = |text: String| -> String { text.chars().take(240).collect() };
    let empty = vec![];
    let transcript = trace["transcript"].as_array().unwrap_or(&empty);
    let text_of = |message: &Value| match &message["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().filter(|b| b["type"] == "text");
            texts.filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("")
        }
        _ => String::new(),
    };
    let mut calls = vec![];
    for message in transcript {
        let blocks = message["content"].as_array().into_iter().flatten();
        for call in blocks.filter(|b| b["type"] == "toolCall") {
            let result = transcript
                .iter()
                .find(|m| m["role"] == "toolResult" && m["tool_call_id"] == call["id"]);
            let status = match result {
                None => "pending",
                Some(r) if r["is_error"] == true => "error",
                Some(_) => "completed",
            };
            calls.push(json!({
                "toolCallId": call["id"],
                "toolName": call["name"],
                "status": status,
                "argsPreview": cut(call["arguments"].to_string()),
                "resultPreview": cut(result.map(text_of).unwrap_or_default()),
            }));
        }
    }
    let last = transcript.iter().rev().find(|m| m["role"] == "assistant");
    let Some(last) = last else {
        return Err("The child gave no answer.".into());
    };
    if last["stop_reason"] == "error" {
        let why = last["error_message"].as_str().unwrap_or("the provider failed");
        return Err(why.to_owned());
    }
    Ok((text_of(last), calls))
}
/// One tool a feature offers. It is offered when `--tools` names it, or
/// without `--tools` when the feature lists it in `defaults`.
pub(crate) struct Tool {
    /// `{"name", "description", "parameters"}`, as the provider is told.
    pub definition: Value,
    /// The line under "Available tools:" in the instructions; empty for none.
    pub snippet: &'static str,
    /// Lines under "Guidelines:" in the instructions.
    pub guidelines: &'static [&'static str],
    /// What a call may do. A tool that only reads, or has no effect, runs on
    /// its own; any other effect needs a person's answer on the terminal
    /// for each call, and is refused where nobody can be asked.
    pub effects: &'static [Effect],
}
impl Tool {
    pub(crate) fn name(&self) -> &str {
        self.definition["name"].as_str().unwrap_or_default()
    }
}
/// What one feature adds to a session. Every part is optional. The value
/// lives as long as the session, so a service a feature starts is stopped in
/// its `Drop`.
pub(crate) trait Feature: Send + Sync {
    #[cfg(feature = "extensions")]
    fn plugin(&self) -> Option<&waing_host::plugins::core::CoreTools> { None }
    fn configured_proxy(&self) -> Option<&std::sync::Mutex<waing_host::integrations::proxy::Proxy>> {
        None
    }

    fn checkpoint_processes(&self, _app: &str, _history: &[waing_host::contracts::Message]) -> Vec<Value> {
        Vec::new()
    }

    /// Tools the model may be offered.
    fn tools(&self) -> Vec<Tool> {
        vec![]
    }
    /// Names of its tools that a chat started without `--tools` is offered,
    /// after the built-in four. Only where the reference does the same.
    fn defaults(&self) -> &'static [&'static str] {
        &[]
    }
    /// Refuse a call whose arguments are not usable, before anyone is asked.
    fn check(&self, _call: &Value) -> Result<(), String> {
        Ok(())
    }
    /// Run one of this feature's tools. The call was authorized. A result
    /// that can carry file content must not carry `chat.secret`: the caller
    /// only replaces the key where it stands whole.
    fn execute(&self, _chat: &Chat<'_>, _call: &Value, _abort: &AtomicBool) -> ToolResult {
        ToolResult::Error("Tool unavailable".into())
    }
    fn execute_typed(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        execution: &ToolExecution<'_>,
    ) -> ToolResult {
        self.execute(chat, call, execution.signal)
    }
    fn execute_outcome(&self, chat: &Chat<'_>, call: &Value, execution: &ToolExecution<'_>) -> ToolOutcome {
        self.execute_typed(chat, call, execution).into()
    }
    fn after_tool_outcome(&self, outcome: ToolOutcome) -> ToolOutcome {
        outcome
    }
    /// Change the arguments of a call of a built-in tool before they are
    /// validated, authorized and run (Python gives a registered artifact's
    /// byte arguments precedence this way). The same call in must give the
    /// same call out.
    fn prepare(&self, _chat: &Chat<'_>, _call: &mut Value) {}
    /// Answer a call of a built-in tool (`read`, `ls`, ...) in place of the
    /// built-in executor, or None to leave it alone. The call was authorized
    /// as the built-in tool is, and the answer is redacted like any result.
    /// The first feature that answers wins.
    fn answer(&self, _chat: &Chat<'_>, _call: &Value, _abort: &AtomicBool) -> Option<ToolResult> {
        None
    }
    fn answer_typed(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        execution: &ToolExecution<'_>,
    ) -> Option<ToolResult> {
        self.answer(chat, call, execution.signal)
    }
    /// Called before each turn a person starts, with their prompt. A feature
    /// resets its per-turn budgets here; a tool that is not active in this
    /// turn refuses its calls in `check`.
    fn turn(&self, _prompt: &str) {}
    /// The tools of the turn this prompt starts: a feature takes its own
    /// tools out of `names` or puts them in, where the reference does
    /// (`session_types.py`, `desired_turn_tool_names`). The chat's own list
    /// is back when the turn ends. A name the flags keep out is not added.
    fn offered(&self, _prompt: &str, _names: &mut Vec<String>) {}
    /// Text added to the end of the instructions, after `APPEND_SYSTEM.md`.
    fn instructions(&self) -> String {
        String::new()
    }
    /// Folders or files searched for skills, after the person's own.
    fn skills(&self) -> Vec<PathBuf> {
        vec![]
    }
    /// Names of the slash commands this feature answers, without the slash.
    fn commands(&self) -> Vec<&'static str> {
        vec![]
    }
    fn auth(
        &self,
        _name: &str,
        _ui: &mut dyn waing_host::automation::AuthUi,
        _protect: &dyn Fn(&str),
    ) -> std::io::Result<Option<String>> {
        Ok(None)
    }
    /// Run `/name args` and return what to tell the person.
    fn command(&self, _name: &str, _args: &str) -> String {
        String::new()
    }
    /// Lines printed once on stderr when the session starts.
    fn notices(&self) -> Vec<String> {
        vec![]
    }
}
/// A feature's answer when a session is put together: its part, nothing
/// when it has none in this session, or why the session cannot start.
pub(crate) type Registered = Result<Option<Box<dyn Feature>>, String>;
pub(crate) type Register = fn(&Context<'_>) -> Registered;

/// The features of one session and what they added.
#[derive(Default)]
pub(crate) struct Features {
    // These lists belong to the chat, including all its runs after
    // /compact. A different chat gets a fresh pair when features gather.
    secrets: Secrets,
    protected: Secrets,
    parts: Vec<Box<dyn Feature>>,
    /// Each offered tool and the part that runs it. The first of a name wins.
    tools: Vec<(usize, Tool)>,
}
impl Features {
    fn gather(session: &Context<'_>, all: &[(&str, Register)]) -> Result<Self, Exit> {
        let mut found = Self::default();
        for (name, register) in all {
            let part = register(session).map_err(|why| failed(&format!("{name}"), why))?;
            let Some(part) = part else { continue };
            #[cfg(feature = "extensions")]
            if part.plugin().is_some() && part.tools().iter().any(|t| LIVE_TOOLS.contains(&t.name())
                || found.tool(t.name()).is_some()) {
                return Err(failed(name, "Plugin tool name conflict"));
            }
            for tool in part.tools() {
                #[cfg(feature = "extensions")]
                if found.tool(tool.name()).is_some_and(|(prior, _)| prior.plugin().is_some()) {
                    return Err(failed(name, "Plugin tool name conflict"));
                }
                // The built-in tools keep their names.
                if LIVE_TOOLS.contains(&tool.name()) {
                    continue;
                }
                if !found.tools.iter().any(|(_, t)| t.name() == tool.name()) {
                    found.tools.push((found.parts.len(), tool));
                }
            }
            found.parts.push(part);
        }
        Ok(found)
    }
    /// The tool of this name and the feature that runs it.
    pub(crate) fn tool(&self, name: &str) -> Option<(&dyn Feature, &Tool)> {
        let (part, tool) = self.tools.iter().find(|(_, t)| t.name() == name)?;
        Some((self.parts[*part].as_ref(), tool))
    }
    /// The features' tools a chat started without `--tools` is offered.
    fn defaults(&self) -> Vec<&'static str> {
        let mut names = vec![];
        for name in self.parts.iter().flat_map(|p| p.defaults().iter().copied()) {
            if self.tool(name).is_some() && !names.contains(&name) {
                names.push(name);
            }
        }
        names
    }
    /// Let every feature prepare a call of a built-in tool.
    pub(crate) fn prepare(&self, chat: &Chat<'_>, call: &mut Value) {
        self.parts.iter().for_each(|p| p.prepare(chat, call));
    }
    /// A feature's answer to a call of a built-in tool, if one has any.
    pub(crate) fn answer_typed(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        execution: &ToolExecution<'_>,
    ) -> Option<ToolResult> {
        self.parts.iter().find_map(|p| p.answer_typed(chat, call, execution))
    }
    /// Tell every feature that a person's turn starts.
    pub(crate) fn turn(&self, prompt: &str) {
        self.parts.iter().for_each(|p| p.turn(prompt));
    }
    fn offered(&self, prompt: &str, names: &mut Vec<String>) {
        self.parts.iter().for_each(|p| p.offered(prompt, names));
    }
    /// Whether any feature answers a slash command.
    pub(crate) fn has_commands(&self) -> bool {
        self.parts.iter().any(|p| !p.commands().is_empty())
    }
    fn notices(&self) -> Vec<String> {
        self.parts.iter().flat_map(|p| p.notices()).collect()
    }
}
impl Features {
    /// Run a feature's `/name args`; None when no feature has that command.
    /// `Err` carries what to tell the person, as the chat expects it.
    pub(crate) fn run(&self, text: &str) -> Option<Result<(), String>> {
        let line = text.strip_prefix('/')?;
        let (name, args) = line.split_once(char::is_whitespace).unwrap_or((line, ""));
        let part = self.parts.iter().find(|p| p.commands().contains(&name))?;
        Some(Err(part.command(name, args.trim())))
    }
}

/// The installed packages of this session (WP6's launch hook): their
/// skills go into the instructions, and the chat takes their command,
/// prompt and skill names and reloads them with `/reload`. A person who
/// never set packages up has none, silently; a store that cannot be opened
/// is said once and the chat starts without packages.
fn packages(
    o: &Options<'_>,
    cwd: &Path,
    agent: Option<&Path>,
    project: bool,
    provider: &str,
    model: &str,
) -> Option<Loaded> {
    let agent = agent?;
    if !agent.join(".package-activation").exists() && !agent.join("packages").exists() {
        return None;
    }
    let profile = Profile {
        agent: agent.to_path_buf(),
        cwd: cwd.to_path_buf(),
        expected_profile: env("WAING_PACKAGE_PROFILE_ID"),
        trusted: false,
        offline: o.offline,
    };
    let host = std::sync::Arc::new(LocalHost::new());
    // No built-in packages, and no Python bridge in this program.
    let loaded = Service::open_with_trust(profile, host, Some(project))
        .and_then(|service| service.session(json!({"provider":provider,"id":model}), vec![], None));
    match loaded {
        Ok(loaded) => {
            for (path, _, message) in loaded.host().diagnostics() {
                eprintln!("extension: {path}: {message}");
            }
            Some(loaded)
        }
        Err(e) => {
            // The chat goes on without them; a busy store is free again
            // by the next start.
            let advice = e.advice().unwrap_or_else(|| {
                "Start the chat again to use installed packages.".into()
            });
            eprintln!("Packages unavailable: {e:?}. {advice}");
            None
        }
    }
}
/// What the chat takes its extra names and commands from: the features'
/// commands first, then the installed packages'.
pub(crate) struct Extensions<'a> {
    plan: &'a Plan<'a>,
}
impl Packages for Extensions<'_> {
    fn auth(
        &self,
        name: &str,
        ui: &mut dyn waing_host::automation::AuthUi,
    ) -> std::io::Result<Option<String>> {
        match self.plan.features.parts.iter().find(|part| part.commands().contains(&name)) {
            Some(part) => part.auth(name, ui, &|key| {
                crate::features::credentials::model::protect(&self.plan.secrets, &self.plan.protected, key);
            }),
            None => Ok(None),
        }
    }
    fn configure(&self, ui: &mut waing_host::interactive::Session) {
        match &self.plan.packages {
            Some(packages) => packages.configure(ui),
            None => {
                ui.extensions.clear();
                ui.templates.clear();
                ui.skills.clear();
            }
        }
        let own = self.plan.features.parts.iter().flat_map(|p| p.commands());
        ui.extensions.extend(own.map(str::to_owned));
        // Raw package file names need not be valid skill or prompt names.
        let bound = self.plan.bound.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        ui.templates = bound.prompts.iter().map(|(name, _)| name.clone()).collect();
        ui.skills = bound.typed.iter().map(|(name, _)| format!("skill:{name}")).collect();
    }
    /// A reload that worked also rebuilds the instructions, so the model
    /// reads the skills installed now. One that failed changes nothing.
    fn reload(&self) -> Result<String, String> {
        let said = match &self.plan.packages {
            Some(packages) => Packages::reload(packages)?,
            // The person's own prompt files and skills are read again.
            None => "Extensions reloaded (extensions: 0; skills: 0; prompts: 0; themes: 0)".into(),
        };
        self.plan.refresh()?;
        Ok(said)
    }
    fn run(&self, text: &str) -> Option<Result<(), String>> {
        let own = self.plan.features.run(text);
        own.or_else(|| self.plan.packages.as_ref()?.run(text))
    }
}

/// The person's settings: `settings.json` in the agent folder, then the
/// project's `.waing/settings.json` over it when the project is trusted
/// (Python: `SettingsManager`).
#[derive(Clone)]
pub(crate) struct Settings(Value, Value);
/// Say a warning once in a run. A chat is put together again by `/compact`,
/// `/resume` and `/reload`, which read the same files again; a fault that
/// was said is not said again, and a different one is (S12-4).
fn say_once(line: String) {
    use std::{collections::BTreeSet, sync::Mutex};
    static SAID: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());
    let mut said = SAID.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    if !said.contains(&line) {
        eprintln!("{line}");
        said.insert(line);
    }
}
/// Only policy inputs are pinned. Theme or provider changes do not confer
/// authority. Never reload a more permissive policy into existing tools.
#[derive(Clone, Default, PartialEq)]
pub(crate) struct PolicySource {
    home: Option<PathBuf>,
    agent: Option<PathBuf>,
    cwd: PathBuf,
    deny: Option<bool>,
    approved: bool,
    inputs: [Option<Value>; 2],
    workspace: (u64, u64),
}

fn workspace_identity(path: &Path) -> std::io::Result<(u64, u64)> {
    use std::os::unix::fs::MetadataExt;
    let metadata = path.symlink_metadata()?;
    if !metadata.is_dir() {
        return Err(std::io::ErrorKind::NotADirectory.into());
    }
    Ok((metadata.dev(), metadata.ino()))
}

impl PolicySource {
    pub(crate) fn scope(
        &self,
        session: waing_host::SessionKey,
        branch: String,
        task: &str,
    ) -> runtime::constraints::Scope {
        let config = crate::recovery::config();
        runtime::constraints::Scope {
            session,
            principal: config.principal,
            policy_revision: config.policy_revision,
            account: "local".into(),
            bot: "waing".into(),
            profile: "coding".into(),
            branch,
            task: task.to_owned(),
        }
    }

    pub(crate) fn snapshot(
        &self,
        scope: &runtime::constraints::Scope,
    ) -> Result<runtime::constraints::Snapshot, runtime::constraints::Unavailable> {
        use runtime::constraints::{Snapshot, Unavailable};
        if !self.current() {
            return Err(Unavailable);
        }
        // Tool policy is enforced locally. Never derive confirmed
        // instructions from project settings or the conversation.
        Ok(Snapshot {
            scope: scope.clone(),
            now: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| Unavailable)?
                .as_secs(),
            rules: vec![],
        })
    }

    pub(crate) fn current(&self) -> bool {
        if workspace_identity(&self.cwd).ok() != Some(self.workspace) {
            return false;
        }
        config::Profile::load(
            self.home.as_deref(),
            self.agent.as_deref(),
            &self.cwd,
            self.deny,
        )
        .is_ok_and(|profile| {
            (profile.project == config::ProjectTrust::Approved) == self.approved
                // An unrelated package reload may fail. A missing
                // previously configured tool policy still differs.
                && profile.tool_policy == self.inputs
                && workspace_identity(&self.cwd).ok() == Some(self.workspace)
        })
    }
}

impl Settings {
    /// Settings with one scope only: the person's own.
    #[cfg(test)]
    pub(crate) fn plain(settings: Value) -> Self {
        Self(settings.clone(), settings)
    }
    // Load both scopes once, with the same trust decision used by resources.
    // --approve consents to a provider request. It must never override a
    // project denial or grant a cloned folder control over the prompt (S3-1).
    fn load(
        o: &Options<'_>,
        agent: Option<&Path>,
        cwd: &Path,
    ) -> Result<(Self, bool, PolicySource), Exit> {
        let deny = o.trust.filter(|approved| !approved);
        let home = home();
        let workspace = workspace_identity(cwd).map_err(|e| failed("the workspace", e))?;
        let profile = config::Profile::load(home.as_deref(), agent, cwd, deny)
            .map_err(|why| failed("trust.json", why))?;
        for path in &profile.ignored {
            eprintln!(
                "Warning: settings ignored, expected a readable JSON object: {}",
                path.display()
            );
        }
        // The settings carry the policy in force, not what either file
        // says: a project's own value must never loosen the person's.
        let (policy, faults) = tool_policy(&profile.tool_policy);
        for (scope, fault) in faults {
            say_once(format!("Warning: Invalid toolPolicy setting ({scope} settings): {fault}"));
        }
        let mut settings = profile.settings;
        if let Some(all) = settings.as_object_mut() {
            all.insert("toolPolicy".into(), policy);
        }
        Ok((
            Self(settings, profile.personal),
            profile.project == config::ProjectTrust::Approved,
            PolicySource {
                home,
                agent: agent.map(Path::to_owned),
                cwd: cwd.to_owned(),
                deny,
                approved: profile.project == config::ProjectTrust::Approved,
                inputs: profile.tool_policy,
                workspace,
            },
        ))
    }
    /// The tool policy in force: the mode, and the effects a call may have
    /// without anyone being asked. Settings without one (a test's) give the
    /// default.
    pub(crate) fn policy(&self) -> (policy::Mode, Vec<Effect>) {
        let saved = &self.0["toolPolicy"];
        let mode = mode_of(saved["mode"].as_str().unwrap_or_default()).unwrap_or(DEFAULT_MODE);
        let auto = match saved["autoAllowEffects"].as_array() {
            Some(names) => names.iter().filter_map(|n| effect_of(n.as_str()?)).collect(),
            None => vec![Effect::Read],
        };
        (mode, auto)
    }
    /// How often a failed provider call is sent again, and the first wait
    /// (Python: `get_retry_settings`, 3 times from 2000 ms, or never when
    /// `retry.enabled` is false).
    pub(crate) fn retry(&self) -> (usize, u64) {
        config::session_retry(&self.0)
    }
    /// The value saved under `key`; null when it is not set.
    pub(crate) fn get(&self, key: &str) -> &Value {
        &self.0[key]
    }
    /// The value under `key` in the person's own settings file, before any
    /// project's; null when it is not set. For what a project must not be
    /// able to turn on or widen (settings_manager.py:836-855).
    pub(crate) fn personal(&self, key: &str) -> &Value {
        &self.1[key]
    }
    /// Whether pictures are kept from the model: the reference's
    /// `images.blockImages` (settings_manager.py:678-679), by Python's
    /// reading of a value as true or false.
    fn blocks_images(&self) -> bool {
        match &self.0["images"]["blockImages"] {
            Value::Null => false,
            Value::Bool(set) => *set,
            Value::Number(n) => n.as_f64() != Some(0.0),
            Value::String(s) => !s.is_empty(),
            Value::Array(a) => !a.is_empty(),
            Value::Object(o) => !o.is_empty(),
        }
    }
    fn theme(&self) -> Option<&str> {
        self.0["theme"].as_str()
    }
    /// The extra folders or files named under `key`.
    fn paths(&self, key: &str) -> Vec<&str> {
        let list = self.0[key].as_array();
        list.into_iter().flatten().filter_map(Value::as_str).collect()
    }
}

fn live_provider(provider: &str) -> bool {
    matches!(provider, "openai" | "anthropic" | "openai-codex" | "github-copilot" | "amazon-bedrock")
}

/// An empty region leaves ARN and endpoint selection to the Bedrock client.
pub(crate) fn bedrock_region() -> String {
    env("AWS_REGION")
        .filter(|s| !s.is_empty())
        .or_else(|| env("AWS_DEFAULT_REGION"))
        .unwrap_or_default()
}

/// The policy mode when no settings file sets one. The reference's is
/// `audit`, which runs every call unasked (settings_manager.py:791); this
/// program asks first until the owner decides otherwise. The one deliberate
/// difference in this rule.
const DEFAULT_MODE: policy::Mode = policy::Mode::Enforce;
/// The reference's mode names, least strict first (`policy/types.py`).
const MODES: [(&str, policy::Mode); 3] = [
    ("disabled", policy::Mode::Disabled),
    ("audit", policy::Mode::Audit),
    ("enforce", policy::Mode::Enforce),
];
fn mode_of(name: &str) -> Option<policy::Mode> {
    MODES.iter().find(|(known, _)| *known == name).map(|(_, mode)| *mode)
}
const EFFECTS: [Effect; 4] = [Effect::Read, Effect::Write, Effect::Execute, Effect::Network];
fn effect_of(name: &str) -> Option<Effect> {
    EFFECTS.into_iter().find(|effect| effect.name() == name)
}
/// One settings file's `toolPolicy`, read as the reference reads it
/// (settings_manager.py `_tool_policy_scope`): an absent key gives the
/// defaults; a value that is no object gives the default mode and no
/// automatic effect; a bad mode gives the default mode; a bad effect list
/// gives no automatic effect. The last is what is wrong, if anything.
fn policy_scope(
    raw: Option<&Value>,
    default_mode: policy::Mode,
    default_effects: &[Effect],
) -> (policy::Mode, Vec<Effect>, Option<String>) {
    let Some(raw) = raw else {
        return (default_mode, default_effects.to_vec(), None);
    };
    let Some(raw) = raw.as_object() else {
        return (default_mode, vec![], Some("toolPolicy must be an object".into()));
    };
    let mut faults = vec![];
    let mode = match raw.get("mode") {
        None => default_mode,
        Some(mode) => mode.as_str().and_then(mode_of).unwrap_or_else(|| {
            faults.push("mode must be disabled, audit, or enforce");
            default_mode
        }),
    };
    let effects = match raw.get("autoAllowEffects") {
        None => default_effects.to_vec(),
        Some(Value::Array(names)) => {
            let known: Option<Vec<Effect>> = names.iter().map(|n| effect_of(n.as_str()?)).collect();
            known.unwrap_or_else(|| {
                faults.push("autoAllowEffects contains an unknown effect");
                vec![]
            })
        }
        Some(_) => {
            faults.push("autoAllowEffects must be a list");
            vec![]
        }
    };
    let fault = (!faults.is_empty()).then(|| faults.join("; "));
    (mode, effects, fault)
}
/// The policy in force as `{"mode", "autoAllowEffects"}`, and what was wrong
/// in which file. `scopes` are the global settings' value and the trusted
/// project's. A project can only tighten: the stricter mode, and only the
/// effects both allow (settings_manager.py `get_tool_policy_settings`).
fn tool_policy(scopes: &[Option<Value>; 2]) -> (Value, Vec<(&'static str, String)>) {
    let strictness = |mode: policy::Mode| MODES.iter().position(|(_, known)| *known == mode);
    let (mut mode, mut effects, fault) = policy_scope(scopes[0].as_ref(), DEFAULT_MODE, &[Effect::Read]);
    let mut faults: Vec<(&'static str, String)> = fault.into_iter().map(|f| ("global", f)).collect();
    if scopes[1].is_some() {
        let (theirs, allowed, fault) = policy_scope(scopes[1].as_ref(), mode, &effects);
        faults.extend(fault.map(|f| ("project", f)));
        if strictness(theirs) > strictness(mode) {
            mode = theirs;
        }
        effects.retain(|effect| allowed.contains(effect));
    }
    let name = MODES.iter().find(|(_, known)| *known == mode).map(|(name, _)| *name);
    let listed: Vec<&str> = EFFECTS.into_iter().filter(|e| effects.contains(e)).map(Effect::name).collect();
    (json!({"mode": name, "autoAllowEffects": listed}), faults)
}
/// The built-in tools a chat started without `--tools` is offered, in the
/// reference's order (`app.py:381-391` passes no list, so
/// `session_tooling.py` `_default_active_tool_names` applies). Features add
/// their own default ones after these.
/// Built-ins for an app chat. app.py:381–391 and session_tooling.py:64–72
/// place the process tools between bash and edit when available.
const DEFAULT_TOOLS: [&str; 4] = ["read", "bash", "edit", "write"];
/// The tools of the session being put together. Only a chat with a real
/// provider has default tools: the local and test-server providers offer
/// exactly what `--tools` names. `--mcp` and `--research` add their tool to
/// the default ones; a tool nobody has is refused by name later.
fn tools<'a>(o: &Options<'a>, live: bool, features: &Features, confined: bool) -> Vec<&'a str> {
    let mut defaults: Vec<&'a str> = features.defaults();
    defaults.extend(o.additional.iter().copied());
    let allowed = match &o.allowed {
        None if !live => Some(&[][..]),
        allowed => allowed.as_deref(),
    };
    select(allowed, &o.excluded, &defaults, confined)
}
/// Tools that start programs; a confined session is never offered them.
/// The reference withdraws `tmux` always and `bash` and `process` only when
/// it has no confined shell to run them in; this program has none, so all
/// three go.
const STARTS_PROGRAMS: [&str; 3] = ["tmux", "bash", "process"];
/// The tools of a session: the ones `--tools` names (none after
/// `--no-tools`), or else the default four and the features' defaults;
/// then without the excluded ones.
fn select<'a>(
    allowed: Option<&[&'a str]>,
    excluded: &[&str],
    defaults: &[&'a str],
    confined: bool,
) -> Vec<&'a str> {
    let mut names: Vec<&str> = match allowed {
        Some(names) => names.to_vec(),
        None => DEFAULT_TOOLS.to_vec(),
    };
    if allowed.is_none() {
        for name in ["tmux", "process"] {
            if defaults.contains(&name) {
                names.insert(2, name);
            }
        }
        for name in defaults {
            if !names.contains(name) {
                names.push(name);
            }
        }
    }
    names.retain(|n| !excluded.contains(n) && !(confined && STARTS_PROGRAMS.contains(n)));
    names
}
/// Tools a provider chat may be offered, because this executor has them.
const LIVE_TOOLS: [&str; 7] = ["read", "ls", "find", "grep", "write", "edit", "bash"];
/// Python's prompt snippet and guidelines for each offered tool.
fn described(name: &str) -> (&'static str, &'static [&'static str]) {
    match name {
        "read" => (
            "Read file contents",
            &["Use read to examine files instead of cat or sed."],
        ),
        "bash" => ("Execute bash commands (ls, grep, find, etc.)", &[]),
        "edit" => (
            "Make precise file edits with exact text replacement, including multiple disjoint edits in one call",
            &[
                "Use edit for precise changes (edits[].oldText must match exactly)",
                "For small changes to multiple separate locations in one file, use one edit call with multiple entries in edits[] instead of multiple edit calls",
                "Each edits[].oldText is matched against the original file, not after earlier edits are applied. Do not emit overlapping or nested edits. Merge nearby changes into one edit.",
                "Keep edits[].oldText as small as possible while still being unique in the file. Do not pad with large unchanged regions.",
                "When extending a long generated document, add only one section per edit call, using a short unique anchor. Wait for its successful tool result before composing the next section. Do not batch large sections or regenerate the whole document; preserve the content already written.",
            ],
        ),
        "write" => (
            "Create or overwrite files",
            &[
                "Use write only for new files or complete rewrites.",
                "For a long generated document, the first write call must contain only the title, an optional outline, and the first section. Wait for its successful tool result before composing the next section. Never put the complete long document in one write call; extend the same file one section per edit call. Short files and ordinary complete source-code rewrites may still use a single write.",
            ],
        ),
        "grep" => (
            "Search file contents for patterns (respects .gitignore)",
            &[],
        ),
        "find" => ("Find files by glob pattern (respects .gitignore)", &[]),
        "ls" => ("List directory contents", &[]),
        _ => ("", &[]),
    }
}
/// The tool definitions, in the order the person listed them.
fn definitions(names: &[&str], features: &Features) -> Vec<Value> {
    let files = waing_host::files::definitions(names);
    names
        .iter()
        .filter_map(|&n| match n {
            "bash" if names.contains(&"process") => Some(policy::managed_shell_definition()),
            "bash" => Some(policy::shell_definition()),
            n => files
                .iter()
                .find(|d| d["name"] == n)
                .cloned()
                .or_else(|| features.tool(n).map(|(_, tool)| tool.definition.clone())),
        })
        .collect()
}
/// Today's date in local time, as Python's date.today() prints it.
pub(crate) fn today() -> String {
    // SAFETY: time and localtime_r write only to the values given.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&now, &mut tm).is_null() {
            return String::new();
        }
        format!(
            "{:04}-{:02}-{:02}",
            tm.tm_year + 1900,
            tm.tm_mon + 1,
            tm.tm_mday
        )
    }
}

/// The folder of read-only resources shipped with the program: `resources`
/// beside the executable, or `share/waing/resources` beside its `bin`
/// (Python: the `waing/resources` package data).
fn packaged() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?.canonicalize().ok()?;
    let bin = exe.parent()?;
    let places = [
        Some(bin.join("resources")),
        bin.parent().map(|p| p.join("share/waing/resources")),
    ];
    places.into_iter().flatten().find(|p| p.is_dir())
}
/// Python's `_documentation_section` for the shipped README, docs and examples.
fn documentation(root: Option<&Path>) -> String {
    let Some(root) = root else {
        return String::new();
    };
    let (readme, docs, examples) = (root.join("README.md"), root.join("docs"), root.join("examples"));
    let (has_readme, has_docs, has_examples) = (readme.is_file(), docs.is_dir(), examples.is_dir());
    if !(has_readme || has_docs || has_examples) {
        return String::new();
    }
    let mut lines = vec![
        String::new(),
        String::new(),
        "Waing documentation (consult only for Waing itself, its SDK, extensions, themes, skills, or TUI):".into(),
    ];
    if has_readme {
        lines.push(format!("- Main documentation: {}", readme.display()));
    }
    if has_docs {
        lines.push(format!("- Additional docs root: {}", docs.display()));
        let mut files = vec![];
        markdown(&docs, &mut files);
        files.sort();
        lines.extend(
            files
                .iter()
                .map(|f| format!("- Installed documentation file: {}", f.display())),
        );
    }
    if has_examples {
        lines.push(format!("- Examples root: {}", examples.display()));
    }
    let resolve = match (has_docs, has_examples) {
        (true, true) => Some("- Resolve docs/... under the docs root and examples/... under the examples root, not cwd."),
        (true, false) => Some("- Resolve docs/... under the docs root, not cwd."),
        (false, true) => Some("- Resolve examples/... under the examples root, not cwd."),
        (false, false) => None,
    };
    let consult = match (has_docs, has_examples) {
        (true, _) => Some("- For Waing work, read the listed Markdown completely and follow its links; use only listed files and never assume an unlisted topic file exists."),
        (false, true) => Some("- For Waing SDK or extension work, consult the installed examples root."),
        (false, false) => None,
    };
    lines.extend(resolve.into_iter().chain(consult).map(String::from));
    lines.join("\n")
}
/// Every Markdown file under `dir` (Python: `rglob("*.md")`).
fn markdown(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() {
            markdown(&path, out);
        } else if path.extension().is_some_and(|e| e == "md") {
            out.push(path);
        }
    }
}

mod discovery;
mod worker_mcp;
pub(crate) use worker_mcp::Grant as WorkerGrant;
pub(crate) mod registry;
use discovery::skills;
pub(crate) use discovery::Resources;

/// Python's skill-name contract: lower-case letters, digits and single hyphens.
fn skill_name(name: &str) -> bool {
    let plain = |c: char| c.is_ascii_lowercase() || c.is_ascii_digit();
    !name.is_empty()
        && name.len() <= 64
        && name.split('-').all(|part| !part.is_empty() && part.chars().all(plain))
}
/// The text of `SYSTEM.md` or `APPEND_SYSTEM.md`: the trusted project's,
/// else the agent folder's (Python: `_discover_system_prompt_file`).
fn prompt_file(name: &str, agent: Option<&Path>, cwd: &Path, project: bool) -> String {
    let places = [
        project.then(|| cwd.join(".waing").join(name)),
        agent.map(|a| a.join(name)),
    ];
    let found = places.into_iter().flatten().find(|p| p.exists());
    found
        .and_then(|p| std::fs::read_to_string(p).ok())
        .unwrap_or_default()
}
/// Waing's system instructions for a chat in `cwd` with these tools
/// (Python: `_build_system_prompt` and `build_system_prompt`).
fn instructions(
    given: &[&str],
    cwd: &Path,
    agent: Option<&Path>,
    _settings: &Settings,
    project: bool,
    names: &[&str],
    features: &Features,
) -> String {
    let context = agent
        .map(|agent| resources::context_files(cwd, agent))
        .unwrap_or_default();
    let about = |n: &str| match features.tool(n) {
        Some((_, tool)) => (tool.snippet, tool.guidelines),
        None => described(n),
    };
    let snippets: Vec<_> = names.iter().map(|&n| (n, about(n).0)).collect();
    let guidelines: Vec<_> = names.iter().flat_map(|&n| about(n).1).copied().collect();
    let mut append = prompt_file("APPEND_SYSTEM.md", agent, cwd, project);
    for text in features.parts.iter().map(|p| p.instructions()) {
        if !text.is_empty() {
            if !append.is_empty() {
                append.push_str("\n\n");
            }
            append.push_str(&text);
        }
    }
    let shipped = packaged();
    let found = skills(given, shipped.as_deref(), features);
    let listed: Vec<_> = found
        .iter()
        .map(|s| resources::SkillInfo {
            name: &s.name,
            description: &s.description,
            location: s.path.to_str().unwrap_or_default(),
            disable_model_invocation: s.hidden,
        })
        .collect();
    resources::Prompt {
        cwd: cwd.to_str().unwrap_or_default(),
        date: &today(),
        custom: &prompt_file("SYSTEM.md", agent, cwd, project),
        append: &append,
        context: &context,
        skills: &listed,
        tools: Some(names),
        snippets: &snippets,
        guidelines: &guidelines,
        documentation: &documentation(shipped.as_deref()),
    }
    .render()
}

/// Every key the run was given, shared by all that redact with it. A sign-in
/// or sign-out during a chat changes the list in place (`known` reads it).
pub(crate) type Secrets = std::sync::Arc<std::sync::RwLock<Vec<String>>>;
/// The keys as they are now.
pub(crate) fn known(secrets: &Secrets) -> Vec<String> {
    secrets.read().unwrap_or_else(std::sync::PoisonError::into_inner).clone()
}
/// The instructions of a running chat. Each request reads them, so a
/// `/reload` that changes the installed skills changes the next request.
type System = std::sync::Arc<std::sync::RwLock<String>>;
/// What one turn offers when its prompt changes the chat's own list: the
/// names, their definitions and the instructions that name them.
pub(crate) struct Offer {
    owner: std::sync::Arc<()>,
    names: Vec<String>,
    tools: Vec<Value>,
    system: String,
}
/// The offer of the turn in progress. None: the chat's own list.
pub(crate) type Turn = std::sync::Arc<std::sync::RwLock<Option<Offer>>>;
/// Ends a turn's offer when dropped: the chat's own tools are back.
pub(crate) struct Ending<'a> {
    turn: &'a Turn,
    owner: Option<std::sync::Arc<()>>,
    workers: Option<worker_mcp::WorkerTurn>,
}
impl<'a> Ending<'a> {
    fn install(turn: &'a Turn, offer: Option<Offer>, workers: Option<worker_mcp::WorkerTurn>) -> Self {
        let owner = offer.as_ref().map(|o| o.owner.clone());
        *turn.write().unwrap_or_else(std::sync::PoisonError::into_inner) = offer;
        Self { turn, owner, workers }
    }
}
impl Drop for Ending<'_> {
    fn drop(&mut self) {
        drop(self.workers.take());
        let Some(owner) = &self.owner else { return; };
        let mut active = self.turn.write().unwrap_or_else(std::sync::PoisonError::into_inner);
        if active.as_ref().is_some_and(|o| std::sync::Arc::ptr_eq(owner, &o.owner)) {
            *active = None;
        }
    }
}
/// The tools and instructions of the turn in progress, when they differ.
pub(crate) fn turned(turn: &Turn) -> Option<(Vec<Value>, String)> {
    let offer = turn.read().unwrap_or_else(std::sync::PoisonError::into_inner);
    offer.as_ref().map(|o| (o.tools.clone(), o.system.clone()))
}
/// What the instructions are built from besides the tools, features and
/// packages, kept so that they can be built again while the chat runs.
struct Source {
    /// The `--skill` values.
    named: Vec<String>,
    /// The `--prompt-template` values.
    templates: Vec<String>,
    cwd: PathBuf,
    agent: Option<PathBuf>,
    settings: Settings,
    project: bool,
}
impl Source {
    fn system(&self, names: &[&str], features: &Features, packages: Option<&Loaded>) -> String {
        let given = self.given(packages);
        let given: Vec<&str> = given.iter().map(String::as_str).collect();
        let agent = self.agent.as_deref();
        instructions(&given, &self.cwd, agent, &self.settings, self.project, names, features)
    }
}
/// What a person typed, as POSIX shell quoting splits it (Python's
/// `shlex.split`). None when a quote is left open.
fn words(text: &str) -> Option<Vec<String>> {
    let (mut all, mut word) = (vec![], String::new());
    let (mut chars, mut started, mut quote) = (text.chars(), false, None);
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, ' ' | '\t' | '\r' | '\n') => {
                if started {
                    all.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            (None, '\'' | '"') => (quote, started) = (Some(c), true),
            (Some(q), c) if c == q => quote = None,
            (None, '\\') | (Some('"'), '\\') => {
                started = true;
                match chars.next() {
                    // In double quotes only a quote or a backslash is escaped.
                    Some(next) if quote.is_none() || matches!(next, '"' | '\\') => word.push(next),
                    Some(next) => word.extend(['\\', next]),
                    None => return None,
                }
            }
            (_, c) => {
                started = true;
                word.push(c)
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if started {
        all.push(word);
    }
    Some(all)
}
/// The text of a prompt file without its front matter (Python:
/// `parse_frontmatter`).
fn body(raw: &str) -> Option<String> {
    Some(resources::frontmatter(raw)?.body)
}
/// The model a session talks to.
pub(crate) enum Client {
    Local(runtime::LocalModel),
    OpenAi(OpenAi),
    Live(Live),
}
impl Client {
    /// A newly authorized client must keep the chat's cache key.
    pub(crate) fn bind_session(&mut self, id: &str) {
        if let Client::Live(client) = self {
            client.bind_session(id);
        }
    }
    /// Whether this client can be given these tool definitions for a turn.
    fn takes(&self, tools: &[Value]) -> bool {
        match self {
            Client::Live(_) => waing_host::openai::providers::prepare::check_tools(tools).is_ok(),
            _ => true,
        }
    }
    pub(crate) fn model(&self) -> &dyn runtime::Model {
        match self {
            Client::Local(m) => m,
            Client::OpenAi(m) => m,
            Client::Live(m) => m,
        }
    }
}

/// Everything a chat is built from, decided before its file is opened.
pub(crate) struct Plan<'a> {
    pub policy_source: PolicySource,
    /// The tools offered, in the person's order.
    pub names: Vec<&'a str>,
    pub provider: &'a str,
    pub model: &'a str,
    pub client: Client,
    /// The same provider without tools or instructions, for `/compact`.
    pub summarizer: Option<Client>,
    /// The client automatic compaction summarizes with.
    pub(crate) compactor: Option<Client>,
    /// The catalog's name for the provider.
    catalogued: &'a str,
    /// A billed provider chat: effects need a person's answer on the terminal.
    pub live: bool,
    /// The provider key of this run: a file that holds it is read only
    /// with a person's answer.
    pub secret: Option<String>,
    /// Every key this run was given for the provider, used or not. No tool
    /// result carries one on.
    pub secrets: Secrets,
    /// Keys used or entered in this chat. Reading a file that contains
    /// any of them requires explicit approval, even after sign-out.
    pub protected: Secrets,
    /// Retries of a failed provider call, and the first wait in ms.
    pub retry: (usize, u64),
    /// How the full-screen chat is drawn.
    pub display: terminal::Display,
    /// Whether pictures reach the model (`images.blockImages` is not set).
    pub images: bool,
    /// What the features added: their tools and slash commands.
    /// Shared so that the same features can serve the chat when it opens
    /// again after `/compact`.
    pub features: std::sync::Arc<Features>,
    /// Runs a child session with this chat's model.
    pub child: Child,
    /// Where a child's questions go while the chat runs.
    pub panel: Panel,
    /// The tool policy of a provider chat: the mode, and the effects a call
    /// may have without anyone being asked.
    pub policy: (policy::Mode, Vec<Effect>),
    /// The installed packages, when the person has any set up.
    packages: Option<Loaded>,
    /// The instructions the chat's client sends, and what builds them.
    system: System,
    source: Source,
    /// What the packages in use were found to hold when they were last
    /// loaded: a child session's skill locations, and each prompt's text.
    pub bound: std::sync::Arc<std::sync::RwLock<Bound>>,
    /// What the turn in progress offers instead of `names`.
    turn: Turn,
    /// Whether a turn can be given a tool the chat was not started with:
    /// not after `--tools` or `--no-tools`, and never one of `excluded`.
    open: bool,
    excluded: Vec<String>,
}
/// Python keeps a prompt's text from the load that found it
/// (`load_prompt_templates`), so a file changed on disk is not in use until
/// a reload that works.
#[derive(Default)]
pub(crate) struct Bound {
    parent: Vec<String>,
    turn: Turn,
    resources: std::sync::Arc<Resources>,
    skills: Vec<String>,
    /// Validated prompts in resolution order, first name wins.
    prompts: Vec<(String, String)>,
    /// Each skill a typed line can name and its file: the ones the
    /// instructions list.
    typed: Vec<(String, PathBuf)>,
}
fn research_skill_matches(found: &[discovery::Skill], expected: Option<&Path>) -> bool {
    let Some(expected) = expected else { return false };
    found.iter().find(|s| s.name == crate::features::research::SKILL)
        .is_some_and(|s| !s.hidden && s.path == expected)
}

impl Bound {
    fn check_research(&self, names: &[&str]) -> Result<(), String> {
        if names.contains(&"research") && !research_skill_matches(
            &self.resources.skills, crate::features::research_install::installed_skill().as_deref(),
        ) {
            return Err("The approved research skill is missing or shadowed.".into());
        }
        Ok(())
    }

    fn of(source: &Source, features: &Features, packages: Option<&Loaded>, parent: &[&str], turn: &Turn) -> Self {
        let mut prompts: Vec<(String, String)> = vec![];
        for (path, _) in source.files(packages, resources::Kind::Prompts) {
            let Some(name) = path.file_stem().and_then(|s| s.to_str()) else { continue };
            if prompts.iter().any(|(known, _)| known == name) {
                continue;
            }
            if let Ok(text) = std::fs::read_to_string(&path)
                && let Some(content) = body(&text)
            {
                prompts.push((name.to_owned(), content));
            }
        }
        let given = source.given(packages);
        let listed: Vec<&str> = given.iter().map(String::as_str).collect();
        let found = skills(&listed, packaged().as_deref(), features);
        // Python gives no command to a skill kept from the model, to
        // `coordination`, or to any skill when the setting says so
        // (`session_extensions.py`, `_register_skill_commands`).
        let commands = source.settings.get("enableSkillCommands") != &json!(false);
        let typed = found.iter().filter(|s| commands && !s.hidden && s.name != "coordination");
        let (roles, diagnostics, refused_schemas) = source.roles(packages);
        Self {
            typed: typed.map(|s| (s.name.clone(), s.path.clone())).collect(),
            parent: parent.iter().map(|n| (*n).to_owned()).collect(),
            turn: turn.clone(),
            resources: std::sync::Arc::new(Resources { skills: found, roles, diagnostics, refused_schemas }),
            skills: given,
            prompts,
        }
    }
}
impl Plan<'_> {
    pub(crate) fn tool_activity(&self) -> bool {
        self.source.settings.personal("rpc")["toolActivity"] == true
    }

    pub(crate) fn read_progress(&self) -> bool {
        self.source.settings.personal("rpc")["readProgress"] == true
    }

    pub(crate) fn read_abort_window_ms(&self) -> u64 {
        self.source.settings.personal("rpc")["readAbortWindowMs"]
            .as_u64()
            .filter(|ms| *ms <= 2000)
            .unwrap_or(0)
    }

    /// The names and commands the chat takes from features, packages and
    /// the person's own prompt files and skills.
    pub(crate) fn extensions(&self) -> Option<Extensions<'_>> {
        // Always: a prompt file written while the chat runs is a name after
        // `/reload`, whatever the chat started with.
        Some(Extensions { plan: self })
    }
    /// An explicit empty offer suppresses the parent grant. None would
    /// inherit it, including any dynamically selected worker tools.
    pub(crate) fn begin_without_tools(&self) -> Ending<'_> {
        let empty = Offer {
            owner: std::sync::Arc::new(()),
            names: Vec::new(),
            tools: Vec::new(),
            system: self.source.system(&[], &self.features, self.packages.as_ref()),
        };
        Ending::install(&self.turn, Some(empty), None)
    }

    /// A person's turn starts: tell the features, and let them change the
    /// tools of this turn (Python: `session_turns.py:265-277`). The model is
    /// sent the turn's tools and instructions that name them.
    pub(crate) fn begin(&self, prompt: &str) -> Ending<'_> {
        self.features.turn(prompt);
        let own: Vec<String> = self.names.iter().map(|n| (*n).to_owned()).collect();
        let mut wanted = own.clone();
        self.features.offered(prompt, &mut wanted);
        let mut names: Vec<String> = vec![];
        for name in wanted {
            let added = self.open && self.features.tool(&name).is_some() && !self.excluded.contains(&name);
            if (own.contains(&name) || added) && !names.contains(&name) {
                names.push(name);
            }
        }
        let offer = (names != own).then(|| {
            let list: Vec<&str> = names.iter().map(String::as_str).collect();
            Offer {
                owner: std::sync::Arc::new(()),
                tools: definitions(&list, &self.features),
                system: self.source.system(&list, &self.features, self.packages.as_ref()),
                names,
            }
        });
        // Definitions the client would refuse are not offered at all: the
        // model's list and the list calls are checked against stay one.
        let offer = offer.filter(|offer| self.client.takes(&offer.tools));
        let active = offer.as_ref().map_or(&own, |o| &o.names);
        let workers = self.panel.begin_workers(worker_mcp::configured_offer(active, prompt));
        Ending::install(&self.turn, offer, workers)
    }
    /// The tools offered now: the turn's, or the chat's own.
    pub(crate) fn offered(&self) -> Vec<String> {
        let offer = self.turn.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        match offer.as_ref() {
            Some(offer) => offer.names.clone(),
            None => self.names.iter().map(|n| (*n).to_owned()).collect(),
        }
    }
    /// Build the instructions again from what is installed now.
    fn refresh(&self) -> Result<(), String> {
        use std::sync::PoisonError;
        let bound = Bound::of(&self.source, &self.features, self.packages.as_ref(), &self.names, &self.turn);
        bound.check_research(&self.names)?;
        let text = self.source.system(&self.names, &self.features, self.packages.as_ref());
        *self.system.write().unwrap_or_else(PoisonError::into_inner) = text;
        *self.bound.write().unwrap_or_else(PoisonError::into_inner) = bound;
        Ok(())
    }
    /// What the model is sent for a typed line that names an installed
    /// prompt or skill: the prompt's text with the arguments in place, or
    /// the skill's body and what was typed after its name (Python:
    /// `session_turns.py`, `_expand_skill_and_prompt_templates`). None for
    /// any other line, which is sent as typed.
    pub(crate) fn expand(&self, text: &str) -> Option<String> {
        use resources::{Candidate, Scope};
        let rest = text.strip_prefix('/')?;
        let (name, given) = match rest.find(char::is_whitespace) {
            Some(at) => (&rest[..at], rest[at..].trim_start()),
            None => (rest, ""),
        };
        let bound = self.bound.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        // The very same name offered in configure(), read lazily.
        let skill = name.strip_prefix("skill:").and_then(|skill| {
            let (name, path) = bound.typed.iter().find(|(known, _)| known == skill)?;
            Candidate::new(name, Scope::Global, path).invoke(given).ok()
        });
        if skill.is_some() {
            return skill;
        }
        let (_, text) = bound.prompts.iter().find(|(known, _)| known == name)?;
        let given = words(given)?;
        let given: Vec<&str> = given.iter().map(String::as_str).collect();
        Some(resources::substitute(text, &given))
    }
    /// The one owner of automatic compaction for this chat, or none when the
    /// provider cannot summarize. Python always compacts
    /// (`waing/app.py:709-710`, `:758-760`). A chat without a file keeps its
    /// first messages in front of the summary (`compaction_adapter.py:87`).
    pub(crate) fn compaction<'m>(
        &'m self,
        saved: bool,
        live: Option<&'m dyn runtime::Model>,
    ) -> Option<compaction_owner::Owner<'m>> {
        let base = self.compactor.as_ref()?;
        let client = live.unwrap_or_else(|| base.model());
        let owner = compaction_owner::Owner::new(catalog_entry(self.source.agent.as_deref(), self.catalogued, self.model), client);
        let owner = if saved { owner } else { owner.in_memory() };
        Some(owner.with_clock(compaction_owner::Clock {
            date: Some(Box::new(today)),
            ..Default::default()
        }))
    }
}
/// What the catalog says about the chat model, whatever the letter case of
/// its name (as `models::exact`). One it does not know has no window, and
/// the owner then measures it against Python's 32,000 tokens.
pub(crate) fn catalog_entry(agent: Option<&Path>, provider: &str, model: &str) -> models::Model {
    registry::catalog(agent)
        .into_iter()
        .find(|m| m.provider.eq_ignore_ascii_case(provider) && m.id.eq_ignore_ascii_case(model))
        .unwrap_or_else(|| models::Model::new(provider, model))
}

/// Keep the resolved names and endpoint alive for the entire plan.
pub(crate) fn configured_route(o: &Options<'_>) -> Result<Option<std::sync::Arc<registry::Route>>, Exit> {
    registry::Route::select(
        agent_dir().as_deref(),
        flag(o, "--provider"),
        flag(o, "--model").unwrap_or_default(),
    ).map_err(error).map(|r| r.map(std::sync::Arc::new))
}

/// What a billed provider chat needs before anything is sent.
fn consent(
    o: &Options<'_>,
    names: &[&str],
    features: &Features,
    label: &str,
    host: &str,
) -> Result<(), Exit> {
    if o.offline {
        return Err(error(&format!("{label} needs the network. Remove --offline.")));
    }
    if o.trust != Some(true) {
        return Err(error(&format!(
            "This sends your prompt to {host}. Add --approve to allow it."
        )));
    }
    let known = |n: &&str| LIVE_TOOLS.contains(n) || features.tool(n).is_some();
    if let Some(name) = names.iter().find(|n| !known(n) && o.additional.contains(n)) {
        return Err(error(&format!("This program has no {name} tool yet. Remove --{name}.")));
    }
    if let Some(name) = names.iter().find(|n| !known(n)) {
        return Err(error(&format!(
            "{label} chats can use read, ls, find, grep, write, edit and bash. Remove {} from --tools.",
            name.escape_debug()
        )));
    }
    Ok(())
}
/// Never silent: this chat does not go where the person consented.
fn announce(port: u16, host: &str) {
    eprintln!("This chat goes to the test server at 127.0.0.1:{port}, not {host}.");
}

/// Put the session together for a chat in `cwd`.
///
/// `kept` are the features of the same chat as it ran until a `/compact`
/// ended that run: they are used again and not registered anew, because the
/// reference compacts inside one session object and its features keep what
/// they hold (running children, finished results, counters;
/// `agent_session.py:563`, `session_persistence.py:129`).
pub(crate) fn plan<'a>(
    o: &Options<'a>,
    cwd: &Path,
    kept: Option<(std::sync::Arc<Features>, PolicySource)>,
    route: Option<&'a std::sync::Arc<registry::Route>>,
) -> Result<Plan<'a>, Exit> {
    let (provider, model) = match route {
        Some(r) => (r.primary().provider.as_str(), r.primary().id.as_str()),
        None => (flag(o, "--provider").unwrap_or("local"), flag(o, "--model").unwrap_or("echo")),
    };
    let provider = if models::providers::normalize(provider) == "amazon-bedrock" {
        "amazon-bedrock"
    } else {
        provider
    };
    let agent = agent_dir();
    let (settings, project, policy_source) = Settings::load(o, agent.as_deref(), cwd)?;
    if !project && cwd.join(".waing").is_dir() && agent.as_deref() != Some(&cwd.join(".waing/agent")) {
        let own = ["settings.json", "SYSTEM.md", "APPEND_SYSTEM.md", "skills", "prompts"];
        if own.iter().any(|name| cwd.join(".waing").join(name).exists()) {
            eprintln!(
                "Notice: this folder's own settings, prompts and skills (.waing) were not used, because the folder is not trusted."
            );
        }
    }
    let display = terminal::Display::detect(settings.theme(), &env);
    let retry = settings.retry();
    let session = Context {
        options: o,
        cwd,
        agent: agent.as_deref(),
        settings: &settings,
        trusted: project,
        provider,
        model,
        env,
        confined: false,
    };
    let features = match kept.filter(|(_, previous)| previous == &policy_source) {
        Some((features, _)) => features,
        None => {
            let features = Features::gather(&session, crate::features::ALL)?;
            // Registration notices belong to these features. A same-chat
            // rebuild keeps them and has no new registration to report.
            for notice in features.notices() {
                eprintln!("{notice}");
            }
            std::sync::Arc::new(features)
        }
    };
    let live = route.is_some() || live_provider(provider);
    if o.additional.contains(&"research") && features.tool("research").is_none() {
        return Err(error("This program has no research tool yet. Remove --research."));
    }
    let names = tools(o, live, &features, session.confined);
    let packages = packages(o, cwd, agent.as_deref(), project, provider, model);
    let named = o.flags.iter().filter(|f| f.0 == "--skill").filter_map(|f| f.1);
    let templates = o.flags.iter().filter(|f| f.0 == "--prompt-template").filter_map(|f| f.1);
    let source = Source {
        named: named.map(str::to_owned).collect(),
        templates: templates.map(str::to_owned).collect(),
        cwd: cwd.to_path_buf(),
        agent: agent.clone(),
        settings: settings.clone(),
        project,
    };
    let system: System = Default::default();
    let turn: Turn = Default::default();
    let instruct = || {
        let text = source.system(&names, &features, packages.as_ref());
        *system.write().unwrap_or_else(std::sync::PoisonError::into_inner) = text;
        system.clone()
    };
    let chosen = || flag(o, "--model").map(|_| model).ok_or_else(|| error("Choose a model with --model."));
    let (mut summarizer, mut compactor, mut secret) = (None, None, None);
    let secrets = features.secrets.clone();
    let protected = features.protected.clone();
    let mut catalogued = provider;
    let base;
    let login_only = crate::features::credentials::enabled(session.env) && names == ["echo"];
    let client = if (o.offline || login_only) && provider == "local" && model == "echo" && o.allowed.is_some() {
        base = Base::Local;
        Client::Local(runtime::LocalModel)
    } else if let Some(profile) = provider.strip_suffix("-loopback")
        && !o.offline
        && o.trust == Some(true)
    {
        let port = loopback()?.ok_or_else(|| {
            failed("the test server", "WAING_TEST_LOOPBACK_PORT is not a port")
        })?;
        let tools = waing_host::files::definitions(&names);
        let unknown = |e| failed("the test provider profile", format!("{e:?}"));
        let api = OpenAi::profile_loopback(profile, model, port).map_err(unknown)?;
        base = Base::Profile(port);
        let api = api.local_schema(tools).map_err(unknown)?;
        compactor = api.clone().local_schema(vec![]).ok().map(Client::OpenAi);
        catalogued = profile;
        Client::OpenAi(api)
    } else if live {
        let subscriptions = matches!(provider, "anthropic" | "openai-codex" | "github-copilot")
            && crate::features::credentials::enabled(session.env);
        let (label, host, variable) = match provider {
            _ if route.is_some() => {
                let route = route.as_ref().unwrap();
                if std::env::var_os("WAING_OFFLINE").is_some_and(|v| !v.is_empty() && v != "0") {
                    return Err(error("Configured providers need the network. Offline mode is active."));
                }
                ("Configured provider", route.host.as_str(), None)
            }
            "openai" => ("OpenAI", "api.openai.com", Some("OPENAI_API_KEY")),
            "anthropic" => ("Anthropic", "api.anthropic.com", Some("ANTHROPIC_API_KEY")),
            "amazon-bedrock" => {
                if std::env::var_os("WAING_OFFLINE").is_some_and(|v| !v.is_empty() && v != "0") {
                    return Err(error("Amazon Bedrock needs the network. Offline mode is active."));
                }
                ("Amazon Bedrock", "Amazon Bedrock", Some("AWS_BEARER_TOKEN_BEDROCK"))
            }
            "openai-codex" if subscriptions => ("OpenAI Codex", "chatgpt.com", None),
            "github-copilot" if subscriptions => ("GitHub Copilot", "the signed-in GitHub Copilot service", None),
            _ => return Err(error("This provider is unavailable.")),
        };
        consent(o, &names, &features, label, host)?;
        let model = chosen()?;
        let port = loopback()?;
        if route.is_some() && port.is_some() {
            return Err(error("A configured provider cannot use a test transport override."));
        }
        // Load only after consent. Never discover credentials in a project or
        // pass a selected file's key to a configured endpoint or test relay.
        let file_key = match flag(o, "--dotenv") {
            None => None,
            Some(path) if provider == "openai" && route.is_none() && port.is_none() => {
                if o.flags.iter().filter(|f| f.0 == "--dotenv").count() != 1 {
                    return Err(error("Choose only one --dotenv file."));
                }
                Some(dotenv::openai(Path::new(path))?)
            }
            Some(_) => return Err(error("--dotenv requires the built-in OpenAI route.")),
        };
        let identity = Identity {
            route: route.cloned(),
            provider: provider.to_owned(),
            profile: if file_key.is_some() { None } else { home().zip(agent.clone()) },
            file_model: file_key.as_ref().map(|_| model.to_owned()),
            fallback: file_key.or_else(|| variable.and_then(env).filter(|v| !v.trim().is_empty())),
            subscriptions,
            secrets: secrets.clone(),
            protected: protected.clone(),
        };
        if let Some(value) = &identity.fallback {
            crate::features::credentials::model::remember(&secrets, value);
        }
        if provider == "anthropic" && let Some(token) = env("ANTHROPIC_OAUTH_TOKEN") {
            crate::features::credentials::model::remember(&secrets, &token);
        }
        let (api, initial) = Live::prepare(identity, model, port).map_err(|why| error(&why))?;
        if let Some(port) = port {
            announce(port, host);
        }
        summarizer = Some(Client::Live(api.clone()));
        compactor = Some(Client::Live(api.clone()));
        secret = initial;
        base = Base::Live(api.clone());
        let tools = definitions(&names, &features);
        waing_host::openai::providers::prepare::check_tools(&tools)
            .map_err(|_| error("Tool definitions are not valid."))?;
        Client::Live(api.configured(tools, instruct()).with_turn(turn.clone()))
    } else {
        return Err(error("Select --offline --tools echo for local turns."));
    };
    // Too short a value would only mangle ordinary output.
    let secret = secret.filter(|key| key.len() >= 8);
    let bound = Bound::of(&source, &features, packages.as_ref(), &names, &turn);
    bound.check_research(&names).map_err(|why| error(&why))?;
    let bound = std::sync::Arc::new(std::sync::RwLock::new(bound));
    let panel = Panel::default();
    let family = Family {
        features: std::sync::Arc::downgrade(&features),
        policy_source: policy_source.clone(),
        base,
        primary: catalog_entry(agent.as_deref(), catalogued, model),
        thinking: flag(o, "--thinking").unwrap_or("off").to_owned(),
        cwd: cwd.to_path_buf(),
        agent: agent.clone(),
        settings: settings.clone(),
        project,
        given: bound.clone(),
        secret: secret.clone(),
        secrets: secrets.clone(),
        protected: protected.clone(),
        retry,
        panel: panel.clone(),
    };
    Ok(Plan {
        policy_source,
        names,
        provider,
        model,
        client,
        summarizer,
        compactor,
        catalogued,
        live,
        secret,
        secrets,
        protected,
        retry,
        display,
        images: !settings.blocks_images(),
        features,
        child: std::sync::Arc::new(move |role, task, goal, context, tools, stop| {
            family.run(role, task, goal, context, tools, stop)
        }),
        panel,
        policy: settings.policy(),
        packages,
        system,
        source,
        bound,
        turn,
        open: o.allowed.is_none() && live,
        excluded: o.excluded.iter().map(|n| (*n).to_owned()).collect(),
    })
}

#[cfg(test)]
mod tests {
    mod worker_mcp_tests { include!("compose/worker_mcp_tests.rs"); }
    mod research_tests { include!("compose/research_tests.rs"); }
    use super::*;

    #[test]
    fn images_are_kept_from_the_model_only_when_the_setting_says_so() {
        let blocks = |settings: Value| Settings::plain(settings).blocks_images();
        assert!(!blocks(json!({})));
        assert!(!blocks(json!({"theme":"dark"})));
        assert!(!blocks(json!({"images":{"blockImages":false}})));
        assert!(!blocks(json!({"images":{"blockImages":0}})));
        assert!(blocks(json!({"images":{"blockImages":true}})));
        assert!(blocks(json!({"images":{"blockImages":1}})));
        assert!(blocks(json!({"images":{"blockImages":"true"}})));
    }

    #[test]
    fn compaction_uses_the_registered_context_and_output_limit() {
        let agent = tempfile::tempdir().unwrap();
        std::fs::write(agent.path().join("models.json"), include_str!("../tests/model_registry/providers.jsonc")).unwrap();
        let mut plan = bare(Features::default());
        plan.source.agent = Some(agent.path().into());
        plan.catalogued = "cerebras";
        plan.model = "short-window";
        let mut policy = waing_host::context::Policy::new(32000);
        policy.output = 4096;
        assert_eq!(plan.compaction(false, None).unwrap().status().trigger, policy.budget().unwrap().trigger);
    }

    #[test]
    fn the_chat_model_is_found_in_the_catalog_whatever_its_letter_case() {
        let known = models::catalog()
            .into_iter()
            .find(|m| m.context_window > 0 && m.id.chars().any(|c| c.is_ascii_lowercase()))
            .expect("a catalogued model with a window");
        let found = catalog_entry(
            None,
            &known.provider.to_ascii_uppercase(),
            &known.id.to_ascii_uppercase(),
        );
        assert_eq!(found.context_window, known.context_window);
        assert_eq!(catalog_entry(None, "nobody", "nothing").context_window, 0);
    }

    #[test]
    fn retry_settings_follow_the_reference() {
        let retry = |text: &str| Settings::plain(serde_json::from_str(text).unwrap()).retry();
        assert_eq!(retry("{}"), (3, 2000));
        assert_eq!(retry(r#"{"retry":{"maxRetries":7,"baseDelayMs":10}}"#), (7, 10));
        assert_eq!(retry(r#"{"retry":{"maxRetries":0}}"#), (0, 2000));
        assert_eq!(retry(r#"{"retry":{"enabled":false,"maxRetries":7}}"#), (0, 2000));
    }

    #[test]
    fn front_matter_and_skill_names_follow_the_reference() {
        let text = "---\nname: \"pdf-tools\"\ndescription: Work with PDF files\ndisable-model-invocation: true\n---\nbody\n";
        let meta = resources::frontmatter(text).unwrap();
        assert_eq!(meta.name.as_deref(), Some("pdf-tools"));
        assert_eq!(meta.description, "Work with PDF files");
        assert!(meta.hidden);
        assert_eq!(resources::frontmatter("name: x\n").unwrap().name, None);
        assert_eq!(resources::frontmatter("---\nname: x\nno end\n").unwrap().name, None);
        assert!(skill_name("pdf-tools") && skill_name("a1"));
        for bad in ["", "Pdf", "a--b", "-a", "a-", "a_b", &"a".repeat(65)] {
            assert!(!skill_name(bad), "{bad}");
        }
    }

    #[test]
    fn the_documentation_section_is_the_references() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(documentation(Some(root.path())), "");
        assert_eq!(documentation(None), "");
        std::fs::write(root.path().join("README.md"), "x").unwrap();
        std::fs::create_dir_all(root.path().join("docs/deep")).unwrap();
        std::fs::write(root.path().join("docs/b.md"), "x").unwrap();
        std::fs::write(root.path().join("docs/deep/a.md"), "x").unwrap();
        std::fs::write(root.path().join("docs/skip.txt"), "x").unwrap();
        let at = |rest: &str| root.path().join(rest).display().to_string();
        assert_eq!(
            documentation(Some(root.path())),
            format!(
                "\n\nWaing documentation (consult only for Waing itself, its SDK, extensions, themes, skills, or TUI):\n- Main documentation: {}\n- Additional docs root: {}\n- Installed documentation file: {}\n- Installed documentation file: {}\n- Resolve docs/... under the docs root, not cwd.\n- For Waing work, read the listed Markdown completely and follow its links; use only listed files and never assume an unlisted topic file exists.",
                at("README.md"),
                at("docs"),
                at("docs/b.md"),
                at("docs/deep/a.md"),
            )
        );
    }

    #[test]
    fn a_typed_line_is_split_and_a_prompt_file_read_as_the_reference_does() {
        let split = |text: &str| words(text).map(|w| w.join("|"));
        assert_eq!(split("a  b\tc"), Some("a|b|c".into()));
        assert_eq!(split("'a b' \"c d\" e\\ f"), Some("a b|c d|e f".into()));
        assert_eq!(split("\"x\\\"y\" ''"), Some("x\"y|".into()));
        assert_eq!(split(""), Some(String::new()));
        // An open quote is not split; the line is then sent as typed.
        assert_eq!(split("'open"), None);
        assert_eq!(body("---\ndescription: d\n---\n\nSay $1.\n").unwrap(), "Say $1.");
        assert_eq!(body("Say $1.\n").unwrap(), "Say $1.\n");
        assert_eq!(body("---\nnever closed\nSay").unwrap(), "---\nnever closed\nSay");
    }

    /// A session of the local model with these features and no packages.
    pub(super) fn bare(features: Features) -> Plan<'static> {
        Plan {
            policy_source: Default::default(),
            names: vec![],
            provider: "test",
            model: "main",
            client: Client::Local(runtime::LocalModel),
            summarizer: None,
            compactor: Some(Client::Local(runtime::LocalModel)),
            catalogued: "test",
            live: false,
            secret: None,
            secrets: Default::default(),
            protected: Default::default(),
            retry: (0, 0),
            display: terminal::Display::default(),
            images: true,
            features: std::sync::Arc::new(features),
            child: std::sync::Arc::new(|_, _, _, _, _, _| Err(String::new())),
            panel: Default::default(),
            policy: (policy::Mode::Enforce, vec![Effect::Read]),
            packages: None,
            system: Default::default(),
            bound: Default::default(),
            turn: Default::default(),
            open: true,
            excluded: vec![],
            source: Source {
                named: vec![],
                templates: vec![],
                cwd: PathBuf::new(),
                agent: None,
                settings: Settings::plain(json!({})),
                project: false,
            },
        }
    }

    /// A chat without a file is not saved, so its compactions protect the
    /// first messages (independent review of 25.04, R2-C).
    #[test]
    fn a_chat_without_a_file_tells_its_compaction_owner() {
        let plan = bare(Features::default());
        assert!(plan.compaction(true, None).unwrap().status().saved);
        assert!(!plan.compaction(false, None).unwrap().status().saved);
        let none = Plan {
            compactor: None,
            ..plan
        };
        assert!(none.compaction(true, None).is_none());
    }

    /// `launch.rs` runs a session; it decides nothing from the environment.
    #[test]
    fn launch_reads_no_environment_variable() {
        let source = include_str!("launch.rs");
        let code = source.split("#[cfg(test)]").next().unwrap();
        for word in ["env::var", "env!(", "API_KEY", "TOKEN", "getenv"] {
            assert!(!code.contains(word), "launch.rs mentions {word}");
        }
    }

    /// A feature with one of everything, as another lane would write it.
    struct Sample;
    fn sample(session: &Context<'_>) -> Registered {
        match session.settings.get("sample").as_str() {
            Some("broken") => Err("the sample setting is broken".into()),
            Some(_) => Ok(Some(Box::new(Sample))),
            None => Ok(None),
        }
    }
    impl Feature for Sample {
        fn tools(&self) -> Vec<Tool> {
            let tool = |name: &str, effects| Tool {
                definition: json!({"name":name,"description":"d","parameters":{"type":"object"}}),
                snippet: "Look something up",
                guidelines: &["Use lookup sparingly."],
                effects,
            };
            vec![tool("lookup", &[Effect::Network]), tool("read", &[])]
        }
        fn defaults(&self) -> &'static [&'static str] {
            // Only a tool the feature really has can be a default one.
            &["lookup", "absent"]
        }
        fn execute(&self, _: &Chat<'_>, call: &Value, _: &AtomicBool) -> ToolResult {
            ToolResult::Error(format!("ran {}", call["name"]))
        }
        fn prepare(&self, _: &Chat<'_>, call: &mut Value) {
            call["arguments"]["prepared"] = json!(true);
        }
        fn instructions(&self) -> String {
            "Sample instructions.".into()
        }
        fn commands(&self) -> Vec<&'static str> {
            vec!["sample"]
        }
        fn command(&self, name: &str, args: &str) -> String {
            format!("{name} got {args}")
        }
    }

    #[test]
    fn a_feature_adds_its_tools_commands_and_instructions() {
        let dir = tempfile::tempdir().unwrap();
        let o = Options::default();
        let gather = |text: &str| {
            let settings = Settings::plain(serde_json::from_str(text).unwrap());
            let session = Context {
                options: &o,
                cwd: dir.path(),
                agent: None,
                settings: &settings,
                trusted: false,
                provider: "openai",
                model: "m",
                env: |_| None,
                confined: false,
            };
            let all: &[(&str, Register)] = &[("sample", sample), ("again", sample)];
            Features::gather(&session, all)
        };
        // A feature with no part in this session adds nothing.
        let none = gather("{}").ok().unwrap();
        assert!(none.tool("lookup").is_none() && !none.has_commands());
        assert_eq!(none.run("/sample x"), None);
        // One that cannot start names itself and its reason.
        let refused = gather(r#"{"sample":"broken"}"#).err().unwrap();
        assert_eq!(
            refused.stderr,
            "Session unavailable: sample: the sample setting is broken\n"
        );

        let found = gather(r#"{"sample":"on"}"#).ok().unwrap();
        // Its default tool follows the built-in four where there are default
        // tools at all, and `--mcp` adds its own after it.
        assert_eq!(found.defaults(), ["lookup"]);
        assert_eq!(tools(&o, live_provider("openai"), &found, false), ["read", "bash", "edit", "write", "lookup"]);
        assert_eq!(tools(&o, live_provider("anthropic"), &none, false), DEFAULT_TOOLS);
        assert!(tools(&o, live_provider("groq-loopback"), &found, false).is_empty());
        assert!(tools(&o, live_provider("local"), &found, false).is_empty());
        let mut more = Options::default();
        more.additional.push("mcp");
        more.excluded.push("bash");
        assert_eq!(tools(&more, live_provider("openai"), &found, false), ["read", "edit", "write", "lookup", "mcp"]);
        more.allowed = Some(vec!["ls"]);
        assert_eq!(tools(&more, live_provider("groq-loopback"), &found, false), ["ls"]);
        let (feature, tool) = found.tool("lookup").unwrap();
        assert_eq!(tool.effects, [Effect::Network]);
        let call = json!({"name":"lookup"});
        let child: Child = std::sync::Arc::new(|_, _, _, _, _, _| Err(String::new()));
        let given: Secrets = std::sync::Arc::new(std::sync::RwLock::new(vec!["given-key".into()]));
        let protected: Secrets =
            std::sync::Arc::new(std::sync::RwLock::new(vec!["later-key".into(), "given-key".into()]));
        let chat = Chat {
            id: "s",
            file: None,
            cwd: dir.path(),
            secret: None,
            child: &child,
            bound: &Default::default(),
            held: [&given, &protected],
        };
        // Every key the run holds, each once, read when asked.
        assert_eq!(chat.keys(), ["given-key", "later-key"]);
        protected.write().unwrap().push("newest-key".into());
        assert_eq!(chat.keys(), ["given-key", "later-key", "newest-key"]);
        let ran = feature.execute(&chat, &call, &AtomicBool::new(false));
        assert!(matches!(ran, ToolResult::Error(text) if text == "ran \"lookup\""));
        let mut built_in = json!({"name":"read","arguments":{"path":"a"}});
        found.prepare(&chat, &mut built_in);
        assert_eq!(built_in["arguments"], json!({"path":"a","prepared":true}));
        assert!(found.has_commands());
        assert_eq!(found.run("/sample one two"), Some(Err("sample got one two".into())));
        assert_eq!(found.run("/other"), None);
        assert_eq!(found.run("sample"), None);
        let mut ui = waing_host::interactive::Session::new("s");
        let plan = bare(found);
        let found = &plan.features;
        let both = plan.extensions().unwrap();
        // A typed line names no installed prompt here, so it is sent as typed.
        assert_eq!(plan.expand("/sample one"), None);
        both.configure(&mut ui);
        assert_eq!(ui.extensions, ["sample", "sample"]);
        assert_eq!(both.run("/sample x"), Some(Err("sample got x".into())));
        assert!(both.reload().is_ok());

        // The model is offered the tool when it is listed, and told about it.
        let names = ["lookup", "ls"];
        let offered = definitions(&names, found);
        assert_eq!(offered[0]["name"], "lookup");
        assert_eq!(offered[1]["name"], "ls");
        let settings = Settings::plain(json!({}));
        let text = instructions(&[], dir.path(), None, &settings, false, &names, found);
        for part in [
            "- lookup: Look something up\n- ls: List directory contents",
            "- Use lookup sparingly.",
            "\n\nSample instructions.\n\nSample instructions.",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        // A built-in tool keeps its own definition whatever a feature says.
        assert_ne!(definitions(&["read"], found)[0]["description"], "d");
    }

    // A following prompt would overwrite even a stale offer. Check the
    // provider and delegation views before any new turn can start.
    #[test]
    fn ending_the_offer_restores_the_parent_before_another_prompt() {
        let turn = Turn::default();
        let bound = std::sync::RwLock::new(Bound {
            parent: vec!["read".into()],
            turn: turn.clone(),
            ..Default::default()
        });
        let child: Child = std::sync::Arc::new(|_, _, _, _, _, _| unreachable!());
        let keys = Secrets::default();
        let chat = Chat {
            id: "parent", file: None, cwd: Path::new("."), secret: None,
            child: &child, bound: &bound, held: [&keys, &keys],
        };
        let selected = || -> Result<(), ()> {
            let _ending = Ending::install(&turn, Some(Offer {
                owner: std::sync::Arc::new(()),
                names: vec!["read".into(), "spawn_subagent".into()],
                tools: vec![json!({"name":"read"}), json!({"name":"spawn_subagent"})],
                system: "selected".into(),
            }), None);
            assert!(turned(&turn).is_some());
            assert_eq!(chat.delegation().1, ["read", "spawn_subagent"]);
            Err(())
        };
        assert!(selected().is_err());
        assert!(turned(&turn).is_none());
        assert_eq!(chat.delegation().1, ["read"]);
    }

    #[test]
    fn the_tools_of_a_session_follow_the_flags_and_confinement() {
        // No flag: the reference's four, then the features' defaults.
        assert_eq!(select(None, &[], &[], false), DEFAULT_TOOLS);
        assert_eq!(
            select(None, &["edit"], &["task", "read"], false),
            ["read", "bash", "write", "task"]
        );
        // `--tools` is exact; features' defaults are not added to it.
        assert_eq!(select(Some(&["ls", "bash"]), &[], &["task"], false), ["ls", "bash"]);
        assert!(select(Some(&[]), &[], &["task"], false).is_empty());
        // A confined session never starts programs, whatever was asked.
        assert_eq!(select(None, &[], &["process"], true), ["read", "edit", "write"]);
        assert_eq!(select(Some(&["tmux", "bash", "process", "ls"]), &[], &[], true), ["ls"]);
    }
    /// The listed features are each one file and one line.
    #[test]
    fn every_listed_feature_registers() {
        let names: Vec<_> = crate::features::ALL.iter().map(|f| f.0).collect();
        assert!(names.contains(&"echo"), "{names:?}");
        let mut unique = names.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), names.len(), "{names:?}");
    }

    #[test]
    fn grant_owner_of_child_tools_cannot_be_replaced() {
        use waing_host::{OperationId, Sdk, SessionSpec, Turn, TurnRequest};
        let dir = tempfile::tempdir().unwrap();
        let child = Reads {
            mcp: None,
            local: policy::LocalTools::new(
                dir.path(),
                policy::Policy::new(policy::Mode::Enforce, []),
            )
            .unwrap(),
            submission: None,
            names: vec![],
            secrets: Default::default(),
            panel: Default::default(),
            child: "reviewer".into(),
        };
        let sdk = Sdk::local(crate::recovery::config()).unwrap();
        let run = |name| {
            let session = sdk
                .local_session(SessionSpec::Create(crate::recovery::key(name).unwrap()))
                .unwrap();
            session.run(
                &runtime::Driver::new(&runtime::LocalModel, &child),
                TurnRequest {
                    operation: OperationId::new("test").unwrap(),
                    turn: Turn::Prompt {
                        text: "hello".into(),
                        images: vec![],
                    },
                },
            )
        };
        run("first").unwrap();
        assert!(matches!(run("second"), Err(waing_host::Error::Revoked)));
    }

    fn family(cwd: &Path) -> Family {
        Family {
            features: Default::default(),
            policy_source: PolicySource {
                cwd: cwd.to_path_buf(),
                workspace: workspace_identity(cwd).unwrap(),
                ..Default::default()
            },
            base: Base::Local,
            primary: models::Model::new("local", "echo"),
            thinking: "off".into(),
            cwd: cwd.to_path_buf(),
            agent: None,
            settings: Settings::plain(json!({})),
            project: false,
            given: Default::default(),
            secret: Some("synthetic-child-key".into()),
            secrets: std::sync::Arc::new(std::sync::RwLock::new(vec!["synthetic-child-key".into()])),
            protected: Default::default(),
            retry: (0, 0),
            panel: Default::default(),
        }
    }

    #[test]
    fn child_submission_details_stay_in_the_transcript_and_count_utf8_bytes() {
        use waing_host::{
            contracts::{OperationId, Turn, TurnRequest},
            delegation::tools::{Artifacts, Backend, Finished, Job, ResultMode, Role, RolePolicy, Subagents},
            r#loop::{Callbacks, Response, SessionState, run_turn},
            runtime::{Model, Tools},
            validation::ResultSchema,
        };
        use std::sync::{Arc, mpsc};
        struct ChildLoop(Reads);
        impl Callbacks for ChildLoop {
            fn authorize(&self, call: &Value) -> Result<(), String> {
                self.0.authorize(call)
            }
            fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
                self.0.execute(call, abort)
            }
            fn respond(&self, history: &[Message]) -> Response {
                assert!(history.iter().all(|m| !m.fields.contains_key("details")));
                runtime::LocalModel.respond(history, &AtomicBool::new(false), &mut |_| {})
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (send, recv) = mpsc::channel();
        let run: Arc<dyn Backend> = Arc::new(move |job: &Job, _: &(dyn Fn() -> bool + Sync + 'static)| {
            send.send(job.submission.clone().unwrap()).unwrap();
            Ok(Finished::default())
        });
        let _ = Subagents::new(true, vec![]).execute_as(
            &json!({"name":"spawn_subagent","arguments":{"role":"auditor","goal":"audit"}}),
            &run, &AtomicBool::new(false), &|_| Role::Validated(Box::new(RolePolicy {
                active: vec![], tools: None, effects: None, seconds: 30,
                context: String::new(), reviewer: false, artifacts: Artifacts::None,
                result: ResultMode::Tool(ResultSchema::new(&json!({"type":"string"})).unwrap()),
            })),
        );
        let capture = recv.try_recv().unwrap();
        let name = capture.name().to_owned();
        let child = ChildLoop(Reads {
            mcp: None,
            local: policy::LocalTools::new(&root, policy::Policy::new(policy::Mode::Enforce, vec![])).unwrap(),
            names: vec![name.clone()],
            submission: Some(capture),
            secrets: Default::default(),
            panel: Default::default(),
            child: "auditor (subagent-1)".into(),
        });
        let mut state = SessionState::new(&child);
        let envelope = r#"{"summary":"café","output":"水","artifacts":[]}"#;
        let request = |op: &str, text: String| TurnRequest {
            operation: OperationId::new(op).unwrap(),
            turn: Turn::Prompt { text, images: vec![] },
        };
        let out = run_turn(&mut state, request("submit", format!("/tool {name} {envelope}"))).unwrap();
        assert_eq!(out.messages.len(), 3);
        assert_eq!(state.history[2].text(), "Typed result accepted.");
        assert_eq!(state.history[2].fields.get("details"),
            Some(&json!({"taskId":"subagent-1","accepted":true,"bytes":envelope.len()})));
        run_turn(&mut state, request("next", "next".into())).unwrap();
    }

    /// A child session runs with the chat's model and only the reading tools.
    #[test]
    fn a_child_session_reads_and_reports_its_trace() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("note.txt"), "the flower is a tulip").unwrap();
        let family = family(&root);
        let all = ["read".to_owned(), "bash".to_owned(), "write".to_owned()];
        let read = r#"/tool read {"path":"note.txt"}"#;
        let (text, trace) = family.run("reader", "subagent-1".into(), read, "", &all, &|| false).unwrap().expect("local model");
        assert!(text.contains("tulip"), "{text}");
        assert_eq!(trace.len(), 1, "{trace:?}");
        assert_eq!(trace[0]["toolName"], "read");
        assert_eq!(trace[0]["status"], "completed");
        assert!(trace[0]["argsPreview"].as_str().unwrap().contains("note.txt"));
        assert!(trace[0]["resultPreview"].as_str().unwrap().contains("tulip"));

        // Away from a provider chat a tool with an effect is not the
        // child's, whatever was asked for.
        let write = r#"/tool write {"path":"new.txt","content":"x"}"#;
        let (_, trace) = family.run("reader", "subagent-1".into(), write, "", &all, &|| false).unwrap().expect("local model");
        assert_eq!(trace[0]["status"], "error", "{trace:?}");
        assert!(!root.join("new.txt").exists());
        // Nor is a reading tool that was not asked for.
        let (_, trace) = family.run("reader", "subagent-1".into(), read, "", &["ls".to_owned()], &|| false).unwrap().expect("local model");
        assert_eq!(trace[0]["status"], "error", "{trace:?}");
        assert!(!trace[0]["resultPreview"].as_str().unwrap().contains("tulip"));

        // Usable from another thread after the caller returned.
        let child: Child = std::sync::Arc::new(move |role, task, goal, context, tools, stop| {
            family.run(role, task, goal, context, tools, stop)
        });
        let later = std::thread::spawn(move || child("worker", "subagent-1".into(), "hello", "there", &[], &|| false));
        let (text, trace) = later.join().unwrap().unwrap().expect("local model");
        assert!(text.contains("hello") && text.contains("there"), "{text}");
        assert!(trace.is_empty());
    }

    /// The child's own driver follows `images.blockImages` (gate 26.11): the
    /// local model answers with the text it was sent, so the answer shows
    /// whether the picture reached it or the reference's placeholder did
    /// (agent_session_services.py:832-845).
    #[test]
    fn a_child_session_keeps_pictures_from_its_model_when_the_setting_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let png = [137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82];
        std::fs::write(root.join("dot.png"), png).unwrap();
        let look = r#"/tool read {"path":"dot.png"}"#;
        let tools = ["read".to_owned()];
        let answer = |settings: Value| {
            let mut family = family(&root);
            family.settings = Settings::plain(settings);
            family.run("reader", "subagent-1".into(), look, "", &tools, &|| false).unwrap().expect("local model").0
        };
        assert_eq!(answer(json!({})), "Read image file [image/png]");
        assert_eq!(
            answer(json!({"images":{"blockImages":true}})),
            "Read image file [image/png]Image reading is disabled."
        );
    }

    #[test]
    fn a_childs_outcome_is_read_from_its_transcript() {
        let trace = json!({"transcript":[
            {"role":"user","content":"go"},
            {"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"grep","arguments":{"pattern":"x"}},
                {"type":"toolCall","id":"c2","name":"read","arguments":{"path":"a"}}]},
            {"role":"toolResult","tool_call_id":"c1","tool_name":"grep","is_error":true,"content":[{"type":"text","text":"no"}]},
            {"role":"assistant","content":[{"type":"text","text":"done"}],"stop_reason":"stop"},
        ]});
        let (text, calls) = outcome(&trace).unwrap();
        assert_eq!(text, "done");
        assert_eq!(calls[0], json!({"toolCallId":"c1","toolName":"grep","status":"error","argsPreview":"{\"pattern\":\"x\"}","resultPreview":"no"}));
        assert_eq!(calls[1]["status"], "pending");
        let failed = json!({"transcript":[{"role":"assistant","content":[],"stop_reason":"error","error_message":"rate limited"}]});
        assert_eq!(outcome(&failed).unwrap_err(), "rate limited");
        assert!(outcome(&json!({"transcript":[]})).is_err());
    }

    #[test]
    fn a_folder_is_trusted_only_by_the_saved_answer() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let (agent, project) = (root.join("agent"), root.join("work/project"));
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::create_dir_all(project.join(".waing/skills")).unwrap();
        let with = |trust| Options {
            trust,
            ..Options::default()
        };
        let asked = |trust| {
            Settings::load(&with(trust), Some(&agent), &project)
                .is_ok_and(|(_, trusted, _)| trusted)
        };
        // --approve is consent to send a prompt; it trusts nothing.
        assert!(!asked(Some(true)) && !asked(None));
        let saved = json!({root.join("work").to_str().unwrap(): true});
        std::fs::write(agent.join("trust.json"), saved.to_string()).unwrap();
        assert!(asked(None) && asked(Some(true)));
        // --no-approve goes over the saved answer.
        assert!(!asked(Some(false)));
        assert!(!Settings::load(&with(None), None, &project).unwrap().1);
        std::fs::write(agent.join("trust.json"), "not json").unwrap();
        assert!(!asked(None));
    }

    /// The `toolPolicy` setting is read as the reference reads it
    /// (settings_manager.py `get_tool_policy_settings`, `_tool_policy_scope`),
    /// except for the mode used when none is set: this program asks.
    #[test]
    fn the_tool_policy_is_read_as_the_reference_reads_it() {
        let read = |global: Option<Value>, project: Option<Value>| {
            let (policy, faults) = tool_policy(&[global, project]);
            (policy["mode"].as_str().unwrap().to_owned(), policy["autoAllowEffects"].clone(), faults)
        };
        let none: Vec<(&str, String)> = vec![];
        // Nothing set: ask, and reads are free.
        assert_eq!(read(None, None), ("enforce".into(), json!(["read"]), none.clone()));
        // The person's own value is taken whole; effects come in the
        // reference's order.
        let own = json!({"mode":"audit","autoAllowEffects":["execute","read","write"]});
        assert_eq!(
            read(Some(own.clone()), None),
            ("audit".into(), json!(["read", "write", "execute"]), none.clone())
        );
        assert_eq!(read(Some(json!({"mode":"disabled"})), None).0, "disabled");
        // A project can only tighten: the stricter mode, the effects both allow.
        let tighter = json!({"mode":"enforce","autoAllowEffects":["read","network"]});
        assert_eq!(
            read(Some(own.clone()), Some(tighter)),
            ("enforce".into(), json!(["read"]), none.clone())
        );
        let looser = json!({"mode":"disabled","autoAllowEffects":["read","write","execute","network"]});
        assert_eq!(
            read(Some(json!({"mode":"enforce"})), Some(looser.clone())),
            ("enforce".into(), json!(["read"]), none.clone())
        );
        assert_eq!(read(None, Some(looser)), ("enforce".into(), json!(["read"]), none.clone()));
        // A project that says nothing about a part leaves the person's.
        assert_eq!(
            read(Some(own.clone()), Some(json!({}))),
            ("audit".into(), json!(["read", "write", "execute"]), none.clone())
        );
        // What is wrong is said, and never loosens anything.
        let fault = |scope: &'static str, text: &str| vec![(scope, text.to_owned())];
        assert_eq!(
            read(Some(json!("audit")), None),
            ("enforce".into(), json!([]), fault("global", "toolPolicy must be an object"))
        );
        assert_eq!(
            read(Some(json!({"mode":"open","autoAllowEffects":"read"})), None),
            (
                "enforce".into(),
                json!([]),
                fault("global", "mode must be disabled, audit, or enforce; autoAllowEffects must be a list")
            )
        );
        assert_eq!(
            read(Some(own.clone()), Some(json!({"autoAllowEffects":["read","fly"]}))),
            ("audit".into(), json!([]), fault("project", "autoAllowEffects contains an unknown effect"))
        );
        assert_eq!(
            read(Some(own), Some(Value::Null)),
            ("audit".into(), json!([]), fault("project", "toolPolicy must be an object"))
        );
        // Settings without a policy (a test's) ask.
        assert_eq!(Settings::plain(json!({})).policy(), (policy::Mode::Enforce, vec![Effect::Read]));
        let saved = Settings::plain(json!({"toolPolicy":{"mode":"audit","autoAllowEffects":["write"]}}));
        assert_eq!(saved.policy(), (policy::Mode::Audit, vec![Effect::Write]));
    }
    /// A setting can be read as the person's own file has it, before any
    /// project's (M-K1, LSP-K5).
    #[test]
    fn a_setting_can_be_read_before_any_projects() {
        let both = Settings(json!({"a": 2}), json!({"a": 1}));
        assert_eq!((both.get("a"), both.personal("a"), both.personal("b")), (&json!(2), &json!(1), &Value::Null));
        let plain = Settings::plain(json!({"a": 3}));
        assert_eq!((plain.get("a"), plain.personal("a")), (&json!(3), &json!(3)));
    }
    #[test]
    fn reviewer_fallback_stays_on_the_consented_provider() {
        let dir = tempfile::tempdir().unwrap();
        let mut family = family(&dir.path().canonicalize().unwrap());
        family.base = Base::Profile(1);
        family.primary = catalog_entry(family.agent.as_deref(), "openai", "gpt-5.4");
        family.settings = Settings::plain(json!({"modelRoles":{
            "reviewer":"google/gemini-2.5-pro", "worker":"openai/gpt-4.1-mini"
        }}));
        assert_eq!(family.child_model("reviewer").unwrap().0, "gpt-4.1-mini");
        family.settings = Settings::plain(json!({"modelRoles":{"worker":"unregistered/model"}}));
        assert_eq!(family.child_model("reader").unwrap().0, "gpt-5.4");
    }

    #[test]
    fn a_replacement_catalog_cannot_remove_the_active_primary_binding() {
        let dir = tempfile::tempdir().unwrap();
        let mut family = family(&dir.path().canonicalize().unwrap());
        family.agent = Some(family.cwd.clone());
        family.base = Base::Profile(1);
        family.primary = catalog_entry(family.agent.as_deref(), "openai", "gpt-5.4");
        std::fs::write(family.cwd.join("models.json"), json!({"providers":{"openai":{
            "models":[{"id":"gpt-4.1-mini"}]
        }}}).to_string()).unwrap();
        assert_eq!(family.child_model("reader").unwrap().0, "gpt-5.4");
    }

    #[test]
    fn a_reviewer_without_a_text_model_fails_before_any_request() {
        let dir = tempfile::tempdir().unwrap();
        let mut family = family(&dir.path().canonicalize().unwrap());
        family.agent = Some(family.cwd.clone());
        family.settings = Settings::plain(json!({"modelRoles":{
            "worker":"openai/gpt-4.1-mini", "reviewer":"missing/model"
        }}));
        std::fs::write(family.cwd.join("models.json"), json!({"providers":{"openai":{
            "modelOverrides":{"gpt-5.4":{"input":["image"]},"gpt-4.1-mini":{"input":["image"]}}
        }}}).to_string()).unwrap();
        let socket = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = socket.local_addr().unwrap().port();
        drop(socket);
        family.base = Base::Profile(port);
        family.primary = catalog_entry(family.agent.as_deref(), "openai", "gpt-5.4");
        let result = family.run("reviewer", "subagent-1".into(), "Review", "", &[], &|| false);
        assert!(result.unwrap().is_none());
    }

    #[test]
    fn a_profile_child_emits_only_requested_reads_in_skill_order() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut family = family(&dir.path().canonicalize().unwrap());
        family.base = Base::Profile(port);
        family.primary = catalog_entry(family.agent.as_deref(), "openai", "gpt-5.4");
        let requested = ["grep", "write", "read", "grep", "bash", "unknown"].map(String::from);
        let allowed = child_tools(false, &requested);
        assert_eq!(allowed, ["grep", "read"]);
        let expected: Vec<_> = allowed.iter().map(|name| {
            waing_host::files::definitions(&[name]).pop().unwrap()
        }).collect();
        assert_eq!(definitions(&allowed, &Features::default()), expected);

        let (send, request) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(&mut socket);
            let mut length = None;
            for line in reader.by_ref().lines() {
                let line = line.unwrap();
                if line.is_empty() {
                    break;
                }
                if let Some(n) = line.to_lowercase().strip_prefix("content-length:") {
                    length = Some(n.trim().parse::<usize>().unwrap());
                }
            }
            let mut body = vec![0; length.unwrap()];
            reader.read_exact(&mut body).unwrap();
            // One request suffices. Stop the turn without issuing a tool call.
            socket.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            send.send(serde_json::from_slice::<Value>(&body).unwrap()).unwrap();
        });
        let _ = family.run("reader", "subagent-1".into(), "Check the note", "", &requested, &|| false);
        let body = request.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert_eq!(tools.iter().map(|t| t["name"].as_str().unwrap()).collect::<Vec<_>>(), allowed);
        for (tool, source) in tools.iter().zip(expected) {
            assert_eq!(tool["description"], source["description"]);
            assert_eq!(tool["parameters"], source["parameters"]);
        }
    }

    /// A child's tools keep the order they were handed in.
    #[test]
    fn a_childs_tools_keep_the_handed_order() {
        let handed = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        for live in [false, true] {
            assert!(child_tools(live, &[]).is_empty());
            assert!(child_tools(live, &handed(&["tmux", "process", "unknown"])).is_empty());
        }
        let skill = handed(&["grep", "read", "write", "grep", "tmux"]);
        assert_eq!(child_tools(true, &skill), ["grep", "read", "write"]);
        // A chat that cannot ask gives its child only the tools that read.
        assert_eq!(child_tools(false, &skill), ["grep", "read"]);
        let all = handed(&["read", "grep", "find", "ls", "bash", "process", "edit", "write", "tmux"]);
        assert_eq!(child_tools(true, &all), ["read", "grep", "find", "ls", "bash", "edit", "write"]);
        assert_eq!(child_tools(false, &all), ["read", "grep", "find", "ls"]);
    }
}
