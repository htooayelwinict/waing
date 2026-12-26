//! The model picker and the client rebuild share one launch-time route.
use super::*;
use crate::compose::registry::{self, Route};
use std::{collections::BTreeMap, sync::Arc};
use waing_host::models::{self, Model};

#[cfg(test)]
mod tests;

#[derive(Default)]
pub(super) struct Choices {
    pub ids: Vec<String>,
    names: Vec<(String, String)>,
    levels: BTreeMap<String, String>,
    pub startup: Option<String>,
    route: Option<Arc<Route>>,
}

fn safe_label(id: &str) -> bool {
    !id.trim().is_empty() && !id.chars().any(char::is_control)
}

fn scoped<'a, 'b>(patterns: &[&'b str], group: &'a [Model]) -> Vec<models::Match<'a, 'b>> {
    let (hits, warnings) = models::scope(patterns, group);
    for warning in warnings {
        eprintln!("Warning: {}", warning.escape_debug());
    }
    hits
}

impl Choices {
    pub fn load(o: &Options<'_>, agent: Option<&Path>, route: Option<Arc<Route>>) -> Result<Self, Exit> {
        let mut choices = Self { route, ..Self::default() };
        if o.offline || o.trust != Some(true) {
            return Ok(choices);
        }
        let explicit = flag(o, "--provider");
        let provider = match choices.route.as_ref() {
            Some(r) => r.primary().provider.clone(),
            None => match explicit {
                Some(p) if models::providers::normalize(p) == "amazon-bedrock" => "amazon-bedrock".into(),
                Some(p) if p != "local" && !p.ends_with("-loopback") => p.to_owned(),
                _ => return Ok(choices),
            },
        };
        let patterns: Vec<_> = flag(o, "--models").unwrap_or_default()
            .split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
        let builtin = matches!(provider.as_str(),
            "openai" | "amazon-bedrock" | "openai-codex" | "github-copilot" | "anthropic");
        let starting = !patterns.is_empty() && !has(o, "--model");
        let mut candidates = if let Some(r) = &choices.route {
            r.models().cloned().collect::<Vec<_>>()
        } else if starting || builtin {
            registry::catalog(agent).into_iter().filter(|m| m.provider == provider).collect()
        } else {
            return Ok(choices);
        };
        candidates.retain(|m| safe_label(&m.id));

        // A scope may pick the initial model only for an explicit provider.
        // Subject that first match to exactly the same route checks as --model.
        if starting {
            let first = models::scope(&patterns, &candidates).0.first()
                .map(|hit| hit.model.id.clone())
                .ok_or_else(|| error("No models match --models for this provider."))?;
            if let Some(r) = Route::select(agent, explicit, &first).map_err(error)? {
                if r.primary().provider != provider || r.primary().id != first {
                    return Err(error("The selected model route changed. Start a new chat."));
                }
                candidates = r.models().filter(|m| safe_label(&m.id)).cloned().collect();
                choices.route = Some(Arc::new(r));
            }
            choices.startup = Some(first);
        }
        if choices.route.is_none() {
            // Metadata can customize names. It cannot turn a disk-only ID into
            // a built-in transport or select an unsupported provider.
            if !builtin {
                return Err(error("This provider is unavailable."));
            }
            let known = models::catalog();
            candidates.retain(|m| known.iter().any(|k| k.provider == provider && k.id == m.id));
        }
        let current = choices.route.as_ref().map(|r| r.primary().id.as_str())
            .or_else(|| flag(o, "--model"));
        let mut rows: Vec<_> = if patterns.is_empty() {
            candidates.iter().map(|m| (m.id.as_str(), m.name.as_str())).collect()
        } else {
            scoped(&patterns, &candidates).into_iter().map(|hit| {
                if let Some(level) = hit.thinking {
                    choices.levels.insert(hit.model.id.clone(), level.to_owned());
                }
                (hit.model.id.as_str(), hit.model.name.as_str())
            }).collect()
        };
        if let Some(first) = &choices.startup
            && rows.first().map(|(id, _)| *id) != Some(first.as_str())
        {
            return Err(error("The scoped model is unavailable on this route."));
        }
        if let Some(id) = current.filter(|id| safe_label(id))
            && !rows.iter().any(|(offered, _)| *offered == id)
        {
            let name = candidates.iter().find(|m| m.id == id).map_or(id, |m| m.name.as_str());
            rows.push((id, name));
        }
        for (id, name) in rows {
            choices.ids.push(id.to_owned());
            let name = if safe_label(name) { name } else { id };
            choices.names.push((format!("{provider}/{id}"), name.to_owned()));
        }
        Ok(choices)
    }

    pub fn configure(&self, ui: &mut interactive::Session) {
        if self.names.is_empty() {
            return;
        }
        ui.supported.extend(["model".to_owned(), "models".to_owned()]);
        ui.model_names = self.names.clone();
        ui.providers = self.names.iter().filter_map(|(label, _)| label.split_once('/').map(|(provider, _)| provider.to_owned()))
            .fold(Vec::new(), |mut providers, provider| { if !providers.contains(&provider) { providers.push(provider); } providers });
        ui.models = self.names.iter().map(|(label, _)| label.clone()).collect();
        if !ui.models.contains(&ui.model) {
            ui.models.push(ui.model.clone());
        }
    }

    pub fn options<'a>(&'a self, o: &Options<'a>, selected: Option<&'a str>) -> Options<'a> {
        let mut options = o.clone();
        if let Some(id) = selected.or(self.startup.as_deref()) {
            options.flags.push(("--model", Some(id)));
            if !has(o, "--thinking") && let Some(level) = self.levels.get(id) {
                options.flags.push(("--thinking", Some(level)));
            }
        }
        options
    }

    pub fn route_for(&self, o: &Options<'_>, selected: Option<&str>) -> Result<Option<Arc<Route>>, Exit> {
        if selected.is_some_and(|id| !self.ids.iter().any(|m| m == id)) {
            return Err(error("The requested model is unavailable on this route."));
        }
        if let Some(r) = &self.route {
            return match selected {
                Some(id) => r.selected(id).map(Arc::new).map(Some).map_err(error),
                None => Ok(Some(r.clone())),
            };
        }
        if (selected.is_some() || self.startup.is_some()) && compose::configured_route(o)?.is_some() {
            return Err(error("The provider configuration changed. Start a new chat to approve it."));
        }
        Ok(None)
    }
}
