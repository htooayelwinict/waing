//! A configured route is pinned at startup. Rereading credentials must never
//! reread a destination or switch the provider selected by a parent chat.
use super::*;
use std::collections::BTreeMap;
use waing_host::openai::Configured;

#[derive(Clone)]
pub(crate) struct Route {
    pub host: String,
    selected: usize,
    models: Vec<Model>,
    headers: Value,
    key: Option<String>,
    pub use_store: bool,
    names: &'static [&'static str],
}

const INVALID: &str = "Invalid or unsupported configured model route.";

impl Route {
    pub fn select(
        agent: Option<&Path>,
        explicit: Option<&str>,
        reference: &str,
    ) -> Result<Option<Self>, &'static str> {
        if matches!(
            explicit.unwrap_or_default(),
            "local" | "openai-codex" | "github-copilot" | "amazon-bedrock" | "anthropic"
        ) || explicit.is_some_and(|p| p.ends_with("-loopback"))
            || reference.is_empty()
        {
            return Ok(None);
        }
        let Some(path) = agent.map(|p| p.join("models.json")) else {
            return Ok(None);
        };
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(INVALID),
        };
        let root: Value = serde_json::from_str(&uncomment(&text)).map_err(|_| INVALID)?;
        let Some(configs) = root["providers"].as_object() else {
            return Ok(None);
        };
        if explicit.is_some_and(|p| !configs.keys().any(|name| name.eq_ignore_ascii_case(p))) {
            return Ok(None);
        }
        // Match a complete provider/id before considering a literal slash ID.
        // An explicit provider limits both searches to its own models.
        let mut models = overlay_from(&models::catalog(), &root).ok_or(INVALID)?;
        if let Some(provider) = explicit {
            models.retain(|m| m.provider.eq_ignore_ascii_case(provider));
        }
        let model = models::exact(reference, &models).ok_or(INVALID)?;
        let provider = model.provider.as_str();
        let Some(cfg) = configs.get(provider) else {
            return Ok(None);
        };
        let builtin = providers::providers().iter().find(|p| p.id == provider);
        let id = &model.id;
        if matches!(
            provider,
            "local" | "openai-codex" | "github-copilot" | "amazon-bedrock" | "anthropic"
        ) || provider.ends_with("-loopback")
            || provider.trim().is_empty()
            || providers::normalize(provider) != provider
            || provider.contains(['/', '\\'])
            || provider.chars().any(char::is_control)
            || id.to_lowercase().contains("claude")
            || cfg.get("oauth").is_some()
        {
            return Err(INVALID);
        }
        let endpoint = Configured::endpoint(model).map_err(|_| INVALID)?;
        let base = model.extra["baseUrl"].as_str().ok_or(INVALID)?;
        let use_store =
            builtin.is_none_or(|p| base.trim_end_matches('/') == p.base_url.trim_end_matches('/'));
        let key = field(cfg, "apiKey", "api_key").as_str().map(str::to_owned);
        if provider == "openai"
            && use_store
            && key.is_none()
            && cfg.get("headers").is_none()
            && model.extra.get("headers").is_none()
            && cfg.get("models").is_none()
            && explicit.is_some()
            && reference == id
            && model.extra.get("api").and_then(Value::as_str) == Some("openai-responses")
        {
            return Ok(None);
        }
        if !use_store && key.is_none() {
            return Err(INVALID);
        }
        let host = endpoint
            .split_once("://")
            .ok_or(INVALID)?
            .1
            .split('/')
            .next()
            .ok_or(INVALID)?
            .to_owned();
        let group: Vec<_> = models
            .iter()
            .filter(|m| {
                m.provider == provider && Configured::endpoint(m).is_ok_and(|url| url == endpoint)
            })
            .cloned()
            .collect();
        let selected = group.iter().position(|m| &m.id == id).ok_or(INVALID)?;
        let route = Self {
            selected,
            host,
            models: group,
            headers: cfg["headers"].clone(),
            key,
            use_store,
            names: builtin.map_or(&[][..], |p| p.credential_names),
        };
        route.model(id)?;
        Ok(Some(route))
    }

    pub fn primary(&self) -> &Model {
        &self.models[self.selected]
    }

    /// Only unambiguous siblings on the exact approved endpoint.
    pub(crate) fn models(&self) -> impl Iterator<Item = &Model> {
        self.models.iter().filter(|m| self.model(&m.id).is_ok())
    }

    /// Switching the active model must not reload a destination, headers or key.
    pub(crate) fn selected(&self, id: &str) -> Result<Self, &'static str> {
        self.model(id)?;
        let selected = self.models.iter().position(|m| m.id == id).ok_or(INVALID)?;
        Ok(Self { selected, ..self.clone() })
    }

    pub fn model(&self, id: &str) -> Result<&Model, &'static str> {
        let mut hits = self.models.iter().filter(|m| m.id == id);
        let m = hits.next().ok_or(INVALID)?;
        if hits.next().is_some() || id.to_lowercase().contains("claude") {
            return Err(INVALID);
        }
        Ok(m)
    }

    pub fn fallback(&self, parts: &mut Vec<String>) -> Option<String> {
        if self.use_store {
            for name in self.names {
                if let Some(value) = super::super::env(name).filter(|v| !v.trim().is_empty()) {
                    return Some(value);
                }
            }
        }
        self.expand(self.key.as_deref()?, parts)
    }

    pub fn headers(
        &self,
        m: &Model,
        parts: &mut Vec<String>,
    ) -> Result<Vec<(String, String)>, &'static str> {
        let mut headers = BTreeMap::new();
        for set in [
            &self.headers,
            m.extra.get("headers").unwrap_or(&Value::Null),
        ] {
            if set.is_null() {
                continue;
            }
            for (name, value) in set.as_object().ok_or(INVALID)? {
                let text = metadata::text(value);
                let resolved = self
                    .expand(&text, parts)
                    .ok_or("A configured provider header is unavailable.")?;
                headers.insert(name.to_ascii_lowercase(), (name.clone(), resolved));
            }
        }
        Ok(headers.into_values().collect())
    }

    // Literal values and the reference's $NAME, ${NAME}, $$ and $! templates.
    // This path never executes a shell command or consults a project dotenv.
    pub(crate) fn expand(&self, mut text: &str, parts: &mut Vec<String>) -> Option<String> {
        if text.starts_with('!') {
            return None;
        }
        let mut output = String::new();
        while let Some((before, tail)) = text.split_once('$') {
            output.push_str(before);
            if tail.starts_with(['$', '!']) {
                output.push(tail.as_bytes()[0] as char);
                text = &tail[1..];
                continue;
            }
            let (name, rest) = if let Some(v) = tail.strip_prefix('{') {
                v.split_once('}')?
            } else {
                tail.split_at(
                    tail.bytes()
                        .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                        .count(),
                )
            };
            if name.is_empty()
                || name.as_bytes()[0].is_ascii_digit()
                || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            {
                return None;
            }
            // A replacement URL does not inherit another provider's named key.
            if providers::providers()
                .iter()
                .any(|p| p.credential_names.contains(&name))
                && !(self.use_store && self.names.contains(&name))
            {
                return None;
            }
            let value = super::super::env(name).filter(|s| !s.is_empty())?;
            output.push_str(&value);
            parts.push(value);
            text = rest;
        }
        output.push_str(text);
        Some(output)
    }
}
