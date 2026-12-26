//! JSON as Python's `json` module reads and writes it: keys keep their order,
//! integers keep every digit, floats are written as `repr` writes them and
//! everything outside ASCII is escaped.
#[derive(Clone, Debug, PartialEq)]
pub enum Json {
    Null,
    Bool(bool),
    /// The digits, with a leading minus sign if negative.
    Int(String),
    Float(f64),
    Text(String),
    List(Vec<Json>),
    Map(Vec<(String, Json)>),
}

/// A repeated key keeps its first place and takes the last value.
pub fn set(map: &mut Vec<(String, Json)>, key: &str, value: Json) {
    match map.iter_mut().find(|(k, _)| k == key) {
        Some(entry) => entry.1 = value,
        None => map.push((key.into(), value)),
    }
}

pub fn loads(text: &str) -> Option<Json> {
    let mut parser = Parser {
        text,
        at: 0,
        depth: 0,
    };
    parser.space();
    let value = parser.value()?;
    parser.space();
    (parser.at == text.len()).then_some(value)
}

struct Parser<'a> {
    text: &'a str,
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<u8> {
        self.text.as_bytes().get(self.at).copied()
    }
    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }
    fn word(&mut self, word: &str) -> bool {
        let found = self.text[self.at..].starts_with(word);
        if found {
            self.at += word.len();
        }
        found
    }
    fn value(&mut self) -> Option<Json> {
        match self.peek()? {
            b'"' => self.string().map(Json::Text),
            b'{' | b'[' => {
                // Python gives up near its recursion limit of 1000, with
                // an error it does not catch.
                self.depth += 1;
                if self.depth > 900 {
                    return None;
                }
                let value = if self.peek() == Some(b'{') {
                    self.map()
                } else {
                    self.list()
                };
                self.depth -= 1;
                value
            }
            b'n' => self.word("null").then_some(Json::Null),
            b't' => self.word("true").then_some(Json::Bool(true)),
            b'f' => self.word("false").then_some(Json::Bool(false)),
            b'N' => self.word("NaN").then_some(Json::Float(f64::NAN)),
            b'I' => self
                .word("Infinity")
                .then_some(Json::Float(f64::INFINITY)),
            b'-' if self.text[self.at..].starts_with("-Infinity") => {
                self.at += "-Infinity".len();
                Some(Json::Float(f64::NEG_INFINITY))
            }
            _ => self.number(),
        }
    }
    fn digits(&mut self) -> usize {
        let start = self.at;
        while self.peek().is_some_and(|b| b.is_ascii_digit()) {
            self.at += 1;
        }
        self.at - start
    }
    fn number(&mut self) -> Option<Json> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        let first = self.peek()?;
        let whole = self.digits();
        if whole == 0 || (first == b'0' && whole > 1) {
            return None;
        }
        let mut float = false;
        if self.peek() == Some(b'.') {
            let mark = self.at;
            self.at += 1;
            if self.digits() == 0 {
                // Python stops before a dot without digits; the rest is
                // then unexpected text.
                self.at = mark;
            } else {
                float = true;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            let mark = self.at;
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            if self.digits() == 0 {
                self.at = mark;
            } else {
                float = true;
            }
        }
        let raw = &self.text[start..self.at];
        if float {
            return raw.parse().ok().map(Json::Float);
        }
        // Python refuses to read an integer of more than 4300 digits.
        if whole > 4300 {
            return None;
        }
        Some(Json::Int(if raw == "-0" { "0".into() } else { raw.into() }))
    }
    fn hex(&mut self) -> Option<u32> {
        let digits = self.text.get(self.at..self.at + 4)?;
        if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        self.at += 4;
        u32::from_str_radix(digits, 16).ok()
    }
    fn string(&mut self) -> Option<String> {
        self.at += 1;
        let mut out = String::new();
        loop {
            let rest = &self.text[self.at..];
            let c = rest.chars().next()?;
            self.at += c.len_utf8();
            match c {
                '"' => return Some(out),
                '\\' => {
                    let escape = self.peek()?;
                    self.at += 1;
                    out.push(match escape {
                        b'"' => '"',
                        b'\\' => '\\',
                        b'/' => '/',
                        b'b' => '\u{8}',
                        b'f' => '\u{c}',
                        b'n' => '\n',
                        b'r' => '\r',
                        b't' => '\t',
                        b'u' => {
                            let unit = self.hex()?;
                            let code = if (0xd800..0xdc00).contains(&unit)
                                && self.text[self.at..].starts_with("\\u")
                            {
                                let mark = self.at;
                                self.at += 2;
                                match self.hex() {
                                    Some(low) if (0xdc00..0xe000).contains(&low) => {
                                        0x10000 + ((unit - 0xd800) << 10) + (low - 0xdc00)
                                    }
                                    _ => {
                                        self.at = mark;
                                        unit
                                    }
                                }
                            } else {
                                unit
                            };
                            // Deliberate difference: Python keeps half of
                            // a surrogate pair; this text cannot hold one.
                            char::from_u32(code)?
                        }
                        _ => return None,
                    });
                }
                c if (c as u32) < 0x20 => return None,
                c => out.push(c),
            }
        }
    }
    fn list(&mut self) -> Option<Json> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek() == Some(b']') {
            self.at += 1;
            return Some(Json::List(items));
        }
        loop {
            self.space();
            items.push(self.value()?);
            self.space();
            match self.peek()? {
                b',' => self.at += 1,
                b']' => {
                    self.at += 1;
                    return Some(Json::List(items));
                }
                _ => return None,
            }
        }
    }
    fn map(&mut self) -> Option<Json> {
        self.at += 1;
        let mut items = Vec::new();
        self.space();
        if self.peek() == Some(b'}') {
            self.at += 1;
            return Some(Json::Map(items));
        }
        loop {
            self.space();
            if self.peek()? != b'"' {
                return None;
            }
            let key = self.string()?;
            self.space();
            if self.peek()? != b':' {
                return None;
            }
            self.at += 1;
            self.space();
            let value = self.value()?;
            set(&mut items, &key, value);
            self.space();
            match self.peek()? {
                b',' => self.at += 1,
                b'}' => {
                    self.at += 1;
                    return Some(Json::Map(items));
                }
                _ => return None,
            }
        }
    }
}

/// `json.dumps(value, indent=indent)`.
pub fn dumps(value: &Json, indent: Option<usize>) -> String {
    let mut out = String::new();
    let style = match indent {
        Some(width) => Style::Indented(width),
        None => Style::Spaced,
    };
    write(&mut out, value, style, 0);
    out
}

/// `json.dumps(value, separators=(',', ':'))`, for a value whose keys
/// are already in the order wanted.
pub fn compact(value: &Json) -> String {
    let mut out = String::new();
    write(&mut out, value, Style::Compact, 0);
    out
}

/// The reference's `encode` (`coordination_runtime/types.py:50`):
/// `json.dumps(value, sort_keys=True, separators=(',', ':'))`.
/// The reference also passes `allow_nan=False`: check [`Json::finite`] first.
pub fn encode(value: &Json) -> String {
    fn sorted(value: &Json) -> Json {
        match value {
            Json::List(items) => Json::List(items.iter().map(sorted).collect()),
            Json::Map(items) => {
                let mut items: Vec<_> = items
                    .iter()
                    .map(|(key, item)| (key.clone(), sorted(item)))
                    .collect();
                // Python orders keys by code point, as Rust orders strings.
                items.sort_by(|a, b| a.0.cmp(&b.0));
                Json::Map(items)
            }
            other => other.clone(),
        }
    }
    compact(&sorted(value))
}

impl Json {
    /// No NaN or infinity anywhere inside.
    pub fn finite(&self) -> bool {
        match self {
            Json::Float(number) => number.is_finite(),
            Json::List(items) => items.iter().all(Json::finite),
            Json::Map(items) => items.iter().all(|(_, item)| item.finite()),
            _ => true,
        }
    }
    pub fn text(value: &str) -> Self {
        Self::Text(value.into())
    }
    pub fn int(value: i64) -> Self {
        Self::Int(value.to_string())
    }
    pub fn map<const N: usize>(items: [(&str, Json); N]) -> Self {
        Self::Map(items.into_iter().map(|(k, v)| (k.to_owned(), v)).collect())
    }
    /// The value of a key in a map.
    pub fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Map(items) => items.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            _ => None,
        }
    }
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text),
            _ => None,
        }
    }
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(digits) => digits.parse().ok(),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Style {
    Compact,
    Spaced,
    Indented(usize),
}

fn write(out: &mut String, value: &Json, style: Style, level: usize) {
    let open = |out: &mut String, level: usize| {
        if let Style::Indented(width) = style {
            out.push('\n');
            out.extend(std::iter::repeat_n(' ', width * level));
        }
    };
    let between = |out: &mut String, level: usize| {
        out.push(',');
        match style {
            Style::Compact => (),
            Style::Spaced => out.push(' '),
            Style::Indented(_) => open(out, level),
        }
    };
    match value {
        Json::Null => out.push_str("null"),
        Json::Bool(true) => out.push_str("true"),
        Json::Bool(false) => out.push_str("false"),
        Json::Int(digits) => out.push_str(digits),
        Json::Float(x) => out.push_str(&float(*x)),
        Json::Text(text) => string(out, text),
        Json::List(items) if items.is_empty() => out.push_str("[]"),
        Json::Map(items) if items.is_empty() => out.push_str("{}"),
        Json::List(items) => {
            out.push('[');
            open(out, level + 1);
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    between(out, level + 1);
                }
                write(out, item, style, level + 1);
            }
            open(out, level);
            out.push(']');
        }
        Json::Map(items) => {
            out.push('{');
            open(out, level + 1);
            for (index, (key, item)) in items.iter().enumerate() {
                if index > 0 {
                    between(out, level + 1);
                }
                string(out, key);
                out.push_str(if matches!(style, Style::Compact) {
                    ":"
                } else {
                    ": "
                });
                write(out, item, style, level + 1);
            }
            open(out, level);
            out.push('}');
        }
    }
}

fn string(out: &mut String, text: &str) {
    out.push('"');
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(c),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    out.push_str(&format!("\\u{unit:04x}"));
                }
            }
        }
    }
    out.push('"');
}

/// Python's `repr` of a float: the shortest digits that read back the
/// same, in exponent form from 1e16 up and below 1e-4.
pub fn float(x: f64) -> String {
    if x.is_nan() {
        return "NaN".into();
    }
    if x.is_infinite() {
        return if x > 0.0 { "Infinity" } else { "-Infinity" }.into();
    }
    let shortest = format!("{x:e}");
    let (mantissa, exponent) = shortest.split_once('e').unwrap_or((&shortest, "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    let (sign, mantissa) = match mantissa.strip_prefix('-') {
        Some(rest) => ("-", rest),
        None => ("", mantissa),
    };
    let digits: String = mantissa.chars().filter(|c| *c != '.').collect();
    if !(-4..16).contains(&exponent) {
        let mut out = format!("{sign}{}", &digits[..1]);
        if digits.len() > 1 {
            out.push('.');
            out.push_str(&digits[1..]);
        }
        let mark = if exponent < 0 { '-' } else { '+' };
        return format!("{out}e{mark}{:02}", exponent.abs());
    }
    if exponent < 0 {
        let zeros = "0".repeat((-exponent - 1) as usize);
        return format!("{sign}0.{zeros}{digits}");
    }
    let whole = exponent as usize + 1;
    if digits.len() <= whole {
        let zeros = "0".repeat(whole - digits.len());
        return format!("{sign}{digits}{zeros}.0");
    }
    format!("{sign}{}.{}", &digits[..whole], &digits[whole..])
}

/// URL-safe base64 with padding, as `base64.urlsafe_b64encode`.
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::new();
    for chunk in bytes.chunks(3) {
        let group = chunk
            .iter()
            .fold(0u32, |sum, byte| (sum << 8) | u32::from(*byte))
            << (8 * (3 - chunk.len()));
        for index in 0..4 {
            if index <= chunk.len() {
                let six = (group >> (18 - 6 * index)) & 63;
                out.push(ALPHABET[six as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn floats_are_written_as_python_writes_them() {
        for (value, expected) in [
            (0.0, "0.0"),
            (-0.0, "-0.0"),
            (1.0, "1.0"),
            (0.1, "0.1"),
            (12.5, "12.5"),
            (1765432100.25, "1765432100.25"),
            (1e15, "1000000000000000.0"),
            (9999999999999998.0, "9999999999999998.0"),
            (1e16, "1e+16"),
            (1.5e22, "1.5e+22"),
            (0.0001, "0.0001"),
            (0.00001, "1e-05"),
            (1.5e-7, "1.5e-07"),
            (-2.5e-310, "-2.5e-310"),
            (1.7976931348623157e308, "1.7976931348623157e+308"),
            (f64::INFINITY, "Infinity"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(float(value), expected);
        }
        assert_eq!(float(f64::NAN), "NaN");
    }

    #[test]
    fn json_text_is_read_as_python_reads_it() {
        let read = |text| loads(text).map(|v| compact(&v));
        for (text, expected) in [
            (" {\"b\": 1, \"a\": [1.0, -0, 1E2, true, null]} ", Some("{\"b\":1,\"a\":[1.0,0,100.0,true,null]}")),
            ("{\"a\":1,\"b\":2,\"a\":3}", Some("{\"a\":3,\"b\":2}")),
            ("\"\\ud83d\\ude00 \\u00e9 /\"", Some("\"\\ud83d\\ude00 \\u00e9 /\"")),
            ("123456789012345678901234567890", Some("123456789012345678901234567890")),
            ("[NaN, Infinity, -Infinity]", Some("[NaN,Infinity,-Infinity]")),
            ("01", None),
            ("1.", None),
            ("[1,]", None),
            ("{\"a\":1,}", None),
            ("\"a\nb\"", None),
            ("'a'", None),
            ("1 2", None),
            ("", None),
            ("nul", None),
        ] {
            assert_eq!(read(text).as_deref(), expected, "{text}");
        }
    }

    /// Round 1 review findings 1 and 2.
    #[test]
    fn text_outside_printable_ascii_is_escaped_and_deep_values_are_read() {
        let written = dumps(&Json::Text("a\u{7f}b \u{80} ~".into()), None);
        assert_eq!(written, "\"a\\u007fb \\u0080 ~\"");
        let deep = format!("{}1{}", "[".repeat(600), "]".repeat(600));
        assert_eq!(loads(&deep).map(|v| compact(&v)), Some(deep));
    }

    #[test]
    fn base64_pads_as_python_pads() {
        for (bytes, expected) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"\xfb\xff\xfe", "-__-"),
        ] {
            assert_eq!(base64(bytes), expected);
        }
    }
}
