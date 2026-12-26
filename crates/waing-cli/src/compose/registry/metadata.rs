//! Python str() for JSON model metadata. Strings are unchanged at the
//! top level. Container entries use repr(), including quotes and escapes.
use serde_json::Value;

pub(super) fn text(value: &Value) -> String {
    match value {
        Value::String(s) => s.clone(),
        _ => repr(value),
    }
}

fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) if n.is_f64() => {
            let s = format!("{:?}", n.as_f64().unwrap());
            if let Some((digits, exponent)) = s.split_once('e') {
                format!("{digits}e{:+03}", exponent.parse::<i32>().unwrap())
            } else {
                s
            }
        }
        Value::Number(n) => n.to_string(),
        Value::String(s) => quoted(s),
        Value::Array(items) => {
            let body = items.iter().map(repr).collect::<Vec<_>>().join(", ");
            format!("[{body}]")
        }
        Value::Object(map) => {
            let body = map
                .iter()
                .map(|(key, v)| format!("{}: {}", quoted(key), repr(v)))
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{body}}}")
        }
    }
}

fn quoted(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in s.chars() {
        match c {
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ if c == quote || c == '\\' => {
                out.push('\\');
                out.push(c);
            }
            // Rust's string debug formatter uses Unicode printability
            // tables. Prefix a space so a printable combining mark is
            // treated as a continuation, not a leading grapheme escape.
            _ if c.is_control()
                || (!c.is_ascii() && format!(" {c}").escape_debug().nth(1) == Some('\\')) =>
            {
                let code = c as u32;
                match code {
                    0..=0xff => out.push_str(&format!("\\x{code:02x}")),
                    0x100..=0xffff => out.push_str(&format!("\\u{code:04x}")),
                    _ => out.push_str(&format!("\\U{code:08x}")),
                }
            }
            _ => out.push(c),
        }
    }
    out.push(quote);
    out
}
