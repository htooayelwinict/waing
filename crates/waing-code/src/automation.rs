//! Public automation transports for a single injected engine session.
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod console;
mod ending;
#[cfg(unix)]
mod stdio;
#[cfg(unix)]
pub use stdio::run_rpc_stdio;
#[cfg(test)]
mod ordering;
mod count;
mod replay;
mod validation;
use count::MessageCount;
use crate::contracts::values::{clean_text as safe_text, public, safe_field};
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
pub use console::{run_terminal, run_terminal_with};
use serde::Serialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};

#[derive(Debug, PartialEq)]
pub enum Turn {
    Prompt {
        text: String,
        images: Vec<String>,
        rpc: bool,
    },
    Continue,
}

#[derive(Clone)]
pub struct SessionState {
    pub session_id: String,
    pub cwd: String,
    pub provider: String,
    pub model: String,
    pub thinking: String,
    pub count: usize,
}

pub type Reply<T> = Result<T, SessionError>;
#[derive(Debug)]
pub struct SessionError;

/// Cumulative attempts and current occupancy for this host instance only.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolActivity {
    pub dispatch_attempts: usize,
    pub active_executions: usize,
    pub unspent_local_calls: usize,
}

/// Hooks supplied by the session owner. Absence of a hook grants no authority.
/// A successful setting change must reflect the executor's effective settings.
pub trait Controls: Sync {
    fn tool_activity(&self) -> Reply<Option<ToolActivity>> {
        Ok(None)
    }
    fn bind(&self, _mode: &str, _has_ui: bool) {}
    fn dispose(&self) {}
    fn trust_panel(&self) -> Reply<crate::interactive::Panel> { Err(SessionError) }
    fn save_trust(&self,_panel:&crate::interactive::Panel,_index:usize) -> Reply<()> { Err(SessionError) }
    fn select_theme(&self,_name:&str) -> Reply<()> { Err(SessionError) }
    fn configure(&self, _ui: &mut crate::interactive::Session) {}
    fn set_model(&self, _provider: &str, _id: &str) -> Reply<bool> {
        Ok(false)
    }
    fn set_thinking(&self, _level: &str) -> Reply<String> {
        Err(SessionError)
    }
    fn compact(&self, _focus: Option<&str>, _deep: bool) -> Reply<Value> {
        Err(SessionError)
    }
    /// RPC shutdown latches this flag for the rest of the run. Owners
    /// doing long work should pass it through to their operation.
    fn compact_cancellable(
        &self,
        focus: Option<&str>,
        deep: bool,
        cancel: &AtomicBool,
    ) -> Reply<Value> {
        if cancel.load(SeqCst) {
            return Err(SessionError);
        }
        self.compact(focus, deep)
    }
    fn action(&self, _action: crate::interactive::Action) -> Reply<String> {
        Err(SessionError)
    }
    /// The choices on the Bots Settings page.
    fn bot_settings(&self) -> Reply<Vec<crate::interactive::Setting>> {
        Err(SessionError)
    }
    /// Stop the owner's action that is running, such as a compaction. The
    /// person pressed Escape or Ctrl-C, or the terminal closed.
    fn interrupt(&self) {}
    /// The owner reopens the chat after this run, for instance in another
    /// saved session. The interactive run ends at once.
    fn reopening(&self) -> bool {
        false
    }
}

/// Private terminal input. Secret entry never passes through the chat editor.
pub trait AuthUi {
    fn choose(&mut self, title: &str, choices: &[&str]) -> io::Result<Option<usize>>;
    fn secret(&mut self, prompt: &str) -> io::Result<Option<String>>;
    /// Display transient sign-in instructions outside the conversation.
    /// Return false when cancelled or the terminal has closed.
    fn waiting(&mut self, instructions: &str) -> io::Result<bool>;
}

/// The session's installed packages. The owner loads them. A chat takes its
/// names from them, runs their commands and reloads them.
pub trait Packages: Sync {
    /// Only the terminal invokes this. Return a public status, never input.
    fn auth(&self, _name: &str, _ui: &mut dyn AuthUi) -> io::Result<Option<String>> {
        Ok(None)
    }
    /// Put the command, skill and prompt names into the view, in place of
    /// the ones it had.
    fn configure(&self, ui: &mut crate::interactive::Session);
    /// Load the installed set again and say what happened. On `Err` the old
    /// set is still in use.
    fn reload(&self) -> Result<String, String>;
    /// Run a package's command. None when no loaded package has it, and for
    /// the chat's own command names, which come first. `Err` is what to tell
    /// the person.
    fn run(&self, text: &str) -> Option<Result<(), String>>;
}

/// Bind noninteractive extensions for the lifetime of a transport.
/// Deliver session events through the turn callback until the turn returns.
/// Check the supplied operation token before effects, including during startup.
/// RPC may call state concurrently with a turn.
pub trait Session: Sync {
    /// Opt in only when the executor can suppress definitions and dispatch
    /// for the entire RPC turn, including retries.
    fn supports_tool_free_prompt(&self) -> bool {
        false
    }
    fn controls(&self) -> Option<&dyn Controls> {
        None
    }
    fn bots(&self) -> Reply<Vec<String>> {
        Err(SessionError)
    }
    /// Tool approvals for a terminal to answer. None means that no tool asks.
    fn approvals(&self) -> Option<&crate::interactive::Approvals> {
        None
    }
    /// None means that the session has no packages, and `/reload` is its owner's.
    fn extensions(&self) -> Option<&dyn Packages> {
        None
    }
    fn bind(&self, mode: &str, has_ui: bool);
    fn dispose(&self);
    fn state(&self) -> Reply<SessionState>;
    fn history(&self) -> Vec<Value>;
    fn turn(
        &self,
        request: Turn,
        cancel: &Cancellation,
        event: &mut dyn FnMut(Value),
    ) -> Reply<Vec<Value>>;
    /// The terminal may pass an operation-owned inbox to this session.
    fn supports_terminal_inbox(&self) -> bool {
        false
    }
    /// The terminal uses this entry point only after checking capability.
    fn turn_with_inbox(
        &self,
        _request: Turn,
        _cancel: &Cancellation,
        _event: &mut dyn FnMut(Value),
        _inbox: Option<&crate::runtime::Inbox>,
    ) -> Reply<Vec<Value>> {
        Err(SessionError)
    }
    /// Resolve and apply a model, returning false for an unknown model.
    fn set_model(&self, provider: &str, id: &str) -> Reply<bool>;
    /// Return the effective level after updating the session.
    fn set_thinking(&self, level: &str) -> Reply<String>;
    fn compact(&self, focus: Option<&str>, deep: bool) -> Reply<Value>;
    /// RPC shutdown latches this flag for the rest of the run. Owners
    /// doing long work should pass it through to their operation.
    fn compact_cancellable(
        &self,
        focus: Option<&str>,
        deep: bool,
        cancel: &AtomicBool,
    ) -> Reply<Value> {
        if cancel.load(SeqCst) {
            return Err(SessionError);
        }
        self.compact(focus, deep)
    }
}

// IDs are protocol data. Reject unsafe values before dispatch and never rewrite keys.
fn safe_id(id: &Value) -> bool {
    let mut joined = String::new();
    fn check(id: &Value, joined: &mut String) -> bool {
        match id {
            Value::Array(items) => items.iter().all(|v| check(v, joined)),
            Value::Object(fields) => fields
                .iter()
                .all(|(k, v)| safe_field(k, v) && check(v, joined)),
            Value::String(s) => {
                joined.push_str(s);
                safe_text(s) == *s
            }
            _ => true,
        }
    }
    // The typed projection excludes discriminators and other metadata. Keep
    // the flat rendering check too, and never convert the original ID's keys.
    check(id, &mut joined) && safe_text(&joined) == joined && public(id.clone()) == *id
}

/// The field names the reference leaves out of machine output, compared in
/// lower case with everything but letters and digits taken out
/// (`automation.py:17-29`, `:184-186`).
const LEFT_OUT: [&str; 11] = [
    "apikey",
    "authorization",
    "credentials",
    "headers",
    "password",
    "providerheaders",
    "rawheaders",
    "refreshtoken",
    "secret",
    "token",
    "accesstoken",
];
fn left_out(name: &str) -> bool {
    let plain = |c: &char| c.is_ascii_lowercase() || c.is_ascii_digit();
    let name: String = name.to_lowercase().chars().filter(plain).collect();
    LEFT_OUT.contains(&name.as_str())
}
/// The wire spelling of a key.
fn machine_key(k: &str) -> String {
    let mut chars = k.chars().peekable();
    let mut key = String::new();
    while let Some(c) = chars.next() {
        if c == '_' && chars.peek().is_some_and(char::is_ascii_alphanumeric) {
            key.push(chars.next().unwrap().to_ascii_uppercase())
        } else {
            key.push(c)
        }
    }
    key
}

/// A value for JSON and RPC output, as the reference serializes it
/// (`automation.py:130-154`): wire key spelling, and the fields it names left
/// out wherever they are. No value is changed: what was said leaves as it
/// was said (WP-R1), and a credential in text was masked where it entered.
pub fn machine(v: Value) -> Value {
    wire_keys(v)
}

// Python projects the JSON message or RPC session event, then projects its
// frame. Keep the correlation ID outside the payload projection.
fn frame_payload(v: Value) -> Value {
    wire_keys(machine(v))
}

fn wire_keys(v: Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.into_iter().map(wire_keys).collect()),
        Value::Object(o) => {
            let mut out = serde_json::Map::new();
            for (name, value) in o {
                if left_out(&name) {
                    continue;
                }
                // As in Python, a later spelling replaces the value in the first key's position.
                out.insert(machine_key(&name), wire_keys(value));
            }
            Value::Object(out)
        }
        other => other,
    }
}

struct Binding<'a, S: Session>(&'a S);
impl<S: Session> Drop for Binding<'_, S> {
    fn drop(&mut self) {
        self.0.dispose()
    }
}

fn bind<'a, S: Session>(app: &'a S, mode: &str) -> Binding<'a, S> {
    app.bind(mode, false);
    Binding(app)
}

fn write_line(out: &mut impl Write, value: impl Serialize) -> io::Result<()> {
    serde_json::to_writer(&mut *out, &value)?;
    out.write_all(b"\n")?;
    out.flush()
}

fn last(messages: Vec<Value>) -> Option<Value> {
    messages
        .into_iter()
        .rev()
        .find(|m| m["role"] == "assistant")
        .map(machine)
}

/// An abort that loses the race with a finished answer changes nothing.
/// Otherwise it interrupted a tool step or an empty reply.
fn stop_reason<'a>(assistant: Option<&'a Value>, text: &str, cancelled: bool) -> &'a str {
    let reason = assistant.and_then(|m| m["stopReason"].as_str());
    let interrupted = match reason {
        None | Some("toolUse") => true,
        Some("stop") => text.is_empty(),
        _ => false,
    };
    if interrupted && cancelled {
        "aborted"
    } else {
        reason.unwrap_or("stop")
    }
}

fn text_of(m: &Value) -> String {
    m["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect()
}

/// One prompt that a signal cancels. Returns its answer and the signal.
fn prompt(
    binding: Binding<'_, impl Session>,
    text: &str,
    images: &[String],
    event: &mut dyn FnMut(Value),
) -> (io::Result<Option<Value>>, Option<i32>) {
    let app = binding.0;
    let cancel = Cancellation::default();
    let (messages, signal) = ending::guard(&|_| cancel.cancel(), || {
        app.turn(
            Turn::Prompt {
                text: text.into(),
                images: images.to_vec(),
                rpc: false,
            },
            &cancel,
            event,
        )
    });
    let Ok(messages) = messages else {
        // A signal that ended the turn decides the exit, even when it failed.
        let result = match signal {
            Some(_) => Ok(None),
            None => Err(io::Error::other("Turn failed")),
        };
        return (result, signal);
    };
    drop(binding);
    // A signal before the turn began leaves no answer. An older one is not it.
    let answer = match (last(messages), signal) {
        (None, None) => last(app.history()),
        (answer, _) => answer,
    };
    (Ok(answer), signal)
}

/// A run that a signal ended exits with 128 plus its number.
fn exit_code(code: i32, signal: Option<i32>) -> i32 {
    signal.map_or(code, |n| 128 + n)
}

pub fn run_print(
    app: &impl Session,
    text: &str,
    images: &[String],
    mut out: impl Write,
) -> io::Result<i32> {
    let binding = bind(app, "print");
    let (result, signal) = prompt(binding, text, images, &mut |_| {});
    let Some(m) = result? else {
        return Ok(exit_code(0, signal));
    };
    writeln!(out, "{}", text_of(&m))?;
    out.flush()?;
    Ok(exit_code(i32::from(m["stopReason"] == "error"), signal))
}

// Fixed wire fields retain the reference declaration order.
#[derive(Serialize)]
struct Model {
    provider: String,
    id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionInfo {
    session_id: Option<String>,
    cwd: String,
    model: Model,
}

impl SessionState {
    fn info(self) -> SessionInfo {
        SessionInfo {
            session_id: (!self.session_id.is_empty()).then(|| safe_text(&self.session_id)),
            cwd: safe_text(&self.cwd),
            model: Model {
                provider: safe_text(&self.provider),
                id: safe_text(&self.model),
            },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Header {
    r#type: &'static str,
    schema_version: u8,
    #[serde(flatten)]
    session: SessionInfo,
}

#[derive(Serialize)]
struct Boundary<'a> {
    r#type: &'a Value,
    message: Value,
}

#[derive(Serialize)]
#[serde(untagged, rename_all_fields = "camelCase")]
enum Control {
    State {
        busy: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        tool_activity: Option<ToolActivity>,
        #[serde(flatten)]
        session: SessionInfo,
        thinking_level: String,
        message_count: usize,
    },
    Model(Model),
    Abort {
        aborted: bool,
    },
    Thinking {
        level: String,
    },
    Compact {
        compaction: Value,
    },
    Close {
        closed: bool,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JsonResult<'a> {
    r#type: &'static str,
    stop_reason: &'a str,
    text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<&'a Value>,
}

pub fn run_json(
    app: &impl Session,
    text: &str,
    images: &[String],
    mut out: impl Write,
) -> io::Result<i32> {
    let binding = bind(app, "json");
    let s = app
        .state()
        .map_err(|_| io::Error::other("Request failed"))?;
    write_line(
        &mut out,
        Header {
            r#type: "session",
            schema_version: 1,
            session: s.info(),
        },
    )?;
    let mut written = Ok(());
    let (result, signal) = prompt(binding, text, images, &mut |e| {
        if written.is_ok()
            && matches!(e["type"].as_str(), Some("message_start" | "message_end"))
            && e["message"]["role"] == "assistant"
        {
            written = write_line(
                &mut out,
                Boundary {
                    r#type: &e["type"],
                    message: frame_payload(e["message"].clone()),
                },
            );
        }
    });
    let result = result?;
    written?;
    let text = result.as_ref().map(text_of).unwrap_or_default();
    // A signal reports what it interrupted, as an RPC abort does.
    let reason = match (&result, signal) {
        (None, None) => "error",
        (m, signal) => stop_reason(m.as_ref(), &text, signal.is_some()),
    }
    .to_owned();
    // `prompt` already projected the assistant message through `last`.
    let message = result.map(wire_keys);
    write_line(
        &mut out,
        JsonResult {
            r#type: "result",
            stop_reason: &reason,
            text,
            message: message.as_ref(),
        },
    )?;
    Ok(exit_code(i32::from(reason == "error"), signal))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TurnResult<'a> {
    stop_reason: &'a str,
    text: String,
}

#[derive(Serialize)]
struct Fault {
    code: &'static str,
    message: String,
}

impl Fault {
    fn new(code: &'static str, msg: impl Into<String>) -> Self {
        Self {
            code,
            message: safe_text(&msg.into()),
        }
    }
    fn invalid(msg: impl Into<String>) -> Self {
        Self::new("invalid_params", msg)
    }
}

impl From<SessionError> for Fault {
    fn from(_: SessionError) -> Self {
        Self::new("internal_error", "Request failed")
    }
}

enum Action {
    Start(Turn, Arc<Cancellation>),
    Result(Control),
    Close,
}

/// A single turn owns this latch from reservation through terminal publication.
/// Adapters can observe or wait for cancellation, but cannot reset it.
#[derive(Default)]
pub struct Cancellation {
    without_tools: bool,
    cancelled: Mutex<bool>,
    wake: Condvar,
    running: Mutex<Option<(sdk::Handle, sdk::OperationId)>>,
}
impl Cancellation {
    /// Immutable policy of this operation. Ordinary turns retain their tools.
    pub fn without_tools(&self) -> bool {
        self.without_tools
    }
    pub fn cancelled(&self) -> bool {
        *self.cancelled.lock().unwrap()
    }
    pub fn wait(&self, timeout: std::time::Duration) -> bool {
        let (guard, _) = self
            .wake
            .wait_timeout_while(self.cancelled.lock().unwrap(), timeout, |v| !*v)
            .unwrap();
        *guard
    }
    fn cancel(&self) {
        *self.cancelled.lock().unwrap() = true;
        self.wake.notify_all();
        self.interrupt();
    }
    fn interrupt(&self) {
        if let Some((handle, id)) = self.running.lock().unwrap().clone() {
            let _ = handle.cancel(id);
        }
    }
    fn started(&self, handle: &sdk::Handle, id: &sdk::OperationId) {
        *self.running.lock().unwrap() = Some((handle.clone(), id.clone()));
        if self.cancelled() {
            self.interrupt();
        }
    }
}
type Active = Option<Arc<Cancellation>>;

/// The run's turn, and whether a signal is ending the run.
#[derive(Default)]
struct Run {
    active: Mutex<Active>,
    ending: AtomicBool,
}
impl Run {
    /// Refuse new turns from now on. Returns the running turn, if any.
    fn end(&self) -> std::sync::MutexGuard<'_, Active> {
        let owner = self.active.lock().unwrap();
        self.ending.store(true, SeqCst);
        owner
    }
}

fn dispatch(app: &impl Session, req: &Value, run: &Run) -> Result<Action, Fault> {
    let active = &run.active;
    if !req.is_object() {
        return Err(Fault::new("invalid_request", "Request must be an object"));
    }
    let (Some(_), Some(method)) = (req.get("id"), req["method"].as_str()) else {
        return Err(Fault::new(
            "invalid_request",
            "Request requires id and method",
        ));
    };
    let empty = json!({});
    let p = req.get("params").unwrap_or(&empty);
    if !p.is_object() {
        return Err(Fault::invalid("params must be an object"));
    }
    let mut owner = active.lock().unwrap();
    // A null correlation ID still reserves the session.
    let busy = owner.is_some();
    match method {
        "get_state" | "abort" => {}
        "prompt" | "prompt_without_tools" | "continue" | "close" | "compact" | "set_model" | "set_thinking" => {
            if busy {
                return Err(Fault::new(
                    "busy_session",
                    "Another request owns the active turn",
                ));
            }
        }
        _ => {
            return Err(Fault::new(
                "unknown_method",
                format!("Unknown method: {method}"),
            ));
        }
    }
    if matches!(method, "continue" | "close" | "get_state") && p != &empty {
        return Err(Fault::invalid(format!("{method} does not accept params")));
    }
    if matches!(method, "prompt" | "prompt_without_tools" | "continue") {
        // A separate method is intentional. Older servers ignore extra
        // prompt parameters, but reject unknown methods before admission.
        let without_tools = method == "prompt_without_tools";
        if without_tools && !app.supports_tool_free_prompt() {
            return Err(Fault::new("unknown_method", "Tool-free prompts unavailable"));
        }
        // A signal is ending the run. No turn starts after it.
        if run.ending.load(SeqCst) {
            return Err(Fault::new("internal_error", "Request failed"));
        }
        let turn = if method == "continue" {
            Turn::Continue
        } else {
            let text = p["text"]
                .as_str()
                .ok_or_else(|| Fault::invalid("prompt requires string params.text"))?;
            let images = match p.get("images") {
                None => vec![],
                Some(v) => serde_json::from_value(v.clone()).map_err(|_| {
                    Fault::invalid("prompt params.images must be an array of paths")
                })?,
            };
            Turn::Prompt {
                text: text.into(),
                images,
                rpc: true,
            }
        };
        let token = Arc::new(Cancellation { without_tools, ..Default::default() });
        *owner = Some(token.clone());
        return Ok(Action::Start(turn, token));
    }
    if method == "abort"
        && let Some(token) = owner.as_ref()
    {
        token.cancel();
    }
    drop(owner);
    let result = match method {
        "close" => return Ok(Action::Close),
        "abort" => Control::Abort { aborted: busy },
        "get_state" => {
            let s = app.state()?;
            Control::State {
                busy,
                tool_activity: match app.controls() {
                    Some(owner) if !busy => owner.tool_activity()?,
                    _ => None,
                },
                thinking_level: safe_text(&s.thinking),
                message_count: s.count,
                session: s.info(),
            }
        }
        "set_model" => {
            let (Some(provider), Some(model)) = (
                p["provider"].as_str(),
                p.get("id").unwrap_or(&p["model"]).as_str(),
            ) else {
                return Err(Fault::invalid("set_model requires string provider and id"));
            };
            if !app.set_model(provider, model)? {
                return Err(Fault::invalid(format!("Unknown model: {provider}/{model}")));
            }
            Control::Model(Model {
                provider: safe_text(provider),
                id: safe_text(model),
            })
        }
        "set_thinking" => {
            let level = p["level"]
                .as_str()
                .ok_or_else(|| Fault::invalid("set_thinking requires string level"))?;
            Control::Thinking {
                level: safe_text(&app.set_thinking(level)?),
            }
        }
        "compact" => {
            let focus = match &p["focus"] {
                Value::Null => None,
                Value::String(s) => Some(s.as_str()),
                _ => return Err(Fault::invalid("compact focus must be a string")),
            };
            let deep = match p.get("deep") {
                None => false,
                Some(Value::Bool(b)) => *b,
                _ => return Err(Fault::invalid("compact deep must be a boolean")),
            };
            if run.ending.load(SeqCst) {
                return Err(SessionError.into());
            }
            Control::Compact {
                compaction: machine(app.compact_cancellable(focus, deep, &run.ending)?),
            }
        }
        _ => unreachable!(),
    };
    Ok(Action::Result(result))
}

#[derive(Serialize)]
#[serde(rename_all = "lowercase")]
enum Payload<'a> {
    Error(Fault),
    Result(Control),
    Event(Value),
    #[serde(rename = "result")]
    Turn(TurnResult<'a>),
}

#[derive(Serialize)]
struct Frame<'a, T> {
    id: &'a Value,
    #[serde(flatten)]
    payload: T,
}

// Serialize complete frames under one lock and retain the first writer error
// until all scoped workers have finished.
struct Output<W>(Mutex<(W, io::Result<()>)>);
impl<W: Write> Output<W> {
    fn send(&self, id: &Value, payload: Payload<'_>) {
        Self::write(&mut self.0.lock().unwrap(), id, payload)
    }
    fn write(lock: &mut (W, io::Result<()>), id: &Value, payload: Payload<'_>) {
        if lock.1.is_ok() {
            lock.1 = write_line(&mut lock.0, Frame { id, payload })
        }
    }
}

fn worker(
    app: &impl Session,
    turn: Turn,
    token: Arc<Cancellation>,
    id: Value,
    active: &Mutex<Active>,
    out: &Output<impl Write>,
) {
    // A turn that panics still gives up the session, so a signal can end the run.
    struct Release<'a>(&'a Mutex<Active>);
    impl Drop for Release<'_> {
        fn drop(&mut self) {
            if let Ok(mut owner) = self.0.lock() {
                owner.take();
            }
        }
    }
    let release = Release(active);
    // Each event leaves when it happens, as it is (WP-R1): nothing is held
    // back to be masked.
    let messages = app.turn(turn, &token, &mut |event| {
        if !id.is_null() && event.is_object() {
            out.send(&id, Payload::Event(frame_payload(event)));
        }
    });
    // Reserve wire order before retiring the owner. New turns can start while
    // this reply flushes, but their output cannot overtake it.
    let mut wire = out.0.lock().unwrap();
    // Consume the guard now so it cannot clear a successor during flush.
    drop(release);
    match messages {
        Err(_) => Output::write(
            &mut wire,
            &id,
            Payload::Error(Fault::new("internal_error", "Turn failed")),
        ),
        Ok(messages) => {
            let assistant = last(messages);
            let text = assistant.as_ref().map(text_of).unwrap_or_default();
            let reason = stop_reason(assistant.as_ref(), &text, token.cancelled());
            Output::write(
                &mut wire,
                &id,
                Payload::Turn(TurnResult {
                    stop_reason: reason,
                    text,
                }),
            )
        }
    }
}

pub fn run_rpc(app: &impl Session, input: impl BufRead, out: impl Write + Send) -> io::Result<i32> {
    serve(app, input, out, &Run::default())
}

fn serve(app: &impl Session, input: impl BufRead, out: impl Write + Send, run: &Run) -> io::Result<i32> {
    let _binding = bind(app, "rpc");
    let output = Output(Mutex::new((out, Ok(()))));
    let stop = |_: i32| {
        if let Some(token) = run.end().as_ref() {
            token.cancel();
        }
    };
    let (read, signal) = ending::guard(&stop, || {
        std::thread::scope(|scope| read_requests(app, input, run, &output, scope))
    });
    // The scope has joined any cancelled turn. Return to the owner for
    // journal cleanup even if the client left a full pipe at shutdown.
    if signal.is_none() {
        read?;
        output.0.into_inner().unwrap().1?;
    }
    Ok(exit_code(0, signal))
}

fn read_requests<'scope, 'env, S: Session, W: Write + Send>(
    app: &'env S,
    mut input: impl BufRead,
    run: &'env Run,
    out: &'env Output<W>,
    scope: &'scope std::thread::Scope<'scope, 'env>,
) -> io::Result<()> {
    let active = &run.active;
    let mut raw = Vec::new();
    while !run.ending.load(SeqCst) {
        // Preserve partial bytes, including a split UTF-8 character, when
        // stdin has no more data yet. Never dispatch half a request.
        match input.read_until(b'\n', &mut raw) {
            Ok(0) if raw.is_empty() => break,
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(10));
                continue;
            }
            Err(e) => return Err(e),
        }
        if run.ending.load(SeqCst) {
            break;
        }
        let bytes = std::mem::take(&mut raw);
        let line = std::str::from_utf8(&bytes)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?
            .trim();
        if line.is_empty() {
            continue;
        }
        let Ok(req) = serde_json::from_str::<Value>(line) else {
            out.send(
                &Value::Null,
                Payload::Error(Fault::new("parse_error", "Invalid JSON frame")),
            );
            continue;
        };
        let id = &req["id"];
        if !validation::lossless(line, &req) || !safe_id(id) {
            out.send(
                &Value::Null,
                Payload::Error(Fault::new("invalid_request", "Unsafe correlation ID")),
            );
            continue;
        }
        match dispatch(app, &req, run) {
            Err(f) => out.send(id, Payload::Error(f)),
            Ok(Action::Close) => {
                out.send(id, Payload::Result(Control::Close { closed: true }));
                break;
            }
            Ok(Action::Result(v)) => {
                let rebuild = matches!(v, Control::Compact { .. } | Control::Model(_));
                out.send(id, Payload::Result(v));
                // Reopen after a history cut or a client change on the same input.
                // Leave even buffered requests for the new history.
                if rebuild && app.controls().is_some_and(|c| c.reopening()) {
                    break;
                }
            }
            Ok(Action::Start(turn, token)) => {
                let id = id.clone();
                std::thread::Builder::new()
                    .name("waing-rpc-turn".into())
                    .spawn_scoped(scope, move || worker(app, turn, token, id, active, out))?;
            }
        }
    }
    Ok(())
}

use crate::{cli, contracts as sdk, interactive};
use std::io::Read;

/// What a turn's executor tells of the loop while it runs.
pub type Observer<'o> = &'o (dyn Fn(&crate::r#loop::LoopEvent) + Sync);
type Execute<'a> = dyn Fn(
        sdk::TurnRequest,
        &mut dyn FnMut(&sdk::Receipt),
        Observer<'_>,
        Option<&crate::runtime::Inbox>,
        bool,
    ) -> Result<sdk::Receipt, sdk::Error>
    + Sync
    + 'a;

/// The turn's event callback, lent to the loop's observer. The observer must
/// be shareable between threads, the callback is not. Only the thread that
/// made this value ever reaches the callback; any other thread gets nothing.
struct Confined<'e, 'f> {
    owner: std::thread::ThreadId,
    out: std::cell::RefCell<(&'e mut (dyn FnMut(Value) + 'f), replay::Live)>,
}
// SAFETY: `out` is touched only in `with`, and only on the thread `owner`,
// which is the thread that built the value and holds its borrows.
unsafe impl Sync for Confined<'_, '_> {}
impl<'e, 'f> Confined<'e, 'f> {
    fn new(event: &'e mut (dyn FnMut(Value) + 'f)) -> Self {
        Self {
            owner: std::thread::current().id(),
            out: std::cell::RefCell::new((event, replay::Live::default())),
        }
    }
    fn with<T>(
        &self,
        act: impl FnOnce(&mut dyn FnMut(Value), &mut replay::Live) -> T,
    ) -> Option<T> {
        if std::thread::current().id() != self.owner {
            return None;
        }
        let mut out = self.out.try_borrow_mut().ok()?;
        let (event, live) = &mut *out;
        Some(act(&mut **event, live))
    }
}

/// Session adapter for a caller-owned, already authorized engine. The executor
/// is the only component allowed to admit a turn or dispatch tools.
pub struct NativeSession<'a> {
    state: Mutex<SessionState>,
    controls: Option<&'a dyn Controls>,
    handle: &'a sdk::Handle,
    execute: Box<Execute<'a>>,
    tool_free_prompts: bool,
    notifies: bool,
    /// The executor reports the loop's events while the turn runs.
    live: bool,
    terminal_inbox: bool,
    retries: Option<replay::Retries>,
    history: Mutex<Vec<Value>>,
    bots: Option<Box<dyn Fn() -> Reply<Vec<String>> + Sync + 'a>>,
    approvals: Option<&'a crate::interactive::Approvals>,
    extensions: Option<&'a dyn Packages>,
}

impl<'a> NativeSession<'a> {
    pub fn new(
        state: SessionState,
        handle: &'a sdk::Handle,
        execute: impl Fn(sdk::TurnRequest) -> Result<sdk::Receipt, sdk::Error> + Sync + 'a,
    ) -> Self {
        let mut app = Self::notifying(state, handle, move |request, _| execute(request));
        app.notifies = false;
        app
    }

    /// Pass the callback through to runtime::execute_notifying or Driver::run_notifying.
    /// It attaches cancellation before provider or tool execution can begin.
    pub fn notifying(
        state: SessionState,
        handle: &'a sdk::Handle,
        execute: impl Fn(
            sdk::TurnRequest,
            &mut dyn FnMut(&sdk::Receipt),
        ) -> Result<sdk::Receipt, sdk::Error>
        + Sync
        + 'a,
    ) -> Self {
        let mut app = Self::observed(state, handle, move |request, started, _| {
            execute(request, started)
        });
        app.live = false;
        app
    }

    /// As `notifying`, for an executor that also passes the observer on to
    /// `Driver::run_observed`. The session then sends each event when it
    /// happens, and no longer rebuilds the events from the settled record.
    pub fn observed(
        state: SessionState,
        handle: &'a sdk::Handle,
        execute: impl Fn(
            sdk::TurnRequest,
            &mut dyn FnMut(&sdk::Receipt),
            Observer<'_>,
        ) -> Result<sdk::Receipt, sdk::Error>
        + Sync
        + 'a,
    ) -> Self {
        let mut app =
            Self::observed_with_inbox(state, handle, move |request, started, observe, _| {
                execute(request, started, observe)
            });
        app.terminal_inbox = false;
        app
    }

    /// Opt in to terminal steering. Set Driver::inbox to the supplied value.
    /// Ordinary Session::turn calls, including RPC, supply None.
    pub fn observed_with_inbox(
        state: SessionState,
        handle: &'a sdk::Handle,
        execute: impl Fn(
            sdk::TurnRequest,
            &mut dyn FnMut(&sdk::Receipt),
            Observer<'_>,
            Option<&crate::runtime::Inbox>,
        ) -> Result<sdk::Receipt, sdk::Error>
        + Sync
        + 'a,
    ) -> Self {
        let mut app = Self::observed_with_tool_policy(state, handle, move |req, started, observe, inbox, _| {
            execute(req, started, observe, inbox)
        });
        app.tool_free_prompts = false;
        app
    }

    /// The final argument requires a tool-free turn when true. The executor
    /// must deny all tools locally as well as omit provider definitions.
    pub fn observed_with_tool_policy(
        state: SessionState,
        handle: &'a sdk::Handle,
        execute: impl Fn(
            sdk::TurnRequest,
            &mut dyn FnMut(&sdk::Receipt),
            Observer<'_>,
            Option<&crate::runtime::Inbox>,
            bool,
        ) -> Result<sdk::Receipt, sdk::Error>
        + Sync
        + 'a,
    ) -> Self {
        Self {
            state: Mutex::new(state),
            controls: None,
            handle,
            execute: Box::new(execute),
            tool_free_prompts: true,
            notifies: true,
            live: true,
            terminal_inbox: true,
            retries: None,
            history: Mutex::default(),
            bots: None,
            approvals: None,
            extensions: None,
        }
    }

    /// Let a chat use the installed packages, such as `Service::session` loads.
    pub fn with_extensions(mut self, packages: &'a dyn Packages) -> Self {
        self.extensions = Some(packages);
        self
    }

    /// Let a terminal answer the executor's tool approvals.
    pub fn with_approvals(mut self, approvals: &'a crate::interactive::Approvals) -> Self {
        self.approvals = Some(approvals);
        self
    }

    pub fn with_controls(mut self, controls: &'a dyn Controls) -> Self {
        self.controls = Some(controls);
        self
    }

    pub fn with_bots(mut self, list: impl Fn() -> Reply<Vec<String>> + Sync + 'a) -> Self {
        self.bots = Some(Box::new(list));
        self
    }

    /// Describe the executor's retry policy in retry events. The executor alone
    /// enforces it, so pass the values given to runtime::Driver.
    pub fn with_retries(mut self, limit: usize, delay_ms: u64) -> Self {
        self.retries = Some(replay::Retries { limit, delay_ms });
        self
    }

    /// The executor restores its own private context. This is the display copy.
    pub fn with_history(mut self, history: Vec<sdk::Message>) -> Self {
        self.state.get_mut().unwrap().count = history.len();
        self.history = Mutex::new(history.into_iter().map(|m| json!(m)).collect());
        self
    }

    fn submit(
        &self,
        request: sdk::TurnRequest,
        cancel: &Cancellation,
        started: &mut dyn FnMut(&sdk::Receipt),
        observer: Observer<'_>,
        inbox: Option<&crate::runtime::Inbox>,
    ) -> Reply<sdk::Receipt> {
        if self.notifies {
            return (self.execute)(request, started, observer, inbox, cancel.without_tools()).map_err(|_| SessionError);
        }
        // An abort can arrive before admission. Wait until this exact operation
        // exists, or the executor has returned. Never cancel a successor.
        let operation = request.operation.clone();
        std::thread::scope(|scope| {
            let (done, wait) = std::sync::mpsc::channel::<()>();
            scope.spawn(move || {
                while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                    wait.recv_timeout(std::time::Duration::from_millis(5))
                {
                    if cancel.cancelled()
                        && !matches!(
                            self.handle.cancel(operation.clone()),
                            Err(sdk::Error::UnknownOperation)
                        )
                    {
                        break;
                    }
                }
            });
            let result = (self.execute)(request, started, observer, inbox, cancel.without_tools());
            drop(done);
            result.map_err(|_| SessionError)
        })
    }
}

impl Session for NativeSession<'_> {
    fn supports_tool_free_prompt(&self) -> bool {
        self.tool_free_prompts
    }
    fn controls(&self) -> Option<&dyn Controls> {
        self.controls
    }
    fn bind(&self, mode: &str, ui: bool) {
        if let Some(owner) = self.controls {
            owner.bind(mode, ui);
        }
    }
    fn dispose(&self) {
        if let Some(owner) = self.controls {
            owner.dispose();
        }
    }
    fn history(&self) -> Vec<Value> {
        self.history.lock().unwrap().clone()
    }
    fn state(&self) -> Reply<SessionState> {
        Ok(self.state.lock().map_err(|_| SessionError)?.clone())
    }
    fn bots(&self) -> Reply<Vec<String>> {
        self.bots.as_ref().ok_or(SessionError)?()
    }
    fn approvals(&self) -> Option<&crate::interactive::Approvals> {
        self.approvals
    }
    fn extensions(&self) -> Option<&dyn Packages> {
        self.extensions
    }
    fn turn(
        &self,
        request: Turn,
        cancel: &Cancellation,
        event: &mut dyn FnMut(Value),
    ) -> Reply<Vec<Value>> {
        self.turn_with_inbox(request, cancel, event, None)
    }
    fn supports_terminal_inbox(&self) -> bool {
        self.terminal_inbox
    }
    fn turn_with_inbox(
        &self,
        request: Turn,
        cancel: &Cancellation,
        event: &mut dyn FnMut(Value),
        inbox: Option<&crate::runtime::Inbox>,
    ) -> Reply<Vec<Value>> {
        if cancel.cancelled() {
            return Ok(vec![]);
        }
        let turn = match request {
            Turn::Prompt { text, images, .. } => sdk::Turn::Prompt { text, images },
            Turn::Continue => sdk::Turn::Continuation,
        };
        let mut bytes = [0u8; 16];
        std::fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|_| SessionError)?;
        let operation = sdk::OperationId::new(&format!("cli-{:032x}", u128::from_le_bytes(bytes)))
            .map_err(|_| SessionError)?;
        let mut announced = false;
        let mut count = MessageCount::new(&self.state)?;
        let mut publish = |frame| count.publish(frame, event);
        let out = Confined::new(&mut publish);
        let receipt = self.submit(
            sdk::TurnRequest {
                operation: operation.clone(),
                turn,
            },
            cancel,
            &mut |receipt| {
                if !announced && receipt.operation == operation {
                    cancel.started(self.handle, &operation);
                    announced = true;
                    out.with(|event, live| {
                        live.announced = true;
                        event(json!({"type":"agent_start"}))
                    });
                }
            },
            // Each event leaves when the loop reports it.
            &|e| {
                out.with(|event, live| {
                    if let Some(c) = &e.compaction {
                        MessageCount::compacted(&self.state, c.context, c.first_kept);
                    }
                    live.emit(e, event);
                });
            },
            inbox,
        );
        let (event, live) = out.out.into_inner();
        let receipt = receipt?;
        if receipt.operation != operation {
            return Err(SessionError);
        }
        let sdk::OperationState::Terminal { result, .. } = self
            .handle
            .lookup(operation.clone())
            .map_err(|_| SessionError)?
        else {
            return Err(SessionError);
        };
        let mut trace: Value = serde_json::from_str(&result).map_err(|_| SessionError)?;
        let Value::Array(mut messages) = trace["transcript"].take() else {
            return Err(SessionError);
        };
        replay::blocks(&mut messages);
        replay::result_fields(&mut messages);
        let retry_cancelled = if self.live {
            event(json!({"type":"agent_settled"}));
            live.retry_cancelled
        } else {
            replay::replay(&trace, &messages, self.retries, announced, event,
                &mut |context, first| MessageCount::compacted(&self.state, context, first))?
        };
        self.history
            .lock()
            .map_err(|_| SessionError)?
            .extend(messages.iter().cloned());
        count.commit(messages.len());
        // The abort ended this turn, not the failure that was being retried.
        if retry_cancelled
            && let Some(m) = messages.last_mut()
            && m["stop_reason"] == "error"
        {
            m["stop_reason"] = json!("aborted");
            m["error_message"] = json!("Retry cancelled");
        }
        Ok(messages)
    }
    fn set_model(&self, provider: &str, id: &str) -> Reply<bool> {
        let Some(owner) = self.controls else {
            let state = self.state()?;
            return Ok(provider == state.provider && id == state.model);
        };
        if !owner.set_model(provider, id)? {
            return Ok(false);
        }
        let mut state = self.state.lock().map_err(|_| SessionError)?;
        state.provider = provider.into();
        state.model = id.into();
        Ok(true)
    }
    fn set_thinking(&self, level: &str) -> Reply<String> {
        let Some(owner) = self.controls else {
            return (level == self.state()?.thinking)
                .then(|| level.to_owned())
                .ok_or(SessionError);
        };
        let effective = owner.set_thinking(level)?;
        self.state.lock().map_err(|_| SessionError)?.thinking = effective.clone();
        Ok(effective)
    }
    fn compact(&self, focus: Option<&str>, deep: bool) -> Reply<Value> {
        self.controls.ok_or(SessionError)?.compact(focus, deep)
    }
    fn compact_cancellable(
        &self,
        focus: Option<&str>,
        deep: bool,
        cancel: &AtomicBool,
    ) -> Reply<Value> {
        self.controls
            .ok_or(SessionError)?
            .compact_cancellable(focus, deep, cancel)
    }
}

/// Route a parsed launch over caller-supplied streams without re-opening stdin.
pub fn run_mode(
    app: &impl Session,
    mode: cli::Mode,
    text: &str,
    options: &cli::Options<'_>,
    input: impl BufRead,
    out: impl Write + Send,
) -> io::Result<i32> {
    let images: Vec<String> = options
        .flags
        .iter()
        .filter_map(|(key, value)| match (*key, value) {
            ("--image", Some(path)) => Some((*path).to_owned()),
            _ => None,
        })
        .collect();
    match mode {
        cli::Mode::Print => run_print(app, text, &images, out),
        cli::Mode::Json => run_json(app, text, &images, out),
        cli::Mode::Rpc => run_rpc(app, input, out),
        cli::Mode::Plain | cli::Mode::Interactive => {
            run_lines(app, mode == cli::Mode::Plain, input, out)
        }
    }
}

/// Text for a terminal: control characters other than line ends and tabs
/// are left out. Nothing else is changed.
fn terminal_text(value: &str) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

/// What a person sees once a turn ends: its text, then why it stopped early.
fn outcome(result: Reply<Vec<Value>>, cancelled: bool) -> String {
    let answer = match result {
        Ok(messages) => last(messages),
        Err(_) if cancelled => None,
        Err(_) => return "Turn failed".into(),
    };
    let text = answer.as_ref().map(text_of).unwrap_or_default();
    let detail = answer
        .as_ref()
        .and_then(|m| m["errorMessage"].as_str())
        .filter(|s| !s.is_empty());
    let note = match stop_reason(answer.as_ref(), &text, cancelled) {
        "error" => format!("Error: {}", detail.unwrap_or("Unknown error")),
        "aborted" => detail.unwrap_or("Operation aborted").into(),
        "length" => "Response was truncated before completion.".into(),
        _ => String::new(),
    };
    let mut lines = vec![text, note];
    lines.retain(|line| !line.trim().is_empty());
    lines.join("\n")
}

/// Open the session's interactive view with its model and control catalogs.
fn view(app: &impl Session) -> io::Result<interactive::Session> {
    let state = app
        .state()
        .map_err(|_| io::Error::other("Session unavailable"))?;
    let mut ui = interactive::Session::new(&state.session_id);
    ui.model = format!("{}/{}", state.provider, state.model);
    ui.models.push(ui.model.clone());
    if let Some(owner) = app.controls() {
        ui.switchable = true;
        owner.configure(&mut ui);
    }
    name_packages(app, &mut ui);
    Ok(ui)
}

/// The names a chat accepts follow the packages in use: at its start, and
/// again after each line or command, which may have reloaded them.
fn name_packages(app: &impl Session, ui: &mut interactive::Session) {
    if let Some(packages) = app.extensions() {
        packages.configure(ui);
        if !ui.supported.iter().any(|known| known == "reload") {
            ui.supported.push("reload".into());
        }
    }
}

/// Apply an intent that needs no turn. Returns the model it selected, or what
/// to tell the person.
fn perform(app: &impl Session, action: interactive::Action) -> Result<String, String> {
    use interactive::Action;
    if let (Action::Local(text), Some(packages)) = (&action, app.extensions()) {
        if text == "/reload" {
            return Err(packages.reload().unwrap_or_else(|failed| failed));
        }
        if let Some(ran) = packages.run(text) {
            return Err(ran.err().unwrap_or_default());
        }
    }
    Err(match action {
        Action::Notice(message) => message,
        Action::Model(id) => {
            let known = id
                .split_once('/')
                .is_some_and(|(p, m)| matches!(app.set_model(p, m), Ok(true)));
            if known {
                return Ok(id);
            }
            "Model unavailable".into()
        }
        action => app
            .controls()
            .ok_or(SessionError)
            .and_then(|owner| owner.action(action))
            .unwrap_or_else(|_| UNAVAILABLE.into()),
    })
}

const UNAVAILABLE: &str = "Command unavailable in this session";

fn run_lines(
    app: &impl Session,
    plain: bool,
    mut input: impl BufRead,
    mut out: impl Write,
) -> io::Result<i32> {
    app.bind(if plain { "plain" } else { "interactive" }, !plain);
    let _binding = Binding(app);
    let mut ui = view(app)?;
    loop {
        if plain {
            write!(out, "waing> ")?;
        }
        out.flush()?;
        let line = if plain {
            (&mut input).lines().next().transpose()?
        } else {
            ui.read_command(&mut input, &mut out)?
        };
        let Some(line) = line else {
            return Ok(0);
        };
        let text = line.trim();
        if text.is_empty() {
            continue;
        }
        // A pipe has no private entry mode. Stop here so a following line
        // meant for the key prompt can never become a chat turn.
        if let Some(command @ ("/login" | "/logout")) = text.split_whitespace().next()
            && ui.extensions.iter().any(|name| name == &command[1..])
        {
            writeln!(out, "Authentication requires an interactive terminal.")?;
            return Ok(1);
        }
        let action = if plain {
            if matches!(text, "exit" | "quit" | "/exit" | "/quit") {
                return Ok(0);
            }
            interactive::Action::Prompt(text.into())
        } else {
            if text == "/bots" {
                match app.bots() {
                    Ok(names) => ui.bots = names,
                    Err(_) => {
                        writeln!(out, "Bots unavailable")?;
                        continue;
                    }
                }
                ui.bot_settings = settings(app);
            }
            let mut error = None;
            let action = ui.run(text, |panel| {
                let choice = (|| -> io::Result<Option<usize>> {
                    writeln!(out, "{}", terminal_text(&panel.title))?;
                    if !panel.body.is_empty() {
                        writeln!(out, "{}", terminal_text(&panel.body))?;
                    }
                    for (i, item) in panel.items.iter().enumerate() {
                        writeln!(out, "{}. {}", i + 1, terminal_text(item))?;
                    }
                    out.flush()?;
                    Ok((&mut input)
                        .lines()
                        .next()
                        .transpose()?
                        .and_then(|s| s.trim().parse::<usize>().ok())
                        .and_then(|n| n.checked_sub(1)))
                })();
                choice.unwrap_or_else(|e| {
                    error = Some(e);
                    None
                })
            });
            if let Some(e) = error {
                return Err(e);
            }
            action
        };
        use interactive::Action;
        match action {
            Action::Exit => return Ok(0),
            Action::None => {}
            Action::Prompt(text) => {
                let result = app.turn(
                    Turn::Prompt {
                        text,
                        images: vec![],
                        rpc: false,
                    },
                    &Cancellation::default(),
                    &mut |_| {},
                );
                let shown = match result {
                    Err(_) if plain => return Err(io::Error::other("Turn failed")),
                    Ok(messages) if plain => {
                        last(messages).map_or(String::new(), |answer| text_of(&answer))
                    }
                    result => outcome(result, false),
                };
                if !shown.is_empty() {
                    writeln!(out, "{}", terminal_text(&shown))?;
                }
            }
            action => match perform(app, action) {
                Ok(model) => ui.model = model,
                Err(message) if message.is_empty() => {}
                Err(message) => writeln!(out, "{}", terminal_text(&message))?,
            },
        }
        name_packages(app, &mut ui);
        if app.controls().is_some_and(|c| c.reopening()) {
            return Ok(0);
        }
    }
}

/// The Bots Settings page, or one line that says it cannot be shown.
fn settings(app: &impl Session) -> Vec<interactive::Setting> {
    app.controls()
        .ok_or(SessionError)
        .and_then(|c| c.bot_settings())
        .unwrap_or_else(|_| {
            vec![interactive::Setting {
                label: "Settings: unavailable in this session".into(),
                request: None,
                confirm: None,
            }]
        })
}

#[cfg(test)]
mod rpc_compact {
    use super::*;

    struct Owner<'a>(&'a Run);
    impl Controls for Owner<'_> {
        fn compact_cancellable(
            &self,
            focus: Option<&str>,
            deep: bool,
            cancel: &AtomicBool,
        ) -> Reply<Value> {
            assert_eq!(focus, Some("focus"));
            assert!(deep);
            assert!(!cancel.load(SeqCst));
            // Simulate the signal watcher while the owner is still running.
            assert!(self.0.active.try_lock().is_ok());
            drop(self.0.end());
            assert!(cancel.load(SeqCst));
            Ok(json!("stopped"))
        }
    }

    #[test]
    fn model_rebuild_leaves_the_next_request_for_the_new_client() {
        struct Switching;
        impl Controls for Switching {
            fn set_model(&self, provider: &str, id: &str) -> Reply<bool> {
                Ok(provider == "fixture" && id == "second")
            }
            fn reopening(&self) -> bool { true }
        }
            let engine = sdk::Owner::open(sdk::Config {
                version: (1, 0),
                principal: "test".into(),
                policy_revision: 1,
                required: vec![],
            })
            .unwrap();
            let (handle, _) = engine
                .session_with_epoch(sdk::SessionSpec::Create(sdk::SessionKey {
                    id: sdk::SessionId::new("rpc").unwrap(),
                    generation: 1,
                }))
                .unwrap();
        let app = NativeSession::new(
            SessionState {
                session_id: "rpc".into(), cwd: "/fixture".into(), provider: "fixture".into(),
                model: "first".into(), thinking: "off".into(), count: 0,
            }, &handle, |_| unreachable!(),
        ).with_controls(&Switching);
        let mut input = br#"{"id":1,"method":"set_model","params":{"provider":"fixture","id":"second"}}
{"id":2,"method":"get_state"}
"#.as_slice();
        let mut output = Vec::new();
        run_rpc(&app, &mut input, &mut output).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&output).unwrap()["result"]["id"], "second");
        assert_eq!(serde_json::from_slice::<Value>(input).unwrap()["id"], 2);
    }

    #[test]
    fn shutdown_refuses_compact_before_owner_work() {
        let engine = sdk::Owner::open(sdk::Config {
            version: (1, 0),
            principal: "test".into(),
            policy_revision: 1,
            required: vec![],
        })
        .unwrap();
        let (handle, _) = engine
            .session_with_epoch(sdk::SessionSpec::Create(sdk::SessionKey {
                id: sdk::SessionId::new("rpc").unwrap(),
                generation: 1,
            }))
            .unwrap();
        let run = Run {
            active: Mutex::default(),
            ending: AtomicBool::new(false),
        };
        let owner = Owner(&run);
        let app = NativeSession::new(
            SessionState {
                session_id: "rpc".into(),
                cwd: "/fixture".into(),
                provider: "fixture".into(),
                model: "script".into(),
                thinking: "off".into(),
                count: 0,
            },
            &handle,
            |_| unreachable!(),
        )
        .with_controls(&owner);
        let req = json!({"id":1,"method":"compact","params":{"focus":"focus","deep":true}});
        assert!(dispatch(&app, &req, &run).is_ok());
        assert!(run.ending.load(SeqCst));
        assert!(dispatch(&app, &req, &run).is_err());
    }
}
