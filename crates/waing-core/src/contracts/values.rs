//! Pure runtime values shared with configuration and provider adapters.
use serde_json::Value;
#[derive(Default)]
pub struct AbortSignal {
    aborted: bool,
    callbacks: Vec<Option<Box<dyn FnOnce() + Send>>>,
}
impl AbortSignal {
    pub fn register(&mut self, f: impl FnOnce() + Send + 'static) -> usize {
        let id = self.callbacks.len();
        if self.aborted {
            f()
        } else {
            self.callbacks.push(Some(Box::new(f)))
        }
        id
    }
    pub fn remove(&mut self, id: usize) {
        if let Some(f) = self.callbacks.get_mut(id) {
            *f = None
        }
    }
    pub fn abort(&mut self) {
        if self.aborted {
            return;
        }
        self.aborted = true;
        for f in std::mem::take(&mut self.callbacks).into_iter().flatten() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        }
    }
    pub fn aborted(&self) -> bool {
        self.aborted
    }
}
const MASK: &str = "[REDACTED]";
// Classify original names before any wire spelling changes. Accounting fields
// such as total_tokens and cacheReadTokens are ordinary numeric metadata.
#[derive(Clone, Copy)]
enum Field {
    Public,
    Count,
    Details,
    Feedback,
    Secret,
    Header,
}
fn classify(name: &str) -> Field {
    let key: String = name
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|c| c.to_ascii_lowercase())
        .collect();
    match key.as_str() {
        // Explicit schema names only. Never grant a numeric exception to
        // arbitrary suffixes such as accessTokens or refreshTokenCount.
        // Model price tiers, generation limits and context budgets.
        "inputtokensabove"
        | "maxtokens"
        | "maxoutputtokens"
        | "maxcompletiontokens"
        | "defaultmaxtokens"
        | "shrunkmaxtokens"
        | "availabletokens"
        | "budgettokens"
        | "tokenbudget"
        | "reservetokens"
        | "contexttokens" => Field::Count,
        // Usage, provider-specific accounting and context estimates.
        "tokens"
        | "tokencount"
        | "totaltokens"
        | "inputtokens"
        | "outputtokens"
        | "prompttokens"
        | "completiontokens"
        | "reasoningtokens"
        | "thinkingtokens"
        | "cachedtokens"
        | "numcachedtokens"
        | "promptcachehittokens"
        | "cachereadtokens"
        | "cachewritetokens"
        | "cachecreationinputtokens"
        | "cachereadinputtokens"
        | "cachewriteinputtokens"
        | "creationtokens"
        | "audiotokens"
        | "texttokens"
        | "imagetokens"
        | "acceptedpredictiontokens"
        | "rejectedpredictiontokens"
        | "prompttokencount"
        | "cachedcontenttokencount"
        | "candidatestokencount"
        | "thoughtstokencount"
        | "totaltokencount"
        | "usagetokens"
        | "trailingtokens"
        | "systemtokens"
        | "tooltokens"
        | "messagetokens" => Field::Count,
        // Compaction policy, timing and checkpoint metadata.
        "tokenline" if matches!(name, "token_line" | "tokenLine") => Field::Feedback,
        "handofftokens"
        | "targettokens"
        | "tokensbefore"
        | "tokensafter"
        | "beforetokens"
        | "aftertokens"
        | "deepbaselinetokens"
        | "effectiveinputtokens"
        | "roughtokens"
        | "summarizermaxoutputtokens"
        | "summarizermaxtokens"
        | "summarymaxtokens"
        | "tailsoftceilingtokens"
        | "tailtargettokens"
        | "thresholdtokens"
        | "triggertokens" => Field::Count,
        "inputtokensdetails"
        | "outputtokensdetails"
        | "prompttokensdetails"
        | "completiontokensdetails" => Field::Details,
        "headers" | "providerheaders" | "rawheaders" => Field::Header,
        _ if key.contains("authorization") || key.contains("cookie") => Field::Header,
        _ if [
            "apikey",
            "secret",
            "password",
            "credential",
            "privatekey",
            "connectionstring",
            "token",
        ]
        .iter()
        .any(|k| key.contains(k)) =>
        {
            Field::Secret
        }
        _ => Field::Public,
    }
}
// Without a structured value there is no proof of an accounting shape.
pub fn sensitive(name: &str) -> bool {
    !matches!(classify(name), Field::Public)
}
#[doc(hidden)]
pub fn safe_field(name: &str, value: &Value) -> bool {
    match classify(name) {
        Field::Public => true,
        Field::Count => value.is_number(),
        Field::Details => value.is_object(),
        Field::Feedback => value.as_str().is_some_and(feedback_line),
        Field::Secret | Field::Header => false,
    }
}

// context::feedback emits two request-size formats. Limit the token-bearing
// string exception to those formats, then apply ordinary text projection.
fn feedback_line(line: &str) -> bool {
    fn count(text: &str) -> bool {
        let mut groups = text.split(',');
        let first = groups.next().unwrap_or_default();
        (1..=3).contains(&first.len())
            && first.bytes().all(|b| b.is_ascii_digit())
            && groups.all(|group| group.len() == 3 && group.bytes().all(|b| b.is_ascii_digit()))
            && text.replace(',', "").parse::<u64>().is_ok()
    }
    let Some(size) = line.strip_prefix("Approx request size: ~") else {
        return false;
    };
    if let Some(old) = size.strip_suffix(" tokens (unchanged)") {
        return count(old);
    }
    size.strip_suffix(" tokens")
        .and_then(|pair| pair.split_once(" → ~"))
        .is_some_and(|(old, new)| count(old) && count(new))
}

fn replace_known(mut text: String, secrets: &[&str], min: usize) -> String {
    let mut sorted = secrets.to_vec();
    sorted.sort_by_key(|s| std::cmp::Reverse(s.chars().count()));
    sorted.dedup();
    for k in sorted {
        if k.chars().count() >= min {
            text = text.replace(k, MASK)
        }
    }
    text
}
pub fn redact(v: &Value, secrets: &[&str]) -> Value {
    project(v.clone(), secrets, true)
}
pub fn trace_text(s: &str, secrets: &[&str]) -> String {
    replace_known(clean_text(s), secrets, 4)
}
// Spans use UTF-8 offsets into the original logical string. A mask belongs
// to the first contributing block, and subsequent blocks lose only overlap.
fn spans(text: &str, keep_scheme: bool) -> Vec<std::ops::Range<usize>> {
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < text.len() {
        let tail = &text[i..];
        let ch = tail.chars().next().unwrap();
        let mut start = i;
        let mut end = i;
        if matches!(ch, '=' | ':') {
            let key = text[..i]
                .trim_end_matches([' ', '\t', '"', '\''])
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && !matches!(c, '_' | '-' | '.'))
                .next()
                .unwrap_or_default();
            let field = classify(key);
            if !matches!(field, Field::Public) {
                let rest = tail[1..].trim_start_matches([' ', '\t']);
                start = text.len() - rest.len();
                if matches!(field, Field::Header) {
                    end = start + rest.find(['\r', '\n']).unwrap_or(rest.len());
                } else if let Some(q @ ('"' | '\'')) = rest.chars().next() {
                    start += 1;
                    let mut escape = false;
                    end = text.len();
                    for (offset, c) in text[start..].char_indices() {
                        if !escape && c == q {
                            end = start + offset;
                            break;
                        }
                        escape = !escape && c == '\\';
                    }
                } else {
                    end = start
                        + rest
                            .find(|c: char| {
                                c.is_whitespace() || matches!(c, ',' | '}' | '"' | '\'')
                            })
                            .unwrap_or(rest.len());
                    // A count is not a credential. After an exact count name, a
                    // value of ASCII digits only stays, as `safe_field` keeps a
                    // JSON number. Anything else there is masked whole.
                    if matches!(field, Field::Count)
                        && end > start
                        && text[start..end].bytes().all(|b| b.is_ascii_digit())
                    {
                        end = start;
                    }
                }
            }
        } else if tail
            .get(..6)
            .is_some_and(|p| p.eq_ignore_ascii_case("bearer"))
        {
            let rest = tail[6..].trim_start();
            if rest.len() < tail.len() - 6 && !rest.is_empty() {
                if keep_scheme {
                    start = text.len() - rest.len();
                }
                end =
                    text.len() - rest.len() + rest.find(char::is_whitespace).unwrap_or(rest.len());
            }
        } else if tail.get(..3).is_some_and(|p| p.eq_ignore_ascii_case("sk-")) {
            let n = tail
                .bytes()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
                .count();
            // The ordinary compound “task-specific” contains a key-shaped
            // suffix. Keep embedded keys masked in every other token, including
            // longer strings that only start with this word. Configured secrets
            // and credential fields are still handled independently.
            let prose = tail[..n].eq_ignore_ascii_case("sk-specific")
                && text[..i].rsplit(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
                    .next().is_some_and(|word| word.eq_ignore_ascii_case("ta"));
            if n >= 11 && !prose {
                end = i + n;
            }
        }
        if end > start {
            ranges.push(start..end);
            i = end;
        } else {
            i += ch.len_utf8();
        }
    }
    ranges
}

pub(crate) fn project_parts(parts: &mut [&mut String]) {
    mask_parts(parts, false);
}
fn mask_parts(parts: &mut [&mut String], keep_scheme: bool) {
    let text: String = parts.iter().map(|s| s.as_str()).collect();
    let ranges = spans(&text, keep_scheme);
    apply_masks(parts, &text, &ranges)
}
fn apply_masks(parts: &mut [&mut String], text: &str, ranges: &[std::ops::Range<usize>]) {
    if ranges.is_empty() {
        return;
    }
    let mut offset = 0;
    let mut ranges = ranges.iter().peekable();
    for part in parts {
        let limit = offset + part.len();
        let mut clean = String::new();
        while let Some(span) = ranges.peek() {
            if span.start >= limit {
                break;
            }
            if span.start >= offset {
                clean.push_str(&text[offset..span.start]);
                clean.push_str(MASK);
            }
            offset = limit.min(span.end);
            if span.end > limit {
                break;
            }
            ranges.next();
        }
        clean.push_str(&text[offset..limit]);
        **part = clean;
        offset = limit;
    }
}
#[doc(hidden)]
pub fn clean_text(s: &str) -> String {
    let mut text = s.to_owned();
    project_parts(&mut [&mut text]);
    text
}

// These are distinct renderings. In particular a bare metadata string in
// an array cannot interrupt the typed text consumed by Message::text.
fn project_blocks(items: &mut [Value], keep_scheme: bool, secrets: &[&str]) {
    let (mut text, mut thinking, mut plain, mut strings) = (vec![], vec![], vec![], vec![]);
    for item in items {
        match item {
            Value::String(s) => strings.push(s),
            Value::Object(fields) => {
                let (channel, key) = match fields.get("type").map(Value::as_str) {
                    Some(Some("text")) => (&mut text, "text"),
                    Some(Some("thinking")) => (&mut thinking, "thinking"),
                    None => (&mut plain, "text"),
                    _ => continue,
                };
                if let Some(Value::String(s)) = fields.get_mut(key) {
                    channel.push(s);
                }
            }
            _ => {}
        }
    }
    for mut channel in [text, thinking, plain, strings] {
        mask_parts(&mut channel, keep_scheme);
        if channel.len() > 1 && !secrets.is_empty() {
            let text: String = channel.iter().map(|s| s.as_str()).collect();
            let mut ranges: Vec<_> = secrets
                .iter()
                .filter(|k| !k.is_empty())
                .flat_map(|k| {
                    text.match_indices(k)
                        .map(|(start, key)| start..start + key.len())
                })
                .collect();
            ranges.sort_by_key(|r| r.start);
            let mut merged: Vec<std::ops::Range<usize>> = vec![];
            for r in ranges {
                if let Some(prev) = merged.last_mut()
                    && r.start < prev.end
                {
                    prev.end = prev.end.max(r.end);
                } else {
                    merged.push(r);
                }
            }
            apply_masks(&mut channel, &text, &merged);
        }
    }
}

/// Project a copy, leaving execution arguments and private history untouched.
#[doc(hidden)]
pub fn public(value: Value) -> Value {
    project(value, &[], false)
}
fn project(mut value: Value, secrets: &[&str], keep_scheme: bool) -> Value {
    fn visit(v: &mut Value, secrets: &[&str], keep_scheme: bool) {
        match v {
            Value::Array(items) => {
                project_blocks(items, keep_scheme, secrets);
                for item in items {
                    visit(item, secrets, keep_scheme);
                }
            }
            Value::Object(fields) => {
                fields.retain(|key, _| clean_text(key) == *key);
                for (k, v) in fields {
                    if !safe_field(k, v) {
                        *v = MASK.into();
                    } else {
                        visit(v, secrets, keep_scheme);
                    }
                }
            }
            Value::String(s) => {
                mask_parts(&mut [s], keep_scheme);
                if !secrets.is_empty() {
                    *s = replace_known(std::mem::take(s), secrets, 1);
                }
            }
            _ => {}
        }
    }
    visit(&mut value, secrets, keep_scheme);
    value
}
pub use waing_ai::models::providers::{ImageModel, ImageOptions};

/// Coercion precedes schema validation. Unconvertible inputs remain available for validation.
pub fn coerce(v: &Value, schema: &Value) -> Value {
    let mut value = v.clone();
    for sub in schema["allOf"].as_array().into_iter().flatten() {
        value = coerce(&value, sub)
    }
    let kind = schema["type"].as_str();
    match (&mut value, kind) {
        (Value::Object(map), _) if kind == Some("object") || schema.get("properties").is_some() => {
            for (k, x) in map {
                let sub = schema["properties"]
                    .get(k)
                    .unwrap_or(&schema["additionalProperties"]);
                if sub.is_object() {
                    *x = coerce(x, sub)
                }
            }
        }
        (Value::Array(items), Some("array")) => {
            for (i, x) in items.iter_mut().enumerate() {
                let sub = &schema["items"];
                *x = coerce(x, if sub.is_array() { &sub[i] } else { sub })
            }
        }
        (Value::Null, Some("integer" | "number")) => return 0.into(),
        (Value::Bool(b), Some("integer" | "number")) => return u8::from(*b).into(),
        (Value::String(s), Some("integer" | "number")) => {
            if let Ok(n) = s.trim().parse::<f64>()
                && n.is_finite()
            {
                if n.fract() == 0. && n.abs() < i64::MAX as f64 {
                    return (n as i64).into();
                }
                if kind == Some("number") {
                    return n.into();
                }
            }
        }
        (Value::Null, Some("boolean")) => return false.into(),
        (Value::String(s), Some("boolean")) if s == "true" || s == "false" => {
            return (s == "true").into();
        }
        (Value::Number(n), Some("boolean")) if matches!(n.as_f64(), Some(0. | 1.)) => {
            return (n.as_f64() == Some(1.)).into();
        }
        (Value::Null, Some("string")) => return "".into(),
        (Value::Number(_) | Value::Bool(_), Some("string")) => return value.to_string().into(),
        (_, Some("null")) if v == "" || v == false || v.as_f64() == Some(0.) => return Value::Null,
        _ => {}
    }
    value
}
pub fn first_defined(v: &[Value]) -> Option<&Value> {
    v.iter().find(|x| !x.is_null())
}
pub fn line_count(s: &str) -> usize {
    s.matches('\n').count() + usize::from(!s.is_empty() && !s.ends_with('\n'))
}
pub fn owner(names: &[&str]) -> Result<Option<String>, &'static str> {
    let mut result = None;
    for name in names {
        let mut canonical = String::new();
        for c in name.to_lowercase().chars() {
            if matches!(c, '_' | '-' | '.') {
                if !canonical.ends_with('-') {
                    canonical.push('-')
                }
            } else {
                canonical.push(c)
            }
        }
        if canonical != "waing" {
            return Err("unsupported distribution");
        }
        if result.as_ref().is_some_and(|prior| prior != &canonical) {
            return Err("multiple distributions");
        }
        result = Some(canonical)
    }
    Ok(result)
}

#[test]
fn feedback_survives_durable_projection() {
    use crate::context::feedback;
    for value in [
        feedback(&[1, 2, 3], &[1], 1000, 1200),
        feedback(&[1], &[1], 0, 0),
        feedback(&[1], &[1], u64::MAX, 1),
        feedback(&[1, 2], &[1], 9876543, 20),
    ] {
        assert_eq!(public(value.clone()), value);
    }
}

#[test]
fn checkpoint_preserves_task_specific_prose() {
    let sentence = "These are task-specific instructions for their respective turns.";
    assert_eq!(clean_text(sentence), sentence);
    assert_eq!(clean_text("sk-specific"), MASK);
    assert_eq!(clean_text("task-specific_123"), "ta[REDACTED]");
    assert_eq!(clean_text("abcsk-ABCDEFGH12345xyz"), "abc[REDACTED]");
    assert_eq!(trace_text("task-specific", &["sk-specific"]), "ta[REDACTED]");
    assert_eq!(clean_text("api_key=task-specific"), "api_key=[REDACTED]");
}
