//! CLI selector semantics. Caller supplies the registry and configured-auth predicate.
use super::{Match, Model, pattern, providers};
use serde_json::json;
pub struct Selection {
    pub model: Model,
    pub thinking: Option<String>,
    pub warning: Option<String>,
}
fn level(s: &str) -> (&str, Option<&str>) {
    match s.rsplit_once(':') {
        Some((id, v @ ("off" | "minimal" | "low" | "medium" | "high" | "xhigh" | "max"))) => {
            (id, Some(v))
        }
        _ => (s, None),
    }
}
fn selected(model: &Model, thinking: Option<&str>) -> Selection {
    Selection {
        model: model.clone(),
        thinking: thinking.map(str::to_owned),
        warning: None,
    }
}
fn find_provider(s: &str, models: &[Model]) -> Option<String> {
    if let Some(m) = models.iter().find(|m| m.provider.eq_ignore_ascii_case(s)) {
        return Some(m.provider.clone());
    }
    let id = providers::normalize(s);
    providers::providers()
        .iter()
        .any(|p| p.id == id)
        .then_some(id)
}
pub fn resolve_cli(
    reference: &str,
    explicit: Option<&str>,
    thinking: Option<&str>,
    models: &[Model],
    configured: impl Fn(&Model) -> bool,
) -> Result<Option<Selection>, String> {
    if reference.is_empty() {
        return Ok(None);
    }
    let prefix = reference.split_once('/');
    let provider = match explicit {
        Some(p) => Some(find_provider(p, models).ok_or_else(|| {
            format!(
                "Unknown provider \"{p}\". Use --list-models to see available providers/models."
            )
        })?),
        None => prefix.and_then(|(p, _)| find_provider(p, models)),
    };
    let Some(provider) = provider else {
        if let Some(m) = models.iter().find(|m| m.id.eq_ignore_ascii_case(reference)) {
            return Ok(Some(selected(m, None)));
        }
        return pattern(reference, models)
            .filter(|m| m.warning.is_none())
            .map(|m| Some(selected(m.model, m.thinking)))
            .ok_or_else(|| {
                format!(
                    "Model \"{reference}\" not found. Use --list-models to see available models."
                )
            });
    };
    let raw = prefix
        .filter(|(p, _)| find_provider(p, models).as_ref() == Some(&provider))
        .map_or(reference, |(_, id)| id);
    if raw.is_empty() {
        return Err("Missing model id".into());
    }
    let candidates: Vec<_> = models
        .iter()
        .filter(|m| m.provider == provider)
        .cloned()
        .collect();
    let notice = |m: &Model| {
        format!(
            "Model \"{raw}\" is not listed for provider \"{provider}\". Using \"{}/{}\".",
            m.provider, m.id
        )
    };
    if let Some(hit) = pattern(raw, &candidates).filter(|h| h.warning.is_none()) {
        let mut result = selected(hit.model, hit.thinking);
        if explicit.is_none() {
            if !configured(hit.model) {
                let mut alternatives = models.iter().filter(|m| {
                    m.id.eq_ignore_ascii_case(reference) && m.provider != provider && configured(m)
                });
                if let Some(only) = alternatives.next()
                    && alternatives.next().is_none()
                {
                    return Ok(Some(selected(only, None)));
                }
            }
            if !raw.to_lowercase().starts_with(&hit.model.id.to_lowercase()) {
                result.warning = Some(notice(hit.model));
            }
        }
        return Ok(Some(result));
    }
    if explicit.is_none()
        && let Some(hit) = pattern(reference, models).filter(|m| m.warning.is_none())
    {
        let mut chosen = selected(hit.model, hit.thinking);
        chosen.warning = Some(notice(hit.model));
        return Ok(Some(chosen));
    }
    let (id, suffix) = if thinking.is_some() {
        (raw, None)
    } else {
        level(raw)
    };
    if id.is_empty() {
        return Err("Missing model id".into());
    }
    let mut m = super::DEFAULT_MODELS
        .iter()
        .find(|(p, _)| *p == provider)
        .and_then(|(_, id)| candidates.iter().find(|m| m.id == *id))
        .or_else(|| candidates.first())
        .cloned()
        .unwrap_or_else(|| {
            let mut v = Model::new(&provider, id);
            v.context_window = 128000;
            // Only the custom profile sets default_max_tokens in the catalog.
            v.max_tokens = if provider == "custom" { 65_536 } else { 8_192 };
            // A resolved profile has Python's default zero rates even when
            // no price is known. Unresolved models can still lack a cost.
            v.cost = Some(Default::default());
            if let Some(p) = providers::providers().iter().find(|p| p.id == provider) {
                v.extra.insert("baseUrl".into(), json!(p.base_url));
                v.extra.insert("api".into(), json!("openai-completions"));
            }
            v
        });
    m.name = id.into();
    m.id = id.into();
    if thinking.or(suffix).is_some_and(|l| l != "off") {
        m.extra.insert("reasoning".into(), json!(true));
    }
    Ok(Some(Selection {
        model: m,
        thinking: suffix.map(str::to_owned),
        warning: Some(format!(
            "Model \"{id}\" not found for provider \"{provider}\". Using custom model id."
        )),
    }))
}

// Iterative glob evaluation avoids recursive backtracking for user input.
fn glob(s: &str, pattern: &str) -> bool {
    let s = s.to_lowercase().chars().collect::<Vec<_>>();
    let pattern = pattern.to_lowercase().chars().collect::<Vec<_>>();
    let mut reachable = vec![false; s.len() + 1];
    reachable[0] = true;
    let mut i = 0;
    while i < pattern.len() {
        let c = pattern[i];
        i += 1;
        if c == '*' {
            for j in 1..=s.len() {
                reachable[j] |= reachable[j - 1];
            }
            continue;
        }
        let mut class = None;
        if c == '['
            && let Some(end) = pattern[i..].iter().position(|x| *x == ']')
            && end > 0
        {
            class = Some(&pattern[i..i + end]);
            i += end + 1;
        }
        for j in (1..=s.len()).rev() {
            let ch = s[j - 1];
            reachable[j] = reachable[j - 1]
                && match class {
                    None => c == '?' || c == ch,
                    Some(mut list) => {
                        let negative = list[0] == '!';
                        if negative {
                            list = &list[1..];
                        }
                        let mut found = false;
                        while !list.is_empty() {
                            if list.len() >= 3 && list[1] == '-' {
                                found |= (list[0]..=list[2]).contains(&ch);
                                list = &list[3..];
                            } else {
                                found |= list[0] == ch;
                                list = &list[1..];
                            }
                        }
                        found != negative
                    }
                };
        }
        reachable[0] = false;
    }
    reachable[s.len()]
}
pub fn scope<'a, 's>(
    patterns: &[&'s str],
    models: &'a [Model],
) -> (Vec<Match<'a, 's>>, Vec<String>) {
    let mut hits = vec![];
    let mut warnings = vec![];
    let mut seen = std::collections::HashSet::new();
    for &raw in patterns {
        let mut found = false;
        let mut add = |hit: Match<'a, 's>| {
            found = true;
            if let Some(w) = &hit.warning {
                warnings.push(w.clone())
            }
            if seen.insert((&hit.model.provider, &hit.model.id)) {
                hits.push(hit)
            }
        };
        if raw.contains(['*', '?', '[']) {
            let (p, thinking) = level(raw);
            for model in models {
                if glob(&model.id, p) || glob(&format!("{}/{}", model.provider, model.id), p) {
                    add(Match {
                        model,
                        thinking,
                        warning: None,
                    });
                }
            }
        } else if let Some(hit) = pattern(raw, models) {
            add(hit);
        }
        if !found {
            warnings.push(format!("No models match pattern \"{raw}\""));
        }
    }
    (hits, warnings)
}
