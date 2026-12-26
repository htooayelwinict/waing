use crate::Protocol;
use serde_json::Value;

/// Destination metadata supplied by the caller, without a runtime or catalog.
#[derive(Clone, Debug)]
pub struct Target {
    pub protocol: Protocol,
    pub provider: String,
    pub model: String,
    pub images: bool,
    pub reasoning: bool,
    pub name: String,
    pub base_url: String,
    pub compat: Value,
}

impl Target {
    /// A text-only model with provider defaults.
    pub fn new(protocol: Protocol, provider: &str, model: &str) -> Self {
        Self {
            protocol,
            provider: crate::providers::normalize(provider),
            model: model.into(),
            images: false,
            reasoning: false,
            name: model.into(),
            base_url: String::new(),
            compat: Value::Null,
        }
    }

    pub(super) fn chat_limit_field(&self) -> Result<&'static str, super::Error> {
        match &self.compat["maxTokensField"] {
            Value::Null => {
                let legacy = self.is(
                    &[
                        "moonshotai",
                        "moonshotai-cn",
                        "cloudflare-ai-gateway",
                        "together",
                        "nvidia",
                        "ant-ling",
                        "zai",
                        "zai-coding-cn",
                    ],
                    &[
                        "chutes.ai",
                        "api.moonshot.",
                        "gateway.ai.cloudflare.com",
                        "api.together.ai",
                        "api.together.xyz",
                        "integrate.api.nvidia.com",
                        "api.ant-ling.com",
                        "api.z.ai",
                        "open.bigmodel.cn",
                    ],
                );
                Ok(if legacy {
                    "max_tokens"
                } else {
                    "max_completion_tokens"
                })
            }
            v if v == "max_tokens" => Ok("max_tokens"),
            v if v == "max_completion_tokens" => Ok("max_completion_tokens"),
            _ => Err(super::Error::Invalid),
        }
    }
    pub(super) fn flag(&self, name: &str, default: bool) -> bool {
        self.compat[name].as_bool().unwrap_or(default)
    }
    fn is(&self, providers: &[&str], hosts: &[&str]) -> bool {
        providers.contains(&self.provider.as_str())
            || hosts.iter().any(|h| self.base_url.contains(h))
    }
    pub(super) fn system_role(&self) -> &'static str {
        let supported = self.flag(
            "supportsDeveloperRole",
            self.protocol != Protocol::Chat || Chat::detect(self).developer,
        );
        if self.reasoning && supported {
            "developer"
        } else {
            "system"
        }
    }
    fn names(&self) -> [String; 2] {
        [&self.model, &self.name].map(|s| s.to_lowercase().replace(['_', '.', ':'], "-"))
    }
    pub(super) fn is_claude(&self) -> bool {
        self.names().iter().any(|s| s.contains("claude"))
    }
    pub(super) fn bedrock_cache(&self) -> bool {
        const CACHED: [&str; 7] = [
            "fable-5",
            "haiku-5",
            "opus-5",
            "sonnet-5",
            "-4-",
            "claude-3-7-sonnet",
            "claude-3-5-haiku",
        ];
        self.is_claude()
            && self
                .names()
                .iter()
                .any(|s| CACHED.iter().any(|part| s.contains(part)))
    }
    /// Gemini 3 accepts images inside a function response. Earlier ones do not.
    pub(super) fn multimodal_results(&self) -> bool {
        let id = self.model.to_lowercase();
        let Some(rest) = id.strip_prefix("gemini-") else {
            return true;
        };
        let digits: String = rest
            .strip_prefix("live-")
            .unwrap_or(rest)
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        digits.parse::<u32>().map_or(true, |major| major >= 3)
    }
    /// Gemini matches calls by order. Models hosted beside it need explicit IDs.
    pub(super) fn google_ids(&self) -> bool {
        self.model.starts_with("claude-") || self.model.starts_with("gpt-oss-")
    }
}

/// Chat Completions dialects. Catalog metadata wins over provider detection.
pub(super) struct Chat {
    pub store: bool,
    pub usage: bool,
    pub strict: bool,
    pub result_name: bool,
    pub assistant_after_result: bool,
    pub thinking_as_text: bool,
    pub empty_reasoning: bool,
    pub anthropic_cache: bool,
    developer: bool,
}
impl Chat {
    pub fn new(t: &Target) -> Self {
        let d = Self::detect(t);
        Self {
            // Python falls back for null or missing values and tests explicit overrides for truthiness.
            store: match &t.compat["supportsStore"] {
                Value::Null => d.store,
                Value::Bool(value) => *value,
                Value::Number(value) => value.as_f64() != Some(0.0),
                Value::String(value) => !value.is_empty(),
                Value::Array(value) => !value.is_empty(),
                Value::Object(value) => !value.is_empty(),
            },
            usage: t.flag("supportsUsageInStreaming", d.usage),
            strict: t.flag("supportsStrictMode", d.strict),
            result_name: t.flag("requiresToolResultName", d.result_name),
            assistant_after_result: t
                .flag("requiresAssistantAfterToolResult", d.assistant_after_result),
            thinking_as_text: t.flag("requiresThinkingAsText", d.thinking_as_text),
            empty_reasoning: t.flag(
                "requiresReasoningContentOnAssistantMessages",
                d.empty_reasoning,
            ),
            anthropic_cache: t.compat["cacheControlFormat"]
                .as_str()
                .map_or(d.anthropic_cache, |s| s == "anthropic"),
            developer: d.developer,
        }
    }
    fn detect(t: &Target) -> Self {
        let zai = t.is(&["zai", "zai-coding-cn"], &["api.z.ai", "open.bigmodel.cn"]);
        let together = t.is(&["together"], &["api.together.ai", "api.together.xyz"]);
        let moonshot = t.is(&["moonshotai", "moonshotai-cn"], &["api.moonshot."]);
        let gateway = t.is(&["cloudflare-ai-gateway"], &["gateway.ai.cloudflare.com"]);
        let nvidia = t.is(&["nvidia"], &["integrate.api.nvidia.com"]);
        let deepseek = t.is(&["deepseek"], &["deepseek.com"]);
        let openrouter = t.is(&["openrouter"], &["openrouter.ai"]);
        let nonstandard = zai
            || together
            || moonshot
            || gateway
            || nvidia
            || deepseek
            || t.is(
                &[
                    "cerebras",
                    "xai",
                    "opencode",
                    "cloudflare-workers-ai",
                    "ant-ling",
                ],
                &[
                    "cerebras.ai",
                    "api.x.ai",
                    "chutes.ai",
                    "opencode.ai",
                    "api.cloudflare.com",
                    "api.ant-ling.com",
                ],
            );
        let claude = t.model.starts_with("anthropic/");
        Self {
            store: !nonstandard,
            usage: true,
            strict: !(moonshot || together || gateway || nvidia),
            result_name: false,
            assistant_after_result: false,
            thinking_as_text: false,
            empty_reasoning: deepseek,
            anthropic_cache: openrouter && claude,
            developer: if openrouter {
                claude || t.model.starts_with("openai/")
            } else {
                !nonstandard
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn chat_store_override_uses_json_truthiness_and_detected_defaults() {
        let mut target = Target::new(Protocol::Chat, "deepseek", "fixture-chat");
        assert!(!Chat::new(&target).store);

        for (value, expected) in [
            (Value::Null, false),
            (json!(false), false),
            (json!(true), true),
            (json!(-0.0), false),
            (json!(-1), true),
            (json!(""), false),
            (json!("false"), true),
            (json!([]), false),
            (json!([false]), true),
            (json!({}), false),
            (json!({"entry": null}), true),
        ] {
            target.compat = json!({"supportsStore": value});
            assert_eq!(Chat::new(&target).store, expected, "{value}");
        }
    }
}
