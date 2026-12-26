//! Tool policy at the SDK boundary. Approval digests must match the Python reader.
use serde_json::Value;
use sha2::{Digest, Sha256};

/// Compact sorted JSON with ASCII escapes and Python's signed exponent convention.
pub fn fingerprint(arguments: &Value) -> String {
    let mut hash = Sha256::new();
    encode(&mut hash, arguments);
    format!("{:x}", hash.finalize())
}

fn string(hash: &mut Sha256, text: &str) {
    for unit in serde_json::to_string(text)
        .expect("JSON string")
        .encode_utf16()
    {
        if unit < 127 {
            hash.update([unit as u8]);
        } else {
            hash.update(format!("\\u{unit:04x}"));
        }
    }
}
fn encode(hash: &mut Sha256, value: &Value) {
    match value {
        Value::String(text) => string(hash, text),
        Value::Array(items) => {
            hash.update(b"[");
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    hash.update(b",");
                }
                encode(hash, item);
            }
            hash.update(b"]");
        }
        Value::Object(fields) => {
            hash.update(b"{");
            let mut keys: Vec<_> = fields.keys().collect();
            keys.sort_unstable();
            for (index, key) in keys.into_iter().enumerate() {
                if index > 0 {
                    hash.update(b",");
                }
                string(hash, key);
                hash.update(b":");
                encode(hash, &fields[key]);
            }
            hash.update(b"}");
        }
        Value::Number(n) if n.is_f64() => {
            let raw = format!("{:?}", n.as_f64().expect("JSON float"));
            if let Some((base, exp)) = raw.split_once('e') {
                let exp: i32 = exp.parse().expect("finite exponent");
                hash.update(format!("{base}e{exp:+03}"));
            } else {
                hash.update(raw);
            }
        }
        _ => hash.update(value.to_string()),
    }
}

use std::{
    collections::BTreeSet,
    sync::atomic::{AtomicBool, Ordering},
};
#[derive(Clone, Copy)]
pub enum Scope {
    Once,
    Session,
    Deny,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Effect {
    Read,
    Write,
    Execute,
    Network,
}
impl Effect {
    /// The name Python's policy and approval panels use.
    pub fn name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Write => "write",
            Self::Execute => "execute",
            Self::Network => "network",
        }
    }
}
/// What a built-in tool may do. None for a tool this executor does not have,
/// or for the shell when it is off.
pub fn declared_effects(name: &str, shell: bool) -> Option<BTreeSet<Effect>> {
    Some(match name {
        "read" | "ls" | "find" | "grep" => [Effect::Read].into(),
        "write" => [Effect::Write].into(),
        "edit" => [Effect::Read, Effect::Write].into(),
        "bash" if shell => [
            Effect::Read,
            Effect::Write,
            Effect::Execute,
            Effect::Network,
        ]
        .into(),
        _ => return None,
    })
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Disabled,
    Audit,
    Enforce,
}

/// One session at a single authority revision.
pub struct Policy {
    mode: Mode,
    grants: BTreeSet<(String, BTreeSet<Effect>)>,
    auto: BTreeSet<Effect>,
}
impl Policy {
    pub fn new(mode: Mode, auto: impl IntoIterator<Item = Effect>) -> Self {
        Self {
            mode,
            grants: BTreeSet::new(),
            auto: auto.into_iter().collect(),
        }
    }
    pub fn evaluate(&self, tool: &str, effects: &BTreeSet<Effect>) -> (bool, &'static str) {
        if self.mode == Mode::Disabled {
            return (true, "policy_disabled");
        }
        if effects.is_empty() {
            return (self.mode == Mode::Audit, "undeclared_effects");
        }
        if effects.is_subset(&self.auto) {
            return (true, "auto_allowed");
        }
        if self.grants.contains(&(tool.to_owned(), effects.clone())) {
            return (true, "session_grant");
        }
        (self.mode == Mode::Audit, "approval_required")
    }

    /// The broker receives only a fingerprint. Missing or cancelled answers never grant access.
    pub fn authorize(
        &mut self,
        tool: &str,
        effects: &BTreeSet<Effect>,
        arguments: &Value,
        signal: &AtomicBool,
        broker: impl FnOnce(&str) -> Option<Scope>,
    ) -> (bool, &'static str) {
        let decision = self.evaluate(tool, effects);
        if decision != (false, "approval_required") {
            return decision;
        }
        if signal.load(Ordering::SeqCst) {
            return (false, "approval_cancelled");
        }
        let reply = broker(&fingerprint(arguments));
        if signal.load(Ordering::SeqCst) {
            return (false, "approval_cancelled");
        }
        match reply {
            Some(Scope::Session) => {
                self.grants.insert((tool.to_owned(), effects.clone()));
                (true, "session_grant")
            }
            Some(Scope::Once) => (true, "approval_required"),
            Some(Scope::Deny) => (false, "approval_denied"),
            None => (false, "approval_unavailable"),
        }
    }
}

#[cfg(unix)]
use crate::{
    files::{self, Files},
    r#loop::{AuthorizationError, ToolExecution, ToolResult},
};
#[cfg(unix)]
use std::{
    collections::BTreeMap,
    path::Path,
    sync::{Arc, Mutex, RwLock},
};

#[cfg(unix)]
struct ApprovedCall {
    digest: String,
    target: Option<files::Mutation>,
}

#[cfg(unix)]
fn approval_digest(call: &Value, target: Option<&files::Mutation>) -> Result<String, String> {
    // Only the host-private journal binds the resolved destination. The
    // approval panel continues to receive the original argument fingerprint.
    match target {
        None => Ok(fingerprint(call)),
        Some(target) => {
            let bound = serde_json::to_value(("waing.mutation.v1", call, target))
                .map_err(|_| FENCED)?;
            Ok(fingerprint(&bound))
        }
    }
}

#[cfg(unix)]
enum GrantOwner {
    Standalone,
    Session {
        lease: crate::core::ToolLease,
        scope: Option<crate::core::constraints::Scope>,
    },
}

/// Per-call observations from the built-in reader. No file contents.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReadProgress {
    /// The matching grant was spent and workspace checks passed.
    Authorized,
    /// Bytes scanned before line selection, not bytes published to the model.
    FirstTextChunk(usize),
}

/// Construct once per trusted session generation. First use through a Core
/// driver binds grants to its live authority. Standalone approvals stay
/// standalone. Rebuild after a takeover or a change of scope.
#[cfg(unix)]
pub struct LocalTools {
    #[cfg(test)]
    revoke_after_source: bool,
    files: Files,
    shell: bool,
    managed: bool,
    approvals: Option<Approvals>,
    owner: std::sync::OnceLock<GrantOwner>,
    policy: Mutex<Policy>,
    revoked: AtomicBool,
    // None is a consumed ID. Retain tombstones for the life of the generation.
    calls: Mutex<BTreeMap<String, Option<ApprovedCall>>>,
    /// The provider key of this run, visible bytes only. Files that hold it
    /// are guarded.
    secret: Option<Vec<u8>>,
    protected: Option<Arc<RwLock<Vec<String>>>>,
    // Guarded calls a person answered. Execution does not recheck them.
    cleared: Mutex<BTreeSet<String>>,
}
#[cfg(unix)]
impl LocalTools {
    pub fn new(root: &Path, policy: Policy) -> Result<Self, String> {
        Ok(Self {
            #[cfg(test)]
            revoke_after_source: false,
            files: Files::new(root)?,
            shell: false,
            managed: false,
            approvals: None,
            // Direct Policy approvals have no Core session identity.
            owner: if policy.grants.is_empty() {
                Default::default()
            } else {
                std::sync::OnceLock::from(GrantOwner::Standalone)
            },
            policy: Mutex::new(policy),
            revoked: AtomicBool::new(false),
            calls: Mutex::default(),
            secret: None,
            protected: None,
            cleared: Mutex::default(),
        })
    }
    /// Guard the files that hold this run's provider key: reading or
    /// searching one needs a person's answer, even when reads are automatic.
    ///
    /// A file holds the key when its bytes contain the key after every byte
    /// that is not visible ASCII is dropped. That catches the plain key, a
    /// key split across lines, and a key with spaces or control bytes woven
    /// in. It does not catch an encoded key (base64, hex, reversed) or a key
    /// split across files; `Allowed::redact` stays as the second layer for
    /// what reaches the provider. Keys shorter than 8 visible bytes are
    /// ignored, because they would match ordinary text.
    pub fn with_secret(mut self, key: &str) -> Self {
        let key: Vec<u8> = key.bytes().filter(|b| visible(*b)).collect();
        self.secret = (key.len() >= 8).then_some(key);
        self
    }
    /// Additional keys learned during this session. Both authorization and
    /// dispatch take a fresh snapshot, releasing the lock before file I/O.
    pub fn with_protected_keys(mut self, keys: Arc<RwLock<Vec<String>>>) -> Self {
        self.protected = Some(keys);
        self
    }
    /// Whether this call could return the content of a file that holds the
    /// key. Fails closed: a scan error counts as holding it. The decision
    /// depends on which files the call could read, never on whether a grep
    /// would match, so the answer is not an oracle for the key.
    pub fn guarded(&self, name: &str, args: &Value, abort: &dyn Fn() -> bool) -> bool {
        if !matches!(name, "read" | "grep") {
            return false;
        }
        let mut keys: Vec<_> = self.secret.iter().cloned().collect();
        if let Some(shared) = &self.protected {
            let list = shared
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            for value in list.iter() {
                let key: Vec<u8> = value.bytes().filter(|b| visible(*b)).collect();
                if key.len() >= 8 && self.secret.as_ref() != Some(&key) {
                    keys.push(key);
                }
            }
        }
        if keys.is_empty() {
            return false;
        }
        let patterns: Vec<_> = keys
            .iter()
            .map(|key| (key.as_slice(), prefix_lengths(key)))
            .collect();
        let args = files::prepare(name, args.clone(), false);
        self.files
            .sources(name, &args, abort, &mut |file| {
                let found = holds(file, &patterns, abort)?;
                #[cfg(test)]
                if self.revoke_after_source {
                    self.revoke();
                }
                Ok(found)
            })
            .unwrap_or(true)
    }
    /// Enable only for a trusted local workspace. Shell commands run with
    /// the host user permissions and are not confined by file-tool checks.
    pub fn with_shell(mut self) -> Self {
        self.shell = true;
        self.managed = false;
        self
    }
    /// Enable managed options only with an app process service.
    pub fn with_managed_shell(mut self) -> Self {
        self.shell = true;
        self.managed = true;
        self
    }
    fn retired(&self) -> bool {
        self.revoked.load(Ordering::SeqCst)
            || matches!(self.owner.get(), Some(GrantOwner::Session { lease, .. }) if lease.revoked())
    }

    /// Count unconsumed local call entries, including any left at retirement.
    /// This does not count session-wide policy decisions or remote grants.
    pub fn unspent_call_count(&self) -> Result<usize, String> {
        let calls = self.calls.lock().map_err(|_| "Policy unavailable")?;
        Ok(calls.values().filter(|entry| entry.is_some()).count())
    }

    fn retire_unused(&self, id: &str, digest: &str) {
        if let Ok(mut cleared) = self.cleared.lock() {
            cleared.remove(id);
        }
        if let Some(store) = &self.approvals
            && store.transition(id, digest, "approved", "denied").is_err()
        {
            self.revoke();
        }
    }

    pub fn revoke(&self) {
        self.revoked.store(true, Ordering::SeqCst);
        if let Some(store) = &self.approvals {
            let _ = store.retire();
        }
    }
    /// The schema the model was given for a tool this executor has.
    fn parameters(&self, name: &str) -> Option<Value> {
        let definition = match name {
            "bash" if self.managed => Some(managed_shell_definition()),
            "bash" => self.shell.then(shell_definition),
            _ => files::definitions(&[name]).pop(),
        };
        definition.map(|mut d| d["parameters"].take())
    }
    /// Reshape legacy arguments and coerce them to the tool's schema, as the
    /// reference does before the hooks and the policy. The call that is
    /// approved and run is the coerced one. An unknown tool is left to
    /// `authorize`.
    pub fn validate(&self, call: &mut Value) -> Result<(), String> {
        let Some(name) = call["name"].as_str().map(str::to_owned) else {
            return Ok(());
        };
        let Some(schema) = self.parameters(&name) else {
            return Ok(());
        };
        let prepared = files::prepare(&name, call["arguments"].clone(), false);
        call["arguments"] = crate::validation::arguments(&name, &schema, &prepared)?;
        Ok(())
    }
    pub fn authorize(&self, call: &Value) -> Result<(), String> {
        self.authorize_with(call, &self.revoked, |_| None)
    }
    pub fn authorize_with(
        &self,
        call: &Value,
        abort: &AtomicBool,
        broker: impl FnOnce(&str) -> Option<Scope>,
    ) -> Result<(), String> {
        self.authorize_with_guard(call, abort, |fingerprint, _| broker(fingerprint))
    }

    /// Pass the key-file guard decision from this authorization to the panel.
    /// A guarded call can only be approved once, even with a session grant.
    pub fn authorize_with_guard(
        &self,
        call: &Value,
        abort: &AtomicBool,
        broker: impl FnOnce(&str, bool) -> Option<Scope>,
    ) -> Result<(), String> {
        self.authorize_guarded_typed(call, abort, broker)
            .map_err(AuthorizationError::into_text)
    }

    pub fn authorize_guarded_typed(
        &self,
        call: &Value,
        abort: &AtomicBool,
        broker: impl FnOnce(&str, bool) -> Option<Scope>,
    ) -> Result<(), AuthorizationError> {
        let id = call["id"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 512)
            .ok_or_else(|| AuthorizationError::InvalidArguments("Invalid call ID".into()))?;
        let name = call["name"].as_str().ok_or("Missing tool")?;
        let args = &call["arguments"];
        if !args.is_object() || args.get("path").is_some_and(|p| !p.is_string()) {
            return Err(AuthorizationError::InvalidArguments("Invalid tool arguments".into()));
        }
        let effects = declared_effects(name, self.shell).ok_or("Unknown or disabled tool")?;
        if name == "bash" {
            if self.managed {
                crate::processes::managed::Launch::parse(args).map_err(AuthorizationError::InvalidArguments)?;
            } else {
                shell_args(args).map_err(AuthorizationError::InvalidArguments)?;
            }
        }
        self.owner.get_or_init(|| GrantOwner::Standalone);
        let cancelled = || abort.load(Ordering::SeqCst) || self.retired();
        if cancelled() {
            return Err(AuthorizationError::Aborted);
        }
        let target = self.files.mutation(name, args)?;
        // Scanned before the policy lock, so other calls do not wait on it.
        let guarded = self.guarded(name, args, &cancelled);
        let mut policy = self.policy.lock().map_err(|_| "Policy unavailable")?;
        if self
            .calls
            .lock()
            .map_err(|_| "Policy unavailable")?
            .contains_key(id)
        {
            return Err(AuthorizationError::InvalidArguments("Duplicate tool call".into()));
        }
        let digest = approval_digest(call, target.as_ref())?;
        if let Some(store) = &self.approvals {
            store.pending(id, &digest)?;
        }
        // A guarded call is never automatic, whatever the mode, and no grant
        // covers it: only a person's answer to this call lets it run.
        let mut candidate = Policy {
            mode: if guarded { Mode::Enforce } else { policy.mode },
            grants: if guarded {
                BTreeSet::new()
            } else {
                policy.grants.clone()
            },
            auto: if guarded {
                BTreeSet::new()
            } else {
                policy.auto.clone()
            },
        };
        let (allowed, reason) = candidate.authorize(name, &effects, args, abort, |fingerprint| {
            broker(fingerprint, guarded)
        });
        if allowed
            && !cancelled()
            && !self
                .files
                .mutation(name, args)
                .is_ok_and(|current| current == target)
        {
            if let Some(store) = &self.approvals {
                store.transition(id, &digest, "pending", "denied")?;
            }
            self.calls
                .lock()
                .map_err(|_| FENCED)?
                .insert(id.into(), None);
            return Err("Workspace or write target changed during approval".into());
        }
        let mut persisted = false;
        if let Some(store) = &self.approvals {
            if allowed && !cancelled() {
                store.transition(id, &digest, "pending", "approved")?;
                persisted = true;
            } else if reason == "approval_denied" || cancelled() {
                store.transition(id, &digest, "pending", "denied")?;
            }
        }
        if cancelled() {
            if persisted {
                self.retire_unused(id, &digest);
            }
            return Err(AuthorizationError::Aborted);
        }
        if !allowed {
            // The model is told which tool was refused and why, as in Python.
            return Err(format!("Tool policy denied {name} ({reason})").into());
        }
        if guarded {
            // "For this session" answered this call only.
            candidate.grants = std::mem::take(&mut policy.grants);
        }
        candidate.mode = policy.mode;
        candidate.auto = std::mem::take(&mut policy.auto);
        *policy = candidate;
        if guarded {
            self.cleared
                .lock()
                .map_err(|_| "Policy unavailable")?
                .insert(id.into());
        }
        self.calls
            .lock()
            .map_err(|_| "Policy unavailable")?
            .insert(id.into(), Some(ApprovedCall { digest, target }));
        Ok(())
    }
    pub fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        self.execute_updating(call, abort, &mut |_| {})
    }
    /// Run the call. `update` takes the output so far of a running `bash`,
    /// as bash.py's on_update does.
    pub fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.execute_typed(call, &ToolExecution::new(abort), update)
    }

    pub fn execute_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.execute_with(call, execution, update, || None, None)
    }

    /// Observe a spent read grant and the first nonempty text buffer.
    /// The callback runs synchronously and may signal cancellation.
    /// Empty files, images and byte-range requests emit no text chunk.
    pub fn execute_read_observed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        mut notify: impl FnMut(&str, ReadProgress),
    ) -> ToolResult {
        let Some(id) = call["id"].as_str().filter(|_| call["name"] == "read") else {
            return ToolResult::Error("Expected a read call".into());
        };
        self.execute_with(call, execution, &mut |_| {}, || None, Some(&mut |n| notify(id, n)))
    }

    /// Spend the same approval as foreground bash before dispatching to
    /// the app's service. A missing service must never rerun the command.
    pub fn execute_managed(
        &self,
        call: &Value,
        abort: &AtomicBool,
        run: impl FnOnce() -> Option<ToolResult>,
    ) -> ToolResult {
        self.execute_managed_typed(call, &ToolExecution::new(abort), run)
    }

    pub fn execute_managed_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        run: impl FnOnce() -> Option<ToolResult>,
    ) -> ToolResult {
        if !self.managed || call["name"] != "bash" {
            return ToolResult::Error("Managed shell unavailable".into());
        }
        self.execute_with(call, execution, &mut |_| {}, run, None)
    }

    fn execute_with(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
        run: impl FnOnce() -> Option<ToolResult>,
        mut progress: Option<&mut dyn FnMut(ReadProgress)>,
    ) -> ToolResult {
        let approved = call["id"]
            .as_str()
            .and_then(|id| self.calls.lock().ok()?.get_mut(id)?.take());
        let Some(approved) = approved else {
            return ToolResult::Error("Missing or changed tool authorization".into());
        };
        let id = call["id"].as_str().unwrap_or_default();
        if !approval_digest(call, approved.target.as_ref()).is_ok_and(|d| d == approved.digest) {
            self.retire_unused(id, &approved.digest);
            return ToolResult::Error("Missing or changed tool authorization".into());
        }
        let cancelled = || execution.signal.load(Ordering::SeqCst) || self.retired();
        if cancelled() {
            self.retire_unused(id, &approved.digest);
            execution.mark_aborted();
            return ToolResult::Error("Operation aborted".into());
        }
        if let Some(store) = &self.approvals
            && let Err(e) = store.transition(
                call["id"].as_str().unwrap_or_default(),
                &approved.digest,
                "approved",
                "spent",
            )
        {
            return ToolResult::Error(e);
        }
        let name = call["name"].as_str().unwrap_or_default();
        // A file can gain the key between the decision and the run.
        let cleared = call["id"]
            .as_str()
            .is_some_and(|id| self.cleared.lock().is_ok_and(|mut c| c.remove(id)));
        // Every true check here stops the scan or the tool. Record it at
        // that point so a later request cannot relabel a genuine denial.
        let stop = || {
            let requested = cancelled();
            if requested {
                execution.mark_aborted();
            }
            requested
        };
        if !cleared && self.guarded(name, &call["arguments"], &stop) {
            if execution.was_aborted() {
                return ToolResult::Error("Operation aborted".into());
            }
            return ToolResult::Error(format!("Tool policy denied {name} (approval_required)"));
        }
        if let Err(reason) = self.files.check_workspace() {
            return ToolResult::Error(reason);
        }
        if name == "bash" {
            if self.managed {
                return run().unwrap_or_else(|| ToolResult::Error("Managed shell unavailable".into()));
            }
            let result = shell_args(&call["arguments"]).and_then(|(command, timeout)| {
                crate::processes::native::shell(
                    self.files.workspace_directory(),
                    command,
                    timeout,
                    stop,
                    update,
                )
            });
            return match result {
                Ok(text) => ToolResult::Success {
                    text,
                    terminate: false,
                },
                Err(e) => ToolResult::Error(e),
            };
        }
        let args = files::prepare(name, call["arguments"].clone(), false);
        if let Some(notify) = progress.as_mut() {
            notify(ReadProgress::Authorized);
        }
        let observed = progress.is_some();
        let mut first = |bytes| {
            if let Some(notify) = progress.as_mut() {
                notify(ReadProgress::FirstTextChunk(bytes));
            }
        };
        match self
            .files
            .execute_bound_observed(name, args, stop, approved.target.as_ref(), observed.then_some(&mut first))
        {
            // read.py: the note, then the picture.
            Ok(files::Output {
                text,
                image: Some(image),
                ..
            }) => ToolResult::Content {
                content: vec![serde_json::json!({"type":"text","text":text}), image],
                terminate: false,
            },
            Ok(out) => ToolResult::Success {
                text: out.text,
                terminate: false,
            },
            Err(e) => ToolResult::Error(e),
        }
    }
}
#[cfg(unix)]
fn visible(b: u8) -> bool {
    (0x21..=0x7e).contains(&b)
}
/// Build the search table once per key, including when grep visits many files.
#[cfg(unix)]
fn prefix_lengths(key: &[u8]) -> Vec<usize> {
    // Knuth-Morris-Pratt, so a match is found across chunk borders.
    let mut fail = vec![0usize; key.len()];
    let mut k = 0;
    for i in 1..key.len() {
        while k > 0 && key[i] != key[k] {
            k = fail[k - 1]
        }
        if key[i] == key[k] {
            k += 1
        }
        fail[i] = k
    }
    fail
}
/// Stream a file once, tracking matches for every protected key.
#[cfg(unix)]
fn holds(
    file: &mut std::fs::File,
    patterns: &[(&[u8], Vec<usize>)],
    abort: &dyn Fn() -> bool,
) -> Result<bool, String> {
    use std::io::Read;
    let mut buf = [0u8; 8192];
    let mut offsets = vec![0; patterns.len()];
    loop {
        if abort() {
            return Err("Operation aborted".into());
        }
        let n = file.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(false);
        }
        for &b in buf[..n].iter().filter(|b| visible(**b)) {
            for ((key, fail), at) in patterns.iter().zip(&mut offsets) {
                while *at > 0 && b != key[*at] {
                    *at = fail[*at - 1]
                }
                if b == key[*at] {
                    *at += 1;
                    if *at == key.len() {
                        return Ok(true);
                    }
                }
            }
        }
    }
}
/// The shell as a provider may call it: one foreground command with an
/// optional deadline. Python's managed-process options are not offered,
/// because this executor refuses them.
pub fn shell_definition() -> Value {
    serde_json::json!({
        "name": "bash",
        "description": "Execute a bash command in the current working directory. Returns stdout and stderr. timeout is an optional hard execution deadline in seconds. Never infer a timeout from expected command duration. stdin is closed, so commands receive EOF.",
        "parameters": {
            "type": "object",
            "properties": {
                "command": {"type": "string", "description": "Bash command to execute"},
                "timeout": {
                    "type": "number",
                    "description": "Hard execution deadline in seconds (optional, no default). Never infer this from expected duration; omit it unless the user or task requires the command to be killed at a deadline"
                }
            },
            "required": ["command"]
        }
    })
}

/// The paired bash and process service, as in tools/bash.py BASH_SCHEMA.
pub fn managed_shell_definition() -> Value {
    let mut definition = shell_definition();
    definition["description"] = Value::from("Execute a bash command in the current working directory. Returns stdout and stderr. Managed sessions return a process handle after yield_time_ms (default 10000). Yielding does not kill the command. Leave stdin closed unless later input is planned. Only set timeout for an actual hard deadline.");
    let fields = &mut definition["parameters"]["properties"];
    fields["yield_time_ms"] = serde_json::json!({"type":"integer","minimum":0,"maximum":30000,
        "description":"Initial wait before returning a running process handle; this is not a timeout"});
    fields["stdin"] = serde_json::json!({"type":"string","enum":["closed","open"],
        "description":"Keep command stdin open for later process write actions. Defaults to closed so ordinary commands receive EOF; use open only when later input is planned"});
    fields["tty"] = serde_json::json!({"type":"boolean","description":"Allocate a POSIX PTY for interactive commands"});
    fields["rows"] = serde_json::json!({"type":"integer","minimum":2,"maximum":200});
    fields["cols"] = serde_json::json!({"type":"integer","minimum":20,"maximum":500});
    definition
}

/// What an approval panel may show about a call, as Python's allowlisted
/// policy context: the executable and a command fingerprint for the shell,
/// the workspace-relative target for file tools. Each value is cut to 160 bytes.
pub fn approval_context(name: &str, arguments: &Value, root: &std::path::Path) -> String {
    let fields: Vec<(&str, String)> = match name {
        "bash" => {
            let command = arguments["command"].as_str().unwrap_or_default();
            let executable = first_word(command)
                .map(|w| w.rsplit('/').next().unwrap_or_default().to_owned())
                .filter(|w| !w.is_empty())
                .unwrap_or_else(|| "<unknown>".into());
            let digest = format!("{:x}", Sha256::digest(command.as_bytes()));
            vec![
                ("action", "execute".into()),
                ("executable", executable),
                ("commandFingerprint", digest[..16].into()),
            ]
        }
        _ => {
            let mut fields = vec![("action", name.to_owned())];
            match arguments.get("path").map_or(Some("."), Value::as_str) {
                Some("") | None => {}
                Some(raw) if raw.starts_with("artifact-") => fields.push(("target", raw.into())),
                Some(raw) => fields.push(("target", relative(root, raw))),
            }
            fields
        }
    };
    fields
        .into_iter()
        .map(|(k, v)| format!("{k}={}", cut(&v, 160)))
        .collect::<Vec<_>>()
        .join(", ")
}
/// The first word as POSIX shell quoting reads it. None when any quote in the
/// command is left open, as Python's shlex.split fails then.
fn first_word(command: &str) -> Option<String> {
    shell_words(command)?.into_iter().next()
}
use waing_core::shell_words::shell_words;
/// A path inside the workspace, lexically, or a fixed marker.
fn relative(root: &std::path::Path, raw: &str) -> String {
    use std::path::Component;
    let joined = root.join(raw);
    let mut parts: Vec<&std::ffi::OsStr> = vec![];
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                parts.pop();
            }
            Component::Normal(p) => parts.push(p),
            _ => {}
        }
    }
    let base: Vec<_> = root
        .components()
        .filter_map(|c| match c {
            Component::Normal(p) => Some(p),
            _ => None,
        })
        .collect();
    if parts.len() < base.len() || parts[..base.len()] != base[..] {
        return "<outside-workspace>".into();
    }
    let rest: Vec<_> = parts[base.len()..]
        .iter()
        .map(|p| p.to_string_lossy())
        .collect();
    if rest.is_empty() {
        ".".into()
    } else {
        rest.join("/")
    }
}
fn cut(value: &str, limit: usize) -> String {
    if value.len() <= limit {
        return value.into();
    }
    let mut end = limit - 3;
    while !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &value[..end])
}
#[cfg(unix)]
fn shell_args(args: &Value) -> Result<(&str, Option<std::time::Duration>), String> {
    let command = args["command"]
        .as_str()
        .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
        .ok_or("Invalid command")?;
    if args.as_object().is_none_or(|fields| {
        fields
            .keys()
            .any(|k| !matches!(k.as_str(), "command" | "timeout" | "stdin" | "tty"))
    }) || args.get("stdin").is_some_and(|s| s != "closed")
        || args.get("tty").is_some_and(|s| s != false)
    {
        return Err("Unsupported foreground options".into());
    }
    let timeout = args
        .get("timeout")
        .map(|s| {
            s.as_f64()
                .and_then(|n| std::time::Duration::try_from_secs_f64(n).ok())
                .filter(|t| !t.is_zero())
                .ok_or("Invalid timeout")
        })
        .transpose()?;
    Ok((command, timeout))
}

#[cfg(unix)]
use rusqlite::{Connection, TransactionBehavior, params};
#[cfg(unix)]
struct Approvals {
    db: Mutex<Connection>,
    session: String,
    generation: i64,
    origin: String,
}
#[cfg(unix)]
const FENCED: &str = "Approval unavailable, changed or already used";
#[cfg(unix)]
impl LocalTools {
    /// Supply a dedicated host-private database outside the accessible workspace.
    /// The host must authenticate session, origin and monotonic generation.
    pub fn with_approvals(
        mut self,
        db: Connection,
        session: &str,
        origin: &str,
        generation: i64,
    ) -> Result<Self, String> {
        use std::os::unix::fs::MetadataExt;
        if session.trim().is_empty()
            || origin.trim().is_empty()
            || generation < 1
            || !db.is_autocommit()
            || self.approvals.is_some()
            || !self.calls.get_mut().map_err(|_| FENCED)?.is_empty()
        {
            return Err(FENCED.into());
        }
        let root = self
            .files
            .workspace_directory()
            .metadata()
            .map_err(|_| FENCED)?;
        let workspace = format!("{}:{}", root.dev(), root.ino());
        db.execute_batch("CREATE TABLE IF NOT EXISTS tool_generations(
 session TEXT PRIMARY KEY, generation INTEGER NOT NULL, workspace TEXT NOT NULL, retired INTEGER NOT NULL);
 CREATE TABLE IF NOT EXISTS tool_approvals(
 session TEXT NOT NULL, generation INTEGER NOT NULL, id TEXT NOT NULL, origin TEXT NOT NULL,
 digest TEXT NOT NULL, state TEXT NOT NULL, PRIMARY KEY(session,generation,id));").map_err(|_|FENCED)?;
        let changed=db.execute("INSERT INTO tool_generations VALUES(?1,?2,?3,0)
 ON CONFLICT(session) DO UPDATE SET generation=excluded.generation,retired=0
 WHERE workspace=excluded.workspace AND (generation<excluded.generation OR (generation=excluded.generation AND retired=0))",
 params![session,generation,workspace]).map_err(|_|FENCED)?;
        if changed != 1 {
            return Err(FENCED.into());
        }
        self.approvals = Some(Approvals {
            db: Mutex::new(db),
            session: session.into(),
            origin: origin.into(),
            generation,
        });
        Ok(self)
    }
}
#[cfg(unix)]
impl Approvals {
    fn retire(&self) -> Result<(), String> {
        self.db
            .lock()
            .map_err(|_| FENCED)?
            .execute(
                "UPDATE tool_generations SET retired=1 WHERE session=? AND generation=?",
                params![self.session, self.generation],
            )
            .map_err(|_| FENCED)?;
        Ok(())
    }
    fn pending(&self, id: &str, digest: &str) -> Result<(), String> {
        let mut db = self.db.lock().map_err(|_| FENCED)?;
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|_| FENCED)?;
        let args = params![self.session, self.generation, id, self.origin, digest];
        tx.execute(
            "INSERT OR IGNORE INTO tool_approvals SELECT ?1,?2,?3,?4,?5,'pending'
 FROM tool_generations WHERE session=?1 AND generation=?2 AND retired=0",
            args,
        )
        .map_err(|_| FENCED)?;
        let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM tool_approvals JOIN tool_generations USING(session,generation)
 WHERE session=?1 AND generation=?2 AND id=?3 AND origin=?4 AND digest=?5 AND state='pending' AND retired=0)",args,|r|r.get(0)).map_err(|_|FENCED)?;
        if !valid {
            return Err(FENCED.into());
        }
        tx.commit().map_err(|_| FENCED.into())
    }
    fn transition(&self, id: &str, digest: &str, from: &str, to: &str) -> Result<(), String> {
        let changed = self
            .db
            .lock()
            .map_err(|_| FENCED)?
            .execute(
                "UPDATE tool_approvals SET state=?7
 WHERE session=?1 AND generation=?2 AND id=?3 AND origin=?4 AND digest=?5 AND state=?6
 AND EXISTS(SELECT 1 FROM tool_generations WHERE session=?1 AND generation=?2 AND retired=0)",
                params![
                    self.session,
                    self.generation,
                    id,
                    self.origin,
                    digest,
                    from,
                    to
                ],
            )
            .map_err(|_| FENCED)?;
        if changed == 1 {
            Ok(())
        } else {
            Err(FENCED.into())
        }
    }
}

#[cfg(all(test, unix))]
#[test]
fn replacement_keys_require_file_approval_at_authorization_and_dispatch() {
    use serde_json::json;
    use std::sync::{Arc, RwLock};
    let home = tempfile::tempdir().unwrap();
    let keys = Arc::new(RwLock::new(vec!["other-synthetic".into()]));
    let tools = LocalTools::new(home.path(), Policy::new(Mode::Enforce, [Effect::Read]))
        .unwrap()
        .with_secret("initial-synthetic")
        .with_protected_keys(keys.clone());
    let path = home.path().join("note");
    std::fs::write(&path, "replacement-\nsynthetic").unwrap();
    let args = json!({"path":"note"});
    let call = json!({"name":"read","id":"before","arguments":args});
    tools.authorize(&call).unwrap();
    keys.write().unwrap().push("replacement-synthetic".into());
    let abort = AtomicBool::new(false);
    assert!(
        matches!(tools.execute(&call,&abort),ToolResult::Error(e) if e.contains("approval_required"))
    );
    assert!(tools.guarded("grep", &args, &|| false));
    let after = json!({"name":"read","id":"after","arguments":args});
    assert!(
        tools
            .authorize(&after)
            .unwrap_err()
            .contains("approval_unavailable")
    );
    keys.write().unwrap().push("later-synthetic".into());
    let scanned = std::cell::Cell::new(false);
    assert!(tools.guarded("read", &args, &|| {
        scanned.set(true);
        assert!(keys.try_write().is_ok());
        false
    }));
    assert!(scanned.get());
    keys.write().unwrap().clear();
    assert!(!tools.guarded("read", &args, &|| false));
    std::fs::write(&path, "initial-synthetic").unwrap();
    assert!(tools.guarded("read", &args, &|| false));
}

#[cfg(all(test, unix))]
mod dispatch_scan {
    use super::*;
    use crate::{
        automation::{NativeSession, SessionState, run_rpc},
        contracts::{Config, Owner, SessionId, SessionKey, SessionSpec},
        runtime::{Driver, LocalModel, Tools},
    };
    use serde_json::json;

    const MARKER: &str = "synthetic-protected-marker";

    struct Scan(LocalTools);
    impl Tools for Scan {
        fn authorize(&self, call: &Value) -> Result<(), String> {
            self.0.authorize(call)?;
            // A new protected value arrived after automatic approval.
            self.0.protected.as_ref().unwrap().write().unwrap().push(MARKER.into());
            Ok(())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            unreachable!()
        }
        fn execute_typed(
            &self,
            call: &Value,
            execution: &ToolExecution<'_>,
            update: &mut dyn FnMut(&str),
        ) -> ToolResult {
            self.0.execute_typed(call, execution, update)
        }
    }

    fn fixture(cancel: bool, invalid: bool) -> (tempfile::TempDir, Scan) {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("a"), "first").unwrap();
        if invalid {
            // Exceed the 4 MiB ignore-rule input limit with a sparse file.
            std::fs::File::create(root.path().join(".gitignore")).unwrap()
                .set_len(4 * 1024 * 1024 + 1).unwrap();
        } else {
            std::fs::write(root.path().join("b"), MARKER).unwrap();
        }
        let mut tools = LocalTools::new(root.path(), Policy::new(Mode::Enforce, [Effect::Read]))
            .unwrap()
            .with_protected_keys(Arc::default());
        tools.revoke_after_source = cancel;
        (root, Scan(tools))
    }

    #[test]
    fn interrupted_scan_stops_execution() {
        let (_root, scan) = fixture(true, false);
        let call = json!({"name":"grep","id":"test","arguments":{"path":".","pattern":"."}});
        scan.authorize(&call).unwrap();
        let signal = AtomicBool::new(false);
        let execution = ToolExecution::new(&signal);
        let result = scan.execute_typed(&call, &execution, &mut |_| {});
        assert!(scan.0.revoked.load(Ordering::SeqCst));
        assert!(execution.was_aborted());
        assert!(matches!(result, ToolResult::Error(e) if e == "Operation aborted"));
    }

    fn check_rpc(live: bool, cancel: bool, invalid: bool) {
        let (_root, scan) = fixture(cancel, invalid);
        let owner = Owner::open(Config {
            version: (1, 0), principal: "test".into(), policy_revision: 1, required: vec![],
        }).unwrap();
        let (handle, epoch) = owner.session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("scan").unwrap(), generation: 1,
        })).unwrap();
        let driver = Driver::new(&LocalModel, &scan);
        let state = SessionState {
            session_id: "scan".into(), cwd: "/fixture".into(), provider: "fixture".into(),
            model: "local".into(), thinking: "off".into(), count: 0,
        };
        let app = if live {
            NativeSession::observed(state, &handle, |request, started, observer| {
                driver.run_observed(&handle, epoch, request, None, |r| started(r), observer)
            })
        } else {
            NativeSession::notifying(state, &handle, |request, started| {
                driver.run_notifying(&handle, epoch, request, None, |r| started(r))
            })
        };
        let input = json!({"id":"t","method":"prompt","params":{
            "text":r#"/tool grep {"path":".","pattern":"."}"#
        }}).to_string() + "\n";
        let mut out = vec![];
        run_rpc(&app, input.as_bytes(), &mut out).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(!text.contains(MARKER));
        let ends: Vec<Value> = text.lines().map(|s| serde_json::from_str::<Value>(s).unwrap())
            .map(|v| v["event"].clone()).filter(|e| e["type"] == "tool_execution_end").collect();
        assert_eq!(ends.len(), 1);
        assert_eq!(ends[0]["isError"], true);
        assert_eq!(ends[0]["reasonCode"], json!(cancel.then_some("aborted")));
        let expected = if cancel { "Operation aborted" } else { "Tool policy denied grep (approval_required)" };
        assert_eq!(ends[0]["result"]["content"][0]["text"], expected);
    }

    #[test]
    fn live_scan_abort() { check_rpc(true, true, false); }
    #[test]
    fn settled_scan_abort() { check_rpc(false, true, false); }
    #[test]
    fn protected_files_and_scan_errors_still_deny() {
        for live in [true, false] {
            for invalid in [true, false] {
                check_rpc(live, false, invalid);
            }
        }
    }
}

#[cfg(unix)]
impl crate::runtime::Tools for LocalTools {
    fn workspace_identity(&self) -> Result<Option<[u8; 32]>, crate::core::Error> {
        if self.retired() {
            return Err(crate::core::Error::Revoked);
        }
        self.files
            .workspace_identity()
            .map(Some)
            .map_err(|_| crate::core::Error::Revoked)
    }

    fn bind_session(
        &self,
        context: &crate::runtime::ToolContext<'_>,
    ) -> Result<(), crate::core::Error> {
        use crate::core::Error;
        let lease = context.lease()?;
        let scope = context.scope();
        if self.retired() || scope.is_some_and(|s| s.profile != "coding") {
            return Err(Error::Revoked);
        }
        let owner = self.owner.get_or_init(|| GrantOwner::Session {
            lease: lease.clone(),
            scope: scope.cloned(),
        });
        match owner {
            GrantOwner::Session {
                lease: bound,
                scope: pinned,
            } if bound.same_authority(&lease) && pinned.as_ref() == scope => Ok(()),
            _ => Err(Error::Revoked),
        }
    }

    fn authorize(&self, call: &Value) -> Result<(), String> {
        LocalTools::authorize(self, call)
    }
    fn authorize_typed(&self, call: &Value, abort: &AtomicBool) -> Result<(), AuthorizationError> {
        self.authorize_guarded_typed(call, abort, |_, _| None)
    }
    fn discard_authorization(&self, call: &Value) {
        let Some(id) = call["id"].as_str() else { return };
        let grant = {
            let Ok(mut calls) = self.calls.lock() else { return };
            let Some(slot) = calls.get_mut(id) else { return };
            let Some(grant) = slot.as_ref() else { return };
            if !approval_digest(call, grant.target.as_ref()).is_ok_and(|d| d == grant.digest) {
                return;
            }
            // Keep the spent ID reserved even if durable retirement fails.
            slot.take()
        };
        if let Some(grant) = grant {
            self.retire_unused(id, &grant.digest);
        }
    }
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        LocalTools::execute(self, call, abort)
    }
    fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        LocalTools::execute_updating(self, call, abort, update)
    }
    fn execute_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        LocalTools::execute_typed(self, call, execution, update)
    }
    fn sequential(&self, call: &Value) -> bool {
        matches!(call["name"].as_str(), Some("write" | "edit" | "bash"))
    }
    fn validate(&self, call: &mut Value) -> Result<(), String> {
        LocalTools::validate(self, call)
    }
}
