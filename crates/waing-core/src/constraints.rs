//! Trusted host decisions for a single task. No message or model response
//! can install a binding. Restrictions can only narrow normal tool approval.
use crate::{Handle, SessionKey, ToolLease, r#loop::Response};
use serde_json::{Value, json};
use std::collections::HashSet;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Scope {
    pub session: SessionKey,
    pub principal: String,
    pub policy_revision: u64,
    pub account: String,
    pub bot: String,
    pub profile: String,
    pub branch: String,
    pub task: String,
}

/// A current, confirmed restriction. Versions and times come from the host.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub struct Restriction {
    pub id: String,
    pub source: String,
    pub version: u64,
    pub effective: u64,
    pub expires: Option<u64>,
    pub instruction: String,
    pub denied_tools: Vec<String>,
}

pub struct Snapshot {
    pub scope: Scope,
    pub now: u64,
    pub rules: Vec<Restriction>,
}

#[derive(Clone, Copy)]
pub enum Boundary<'a> {
    Send,
    Summary,
    Approval(&'a Value),
    Execution(&'a Value),
}

#[derive(Debug)]
pub struct Unavailable;

impl Unavailable {
    /// Stop an independently requested summary without a provider retry.
    pub fn response(self) -> Response {
        refused(UNAVAILABLE)
    }
}

/// The host must load the complete current set, including only confirmed,
/// unrevoked and unsuperseded versions. Missing proof, conflicts or an
/// unauthorized operation must return Err, including after restart. At tool
/// boundaries also check equivalent effects through aliases and arguments.
#[derive(Clone, Copy)]
pub struct Binding<'a> {
    pub scope: &'a Scope,
    pub load: &'a (dyn Fn(Boundary<'_>) -> Result<Snapshot, Unavailable> + Sync),
    /// Reserved by the host before allocating space to optional context.
    pub reserved_tokens: usize,
}

pub(crate) const UNAVAILABLE: &str =
    "Mandatory constraints unavailable. Reconfirm before continuing.";
pub(crate) const UNSUPPORTED: &str = "Model cannot carry mandatory constraints.";

pub(crate) fn refused(reason: &str) -> Response {
    Response {
        message: crate::Message {
            role: "assistant".into(),
            fields: serde_json::Map::from_iter([
                ("content".into(), json!([])),
                ("stop_reason".into(), json!("error")),
                ("error_message".into(), json!(reason)),
                ("retryable".into(), json!(false)),
            ]),
        },
        events: vec!["start", "error"],
    }
}

pub(crate) struct Guard<'a> {
    handle: Handle,
    epoch: u64,
    binding: Binding<'a>,
    lease: Option<ToolLease>,
    // A denied summary stops this invocation, including retries and fallback.
    summary_failure: std::sync::OnceLock<&'static str>,
}
impl<'a> Guard<'a> {
    pub fn new(binding: Binding<'a>, handle: &Handle, epoch: u64) -> Self {
        Self {
            binding,
            handle: handle.clone(),
            epoch,
            lease: handle.constraint_lease(epoch, binding.scope),
            summary_failure: Default::default(),
        }
    }

    pub fn summary_failure(&self) -> Option<&'static str> {
        self.summary_failure.get().copied()
    }
    pub fn check(&self, boundary: Boundary<'_>) -> Result<String, &'static str> {
        Ok(self.resolve(boundary)?.0)
    }
    fn resolve(&self, boundary: Boundary<'_>) -> Result<(String, Vec<Restriction>), &'static str> {
        if let Some(reason) = self.summary_failure() {
            return Err(reason);
        }
        let scope = self.binding.scope;
        let lease = self.lease.as_ref().ok_or(UNAVAILABLE)?;
        if lease.revoked()
            || [
                &scope.principal,
                &scope.bot,
                &scope.account,
                &scope.profile,
                &scope.branch,
                &scope.task,
            ]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Err(UNAVAILABLE);
        }
        let snapshot = (self.binding.load)(boundary).map_err(|_| UNAVAILABLE)?;
        if snapshot.scope != *scope || lease.revoked() {
            return Err(UNAVAILABLE);
        }
        self.handle
            .verify_confirmation(self.epoch, &snapshot, None)
            .map_err(|_| UNAVAILABLE)?;
        let mut ids = HashSet::new();
        let mut instructions = String::new();
        for rule in &snapshot.rules {
            if rule.id.trim().is_empty()
                || rule.source.trim().is_empty()
                || rule.version == 0
                || !ids.insert(&rule.id)
                || rule.instruction.trim().is_empty()
                || rule.effective > snapshot.now
                || rule.expires.is_some_and(|end| end <= snapshot.now)
                || rule.denied_tools.iter().any(|name| name.trim().is_empty())
            {
                return Err(UNAVAILABLE);
            }
            if let Boundary::Approval(call) | Boundary::Execution(call) = boundary {
                let name = call["name"].as_str().ok_or(UNAVAILABLE)?;
                if rule.denied_tools.iter().any(|tool| tool == name) {
                    return Err("Action blocked by confirmed restriction.");
                }
            }
            if instructions.is_empty() {
                instructions.push_str("Mandatory host constraints:")
            }
            instructions.push_str("\n- ");
            instructions.push_str(&rule.instruction);
            // Conservative upper bound, independent of model tokenizer.
            if instructions.len() > self.binding.reserved_tokens {
                return Err("Mandatory constraints exceed the reserved context budget.");
            }
        }
        if lease.revoked() {
            return Err(UNAVAILABLE);
        }
        Ok((instructions, snapshot.rules))
    }
}

/// Recheck the same confirmed set on every summary route, including retries,
/// and again at publication. Never put policy text in historical summaries.
pub(crate) struct SummaryPermit<'a> {
    guard: Option<&'a Guard<'a>>,
    rules: Vec<Restriction>,
}
impl<'a> SummaryPermit<'a> {
    pub fn new(guard: Option<&'a Guard<'a>>) -> Result<Self, &'static str> {
        let rules = match guard {
            Some(g) => {
                g.resolve(Boundary::Summary)
                    .inspect_err(|reason| {
                        let _ = g.summary_failure.set(reason);
                    })?
                    .1
            }
            None => vec![],
        };
        Ok(Self { guard, rules })
    }
    pub fn valid(&self) -> bool {
        if let Some(guard) = self.guard
            && !guard
                .resolve(Boundary::Summary)
                .is_ok_and(|(_, rules)| rules == self.rules)
        {
            let _ = guard.summary_failure.set(UNAVAILABLE);
            return false;
        }
        true
    }
}

pub(crate) struct SummaryModel<'a>(pub &'a dyn crate::runtime::Model, pub &'a SummaryPermit<'a>);
impl crate::runtime::Model for SummaryModel<'_> {
    fn respond(
        &self,
        _: &[crate::Message],
        _: &std::sync::atomic::AtomicBool,
        _: &mut dyn FnMut(&str),
    ) -> Response {
        refused(UNSUPPORTED)
    }
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        if self.1.valid() {
            self.0.summarize(call)
        } else {
            refused(UNAVAILABLE)
        }
    }
}

pub(crate) fn is_confirmation(id: &crate::DecisionId) -> bool {
    id.as_str()
        .strip_prefix("constraints-v1-")
        .and_then(|suffix| suffix.split_once('-'))
        .is_some_and(|(scope, revision)| {
            scope.len() == 64
                && scope
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                && revision.len() == 20
                && revision.bytes().all(|b| b.is_ascii_digit())
                && revision.parse::<u64>().is_ok_and(|v| v > 0)
        })
}

impl Scope {
    pub(crate) fn confirmation_prefix(&self) -> Result<String, Unavailable> {
        use sha2::{Digest, Sha256};
        let bytes = serde_json::to_vec(self).map_err(|_| Unavailable)?;
        Ok(format!("constraints-v1-{:x}", Sha256::digest(bytes)))
    }
}

impl Snapshot {
    /// Bind one host-confirmed replacement of the entire scoped rule set to
    /// the existing decision journal. Each proposal uses a new revision.
    /// The trusted confirmation UI must present the actual set, including
    /// explicit removal of restrictions. Never take decisions from a model.
    pub fn confirmation(
        &self,
        revision: u64,
    ) -> Result<(crate::DecisionId, [u8; 32]), Unavailable> {
        use sha2::{Digest, Sha256};
        if revision == 0
            || self
                .rules
                .iter()
                .any(|r| r.effective > self.now || r.expires.is_some_and(|end| end <= self.now))
        {
            return Err(Unavailable);
        }
        let prefix = self.scope.confirmation_prefix()?;
        let id =
            crate::DecisionId::new(&format!("{prefix}-{revision:020}")).map_err(|_| Unavailable)?;
        // Current time is supplied afresh. The effective interval itself
        // belongs to the confirmed content, including both boundaries.
        let bytes =
            serde_json::to_vec(&("waing.constraints.v1", &id, &self.scope, &self.rules))
                .map_err(|_| Unavailable)?;
        Ok((id, Sha256::digest(bytes).into()))
    }
}

impl crate::Session {
    /// Verify the host's current copy on every load. The journal stores only
    /// the scoped decision ID and digest. Losing the host copy, a policy
    /// change or any mismatch requires reconfirmation.
    pub fn confirmed_snapshot(
        &self,
        candidate: Snapshot,
        revision: u64,
    ) -> Result<Snapshot, Unavailable> {
        self.0
            .verify_confirmation(self.1, &candidate, Some(revision))
            .map_err(|_| Unavailable)?;
        Ok(candidate)
    }
}
