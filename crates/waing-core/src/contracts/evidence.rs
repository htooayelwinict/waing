//! Explicit historical evidence. Returned text is untrusted data, never a
//! message, approval, or instruction. This API has no execution or write path.
use super::{Message, sessions::Session};
use crate::compaction::clean;
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope<'a> {
    pub principal: &'a str,
    pub account: &'a str,
    pub bot: &'a str,
    pub profile: &'a str,
    pub session: &'a str,
    pub head: &'a str,
}

#[derive(Clone, Copy)]
pub enum Query<'a> {
    Entry(&'a str),
    /// Exact SDK operation key on a saved transcript row. This is evidence
    /// about a turn, never proof of effect settlement.
    Operation(&'a str),
    Search(&'a str),
}

#[derive(Clone, Copy)]
pub struct Budget {
    pub count: usize,
    pub bytes: usize,
    /// Reserve the host envelope first. Charge one token per serialized byte
    /// of the JSON array, including escaping, metadata and separators.
    pub remaining_tokens: usize,
    /// Maximum number of recent ancestry rows considered after journal load.
    pub scan: usize,
}

#[derive(Debug, Serialize)]
pub struct Excerpt {
    pub source: String,
    pub text: String,
    pub truncated: bool,
}

pub enum Check<'a> {
    Begin,
    Source(&'a str),
    /// Reject a whole source containing a protected value before matching
    /// or clipping. Checked both on original text and public projection.
    Text(&'a str),
    Release(&'a [Excerpt]),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Unavailable;

// Inspect every opening angle independently, including after a comparison.
// Use the same boundaries for validation and removal. Decline ambiguous tags.
fn public_text(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let mut inside = None;
    let mut copied = 0;
    let mut out = String::new();
    for (pos, _) in lower.match_indices('<') {
        let part = lower[pos + 1..].trim_start();
        let tag = part
            .split(|c: char| c.is_whitespace() || matches!(c, '>' | '<'))
            .next()?;
        let name = tag.trim_start_matches('/');
        if !matches!(
            name,
            "think" | "thinking" | "thought" | "reasoning" | "reasoning_scratchpad"
        ) {
            continue;
        }
        let end = pos + lower[pos..].find('>')? + 1;
        if pos < copied || lower[pos + 1..end].contains('<') {
            return None;
        }
        if tag.starts_with('/') {
            if inside.take() != Some(name) {
                return None;
            }
        } else {
            if inside.replace(name).is_some() {
                return None;
            }
            out.push_str(&text[copied..pos]);
        }
        copied = end;
    }
    if inside.is_some() {
        return None;
    }
    out.push_str(&text[copied..]);
    Some(clean(&out))
}

impl Session {
    /// The trusted host must bind scope to the caller and this store, check
    /// current grants before lookup, check retention per source, and recheck
    /// all permissions and host-specific secrets together at release.
    pub fn evidence(
        &self,
        scope: Scope<'_>,
        query: Query<'_>,
        budget: Budget,
        mut authorize: impl FnMut(&Scope<'_>, Check<'_>) -> bool,
    ) -> Result<Vec<Excerpt>, Unavailable> {
        let needle = match query {
            Query::Entry(s) | Query::Operation(s) | Query::Search(s) => s,
        };
        let cap = budget.bytes.min(budget.remaining_tokens);
        if [
            scope.principal,
            scope.account,
            scope.bot,
            scope.profile,
            scope.session,
            scope.head,
            needle,
        ]
        .iter()
        .any(|s| s.trim().is_empty())
            || budget.count == 0
            || budget.scan == 0
            || cap < 2
            || !authorize(&scope, Check::Begin)
            || !self.current_source(scope.session, scope.head)
        {
            return Err(Unavailable);
        }
        let chat = self.original_source().map_err(|_| Unavailable)?;
        let mut out = Vec::new();
        let mut remaining = cap - 2;
        for row in chat
            .lineage()
            .map_err(|_| Unavailable)?
            .into_iter()
            .rev()
            .take(budget.scan)
        {
            if out.len() >= budget.count {
                break;
            }
            let id = row["id"].as_str().ok_or(Unavailable)?;
            if row["type"] != "message"
                || !authorize(&scope, Check::Source(id))
                || clean(id) != id
                || id.contains('<')
                || matches!(query,Query::Entry(key) if key!=id)
                || matches!(query,Query::Operation(key) if row["nativeOperation"]!=key)
            {
                continue;
            }
            let message: Message =
                serde_json::from_value(row["message"].clone()).map_err(|_| Unavailable)?;
            if !matches!(message.role.as_str(), "user" | "assistant" | "toolResult")
                || ["excludeFromContext", "exclude_from_context"]
                    .iter()
                    .any(|key| message.fields.get(*key).is_some_and(|v| v != false))
            {
                continue;
            }
            let raw = message.text();
            if !authorize(&scope, Check::Text(&raw)) {
                continue;
            }
            let Some(text) = public_text(&raw) else {
                continue;
            };
            if text.trim().is_empty() || !authorize(&scope, Check::Text(&text)) {
                continue;
            }
            let start = if let Query::Search(s) = query {
                let Some(pos) = text.find(s) else { continue };
                pos
            } else {
                0
            };
            let mut excerpt = Excerpt {
                source: id.to_owned(),
                text: String::new(),
                truncated: true,
            };
            let size = serde_json::to_vec(&excerpt).map_err(|_| Unavailable)?.len()
                + usize::from(!out.is_empty());
            let Some(room) = remaining.checked_sub(size) else {
                break;
            };
            let mut used = 0;
            for ch in text[start..].chars() {
                let n = match ch {
                    '"' | '\\' | '\n' | '\t' | '\r' | '\u{8}' | '\u{c}' => 2,
                    '\0'..='\u{1f}' => 6,
                    _ => ch.len_utf8(),
                };
                if n > room - used {
                    break;
                }
                excerpt.text.push(ch);
                used += n;
            }
            // JSON false takes one more byte than true.
            if start == 0 && excerpt.text.len() == text.len() {
                if used == room {
                    excerpt.text.pop();
                    used = serde_json::to_string(&excerpt.text)
                        .map_err(|_| Unavailable)?
                        .len()
                        - 2;
                } else {
                    excerpt.truncated = false;
                    used += 1;
                }
            }
            if excerpt.text.is_empty()
                || matches!(query,Query::Search(s) if !excerpt.text.contains(s))
            {
                break;
            }
            remaining -= size + used;
            out.push(excerpt);
        }
        if !authorize(&scope, Check::Release(&out))
            || !self.current_source(scope.session, scope.head)
        {
            return Err(Unavailable);
        }
        Ok(out)
    }
}

impl crate::Session {
    /// Read only the host-authorized ancestry at the expected journal head.
    /// The host must bind the journal to this task and branch, check current
    /// grants and retention, and repeat its checks at release. A confirmed
    /// restriction is not itself a grant to read any source.
    ///
    /// Core also fences the entire lookup against session takeover, membership
    /// loss and changed scope confirmations. No callback runs under a Core lock.
    pub fn evidence(
        &self,
        journal: &Session,
        binding: &crate::constraints::Scope,
        head: &str,
        query: Query<'_>,
        budget: Budget,
        mut authorize: impl FnMut(&Scope<'_>, Check<'_>) -> bool,
    ) -> Result<Vec<Excerpt>, Unavailable> {
        if binding.branch.trim().is_empty() || binding.task.trim().is_empty() {
            return Err(Unavailable);
        }
        let lease = self
            .0
            .constraint_lease(self.1, binding)
            .ok_or(Unavailable)?;
        let confirmation = || -> Result<Option<super::DecisionId>, Unavailable> {
            let db = self.0.owner.lock().map_err(|_| Unavailable)?;
            let timeline = db.sessions.get(&self.0.key).ok_or(Unavailable)?;
            if !lease.same_authority(&timeline.tool_lease) {
                return Err(Unavailable);
            }
            if !timeline.requires_constraints() {
                return Ok(None);
            }
            let (id, _) = timeline.confirmed_scope(binding).map_err(|_| Unavailable)?;
            Ok(Some(id.clone()))
        };
        let initial = confirmation()?;
        let scope = Scope {
            principal: &binding.principal,
            account: &binding.account,
            bot: &binding.bot,
            profile: &binding.profile,
            session: binding.session.id.as_str(),
            head,
        };
        let current = || confirmation().is_ok_and(|id| id == initial);
        let rows = journal.evidence(scope, query, budget, |s, check| {
            current() && authorize(s, check) && current()
        })?;
        current().then_some(rows).ok_or(Unavailable)
    }
}
