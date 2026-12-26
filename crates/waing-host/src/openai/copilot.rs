//! GitHub Copilot advertises a wire API per model, even within a model family.
use super::{
    anthropic_oauth::{Grant, Subscription},
    *,
};
use std::sync::OnceLock;
use crate::{
    credentials::Resolved,
    models::{Model, catalog},
};

const PROVIDER: &str = "github-copilot";

fn domain(host: &str) -> bool {
    host.len() <= 253
        && host.contains('.')
        && host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with("xn--")
                && label.len() <= 63
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        })
        && host
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_lowercase()))
}

// A token may select a regional Copilot endpoint. It must not redirect its
// own Authorization header to an unrelated origin or override the URL path.
fn base(access: &str, enterprise: Option<&str>) -> Result<String, Error> {
    if enterprise.is_some_and(|d| !domain(d)) {
        return Err(Error::Invalid);
    }
    let mut proxies = access
        .split(';')
        .filter_map(|field| field.strip_prefix("proxy-ep="));
    let host = if let Some(proxy) = proxies.next() {
        let scoped = |host: &str| {
            host.ends_with(".githubcopilot.com")
                || enterprise.is_some_and(|d| {
                    host == d || host.strip_suffix(d).is_some_and(|s| s.ends_with('.'))
                })
        };
        if !scoped(proxy) || !domain(proxy) || proxies.next().is_some() {
            return Err(Error::Invalid);
        }
        let rewritten = proxy
            .strip_prefix("proxy.")
            .map_or_else(|| proxy.to_owned(), |name| format!("api.{name}"));
        if !scoped(&rewritten) {
            return Err(Error::Invalid);
        }
        rewritten
    } else if let Some(d) = enterprise {
        format!("copilot-api.{d}")
    } else {
        "api.individual.githubcopilot.com".into()
    };
    if !domain(&host) {
        return Err(Error::Invalid);
    }
    Ok(format!("https://{host}"))
}

fn route(model: &str) -> Result<(Protocol, &'static str), Error> {
    static CATALOG: OnceLock<Vec<Model>> = OnceLock::new();
    let api = CATALOG
        .get_or_init(catalog)
        .iter()
        .find(|m| m.provider == PROVIDER && m.id == model)
        .and_then(|m| m.extra.get("api")?.as_str())
        .ok_or(Error::Unsupported)?;
    match Protocol::new(api)? {
        Protocol::Chat => Ok((Protocol::Chat, "/chat/completions")),
        Protocol::Responses => Ok((Protocol::Responses, "/responses")),
        Protocol::Anthropic => Ok((Protocol::Anthropic, "/v1/messages")),
        _ => Err(Error::Unsupported),
    }
}

#[derive(Clone)]
pub struct Copilot(Subscription);

impl Copilot {
    pub fn new(model: &str, credential: &Resolved) -> Result<Self, Error> {
        Self::from_grant(model, credential.into(), credential.enterprise_domain())
    }
    fn from_grant(
        model: &str,
        credential: Grant<'_>,
        enterprise: Option<&str>,
    ) -> Result<Self, Error> {
        let (protocol, path) = route(model)?;
        Subscription::new(PROVIDER, protocol, model, credential, |access| {
            let base = base(access, enterprise)?;
            Ok(format!("{base}{path}"))
        })
        .map(Self)
    }
    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn loopback(model: &str, port: u16) -> Result<Self, Error> {
        let (protocol, path) = route(model)?;
        Subscription::loopback(PROVIDER, protocol, model, port, path).map(Self)
    }
    pub fn with_tools(mut self, tools: Vec<Value>) -> Result<Self, Error> {
        self.0.set_tools(tools)?;
        Ok(self)
    }
    pub fn with_generation_params(mut self, raw: Value) -> Result<Self, Error> {
        self.0.set_generation_params(raw)?;
        Ok(self)
    }
    pub fn with_instructions(mut self, text: &str) -> Self {
        self.0.instructions = text.into();
        self
    }
}

impl runtime::Model for Copilot {
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        Self(self.0.for_summary()).respond(&[summary_input(call)], call.cancel, &mut |_| {})
    }

    fn respond(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> Response {
        self.request(history, abort, emit).response
    }

    fn stream_measured(
        &self,
        call: runtime::Call<'_>,
        instructions: Option<&str>,
    ) -> (Response, Option<runtime::Measurements>) {
        if let Some(rules) = instructions {
            return (self.stream_constrained(call, rules), None);
        }
        let outcome = self.request(call.history, call.abort, call.text);
        (outcome.response, Some(outcome.measured))
    }

    fn limit_output(&self, tokens: u64) -> bool {
        self.0.lower(tokens)
    }
}

impl Copilot {
    fn request(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> waing_ai::stream::Outcome {
        self.0.respond(history, abort, emit, &[], |body, headers| {
            let initiator = if history.last().is_some_and(|m| m.role != "user") {
                "agent"
            } else {
                "user"
            };
            headers.extend([
                "User-Agent: GitHubCopilotChat/0.35.0".into(),
                "Editor-Version: vscode/1.107.0".into(),
                "Editor-Plugin-Version: copilot-chat/0.35.0".into(),
                "Copilot-Integration-Id: vscode-chat".into(),
                "Openai-Intent: conversation-edits".into(),
                format!("X-Initiator: {initiator}"),
            ]);
            if history.iter().any(|m| {
                matches!(m.role.as_str(), "user" | "toolResult")
                    && m.fields
                        .get("content")
                        .and_then(Value::as_array)
                        .is_some_and(|items| items.iter().any(|item| item["type"] == "image"))
            }) {
                headers.push("Copilot-Vision-Request: true".into());
            }
            // Messages without eager input get the fine-grained streaming
            // beta. Copilot does not take the Claude Code subscription flags.
            if body.get("max_tokens").is_some()
                && body["tools"]
                    .as_array()
                    .and_then(|t| t.first())
                    .is_some_and(|t| {
                        t.get("input_schema").is_some() && t.get("eager_input_streaming").is_none()
                    })
            {
                headers.extend([
                    "accept: application/json".into(),
                    "anthropic-dangerous-direct-browser-access: true".into(),
                    "anthropic-beta: fine-grained-tool-streaming-2025-05-14".into(),
                ]);
            }
        })
    }
}

#[cfg(test)]
mod tests;
