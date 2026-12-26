//! Display only. The terminal call still goes through the strict tool decoder.
//! Mirrors waing/ai/providers/streaming_json.py, including its character cap.
use serde_json::{Value, json};

const LIMIT: usize = 8192;

pub(super) fn preview(raw: &str, previous: &Value) -> Option<Value> {
    let source = if let Some((end, _)) = raw.char_indices().nth(LIMIT) {
        if previous.as_object().is_some_and(|m| !m.is_empty()) {
            return None;
        }
        &raw[..end]
    } else {
        raw
    };
    Some(parse(source))
}

pub(super) fn parse(source: &str) -> Value {
    let parsed = serde_json::from_str(source)
        .ok()
        .or_else(|| repair(source).and_then(|s| serde_json::from_str(&s).ok()))
        .or_else(|| Prefix(source.trim()).value(0));
    parsed.filter(Value::is_object).unwrap_or_else(|| json!({}))
}

// The reference retries complete JSON containing unescaped controls or
// unrecognised backslash sequences before reading the unfinished prefix.
fn repair(raw: &str) -> Option<String> {
    if !raw.bytes().any(|b| b == b'\\' || b < 32) {
        return None;
    }
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                out.push(c);
            }
            '\\' if quoted => {
                out.push(c);
                match chars.peek() {
                    Some('"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't' | 'u') => {
                        out.push(chars.next()?)
                    }
                    _ => out.push(c),
                }
            }
            c if quoted && c < ' ' => {
                use std::fmt::Write;
                write!(out, "\\u{:04x}", c as u32).ok()?;
            }
            _ => out.push(c),
        }
    }
    (out != raw).then_some(out)
}

struct Prefix<'a>(&'a str);

impl Prefix<'_> {
    fn blank(&mut self) {
        self.0 = self.0.trim_start_matches([' ', '\n', '\r', '\t']);
    }
    fn eat(&mut self, ch: char) -> bool {
        if let Some(rest) = self.0.strip_prefix(ch) {
            self.0 = rest;
            true
        } else {
            false
        }
    }
    fn string(&mut self) -> Option<String> {
        let raw = self.0;
        let mut escape = false;
        for (i, c) in raw.char_indices().skip(1) {
            if !escape && c == '"' {
                self.0 = &raw[i + 1..];
                return serde_json::from_str(&raw[..=i]).ok();
            }
            escape = c == '\\' && !escape;
        }
        self.0 = "";
        let close = |s: &str| serde_json::from_str::<String>(&format!("{s}\"")).ok();
        close(&raw[..raw.len() - usize::from(escape)]).or_else(|| close(&raw[..raw.rfind('\\')?]))
    }
    fn value(&mut self, depth: usize) -> Option<Value> {
        // Bound recursion on untrusted input just like the final JSON decoder.
        if depth >= 128 {
            return None;
        }
        self.blank();
        match self.0.as_bytes().first()? {
            b'"' => self.string().map(Value::String),
            b'{' => {
                self.eat('{');
                let mut obj = serde_json::Map::new();
                loop {
                    self.blank();
                    if self.eat('}') || !self.0.starts_with('"') {
                        break;
                    }
                    let Some(key) = self.string() else { break };
                    self.blank();
                    if !self.eat(':') {
                        break;
                    }
                    let Some(value) = self.value(depth + 1) else {
                        break;
                    };
                    obj.insert(key, value);
                    self.blank();
                    self.eat(',');
                }
                Some(Value::Object(obj))
            }
            b'[' => {
                self.eat('[');
                let mut items = vec![];
                loop {
                    self.blank();
                    if self.eat(']') {
                        break;
                    }
                    let Some(value) = self.value(depth + 1) else {
                        break;
                    };
                    items.push(value);
                    self.blank();
                    self.eat(',');
                }
                Some(Value::Array(items))
            }
            _ => {
                for (word, v) in [
                    ("true", Value::Bool(true)),
                    ("false", Value::Bool(false)),
                    ("null", Value::Null),
                ] {
                    if self.0.starts_with(word) || word.starts_with(self.0) {
                        self.0 = self.0.strip_prefix(word).unwrap_or("");
                        return Some(v);
                    }
                }
                let end = self.0.find([',', ']', '}']).unwrap_or(self.0.len());
                let (token, rest) = self.0.split_at(end);
                self.0 = rest;
                serde_json::from_str(token)
                    .ok()
                    .or_else(|| serde_json::from_str(token.rsplit_once('e')?.0).ok())
            }
        }
    }
}
