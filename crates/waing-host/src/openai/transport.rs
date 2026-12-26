//! Engine-specific error formatting for the shared AI transport.
pub(crate) use waing_ai::transport::*;

/// What stands in for a credential, as the engine and the Python reference write it.
const MASK: &str = "[REDACTED]";
/// A key shorter than this is replaced nowhere: it would rewrite status numbers and
/// fixed words that callers read. The engine's `trace_text` draws the same line for
/// text; its projection of message values masks a known secret of any length.
const SHORTEST_KEY: usize = 4;
/// Error text made safe to leave this crate. The client's own key goes first and
/// literally, whatever its shape, so a pattern cannot mask part of it and leave the
/// rest. Then the engine's credential patterns run. The key never leaves this crate.
pub(crate) fn masked(text: &str, key: &str) -> String {
    let text = if key.chars().count() < SHORTEST_KEY {
        text.to_owned()
    } else {
        text.replace(key, MASK)
    };
    // With no secrets this is the engine's `clean_text`.
    crate::contracts::values::trace_text(&text, &[])
}
/// The reference's bound on the provider's words in an error text, in characters.
const SHOWN: usize = 4_000;
/// The error text for a complete refusal, in the shape the Python reference writes
/// (`waing/ai/providers/provider_errors.py`) and the engine's overflow rules read,
/// with the provider's own words made safe to leave this crate. In those words the
/// client's key is replaced literally and at any length; a JSON body goes through the
/// engine's projection and is written compactly; then the engine's credential
/// patterns run, and the result is cut to the reference's bound. The crate's own
/// words around them are not touched here. `label` names the API where the reference
/// does. A body with nothing to show reads `<status> status code (no body)`.
pub(crate) fn refusal_text(label: Option<&str>, status: u16, said: &[u8], key: &str) -> String {
    // A body that fills what is kept was cut, perhaps inside the key, and no rule
    // can recognise part of a key. Drop a key's length from the end, so that no
    // part of a key that the cut divided is left.
    let whole = if said.len() >= KEPT {
        KEPT.saturating_sub(key.len())
    } else {
        said.len()
    };
    let said = String::from_utf8_lossy(&said[..whole]);
    let secrets: &[&str] = if key.is_empty() { &[] } else { &[key] };
    let said = match serde_json::from_str::<serde_json::Value>(said.trim()) {
        // Compact, as the reference writes it. Control characters leave escaped.
        Ok(mut body) => {
            // Before the engine's projection, which has the same rule for a value
            // after a secret name as its text patterns.
            bearers(&mut body);
            crate::contracts::values::redact(&body, secrets).to_string()
        }
        // Plain text is shown as text, so nothing in it may drive a terminal.
        Err(_) => {
            let plain = |c: char| !c.is_control() || matches!(c, '\n' | '\t');
            let text: String = said.chars().map(|c| if plain(c) { c } else { ' ' }).collect();
            text.trim().to_owned()
        }
    };
    if said.is_empty() {
        return format!("{status} status code (no body)");
    }
    let said = if key.is_empty() {
        said
    } else {
        said.replace(key, MASK)
    };
    let said = crate::contracts::values::trace_text(&bearer(&said), &[]);
    let length = said.chars().count();
    let said = if length > SHOWN {
        let kept: String = said.chars().take(SHOWN).collect();
        format!("{kept}... [truncated {} chars]", length - SHOWN)
    } else {
        said
    };
    match label {
        Some(label) => format!("{label} API error ({status}): {said}"),
        None => format!("{status}: {said}"),
    }
}
/// The reference's own rule for a bearer credential in provider text
/// (`waing/ai/error_redaction.py`, `Bearer\s+[^\s",}]+`), applied before the
/// engine's patterns. The engine's rule for a value after a secret name stops at
/// the first space, so in `token: Bearer abc` it would mask the word and leave the
/// credential. The engine's file is not changed for this: a wider rule there was
/// tried and let a later credential through (review finding S1).
fn bearer(text: &str) -> String {
    const WORD: &str = "bearer";
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    loop {
        let found = rest
            .char_indices()
            .find(|&(i, _)| rest[i..].get(..WORD.len()).is_some_and(|w| w.eq_ignore_ascii_case(WORD)));
        let Some((at, _)) = found else {
            out.push_str(rest);
            return out;
        };
        let after = &rest[at + WORD.len()..];
        let value = after.trim_start();
        let length = value
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | ',' | '}'))
            .unwrap_or(value.len());
        if value.len() == after.len() || length == 0 || value[..length].ends_with([':', '=']) {
            // No space after the word, or nothing after the space: not a credential.
            // A name with its separator is left for the engine, which masks the
            // value after it; masking the name here would hide that it is one.
            out.push_str(&rest[..at + WORD.len()]);
            rest = after;
            continue;
        }
        out.push_str(&rest[..at + WORD.len()]);
        out.push(' ');
        out.push_str(MASK);
        rest = &value[length..];
    }
}
/// [`bearer`] for every string of a JSON body.
fn bearers(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = bearer(text),
        serde_json::Value::Array(items) => items.iter_mut().for_each(bearers),
        serde_json::Value::Object(fields) => fields.values_mut().for_each(bearers),
        _ => {}
    }
}
/// Mask the error text of a message that is about to leave this crate.
pub(crate) fn mask_error(fields: &mut serde_json::Map<String, serde_json::Value>, key: &str) {
    if let Some(serde_json::Value::String(text)) = fields.get_mut("error_message") {
        *text = masked(text, key);
    }
}
#[cfg(test)]
mod tests;
