//! Orca connector-contract/webhook-matcher.ts. Array items are selected
//! explicitly, and an array at the final path compares any of its members.
use super::{Result,Value,invalid};

fn path<'a>(value: &'a Value, path: &str) -> Result<Option<&'a Value>> {
    if path.len()>200 || !matches!(path.split(['.','[']).next(),Some("headers"|"body")) {
        return Err(invalid());
    }
    let mut at = Some(value);
    for (n,part) in path.split('.').enumerate() {
        let mut steps = part.split('[');
        let key = steps.next().ok_or_else(invalid)?;
        if matches!(key,""|"constructor"|"prototype"|"__proto__") || key.contains(']')
            || key.chars().any(char::is_whitespace) { return Err(invalid()); }
        let field = if n==1 && path.starts_with("headers.") { key.to_ascii_lowercase() }
            else { key.to_owned() };
        at = at.and_then(|v| v.get(&field));
        for step in steps {
            let index = step.strip_suffix(']').filter(|s| s.len()<=6 && s.bytes().all(|b| b.is_ascii_digit()))
                .and_then(|s| s.parse::<usize>().ok()).ok_or_else(invalid)?;
            at = at.and_then(|v| v.get(index));
        }
    }
    Ok(at)
}

fn list<'a>(v: &'a Value, key: &str, max: usize) -> Result<&'a [Value]> {
    match v.get(key) {
        None => Ok(&[]),
        Some(Value::Array(items)) if items.len()<=max => Ok(items),
        _ => Err(invalid()),
    }
}

pub(super) fn validate(f: &Value) -> Result<()> {
    if f.as_object().is_none_or(|m| m.keys().any(|k|
        !matches!(k.as_str(),"where"|"textContains"|"pick"|"subjectFrom"|"subject")))
        || f.to_string().len()>2560 || (f.get("subject").is_some() && f.get("subjectFrom").is_none())
    { return Err(invalid()); }
    let text = |v:&Value| v.as_str().is_some_and(|s| !s.is_empty() && s.encode_utf16().count()<=200);
    for key in ["subject","textContains"] {
        if f.get(key).is_some_and(|v| !text(v)) { return Err(invalid()); }
    }
    for p in list(f,"pick",12)?.iter().chain(f.get("subjectFrom")) {
        path(&Value::Null,p.as_str().ok_or_else(invalid)?)?;
    }
    for w in list(f,"where",8)? {
        if w.as_object().is_none_or(|m| m.keys().any(|k| !matches!(k.as_str(),"path"|"op"|"values"))) {
            return Err(invalid());
        }
        path(&Value::Null,w["path"].as_str().ok_or_else(invalid)?)?;
        let values = list(w,"values",10)?;
        let ok = match w["op"].as_str() {
            Some("in") => !values.is_empty(),
            Some("="|"!="|"contains") => values.len()==1,
            Some("exists"|"!exists") => values.is_empty(),
            _ => false,
        };
        if !ok || !values.iter().all(text) { return Err(invalid()); }
    }
    Ok(())
}

fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::Bool(b) => Some(b.to_string()),
        Value::String(s) => Some(s.clone()),
        Value::Number(n) => n.as_f64().filter(|v| v.abs()<=9_007_199_254_740_991.0).map(|v| v.to_string()),
        _ => None,
    }
}

pub(super) fn subject(f: &Value, view: &Value) -> Option<String> {
    let value = path(view,f["subjectFrom"].as_str()?).ok()??;
    scalar(value).filter(|s| !s.is_empty() && s.encode_utf16().count()<=256)
}

pub(super) fn picked(f: &Value, view: &Value) -> Result<Value> {
    let paths = list(f,"pick",12)?;
    if paths.is_empty() { return Ok(view["body"].clone()); }
    let mut out = Vec::new();
    for p in paths {
        if let Some(value) = path(view,p.as_str().ok_or_else(invalid)?)? {
            out.push(serde_json::json!({"path":p,"value":value}));
        }
    }
    Ok(Value::Array(out))
}

fn contains(v: &Value, needle: &str) -> bool {
    match v {
        Value::String(s) => s.to_lowercase().contains(needle),
        Value::Array(items) => items.iter().any(|v| contains(v,needle)),
        Value::Object(map) => map.values().any(|v| contains(v,needle)),
        _ => false,
    }
}

pub(super) fn matches(f: &Value, view: &Value) -> bool {
    if let Some(want) = f["subject"].as_str()
        && subject(f,view).is_none_or(|s| s.to_lowercase()!=want.to_lowercase()) { return false; }
    if let Some(needle) = f["textContains"].as_str() {
        let needle = needle.to_lowercase();
        if !contains(&view["body"],&needle)
            && (view["body"].is_string() || !view["body"].to_string().to_lowercase().contains(&needle)) {
            return false;
        }
    }
    let Ok(clauses) = list(f,"where",8) else { return false };
    clauses.iter().all(|w| {
        let Some(p) = w["path"].as_str() else { return false };
        let Ok(at) = path(view,p) else { return false };
        let at = at.filter(|v| !v.is_null());
        let op = w["op"].as_str().unwrap_or("");
        if op=="exists" { return at.is_some(); }
        if op=="!exists" { return at.is_none(); }
        let Ok(values) = list(w,"values",10) else { return false };
        let found = at.is_some_and(|v| {
            let items = v.as_array().map(Vec::as_slice).unwrap_or_else(|| std::slice::from_ref(v));
            items.iter().any(|item| {
                let Some(raw) = scalar(item) else { return false };
                values.iter().filter_map(Value::as_str).any(|want| {
                    if op=="contains" { raw.to_lowercase().contains(&want.to_lowercase()) }
                    else if let Some(n) = item.as_f64() {
                        !want.starts_with('+') && want.parse::<f64>().is_ok_and(|v| v==n)
                    } else { raw==want }
                })
            })
        });
        if op=="!=" { !found } else { found }
    })
}
