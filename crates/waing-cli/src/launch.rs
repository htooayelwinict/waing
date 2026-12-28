//! Opens a chat's file and runs it in the chosen mode. What the session is
//! made of (provider, credentials, instructions, settings) is decided in
//! `compose.rs`; nothing here reads the environment.
mod params;
use serde_json::Value;
use std::{
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};
use waing_host::{
    automation::{self, NativeSession, SessionState},
    cli::{Exit, Mode, Options},
    contracts::sessions,
    interactive::{self, Approvals, Review, ToolRequest},
    r#loop::{AuthorizationError, ToolExecution, ToolOutcome, ToolResult},
    policy::{self, Effect, LocalTools, Policy},
    runtime::{self, Tools},
};
use waing_host::{
    Decision, DecisionId, DecisionState, Error, Handle, OperationId, Owner, Sdk, SessionKey,
    SessionSpec,
};

use crate::compose::{self, error, failed, flag, has};
use crate::recovery;

mod choices;
use choices::Choices;

/// An SDK failure, as the cause in a start-up message.
fn sdk(e: Error) -> String {
    format!("{e:?}")
}
/// Decrement the active count on every exit, including early returns.
struct ActiveExecution<'a>(&'a AtomicUsize);
impl Drop for ActiveExecution<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}
struct Allowed<'a> {
    dispatch_attempts: AtomicUsize,
    active_executions: AtomicUsize,
    read_progress: bool,
    read_abort_window_ms: std::sync::atomic::AtomicU64,
    active_reads: AtomicUsize,
    lease: waing_host::ToolLease,
    local: LocalTools,
    /// The tools offered now: the turn's, or the chat's own.
    offered: &'a (dyn Fn() -> Vec<String> + Sync),
    /// Python's answer to a call for a tool that is not offered.
    strict: bool,
    /// Tools that features added, and the effects that need nobody's answer.
    features: &'a compose::Features,
    /// The open chat, for a feature that answers a built-in tool.
    chat: compose::Chat<'a>,
    automatic: Vec<Effect>,
    /// The policy mode asks about nothing (`audit`, `disabled`).
    unasked: bool,
    /// Shows approval panels. Only a live chat on a terminal has one.
    ask: Option<std::sync::Arc<Ask>>,
    /// A live chat without a terminal says on stderr what it refused.
    report: bool,
    /// A call was refused because nobody could approve it.
    refused: AtomicBool,
    /// Every provider key this run was given. A tool result never carries
    /// one on to a request, the trace or the saved chat.
    secrets: compose::Secrets,
}
impl Allowed<'_> {
    fn redact(&self, result: ToolResult) -> ToolResult {
        // Read for each result: the keys can change while the chat runs.
        compose::known(&self.secrets)
            .iter()
            .fold(result, |result, key| without_key(result, key))
    }
}

fn redact_text(text: String, key: &str) -> String {
    if text.contains(key) {
        text.replace(key, "[redacted]")
    } else {
        text
    }
}

/// The result without the key: in its text, and in a picture whose bytes
/// hold it, which is left out.
pub(crate) fn without_key(result: ToolResult, key: &str) -> ToolResult {
    let clean = |text| redact_text(text, key);
    match result {
        ToolResult::Success { text, terminate } => ToolResult::Success {
            text: clean(text),
            terminate,
        },
        ToolResult::Detailed { text, mut details, terminate } => {
            waing_host::tools::redact_tool_details(&mut details, &[key.to_owned()]);
            ToolResult::Detailed { text: clean(text), details, terminate }
        }
        ToolResult::Content {
            mut content,
            terminate,
        } => {
            for block in &mut content {
                if block["data"].as_str().is_some_and(|data| holds(data, key)) {
                    *block = serde_json::json!({"type":"text","text":"[redacted]"});
                } else if let Some(fields) = block.as_object_mut() {
                    // Every text field, not only `text`: a name or a type
                    // goes to the provider as well.
                    for field in fields.values_mut() {
                        if let Value::String(text) = field {
                            *text = clean(std::mem::take(text));
                        }
                    }
                }
            }
            ToolResult::Content { content, terminate }
        }
        ToolResult::Error(e) => ToolResult::Error(clean(e)),
    }
}
/// Whether the bytes that `data` encodes in base64 hold the key.
fn holds(data: &str, key: &str) -> bool {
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
    let key = key.as_bytes();
    !key.is_empty() && bytes.windows(key.len()).any(|window| window == key)
}
// Only a trusted, explicitly composed feature can supply a plugin binding.
// Neither configuration nor the presence of this feature registers a factory.
#[cfg(feature = "extensions")]
impl compose::Feature for waing_host::plugins::core::CoreTools {
    fn plugin(&self) -> Option<&waing_host::plugins::core::CoreTools> { Some(self) }
    fn tools(&self) -> Vec<compose::Tool> {
        self.definitions().into_iter().map(|definition| compose::Tool {
            definition, snippet: "", guidelines: &[], effects: &[Effect::Read],
        }).collect()
    }
    fn check(&self, call: &Value) -> Result<(), String> {
        Tools::authorize(self, call)
    }
}
impl Tools for Allowed<'_> {
    fn bind_session(&self, session: &runtime::ToolContext<'_>) -> Result<(), Error> {
        if !self.lease.same_authority(&session.lease()?) {
            return Err(Error::Revoked);
        }
        #[cfg(feature = "extensions")]
        for name in (self.offered)() {
            if let Some(plugin) = self.features.tool(&name).and_then(|(f, _)| f.plugin()) {
                plugin.bind_session(session)?;
                let workspace = self.local.workspace_identity()?.ok_or(Error::Revoked)?;
                if plugin.workspace_identity()? != Some(workspace) { return Err(Error::Revoked); }
            }
        }
        self.local.bind_session(session)
    }

    fn authorize(&self, c: &Value) -> Result<(), String> {
        self.authorize_typed(c, &AtomicBool::new(false))
            .map_err(AuthorizationError::into_text)
    }
    fn discard_authorization(&self, c: &Value) {
        if self.features.tool(c["name"].as_str().unwrap_or_default()).is_none() {
            self.local.discard_authorization(c);
        }
    }
    fn authorize_typed(&self, c: &Value, abort: &AtomicBool) -> Result<(), AuthorizationError> {
        if self.lease.revoked() {
            return Err("Session retired".into());
        }
        let name = c["name"].as_str().ok_or("Missing tool")?;
        if !(self.offered)().iter().any(|n| n == name) {
            return Err("Tool disabled".into());
        }
        if let Some((feature, tool)) = self.features.tool(name) {
            feature.check(c).map_err(AuthorizationError::InvalidArguments)?;
            // In the modes that only record, a feature's tool runs too.
            if self.unasked || tool.effects.iter().all(|e| self.automatic.contains(e)) {
                return Ok(());
            }
            // A person answers each call: an answer for the session would
            // cover arguments nobody saw.
            let fingerprint = policy::fingerprint(c);
            let answer = self
                .ask
                .as_ref()
                .and_then(|ask| ask.ask(c, &fingerprint, Some(tool.effects), None, false));
            return match answer {
                Some(policy::Scope::Once | policy::Scope::Session) => Ok(()),
                Some(policy::Scope::Deny) => {
                    Err(format!("Tool policy denied {name} (approval_denied)").into())
                }
                None => {
                    if self.report {
                        self.refused.store(true, Ordering::SeqCst);
                        eprintln!(
                            "{} needs approval, which this mode cannot ask for. Run waing in a terminal to approve it.",
                            name.escape_debug()
                        );
                    }
                    Err(format!("Tool policy denied {name} (approval_unavailable)").into())
                }
            };
        }
        let Some(ask) = &self.ask else {
            let mut asked = false;
            let decision = self.local.authorize_guarded_typed(c, abort, |_, _| {
                asked = true;
                None
            });
            if self.report && asked && matches!(decision, Err(AuthorizationError::Blocked(_))) {
                self.refused.store(true, Ordering::SeqCst);
                let why = if (self.unasked || self.automatic.contains(&Effect::Read))
                    && matches!(name, "read" | "grep")
                {
                    ", because a file it reads holds this run's API key"
                } else {
                    ""
                };
                eprintln!(
                    "{} needs approval{why}, which this mode cannot ask for. Run waing in a terminal to approve it.",
                    name.escape_debug()
                );
            }
            return decision;
        };
        self.local.authorize_guarded_typed(c, abort, |fingerprint, guarded| {
            ask.ask(c, fingerprint, None, None, guarded)
        })
    }
    fn execute(&self, c: &Value, a: &AtomicBool) -> ToolResult {
        self.execute_typed(c, &ToolExecution::new(a), &mut |_| {})
    }
    fn execute_typed(
        &self,
        c: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        let outcome = self.execute_outcome(c, execution, update);
        self.sanitize_tool_outcome(self.after_tool_outcome(c, outcome)).into_result()
    }
    fn execute_outcome(
        &self,
        c: &Value,
        execution: &ToolExecution<'_>,
        _update: &mut dyn FnMut(&str),
    ) -> ToolOutcome {
        self.execute_reporting(c, execution, &mut |text, details| {
            if details.is_none() {
                _update(text);
            }
        })
    }
    fn execute_reporting(
        &self,
        c: &Value,
        execution: &ToolExecution<'_>,
        report: &mut waing_host::r#loop::ToolReporter<'_>,
    ) -> ToolOutcome {
        self.dispatch_attempts.fetch_add(1, Ordering::SeqCst);
        self.active_executions.fetch_add(1, Ordering::SeqCst);
        let _execution = ActiveExecution(&self.active_executions);
        if self.lease.revoked() {
            return ToolResult::Error("Session retired".into()).into();
        }
        let name = c["name"].as_str().unwrap_or_default();
        if let Some((feature, _)) = self.features.tool(name) {
            #[cfg(feature = "extensions")]
            if let Some(plugin) = feature.plugin() {
                if !(self.offered)().iter().any(|n| n == name)
                    || !matches!((self.local.workspace_identity(), plugin.workspace_identity()),
                        (Ok(Some(a)), Ok(Some(b))) if a == b) {
                    return ToolResult::Error("Plugin unavailable".into()).into();
                }
                return Tools::execute_typed(plugin, c, execution, &mut |text| report(text, None)).into();
            }
            return feature.execute_outcome(&self.chat, c, execution);
        }
        if name == "bash" {
            if (self.offered)().iter().any(|n| n == "process") {
                return self.redact(self.local.execute_managed_typed(c, execution, || {
                    self.features.answer_typed(&self.chat, c, execution)
                })).into();
            }
            return self.redact(self.local.execute_typed(c, execution, &mut |_| {})).into();
        }
        if let Some(answer) = self.features.answer_typed(&self.chat, c, execution) {
            return self.redact(answer).into();
        }
        if self.read_progress && name == "read" {
            // The loop binds the update to its call ID. Never include file
            // data, paths or tool arguments in this progress payload.
            let mut active = None;
            let result = self.local.execute_read_observed(c, execution, |_, event| {
                let mut ms = 0;
                let details = match event {
                    policy::ReadProgress::Authorized => {
                        let count = self.active_reads.fetch_add(1, Ordering::SeqCst) + 1;
                        active = Some(ActiveExecution(&self.active_reads));
                        serde_json::json!({"phase": "read_authorized", "activeReads": count})
                    }
                    policy::ReadProgress::FirstTextChunk(bytes) => {
                        ms = self.read_abort_window_ms.swap(0, Ordering::SeqCst);
                        let mut chunk = serde_json::json!({"phase": "first_text_chunk", "bytesRead": bytes});
                        if ms != 0 {
                            chunk["abortWindowMs"] = ms.into();
                        }
                        chunk
                    }
                };
                report("", Some(serde_json::json!({"content": [], "details": details})));
                // A personal RPC client may request one bounded cancellation
                // window. Never delay ordinary reads or a later retry.
                if ms != 0 {
                    use std::time::{Duration, Instant};
                    let deadline = Instant::now() + Duration::from_millis(ms);
                    while !execution.signal.load(Ordering::SeqCst) && !self.lease.revoked() {
                        let left = deadline.saturating_duration_since(Instant::now());
                        if left.is_zero() {
                            break;
                        }
                        std::thread::sleep(left.min(Duration::from_millis(5)));
                    }
                }
            });
            drop(active);
            return self.redact(result).into();
        }
        self.redact(self.local.execute_typed(c, execution, &mut |_| {})).into()
    }
    fn after_tool_outcome(&self, call: &Value, outcome: ToolOutcome) -> ToolOutcome {
        let name = call["name"].as_str().unwrap_or_default();
        match self.features.tool(name) {
            Some((feature, _)) => feature.after_tool_outcome(outcome),
            None => outcome,
        }
    }
    fn sanitize_tool_outcome(&self, mut outcome: ToolOutcome) -> ToolOutcome {
        waing_host::tools::redact_tool_outcome(&mut outcome, &self.chat.keys());
        outcome
    }
    fn sequential(&self, c: &Value) -> bool {
        let name = c["name"].as_str();
        #[cfg(feature = "extensions")]
        if let Some(plugin) = name.and_then(|n| self.features.tool(n)).and_then(|(f, _)| f.plugin()) {
            return plugin.sequential(c);
        }
        matches!(name, Some("process" | "tmux"))
            || (name == Some("lsp") && (self.offered)().iter().any(|offered| offered == "lsp"))
            || Tools::sequential(&self.local, c)
    }
    /// The reference's answer to a call for a tool that is not offered
    /// (`agent_loop.py`, `_unknown_tool_message`): the list is the one of
    /// the turn in progress.
    fn offered(&self, c: &Value) -> Result<(), String> {
        let name = c["name"].as_str().unwrap_or_default();
        let names = (self.offered)();
        if !self.strict || names.iter().any(|n| n == name) {
            return Ok(());
        }
        let mut reason = format!("Tool {name} not found");
        if !names.is_empty() {
            reason.push_str(&format!(". Available tools: {}", names.join(", ")));
        }
        Err(reason)
    }
    fn validate(&self, c: &mut Value) -> Result<(), String> {
        let name = c["name"].as_str().unwrap_or_default();
        if self.features.tool(name).is_none() {
            self.features.prepare(&self.chat, c);
        }
        self.local.validate(c)
    }
}
/// Asks the terminal about one call at a time. The SDK records the pending
/// decision first and consumes the answer once.
struct Ask {
    approvals: std::sync::Arc<Approvals>,
    owner: Owner,
    key: SessionKey,
    epoch: u64,
    handle: Handle,
    /// The turn being run, whose calls are asked about.
    operation: Mutex<Option<OperationId>>,
    root: PathBuf,
    /// Held while one question is asked: the chat and its children ask
    /// from their own threads, and the panel takes one question at a time
    /// (the reference's broker queues them, `interactive_tool_approval.py`).
    line: Mutex<()>,
}
impl Ask {
    /// `effects` are a feature tool's; a built-in tool's are the policy's.
    /// `child` names the child session whose call this is.
    fn ask(
        &self,
        c: &Value,
        fingerprint: &str,
        effects: Option<&[Effect]>,
        child: Option<&str>,
        guarded: bool,
    ) -> Option<policy::Scope> {
        let digest = digest(fingerprint)?;
        // In arrival order. One that waited finds out below whether its
        // turn is still running.
        let _line = self.line.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let operation = self.operation.lock().ok()?.clone()?;
        let name = c["name"].as_str()?;
        let args = &c["arguments"];
        let id = DecisionId::new(&format!("tool-{}", crate::bots::nonce().ok()?)).ok()?;
        let feature = effects.is_some();
        let effects = match effects {
            Some(effects) => effects.to_vec(),
            None => policy::declared_effects(name, true)?.into_iter().collect(),
        };
        let effects = effects.iter().map(|e| e.name().to_owned()).collect();
        // A feature tool's panel shows its arguments, cut short.
        let whole = args.to_string();
        let mut preview: String = whole.chars().take(160).collect();
        if preview.len() < whole.len() {
            preview.push_str(" … (cut)");
        }
        let shown = match name {
            "mcp" if guarded && args["operation"] == "delegate" => Some("delegate"),
            "bash" => args["command"].as_str(),
            _ if feature => Some(preview.as_str()),
            _ => args["path"].as_str(),
        };
        // Everything that can fail is done before the decision is recorded.
        self.owner
            .request_decision(
                &self.key,
                self.epoch,
                id.clone(),
                operation.clone(),
                digest,
                u64::MAX,
            )
            .ok()?;
        let decision = Decision {
            id: id.clone(),
            operation,
            arguments_digest: digest,
            policy_revision: recovery::config().policy_revision,
            allow: false,
        };
        let request = ToolRequest {
            decision: decision.clone(),
            review: Review::Tool {
                tool: name.into(),
                effects,
                context: context(name, args, &self.root, guarded),
                guarded,
                task: false,
                child: child.map(str::to_owned),
            },
            handle: self.handle.clone(),
            call: format!("{name} {}", shown.unwrap_or_default()),
        };
        let answered = || self.handle.decision(id.clone()) != Ok(DecisionState::Pending);
        let scope = self.approvals.ask(request, answered);
        // A panel that ended without an answer must not stay first in line,
        // or every later call of the turn is refused without being shown.
        if self.handle.decision(id.clone()) == Ok(DecisionState::Pending) {
            let _ = self.handle.decide(decision);
        }
        let scope = scope?;
        // Only an allow that the SDK recorded counts.
        let consumed = self.handle.decision(id) == Ok(DecisionState::Consumed);
        Some(match scope {
            interactive::Scope::Once if consumed => policy::Scope::Once,
            interactive::Scope::Session | interactive::Scope::Task if consumed => {
                policy::Scope::Session
            }
            _ => policy::Scope::Deny,
        })
    }
}
pub(crate) fn child_effects(call: &Value) -> Option<&'static [Effect]> {
    (call["name"] == "mcp").then_some(crate::features::mcp::EFFECTS)
}

fn context(name: &str, args: &Value, root: &Path, guarded: bool) -> String {
    if name == "mcp" && guarded && args["operation"] == "delegate" {
        let servers = args["servers"].as_object();
        let count:usize = servers.into_iter().flat_map(|m| m.values())
            .filter_map(Value::as_array).map(Vec::len).sum();
        return format!("Delegate for {}s across {} servers ({} operations). Each call needs approval.",
            args["seconds"].as_u64().unwrap_or_default(), servers.map_or(0, |m|m.len()), count);
    }
    let context = policy::approval_context(name, args, root);
    if name == "mcp" && guarded {
        format!("{context}; approval applies only to this worker call")
    } else if guarded {
        format!("{context}; a file this reads holds this run's API key")
    } else {
        context
    }
}
/// The effects a tool may have without anyone being asked.
fn automatic(local_effects: bool, shell: bool) -> Vec<Effect> {
    let mut effects = vec![Effect::Read];
    if local_effects {
        effects.push(Effect::Write);
        // A live chat's shell is asked about on every call, whatever it does.
        if shell {
            effects.extend([Effect::Execute, Effect::Network])
        }
    }
    effects
}
/// The 32 bytes of a hex SHA-256 fingerprint.
fn digest(hex: &str) -> Option<[u8; 32]> {
    let mut out = [0; 32];
    if hex.len() != 64 {
        return None;
    }
    for (i, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(hex.get(2 * i..2 * i + 2)?, 16).ok()?;
    }
    Some(out)
}
struct SessionRoots {
    catalog: PathBuf,
    workspace: PathBuf,
}
#[test]
fn long_workspace_session_paths_are_bounded_and_distinct() {
    let catalog = tempfile::tempdir().unwrap();
    let workspace = |cwd: &str| workspace_session_path(catalog.path(), cwd);
    let short = format!("/{}", "a".repeat(251));
    assert_eq!(workspace(&short), catalog.path().join(format!("--{}--", &short[1..])));
    for part in ["nested/", "資料/"] {
        let base = format!("/{}", part.repeat(48));
        let first = workspace(&format!("{base}a"));
        assert!(first.file_name().unwrap().len() <= 255);
        assert_eq!(first, workspace(&format!("{base}a")));
        assert_ne!(first, workspace(&format!("{base}b")));
    }
}
fn workspace_session_path(catalog: &Path, cwd: &str) -> PathBuf {
    use sha2::{Digest, Sha256};
    let safe = cwd
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    let name = format!("--{safe}--");
    let legacy = catalog.join(&name);
    // Some filesystems accept existing Unicode names longer than 255 bytes.
    // Keep those chats reachable and leave symlink checks to the session store.
    if name.len() <= 255 || std::fs::symlink_metadata(&legacy).is_ok() {
        return legacy;
    }
    // Use the original path so separators cannot alias literal hyphens.
    catalog.join(format!("cwd-{:x}", Sha256::digest(cwd.as_bytes())))
}
fn session_roots(cwd: &str) -> Result<SessionRoots, Exit> {
    if let Some(catalog) = compose::session_dir()? {
        return Ok(SessionRoots { workspace: catalog.clone(), catalog });
    }
    let catalog = compose::agent_dir()
        .ok_or_else(|| failed("the agent folder", "HOME is not set"))?
        .join("sessions");
    Ok(SessionRoots {
        workspace: workspace_session_path(&catalog, cwd),
        catalog,
    })
}
/// The saved chat that `--session` names, as Python resolves it: an existing
/// path (with `~` expanded, relative to where waing was started), then a
/// chat of this folder, then any saved chat, by ID or file name suffix. More
/// than one match is refused. Unlike Python, a missing `.jsonl` path starts
/// a new chat there. Returns the file and the folder the chat was saved in.
fn find_session(target: &str, cwd: &str) -> Result<(PathBuf, Option<PathBuf>), Exit> {
    let launch = std::env::current_dir().map_err(|e| failed("the current folder", e))?;
    let expanded = match target.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            let home = compose::home().ok_or_else(|| failed("the home folder", "HOME is not set"))?;
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(target),
    };
    let path = launch.join(expanded);
    if path.exists() {
        let saved = sessions::Session::open(&path)
            .ok()
            .and_then(|s| s.header["cwd"].as_str().map(PathBuf::from));
        return Ok((path, saved));
    }
    if path.extension().is_some_and(|e| e == "jsonl") {
        return Ok((path, None));
    }
    let all = sessions::catalog(&session_roots(cwd)?.catalog)
        .map_err(|e| failed("the saved chats could not be listed", e))?;
    let suffix = format!("_{target}.jsonl");
    let matching = |s: &&sessions::Summary| {
        s.id == target
            || s.path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with(&suffix))
    };
    for here in [true, false] {
        let found: Vec<_> = all
            .iter()
            .filter(|s| !here || s.cwd == cwd)
            .filter(matching)
            .collect();
        match found.as_slice() {
            [] => continue,
            [one] => return Ok((one.path.clone(), Some(PathBuf::from(&one.cwd)))),
            many => {
                let paths: String = many
                    .iter()
                    .map(|s| format!("\n- {}", s.path.display()))
                    .collect();
                return Err(error(&format!(
                    "Session ID is ambiguous: {}{paths}",
                    target.escape_debug()
                )));
            }
        }
    }
    Err(error(&format!(
        "Session not found: {}",
        target.escape_debug()
    )))
}
/// Record what a chat is started with, as the released app does
/// (`agent_session_services.py:606-621`, L1-5): a new chat gets its model and
/// its thinking level before its first message; a reopened one gets the
/// thinking level only when it holds none. A chat is new when this run made
/// its file (`:571-575`), not when its file holds only a header.
fn started_with(
    session: &mut sessions::Session,
    record_model: bool,
    provider: &str,
    model: &str,
    thinking: &str,
) -> std::io::Result<()> {
    if record_model {
        session.append_entry(
            serde_json::json!({"type":"model_change","provider":provider,"modelId":model}),
        )?;
    }
    let level = |e: &Value| e["type"] == "thinking_level_change";
    if !session.entries.iter().any(level) {
        session.append_entry(
            serde_json::json!({"type":"thinking_level_change","thinkingLevel":thinking}),
        )?;
    }
    Ok(())
}
/// The chat's file, opened or made, and whether this call made it.
fn session_file(
    o: &Options<'_>,
    cwd: &str,
    id: &str,
    chosen: Option<&Path>,
) -> Result<Option<(sessions::Session, bool)>, Exit> {
    let open = |file: &Path| {
        let unusable = |e| failed(&format!("the chat file {}", file.display()), e);
        let made = !file.try_exists().map_err(unusable)?;
        if made {
            sessions::Session::create(file, cwd, id)
        } else {
            sessions::Session::open(file)
        }
        .map(|session| Some((session, made)))
        .map_err(unusable)
    };
    if let Some(file) = chosen {
        return open(file);
    }
    if has(o, "--no-session") {
        return Ok(None);
    }
    let root = session_roots(cwd)?.workspace;
    open(&root.join(format!("{id}.jsonl")))
}

/// Resolve the selected path once, before choosing the provider model.
fn resume_path(o: &Options<'_>, cwd: &str) -> Result<PathBuf, Exit> {
        let invalid = || failed("the chat to resume", "no such choice");
        let root = session_roots(cwd)?.workspace;
        let mut all = sessions::catalog(&root)
            .map_err(|e| failed("the saved chats could not be listed", e))?;
        all.retain(|s| s.cwd == cwd);
        all.sort_by_key(|s| std::cmp::Reverse(s.modified));
        if has(o, "--resume") && all.len() > 1 {
            use std::io::Write;
            for (i, s) in all.iter().enumerate() {
                eprintln!("{}. {}", i + 1, s.id.escape_default());
            }
            eprint!("Resume session number: ");
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            std::io::stdin()
                .read_line(&mut answer)
                .map_err(|e| failed("the answer could not be read", e))?;
            let index = answer
                .trim()
                .parse::<usize>()
                .ok()
                .and_then(|n| n.checked_sub(1))
                .ok_or_else(invalid)?;
            Ok(all.get(index).ok_or_else(invalid)?.path.clone())
        } else {
            Ok(all.first()
                .ok_or_else(|| failed("the chat to continue", "this folder has no saved chat"))?
                .path
                .clone())
        }
}
pub fn export(source: &str, dest: Option<&str>) -> Exit {
    let out = dest
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(source).with_extension("html"));
    // Turns waiting in a dead owner's journal belong in the export. Their
    // notices are shown once, so print them whether or not the export works.
    let Ok((session, notices)) = recovery::recovered(Path::new(source)) else {
        return error("Session export failed");
    };
    let notices: String = notices.iter().map(|n| format!("{n}\n")).collect();
    match session.export(&out) {
        Ok(()) => Exit {
            code: 0,
            stdout: format!("{}\n", out.display()),
            stderr: notices,
        },
        Err(_) => Exit {
            stderr: notices + "Session export failed\n",
            ..error("")
        },
    }
}
/// Record a person's word that the turns cut off in a chat were looked at.
pub fn resolve(chat: &str, note: Option<&str>) -> Exit {
    let Ok(done) = recovery::resolve(Path::new(chat), note.unwrap_or_default()) else {
        return error(
            "Nothing was resolved: the chat file or its recovery folder could not be read.",
        );
    };
    let notices: String = done.notices.iter().map(|n| format!("{n}\n")).collect();
    match done.resolved {
        // A turn may be waiting in a folder that could not be worked on now.
        0 if done.waiting => Exit {
            stderr: notices
                + "Nothing was resolved: a recovery folder of this chat is in use or could \
                   not be read, and its record is kept. Run the command again.\n",
            ..error("")
        },
        0 => Exit {
            stderr: notices + "No interrupted turn of this chat is waiting to be resolved.\n",
            ..error("")
        },
        count => Exit {
            code: 0,
            stdout: format!(
                "Resolved {count} interrupted turn{}.\n",
                if count == 1 { "" } else { "s" }
            ),
            stderr: notices,
        },
    }
}
/// A bare launch requires a terminal choice. A saved key never grants a turn.
pub(crate) fn first_run(version: &str) -> Exit {
    use std::io::{IsTerminal, Write};
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        return error("Select --offline --tools echo for local turns.");
    }
    let prompt = |label: &str| -> Option<String> {
        print!("{label} ");
        std::io::stdout().flush().ok()?;
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).ok()?;
        Some(line.trim().to_owned())
    };
    let cancelled = || Exit { code: 0, stdout: String::new(), stderr: String::new() };
    let model;
    let args = match prompt("Choose a session (offline, openai, cancel)").as_deref() {
        Some("offline") => vec!["--offline", "--tools", "echo"],
        Some("openai") => {
            let Some(selected) = prompt("OpenAI model") else { return cancelled() };
            if selected.is_empty() || selected.starts_with('-') || selected.chars().any(char::is_control) {
                return error("Choose a valid model.");
            }
            model = selected;
            if prompt("Allow sending prompts to OpenAI for this session? Type approve to continue.").as_deref() != Some("approve") {
                return cancelled();
            }
            vec!["--provider", "openai", "--model", &model, "--approve", "--no-tools"]
        }
        Some("cancel" | "") | None => return cancelled(),
        _ => return error("Choose offline, openai or cancel."),
    };
    waing_host::cli::main(&args, version, super::dispatch)
}

pub fn launch(mode: Mode, text: String, mut o: Options<'_>) -> Exit {
    const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
    if let Some(level) = flag(&o, "--thinking")
        && !level.is_empty()
        && !LEVELS.contains(&level)
    {
        eprintln!(
            "Warning: Invalid thinking level \"{}\". Valid values: {}",
            level.escape_debug(),
            LEVELS.join(", ")
        );
        // The last occurrence wins. Clearing it must not revive an earlier flag.
        o.flags.retain(|(key, _)| *key != "--thinking");
    }
    start(mode, &text, &o).unwrap_or_else(|exit| exit)
}
/// Why a settled turn failed, in the provider's fixed error text.
/// The messages a finished turn recorded.
fn transcript(handle: &waing_host::Handle, operation: &waing_host::OperationId) -> Option<Vec<Value>> {
    let Ok(waing_host::OperationState::Terminal { result, .. }) = handle.lookup(operation.clone())
    else {
        return None;
    };
    let mut trace: Value = serde_json::from_str(&result).ok()?;
    match trace["transcript"].take() {
        Value::Array(messages) => Some(messages),
        _ => None,
    }
}
fn failure(handle: &waing_host::Handle, operation: &waing_host::OperationId) -> Option<String> {
    let transcript = transcript(handle, operation)?;
    let last = transcript.last()?;
    let reason = last["error_message"].as_str()?;
    (last["stop_reason"] == "error").then(|| reason.escape_debug().to_string())
}
/// The terminal to take over for an interactive session. Pipes, and a terminal
/// that was opened for reading only, keep the line mode.
fn console(mode: &Mode) -> Option<File> {
    #[cfg(unix)]
    {
        use std::{
            io::{IsTerminal, stdin, stdout},
            os::fd::{AsFd, AsRawFd},
        };
        if *mode == Mode::Interactive && stdin().is_terminal() && stdout().is_terminal() {
            // SAFETY: F_GETFL only reads the flags of an open descriptor.
            let flags = unsafe { libc::fcntl(stdin().as_raw_fd(), libc::F_GETFL) };
            if flags & libc::O_ACCMODE == libc::O_RDWR {
                return stdin().as_fd().try_clone_to_owned().ok().map(File::from);
            }
        }
    }
    let _ = mode;
    None
}
/// The same mode again, for a chat opened anew.
fn again(mode: &Mode) -> Mode {
    match mode {
        Mode::Print => Mode::Print,
        Mode::Json => Mode::Json,
        Mode::Rpc => Mode::Rpc,
        Mode::Interactive => Mode::Interactive,
        Mode::Plain => Mode::Plain,
    }
}
fn start(mode: Mode, text: &str, o: &Options<'_>) -> Result<Exit, Exit> {
    let canonical = |path: &Path| {
        path.canonicalize()
            .map_err(|e| failed(&format!("the working folder {}", path.display()), e))
    };
    let text_of = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| failed("the working folder", "its name is not valid UTF-8"))
    };
    let mut cwd = canonical(Path::new(o.cwd.unwrap_or(".")))?;
    let mut chosen = None;
    if !has(o, "--no-session")
        && let Some(target) = flag(o, "--session")
    {
        let (file, saved) = find_session(target, &text_of(&cwd)?)?;
        // Python runs a saved chat in its own folder unless --cwd says otherwise.
        if o.cwd.is_none()
            && let Some(folder) = saved
        {
            if !folder.is_dir() {
                return Err(error(&format!(
                    "session working directory does not exist: {}. Pass --cwd to override it.",
                    folder.display()
                )));
            }
            cwd = canonical(&folder)?;
        }
        chosen = Some(file);
    } else if !has(o, "--no-session") && (has(o, "--continue") || has(o, "--resume")) {
        chosen = Some(resume_path(o, &text_of(&cwd)?)?);
    }
    let logs = crate::logs::Logs::open(o)?;
    // The selected model belongs to this chat. Explicit startup flags take
    // precedence, and resuming another chat discards this chat's selection.
    let mut kept = None;
    let mut prompt = text;
    let choices = Choices::load(o, compose::agent_dir().as_deref(), compose::configured_route(o)?)?;
    let mut reopening = initial_model(o, chosen.as_deref(), &choices);
    let mut selected: Option<String> = None;
    loop {
        match reopening.as_ref().map(|next| &next.change) {
            Some(Change::Model(id)) => selected = Some(id.clone()),
            Some(Change::Resume(model)) => selected = model.clone(),
            Some(Change::Compact) | None => {}
        }
        let options = choices.options(o, selected.as_deref());
        let (exit, next) = chat(again(&mode), prompt, &options, &cwd, chosen.as_deref(),
            &logs, &mut kept, reopening.as_ref(), &choices, selected.as_deref())?;
        let Some(next) = next else { return Ok(exit) };
        prompt = "";
        reopening = Some(next);
    }
}
enum Change {
    Model(String),
    Resume(Option<String>),
    Compact,
}

struct Reopen {
    path: PathBuf,
    header: Value,
    leaf: Option<String>,
    change: Change,
    edited_thinking: Option<String>,
}

impl Reopen {
    fn from_file(file: &sessions::Session, change: Change) -> Self {
        Self {
            path: file.path().to_owned(),
            header: file.header.clone(),
            leaf: file.leaf.clone(),
            edited_thinking: None,
            change,
        }
    }

    fn keeps_features(&self, current: Option<&Path>) -> bool {
        !matches!(self.change, Change::Resume(_)) && current == Some(self.path.as_path())
    }

    fn open(&self) -> Result<sessions::Session, Exit> {
        let file = sessions::Session::open(&self.path)
            .map_err(|e| failed("the selected chat", e))?;
        if file.header != self.header || file.leaf != self.leaf {
            return Err(error("The selected chat changed. Open it again before continuing."));
        }
        Ok(file)
    }
}

/// Follow only the active branch. A newer change to a different provider
/// cannot be skipped to find an older, apparently compatible selection.
fn branch_model(file: &sessions::Session, provider: &str, offered: &[String]) -> Option<String> {
    let mut next = file.leaf.as_deref();
    for row in file.entries.iter().rev() {
        if row["id"].as_str() != Some(next?) {
            continue;
        }
        if row["type"] == "model_change" {
            let id = row["modelId"].as_str()?;
            return (row["provider"] == provider && offered.iter().any(|m| m == id))
                .then(|| id.to_owned());
        }
        next = row["parentId"].as_str();
    }
    None
}

fn initial_model(o: &Options<'_>, path: Option<&Path>, choices: &Choices) -> Option<Reopen> {
    if has(o, "--model") || choices.startup.is_some() || o.offline || o.trust != Some(true) {
        return None;
    }
    let provider = flag(o, "--provider")?;
    if !matches!(provider, "openai" | "amazon-bedrock" | "openai-codex" | "github-copilot") {
        return None;
    }
    let file = sessions::Session::read(path?).ok()?;
    let id = branch_model(&file, provider, &choices.ids)?;
    Some(Reopen::from_file(&file, Change::Resume(Some(id))))
}

/// Open one chat and run it. Returns the file to open next, if any.
fn chat(
    mode: Mode,
    text: &str,
    o: &Options<'_>,
    cwd: &Path,
    chosen: Option<&Path>,
    logs: &crate::logs::Logs,
    kept: &mut Option<(std::sync::Arc<compose::Features>, compose::PolicySource)>,
    reopening: Option<&Reopen>,
    choices: &Choices,
    selected: Option<&str>,
) -> Result<(Exit, Option<Reopen>), Exit> {
    let cwd = cwd.to_path_buf();
    let path = cwd
        .to_str()
        .ok_or_else(|| failed("the working folder", "its name is not valid UTF-8"))?;
    let route = choices.route_for(o, selected)?;
    let switching = reopening.is_some_and(|n| matches!(n.change, Change::Model(_)));
    let previous = kept.as_ref().filter(|_| switching).map(|(_, policy)| policy.clone());
    if previous.as_ref().is_some_and(|policy| !policy.current()) {
        return Err(error("The workspace policy changed. Start a new chat to review it."));
    }
    let reopened = reopening.map(Reopen::open).transpose()?;
    let mut plan = compose::plan(o, &cwd, kept.take(), route.as_ref())?;
    if previous.as_ref().is_some_and(|policy| *policy != plan.policy_source) {
        return Err(error("The workspace policy changed. Start a new chat to review it."));
    }
    logs.guard(plan.secrets.clone());
    let (provider, model, live) = (plan.provider, plan.model, plan.live);
    // A provider model may only read on its own. Effects need a trusted local
    // session, or a live chat whose person approves each one on the terminal.
    let local_effects = o.trust == Some(true) && provider == "local";
    let shell = (local_effects || live) && plan.names.contains(&"bash");
    // A provider chat is under the person's tool policy (the reference's
    // `toolPolicy` setting): what a call may do without anyone being asked,
    // and whether anything is asked at all.
    let (asking, effects) = match live {
        true => plan.policy.clone(),
        false => (policy::Mode::Enforce, automatic(local_effects, shell)),
    };
    let free = effects.clone();
    let mut local_tools = LocalTools::new(&cwd, Policy::new(asking, effects))
        .map_err(|e| failed("the tools of this folder", e))?;
    if shell {
        local_tools = if plan.names.contains(&"process") {
            local_tools.with_managed_shell()
        } else {
            local_tools.with_shell()
        };
    }
    // A file that holds the key is read only with a person's answer.
    if let Some(key) = &plan.secret {
        local_tools = local_tools.with_secret(key);
    }
    local_tools = local_tools.with_protected_keys(plan.protected.clone());
    let seed = crate::bots::nonce().map_err(|e| failed("a chat ID could not be made", e))?;
    let (mut file, fresh) = match reopened {
        Some(file) => (Some(file), false),
        None => match session_file(o, path, &seed, chosen)? {
            Some((file, made)) => (Some(file), made),
            None => (None, false),
        },
    };
    let current = file.as_ref().map(|s| s.path().to_path_buf());
    let journal = match &mut file {
        Some(session) => {
            let (journal, notices) = recovery::begin(session, &seed)
                .map_err(|e| failed("the recovery folder beside the chat file", e))?;
            for notice in notices {
                eprintln!("{notice}");
            }
            Some(journal)
        }
        None => None,
    };
    let thinking = flag(o, "--thinking").unwrap_or("off");
    if let Some(session) = &mut file {
        started_with(session, fresh || switching, provider, model, thinking)
            .map_err(|e| failed("the chat file", e))?;
    }
    let id = file
        .as_ref()
        .and_then(|s| s.header["id"].as_str())
        .unwrap_or(&seed)
        .to_owned();
    plan.client.bind_session(&id);
    let mut parameters=params::Parameters::load(o,file.as_ref())?;
    if let Some(level) = reopening.and_then(|next| next.edited_thinking.as_ref()) {
        parameters.thinking = level.clone();
        parameters.edited_thinking = true;
    }
    let history = file
        .as_ref()
        .map(|s| s.history())
        .transpose()
        .map_err(|e| failed("the saved chat could not be read", e))?
        .unwrap_or_default();
    let state = SessionState {
        session_id: id.clone(),
        cwd: path.into(),
        provider: provider.into(),
        model: model.into(),
        thinking: parameters.thinking.clone(),
        count: 0,
    };
    let sdk = match &journal {
        Some(journal) => Sdk::persistent(journal.path(), recovery::config()),
        None => Sdk::local(recovery::config()),
    }
    .map_err(|e| failed("the recovery journal", self::sdk(e)))?;
    let key = recovery::key(&id).map_err(|e| failed("the chat ID", self::sdk(e)))?;
    let session = sdk
        .local_session(SessionSpec::Create(key.clone()))
        .map_err(|e| failed("the session could not be started", self::sdk(e)))?;
    let handle = session.automation_handle();
    // The CLI rebuilds its session on branch changes. Bind this run to
    // the selected starting leaf and workspace, never to model input.
    use runtime::constraints::{Binding, Boundary};
    let branch = file
        .as_ref()
        .and_then(|s| s.leaf.clone())
        .unwrap_or_else(|| seed.clone());
    let scope = plan.policy_source.scope(key.clone(), branch, &seed);
    let load = |_: Boundary<'_>| plan.policy_source.snapshot(&scope);
    let terminal = console(&mode);
    let approvals = std::sync::Arc::new(Approvals::default());
    // Only the full-screen console can show a panel. Elsewhere a live chat
    // refuses what needs approval and says so, as other modes do.
    let panels = cfg!(all(
        any(target_os = "macos", target_os = "linux"),
        any(target_arch = "aarch64", target_arch = "x86_64")
    ));
    let ask = match &terminal {
        Some(_) if live && panels => Some(std::sync::Arc::new(Ask {
            approvals: approvals.clone(),
            owner: sdk.owner(),
            key,
            epoch: session.epoch(),
            handle: handle.clone(),
            operation: Mutex::default(),
            root: cwd.clone(),
            line: Mutex::default(),
        })),
        _ => None,
    };
    // A child session's questions come to the same panel while this chat
    // runs (Python: the child shares the parent's approval broker,
    // `session_subagents.py:601-604`). Taken away when this run ends.
    let lease = session.tool_lease().map_err(|e| failed("the session's tools", self::sdk(e)))?;
    let _asking = ask.clone().map(|ask| {
        plan.panel.open(lease.clone(), std::sync::Arc::new(move |call, fingerprint, child, guarded| {
            ask.ask(call, fingerprint, child_effects(call), Some(child), guarded)
        }))
    });
    let tools = Allowed {
        dispatch_attempts: AtomicUsize::new(0),
        active_executions: AtomicUsize::new(0),
        read_progress: mode == Mode::Rpc && plan.read_progress(),
        read_abort_window_ms: std::sync::atomic::AtomicU64::new(plan.read_abort_window_ms()),
        active_reads: AtomicUsize::new(0),
        lease,
        local: local_tools,
        offered: &|| plan.offered(),
        strict: live,
        features: &plan.features,
        chat: compose::Chat {
            id: &id,
            file: current.as_deref(),
            cwd: &cwd,
            secret: plan.secret.as_deref(),
            child: &plan.child,
            bound: &plan.bound,
            held: [&plan.secrets, &plan.protected],
        },
        automatic: free,
        unasked: asking != policy::Mode::Enforce,
        ask,
        report: live,
        refused: AtomicBool::new(false),
        secrets: plan.secrets.clone(),
    };
    // The one owner decides before every model call and once after each run.
    let process_context = plan.features.tool("process").map(|(feature, _)| (feature, id.as_str()));
    let resolve = |history: &[waing_host::contracts::Message]| {
        process_context.map_or_else(Vec::new, |(feature, app)| feature.checkpoint_processes(app, history))
    };
    let (max_retries, retry_delay_ms) = plan.retry;
    // The file, and finished operations it does not hold yet.
    let store: Store = Mutex::new((file, vec![]));
    let flush = || save(&store, handle);
    // The running turn is saved as it goes: each message when it ends.
    // Each turn leaves in the journal which rows of the chat its run knew.
    let progress = Mutex::new(match &journal {
        Some(journal) => recovery::Progress::beside(journal.path()),
        None => recovery::Progress::default(),
    });
    let saver = |event: &waing_host::r#loop::LoopEvent| {
        if let (Ok(mut store), Ok(mut progress)) = (store.lock(), progress.lock())
            && let Some(file) = &mut store.0
        {
            progress.observe(file, event);
        }
    };
    let owner = Chat {
        activity: (mode == Mode::Rpc && plan.tool_activity()).then_some(&tools),
        policy: &plan.policy_source,
        terminal: matches!(mode, Mode::Interactive | Mode::Plain),
        cwd: path,
        current: current.clone(),
        offered: Mutex::default(),
        reopen: Mutex::default(),
        selectable: (live && current.is_some() && matches!(mode, Mode::Interactive | Mode::Rpc)).then_some(choices),
        store: &store,
        handle,
        summarizer: plan.summarizer.as_ref(),
        process_context,
        secrets: &plan.secrets,
        cancel: AtomicBool::new(false),
        provider,
        model,
        parameters:Mutex::new(parameters),
    };
    let checkpoint = match &plan.compactor {
        Some(compose::Client::Live(client)) => Some(CheckpointClient {
            client,
            parameters: &owner.parameters,
        }),
        _ => None,
    };
    let compaction = plan
        .compaction(current.is_some(), checkpoint.as_ref().map(|c| c as &dyn runtime::Model))
        .map(|owner| owner.with_process_context(&resolve));
    let printing = mode == Mode::Print;
    let app = NativeSession::observed_with_tool_policy(state, handle, |req, started, observe, inbox, without_tools| {
        let (effective,level)={
            let params=owner.parameters.lock().map_err(|_|Error::Unavailable)?;
            (params.effective(),params.thinking.clone())
        };
        if let compose::Client::Live(live) = &plan.client {
            live.set_worker_output(effective.get("max_tokens").and_then(serde_json::Value::as_u64));
        }
        let adjusted=if effective.is_empty() { None } else {
            match &plan.client {
                compose::Client::Live(live)=>Some(compose::Client::Live(live.clone().with_generation(effective.storage()))),
                compose::Client::OpenAi(api)=>Some(compose::Client::OpenAi(api.clone()
                    .with_generation_params(effective.storage()).map_err(|_|Error::Unavailable)?)),
                compose::Client::Local(_)=>None,
            }
        };
        let selected=adjusted.as_ref().unwrap_or(&plan.client);
        // Profile loopback clients hold their own static schema. Live clients
        // read the scoped offer below when preparing each provider request.
        let restricted;
        let selected = if without_tools && let compose::Client::OpenAi(api) = selected {
            restricted = compose::Client::OpenAi(api.clone().local_schema(vec![])?);
            &restricted
        } else {
            selected
        };
        let rpc=match selected {
            compose::Client::Live(client) if mode==Mode::Rpc && provider=="openai" && route.is_none() =>
                Some(crate::features::credentials::model::Rpc(client)),
            _=>None,
        };
        let model_client:&dyn runtime::Model=match &rpc {
            Some(rpc)=>rpc,
            None=>selected.model(),
        };
        let thinking=match selected {
            compose::Client::Live(client)=>client.thinking(&level),
            _=>None,
        };
        let mut request = req;
        // Save earlier turns before spending on another one.
        flush()?;
        let operation = request.operation.clone();
        progress
            .lock()
            .map_err(|_| Error::Unavailable)?
            .begin(&operation);
        // Dropped when this turn is over, however it ends: the chat's own
        // tools are back (Python restores in `finally`).
        let mut offer = None;
        let mut logged = None;
        if let waing_host::Turn::Prompt { text, .. } = &mut request.turn {
            // A denied expansion must never reach history as user text.
            if !plan.policy_source.current() {
                return Err(Error::Unavailable);
            }
            // The logs have the line as it was typed, as in Python.
            logged = Some(logs.begin(text, provider, model));
            // An installed prompt or skill named on the line is sent as its
            // text, read now, so a reload is in effect from the next line.
            offer = Some(if without_tools {
                plan.begin_without_tools()
            } else {
                if let Some(expanded) = plan.expand(text) {
                    *text = expanded;
                }
                plan.begin(text)
            });
        } else if without_tools {
            return Err(Error::Invalid);
        }
        if !plan.policy_source.current() {
            if let Some(turn) = logged {
                logs.end(turn, None);
            }
            return Err(Error::Unavailable);
        }
        let asking = tools.ask.as_ref().map(|a| &a.operation);
        if let Some(slot) = asking {
            *slot.lock().map_err(|_| Error::Unavailable)? = Some(operation.clone());
        }
        // The output sides get each event of the loop when it happens.
        let mut driver = runtime::Driver::new(model_client, &tools);
        driver.constraints = Some(Binding {
            scope: &scope,
            load: &load,
            reserved_tokens: 0,
        });
        driver.inbox = inbox;
        driver.thinking = thinking;
        driver.compaction = compaction.as_ref();
        driver.allow_images = plan.images;
        driver.history = history.clone();
        driver.max_retries = max_retries;
        driver.retry_delay_ms = retry_delay_ms;
        driver.on_event = Some(&saver);
        let outcome = session.run_observed(&driver, request, started, observe);
        drop(offer);
        if let Some(slot) = asking {
            *slot.lock().map_err(|_| Error::Unavailable)? = None;
        }
        if printing && let Some(reason) = failure(handle, &operation) {
            eprintln!("Error: {reason}");
        }
        if let Some(turn) = logged {
            let transcript = transcript(handle, &operation);
            logs.end(turn, transcript.as_deref());
        }
        store
            .lock()
            .map_err(|_| Error::Unavailable)?
            .1
            .push(operation);
        let saved = flush();
        outcome.and_then(|receipt| saved.map(|()| receipt))
    })
    .with_history(history.clone())
    .with_retries(max_retries, retry_delay_ms)
    .with_bots(|| crate::bots::names().map_err(|_| automation::SessionError))
    .with_approvals(&approvals)
    .with_controls(&owner);
    let extensions = plan.extensions();
    let app = match &extensions {
        Some(extensions) => app.with_extensions(extensions),
        None => app,
    };
    let code = match terminal {
        #[cfg(all(
            any(target_os = "macos", target_os = "linux"),
            any(target_arch = "aarch64", target_arch = "x86_64")
        ))]
        Some(terminal) => {
            logs.ready(provider, model, &id, current.as_deref());
            automation::run_terminal_with(&app, &terminal, &plan.display)
        }
        #[cfg(unix)]
        _ if mode == Mode::Rpc => automation::run_rpc_stdio(&app),
        _ => automation::run_mode(
            &app,
            again(&mode),
            text,
            o,
            std::io::stdin().lock(),
            std::io::stdout(),
        ),
    }
    .map_err(|e| failed("the chat stopped", e))?;
    // Only a run the person ended to switch or compact opens the chat again;
    // a signal or a lost terminal ends the program.
    let mut next = owner
        .reopen
        .lock()
        .ok()
        .and_then(|mut r| r.take())
        .filter(|_| code == 0);
    if let Some(reopen) = next.as_mut().filter(|n| n.keeps_features(current.as_deref())) {
        let params = owner.parameters.lock().map_err(|_| error("Chat parameters unavailable."))?;
        if params.edited_thinking {
            reopen.edited_thinking = Some(params.thinking.clone());
        }
        // Keep this chat's job handles and protected values. compose::plan
        // still rebuilds the client, packages, bindings and child model.
        *kept = Some((plan.features.clone(), plan.policy_source.clone()));
    }
    if code == 0 && next.is_none() {
        // The person left the chat; a refused call does not change that.
        logs.shutdown();
    }
    // A refusal means the work was not done, even if the model answered.
    let code = match code {
        0 if tools.refused.load(Ordering::SeqCst) => 1,
        code => code,
    };
    if let Some(journal) = journal
        && flush().is_ok()
        && recovery::settled(handle) == Ok(true)
    {
        // A journal left here only repeats what the file already holds. One
        // with a turn that never settled stays for the next opening.
        let _ = journal.retire();
    }
    Ok((
        Exit {
            code,
            stdout: String::new(),
            stderr: String::new(),
        },
        next,
    ))
}
/// The saved chat, and finished operations it does not hold yet.
type Store = Mutex<(Option<sessions::Session>, Vec<OperationId>)>;
/// Write finished turns to the file.
fn save(store: &Store, handle: &Handle) -> Result<(), Error> {
    let mut store = store.lock().map_err(|_| Error::Unavailable)?;
    let (file, finished) = &mut *store;
    match file {
        Some(log) => recovery::flush(log, handle, finished),
        None => Ok(finished.clear()),
    }
}
/// What a person can do from inside a live chat. Switching to another saved
/// chat, or compacting this one, ends the run; the chat is then opened again
/// from its file, exactly as `--session` would open it.
struct Chat<'a> {
    activity: Option<&'a Allowed<'a>>,
    policy: &'a compose::PolicySource,
    /// A terminal chat, including the line reader. Only the full-screen
    /// console gets an approval broker. Session selection also works on stdin.
    terminal: bool,
    cwd: &'a str,
    /// The open file, if the chat is saved.
    current: Option<PathBuf>,
    /// The /resume choices and the file each opens.
    offered: Mutex<Vec<(String, PathBuf)>>,
    /// The file to open once this run ends.
    reopen: Mutex<Option<Reopen>>,
    selectable: Option<&'a Choices>,
    store: &'a Store,
    handle: &'a Handle,
    /// The live client without tools or instructions, for summaries.
    summarizer: Option<&'a compose::Client>,
    process_context: Option<(&'a dyn compose::Feature, &'a str)>,
    secrets: &'a compose::Secrets,
    /// Set to stop a running compaction.
    cancel: AtomicBool,
    provider: &'a str,
    model: &'a str,
    parameters:Mutex<params::Parameters>,
}
impl automation::Controls for Chat<'_> {
    fn tool_activity(&self) -> automation::Reply<Option<automation::ToolActivity>> {
        let Some(tools) = self.activity else {
            return Ok(None);
        };
        Ok(Some(automation::ToolActivity {
            dispatch_attempts: tools.dispatch_attempts.load(Ordering::SeqCst),
            active_executions: tools.active_executions.load(Ordering::SeqCst),
            unspent_local_calls: tools.local.unspent_call_count().map_err(|_| automation::SessionError)?,
        }))
    }

    fn configure(&self, ui: &mut interactive::Session) {
        ui.supported.push("bots".into());
        ui.bot_page = Some(crate::bots::read_page);
        ui.switchable = self.terminal;
        if !self.terminal {
            return;
        }
        if let Some(choices) = self.selectable {
            choices.configure(ui);
        }
        ui.set_path_completion_directory(Path::new(self.cwd));
        ui.supported.extend(["resume","params","theme","trust"].map(str::to_owned));
        if self.current.is_some() && self.summarizer.is_some() {
            ui.supported.push("compact".into());
        }
        let offered = self.saved_chats();
        ui.sessions = offered.iter().map(|(label, _)| label.clone()).collect();
        if let Ok(mut list) = self.offered.lock() {
            *list = offered;
        }
    }
    fn set_model(&self, provider: &str, id: &str) -> automation::Reply<bool> {
        if provider != self.provider {
            return Ok(false);
        }
        if id == self.model {
            return Ok(true);
        }
        if self.current.is_none() || !self.selectable.is_some_and(|c| c.ids.iter().any(|s| s == id))
            || !self.policy.current()
            || save(self.store, self.handle).is_err()
            || recovery::settled(self.handle) != Ok(true)
        {
            return Ok(false);
        }
        let change = {
            let store = self.store.lock().map_err(|_| automation::SessionError)?;
            let Some(file) = &store.0 else {return Ok(false)};
            Reopen::from_file(file, Change::Model(id.to_owned()))
        };
        let mut next = self.reopen.lock().map_err(|_| automation::SessionError)?;
        if next.is_some() {
            return Ok(false);
        }
        *next = Some(change);
        Ok(true)
    }
    fn set_thinking(&self, level: &str) -> automation::Reply<String> {
        self.change_thinking(level)
    }
    fn trust_panel(&self)->automation::Reply<interactive::Panel> {
        self.policy.trust_panel().map_err(|_|automation::SessionError)
    }
    fn save_trust(&self,panel:&interactive::Panel,index:usize)->automation::Reply<()> {
        if recovery::settled(self.handle)!=Ok(true) { return Err(automation::SessionError); }
        self.policy.save_trust(panel,index).map_err(|_|automation::SessionError)
    }
    fn select_theme(&self,name:&str) -> automation::Reply<()> {
        compose::theme::select(name).map_err(|_|automation::SessionError)
    }
    fn action(&self, action: interactive::Action) -> automation::Reply<String> {
        use interactive::Action;
        match action {
            Action::Resume(label) if self.terminal => Ok(self.resume(&label)),
            Action::Compact { focus, deep }
                if self.terminal && self.summarizer.is_some() && self.current.is_some() =>
            {
                self.cancel.store(false, Ordering::SeqCst);
                Ok(match self.compact_now(focus.as_deref(), deep, &self.cancel) {
                    Ok(status) => status.text(),
                    Err(message) => message,
                })
            }
            Action::Params { name,value,reset } => self.parameters(name.as_deref(),value.as_deref(),reset),
            Action::Theme(Some(name)) => Ok(match self.select_theme(&name) {
                Ok(())=>format!("Theme selected: {name}"),
                Err(_)=>"Theme unchanged. Could not save personal settings.".into(),
            }),
            Action::Theme(None) => Ok("Theme unchanged.".into()),
            // Only the terminal authentication bridge may collect secrets or
            // start OAuth. Other interactive transports retain the hold.
            Action::Auth(_, _) => Ok("Authentication requires the live terminal credential dialog.".into()),
            Action::Bot(request) => Ok(crate::bots::act(&request)),
            _ => Err(automation::SessionError),
        }
    }
    fn compact_cancellable(
        &self,
        focus: Option<&str>,
        deep: bool,
        cancel: &AtomicBool,
    ) -> automation::Reply<Value> {
        // Run owns this signal for its whole lifetime. Never reset it here.
        let mut status = self
            .compact_now(focus, deep, cancel)
            .map_err(|_| automation::SessionError)?;
        if status.compressed {
            // Python returns the restored context including persisted row metadata.
            let store = self.store.lock().map_err(|_| automation::SessionError)?;
            status.messages = store
                .0
                .as_ref()
                .ok_or(automation::SessionError)?
                .history()
                .map_err(|_| automation::SessionError)?;
        }
        let value = serde_json::to_value(status).map_err(|_| automation::SessionError)?;
        let keys = compose::known(self.secrets);
        let secrets: Vec<_> = keys.iter().map(String::as_str).collect();
        Ok(waing_host::contracts::values::redact(&value, &secrets))
    }
    fn bot_settings(&self) -> automation::Reply<Vec<interactive::Setting>> {
        crate::bots::settings().map_err(|_| automation::SessionError)
    }
    fn interrupt(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
    fn reopening(&self) -> bool {
        self.reopen.lock().is_ok_and(|r| r.is_some())
    }
}
impl Chat<'_> {
    /// This folder's saved chats, newest first, without the open one, each
    /// labelled as Python labels it.
    fn saved_chats(&self) -> Vec<(String, PathBuf)> {
        let Ok(roots) = session_roots(self.cwd) else {
            return vec![];
        };
        let mut all = sessions::catalog(&roots.workspace).unwrap_or_default();
        all.retain(|s| s.cwd == self.cwd);
        all.sort_by_key(|s| std::cmp::Reverse(s.modified));
        let open = self.current.as_ref().and_then(|p| p.canonicalize().ok());
        all.into_iter()
            .filter(|s| s.path.canonicalize().ok() != open)
            .map(|s| {
                let title = s
                    .name
                    .clone()
                    .filter(|n| !n.is_empty())
                    .or_else(|| Some(s.preview.clone()).filter(|p| !p.is_empty()))
                    .unwrap_or_else(|| "(empty session)".into());
                let model = s
                    .model
                    .as_deref()
                    .map(|m| format!(" | {m}"))
                    .unwrap_or_default();
                let file = s
                    .path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let id: String = s.id.chars().take(8).collect();
                (
                    format!("{title} | {} | {id}{model} | {file}", s.cwd),
                    s.path,
                )
            })
            .collect()
    }
    fn resume(&self, label: &str) -> String {
        let chosen = self.offered.lock().ok().and_then(|list| {
            list.iter()
                .find(|(l, _)| l == label)
                .map(|(_, path)| path.clone())
        });
        let Some(path) = chosen else {
            return "Session switch failed: that chat is no longer offered".into();
        };
        let file = match sessions::Session::read(&path) {
            Ok(s) if s.header["cwd"] == self.cwd => s,
            Ok(_) => return "Session switch failed: the saved workspace changed".into(),
            Err(_) => return "Session switch failed: the chat could not be opened".into(),
        };
        let id = file.header["id"].as_str().unwrap_or_default();
        let model = self.selectable.and_then(|c| branch_model(&file, self.provider, &c.ids));
        // Finished turns stay in this chat's file before it closes.
        if save(self.store, self.handle).is_err() {
            return "Session switch failed: this chat could not be saved".into();
        }
        if let Ok(mut next) = self.reopen.lock() {
            *next = Some(Reopen::from_file(&file, Change::Resume(model)));
        } else {
            return "Session switch failed: the chat could not be opened".into();
        }
        format!("Resumed session: {}", id.escape_debug())
    }
    /// Python's manual compaction: summarize the older turns, keep the
    /// recent ones, append one compaction row and keep every earlier row.
    fn compact_now(
        &self,
        focus: Option<&str>,
        deep: bool,
        cancel: &AtomicBool,
    ) -> Result<ManualStatus, String> {
        use waing_host::{
            compaction::{self, Entry, Failure, Summaries},
            context::estimate,
        };
        let Some(compose::Client::Live(client)) = self.summarizer else {
            return Err("Command unavailable in this session".into());
        };
        let failed = |why: &str| {
            Err(format!(
                "Compression failed: {why}\n⚠️ Compression failed: {why}. No messages were dropped — conversation continues unchanged. Run /compress to retry."
            ))
        };
        if cancel.load(Ordering::SeqCst) {
            return failed("cancelled");
        }
        if save(self.store, self.handle).is_err() {
            return failed("the chat could not be saved");
        }
        let entries = {
            let Ok(store) = self.store.lock() else {
                return failed("the chat could not be read");
            };
            match store.0.as_ref().map(sessions::Session::history_entries) {
                Some(Ok(entries)) => entries,
                _ => return failed("the chat could not be read"),
            }
        };
        let rows: Vec<Entry> = entries
            .into_iter()
            .map(|(id, message)| Entry { id, message })
            .collect();
        let size = |messages: &[waing_host::contracts::Message]| -> usize {
            compaction::provider_history(messages)
                .iter()
                .map(estimate)
                .sum()
        };
        let before: Vec<_> = rows.iter().map(|e| e.message.clone()).collect();
        let before_tokens = size(&before);
        let mut status = ManualStatus {
            focus: focus.map(str::to_owned),
            deep,
            tokens_before: before_tokens,
            compression_passes: 1,
            noop: true,
            headline: format!("No changes from compression: {} messages", before.len()),
            token_line: format!(
                "Approx request size: ~{} tokens (unchanged)",
                grouped(before_tokens)
            ),
            messages: before,
            ..Default::default()
        };
        // Use one snapshot for the capacity check and every pass of this checkpoint.
        let limit = self.parameters.lock().map_err(|_| "Parameters unavailable".to_owned())?
            .effective().get("max_tokens").and_then(serde_json::Value::as_u64);
        let active = checkpoint_model(
            compose::catalog_entry(compose::agent_dir().as_deref(), self.provider, self.model),
            limit,
        );
        let summarizer = match limit {
            Some(_) => client.clone().with_generation(serde_json::json!({"max_tokens": active.max_tokens})),
            None => client.clone(),
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let summaries = Summaries {
            active: &active,
            auxiliary: None,
            date: &compose::today(),
            now,
        };
        let passes = ManualPasses {
            policy: self.policy,
            refused: AtomicBool::new(false),
            model: &summarizer,
            candidate: AtomicBool::new(false),
            repair: AtomicBool::new(false),
        };
        let result = if deep {
            summaries.generate_deep(&passes, &rows, focus, cancel)
        } else {
            summaries
                .generate_manual(&passes, &rows, focus, cancel)
                .map_err(Into::into)
        };
        if passes.refused.load(Ordering::Relaxed) || !self.policy.current() {
            return Ok(status.policy_refused());
        }
        let mut checkpoint = match result {
            Ok(c) => c,
            Err(error) if error.failure == Failure::Cancelled => return failed("cancelled"),
            Err(error) if deep => {
                let note = match error.warning.as_deref() {
                    Some("unanswered_user") => {
                        "Deep checkpoint refused because the latest user message has no completed answer."
                    }
                    Some("aborted_assistant") => {
                        "Deep checkpoint refused because the latest assistant response was aborted."
                    }
                    Some("errored_assistant") => {
                        "Deep checkpoint refused because the latest assistant response failed."
                    }
                    Some("unmatched_tool_call") => {
                        "Deep checkpoint refused because a tool call is unfinished."
                    }
                    Some("unfinished_tool_turn") => {
                        "Deep checkpoint refused because the latest tool turn has no final assistant response."
                    }
                    Some("secret_present") => {
                        "Deep checkpoint validation rejected secret-shaped output; the original context was preserved."
                    }
                    Some("reasoning_present") => {
                        "Deep checkpoint validation rejected reasoning output; the original context was preserved."
                    }
                    Some("invalid_structure") => {
                        "Deep checkpoint validation rejected an invalid handoff; the original context was preserved."
                    }
                    Some("over_budget") => {
                        "Deep checkpoint remained over its absolute budget; the original context was preserved."
                    }
                    _ if error.failure == Failure::InsufficientReduction => {
                        "Deep checkpoint was skipped because it would not materially reduce context."
                    }
                    _ if error.failure == Failure::Capacity => {
                        "Deep checkpoint refused because the summarizer cannot fit the checkpoint source. Run normal /compact first."
                    }
                    _ => "Deep checkpoint refused; the original context was preserved.",
                };
                status.tokens_before = status.messages.iter().map(estimate).sum();
                status.headline = "Deep checkpoint made no changes".into();
                status.token_line = format!(
                    "Approx request size: ~{} tokens (unchanged)",
                    grouped(status.tokens_before)
                );
                status.note = Some(note);
                status.warning = error
                    .warning
                    .map(|reason| format!("Deep checkpoint failed: {reason}"));
                let repaired = passes.repair.load(Ordering::Relaxed);
                status.deep_stop_reason = Some(match error.failure {
                    Failure::UnsafeBoundary => "unsafe_boundary",
                    Failure::InsufficientReduction => "insufficient_reduction",
                    Failure::Capacity => "summarizer_capacity",
                    Failure::Validation => "validation_failed",
                    _ if repaired => "repair_failed",
                    _ => "summary_failed",
                });
                status.compression_passes += u64::from(repaired);
                status.target_tokens = Some(if repaired { 4096 } else { 2048 });
                return Ok(status);
            }
            Err(error) => match error.failure {
                Failure::InsufficientReduction => {
                    status.note = Some("No compactable history; recent context is protected.");
                    return Ok(status);
                }
                Failure::Unavailable(why) | Failure::Access(why) => return failed(&why),
                _ => return failed("the summary could not be made"),
            },
        };
        if let Some((feature, app)) = self.process_context {
            checkpoint.attach_processes(feature.checkpoint_processes(app, &status.messages));
        }
        let saved_cut = rows
            .iter()
            .position(|e| e.id == checkpoint.first_kept_entry_id)
            .unwrap_or(rows.len());
        let kept = &rows[saved_cut..];
        let row = serde_json::json!({
            "type": "compaction",
            "summary": checkpoint.summary,
            "firstKeptEntryId": checkpoint.first_kept_entry_id,
            "tokensBefore": checkpoint.tokens_before,
            "details": checkpoint.details,
        });
        let mut after: Vec<waing_host::contracts::Message> =
            match serde_json::from_value(serde_json::json!({
                "role": "compactionSummary",
                "summary": row["summary"],
                "details": row["details"],
            })) {
                Ok(m) => vec![m],
                Err(_) => return failed("the summary could not be read"),
            };
        after.extend(kept.iter().map(|e| e.message.clone()));
        let after_tokens = size(&after);
        if !deep && after_tokens > before_tokens {
            status.note = Some(
                "Compression skipped because the generated summary would increase context size.",
            );
            return Ok(status);
        }
        let reopen = {
            let Ok(mut store) = self.store.lock() else {
                return failed("the chat could not be saved");
            };
            // Only if the chat still opens with the rows the summary was
            // made from: another program may have written meanwhile.
            let context: Vec<String> = rows.iter().map(|e| e.id.clone()).collect();
            if cancel.load(Ordering::SeqCst) {
                return failed("cancelled");
            }
            let mut refused = false;
            let appended = store.0.as_mut().map(|s| {
                s.append_compaction_guarded(row.clone(), &context, || {
                    refused = !self.policy.current();
                    if refused || cancel.load(Ordering::SeqCst) {
                        return Err(std::io::ErrorKind::PermissionDenied.into());
                    }
                    Ok(())
                })
            });
            if refused {
                return Ok(status.policy_refused());
            }
            if matches!(appended, Some(Err(_))) && cancel.load(Ordering::SeqCst) {
                return failed("cancelled");
            }
            if !matches!(appended, Some(Ok(_))) {
                return failed("the chat could not be saved");
            }
            store.0.as_ref().map(|file| Reopen::from_file(file, Change::Compact))
        };
        if let Ok(mut next) = self.reopen.lock() {
            *next = reopen;
        }
        status.compressed = true;
        status.noop = false;
        status.tokens_before = checkpoint.tokens_before;
        status.first_kept_entry_id = Some(checkpoint.first_kept_entry_id);
        status.summary = Some(checkpoint.summary);
        let details = checkpoint.details;
        if deep {
            let repairs = details["repairCount"].as_u64().unwrap_or_default();
            status.compression_passes += repairs;
            status.deep_stop_reason = Some("target_reached");
            status.target_tokens = details["targetTokens"].as_u64();
            status.headline = format!(
                "Deep checkpoint: {} → {} messages",
                status.messages.len(),
                after.len()
            );
            status.token_line = format!(
                "Approx request size: ~{} → ~{} tokens",
                grouped(checkpoint.tokens_before),
                grouped(details["handoffTokens"].as_u64().unwrap_or_default() as usize)
            );
            status.note = Some(if repairs == 1 {
                "Created one bounded generational handoff with no retained raw suffix. One repair pass was used."
            } else {
                "Created one bounded generational handoff with no retained raw suffix."
            });
        } else {
            // app.py builds this manual summarizer from the chat model.
            let route = format!("{}/{}", active.provider, active.id);
            status.summary_model_requested = Value::String(route.clone());
            if details["summaryFallback"] != true {
                status.summary_model_used = Value::String(route);
            }
            status.summary_model_error = details["lastSummaryError"].clone();
            // Python reports tail_start before mapping it to a saved entry ID.
            // Replay uses provider_history to omit excluded shell rows.
            status.first_kept_message_index =
                Some(compaction::provider_history(&status.messages[..saved_cut]).len());
            status.headline = format!(
                "Compressed: {} → {} messages",
                status.messages.len(),
                after.len()
            );
            status.token_line = format!(
                "Approx request size: ~{} → ~{} tokens",
                grouped(before_tokens),
                grouped(after_tokens)
            );
            if details["summaryFallback"] == true {
                let why = details["lastSummaryError"]
                    .as_str()
                    .unwrap_or("unknown error");
                status.warning = Some(format!(
                    "⚠️ Compression summary failed: {why}. Inserted a fallback context marker."
                ));
            }
        }
        status.details = details;
        status.messages = after;
        Ok(status)
    }
}

fn checkpoint_model(
    mut model: waing_host::models::Model,
    limit: Option<u64>,
) -> waing_host::models::Model {
    if let Some(limit) = limit {
        model.max_tokens = match model.max_tokens {
            0 => limit,
            ceiling => ceiling.min(limit),
        };
    }
    model
}

/// Use the dedicated tool-free client. Only the output ceiling follows
/// session edits. Chat stop strings could truncate a valid checkpoint.
struct CheckpointClient<'a> {
    client: &'a crate::features::credentials::model::Live,
    parameters: &'a Mutex<params::Parameters>,
}

impl runtime::Model for CheckpointClient<'_> {
    fn respond(
        &self,
        history: &[waing_host::contracts::Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> waing_host::r#loop::Response {
        let limit = match self.parameters.lock() {
            Ok(params) => params.effective().get("max_tokens").cloned(),
            Err(_) => return runtime::constraints::Unavailable.response(),
        };
        match limit {
            Some(limit) => self.client.clone()
                .with_generation(serde_json::json!({"max_tokens": limit}))
                .respond(history, abort, emit),
            None => self.client.respond(history, abort, emit),
        }
    }
}

/// DeepFailure does not carry the repair count. Observe the transition to a
/// second pass without retaining the draft or counting a truncated stream retry.
struct ManualPasses<'a> {
    policy: &'a compose::PolicySource,
    refused: AtomicBool,
    model: &'a dyn runtime::Model,
    candidate: AtomicBool,
    repair: AtomicBool,
}
impl runtime::Model for ManualPasses<'_> {
    fn respond(
        &self,
        history: &[waing_host::contracts::Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> waing_host::r#loop::Response {
        if self.refused.load(Ordering::Relaxed) || !self.policy.current() {
            self.refused.store(true, Ordering::Relaxed);
            return runtime::constraints::Unavailable.response();
        }
        self.model.respond(history, abort, emit)
    }

    fn summarize(
        &self,
        call: &waing_host::compaction::Call<'_>,
    ) -> waing_host::r#loop::Response {
        if self.refused.load(Ordering::Relaxed) || !self.policy.current() {
            self.refused.store(true, Ordering::Relaxed);
            return runtime::constraints::Unavailable.response();
        }
        if self.candidate.load(Ordering::Relaxed) {
            self.repair.store(true, Ordering::Relaxed);
        }
        let response = self.model.summarize(call);
        if response.events.last() == Some(&"done") {
            self.candidate.store(true, Ordering::Relaxed);
        }
        response
    }
}

/// The terminal and RPC report the same manual operation (timing.py, ManualCompressionStatus).
#[derive(Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct ManualStatus {
    messages: Vec<waing_host::contracts::Message>,
    compressed: bool,
    noop: bool,
    headline: String,
    token_line: String,
    note: Option<&'static str>,
    focus: Option<String>,
    warning: Option<String>,
    info: Option<String>,
    summary: Option<String>,
    details: Value,
    tokens_before: usize,
    first_kept_message_index: Option<usize>,
    first_kept_entry_id: Option<String>,
    summary_model_requested: Value,
    summary_model_used: Value,
    summary_model_fallback: bool,
    summary_model_error: Value,
    summary_model_dedicated: bool,
    deep: bool,
    compression_passes: u64,
    deep_stop_reason: Option<&'static str>,
    target_tokens: Option<u64>,
}

impl ManualStatus {
    fn policy_refused(mut self) -> Self {
        self.messages.clear();
        self.note = Some("Mandatory constraints unavailable. Reopen the chat.");
        self
    }

    fn text(&self) -> String {
        [
            Some(self.headline.as_str()),
            Some(self.token_line.as_str()),
            self.note,
            self.warning.as_deref(),
            self.info.as_deref(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join("\n")
    }
}
/// A count with thousands separators, as Python's `{:,}` writes it.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}
#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn deep_checkpoint_reserves_the_requested_output() {
        let mut model = waing_host::models::Model::new("amazon-bedrock", "global.xai.grok-4.7");
        model.context_window = 500_000;
        model.max_tokens = 500_000;
        assert_eq!(checkpoint_model(model.clone(), None).max_tokens, 500_000);
        let capped = checkpoint_model(model, Some(2048));
        assert_eq!(capped.context_window, 500_000);
        assert_eq!(capped.max_tokens, 2048);
        assert_eq!(checkpoint_model(capped.clone(), Some(8192)).max_tokens, 2048);
        let mut unknown = capped;
        unknown.max_tokens = 0;
        assert_eq!(checkpoint_model(unknown, Some(1024)).max_tokens, 1024);
    }

    fn with_host(check: impl FnOnce(Allowed<'_>)) {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let id = "tool-ordering";
        let sdk = Sdk::local(recovery::config()).unwrap();
        let session = sdk
            .local_session(SessionSpec::Create(recovery::key(id).unwrap()))
            .unwrap();
        let features = compose::Features::default();
        let child: compose::Child = std::sync::Arc::new(|_, _, _, _, _, _| unreachable!());
        let bound = std::sync::RwLock::default();
        let secrets = compose::Secrets::default();
        let tools = Allowed {
            dispatch_attempts: AtomicUsize::new(0),
            active_executions: AtomicUsize::new(0),
            read_progress: false,
            read_abort_window_ms: std::sync::atomic::AtomicU64::new(0),
            active_reads: AtomicUsize::new(0),
            lease: session.tool_lease().unwrap(),
            local: LocalTools::new(cwd, Policy::new(policy::Mode::Enforce, [])).unwrap(),
            offered: &|| ["read", "edit", "lsp", "mcp"].map(str::to_owned).to_vec(),
            strict: true,
            features: &features,
            chat: compose::Chat {
                id,
                file: None,
                cwd,
                secret: None,
                child: &child,
                bound: &bound,
                held: [&secrets, &secrets],
            },
            automatic: vec![],
            unasked: false,
            ask: None,
            report: false,
            refused: AtomicBool::new(false),
            secrets: secrets.clone(),
        };

        check(tools);
    }

    #[test]
    fn read_progress_requires_an_authorized_chunk_and_stays_out_of_the_result() {
        with_host(|mut tools| {
            tools.local = LocalTools::new(
                tools.chat.cwd,
                Policy::new(policy::Mode::Enforce, [Effect::Read]),
            ).unwrap();
            std::fs::write(tools.chat.cwd.join("note.txt"), "willow").unwrap();
            let abort = AtomicBool::new(false);
            let mut updates = Vec::new();
            for (id, enabled) in [("ordinary", false), ("observed", true)] {
                tools.read_progress = enabled;
                let call = json!({"id":id,"name":"read","arguments":{"path":"note.txt"}});
                tools.authorize(&call).unwrap();
                let result = tools.execute_reporting(&call, &ToolExecution::new(&abort), &mut |text, data| {
                    assert!(text.is_empty());
                    updates.push(data.unwrap());
                });
                assert!(matches!(result.into_result(), ToolResult::Success { text, .. } if text == "willow"));
                assert_eq!(updates.len(), 2 * usize::from(enabled));
                let _ = tools.execute_reporting(&call, &ToolExecution::new(&abort), &mut |_, _| panic!("stale call"));
            }
            assert_eq!(tools.active_reads.load(Ordering::SeqCst), 0);
            assert_eq!(updates, [
                json!({"content":[],"details":{"phase":"read_authorized","activeReads":1}}),
                json!({"content":[],"details":{"phase":"first_text_chunk","bytesRead":6}}),
            ]);
        });
    }

    #[test]
    fn grant_owner_must_match_the_chat_before_its_first_turn() {
        with_host(|tools| {
            let other = Sdk::local(recovery::config())
                .unwrap()
                .local_session(SessionSpec::Create(recovery::key("tool-ordering").unwrap()))
                .unwrap();
            let request = waing_host::TurnRequest {
                operation: OperationId::new("wrong-owner").unwrap(),
                turn: waing_host::Turn::Prompt {
                    text: "hello".into(),
                    images: vec![],
                },
            };
            assert!(matches!(
                other.run(&runtime::Driver::new(&runtime::LocalModel, &tools), request),
                Err(Error::Revoked)
            ));
        });
    }

    #[test]
    fn composed_host_orders_batches_with_an_offered_lsp_call() {
        with_host(|tools| {
            let call = |name| json!({"name": name});
            assert!(!tools.sequential(&call("mcp")));
            assert!(!tools.sequential(&call("read")));
            assert!(tools.sequential(&call("edit")));
            assert!(
                tools.sequential(&call("lsp")),
                "offered lsp must request a sequential batch"
            );

            let tools = Allowed {
                offered: &Vec::new,
                ..tools
            };
            assert!(!tools.sequential(&call("lsp")));
        });
    }

    const KEY: &str = "sk-secret-key-123";
    #[test]
    fn detailed_results_redact_text_and_nested_metadata_before_storage() {
        for (raw, expected) in [
            (json!({"items":[{"name":KEY}],"empty":{}}), json!({"items":[{"name":"[redacted]"}],"empty":{}})),
            (json!({"nested":[{(KEY):true}]}), json!("[redacted]")),
        ] {
            let result = ToolResult::Detailed {
                text: format!("seen {KEY}"),
                details: raw,
                terminate: true,
            };
            let ToolResult::Detailed { text, details, terminate } = without_key(result, KEY) else {
                panic!("lost details");
            };
            assert_eq!(text, "seen [redacted]");
            assert_eq!(details, expected);
            assert!(terminate);
        }
    }

    fn content(result: ToolResult) -> Vec<Value> {
        match result {
            ToolResult::Content { content, .. } => content,
            _ => panic!("not a content result"),
        }
    }
    // The key never leaves in a tool result: not in the text of a result
    // with pictures, and not inside a picture's bytes.
    #[test]
    fn a_result_with_pictures_carries_no_key() {
        let picture = |data: &str| json!({"type":"image","mime_type":"image/gif","data":data});
        // "GIF89a" + the key + "tail", and a picture without the key.
        let holding = picture("R0lGODlhc2stc2VjcmV0LWtleS0xMjN0YWls");
        let plain = picture("R0lGODlhIHBsYWluIHBpY3R1cmU=");
        let result = ToolResult::Content {
            content: vec![
                json!({"type":"text","text":format!("the key is {KEY}")}),
                holding,
                plain.clone(),
            ],
            terminate: false,
        };
        assert_eq!(
            content(without_key(result, KEY)),
            [
                json!({"type":"text","text":"the key is [redacted]"}),
                json!({"type":"text","text":"[redacted]"}),
                plain,
            ]
        );
    }
    // Round 2 (R2-1 to R2-3): a data URL, padding in the middle, a picture
    // block that also has text, and a key in another field.
    #[test]
    fn a_key_in_an_odd_picture_block_is_found() {
        let redacted = json!({"type":"text","text":"[redacted]"});
        for block in [
            json!({"type":"image","data":"data:image/png;base64,c2stc2VjcmV0LWtleS0xMjM="}),
            json!({"type":"image","mime_type":"image/gif","data":"QQ==c2stc2VjcmV0LWtleS0xMjM="}),
            json!({"type":"image","text":"x","mime_type":"image/gif","data":"R0lGODlhc2stc2VjcmV0LWtleS0xMjN0YWls"}),
        ] {
            let result = ToolResult::Content {
                content: vec![block.clone()],
                terminate: false,
            };
            assert_eq!(content(without_key(result, KEY)), [redacted.clone()], "{block}");
        }
        let result = ToolResult::Content {
            content: vec![json!({"type":"image","mime_type":format!("image/{KEY}"),"data":"AAAA"})],
            terminate: false,
        };
        assert_eq!(
            content(without_key(result, KEY)),
            [json!({"type":"image","mime_type":"image/[redacted]","data":"AAAA"})]
        );
    }

    #[test]
    fn a_live_chat_runs_only_reads_on_its_own() {
        use Effect::*;
        // A live chat with the shell: everything but reading is asked about.
        assert_eq!(automatic(false, true), vec![Read]);
        assert_eq!(automatic(false, false), vec![Read]);
        // A trusted local session keeps what it had.
        assert_eq!(automatic(true, false), vec![Read, Write]);
        assert_eq!(automatic(true, true), vec![Read, Write, Execute, Network]);
    }

    #[test]
    fn delegation_review_states_the_duration_and_keeps_resource_uris_private() {
        let args=serde_json::json!({"operation":"delegate","servers":{"docs":["tools.list",
            "resources.read:file:///private/notes"]},"seconds":30});
        let shown=super::context("mcp",&args,std::path::Path::new("."),true);
        assert!(shown.contains("30s") && shown.contains("2 operations"));
        assert!(!shown.contains("private"));
    }

    /// A panel that ended without an answer must not leave its decision
    /// pending, or every later call of the turn is refused unseen.
    #[test]
    fn an_unanswered_ask_does_not_block_the_next_panel() {
        use waing_host::{Cursor, Observation, SessionId, Turn, TurnRequest};
        let owner = Owner::open(recovery::config()).unwrap();
        let key = SessionKey {
            id: SessionId::new("s").unwrap(),
            generation: 1,
        };
        let handle = owner.session(SessionSpec::Create(key.clone())).unwrap();
        let op = OperationId::new("op").unwrap();
        let turn = Turn::Prompt {
            text: "x".into(),
            images: vec![],
        };
        handle
            .submit(TurnRequest {
                operation: op.clone(),
                turn,
            })
            .unwrap();
        owner.observe(&key, 1, &op, Observation::Running).unwrap();
        let approvals = std::sync::Arc::new(Approvals::default());
        let ask = Ask {
            approvals: approvals.clone(),
            owner,
            key,
            epoch: 1,
            handle: handle.clone(),
            operation: Mutex::new(Some(op)),
            root: PathBuf::from("."),
            line: Mutex::default(),
        };
        let call = serde_json::json!({"name":"bash","arguments":{"command":"true"}});
        let fingerprint = "ab".repeat(32);
        // Nobody is at the terminal yet, so nothing is answered.
        assert!(ask.ask(&call, &fingerprint, None, None, false).is_none());
        let left = |h: &Handle| {
            h.resume(h.token(Cursor(0), u64::MAX).unwrap())
                .unwrap()
                .pending
        };
        assert_eq!(
            left(&handle),
            vec![],
            "an unanswered decision stays pending"
        );
        // The next call is shown and approved.
        approvals.attach();
        let scope = std::thread::scope(|s| {
            let turn = s.spawn(|| ask.ask(&call, &fingerprint, None, None, false));
            let (ticket, request) = loop {
                if let Some(found) = approvals.take() {
                    break found;
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            };
            let mut ui = interactive::Session::new("s");
            let mut shown = 0;
            let scope = ui.approve_tool(&request, (80, 24), |_| {
                shown += 1;
                Some(0)
            });
            approvals.answer(ticket, scope);
            assert_eq!(shown, 1, "the panel was shown");
            turn.join().unwrap()
        });
        assert!(matches!(scope, Some(policy::Scope::Once)));
    }

    const REOPEN: &str = "WAING_TEST_REOPEN";
    /// Reopen a saved chat as the program does, then run two new turns.
    #[test]
    fn saved_chats_continue_with_the_live_client() {
        use serde_json::json;
        use std::{
            io::{Read, Write},
            net::TcpListener,
            process::{Command, Stdio},
        };
        if let Ok(how) = std::env::var(REOPEN) {
            let o = Options {
                trust: Some(true),
                flags: vec![
                    ("--provider", Some("openai")),
                    ("--model", Some("gpt-5.4")),
                    (&how, None),
                ],
                ..Options::default()
            };
            let exit = launch(Mode::Interactive, String::new(), o);
            eprint!("{}", exit.stderr);
            std::process::exit(if exit.code == 0 { 71 } else { 1 });
        }
        let said = |role: &str, text: &str| json!({"role":role,"content":[{"type":"text","text":text}],"stopReason":"stop"});
        let tools = vec![
            said("user", "read my note"),
            json!({"role":"assistant","stopReason":"toolUse","provider":"groq","model":"m","api":"openai-completions",
                "content":[{"type":"text","text":"Looking."},{"type":"toolCall","id":"call_1","name":"read","arguments":{"path":"note.txt"}}]}),
            json!({"role":"toolResult","toolCallId":"call_1","toolName":"read","content":[{"type":"text","text":"tulip"}],"isError":false}),
            said("assistant", "It says tulip."),
        ];
        let compacted = vec![
            said("user", "old"),
            said("assistant", "older"),
            said("user", "kept"),
        ];
        for (label, messages, expected) in [
            ("tools", &tools, "tulip"),
            ("compaction", &compacted, "the flower was a tulip"),
        ] {
            for how in ["--continue", "--resume"] {
                let home = tempfile::tempdir().unwrap();
                let root = home.path().canonicalize().unwrap();
                let work = root.join("work");
                std::fs::create_dir(&work).unwrap();
                let safe = work
                    .to_str()
                    .unwrap()
                    .trim_start_matches('/')
                    .replace('/', "-");
                let dir = root.join(format!(".waing/agent/sessions/--{safe}--"));
                std::fs::create_dir_all(&dir).unwrap();
                let file = dir.join("saved.jsonl");
                let mut rows = vec![
                    json!({"type":"session","version":3,"id":"saved","cwd":work,"timestamp":"2026-12-18T00:00:00.000Z"}),
                ];
                for (n, message) in messages.iter().enumerate() {
                    let parent = n.checked_sub(1).map(|p| format!("e{p}"));
                    rows.push(json!({"type":"message","id":format!("e{n}"),"parentId":parent,"timestamp":"2026-12-18T00:00:00.000Z","message":message}));
                }
                if label == "compaction" {
                    rows.push(json!({"type":"compaction","id":"c","parentId":"e2","timestamp":"2026-12-18T00:00:00.000Z",
                        "summary":"the flower was a tulip","firstKeptEntryId":"e2","tokensBefore":9}));
                }
                let text: String = rows.iter().map(|r| format!("{r}\n")).collect();
                std::fs::write(&file, text).unwrap();

                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                listener.set_nonblocking(true).unwrap();
                let mut child = Command::new(std::env::current_exe().unwrap())
                    .args([
                        "--exact",
                        "launch::tests::saved_chats_continue_with_the_live_client",
                        "--nocapture",
                    ])
                    .env_clear()
                    .env("HOME", &root)
                    .env("OPENAI_API_KEY", "synthetic-key")
                    .env("WAING_TEST_LOOPBACK_PORT", port.to_string())
                    .env(REOPEN, how)
                    .current_dir(&work)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap();
                child
                    .stdin
                    .take()
                    .unwrap()
                    .write_all(b"first new\nsecond new\n")
                    .unwrap();
                let mut bodies: Vec<Value> = vec![];
                while child.try_wait().unwrap().is_none() {
                    let Ok((mut socket, _)) = listener.accept() else {
                        std::thread::sleep(std::time::Duration::from_millis(5));
                        continue;
                    };
                    socket.set_nonblocking(false).unwrap();
                    let (mut seen, mut buf) = (vec![], [0; 4096]);
                    let body = loop {
                        let n = socket.read(&mut buf).unwrap();
                        assert!(n > 0, "request ended early");
                        seen.extend(&buf[..n]);
                        let Some(end) = seen.windows(4).position(|w| w == b"\r\n\r\n") else {
                            continue;
                        };
                        if let Ok(body) = serde_json::from_slice(&seen[end + 4..]) {
                            break body;
                        }
                    };
                    bodies.push(body);
                    let answer = format!("answer {}", bodies.len());
                    write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n").unwrap();
                    for frame in [
                        json!({"type":"response.output_text.delta","delta":answer}),
                        json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":answer}]}]}}),
                    ] {
                        write!(socket, "data: {frame}\n\n").unwrap();
                    }
                }
                let out = child.wait_with_output().unwrap();
                let shown = String::from_utf8_lossy(&out.stdout);
                assert_eq!(out.status.code(), Some(71), "{label} {how}: {out:?}");
                assert_eq!(bodies.len(), 2, "{label} {how}: {shown}");
                assert!(
                    shown.contains("answer 1") && shown.contains("answer 2"),
                    "{shown}"
                );
                let first = bodies[0]["input"].to_string();
                assert!(
                    first.contains(expected) && first.contains("first new"),
                    "{first}"
                );
                let second = bodies[1]["input"].to_string();
                for text in [expected, "first new", "answer 1", "second new"] {
                    assert_eq!(
                        second.matches(text).count(),
                        1 + usize::from(text == "tulip"),
                        "{text}: {second}"
                    );
                }
                if label == "tools" {
                    let input = bodies[0]["input"].as_array().unwrap();
                    let call = input.iter().find(|i| i["type"] == "function_call").unwrap();
                    let result = input
                        .iter()
                        .find(|i| i["type"] == "function_call_output")
                        .unwrap();
                    assert_eq!(
                        (&call["name"], &call["call_id"]),
                        (&json!("read"), &result["call_id"])
                    );
                    assert_eq!(result["output"], "tulip");
                }
                // The saved chat keeps its rows and gains both turns once.
                let saved = std::fs::read_to_string(&file).unwrap();
                for text in ["first new", "answer 1", "second new", "answer 2"] {
                    assert_eq!(saved.matches(text).count(), 1, "{text}");
                }
                // And the thinking level it was opened with, once (L1-5).
                assert_eq!(saved.lines().count(), rows.len() + 5);
            }
        }
    }
}

#[cfg(test)]
mod model_selection {
    use super::*;

    #[test]
    fn restore_only_an_approved_builtin_model_on_the_selected_branch() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.jsonl");
        let mut file = sessions::Session::create(&path, "/work", "chat").unwrap();
        let mut o = Options {
            trust: Some(true),
            flags: vec![("--provider", Some("openai"))],
            ..Options::default()
        };
        let choices = Choices::load(&o, None, None).unwrap();
        let ids = &choices.ids;
        let saved = &ids[0];
        started_with(&mut file, true, "openai", saved, "off").unwrap();
        let fork = file.leaf.clone().unwrap();
        started_with(&mut file, true, "other", saved, "off").unwrap();
        assert!(branch_model(&file, "openai", ids).is_none());
        file.branch(&fork).unwrap();
        file.append_entry(serde_json::json!({"type":"session_info","name":"selected"})).unwrap();
        let choice = initial_model(&o, Some(&path), &choices).unwrap();
        assert!(matches!(choice.change, Change::Resume(Some(ref id)) if id == saved));
        assert!(branch_model(&file, "openai", &[]).is_none());
        assert!(initial_model(&o, None, &choices).is_none());
        o.flags.push(("--model", Some("explicit")));
        assert!(initial_model(&o, Some(&path), &choices).is_none());
        o.flags.pop();
        o.offline = true;
        assert!(initial_model(&o, Some(&path), &choices).is_none());
        o.offline = false;
        o.trust = None;
        assert!(initial_model(&o, Some(&path), &choices).is_none());
        o.trust = Some(true);
        o.flags.clear();
        assert!(initial_model(&o, Some(&path), &choices).is_none());
    }

    #[test]
    fn model_switch_keeps_only_the_same_chat_and_rejects_replaced_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.jsonl");
        let file = sessions::Session::create(&path, "/work", "chat").unwrap();
        let next = Reopen {
            path: path.clone(),
            header: file.header.clone(),
            leaf: file.leaf.clone(),
            edited_thinking: None,
            change: Change::Model("new".into()),
        };
        assert!(next.keeps_features(Some(&path)));
        assert!(!next.keeps_features(None));
        assert!(next.open().is_ok());
        std::fs::remove_file(&path).unwrap();
        assert!(next.open().is_err());
        assert!(!path.exists());
        sessions::Session::create(&path, "/work", "replacement").unwrap();
        assert!(next.open().is_err());
        let resumed = Reopen {change:Change::Resume(Some("other".into())), ..next};
        assert!(!resumed.keeps_features(Some(&path)));
    }

    #[test]
    fn model_choice_is_scoped_to_the_original_builtin_route() {
        let mut o = Options {
            trust: Some(true),
            flags: vec![("--provider", Some("openai"))],
            ..Options::default()
        };
        let ids = Choices::load(&o, None, None).unwrap().ids;
        assert!(!ids.is_empty());
        let catalog = waing_host::models::catalog();
        assert!(ids.iter().all(|id| catalog.iter().any(|m| m.provider == "openai" && m.id == *id)));
        o.offline = true;
        assert!(Choices::load(&o, None, None).unwrap().ids.is_empty());
        o.offline = false;
        o.flags.push(("--provider", Some("local")));
        assert!(Choices::load(&o, None, None).unwrap().ids.is_empty());
    }

    #[test]
    fn explicit_switch_records_one_change_and_resume_does_not_repeat_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("saved.jsonl");
        let mut file = sessions::Session::create(&path, "/work", "chat").unwrap();
        started_with(&mut file, true, "a", "first", "off").unwrap();
        started_with(&mut file, true, "a", "second", "off").unwrap();
        started_with(&mut file, false, "a", "second", "off").unwrap();
        let reopened = sessions::Session::open(&path).unwrap();
        let changes: Vec<_> = reopened.entries.iter()
            .filter(|e| e["type"] == "model_change")
            .map(|e| e["modelId"].as_str().unwrap()).collect();
        assert_eq!(changes, ["first", "second"]);
    }
}

#[cfg(test)]
#[test]
fn dispatch_keeps_callback_mode_available() {
    for mode in [Mode::Print, Mode::Json, Mode::Rpc, Mode::Interactive, Mode::Plain] {
        let callback_uses_rpc = || mode == Mode::Rpc;
        let dispatched = again(&mode);
        assert_eq!(dispatched, mode);
        assert_eq!(dispatched == Mode::Rpc, callback_uses_rpc());
    }
}
