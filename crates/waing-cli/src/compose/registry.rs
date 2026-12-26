//! Offline catalog for the native application. Keep the SDK's built-in
//! profiles immutable. A disk provider replaces its own models or adjusts
//! the existing list, then applies per-id overrides (model_registry.py).
use serde_json::{Map, Value, json};
use std::path::Path;
use waing_host::models::{self, Model, Price, providers};

mod metadata;
mod route;
pub(crate) use route::Route;

pub(crate) fn catalog(agent: Option<&Path>) -> Vec<Model> {
    let builtin = models::catalog();
    let Some(path) = agent.map(|p| p.join("models.json")).filter(|p| p.is_file()) else {
        return builtin;
    };
    let loaded = std::fs::read_to_string(path)
        .ok()
        .and_then(|s| overlay(&builtin, &s));
    loaded.unwrap_or_else(|| {
        // Provider config may contain credentials. Do not report parser input.
        eprintln!("Failed to load models.json. Using built-in models.");
        builtin
    })
}

fn uncomment(text: &str) -> String {
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    let mut out = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        match (quoted, c, chars.peek().copied()) {
            (true, '\\', Some(_)) => {
                out.push(c);
                out.push(chars.next().unwrap());
            }
            (_, '"', _) => {
                quoted = !quoted;
                out.push(c);
            }
            (false, '/', Some('/')) => {
                if chars.any(|c| c == '\n') {
                    out.push('\n');
                }
            }
            (false, '/', Some('*')) => {
                chars.next();
                while let Some(c) = chars.next() {
                    if c == '*' && chars.next_if_eq(&'/').is_some() {
                        break;
                    }
                }
            }
            _ => out.push(c),
        }
    }
    out
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn field<'a>(v: &'a Value, key: &str, alias: &str) -> &'a Value {
    v.get(key).unwrap_or(&v[alias])
}

fn overlay(builtin: &[Model], text: &str) -> Option<Vec<Model>> {
    let root: Value = serde_json::from_str(&uncomment(text)).ok()?;
    overlay_from(builtin, &root)
}

fn overlay_from(builtin: &[Model], root: &Value) -> Option<Vec<Model>> {
    let mut all = builtin.to_vec();
    let Some(configs) = root.as_object()?.get("providers") else {
        return Some(all);
    };
    for (provider, cfg) in configs.as_object()? {
        if !cfg.is_object() {
            continue;
        }
        let existing = || builtin.iter().filter(|m| &m.provider == provider);
        let mut group = Vec::new();
        let raw = match &cfg["models"] {
            Value::Null => &[][..],
            Value::Array(a) => a.as_slice(),
            _ => return None,
        };
        if raw.is_empty() {
            if ![
                "baseUrl",
                "headers",
                "compat",
                "modelOverrides",
                "model_overrides",
            ]
            .iter()
            .any(|k| truthy(&cfg[*k]))
            {
                return None;
            }
            for mut m in existing().cloned() {
                if truthy(&cfg["baseUrl"]) {
                    m.extra.insert("baseUrl".into(), cfg["baseUrl"].clone());
                }
                let compat = providers::compat(
                    m.extra.get("compat").unwrap_or(&Value::Null),
                    &cfg["compat"],
                );
                if !compat.is_null() {
                    m.extra.insert("compat".into(), compat);
                }
                group.push(m);
            }
        } else {
            let known = existing().next().is_some()
                || providers::providers()
                    .iter()
                    .any(|p| p.id == provider.as_str());
            if !known
                && (!truthy(&cfg["baseUrl"])
                    || (!truthy(&cfg["apiKey"]) && !cfg["oauth"].is_object()))
            {
                return None;
            }
            for row in raw.iter().filter(|v| v.is_object()) {
                let id = row["id"].as_str().filter(|s| !s.is_empty())?;
                let base = existing().find(|m| m.id == id);
                let mut model = base.cloned().unwrap_or_else(|| Model {
                    name: id.into(),
                    context_window: 128000,
                    max_tokens: 16384,
                    ..Model::new(provider, id)
                });
                for key in ["api", "baseUrl"] {
                    let value = [
                        &row[key],
                        &cfg[key],
                        model.extra.get(key).unwrap_or(&Value::Null),
                    ]
                    .into_iter()
                    .find(|v| truthy(v))?
                    .clone();
                    model.extra.insert(key.into(), value);
                }
                let compat = providers::compat(
                    &cfg["compat"],
                    row.get("compat")
                        .or_else(|| model.extra.get("compat"))
                        .unwrap_or(&Value::Null),
                );
                model.extra.insert("compat".into(), compat);
                model.extra.remove("headers");
                apply(&mut model, row, false)?;
                group.push(model);
            }
        }
        let overrides = field(cfg, "modelOverrides", "model_overrides");
        for m in &mut group {
            if let Some(changes) = overrides.get(&m.id).filter(|v| v.is_object()) {
                apply(m, changes, true)?;
            }
        }
        all.retain(|m| &m.provider != provider);
        all.extend(group);
    }
    Some(all)
}

fn numeric(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| v.as_str()?.trim().parse().ok())
}

fn price(raw: &Value, mut base: Price) -> Option<Price> {
    for (key, alias, target) in [
        ("input", "input", &mut base.input),
        ("output", "output", &mut base.output),
        ("cacheRead", "cache_read", &mut base.cache_read),
        ("cacheWrite", "cache_write", &mut base.cache_write),
    ] {
        if let Some(v) = raw.get(key).or_else(|| raw.get(alias)) {
            *target = if !truthy(v) {
                0.0
            } else {
                v.as_f64().or_else(|| v.as_str()?.trim().parse().ok())?
            };
        }
    }
    if !raw["tiers"].is_null() {
        base.tiers.clear();
        for tier in raw["tiers"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|v| v.is_object())
        {
            let mut item = price(tier, Price::default())?;
            let threshold = field(tier, "inputTokensAbove", "input_tokens_above");
            if truthy(threshold) {
                item.input_tokens_above = numeric(threshold)?;
            }
            base.tiers.push(item);
        }
    }
    Some(base)
}

fn apply(m: &mut Model, raw: &Value, overrides: bool) -> Option<()> {
    if let Some(name) = raw.get("name").filter(|v| overrides || truthy(v)) {
        m.name = metadata::text(name);
    }
    for (key, alias, target) in [
        ("contextWindow", "context_window", &mut m.context_window),
        ("maxTokens", "max_tokens", &mut m.max_tokens),
    ] {
        if let Some(v) = raw
            .get(key)
            .or_else(|| if overrides { None } else { raw.get(alias) })
        {
            *target = numeric(v)?;
        }
    }
    if let Some(values) = raw["input"].as_array() {
        m.input = values.iter().map(metadata::text).collect();
    }
    if raw.get("reasoning").is_some() || !m.extra.contains_key("reasoning") {
        m.extra
            .insert("reasoning".into(), json!(truthy(&raw["reasoning"])));
    }
    if overrides {
        for key in ["api", "baseUrl"] {
            if let Some(value) = raw.get(key) {
                m.extra.insert(key.into(), value.clone());
            }
        }
        let compat = providers::compat(
            m.extra.get("compat").unwrap_or(&Value::Null),
            &raw["compat"],
        );
        m.extra.insert("compat".into(), compat);
    }
    for key in ["headers", "thinkingLevelMap"] {
        let value = if !overrides && key == "thinkingLevelMap" {
            field(raw, key, "thinking_level_map")
        } else {
            &raw[key]
        };
        if !overrides
            && (raw.get(key).is_some()
                || (key == "thinkingLevelMap" && raw.get("thinking_level_map").is_some()))
        {
            m.extra.remove(key);
        }
        if let Some(values) = value.as_object() {
            let mut merged = m
                .extra
                .get(key)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_else(Map::new);
            // provider_metadata.string_mapping keeps null thinking entries.
            // model_registry._string_mapping converts every header to text.
            for (name, value) in values {
                let normalized = if key == "thinkingLevelMap" && value.is_null() {
                    Value::Null
                } else {
                    Value::String(metadata::text(value))
                };
                merged.insert(name.clone(), normalized);
            }
            m.extra.insert(key.into(), Value::Object(merged));
        }
    }
    m.cost = Some(price(&raw["cost"], m.cost.take().unwrap_or_default())?);
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn registry_merges_price_headers_thinking_and_preserves_siblings() {
        let models = overlay(
            &models::catalog(),
            include_str!("../../tests/model_registry/providers.jsonc"),
        )
        .unwrap();
        let demo = models
            .iter()
            .find(|m| m.provider == "custom-demo" && m.id == "demo")
            .unwrap();
        let cost = demo.cost.as_ref().unwrap();
        assert_eq!((cost.input, cost.output, cost.cache_read), (3., 4., 1.));
        assert_eq!(
            demo.extra["headers"],
            json!({"X-Test":"first","X-Other":"second"})
        );
        assert_eq!(
            demo.extra["thinkingLevelMap"],
            json!({"low":"small","high":"big"})
        );
        assert_eq!(demo.extra["baseUrl"], "https://example.invalid");
        assert!(
            models
                .iter()
                .any(|m| m.provider == "openai" && m.id == "gpt-4o-mini")
        );
        assert!(!demo.extra.contains_key("apiKey"));
    }
}

#[cfg(test)]
mod metadata_tests {
    use super::*;

    const CONFIG: &str = include_str!("../../tests/model_registry/metadata.json");

    #[test]
    fn mixed_metadata_preserves_registered_limits_and_route() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("models.json"), CONFIG).unwrap();
        let models = catalog(Some(dir.path()));
        let find = |id: &str| {
            models
                .iter()
                .find(|m| m.provider == "offline-demo" && m.id == id)
                .unwrap()
        };
        let m = find("mixed");
        assert_eq!(m.name, "42");
        assert_eq!(
            m.input,
            ["text", "True", "7", "None", "{'z': 'ok', 'a': False}"]
        );
        assert_eq!((m.context_window, m.max_tokens), (32000, 4096));
        let sibling = find("sibling");
        assert_eq!(sibling.name, "False");
        assert_eq!(sibling.input, ["False", r#"["can't", None]"#, "1e-07"]);
        let route = Route::select(Some(dir.path()), Some("offline-demo"), "mixed")
            .unwrap()
            .unwrap();
        let selected = route.primary();
        assert_eq!(
            (selected.context_window, selected.max_tokens),
            (32000, 4096)
        );
        let headers = route.headers(selected, &mut vec![]).unwrap();
        assert_eq!(
            headers,
            [
                ("X-Count".into(), "17".into()),
                ("X-Empty".into(), "None".into()),
                ("X-Flag".into(), "False".into()),
                ("X-Literal".into(), "\u{202e}".into()),
                ("X-Nested".into(), r"['\u202e\ue000\U000f0000界']".into())
            ]
        );
    }

    #[test]
    fn model_headers_stringify_null_but_thinking_preserves_it() {
        let config: Value = serde_json::from_str(CONFIG).unwrap();
        let provider = &config["providers"]["offline-demo"];
        let mut row = provider["models"][0].clone();
        row.as_object_mut().unwrap().remove("input");
        let mut m = Model::new("offline-demo", "mixed");
        apply(&mut m, &row, false).unwrap();
        apply(&mut m, &provider["modelOverrides"]["mixed"], true).unwrap();
        assert_eq!(
            m.extra["headers"],
            json!({"X-Count":"17","X-Flag":"False","X-Empty":"None","X-Literal":"\u{202e}","X-Nested":r"['\u202e\ue000\U000f0000界']"})
        );
        assert_eq!(
            m.extra["thinkingLevelMap"],
            json!({"low":"False","off":null,"high":"3"})
        );
    }

    #[test]
    fn configured_provider_headers_stringify_and_inherit_before_model_overrides() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("models.json"),
            include_str!("../../tests/model_registry/provider_headers.json"),
        )
        .unwrap();
        let route = Route::select(
            Some(dir.path()),
            Some("fixture-demo"),
            "fixture-demo/primary",
        )
        .unwrap()
        .unwrap();

        for (model, stage) in [
            (route.primary(), "override"),
            (route.model("sibling").unwrap(), "True"),
        ] {
            assert_eq!(
                route.headers(model, &mut vec![]),
                Ok(vec![
                    ("X-Count".into(), "17".into()),
                    ("X-Empty".into(), "None".into()),
                    (
                        "X-Nested".into(),
                        "{'z': 'demo', 'a': [False, None]}".into()
                    ),
                    ("X-Stage".into(), stage.into()),
                ])
            );
        }
    }
}
