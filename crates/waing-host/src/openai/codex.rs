//! Signed-in ChatGPT Responses. The credential resolver owns account extraction.
use super::{
    anthropic_oauth::{Grant, Subscription, valid_header},
    *,
};
use std::{process::Command, sync::OnceLock};
use crate::credentials::Resolved;

const PROVIDER: &str = "openai-codex";
const PATH: &str = "/backend-api/codex/responses";

#[derive(Clone)]
pub struct Codex {
    client: Subscription,
    model: Arc<str>,
    account: Arc<str>,
    session: Option<Arc<str>>,
}

impl Codex {
    pub fn new(model: &str, credential: &Resolved) -> Result<Self, Error> {
        Self::from_grant(model, credential.into(), credential.account_id())
    }

    fn from_grant(
        model: &str,
        credential: Grant<'_>,
        account: Option<&str>,
    ) -> Result<Self, Error> {
        let client = Subscription::new(PROVIDER, Protocol::Codex, model, credential, |_| {
            Ok(format!("https://chatgpt.com{PATH}"))
        })?;
        let account = account
            .filter(|s| valid_header(s, 256))
            .ok_or(Error::Invalid)?;
        Ok(Self {
            client,
            model: model.into(),
            account: account.into(),
            session: None,
        })
    }

    #[cfg(any(test, debug_assertions))]
    #[doc(hidden)]
    pub fn loopback(model: &str, port: u16) -> Result<Self, Error> {
        let client = Subscription::loopback(PROVIDER, Protocol::Codex, model, port, PATH)?;
        Ok(Self {
            client,
            model: model.into(),
            account: "loopback-account".into(),
            session: None,
        })
    }

    pub fn with_session(mut self, id: &str) -> Result<Self, Error> {
        if !valid_header(id, 128) {
            return Err(Error::Invalid);
        }
        self.session = Some(id.into());
        Ok(self)
    }

    pub fn with_tools(mut self, tools: Vec<Value>) -> Result<Self, Error> {
        self.client.set_tools(tools)?;
        Ok(self)
    }

    pub fn with_generation_params(mut self, raw: Value) -> Result<Self, Error> {
        self.client.set_generation_params(raw)?;
        Ok(self)
    }

    pub fn with_instructions(mut self, text: &str) -> Self {
        self.client.instructions = text.into();
        self
    }
}

// Python uses platform.system(), release() and machine(). Never search a
// caller-controlled PATH or pass the process environment to the helper.
fn user_agent() -> &'static str {
    static AGENT: OnceLock<String> = OnceLock::new();
    AGENT.get_or_init(|| {
        let system = if cfg!(target_os = "macos") {
            "darwin"
        } else {
            std::env::consts::OS
        };
        let machine = if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            "arm64"
        } else {
            std::env::consts::ARCH
        };
        let release = Command::new("/usr/bin/uname")
            .arg("-r")
            .env_clear()
            .output()
            .ok()
            .filter(|out| out.status.success())
            .and_then(|out| String::from_utf8(out.stdout).ok())
            .filter(|s| valid_header(s.trim(), 256))
            .unwrap_or_default();
        format!(
            "User-Agent: waing ({system} {}; {machine})",
            release.trim()
        )
    })
}

impl runtime::Model for Codex {
    fn summarize(&self, call: &crate::compaction::Call<'_>) -> Response {
        let prompt = Message {
            role: "user".into(),
            fields: serde_json::Map::from_iter([("content".into(), json!(call.prompt))]),
        };
        if call.system.is_some()
            && (call.model.provider != PROVIDER || call.model.id != self.model.as_ref())
        {
            return providers::Decoder::default().finish(
                Protocol::Codex,
                PROVIDER,
                &self.model,
                call.cancel,
                Some("Branch summary model does not match the bound Codex model"),
            );
        }

        // Summary options do not carry the chat's tools or cache key.
        // Keep the Codex wire builder's omission of max_output_tokens.
        let mut request = self
            .clone()
            .with_instructions(call.system.unwrap_or_default());
        request.session = None;
        request
            .client
            .set_tools(Vec::new())
            .expect("an empty tool list is valid");
        request.client.clear_generation_params();
        request.respond(&[prompt], call.cancel, &mut |_| {})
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
}

impl Codex {
    fn request(
        &self,
        history: &[Message],
        abort: &AtomicBool,
        emit: &mut dyn FnMut(&str),
    ) -> waing_ai::stream::Outcome {
        // Python prefers the explicit system prompt, then the first nonblank
        // system/developer message. prepare_for supplies the final fallback.
        let mut client = self.client.clone();
        let instruction = |m: &Message| matches!(m.role.as_str(), "system" | "developer");
        if client.instructions.trim().is_empty() {
            client.instructions = history
                .iter()
                .filter(|m| instruction(m))
                .map(|m| match m.fields.get("content") {
                    Some(Value::Array(parts)) => parts
                        .iter()
                        .filter_map(|part| part.as_str().or_else(|| part["text"].as_str()))
                        .collect::<Vec<_>>()
                        .join("\n"),
                    _ => m.text(),
                })
                .find(|s| !s.trim().is_empty())
                .unwrap_or_default()
                .into();
        }
        let filtered: Vec<Message>;
        let history = if history.iter().any(instruction) {
            filtered = history
                .iter()
                .filter(|m| !instruction(m))
                .cloned()
                .collect();
            &filtered[..]
        } else {
            history
        };
        client.respond(history, abort, emit, &[&self.account], |body, headers| {
            headers.extend([
                format!("chatgpt-account-id: {}", self.account),
                "originator: waing".into(),
                user_agent().into(),
                "OpenAI-Beta: responses=experimental".into(),
            ]);
            if let Some(session) = &self.session {
                headers.push(format!("session-id: {session}"));
                headers.push(format!("x-client-request-id: {session}"));
                body["prompt_cache_key"] = json!(session.chars().take(64).collect::<String>());
            }
        })
    }
}

#[cfg(test)]
mod tests;
