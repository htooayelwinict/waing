//! Host tools for a single session generation. The host supplies trusted code
//! and effects. Only the selected schemas go to the provider.
#[cfg(feature = "google-code")]
pub mod google;
mod progress;
mod embedded;
pub use embedded::Delegation;
pub use progress::{ProgressEvent, ProgressObserver, ToolProgress};

use crate::{
    Error, OperationId, Receipt, Session, ToolLease, TurnRequest,
    r#loop::{LoopEvent, ToolReporter, ToolResult},
    openai::{OpenAi, providers::prepare::check_tools},
    runtime,
};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};
pub use crate::policy::{Effect, Scope};
use crate::{
    r#loop::{AuthorizationError, ToolContent, ToolExecution, ToolOutcome},
    files,
    media::Image,
    policy::{self, LocalTools, Mode, Policy},
    validation,
};

/// Bound at execution time, including after a change of model.
pub struct ToolContext<'a> {
    pub cwd: &'a Path,
    pub model: &'a str,
    pub call_id: &'a str,
    pub abort: &'a AtomicBool,
}

/// The same coerced arguments the executor will receive. The fingerprint is
/// over those arguments, using the built-in policy's canonical encoding.
pub struct Approval<'a> {
    /// A waiting broker should stop waiting and return None when this is set.
    pub abort: &'a AtomicBool,
    pub operation: &'a OperationId,
    pub call: &'a Value,
    pub effects: &'a BTreeSet<Effect>,
    pub fingerprint: &'a str,
}

type Execute = dyn Fn(ToolContext<'_>, &Value, &mut dyn FnMut(ToolProgress)) -> ToolResult
    + Send
    + Sync;
type Broker = dyn Fn(Approval<'_>) -> Option<Scope> + Send + Sync;

/// A provider definition (`name`, `description`, `parameters`) and its implementation.
/// Both registration forms return one final result.
pub struct CustomTool {
    definition: Value,
    effects: BTreeSet<Effect>,
    execute: Box<Execute>,
}
impl CustomTool {
    pub fn new(
        definition: Value,
        effects: impl IntoIterator<Item = Effect>,
        execute: impl Fn(ToolContext<'_>, &Value) -> ToolResult + Send + Sync + 'static,
    ) -> Self {
        Self::with_progress(definition, effects, move |ctx, args, _| execute(ctx, args))
    }

    /// The update sink is borrowed for this call only. Each update replaces
    /// the prior provisional display and carries no execution authority.
    pub fn with_progress(
        definition: Value,
        effects: impl IntoIterator<Item = Effect>,
        execute: impl Fn(ToolContext<'_>, &Value, &mut dyn FnMut(ToolProgress)) -> ToolResult
            + Send
            + Sync
            + 'static,
    ) -> Self {
        Self {
            definition,
            effects: effects.into_iter().collect(),
            execute: Box::new(execute),
        }
    }
}

struct Entry {
    definition: Value,
    effects: BTreeSet<Effect>,
    execute: Option<Box<Execute>>,
}

/// The registry, selected names and approvals belong to this session alone.
/// Keep this object across turns. Rebuild it after a takeover.
pub struct ToolSession {
    session: Session,
    lease: ToolLease,
    cwd: PathBuf,
    registry: BTreeMap<String, Entry>,
    #[cfg(feature = "google-code")]
    google: Option<google::Selection>,
    #[cfg(feature = "extensions")]
    plugins: Option<(Arc<crate::plugins::core::CoreTools>, BTreeSet<String>)>,
    active: Vec<String>,
    local: Option<LocalTools>,
    keys: Arc<RwLock<Vec<String>>>,
    broker: Box<Broker>,
    policy: Mutex<Policy>,
    // None is a spent call ID, retained for the session generation.
    calls: Mutex<BTreeMap<String, Option<String>>>,
}

fn enforced() -> Policy {
    Policy::new(Mode::Enforce, [Effect::Read])
}

impl Session {
    /// Explicit definitions replace the defaults, including an empty list.
    /// Supplied definitions start active in order, except the command-only waing_worker.
    pub fn with_tools(&self, cwd: &Path, tools: Vec<CustomTool>) -> Result<ToolSession, Error> {
        self.bind_tools(cwd, tools, false)
    }

    /// Add host tools to the native file and shell tools in a trusted workspace.
    /// The SDK factory initially selects read, bash, edit and write. A host
    /// requiring a custom-only boundary should use [Session::with_tools].
    pub fn with_custom_tools(
        &self,
        cwd: &Path,
        tools: Vec<CustomTool>,
    ) -> Result<ToolSession, Error> {
        self.bind_tools(cwd, tools, true)
    }

    /// Bind trusted compute tools alongside the normal coding tools. The
    /// existing approval, call fingerprint and progress paths remain in use.
    #[cfg(feature = "extensions")]
    pub fn with_plugins(
        &self,
        cwd: &Path,
        host: &crate::extensions::Host,
        binding: crate::plugins::Binding,
        mut custom: Vec<CustomTool>,
    ) -> Result<ToolSession, Error> {
        use runtime::Tools;
        let expected = crate::extensions::plugins::workspace(cwd)?;
        let root = cwd.to_owned();
        let plugins = Arc::new(crate::plugins::core::CoreTools::new(
            self.automation_handle(), self.epoch(), binding,
        )?.with_authority(move || crate::extensions::plugins::workspace(&root) == Ok(expected)));
        let mut names = BTreeSet::new();
        for definition in plugins.definitions() {
            let name = definition["name"].as_str().ok_or(Error::Invalid)?.to_owned();
            names.insert(name.clone());
            let provider = plugins.clone();
            custom.push(CustomTool::with_progress(
                definition, [Effect::Read], move |ctx, args, progress| {
                    let call = serde_json::json!({"name":name,"arguments":args,"id":ctx.call_id});
                    provider.execute_updating(&call, ctx.abort, &mut |text| {
                        progress(ToolProgress::text(text));
                    })
                },
            ));
        }
        let mut result = self.with_custom_tools(cwd, custom)?;
        let workspace = result.local.as_ref().ok_or(Error::Invalid)?
            .workspace_identity()?.ok_or(Error::Revoked)?;
        host.link_plugins(&plugins, workspace)?;
        result.active.extend(names.iter().cloned());
        result.plugins = Some((plugins, names));
        Ok(result)
    }

    fn bind_tools(
        &self,
        cwd: &Path,
        tools: Vec<CustomTool>,
        factory: bool,
    ) -> Result<ToolSession, Error> {
        let lease = self.tool_lease()?;
        let keys = Arc::new(RwLock::new(Vec::new()));
        let mut registry = BTreeMap::new();
        let mut active = vec![];
        let local = if factory {
            let mut definitions =
                files::definitions(&["read", "write", "edit", "grep", "find", "ls"]);
            definitions.push(policy::shell_definition());
            for definition in definitions {
                let name = definition["name"].as_str().ok_or(Error::Invalid)?;
                let effects = policy::declared_effects(name, true).ok_or(Error::Invalid)?;
                registry.insert(
                    name.to_owned(),
                    Entry {
                        definition,
                        effects,
                        execute: None,
                    },
                );
            }
            active.extend(["read", "bash", "edit", "write"].map(String::from));
            Some(
                LocalTools::new(cwd, enforced())
                    .map_err(|_| Error::Invalid)?
                    .with_protected_keys(keys.clone())
                    .with_shell(),
            )
        } else {
            None
        };
        for CustomTool {
            definition,
            effects,
            execute,
        } in tools
        {
            check_tools(std::slice::from_ref(&definition))?;
            let definition = definition.get("function").cloned().unwrap_or(definition);
            // The provider unwraps one function wrapper. A second one would
            // make it advertise a different schema than the executor validates.
            if definition.get("function").is_some() {
                return Err(Error::Invalid);
            }
            let name = definition["name"]
                .as_str()
                .ok_or(Error::Invalid)?
                .to_owned();
            if !factory && name != "waing_worker" {
                active.push(name.clone());
            }
            if registry
                .insert(
                    name,
                    Entry {
                        definition,
                        effects,
                        execute: Some(execute),
                    },
                )
                .is_some()
            {
                return Err(Error::Invalid);
            }
        }
        Ok(ToolSession {
            session: self.clone(),
            lease,
            cwd: cwd.to_owned(),
            registry,
            #[cfg(feature = "google-code")]
            google: None,
            #[cfg(feature = "extensions")]
            plugins: None,
            active,
            local,
            keys,
            broker: Box::new(|_| None),
            policy: Mutex::new(enforced()),
            calls: Mutex::default(),
        })
    }
}

impl ToolSession {
    #[cfg(feature = "extensions")]
    fn plugin_available(&self, name: &str) -> bool {
        use runtime::Tools;
        let Some((plugins, names)) = &self.plugins else { return true };
        if !names.contains(name) { return true; }
        let Some(local) = &self.local else { return false };
        matches!((local.workspace_identity(), plugins.workspace_identity()),
            (Ok(Some(a)), Ok(Some(b))) if a == b)
    }

    /// A missing answer denies the call. Read-only tools run automatically.
    pub fn with_approval(
        mut self,
        broker: impl Fn(Approval<'_>) -> Option<Scope> + Send + Sync + 'static,
    ) -> Self {
        self.broker = Box::new(broker);
        self
    }

    /// Narrow both definitions and executors. Later selections cannot restore
    /// an excluded tool. An empty allowlist removes everything.
    pub fn restrict_tools(&mut self, allowed: Option<&[&str]>, excluded: &[&str]) {
        self.registry.retain(|name, _| {
            allowed.is_none_or(|a| a.contains(&name.as_str())) && !excluded.contains(&name.as_str())
        });
        self.active.retain(|name| self.registry.contains_key(name));
    }

    /// Ignore unavailable names and offer each schema once, in requested order.
    pub fn set_active_tools_by_name(&mut self, names: &[&str]) {
        let mut seen = BTreeSet::new();
        self.active = names
            .iter()
            .copied()
            .filter(|&name| self.registry.contains_key(name) && seen.insert(name))
            .map(str::to_owned)
            .collect();
    }
    pub fn active_tool_names(&self) -> Vec<&str> {
        self.active.iter()
            .filter(|_name| {
                #[cfg(feature = "extensions")]
                return self.plugin_available(_name);
                #[cfg(not(feature = "extensions"))]
                true
            })
            .map(String::as_str).collect()
    }
    /// For hosts binding their own [runtime::Model] with [ToolSession::run].
    pub fn definitions(&self) -> Vec<Value> {
        self.active_tool_names()
            .into_iter()
            .map(|name| self.registry[name].definition.clone())
            .collect()
    }

    /// Bind this turn's selected definitions and executors together.
    pub fn execute_openai(&self, p: &OpenAi, r: TurnRequest) -> Result<Receipt, Error> {
        self.openai_turn(p, r, None)
    }

    /// Observe live tool progress without changing the OpenAI reply contract.
    pub fn execute_openai_with_progress(
        &self,
        provider: &OpenAi,
        request: TurnRequest,
        observer: &ProgressObserver<'_>,
    ) -> Result<Receipt, Error> {
        self.openai_turn(provider, request, Some(observer))
    }

    fn openai_turn(
        &self,
        p: &OpenAi,
        r: TurnRequest,
        observer: Option<&ProgressObserver<'_>>,
    ) -> Result<Receipt, Error> {
        let model = p.clone().with_tools(self.definitions())?;
        p.protect_tool_key(&self.keys);
        self.drive(
            &model,
            p.binding().0,
            r,
            p.max_retries().into(),
            observer,
            |driver, request| {
                driver.run_notifying_for_reply(
                    self.session.automation_handle(),
                    self.session.epoch(),
                    request,
                    None,
                    |_| {},
                )
            },
        )
    }

    pub fn run(
        &self,
        model: &dyn runtime::Model,
        model_name: &str,
        request: TurnRequest,
    ) -> Result<Receipt, Error> {
        self.drive(model, model_name, request, 0, None, |driver, request| {
            self.session.run(driver, request)
        })
    }

    /// Observe this invocation only. Reopening the session never replays updates.
    pub fn run_with_progress(
        &self,
        model: &dyn runtime::Model,
        model_name: &str,
        request: TurnRequest,
        observer: &ProgressObserver<'_>,
    ) -> Result<Receipt, Error> {
        self.drive(model, model_name, request, 0, Some(observer), |driver, request| {
            self.session.run(driver, request)
        })
    }

    fn drive(
        &self,
        model: &dyn runtime::Model,
        model_name: &str,
        request: TurnRequest,
        retries: usize,
        observer: Option<&ProgressObserver<'_>>,
        run: impl FnOnce(&runtime::Driver<'_>, TurnRequest) -> Result<Receipt, Error>,
    ) -> Result<Receipt, Error> {
        if self.lease.revoked() {
            return Err(Error::Revoked);
        }
        let operation = request.operation.clone();
        let bound = Bound {
            tools: self,
            model: model_name,
            operation: &operation,
            observing: observer.is_some(),
        };
        let notify = |event: &LoopEvent| {
            if let Some(observer) = observer {
                self.notify_progress(event, observer);
            }
        };
        let names = self.active_tool_names();
        let mut driver = runtime::Driver::new(model, &bound);
        driver.active_tools = Some(&names);
        driver.max_retries = retries;
        if observer.is_some() {
            driver.on_event = Some(&notify);
        }
        run(&driver, request)
    }
}

struct Bound<'a> {
    tools: &'a ToolSession,
    model: &'a str,
    operation: &'a OperationId,
    observing: bool,
}

impl runtime::Tools for Bound<'_> {
    fn bind_session(&self, session: &runtime::ToolContext<'_>) -> Result<(), Error> {
        if !self.tools.lease.same_authority(&session.lease()?) {
            return Err(Error::Revoked);
        }
        if let Some(local) = &self.tools.local {
            local.bind_session(session)?;
        }
        Ok(())
    }

    fn validate(&self, call: &mut Value) -> Result<(), String> {
        let name = call["name"].as_str().ok_or("Missing tool")?;
        let entry = self.tools.registry.get(name).ok_or("Tool disabled")?;
        if entry.execute.is_none() {
            return self
                .tools
                .local
                .as_ref()
                .ok_or("Tool disabled")?
                .validate(call);
        }
        #[cfg(feature = "google-code")]
        if let Some(selection) = &self.tools.google {
            selection.validate(name, &call["arguments"])?;
        }
        call["arguments"] =
            validation::arguments(name, &entry.definition["parameters"], &call["arguments"])?;
        Ok(())
    }

    fn authorize(&self, _: &Value) -> Result<(), String> {
        // Only the driver can supply a live operation signal.
        Err("Missing operation signal".into())
    }
    fn authorize_with_abort(&self, call: &Value, abort: &AtomicBool) -> Result<(), String> {
        self.authorize_typed(call, abort).map_err(AuthorizationError::into_text)
    }
    fn authorize_typed(&self, call: &Value, abort: &AtomicBool) -> Result<(), AuthorizationError> {
        let t = self.tools;
        if t.lease.revoked() {
            return Err("Session retired".into());
        }
        let name = call["name"].as_str().ok_or("Missing tool")?;
        let id = call["id"]
            .as_str()
            .filter(|id| !id.is_empty() && id.len() <= 512)
            .ok_or_else(|| AuthorizationError::InvalidArguments("Invalid call ID".into()))?;
        #[cfg(feature = "extensions")]
        if !t.plugin_available(name) {
            return Err("Plugin unavailable".into());
        }
        let entry = t.registry.get(name).ok_or("Tool disabled")?;
        if t.calls
            .lock()
            .map_err(|_| "Policy unavailable")?
            .contains_key(id)
        {
            return Err(AuthorizationError::InvalidArguments("Duplicate tool call".into()));
        }
        let ask = |fingerprint: &str| {
            let decision = (t.broker)(Approval {
                abort,
                operation: self.operation,
                call,
                effects: &entry.effects,
                fingerprint,
            });
            #[cfg(feature = "google-code")]
            if let Some(selection) = &t.google {
                return selection.decision(name, decision);
            }
            decision
        };
        if entry.execute.is_some() {
            let (allowed, reason) = t
                .policy
                .lock()
                .map_err(|_| "Policy unavailable")?
                .authorize(name, &entry.effects, &call["arguments"], abort, ask);
            if !allowed {
                return Err(format!("Tool policy denied {name} ({reason})").into());
            }
        } else {
            t.local
                .as_ref()
                .ok_or("Tool disabled")?
                .authorize_guarded_typed(call, abort, |fingerprint, _| ask(fingerprint))?;
        }
        if t.lease.revoked() {
            return Err("Session retired".into());
        }
        t.calls
            .lock()
            .map_err(|_| "Policy unavailable")?
            .insert(id.to_owned(), Some(policy::fingerprint(call)));
        Ok(())
    }

    fn discard_authorization(&self, call: &Value) {
        let Some(id) = call["id"].as_str() else { return };
        let tools = self.tools;
        {
            let Ok(mut calls) = tools.calls.lock() else { return };
            let Some(slot) = calls.get_mut(id) else { return };
            if slot.as_ref() != Some(&policy::fingerprint(call)) {
                return;
            }
            *slot = None;
        }
        if let Some(local) = &tools.local {
            runtime::Tools::discard_authorization(local, call);
        }
    }

    fn sequential(&self, call: &Value) -> bool {
        #[cfg(feature = "extensions")]
        if let Some((plugins, names)) = &self.tools.plugins
            && call["name"].as_str().is_some_and(|name| names.contains(name))
        {
            return runtime::Tools::sequential(plugins.as_ref(), call);
        }
        call["name"]
            .as_str()
            .and_then(|n| self.tools.registry.get(n))
            .is_some_and(|e| e.effects.iter().any(|e| *e != Effect::Read))
    }

    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        self.execute_updating(call, abort, &mut |_| {})
    }
    fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.execute_typed(call, &ToolExecution::new(abort), update)
    }
    fn execute_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.run_tool(call, execution, &mut |text, _| update(text))
    }
    fn execute_reporting(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        report: &mut ToolReporter<'_>,
    ) -> ToolOutcome {
        self.run_tool(call, execution, report).into()
    }
    fn sanitize_tool_outcome(&self, mut outcome: ToolOutcome) -> ToolOutcome {
        let keys = self.tools.keys.read().unwrap_or_else(std::sync::PoisonError::into_inner);
        redact_tool_outcome(&mut outcome, &keys);
        outcome
    }
}

impl Bound<'_> {
    fn run_tool(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        report: &mut ToolReporter<'_>,
    ) -> ToolResult {
        let abort = execution.signal;
        let t = self.tools;
        let name = call["name"].as_str().unwrap_or_default();
        let id = call["id"].as_str().unwrap_or_default();
        #[cfg(feature = "extensions")]
        if !t.plugin_available(name) {
            return ToolResult::Error("Plugin unavailable".into());
        }
        let Some(entry) = t.registry.get(name) else {
            return ToolResult::Error("Tool disabled".into());
        };
        let approved = t
            .calls
            .lock()
            .ok()
            .and_then(|mut calls| calls.get_mut(id)?.take());
        if approved.as_deref() != Some(&policy::fingerprint(call)) {
            return ToolResult::Error("Missing or changed tool authorization".into());
        }
        if t.lease.revoked() || abort.load(Ordering::SeqCst) {
            if let Some(local) = &t.local {
                runtime::Tools::discard_authorization(local, call);
            }
            execution.mark_aborted();
            return ToolResult::Error("Operation aborted".into());
        }
        let mut update = |progress: ToolProgress| {
            let snapshot = {
                let keys = t.keys.read().unwrap_or_else(std::sync::PoisonError::into_inner);
                progress.prepare(&keys)
            };
            // No credential lock may be held while the coordinator applies
            // backpressure or a synchronous observer cancels this invocation.
            if self.observing && !t.lease.revoked() && !abort.load(Ordering::SeqCst) {
                let text: String = snapshot["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|block| block["text"].as_str())
                    .collect();
                report(&text, Some(snapshot));
            }
        };
        let mut result = if let Some(execute) = &entry.execute {
            execute(
                ToolContext {
                    cwd: &t.cwd,
                    model: self.model,
                    call_id: id,
                    abort,
                },
                &call["arguments"],
                &mut update,
            )
        } else {
            t.local
                .as_ref()
                .expect("built-in tool")
                .execute_typed(call, execution, &mut |part| {
                    if self.observing {
                        update(ToolProgress::text(part));
                    }
                })
        };
        let keys = t
            .keys
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if !keys.is_empty() {
            match &mut result {
                ToolResult::Success { text, .. } | ToolResult::Error(text) => redact(text, &keys),
                ToolResult::Detailed { text, details, .. } => {
                    redact(text, &keys);
                    redact_tool_details(details, &keys);
                }
                ToolResult::Content { content, .. } => {
                    for block in content {
                        if !clean_block(block, &keys) {
                            *block = serde_json::json!({"type":"text","text":"[redacted]"});
                        }
                    }
                }
            }
        }
        result
    }
}

fn redact(text: &mut String, keys: &[String]) {
    for key in keys {
        if text.contains(key) {
            *text = text.replace(key, "[redacted]");
        }
    }
}

/// Apply the same known-key policy to local metadata in SDK and app tools.
/// Withhold the value if editing a field name or encoded data would corrupt it.
pub fn redact_tool_details(details: &mut Value, keys: &[String]) {
    crate::r#loop::bound_tool_details(details);
    if !clean_block(details, keys) {
        *details = Value::String("[redacted]".into());
    }
}

/// Apply known-key redaction to content and metadata after result hooks.
pub fn redact_tool_outcome(outcome: &mut ToolOutcome, keys: &[String]) {
    if keys.is_empty() {
        return;
    }
    match &mut outcome.content {
        ToolContent::Text(text) => redact(text, keys),
        ToolContent::Blocks(blocks) => {
            for block in blocks {
                if !clean_block(block, keys) {
                    *block = serde_json::json!({"type":"text","text":"[redacted]"});
                }
            }
        }
    }
    if let Some(details) = &mut outcome.details {
        redact_tool_details(details, keys);
    }
}

// Return false to withhold the whole block. Editing an image would corrupt
// its bytes. Editing a field name could overwrite a different metadata field.
fn clean_block(block: &mut Value, keys: &[String]) -> bool {
    let image = Image::parse(block, usize::MAX);
    let validated_image = image.is_some();
    if let Some(image) = image {
        let literal = block["data"].as_str().expect("validated image data");
        if keys
            .iter()
            .any(|key| literal.contains(key) || image.mime().contains(key))
            || contains_key_bytes(&image.decoded(), keys)
        {
            return false;
        }
    }
    match block {
        Value::String(text) => {
            redact(text, keys);
            true
        }
        Value::Object(map) => {
            if !validated_image
                && map.get("data").and_then(Value::as_str).is_some_and(|data| {
                    keys.iter().any(|key| data.contains(key)) || holds(data, keys)
                })
            {
                return false;
            }
            map.iter_mut().all(|(name, value)| {
                !keys.iter().any(|key| name.contains(key))
                    && ((validated_image && name == "data") || clean_block(value, keys))
            })
        }
        Value::Array(items) => items.iter_mut().all(|value| clean_block(value, keys)),
        _ => true,
    }
}

fn holds(data: &str, keys: &[String]) -> bool {
    // A data URL carries its bytes after the marker.
    let data = data.split_once(";base64,").map_or(data, |(_, bytes)| bytes);
    let mut bytes = Vec::with_capacity(data.len() / 4 * 3);
    let (mut bits, mut count) = (0u32, 0);
    for c in data.bytes() {
        let six = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            // Padding ends a run: what follows starts on a fresh boundary.
            b'=' => {
                count = 0;
                continue;
            }
            _ => continue,
        };
        bits = bits << 6 | u32::from(six);
        count += 6;
        if count >= 8 {
            count -= 8;
            bytes.push((bits >> count) as u8);
        }
    }
    contains_key_bytes(&bytes, keys)
}

fn contains_key_bytes(bytes: &[u8], keys: &[String]) -> bool {
    keys.iter().any(|key| bytes.windows(key.len()).any(|w| w == key.as_bytes()))
}

#[test]
fn grant_owner_of_compatibility_tools_must_match_the_caller() {
    use crate::{Config, Sdk, SessionId, SessionKey, SessionSpec, Turn};
    let dir = tempfile::tempdir().unwrap();
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "host".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let open = |name| {
        sdk.local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new(name).unwrap(),
            generation: 1,
        }))
        .unwrap()
    };
    let tools = open("coding")
        .with_custom_tools(dir.path(), vec![])
        .unwrap();
    let operation = OperationId::new("borrowed").unwrap();
    let bound = Bound {
        tools: &tools,
        model: "local",
        operation: &operation,
        observing: false,
    };
    let result = open("other").run(
        &runtime::Driver::new(&runtime::LocalModel, &bound),
        TurnRequest {
            operation: operation.clone(),
            turn: Turn::Prompt {
                text: "hello".into(),
                images: vec![],
            },
        },
    );
    assert!(matches!(result, Err(Error::Revoked)));
}

#[cfg(unix)]
pub const SUPERVISION_TOOLS: [(&str,&str);4]=[
    ("coordination_run","Inspect the selected run or recover a request receipt."),
    ("coordination_task","Inspect tasks, gates and reports or append a revision-bound note."),
    ("coordination_message","Check, send, reply to or acknowledge coordinator messages."),
    ("waing_worker","Inspect existing workers and attempts."),
];
