//! The selected model, and the request differences its catalog entry implies.
use super::Protocol;
use serde_json::{Map, Value, json};
use std::sync::OnceLock;
use crate::{
    contracts::Message,
    models::{Model, catalog, providers::normalize},
};

/// The reference's thinking levels, lowest first (`models._EXTENDED_THINKING_LEVELS`).
const LEVELS: [&str; 7] = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
/// The reference's words when a thinking budget has no room.
const MANUAL_THINKING: &str = "Anthropic manual thinking requires max_tokens >= 2048 to preserve the 1024-token minimum thinking budget and response reserve.";

#[derive(Clone, Debug)]
pub struct Target {
    pub(super) protocol: Protocol,
    pub(super) provider: String,
    pub(super) model: String,
    pub(super) images: bool,
    pub(super) reasoning: bool,
    name: String,
    base_url: String,
    compat: Value,
    /// The catalog's limits; zero when the model is not listed.
    max_tokens: u64,
    context_window: u64,
    /// The catalog's names for the thinking levels this model takes.
    levels: Value,
}

impl Target {
    pub(in crate::openai) fn context_window(&self) -> u64 {
        self.context_window
    }

    pub(in crate::openai) fn minimum_output(&self) -> u64 {
        if self.protocol == Protocol::Chat {
            1
        } else {
            16
        }
    }

    /// API-key and subscription clients must check the same final projection,
    /// even when recent usage makes the history estimate look small.
    pub(in crate::openai) fn checked_openai_room(&self, body: &Value) -> Result<u64, &'static str> {
        const INVALID: &str = "Invalid provider request";
        if self.context_window == 0 {
            return Ok(u64::MAX);
        }
        let room = match self.protocol {
            Protocol::Chat => {
                let items = body["messages"].as_array().ok_or(INVALID)?;
                let schemas = body["tools"]
                    .as_array()
                    .map(Vec::as_slice)
                    .unwrap_or_default();
                let used = crate::context::projected_tokens(items, schemas) as u64;
                self.context_window.saturating_sub(used)
            }
            Protocol::Responses | Protocol::Azure | Protocol::Codex => {
                waing_ai::projection::output_room(body, self.context_window, false)
                    .ok_or(INVALID)?
            }
            _ => return Err(INVALID),
        };
        if room < self.minimum_output() {
            return Err("Request exceeds the context window");
        }
        Ok(room)
    }

    /// Catalog capabilities apply when the model is listed. Any other model is
    /// text only, so an image never reaches an endpoint that cannot accept it.
    pub fn new(protocol: Protocol, provider: &str, model: &str) -> Self {
        static MODELS: OnceLock<Vec<Model>> = OnceLock::new();
        let provider = normalize(provider);
        MODELS
            .get_or_init(catalog)
            .iter()
            .find(|m| m.provider == provider && m.id == model)
            .map_or_else(
                || {
                    // What the reference gives a model its catalog does not
                    // list (`cli._env_model_from_config`).
                    let mut unlisted = Model::new(&provider, model);
                    (unlisted.max_tokens, unlisted.context_window) = (8_192, 128_000);
                    Self::from_model(protocol, &unlisted)
                },
                |m| Self::from_model(protocol, m),
            )
    }
    /// For a user-configured model that is absent from the shipped catalog.
    pub fn from_model(protocol: Protocol, m: &Model) -> Self {
        let extra = |k: &str| m.extra.get(k).cloned().unwrap_or_default();
        Self {
            protocol,
            // History and settings may use an alias for the same provider.
            provider: normalize(&m.provider),
            model: m.id.clone(),
            images: m.input.iter().any(|kind| kind == "image"),
            reasoning: extra("reasoning") == true,
            name: m.name.clone(),
            base_url: extra("baseUrl").as_str().unwrap_or_default().into(),
            compat: extra("compat"),
            max_tokens: m.max_tokens,
            context_window: m.context_window,
            levels: extra("thinkingLevelMap"),
        }
    }
    /// The most output this model gives, or the reference's 4,096 when the
    /// catalog does not say.
    pub fn ceiling(&self) -> u64 {
        match self.max_tokens {
            0 => 4096,
            n => n,
        }
    }
    /// The output limit a protocol with an optional limit sends: none for a
    /// model without one, and never under the 16 tokens the Responses API
    /// takes (`responses._openai_sampling_fields`).
    pub fn listed_output_limit(&self, messages: &[Message], tools: &[Value]) -> Option<u64> {
        (self.max_tokens > 0).then(|| {
            Self::responses_output_limit(self.context_window, self.max_tokens, messages, tools)
        })
    }
    pub(in crate::openai) fn responses_output_limit(
        context_window: u64,
        requested: u64,
        messages: &[Message],
        tools: &[Value],
    ) -> u64 {
        Self::clamp_output_limit(context_window, requested, messages, tools).max(16)
    }
    /// What a Responses request says about reasoning while thinking is off
    /// (`responses._openai_reasoning_fields`): nothing for a model that does
    /// not reason or whose catalog entry has no word for off, else that word,
    /// `none` unless the entry names another.
    pub fn reasoning_off(&self) -> Option<Value> {
        if !self.reasoning {
            return None;
        }
        match self.levels.get("off") {
            Some(Value::Null) => None,
            Some(Value::String(word)) => Some(serde_json::json!({"effort": word})),
            _ => Some(serde_json::json!({"effort": "none"})),
        }
    }
    /// The thinking levels this model takes, in the reference's order
    /// (`models.get_supported_thinking_levels`): a level the catalog entry
    /// names as null is not taken, and `xhigh` and `max` only when named.
    pub fn thinking_levels(&self) -> Vec<&'static str> {
        if !self.reasoning {
            return vec!["off"];
        }
        let taken = |level: &&str| match self.levels.get(*level) {
            Some(Value::Null) => false,
            Some(_) => true,
            None => !matches!(*level, "xhigh" | "max"),
        };
        LEVELS.iter().copied().filter(taken).collect()
    }
    /// The level a request for `level` gets on this model
    /// (`models.clamp_thinking_level`): itself when taken, else the next
    /// higher one, else the next lower one. A word that is no level gives
    /// the model's lowest.
    pub fn clamp_thinking(&self, level: &str) -> &'static str {
        let available = self.thinking_levels();
        let lowest = available.first().copied().unwrap_or("off");
        let Some(at) = LEVELS.iter().position(|l| *l == level) else {
            return lowest;
        };
        let mut nearest = LEVELS[at..].iter().chain(LEVELS[..at].iter().rev());
        nearest
            .find(|l| available.contains(*l))
            .copied()
            .unwrap_or(lowest)
    }
    /// What a Responses request says about reasoning at a thinking level
    /// (`responses._openai_reasoning_fields`, with the level made a reasoning
    /// config as `provider_request._optional_transport_fields` makes it).
    /// Off: `reasoning_off`. A level: the catalog's word for it, a summary,
    /// and the encrypted reasoning asked back so that it can be replayed.
    pub fn responses_reasoning(&self, level: &str) -> Map<String, Value> {
        let mut fields = Map::new();
        if !self.reasoning {
            return fields;
        }
        let level = level.trim().to_lowercase();
        if matches!(level.as_str(), "" | "off" | "none") {
            if let Some(off) = self.reasoning_off() {
                fields.insert("reasoning".into(), off);
            }
            return fields;
        }
        // A level the entry names as null goes out as null, as from the
        // reference; the session clamps the level before it gets here.
        let word = self.levels.get(&level).cloned().unwrap_or(json!(level));
        fields.insert(
            "reasoning".into(),
            json!({"effort": word, "summary": "auto"}),
        );
        fields.insert("include".into(), json!(["reasoning.encrypted_content"]));
        fields
    }
    /// Whether a level turns thinking on for this model.
    pub fn thinks(&self, level: &str) -> bool {
        self.reasoning && !matches!(level.trim().to_lowercase().as_str(), "" | "off" | "none")
    }
    /// What an Anthropic request says about thinking at a level, and whether
    /// it needs the interleaved-thinking beta (`anthropic._anthropic_thinking_fields`,
    /// `_anthropic_beta_features`). `max_tokens` is what the request asks for.
    /// Off says nothing. A model that thinks adaptively gets an effort; any
    /// other gets a budget, which needs 2,048 tokens of output to fit in.
    pub fn anthropic_thinking(
        &self,
        level: &str,
        max_tokens: u64,
    ) -> Result<(Map<String, Value>, bool), &'static str> {
        let mut fields = Map::new();
        let level = level.trim().to_lowercase();
        if !self.reasoning || matches!(level.as_str(), "" | "off") {
            return Ok((fields, false));
        }
        if level == "none" {
            // A config that names no effort: thinking is said to be disabled,
            // unless the entry has no off.
            if !matches!(self.levels.get("off"), Some(Value::Null)) {
                fields.insert("thinking".into(), json!({"type": "disabled"}));
            }
            return Ok((fields, false));
        }
        if self.flag("forceAdaptiveThinking", false) {
            let effort = match level.as_str() {
                "minimal" | "low" => "low",
                "medium" => "medium",
                "xhigh" => "xhigh",
                "max" => "max",
                _ => "high",
            };
            fields.insert(
                "thinking".into(),
                json!({"type":"adaptive","display":"summarized"}),
            );
            fields.insert("output_config".into(), json!({"effort": effort}));
            return Ok((fields, false));
        }
        if max_tokens < 2048 {
            return Err(MANUAL_THINKING);
        }
        let budget: u64 = match level.as_str() {
            "low" => 2048,
            "medium" => 8192,
            "high" | "xhigh" | "max" => 16384,
            _ => 1024,
        };
        let budget = budget.min(max_tokens - 1024);
        fields.insert(
            "thinking".into(),
            json!({"type":"enabled","budget_tokens":budget,"display":"summarized"}),
        );
        Ok((fields, true))
    }
    /// The output to ask for: the ceiling, less when the estimated request
    /// leaves less room in the context window. The reference's rule
    /// (`provider_request._requested_max_tokens`, `clamp_max_tokens_to_context`).
    pub fn output_limit(&self, messages: &[Message], tools: &[Value]) -> u64 {
        let ceiling = self.ceiling();
        // Without a limit of its own the reference sends 4,096 as it is.
        if self.max_tokens == 0 {
            return ceiling;
        }
        Self::clamp_output_limit(self.context_window, ceiling, messages, tools)
    }
    fn clamp_output_limit(
        context_window: u64,
        requested: u64,
        messages: &[Message],
        tools: &[Value],
    ) -> u64 {
        const SAFETY: u64 = 4096;
        if context_window == 0 {
            return requested.max(1);
        }
        let (system, rest) = match messages.split_first() {
            Some((m, rest)) if m.role == "system" => (m.text(), rest),
            _ => (String::new(), messages),
        };
        let used = crate::context::measure(&system, rest, tools).total() as u64;
        let room = context_window.saturating_sub(used).saturating_sub(SAFETY);
        requested.min(room.max(1))
    }
    /// The vendor whose own API speaks this protocol.
    pub(super) fn native(protocol: Protocol, model: &str) -> Self {
        let provider = match protocol {
            Protocol::Chat | Protocol::Responses => "openai",
            Protocol::Azure => "azure-openai-responses",
            Protocol::Codex => "openai-codex",
            Protocol::Anthropic => "anthropic",
            Protocol::Google => "google",
            Protocol::Vertex => "google-vertex",
            Protocol::Mistral => "mistral",
            Protocol::Bedrock => "amazon-bedrock",
        };
        Self::new(protocol, provider, model)
    }
    pub(super) fn flag(&self, name: &str, default: bool) -> bool {
        self.compat[name].as_bool().unwrap_or(default)
    }

    pub(super) fn projection(&self) -> waing_ai::prepare::Target {
        waing_ai::prepare::Target {
            protocol: self.protocol.into(),
            provider: self.provider.clone(),
            model: self.model.clone(),
            images: self.images,
            reasoning: self.reasoning,
            name: self.name.clone(),
            base_url: self.base_url.clone(),
            compat: self.compat.clone(),
        }
    }
}
