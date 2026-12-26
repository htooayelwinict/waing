mod profile;
pub use profile::{Profile, ProjectTrust, session_retry};

use serde_json::Value;
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
};
pub fn agent_dir(home: &Path, dir: Option<&str>) -> PathBuf {
    match dir.filter(|s| !s.is_empty()) {
        None => home.join(".waing/agent"),
        Some("~") => home.into(),
        Some(s) => s
            .strip_prefix("~/")
            .map_or_else(|| s.into(), |p| home.join(p.trim_start_matches('/'))),
    }
}
/// Both the project directory and stored paths must already be resolved.
pub fn trusted(path: &Path, store: &Value) -> Result<Option<bool>, &'static str> {
    let map = store.as_object().ok_or("expected an object")?;
    if map.values().any(|v| !v.is_boolean() && !v.is_null()) {
        return Err("decisions must be true, false, or null");
    }
    Ok(path
        .ancestors()
        .find_map(|p| map.get(p.to_str()?)?.as_bool()))
}
fn normalize(mut doc: Value) -> Value {
    let Some(map) = doc.as_object_mut() else {
        return doc;
    };
    if !map.contains_key("steeringMode")
        && let Some(mode) = map.shift_remove("queueMode")
    {
        map.insert("steeringMode".into(), mode);
    }
    if !map.contains_key("transport")
        && let Some(ws) = map.get("websockets").and_then(Value::as_bool)
    {
        map.shift_remove("websockets");
        map.insert(
            "transport".into(),
            Value::from(if ws { "websocket" } else { "sse" }),
        );
    }
    if map.get("skills").is_some_and(Value::is_object)
        && let Some(skills) = map.shift_remove("skills")
    {
        if let Some(enabled) = skills.get("enableSkillCommands") {
            map.entry("enableSkillCommands").or_insert(enabled.clone());
        }
        if let Some(paths) = skills
            .get("customDirectories")
            .and_then(Value::as_array)
            .filter(|v| !v.is_empty())
        {
            map.insert("skills".into(), Value::Array(paths.clone()));
        }
    }
    if let Some(retry) = map.get_mut("retry").and_then(Value::as_object_mut)
        && let Some(delay) = retry.shift_remove("maxDelayMs").filter(|v| v.is_number())
    {
        let provider = retry
            .entry("provider")
            .or_insert_with(|| serde_json::json!({}));
        if !provider.is_object() {
            *provider = serde_json::json!({})
        }
        if provider["maxRetryDelayMs"].is_null() {
            provider["maxRetryDelayMs"] = delay;
        }
    }
    doc
}
pub fn merge(base: Value, over: &Value) -> Value {
    let mut base = normalize(base);
    let over = normalize(over.clone());
    for (k, v) in over.as_object().into_iter().flatten() {
        if v.is_null() {
            continue;
        }
        if let (Some(a), Some(b)) = (base[k].as_object_mut(), v.as_object()) {
            a.extend(b.clone())
        } else {
            base[k] = v.clone()
        }
    }
    base
}
/// The caller supplies only the process keys relevant to this configuration.
pub fn environment(file: &str, vars: &[(&str, &str)]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for line in file.lines().map(str::trim).filter(|l| !l.starts_with('#')) {
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let mut value = v.trim();
        let mut quote = None;
        for (i, c) in value.char_indices() {
            if matches!(c, '\'' | '"') {
                quote = if quote == Some(c) { None } else { Some(c) }
            }
            if c == '#' && quote.is_none() && value[..i].ends_with(char::is_whitespace) {
                value = value[..i].trim_end();
                break;
            }
        }
        if value.len() >= 2
            && value.starts_with(['\'', '"'])
            && value.as_bytes().first() == value.as_bytes().last()
        {
            value = &value[1..value.len() - 1]
        }
        map.insert(k.trim().into(), value.into());
    }
    map.extend(vars.iter().map(|&(k, v)| (k.into(), v.into())));
    map
}
pub fn needs_trust(path: &Path, home: &Path) -> bool {
    let dir = path.join(".waing");
    if [
        "settings.json",
        "extensions",
        "skills",
        "prompts",
        "themes",
        "SYSTEM.md",
        "APPEND_SYSTEM.md",
    ]
    .iter()
    .any(|x| dir.join(x).exists())
    {
        return true;
    }
    let global = home.join(".agents/skills").canonicalize().ok();
    let resolved = path.canonicalize().unwrap_or_else(|_| path.into());
    resolved
        .ancestors()
        .filter_map(|a| a.join(".agents/skills").canonicalize().ok())
        .any(|p| Some(&p) != global.as_ref())
}
pub struct Selection {
    pub provider: String,
    pub model: Option<String>,
    pub enabled: bool,
}
/// Non-secret model selection from an already overlaid environment.
pub fn selection(prefix: &str, env: &HashMap<String, String>) -> Selection {
    let get = |s: &str| env.get(&format!("{prefix}_{s}")).map(String::as_str);
    let provider = get("PROVIDER")
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .unwrap_or("openrouter")
        .to_lowercase();
    let provider = crate::models::providers::normalize(&provider);
    let fallback = match provider.as_str() {
        "openrouter" => env.get("OPENROUTER_MODEL"),
        "openai-api" => env.get("OPENAI_MODEL"),
        _ => None,
    };
    let model = get("MODEL")
        .filter(|s| !s.is_empty())
        .or_else(|| fallback.map(String::as_str).filter(|s| !s.is_empty()))
        .or_else(|| default_model(&provider))
        .map(str::to_owned);
    let enabled = matches!(
        get("ENABLED").unwrap_or_default().to_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    );
    Selection {
        provider,
        model,
        enabled,
    }
}
pub use crate::models::DEFAULT_MODELS;
pub fn default_model(provider: &str) -> Option<&'static str> {
    DEFAULT_MODELS
        .iter()
        .find(|(p, _)| *p == provider)
        .map(|(_, id)| *id)
}
/// Both environment layers are injected. Command evaluation belongs outside the deterministic core.
pub fn resolve(
    mut text: &str,
    local: &HashMap<String, String>,
    env: &HashMap<String, String>,
) -> Result<Option<String>, &'static str> {
    if text.starts_with('!') {
        return Err("command requires an external resolver");
    }
    let mut out = String::new();
    while let Some((literal, rest)) = text.split_once('$') {
        out.push_str(literal);
        text = rest;
        if rest.starts_with(['!', '$']) {
            out.push_str(&rest[..1]);
            text = &rest[1..];
            continue;
        }
        let len = |s: &str| {
            s.bytes()
                .enumerate()
                .take_while(|(i, c)| {
                    *c == b'_' || c.is_ascii_alphabetic() || *i > 0 && c.is_ascii_digit()
                })
                .count()
        };
        let name =
            if let Some((name, tail)) = rest.strip_prefix('{').and_then(|s| s.split_once('}')) {
                text = tail;
                if name.is_empty() || len(name) != name.len() {
                    out.push_str(&format!("${{{name}}}"));
                    continue;
                }
                name
            } else {
                let n = len(rest);
                if n == 0 {
                    out.push('$');
                    continue;
                }
                text = &rest[n..];
                &rest[..n]
            };
        let Some(value) = local
            .get(name)
            .filter(|s| !s.is_empty())
            .or_else(|| env.get(name).filter(|s| !s.is_empty()))
        else {
            return Ok(None);
        };
        out.push_str(value)
    }
    out.push_str(text);
    Ok(Some(out))
}
pub fn source_info(path: &str, meta: &Value) -> Value {
    let field = |k: &str| meta[k].as_str().filter(|s| !s.is_empty());
    let mut v = serde_json::json!({"path":path,"source":field("source").unwrap_or_default(),"scope":field("scope").unwrap_or("temporary"),"origin":field("origin").unwrap_or("top-level")});
    if let Some(base) = meta
        .get("baseDir")
        .or_else(|| meta.get("base_dir"))
        .filter(|v| !v.is_null())
    {
        v["base_dir"] = base.clone();
        v["baseDir"] = base.clone()
    }
    v
}
pub fn tool_environment(vars: &HashMap<String, String>) -> HashMap<String, String> {
    let mut out = vars.clone();
    let allowed = out
        .remove("WAING_TOOL_ENV_PASSTHROUGH")
        .unwrap_or_default();
    for name in crate::models::providers::providers()
        .iter()
        .flat_map(|p| p.credential_names.iter().copied())
        .chain([
            "WAING_COMPRESSION_LLM_API_KEY",
            "WAING_WORKER_LLM_API_KEY",
        ])
    {
        if !allowed.split(',').any(|item| item.trim() == name) {
            out.remove(name);
        }
    }
    out
}
