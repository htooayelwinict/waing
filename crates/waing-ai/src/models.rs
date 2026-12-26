pub use crate::catalog::{Model, Price};
use serde_json::Value;
pub const PROVIDER_LINKS: &str = include_str!("models/provider_links.json");
// waing/ai/env_config.py DEFAULT_MODEL_PER_PROVIDER
pub const DEFAULT_MODELS: &[(&str, &str)] = &[
    ("amazon-bedrock", "us.anthropic.claude-opus-4-6-v1"),
    ("ant-ling", "Ling-3.1-flash"),
    ("anthropic", "claude-opus-4-8"),
    ("openai", "gpt-5.4"),
    ("azure-openai-responses", "gpt-5.4"),
    ("openai-codex", "gpt-6.1-sol"),
    ("nvidia", "nvidia/nemotron-3-super-120b-a12b"),
    ("deepseek", "deepseek-v4-pro"),
    ("google", "gemini-3.1-pro-preview"),
    ("google-vertex", "gemini-3.1-pro-preview"),
    ("github-copilot", "gpt-6.1-sol"),
    ("openrouter", "moonshotai/kimi-k2.6"),
    ("vercel-ai-gateway", "zai/glm-5.1"),
    ("xai", "grok-4.20-0309-reasoning"),
    ("groq", "openai/gpt-oss-120b"),
    ("cerebras", "gpt-oss-120b"),
    ("zai", "glm-5.1"),
    ("zai-coding-cn", "glm-5.3"),
    ("stepfun", "step-3.7-flash"),
    ("mistral", "devstral-medium-latest"),
    ("minimax", "MiniMax-M2.7"),
    ("minimax-cn", "MiniMax-M2.7"),
    ("moonshotai", "kimi-k2.6"),
    ("moonshotai-cn", "kimi-k2.6"),
    ("huggingface", "moonshotai/Kimi-K2.6"),
    ("fireworks", "accounts/fireworks/models/kimi-k2p6"),
    ("together", "moonshotai/Kimi-K3"),
    ("opencode", "kimi-k2.6"),
    ("opencode-go", "kimi-k2.6"),
    ("kimi-coding", "kimi-for-coding"),
    ("cloudflare-workers-ai", "@cf/moonshotai/kimi-k2.6"),
    (
        "cloudflare-ai-gateway",
        "workers-ai/@cf/moonshotai/kimi-k2.6",
    ),
    ("xiaomi", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-cn", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-ams", "mimo-v2.6-pro"),
    ("xiaomi-token-plan-sgp", "mimo-v2.6-pro"),
];
pub fn exact<'a>(s: &str, m: &'a [Model]) -> Option<&'a Model> {
    let s = s.trim();
    if s.is_empty() {
        return None;
    }
    if let Some((provider, id)) = s.split_once('/') {
        let mut hits = m.iter().filter(|v| {
            v.provider.eq_ignore_ascii_case(provider.trim()) && v.id.eq_ignore_ascii_case(id.trim())
        });
        if let Some(v) = hits.next() {
            return hits.next().is_none().then_some(v);
        }
    }
    let mut hits = m.iter().filter(|v| v.id.eq_ignore_ascii_case(s));
    let v = hits.next()?;
    hits.next().is_none().then_some(v)
}
pub struct Match<'a, 's> {
    pub model: &'a Model,
    pub thinking: Option<&'s str>,
    pub warning: Option<String>,
}
fn fuzzy<'a>(s: &str, m: &'a [Model]) -> Option<&'a Model> {
    let key = s.to_lowercase();
    m.iter()
        .filter(|v| v.id.to_lowercase().contains(&key) || v.name.to_lowercase().contains(&key))
        // Python's stable descending sort keeps the first provider on ties.
        .min_by_key(|v| {
            let named = v.id.eq_ignore_ascii_case(s)
                || v.id
                    .rsplit('/')
                    .next()
                    .is_some_and(|x| x.eq_ignore_ascii_case(s));
            let dated =
                v.id.rsplit_once('-')
                    .is_some_and(|(_, d)| d.len() == 8 && d.bytes().all(|b| b.is_ascii_digit()));
            std::cmp::Reverse((named, !dated, &v.id))
        })
}
pub fn pattern<'a, 's>(mut s: &'s str, m: &'a [Model]) -> Option<Match<'a, 's>> {
    let mut thinking = None;
    let mut warning = None;
    loop {
        if let Some(model) = exact(s, m).or_else(|| fuzzy(s, m)) {
            return Some(Match {
                model,
                thinking,
                warning,
            });
        }
        let (prefix, suffix) = s.rsplit_once(':')?;
        if !matches!(
            suffix,
            "off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"
        ) {
            warning.get_or_insert_with(|| {
                format!(
                    "Invalid thinking level \"{suffix}\" in pattern \"{s}\". Using default instead."
                )
            });
            thinking = None;
        } else if warning.is_none() {
            thinking.get_or_insert(suffix);
        }
        s = prefix
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Primary,
    Worker,
    Reviewer,
    Vision,
    Compression,
}
pub fn select<'a>(
    role: Role,
    primary: &'a Model,
    explicit: Option<&'a Model>,
    bindings: &[(Role, &'a Model)],
    settings: &[(Role, &'a Model)],
) -> Option<&'a Model> {
    let required = if role == Role::Vision {
        "image"
    } else {
        "text"
    };
    let supports = |m: &&Model| m.input.iter().any(|s| s == required);
    if let Some(v) = explicit.filter(supports) {
        return Some(v);
    }
    for r in [Some(role), (role == Role::Reviewer).then_some(Role::Worker)]
        .into_iter()
        .flatten()
        .filter(|r| *r != Role::Primary)
    {
        if let Some(v) = bindings
            .iter()
            .chain(settings)
            .filter(|x| x.0 == r)
            .map(|x| x.1)
            .find(supports)
        {
            return Some(v);
        }
    }
    Some(primary).filter(supports)
}
/// Merge previously validated generation parameters, lowest priority first.
pub fn generation(items: &[Value]) -> Value {
    let mut out = serde_json::json!({});
    for (key, v) in items.iter().filter_map(Value::as_object).flatten() {
        if v.is_null()
            || key == "stop" && v.as_array().is_some_and(Vec::is_empty)
            || key == "provider_preferences" && v.as_object().is_some_and(serde_json::Map::is_empty)
        {
            continue;
        }
        out[key] = v.clone()
    }
    out
}
/// The caller resolves an explicit CLI selector first and supplies only available models.
pub fn initial<'a>(
    available: &'a [Model],
    cli: Option<&'a Model>,
    scope: &[(&'a Model, Option<&'a str>)],
    continuing: bool,
    saved: Option<(&str, &str)>,
    thinking: Option<&'a str>,
) -> Option<Match<'a, 'a>> {
    let find = |(provider, id): (&str, &str)| {
        available
            .iter()
            .find(|m| m.provider == provider && m.id == id)
    };
    if let Some(model) = cli {
        return Some(Match {
            model,
            thinking: None,
            warning: None,
        });
    }
    if !continuing {
        for &(model, level) in scope {
            if find((&model.provider, &model.id)).is_some() {
                return Some(Match {
                    model,
                    thinking: level.or(thinking).or(Some("off")),
                    warning: None,
                });
            }
        }
    }
    if let Some(model) = saved.and_then(find) {
        return Some(Match {
            model,
            thinking: thinking.or(Some("off")),
            warning: None,
        });
    }
    let model = DEFAULT_MODELS
        .iter()
        .copied()
        .find_map(find)
        .or_else(|| available.first())?;
    let warning = saved.map(|(p, id)| {
        format!(
            "Configured default \"{p}/{id}\" is unavailable; using \"{}/{}\".",
            model.provider, model.id
        )
    });
    Some(Match {
        model,
        thinking: None,
        warning,
    })
}
pub mod providers;
mod selection;
pub use selection::{Selection, resolve_cli, scope};
