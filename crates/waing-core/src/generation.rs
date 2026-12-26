//! Typed, session-safe generation parameters. This module is deliberately
//! standalone: callers persist only [`GenerationParams::storage`] and decide
//! when an effective value is sent to a provider.
use serde_json::Value;
use std::collections::BTreeMap;

pub const FIELDS: [&str; 11] = [
    "temperature", "top_p", "max_tokens", "timeout_seconds",
    "frequency_penalty", "presence_penalty", "seed", "parallel_tool_calls",
    "tool_choice", "stop", "provider_sort",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GenerationParams {
    values: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Error {
    Unknown(String),
    MissingValue(String),
    Invalid(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unknown(name) => write!(out, "Unknown parameter '{name}'. Supported: {}", FIELDS.join(", ")),
            Self::MissingValue(name) => write!(out, "{name} requires a value; use /params {name} <value>."),
            Self::Invalid(message) => out.write_str(message),
        }
    }
}
impl std::error::Error for Error {}

impl GenerationParams {
    /// Validate a complete persisted override map. Unknown or malformed data
    /// is rejected rather than becoming provider JSON.
    pub fn from_storage(value: &Value) -> Result<Self, Error> {
        let object = value.as_object().ok_or_else(|| Error::Invalid("generation parameters must be an object".into()))?;
        let mut result = Self::default();
        for (name, value) in object {
            result.values.insert(name.clone(), validate(name, value.clone())?);
        }
        Ok(result)
    }

    pub fn storage(&self) -> Value {
        Value::Object(self.values.clone().into_iter().collect())
    }

    pub fn get(&self, name: &str) -> Option<&Value> { self.values.get(name) }
    pub fn is_empty(&self) -> bool { self.values.is_empty() }
    pub fn iter(&self) -> impl Iterator<Item = (&str, &Value)> { self.values.iter().map(|(k, v)| (k.as_str(), v)) }

    /// Parse and atomically set one override. The original map is untouched
    /// when validation fails.
    pub fn set(&mut self, name: &str, raw: &str) -> Result<Value, Error> {
        let value = parse(name, raw)?;
        self.values.insert(name.to_owned(), value.clone());
        Ok(value)
    }

    /// Remove one explicit override. It is intentionally idempotent.
    pub fn reset(&mut self, name: &str) -> Result<bool, Error> {
        field(name)?;
        Ok(self.values.remove(name).is_some())
    }

    /// Remove all explicit overrides. Thinking is a separate session setting.
    pub fn reset_all(&mut self) -> bool {
        let changed = !self.values.is_empty();
        self.values.clear();
        changed
    }

    /// Startup/provider values are the base; explicit session values win.
    pub fn merged(startup: &Self, session: &Self) -> Self {
        let mut values = startup.values.clone();
        values.extend(session.values.clone());
        Self { values }
    }

    /// Stable, human-readable effective values for `/params`.
    pub fn display(&self) -> String {
        if self.values.is_empty() { return "default generation parameters".into(); }
        self.iter().map(|(name, value)| format!("{name}={}", shown(name, value))).collect::<Vec<_>>().join(", ")
    }
}

pub fn parse(name: &str, raw: &str) -> Result<Value, Error> {
    field(name)?;
    let raw = raw.trim();
    if raw.is_empty() || matches!(raw.to_ascii_lowercase().as_str(), "none" | "null") {
        return Err(Error::MissingValue(name.into()));
    }
    let value = match name {
        "temperature" => ranged(name, raw, 0.0, 2.0)?,
        "top_p" => ranged(name, raw, 0.0, 1.0)?,
        "timeout_seconds" => positive_float(name, raw)?,
        "frequency_penalty" | "presence_penalty" => ranged(name, raw, -2.0, 2.0)?,
        "max_tokens" => positive_integer(name, raw)?,
        "seed" => Value::from(integer(name, raw)?),
        "parallel_tool_calls" => match raw.to_ascii_lowercase().as_str() {
            "true" | "1" | "yes" | "y" | "on" => Value::Bool(true),
            "false" | "0" | "no" | "n" | "off" => Value::Bool(false),
            _ => return Err(Error::Invalid("parallel_tool_calls must be a boolean".into())),
        },
        "stop" => {
            if raw.starts_with('[') { serde_json::from_str(raw).map_err(|_| Error::Invalid("stop must be a JSON string list or comma-separated strings".into()))? }
            else { Value::Array(raw.split(',').map(str::trim).filter(|item| !item.is_empty()).map(|item| Value::String(item.into())).collect()) }
        }
        "tool_choice" | "provider_sort" => Value::String(raw.into()),
        _ => unreachable!(),
    };
    validate(name, value)
}

fn number(name: &str, raw: &str) -> Result<f64, Error> {
    let value = raw.parse::<f64>().map_err(|_| Error::Invalid(format!("{name} must be a number")))?;
    value.is_finite().then_some(value).ok_or_else(|| Error::Invalid(format!("{name} must be finite")))
}
fn ranged(name: &str, raw: &str, minimum: f64, maximum: f64) -> Result<Value, Error> {
    let value = number(name, raw)?;
    if !(minimum..=maximum).contains(&value) { return Err(Error::Invalid(format!("{name} must be between {minimum} and {maximum}"))); }
    Ok(Value::from(value))
}
fn positive_float(name: &str, raw: &str) -> Result<Value, Error> {
    let value = number(name, raw)?;
    if value <= 0.0 { return Err(Error::Invalid(format!("{name} must be positive"))); }
    Ok(Value::from(value))
}
fn integer(name: &str, raw: &str) -> Result<i64, Error> {
    raw.parse::<i64>().map_err(|_| Error::Invalid(format!("{name} must be an integer")))
}
fn positive_integer(name: &str, raw: &str) -> Result<Value, Error> {
    let value = integer(name, raw)?;
    if value <= 0 { return Err(Error::Invalid(format!("{name} must be positive"))); }
    Ok(Value::from(value))
}

fn field(name: &str) -> Result<(), Error> {
    if FIELDS.contains(&name) { Ok(()) } else { Err(Error::Unknown(name.into())) }
}

fn validate(name: &str, value: Value) -> Result<Value, Error> {
    field(name)?;
    let finite = |value: &Value| value.as_f64().filter(|number| number.is_finite());
    match name {
        "temperature" if finite(&value).is_some_and(|n| (0.0..=2.0).contains(&n)) => Ok(value),
        "top_p" if finite(&value).is_some_and(|n| (0.0..=1.0).contains(&n)) => Ok(value),
        "timeout_seconds" if finite(&value).is_some_and(|n| n > 0.0) => Ok(value),
        "frequency_penalty" | "presence_penalty" if finite(&value).is_some_and(|n| (-2.0..=2.0).contains(&n)) => Ok(value),
        "max_tokens" if value.as_i64().is_some_and(|n| n > 0) => Ok(value),
        "seed" if value.as_i64().is_some() => Ok(value),
        "parallel_tool_calls" if value.is_boolean() => Ok(value),
        "tool_choice" | "provider_sort" if value.as_str().is_some_and(|s| !s.trim().is_empty()) => Ok(value),
        "stop" if value.as_array().is_some_and(|items| !items.is_empty() && items.iter().all(|item| item.as_str().is_some_and(|s| !s.is_empty()))) => Ok(value),
        _ => Err(Error::Invalid(format!("Invalid value for {name}"))),
    }
}

fn shown(name: &str, value: &Value) -> String {
    if name == "stop" {
        let count = value.as_array().map_or(0, Vec::len);
        return format!("{count} {}", if count == 1 { "sequence" } else { "sequences" });
    }
    match value {
        Value::String(text) => text.clone(),
        Value::Bool(value) => value.to_string(),
        _ => value.to_string(),
    }
}
