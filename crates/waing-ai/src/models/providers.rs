pub struct ImageOptions {
    pub n: u32,
    pub timeout: f64,
    pub max_bytes: usize,
}
impl Default for ImageOptions {
    fn default() -> Self {
        Self {
            n: 1,
            timeout: 60.,
            max_bytes: 20 * 1024 * 1024,
        }
    }
}
impl ImageOptions {
    pub fn new(n: u32, timeout: f64, max_bytes: usize) -> Result<Self, &'static str> {
        if !(1..=10).contains(&n) {
            return Err("image count must be between 1 and 10");
        }
        if timeout <= 0. {
            return Err("timeout_seconds must be positive");
        }
        if max_bytes == 0 {
            return Err("max_response_bytes must be positive");
        }
        Ok(Self {
            n,
            timeout,
            max_bytes,
        })
    }
}
pub struct ImageModel {
    pub id: String,
    pub provider: String,
    pub api: String,
    pub output: Vec<String>,
}
impl ImageModel {
    pub fn new(id: &str, provider: &str, api: &str) -> Result<Self, &'static str> {
        if id.is_empty() || provider.is_empty() || api.is_empty() {
            return Err("image model id, provider, and api are required");
        }
        Ok(Self {
            id: id.into(),
            provider: provider.into(),
            api: api.into(),
            output: vec!["image".into()],
        })
    }
}


use serde_json::{Value, json};
pub use crate::protocol::canonical;
pub fn valid_catalog(v: &Value) -> bool {
    v.as_object().is_some_and(|groups| {
        groups.iter().all(|(provider, group)| {
            group.as_object().is_some_and(|items| {
                items.iter().all(|(id, r)| {
                    r["id"] == *id
                        && r["provider"] == *provider
                        && r["api"].as_str().is_some_and(|s| !s.is_empty())
                        && ["contextWindow", "maxTokens"]
                            .iter()
                            .all(|k| r[*k].is_null() || r[*k].is_u64())
                        && r.get("input").is_none_or(Value::is_array)
                        && ["cost", "compat"]
                            .iter()
                            .all(|k| r.get(*k).is_none_or(Value::is_object))
                })
            })
        })
    })
}
pub use crate::providers::{Provider, normalize, providers};
pub fn supported(s: &str) -> bool {
    matches!(
        canonical(s),
        "anthropic-messages"
            | "azure-openai-responses"
            | "bedrock-converse-stream"
            | "google-generative-ai"
            | "google-vertex"
            | "mistral-conversations"
            | "openai-codex-responses"
            | "openai-completions"
            | "openai-responses"
    )
}
pub fn mode(s: &str) -> &'static str {
    let id = normalize(s);
    providers()
        .iter()
        .find(|p| p.id == id)
        .map_or("chat_completions", |p| p.mode)
}
fn authority(url: &str) -> &str {
    url.split_once("://").map_or("", |(_, r)| {
        r.split(['/', '?', '#']).next().unwrap_or_default()
    })
}
pub fn hostname(url: &str) -> String {
    let host = authority(url).rsplit('@').next().unwrap_or_default();
    if let Some(rest) = host.strip_prefix('[') {
        return rest
            .split_once(']')
            .map_or(String::new(), |(h, _)| h.to_lowercase());
    }
    host.split(':').next().unwrap_or_default().to_lowercase()
}
pub fn models_url(url: &str, base: &str) -> Option<String> {
    if !url.trim().is_empty() {
        Some(url.trim().into())
    } else if !base.is_empty() {
        Some(format!("{}/models", base.trim_end_matches('/')))
    } else {
        None
    }
}
/// Offline classification only. No requests or redirects.
pub fn allowed_url(url: &str) -> bool {
    let host = hostname(url);
    let a = authority(url);
    if host.is_empty() || a.contains(['@', '\\']) || a.contains(char::is_whitespace) {
        return false;
    }
    let h = host.trim_end_matches('.');
    match url
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "https" => true,
        "http" => {
            h == "localhost"
                || h.parse::<std::net::IpAddr>()
                    .is_ok_and(|ip| ip.is_loopback())
        }
        _ => false,
    }
}
pub fn model_ids(data: &[u8]) -> Result<Vec<String>, &'static str> {
    if data.len() > 2 * 1024 * 1024 {
        return Err("model catalog response exceeded size limit");
    }
    let v: Value = serde_json::from_slice(data).map_err(|_| "invalid JSON")?;
    let a = v
        .as_array()
        .or_else(|| v["data"].as_array())
        .ok_or("model catalog payload must be a list or contain a data list")?;
    Ok(a.iter()
        .filter_map(|x| x["id"].as_str().map(str::to_owned))
        .collect())
}
/// Session identity is supplied by the caller, including the process fallback.
pub fn identity_headers(provider: &str, url: &str, s: &str) -> Value {
    let host = hostname(url);
    if matches!(normalize(provider).as_str(), "opencode" | "opencode-go")
        || host == "opencode.ai"
        || host.ends_with(".opencode.ai")
    {
        json!({"x-opencode-session":s,"x-opencode-client":"waing"})
    } else {
        Value::Null
    }
}
pub struct Warning {
    pub param: String,
    pub action: &'static str,
    pub reason: String,
}
pub struct Payload {
    pub details: Vec<Warning>,
    pub overrides: Value,
    pub temperature: Value,
    pub max_tokens: Value,
    pub preferences: Value,
    pub warnings: Vec<String>,
}
pub fn payload(
    provider: &str,
    mode: &str,
    p: &Value,
    tools: bool,
) -> Result<Payload, &'static str> {
    let provider = provider.to_lowercase();
    let mut out = Payload {
        overrides: json!({}),
        temperature: p["temperature"].clone(),
        max_tokens: p["max_tokens"].clone(),
        preferences: Value::Null,
        warnings: vec![],
        details: vec![],
    };
    let set = |k: &str| {
        !p[k].is_null() && (k != "stop" || p[k].as_array().is_some_and(|v| !v.is_empty()))
    };
    let mut copy = |names: &[&str]| {
        for &k in names {
            if set(k) {
                out.overrides[k] = p[k].clone()
            }
        }
    };
    let mut warn = |keys: &[&str]| {
        for &k in keys {
            if set(k) {
                out.warnings.push(k.into());
                out.details.push(warning(&provider, mode, k, p))
            }
        }
    };
    match mode {
        "anthropic_messages" => {
            if matches!(provider.as_str(), "anthropic" | "github-copilot")
                && out
                    .temperature
                    .as_f64()
                    .is_some_and(|v| !(0.0..=1.0).contains(&v))
            {
                warn(&["temperature"]);
                out.temperature = Value::Null
            }
            copy(&["top_p"]);
            if set("stop") {
                out.overrides["stop_sequences"] = p["stop"].clone()
            }
            warn(&[
                "frequency_penalty",
                "presence_penalty",
                "seed",
                "parallel_tool_calls",
            ]);
            if let Some(v) = p["tool_choice"].as_str() {
                match v.trim().to_lowercase().as_str() {
                    "required" => {
                        warn(&["tool_choice"]);
                        out.overrides["tool_choice"] = json!({"type":"any"})
                    }
                    choice @ ("auto" | "any" | "none") => {
                        out.overrides["tool_choice"] = json!({"type":choice})
                    }
                    _ => warn(&["tool_choice"]),
                }
            }
            return Ok(out);
        }
        "google_generative_ai" | "google_vertex" => {
            if let Some(v) = p["tool_choice"].as_str() {
                out.overrides["toolConfig"] =
                    json!({"functionCallingConfig":{"mode":v.to_uppercase()}})
            }
            return Ok(out);
        }
        "bedrock_converse_stream" => return Ok(out),
        "openai_codex_responses" => {
            copy(&["parallel_tool_calls", "tool_choice"]);
            out.temperature = Value::Null;
            out.max_tokens = Value::Null
        }
        "openai_responses" | "azure_openai_responses" => {
            copy(&["top_p", "parallel_tool_calls", "tool_choice"])
        }
        "chat_completions" | "mistral_conversations" => {
            copy(&[
                "top_p",
                "frequency_penalty",
                "presence_penalty",
                "seed",
                "parallel_tool_calls",
                "tool_choice",
                "stop",
            ]);
            if provider == "openrouter" {
                let mut prefs = p["provider_preferences"]
                    .as_object()
                    .cloned()
                    .unwrap_or_default();
                if set("provider_sort") {
                    prefs.insert("sort".into(), p["provider_sort"].clone());
                }
                if !prefs.is_empty() {
                    prefs.entry("allow_fallbacks").or_insert(true.into());
                    out.preferences = Value::Object(prefs)
                }
            } else {
                warn(&["provider_sort", "provider_preferences"])
            }
        }
        _ => return Err("unsupported api_mode"),
    }
    if !tools && set("parallel_tool_calls") {
        warn(&["parallel_tool_calls"]);
        out.overrides
            .as_object_mut()
            .unwrap()
            .shift_remove("parallel_tool_calls");
    }
    match mode {
        "openai_codex_responses" => warn(&[
            "temperature",
            "top_p",
            "max_tokens",
            "stop",
            "frequency_penalty",
            "presence_penalty",
            "seed",
            "provider_sort",
        ]),
        "openai_responses" | "azure_openai_responses" => {
            warn(&["stop", "frequency_penalty", "presence_penalty", "seed"])
        }
        _ => {}
    }
    Ok(out)
}
pub fn serialize_generation(
    provider: &str,
    mode: &str,
    raw: &Value,
    tools: bool,
) -> Result<Payload, &'static str> {
    if !raw.is_object() { return Err("generation parameters must be an object"); }
    payload(provider, mode, raw, tools)
}

pub fn compat(a: &Value, b: &Value) -> Value {
    let mut map = a.as_object().cloned().unwrap_or_default();
    if let Some(m) = b.as_object() {
        map.extend(m.clone())
    }
    if map.is_empty() {
        return Value::Null;
    }
    for k in [
        "openRouterRouting",
        "vercelGatewayRouting",
        "chatTemplateKwargs",
    ] {
        if a[k].is_object() || b[k].is_object() {
            let mut obj = a[k].as_object().cloned().unwrap_or_default();
            if let Some(m) = b[k].as_object() {
                obj.extend(m.clone())
            }
            map.insert(k.into(), Value::Object(obj));
        }
    }
    Value::Object(map)
}
pub fn publish(
    state: &mut Value,
    next: Value,
    write: impl FnOnce(&Value) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    if *state != next {
        write(&next)?;
        *state = next
    }
    Ok(())
}
pub fn next_thinking<'a>(current: &str, levels: &[&'a str], supported: bool) -> Option<&'a str> {
    if !supported || levels.is_empty() {
        return None;
    }
    let index = levels
        .iter()
        .position(|s| *s == current)
        .map_or(0, |i| (i + 1) % levels.len());
    Some(levels[index])
}
fn warning(provider: &str, mode: &str, param: &str, params: &Value) -> Warning {
    let mut action = "dropped";
    let reason = match (mode, param) {
        ("anthropic_messages", "temperature") => {
            "Anthropic Messages temperature must be between 0 and 1.".into()
        }
        ("anthropic_messages", "parallel_tool_calls") => {
            "Anthropic parallel tool control uses tool_choice.disable_parallel_tool_use.".into()
        }
        ("anthropic_messages", "tool_choice")
            if params[param]
                .as_str()
                .is_some_and(|s| s.trim().eq_ignore_ascii_case("required")) =>
        {
            action = "translated";
            "Anthropic names required tool use 'any'.".into()
        }
        ("anthropic_messages", "tool_choice") => {
            "Anthropic tool_choice must be auto, any, none, or a structured named-tool choice."
                .into()
        }
        ("anthropic_messages", _) => format!("Anthropic Messages does not support {param}."),
        (_, "parallel_tool_calls") => {
            "parallel_tool_calls has no effect when tools are disabled.".into()
        }
        ("openai_codex_responses", _) => format!("Codex Responses does not accept {param}."),
        ("openai_responses" | "azure_openai_responses", _) => {
            format!("Responses transport does not expose {param} in waing yet.")
        }
        (_, "provider_sort") => {
            format!("{provider} does not support provider routing sort preferences.")
        }
        _ => format!("{provider} does not support provider routing preferences."),
    };
    Warning {
        param: param.into(),
        action,
        reason,
    }
}
