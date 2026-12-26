//! Shared by discovery and lazy invocation. Python uses yaml.safe_load
//! (skills.py:37–60), including the YAML 1.1 plain booleans and merge keys.
//! Keep scalar style until resolution: quoted "yes" is a string.
use std::{
    collections::{HashMap, HashSet},
    rc::Rc,
};
use yaml_rust2::{
    Yaml,
    parser::{Event, Parser, Tag},
    scanner::{Scanner, TScalarStyle, TokenType},
};

#[derive(Default)]
pub struct FrontMatter {
    pub name: Option<String>,
    pub description: String,
    pub hidden: bool,
    pub allowed: Vec<String>,
    pub body: String,
}

type Item = Rc<Node>;
type Fields = indexmap::IndexMap<Rc<str>, Item>;
enum Node {
    Scalar(Yaml),
    Sequence(Vec<Item>),
    Map(Fields),
    Merge,
}

fn tag_name(tag: Option<&Tag>) -> Option<&str> {
    match tag {
        None => Some(""),
        Some(t) if t.handle == "tag:yaml.org,2002:" => Some(&t.suffix),
        Some(t) if t.handle.is_empty() && t.suffix == "!" => Some(""),
        _ => None,
    }
}

// PyYAML resolves plain integers using YAML 1.1 (leading zero means octal).
fn number(value: &str) -> Yaml {
    let unsigned = value.strip_prefix(['+', '-']).unwrap_or(value);
    if !unsigned.starts_with(|c: char| c.is_ascii_digit()) {
        return Yaml::from_str(value);
    }
    if !unsigned.starts_with('0') && unsigned.contains(':') {
        let mut parts = unsigned.split(':');
        let head = parts.next().unwrap().replace('_', "");
        let n = head.parse::<i64>().ok().and_then(|start| {
            parts.try_fold(start, |total, part| {
                if part.len() > 2 || !part.bytes().all(|b| b.is_ascii_digit()) {
                    return None;
                }
                let unit = part.parse::<i64>().ok().filter(|&n| n < 60)?;
                total.checked_mul(60)?.checked_add(unit)
            })
        });
        if let Some(n) = n {
            return Yaml::Integer(if value.starts_with('-') { -n } else { n });
        }
    }
    let digits = unsigned.replace('_', "");
    let (base, raw) = if let Some(bits) = digits.strip_prefix("0b") {
        (2, bits)
    } else if let Some(hex) = digits.strip_prefix("0x") {
        (16, hex)
    } else if digits.starts_with('0') && digits.len() > 1 && !digits.contains('.') {
        (8, digits.as_str())
    } else {
        (10, digits.as_str())
    };
    if let Ok(n) = i64::from_str_radix(raw, base) {
        return Yaml::Integer(if value.starts_with('-') { -n } else { n });
    }
    if base != 10 || !digits.contains('.') {
        return Yaml::String(value.to_owned());
    }
    Yaml::from_str(value)
}

fn scalar(value: String, style: TScalarStyle, tag: &str) -> Option<Node> {
    use Yaml::*;
    let plain = style == TScalarStyle::Plain;
    let parsed = match tag {
        "str" => String(value),
        "" if !plain => String(value),
        "merge" => return Some(Node::Merge),
        "" if value == "<<" => return Some(Node::Merge),
        "null" => Null,
        "" | "bool" | "float" | "int" => {
            let node = match value.as_str() {
                "yes" | "Yes" | "YES" | "on" | "On" | "ON" => Boolean(true),
                "no" | "No" | "NO" | "off" | "Off" | "OFF" => Boolean(false),
                "Null" | "NULL" => Null,
                _ => number(&value),
            };
            match (tag, &node) {
                ("", _)
                | ("bool", Boolean(_))
                | ("int", Integer(_))
                | ("float", Integer(_) | Real(_)) => node,
                _ => return None,
            }
        }
        _ => return None,
    };
    Some(Node::Scalar(parsed))
}

struct Document<'a> {
    parser: Parser<std::str::Chars<'a>>,
    anchors: HashMap<usize, Item>,
    // Bound merge expansion separately from the number of parsed events.
    merges: usize,
}
impl Document<'_> {
    fn next(&mut self) -> Option<Event> {
        Some(self.parser.next_token().ok()?.0)
    }
    fn node(&mut self, event: Event, depth: usize) -> Option<Item> {
        if depth > 96 {
            return None;
        }
        let (id, node) = match event {
            Event::Alias(id) => return self.anchors.get(&id).cloned(),
            Event::Scalar(value, style, id, tag) => {
                (id, scalar(value, style, tag_name(tag.as_ref())?)?)
            }
            Event::SequenceStart(id, tag) if matches!(tag_name(tag.as_ref())?, "" | "seq") => {
                let mut items = Vec::new();
                loop {
                    let event = self.next()?;
                    if event == Event::SequenceEnd {
                        break;
                    }
                    let item = self.node(event, depth + 1)?;
                    if matches!(&*item, Node::Merge) {
                        return None;
                    }
                    items.push(item);
                }
                (id, Node::Sequence(items))
            }
            Event::MappingStart(id, tag) if matches!(tag_name(tag.as_ref())?, "" | "map") => {
                let mut fields = Fields::new();
                let mut defaults = Fields::new();
                loop {
                    let event = self.next()?;
                    if event == Event::MappingEnd {
                        break;
                    }
                    let key = self.node(event, depth + 1)?;
                    let event = self.next()?;
                    let value = self.node(event, depth + 1)?;
                    if matches!(&*value, Node::Merge) {
                        return None;
                    }
                    match &*key {
                        Node::Merge => {
                            let maps = match &*value {
                                Node::Map(_) => std::slice::from_ref(&value),
                                Node::Sequence(seq) => seq.as_slice(),
                                _ => return None,
                            };
                            // In a YAML merge list, earlier mappings win.
                            for item in maps.iter().rev() {
                                let Node::Map(map) = &**item else { return None };
                                self.merges = self.merges.checked_sub(map.len() + 1)?;
                                defaults.extend(map.clone());
                            }
                        }
                        Node::Scalar(Yaml::String(name)) => {
                            fields.insert(Rc::from(name.as_str()), value);
                        }
                        Node::Scalar(_) => {} // No non-string key is a metadata field.
                        _ => return None,
                    }
                }
                defaults.extend(fields);
                (id, Node::Map(defaults))
            }
            _ => return None,
        };
        let node = Rc::new(node);
        if id != 0 {
            self.anchors.insert(id, node.clone());
        }
        Some(node)
    }
    fn fields(&mut self) -> Option<Fields> {
        if self.next()? != Event::StreamStart {
            return None;
        }
        match self.next()? {
            Event::StreamEnd => return Some(Fields::new()),
            Event::DocumentStart => {}
            _ => return None,
        }
        let event = self.next()?;
        let root = self.node(event, 0)?;
        if self.next()? != Event::DocumentEnd || self.next()? != Event::StreamEnd {
            return None;
        }
        match &*root {
            Node::Map(fields) => Some(fields.clone()),
            Node::Scalar(Yaml::Null) => Some(Fields::new()),
            _ => None,
        }
    }
}

// str(metadata.get(field) or "") also accepts collection-valued fields.
// Bound rendering independently: aliases can point at the same sequence.
fn render(node: &Node, out: &mut String, depth: usize) -> Option<()> {
    if depth > 96 || out.len() > 4096 {
        return None;
    }
    match node {
        Node::Scalar(Yaml::String(s)) => {
            let quote = if s.contains('\'') && !s.contains('"') {
                '"'
            } else {
                '\''
            };
            out.push(quote);
            for c in s.chars() {
                match c {
                    '\n' => out.push_str("\\n"),
                    '\r' => out.push_str("\\r"),
                    '\t' => out.push_str("\\t"),
                    _ => {
                        if c == quote || c == '\\' {
                            out.push('\\');
                        }
                        out.push(c);
                    }
                }
            }
            out.push(quote);
        }
        Node::Scalar(Yaml::Null) => out.push_str("None"),
        Node::Scalar(Yaml::Boolean(b)) => out.push_str(if *b { "True" } else { "False" }),
        Node::Scalar(Yaml::Integer(n)) => out.push_str(&n.to_string()),
        Node::Scalar(Yaml::Real(n)) => out.push_str(n),
        Node::Sequence(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render(item, out, depth + 1)?;
            }
            out.push(']');
        }
        Node::Map(map) => {
            out.push('{');
            for (i, (k, item)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                render(&Node::Scalar(Yaml::String(k.to_string())), out, depth + 1)?;
                out.push_str(": ");
                render(item, out, depth + 1)?;
            }
            out.push('}');
        }
        _ => return None,
    }
    Some(())
}

fn text(node: Option<&Item>) -> Option<String> {
    let node = &**node?;
    match node {
        Node::Sequence(seq) if seq.is_empty() => None,
        Node::Map(map) if map.is_empty() => None,
        Node::Sequence(_) | Node::Map(_) => {
            let mut out = String::new();
            // Overlong values fail skill name and description validation.
            if render(node, &mut out, 0).is_none() {
                out = " ".repeat(1025);
            }
            Some(out)
        }
        Node::Scalar(Yaml::String(v)) if !v.is_empty() => Some(v.clone()),
        Node::Scalar(Yaml::Integer(n)) if *n != 0 => Some(n.to_string()),
        Node::Scalar(Yaml::Boolean(true)) => Some("True".into()),
        Node::Scalar(Yaml::Real(n)) if n.parse::<f64>() != Ok(0.0) => Some(n.clone()),
        _ => None,
    }
}
fn allowed(node: Option<&Item>) -> Vec<String> {
    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut add = |word: &str| {
        let word = word.trim();
        if !word.is_empty() && seen.insert(word.to_owned()) {
            result.push(word.to_owned());
        }
    };
    match node.map(AsRef::as_ref) {
        Some(Node::Scalar(Yaml::String(s))) => s
            .split(|c: char| c == ',' || c.is_whitespace())
            .for_each(add),
        Some(Node::Sequence(items)) => {
            for item in items {
                if let Node::Scalar(Yaml::String(word)) = &**item {
                    add(word)
                }
            }
        }
        _ => {}
    }
    result
}

/// None means malformed metadata. A missing closing fence is ordinary text.
pub fn frontmatter(raw: &str) -> Option<FrontMatter> {
    let literal = || {
        Some(FrontMatter {
            body: raw.to_owned(),
            ..Default::default()
        })
    };
    if !raw.starts_with("---") {
        return literal();
    }
    // splitlines() recognizes these boundaries in addition to LF and CRLF.
    let normalized = raw.replace("\r\n", "\n");
    let mut lines = normalized.split([
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ]);
    if lines.next()?.trim() != "---" {
        return literal();
    }
    let mut header = vec![];
    loop {
        let Some(line) = lines.next() else {
            return literal();
        };
        if line.trim() == "---" {
            break;
        }
        header.push(line);
    }
    let yaml = header.join("\n");
    // The parser reassigns duplicate anchor names. safe_load rejects
    // them, so check the names before they become numeric identifiers.
    if yaml.contains('&') {
        let mut seen = HashSet::new();
        for token in Scanner::new(yaml.chars()) {
            if let TokenType::Anchor(name) = token.1
                && !seen.insert(name)
            {
                return None;
            }
        }
    }
    let fields = Document {
        parser: Parser::new_from_str(&yaml),
        anchors: HashMap::new(),
        merges: 65536,
    }
    .fields()?;
    Some(FrontMatter {
        name: text(fields.get("name")),
        description: text(fields.get("description")).unwrap_or_default(),
        hidden: matches!(
            fields.get("disable-model-invocation").map(AsRef::as_ref),
            Some(Node::Scalar(Yaml::Boolean(true)))
        ),
        allowed: allowed(fields.get("allowed-tools")),
        body: lines
            .collect::<Vec<_>>()
            .join("\n")
            .trim_matches('\n')
            .to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(header: &str) -> Option<FrontMatter> {
        frontmatter(&format!("---\n{header}\n---\nBody"))
    }

    #[test]
    fn python_rejects_invalid_tags_anchors_and_nonmapping_documents() {
        for yaml in [
            "x: &a 1\ny: &a 2",
            "x: !unknown body",
            "x: *missing",
            "x: <<",
            "x: [unclosed",
            "[not, metadata]",
            "false",
            "data: one\n...\nother: two",
        ] {
            assert!(parse(yaml).is_none(), "{yaml}");
        }
        for yaml in ["null", "", "# empty", "{}"] {
            assert_eq!(parse(yaml).unwrap().body, "Body");
        }
    }

    #[test]
    fn explicit_yaml_tags_and_merge_lists_preserve_scalar_style_and_precedence() {
        let doc = parse(
            "name: !!str on\ndescription: |-\n  hi\n  there\ndisable-model-invocation: !!bool YES",
        )
        .unwrap();
        assert_eq!(doc.name.as_deref(), Some("on"));
        assert_eq!(doc.description, "hi\nthere");
        assert!(doc.hidden);
        let defaults = "a: &a {description: first}\nb: &b {description: second}\n<<: [*a, *b]";
        assert_eq!(parse(defaults).unwrap().description, "first");
        assert_eq!(
            parse(&format!("description: own\n{defaults}"))
                .unwrap()
                .description,
            "own"
        );
        assert_eq!(
            parse("description: first\ndescription: last")
                .unwrap()
                .description,
            "last"
        );
    }

    #[test]
    fn python_preserves_mapping_order_and_resolves_base_sixty() {
        let meta = parse("name: 1:20\ndescription: {z: first, a: second}").unwrap();
        assert_eq!(meta.description, "{'z': 'first', 'a': 'second'}");
        assert_eq!(meta.name.as_deref(), Some("80"));
        assert_eq!(parse("name: 1:60").unwrap().name.as_deref(), Some("1:60"));
    }

    #[test]
    fn python_string_conversion_includes_yaml_collections_and_integer_forms() {
        let meta = parse("name: 0123\ndescription: 1_024").unwrap();
        assert_eq!(meta.name.as_deref(), Some("83"));
        assert_eq!(meta.description, "1024");
        let meta = parse("description: [red, blue, false, null]").unwrap();
        assert_eq!(meta.description, "['red', 'blue', False, None]");
    }
}
