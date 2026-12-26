//! Tool arguments against the tool's JSON schema, as `waing/ai/validation.py`:
//! coerce a copy by the schema, validate it, and answer with the copy or with
//! the text the model is shown.
//!
//! The reference validates with the `jsonschema` package (Draft 2020-12). This
//! file ports the keywords below with that package's messages, because the
//! first message, by path and then by text, is what the model reads.
//! Not enforced: `unevaluatedItems`,
//! `unevaluatedProperties`, `$dynamicRef` and a `$ref` outside the schema.
//! `format` is not enforced by the reference either.
use serde_json::{Map, Number, Value, json};

mod patterns;
mod python_printability;
use patterns::{DeclarationError, Patterns};

/// A frozen ordinary-role result contract. Keep the original schema for
/// prompts and provider copies, and compile once before starting the child.
#[derive(Clone, Debug)]
pub struct ResultSchema {
    schema: Value,
    validator: std::sync::Arc<jsonschema::Validator>,
}

impl PartialEq for ResultSchema {
    fn eq(&self, other: &Self) -> bool {
        self.schema == other.schema
    }
}
impl Eq for ResultSchema {}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ResultError {
    UnsupportedSchema,
    InvalidResult,
}

impl ResultSchema {
    pub fn new(schema: &Value) -> Result<Self, ResultError> {
        // agent_roles.py:233-255 counts containers, including literal data,
        // and the spaces json.dumps inserts after commas and colons.
        fn bounded(value: &Value, depth: usize, spaces: &mut usize) -> bool {
            match value {
                Value::Object(fields) if depth < 32 => {
                    *spaces += fields.len() + fields.len().saturating_sub(1);
                    fields.values().all(|v| bounded(v, depth + 1, spaces))
                }
                Value::Array(values) if depth < 32 => {
                    *spaces += values.len().saturating_sub(1);
                    values.iter().all(|v| bounded(v, depth + 1, spaces))
                }
                Value::Array(_) | Value::Object(_) => false,
                _ => true,
            }
        }
        // Match context.rs's Python exponent spelling for numeric tokens.
        // Unlike prompt estimates this limit counts unescaped UTF-8 bytes.
        struct SchemaJson;
        impl serde_json::ser::Formatter for SchemaJson {
            fn write_f64<W: std::io::Write + ?Sized>(
                &mut self,
                writer: &mut W,
                value: f64,
            ) -> std::io::Result<()> {
                writer.write_all(float_repr(value).as_bytes())
            }
        }
        let mut spaces = 0;
        let mut bytes = Vec::new();
        let mut serializer = serde_json::Serializer::with_formatter(&mut bytes, SchemaJson);
        if !schema.is_object()
            || !bounded(schema, 0, &mut spaces)
            || serde::Serialize::serialize(schema, &mut serializer).is_err()
            || bytes.len() + spaces > 65536
            || schema
                .get("$schema")
                .is_some_and(|s| s != "https://json-schema.org/draft/2020-12/schema")
        {
            return Err(ResultError::UnsupportedSchema);
        }

        // Local definitions are available, but retrieval must stay disabled
        // even if another crate eventually enables a resolver feature.
        let validator = jsonschema::draft202012::options()
            .offline()
            .should_validate_formats(false)
            .with_pattern_options(
                jsonschema::PatternOptions::fancy_regex()
                    .backtrack_limit(1_000_000)
                    .size_limit(10 * 1024 * 1024)
                    .dfa_size_limit(2 * 1024 * 1024),
            )
            .build(schema)
            .map_err(|_| ResultError::UnsupportedSchema)?;
        Ok(Self {
            schema: schema.clone(),
            validator: validator.into(),
        })
    }

    pub fn schema(&self) -> &Value {
        &self.schema
    }

    pub fn validate(&self, output: &Value) -> Result<(), ResultError> {
        // A boolean check avoids collecting diagnostics for every absent key.
        self.validator
            .is_valid(output)
            .then_some(())
            .ok_or(ResultError::InvalidResult)
    }
}

/// The arguments coerced to the schema, or the text the model is shown.
pub fn arguments(tool: &str, schema: &Value, arguments: &Value) -> Result<Value, String> {
    let failed = |error: String| {
        format!(
            "Validation failed for tool \"{tool}\":\n  - {error}\n\nReceived arguments:\n{}",
            dump(arguments, 0)
        )
    };
    let mut coerced = match arguments {
        Value::Null => json!({}),
        Value::Object(_) => arguments.clone(),
        _ => return Err(failed(format!("{tool}: expected object"))),
    };
    // An omitted tool parameters field reaches this boundary as JSON null.
    let empty_schema = Value::Object(Map::new());
    let schema = if schema.is_null() {
        &empty_schema
    } else {
        schema
    };
    let patterns = Patterns::default();
    if let Some(error) = patterns.declaration_error(schema) {
        return Err(match error {
            DeclarationError::InvalidSchema(reason) => {
                format!("invalid schema for tool {tool}: {reason}")
            }
            // Python's metaschema regex format check lets this ValueError escape.
            DeclarationError::IncompatibleGlobalEncodings(reason) => reason,
        });
    }
    let checker = Checker {
        root: schema,
        patterns: &patterns,
    };
    checker.coerce(&mut coerced, schema);
    let mut issues = vec![];
    checker.check(&coerced, schema, &mut vec![], &mut issues, 0);
    if let Some(error) = patterns.match_error() {
        return Err(error);
    }
    // Stable, so equal keys keep the order the schema was walked in.
    issues.sort_by_cached_key(|issue| {
        let path: Vec<String> = issue.path.iter().map(Part::plain).collect();
        (path, issue.message.clone())
    });
    match issues.first() {
        Some(first) => Err(failed(describe(first, tool))),
        None => Ok(coerced),
    }
}

#[derive(Clone)]
enum Part {
    Key(String),
    Index(usize),
}
impl Part {
    fn plain(&self) -> String {
        match self {
            Self::Key(key) => key.clone(),
            Self::Index(index) => index.to_string(),
        }
    }
}
/// One failed keyword, as a `jsonschema` ValidationError.
struct Issue {
    path: Vec<Part>,
    message: String,
    keyword: &'static str,
    /// The keyword's value in the schema.
    value: Value,
    instance: Value,
    /// For anyOf and oneOf: each branch's failures, with the branch index.
    context: Vec<(usize, Issue)>,
}

/// `_format_schema_error`.
fn describe(issue: &Issue, tool: &str) -> String {
    if matches!(issue.keyword, "oneOf" | "anyOf")
        && let (Some(instance), Some(branches)) =
            (issue.instance.as_object(), issue.value.as_array())
    {
        // The branch whose constant the arguments name is the one meant.
        let named: Vec<usize> = branches
            .iter()
            .enumerate()
            .filter(|(_, branch)| {
                branch["properties"].as_object().is_some_and(|rules| {
                    rules.iter().any(|(key, rule)| {
                        rule.get("const")
                            .zip(instance.get(key))
                            .is_some_and(|(constant, given)| python_equal(given, constant))
                    })
                })
            })
            .map(|(index, _)| index)
            .collect();
        if let [only] = named[..]
            && let Some((_, nested)) = issue.context.iter().find(|(index, _)| *index == only)
        {
            return describe(nested, tool);
        }
    }
    let mut path = tool.to_owned();
    for part in &issue.path {
        match part {
            Part::Key(key) => path.push_str(&format!(".{key}")),
            Part::Index(index) => path.push_str(&format!("[{index}]")),
        }
    }
    match issue.keyword {
        "required" => {
            let missing = issue
                .value
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .find(|key| issue.instance.get(key).is_none())
                .unwrap_or("?");
            format!("{path}: missing required property '{missing}'")
        }
        "type" => {
            let expected = match &issue.value {
                Value::Array(names) => names
                    .iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(" or "),
                other => other.as_str().unwrap_or_default().to_owned(),
            };
            format!("{path}: expected {expected}{}", quoted_container(issue))
        }
        "minItems" => format!("{path}: expected array length >= {}", repr(&issue.value)),
        "maxItems" => format!("{path}: expected array length <= {}", repr(&issue.value)),
        _ => format!("{path}: {}", issue.message),
    }
}
/// `_stringified_container_hint`: the right structure, wrapped in quotes.
fn quoted_container(issue: &Issue) -> &'static str {
    let wanted = |name: &str| match &issue.value {
        Value::Array(names) => names.iter().any(|n| n == name),
        other => other == name,
    };
    let Some(text) = issue.instance.as_str().map(str::trim) else {
        return "";
    };
    if !text.starts_with(['{', '[']) {
        return "";
    }
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(_)) if wanted("object") => {}
        Ok(Value::Array(_)) if wanted("array") => {}
        _ => return "",
    }
    " but received it as a JSON string; pass the value itself, not a quoted string"
}

fn refused(instance: &Value, path: &[Part]) -> Issue {
    Issue {
        path: path.to_vec(),
        message: format!("False schema does not allow {}", repr(instance)),
        keyword: "",
        value: Value::Null,
        instance: instance.clone(),
        context: vec![],
    }
}
struct Checker<'a> {
    root: &'a Value,
    patterns: &'a Patterns,
}
/// A `$ref` chain that never reaches a value stops here.
const DEPTH: usize = 128;

impl Checker<'_> {
    fn valid(&self, instance: &Value, schema: &Value, depth: usize) -> bool {
        let mut issues = vec![];
        self.check(instance, schema, &mut vec![], &mut issues, depth);
        issues.is_empty()
    }
    fn resolve(&self, reference: &str) -> Option<&Value> {
        match reference {
            "#" => Some(self.root),
            pointer => self.root.pointer(pointer.strip_prefix('#')?),
        }
    }
    /// `check` one step down, at `part`. A false schema there is reported at
    /// the path of the container: the reference's `descend` yields that error
    /// before it adds the step.
    fn step(
        &self,
        instance: &Value,
        schema: &Value,
        part: Part,
        path: &mut Vec<Part>,
        out: &mut Vec<Issue>,
        depth: usize,
    ) {
        if schema == &Value::Bool(false) {
            return out.push(refused(instance, path));
        }
        path.push(part);
        self.check(instance, schema, path, out, depth);
        path.pop();
    }
    /// Every failure of `instance` against `schema`, in the schema's own order.
    fn check(
        &self,
        instance: &Value,
        schema: &Value,
        path: &mut Vec<Part>,
        out: &mut Vec<Issue>,
        depth: usize,
    ) {
        let rules = match schema {
            Value::Object(rules) => rules,
            Value::Bool(false) => return out.push(refused(instance, path)),
            _ => return,
        };
        if depth > DEPTH {
            return;
        }
        let depth = depth + 1;
        for (keyword, value) in rules {
            macro_rules! fail {
                ($keyword:expr, $message:expr $(,)?) => {{
                    out.push(Issue {
                        path: path.clone(),
                        message: $message,
                        keyword: $keyword,
                        value: value.clone(),
                        instance: instance.clone(),
                        context: vec![],
                    });
                }};
            }
            let limit = number(instance).zip(as_f64(value));
            let length = |count: usize| as_f64(value).map(|limit| (count as f64, limit));
            match (keyword.as_str(), instance) {
                ("type", _) => {
                    let names: Vec<&str> = match value {
                        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
                        other => other.as_str().into_iter().collect(),
                    };
                    if !names.iter().any(|name| is_type(instance, name)) {
                        let reprs: Vec<String> =
                            names.iter().map(|name| string_repr(name)).collect();
                        fail!(
                            "type",
                            format!("{} is not of type {}", repr(instance), reprs.join(", ")),
                        );
                    }
                }
                ("enum", _) => {
                    if let Some(allowed) = value.as_array()
                        && !allowed.iter().any(|each| equal(each, instance))
                    {
                        fail!(
                            "enum",
                            format!("{} is not one of {}", repr(instance), repr(value)),
                        );
                    }
                }
                ("const", _) => {
                    if !equal(instance, value) {
                        fail!("const", format!("{} was expected", repr(value)));
                    }
                }
                ("minimum", _) => {
                    if limit.is_some_and(|(n, limit)| n < limit) {
                        fail!(
                            "minimum",
                            format!(
                                "{} is less than the minimum of {}",
                                repr(instance),
                                repr(value)
                            ),
                        );
                    }
                }
                ("maximum", _) => {
                    if limit.is_some_and(|(n, limit)| n > limit) {
                        fail!(
                            "maximum",
                            format!(
                                "{} is greater than the maximum of {}",
                                repr(instance),
                                repr(value)
                            ),
                        );
                    }
                }
                ("exclusiveMinimum", _) => {
                    if limit.is_some_and(|(n, limit)| n <= limit) {
                        fail!(
                            "exclusiveMinimum",
                            format!(
                                "{} is less than or equal to the minimum of {}",
                                repr(instance),
                                repr(value)
                            ),
                        );
                    }
                }
                ("exclusiveMaximum", _) => {
                    if limit.is_some_and(|(n, limit)| n >= limit) {
                        fail!(
                            "exclusiveMaximum",
                            format!(
                                "{} is greater than or equal to the maximum of {}",
                                repr(instance),
                                repr(value)
                            ),
                        );
                    }
                }
                ("multipleOf", _) => {
                    // A whole quotient, or a zero remainder for a whole divisor.
                    let failed = limit.is_some_and(|(n, by)| {
                        if by == 0.0 {
                            false
                        } else if value.is_f64() {
                            (n / by).fract() != 0.0
                        } else {
                            n % by != 0.0
                        }
                    });
                    if failed {
                        fail!(
                            "multipleOf",
                            format!("{} is not a multiple of {}", repr(instance), repr(value)),
                        );
                    }
                }
                ("minLength", Value::String(text)) => {
                    if length(text.chars().count()).is_some_and(|(n, limit)| n < limit) {
                        let what = if as_f64(value) == Some(1.0) {
                            "should be non-empty"
                        } else {
                            "is too short"
                        };
                        fail!("minLength", format!("{} {what}", repr(instance)));
                    }
                }
                ("maxLength", Value::String(text)) => {
                    if length(text.chars().count()).is_some_and(|(n, limit)| n > limit) {
                        let what = if as_f64(value) == Some(0.0) {
                            "is expected to be empty"
                        } else {
                            "is too long"
                        };
                        fail!("maxLength", format!("{} {what}", repr(instance)));
                    }
                }
                ("pattern", Value::String(_)) => {
                    if let Some(pattern) = value.as_str()
                        && !self.patterns.search(pattern, instance)
                    {
                        fail!(
                            "pattern",
                            format!("{} does not match {}", repr(instance), string_repr(pattern)),
                        );
                    }
                }
                ("minItems", Value::Array(items)) => {
                    if length(items.len()).is_some_and(|(n, limit)| n < limit) {
                        let what = if as_f64(value) == Some(1.0) {
                            "should be non-empty"
                        } else {
                            "is too short"
                        };
                        fail!("minItems", format!("{} {what}", repr(instance)));
                    }
                }
                ("maxItems", Value::Array(items)) => {
                    if length(items.len()).is_some_and(|(n, limit)| n > limit) {
                        let what = if as_f64(value) == Some(0.0) {
                            "is expected to be empty"
                        } else {
                            "is too long"
                        };
                        fail!("maxItems", format!("{} {what}", repr(instance)));
                    }
                }
                ("uniqueItems", Value::Array(items)) => {
                    let repeated = items
                        .iter()
                        .enumerate()
                        .any(|(i, a)| items[..i].iter().any(|b| equal(a, b)));
                    if truthy(value) && repeated {
                        fail!(
                            "uniqueItems",
                            format!("{} has non-unique elements", repr(instance)),
                        );
                    }
                }
                ("minProperties", Value::Object(fields)) => {
                    if length(fields.len()).is_some_and(|(n, limit)| n < limit) {
                        let what = if as_f64(value) == Some(1.0) {
                            "should be non-empty"
                        } else {
                            "does not have enough properties"
                        };
                        fail!("minProperties", format!("{} {what}", repr(instance)));
                    }
                }
                ("maxProperties", Value::Object(fields)) => {
                    if length(fields.len()).is_some_and(|(n, limit)| n > limit) {
                        let what = if as_f64(value) == Some(0.0) {
                            "is expected to be empty"
                        } else {
                            "has too many properties"
                        };
                        fail!("maxProperties", format!("{} {what}", repr(instance)));
                    }
                }
                ("required", Value::Object(fields)) => {
                    for property in value.as_array().into_iter().flatten() {
                        if property
                            .as_str()
                            .is_some_and(|key| !fields.contains_key(key))
                        {
                            fail!(
                                "required",
                                format!("{} is a required property", repr(property)),
                            );
                        }
                    }
                }
                ("dependentRequired", Value::Object(fields)) => {
                    for (property, needs) in value.as_object().into_iter().flatten() {
                        if !fields.contains_key(property) {
                            continue;
                        }
                        for each in needs.as_array().into_iter().flatten() {
                            if each.as_str().is_some_and(|key| !fields.contains_key(key)) {
                                fail!(
                                    "dependentRequired",
                                    format!(
                                        "{} is a dependency of {}",
                                        repr(each),
                                        string_repr(property)
                                    ),
                                );
                            }
                        }
                    }
                }
                ("additionalProperties", Value::Object(fields)) => {
                    let known = rules.get("properties").and_then(Value::as_object);
                    let patterns = rules.get("patternProperties").and_then(Value::as_object);
                    // The reference searches the raw alternation for extra
                    // keys, independently of each pattern's own subschema.
                    let joined = patterns
                        .map(|patterns| {
                            patterns.keys().map(String::as_str).collect::<Vec<_>>().join("|")
                        })
                        .unwrap_or_default();
                    let mut extras: Vec<&String> = fields
                        .keys()
                        .filter(|key| known.is_none_or(|known| !known.contains_key(*key)))
                        .filter(|key| {
                            joined.is_empty() || !self.patterns.search(&joined, &json!(key))
                        })
                        .collect();
                    extras.sort();
                    if value.is_object() {
                        for extra in extras {
                            self.step(&fields[extra], value, Part::Key(extra.clone()), path, out, depth);
                        }
                    } else if !truthy(value) && !extras.is_empty() {
                        let names: Vec<String> =
                            extras.iter().map(|extra| string_repr(extra)).collect();
                        let message = if let Some(patterns) = patterns {
                            let mut sorted: Vec<_> = patterns.keys().collect();
                            sorted.sort();
                            let sorted: Vec<_> = sorted
                                .into_iter()
                                .map(|pattern| string_repr(pattern))
                                .collect();
                            let verb = if names.len() == 1 { "does" } else { "do" };
                            format!(
                                "{} {verb} not match any of the regexes: {}",
                                names.join(", "),
                                sorted.join(", ")
                            )
                        } else {
                            let verb = if names.len() == 1 { "was" } else { "were" };
                            format!(
                                "Additional properties are not allowed ({} {verb} unexpected)",
                                names.join(", ")
                            )
                        };
                        fail!("additionalProperties", message);
                    }
                }
                ("patternProperties", Value::Object(fields)) => {
                    for (pattern, subschema) in value.as_object().into_iter().flatten() {
                        for (name, field) in fields {
                            if self.patterns.search(pattern, &json!(name)) {
                                self.step(
                                    field, subschema, Part::Key(name.clone()), path, out, depth,
                                );
                            }
                        }
                    }
                }
                ("properties", Value::Object(fields)) => {
                    for (property, subschema) in value.as_object().into_iter().flatten() {
                        if let Some(field) = fields.get(property) {
                            self.step(field, subschema, Part::Key(property.clone()), path, out, depth);
                        }
                    }
                }
                ("propertyNames", Value::Object(fields)) => {
                    for property in fields.keys() {
                        self.check(&json!(property), value, path, out, depth);
                    }
                }
                ("dependentSchemas", Value::Object(fields)) => {
                    for (property, dependency) in value.as_object().into_iter().flatten() {
                        if fields.contains_key(property) {
                            self.check(instance, dependency, path, out, depth);
                        }
                    }
                }
                ("prefixItems", Value::Array(items)) => {
                    for (index, (item, subschema)) in items
                        .iter()
                        .zip(value.as_array().into_iter().flatten())
                        .enumerate()
                    {
                        self.step(item, subschema, Part::Index(index), path, out, depth);
                    }
                }
                ("items", Value::Array(items)) => {
                    let prefix = rules
                        .get("prefixItems")
                        .and_then(Value::as_array)
                        .map_or(0, Vec::len);
                    if items.len() <= prefix {
                        continue;
                    }
                    let extra = items.len() - prefix;
                    if value == &Value::Bool(false) {
                        let rest = if extra == 1 {
                            repr(&items[prefix])
                        } else {
                            repr(&Value::Array(items[prefix..].to_vec()))
                        };
                        let word = if prefix == 1 { "item" } else { "items" };
                        fail!(
                            "items",
                            format!(
                                "Expected at most {prefix} {word} but found {extra} extra: {rest}"
                            ),
                        );
                    } else {
                        for (index, item) in items.iter().enumerate().skip(prefix) {
                            self.step(item, value, Part::Index(index), path, out, depth);
                        }
                    }
                }
                ("contains", Value::Array(items)) => {
                    let bound = |key: &str, default: usize| {
                        rules.get(key).and_then(as_f64).unwrap_or(default as f64)
                    };
                    let (least, most) =
                        (bound("minContains", 1), bound("maxContains", items.len()));
                    let mut matches = 0;
                    let mut crowded = false;
                    for each in items {
                        if self.valid(each, value, depth) {
                            matches += 1;
                            if matches as f64 > most {
                                crowded = true;
                                break;
                            }
                        }
                    }
                    let count = |n: f64| repr(&number_value(n));
                    if crowded {
                        fail!(
                            "maxContains",
                            format!(
                                "Too many items match the given schema (expected at most {})",
                                count(most)
                            ),
                        );
                    } else if (matches as f64) < least {
                        if matches == 0 {
                            fail!(
                                "contains",
                                format!(
                                    "{} does not contain items matching the given schema",
                                    repr(instance)
                                ),
                            );
                        } else {
                            fail!(
                                "minContains",
                                format!(
                                    "Too few items match the given schema (expected at least {} but only {matches} matched)",
                                    count(least)
                                ),
                            );
                        }
                    }
                }
                ("allOf", _) => {
                    for subschema in value.as_array().into_iter().flatten() {
                        self.check(instance, subschema, path, out, depth);
                    }
                }
                ("anyOf" | "oneOf", _) => {
                    let Some(branches) = value.as_array() else {
                        continue;
                    };
                    let mut context = vec![];
                    let mut first_valid = None;
                    for (index, subschema) in branches.iter().enumerate() {
                        let mut issues = vec![];
                        self.check(instance, subschema, path, &mut issues, depth);
                        if issues.is_empty() {
                            first_valid = Some(index);
                            break;
                        }
                        context.extend(issues.into_iter().map(|issue| (index, issue)));
                    }
                    let Some(first_valid) = first_valid else {
                        out.push(Issue {
                            path: path.clone(),
                            message: format!(
                                "{} is not valid under any of the given schemas",
                                repr(instance)
                            ),
                            keyword: if keyword == "anyOf" { "anyOf" } else { "oneOf" },
                            value: value.clone(),
                            instance: instance.clone(),
                            context,
                        });
                        continue;
                    };
                    if keyword == "oneOf" {
                        let mut also: Vec<String> = branches[first_valid + 1..]
                            .iter()
                            .filter(|each| self.valid(instance, each, depth))
                            .map(repr)
                            .collect();
                        if !also.is_empty() {
                            also.push(repr(&branches[first_valid]));
                            fail!(
                                "oneOf",
                                format!(
                                    "{} is valid under each of {}",
                                    repr(instance),
                                    also.join(", ")
                                ),
                            );
                        }
                    }
                }
                ("not", _) => {
                    if self.valid(instance, value, depth) {
                        fail!(
                            "not",
                            format!(
                                "{} should not be valid under {}",
                                repr(instance),
                                repr(value)
                            ),
                        );
                    }
                }
                ("if", _) => {
                    let branch = if self.valid(instance, value, depth) {
                        "then"
                    } else {
                        "else"
                    };
                    if let Some(subschema) = rules.get(branch) {
                        self.check(instance, subschema, path, out, depth);
                    }
                }
                ("$ref", _) => {
                    if let Some(target) = value.as_str().and_then(|r| self.resolve(r)) {
                        self.check(instance, target, path, out, depth);
                    }
                }
                _ => {}
            }
        }
    }

    /// `_coerce_with_json_schema`, in place on the copy.
    fn coerce(&self, value: &mut Value, schema: &Value) {
        let Some(rules) = schema.as_object() else {
            return;
        };
        for nested in rules
            .get("allOf")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if nested.is_object() {
                self.coerce(value, nested);
            }
        }
        for union in ["anyOf", "oneOf"] {
            // The first branch that the coerced copy satisfies decides.
            for branch in rules
                .get(union)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if !branch.is_object() {
                    continue;
                }
                let mut candidate = value.clone();
                self.coerce(&mut candidate, branch);
                // The reference compiles the branch on its own.
                let checker = Checker {
                    root: branch,
                    patterns: self.patterns,
                };
                if checker.valid(&candidate, branch, 0) {
                    *value = candidate;
                    break;
                }
            }
        }
        let types: Vec<&str> = match rules.get("type") {
            Some(Value::String(name)) => vec![name.as_str()],
            Some(Value::Array(names)) => names.iter().filter_map(Value::as_str).collect(),
            _ => vec![],
        };
        let member = types.len() > 1 && types.iter().any(|name| matches_type(value, name));
        if !member && let Some(changed) = types.iter().find_map(|name| primitive(value, name)) {
            *value = changed;
        }
        // `schema.get("properties") or {}`: only an object lists properties.
        let none = Map::new();
        let properties = match rules.get("properties") {
            None | Some(Value::Null) => Some(&none),
            Some(Value::Object(properties)) => Some(properties),
            Some(_) => None,
        };
        if (types.contains(&"object") || rules.contains_key("properties"))
            && let Value::Object(fields) = value
            && let Some(properties) = properties
        {
            for (key, subschema) in properties {
                if let Some(field) = fields.get_mut(key) {
                    self.coerce(field, subschema);
                }
            }
            if let Some(additional) = rules.get("additionalProperties").filter(|a| a.is_object()) {
                for (key, field) in fields.iter_mut() {
                    if !properties.contains_key(key) {
                        self.coerce(field, additional);
                    }
                }
            }
        }
        if types.contains(&"array")
            && let Value::Array(items) = value
        {
            match rules.get("items") {
                Some(Value::Array(schemas)) => {
                    for (item, subschema) in items.iter_mut().zip(schemas) {
                        self.coerce(item, subschema);
                    }
                }
                Some(subschema @ Value::Object(_)) => {
                    for item in items {
                        self.coerce(item, subschema);
                    }
                }
                _ => {}
            }
        }
    }
}

/// `_coerce_primitive_by_type`: the new value, or None where the reference
/// hands the same value back.
fn primitive(value: &Value, name: &str) -> Option<Value> {
    let parsed = || {
        value
            .as_str()
            .filter(|text| !text.trim().is_empty())
            .and_then(float)
    };
    match (name, value) {
        ("number" | "integer", Value::Null) => Some(json!(0)),
        ("number", Value::String(_)) => parsed().filter(|n| n.is_finite()).map(number_value),
        ("integer", Value::String(_)) => parsed()
            .filter(|n| n.is_finite() && n.fract() == 0.0)
            .map(number_value),
        ("number" | "integer", Value::Bool(flag)) => Some(json!(u8::from(*flag))),
        ("boolean", Value::Null) => Some(json!(false)),
        ("boolean", Value::String(text)) => match text.as_str() {
            "true" => Some(json!(true)),
            "false" => Some(json!(false)),
            _ => None,
        },
        ("boolean", Value::Number(_)) => match number(value) {
            Some(n) if n == 1.0 => Some(json!(true)),
            Some(n) if n == 0.0 => Some(json!(false)),
            _ => None,
        },
        ("string", Value::Null) => Some(json!("")),
        ("string", Value::Bool(flag)) => Some(json!(flag.to_string())),
        ("string", Value::Number(_)) => Some(json!(repr(value))),
        ("null", Value::String(text)) if text.is_empty() => Some(Value::Null),
        ("null", Value::Bool(false)) => Some(Value::Null),
        ("null", Value::Number(_)) if number(value) == Some(0.0) => Some(Value::Null),
        _ => None,
    }
}
/// Python's `float(text)`: blanks around it, a sign, single underscores
/// between digits, and the words for infinity and not-a-number.
fn float(text: &str) -> Option<f64> {
    let text = text.trim();
    let body = text.strip_prefix(['+', '-']).unwrap_or(text);
    if matches!(
        body.to_ascii_lowercase().as_str(),
        "inf" | "infinity" | "nan"
    ) {
        return text.parse().ok();
    }
    let bytes = body.as_bytes();
    let digit = |i: usize| bytes.get(i).is_some_and(u8::is_ascii_digit);
    for (i, byte) in bytes.iter().enumerate() {
        match byte {
            b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-' => {}
            b'_' if i > 0 && digit(i - 1) && digit(i + 1) => {}
            _ => return None,
        }
    }
    text.replace('_', "").parse().ok()
}
/// A whole number as a JSON integer, as Python's `int(parsed)`.
fn number_value(n: f64) -> Value {
    if n.fract() == 0.0 && n.abs() < 9.0e18 {
        json!(n as i64)
    } else {
        Number::from_f64(n).map_or(Value::Null, Value::Number)
    }
}
fn as_f64(value: &Value) -> Option<f64> {
    value.as_f64()
}
/// The instance as a number. A boolean is not one.
fn number(value: &Value) -> Option<f64> {
    value.as_f64()
}
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(_) => number(value) != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    }
}
/// `_matches_json_type`, for coercion: a whole float is not an integer here.
fn matches_type(value: &Value, name: &str) -> bool {
    match name {
        "integer" => value.is_i64() || value.is_u64(),
        _ => is_type(value, name),
    }
}
/// The validator's type check: a whole float is an integer.
fn is_type(value: &Value, name: &str) -> bool {
    match (name, value) {
        ("array", Value::Array(_))
        | ("boolean", Value::Bool(_))
        | ("null", Value::Null)
        | ("object", Value::Object(_))
        | ("string", Value::String(_))
        | ("number", Value::Number(_)) => true,
        ("integer", Value::Number(_)) => number(value).is_some_and(|n| n.fract() == 0.0),
        _ => false,
    }
}
/// `jsonschema._utils.equal`: numbers by value, and a boolean only equals itself.
fn equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(_), Value::Number(_)) => number(a) == number(b),
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| equal(a, b)))
        }
        _ => a == b,
    }
}
/// Python's `==`, where a boolean also equals 0 or 1.
fn python_equal(a: &Value, b: &Value) -> bool {
    let numeric = |value: &Value| match value {
        Value::Bool(flag) => Some(f64::from(u8::from(*flag))),
        other => number(other),
    };
    match (a, b) {
        (Value::Array(a), Value::Array(b)) => {
            a.len() == b.len() && a.iter().zip(b).all(|(a, b)| python_equal(a, b))
        }
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, a)| b.get(key).is_some_and(|b| python_equal(a, b)))
        }
        _ => match (numeric(a), numeric(b)) {
            (Some(a), Some(b)) => a == b,
            _ => a == b,
        },
    }
}

/// Python's `repr` of a float: the shortest digits, a signed exponent of at
/// least two digits.
fn float_repr(n: f64) -> String {
    let text = format!("{n:?}");
    match text.split_once('e') {
        Some((digits, exponent)) => {
            let exponent: i32 = exponent.parse().unwrap_or_default();
            format!("{digits}e{exponent:+03}")
        }
        None => text,
    }
}
fn number_repr(n: &Number) -> String {
    match n.as_f64() {
        Some(float) if n.is_f64() => float_repr(float),
        _ => n.to_string(),
    }
}
/// Python's `repr` of the value, as the validator's messages print it.
fn repr(value: &Value) -> String {
    match value {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => number_repr(n),
        Value::String(text) => string_repr(text),
        Value::Array(items) => {
            format!(
                "[{}]",
                items.iter().map(repr).collect::<Vec<_>>().join(", ")
            )
        }
        Value::Object(fields) => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(key, value)| format!("{}: {}", string_repr(key), repr(value)))
                .collect();
            format!("{{{}}}", fields.join(", "))
        }
    }
}
/// Python's `repr` of a string, including its Unicode escape widths.
fn string_repr(text: &str) -> String {
    let quote = if text.contains('\'') && !text.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut out = String::from(quote);
    for c in text.chars() {
        let code = c as u32;
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c)
            }
            ' '..='~' => out.push(c),
            c if python_printability::is_printable(c) => out.push(c),
            _ if code <= 0xff => out.push_str(&format!("\\x{code:02x}")),
            _ if code <= 0xffff => out.push_str(&format!("\\u{code:04x}")),
            _ => out.push_str(&format!("\\U{code:08x}")),
        }
    }
    out.push(quote);
    out
}
/// `json.dumps(value, ensure_ascii=False, indent=2)`.
fn dump(value: &Value, level: usize) -> String {
    let pad = "  ".repeat(level + 1);
    let close = "  ".repeat(level);
    match value {
        Value::Number(n) => number_repr(n),
        Value::Array(items) if !items.is_empty() => {
            let items: Vec<String> = items
                .iter()
                .map(|item| format!("{pad}{}", dump(item, level + 1)))
                .collect();
            format!("[\n{}\n{close}]", items.join(",\n"))
        }
        Value::Object(fields) if !fields.is_empty() => {
            let fields: Vec<String> = fields
                .iter()
                .map(|(key, value)| format!("{pad}{}: {}", json!(key), dump(value, level + 1)))
                .collect();
            format!("{{\n{}\n{close}}}", fields.join(",\n"))
        }
        other => other.to_string(),
    }
}

#[test]
fn typed_results_stop_at_the_first_missing_key() {
    // Within the 64 KiB schema budget. Materializing every diagnostic
    // with a copy of the required list would take gigabytes.
    let keys: Vec<_> = (0..4000).map(|i| format!("field_{i}")).collect();
    let schema = ResultSchema::new(&json!({"required":keys})).unwrap();
    assert_eq!(schema.validate(&json!({})), Err(ResultError::InvalidResult));
    let nested = ResultSchema::new(&json!({"items":schema.schema()})).unwrap();
    assert_eq!(nested.validate(&json!([{}, {}, {}])), Err(ResultError::InvalidResult));
}
