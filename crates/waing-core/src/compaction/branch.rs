//! Branch navigation prices the model view but collects files from original entries.
use super::{
    Entry, Message, Value, calls, estimate, field, provider_history, public, safe_path, visible,
};
use std::collections::BTreeSet;
use std::fmt::Write;

#[derive(Default)]
pub(super) struct Files {
    read: BTreeSet<String>,
    modified: BTreeSet<String>,
}

impl Files {
    fn insert(&mut self, path: &str, modified: bool) {
        if safe_path(path) {
            let paths = if modified {
                &mut self.modified
            } else {
                &mut self.read
            };
            paths.insert(path.to_owned());
        }
    }

    pub(super) fn lists(self) -> (Vec<String>, Vec<String>) {
        let read = self.read.difference(&self.modified).cloned().collect();
        (read, self.modified.into_iter().collect())
    }
}

fn convert(m: &Message) -> Option<Message> {
    match m.role.as_str() {
        "user" | "assistant" => {
            let mut row = m.clone();
            // The departing rows are still in session-file form. Python
            // deserializes textSignature before pricing their content.
            if let Some(Value::Array(blocks)) = row.fields.get_mut("content") {
                for block in blocks {
                    if block["type"] == "text"
                        && let Some(signature) = block.get("textSignature").cloned()
                    {
                        block["text_signature"] = signature;
                    }
                }
            }
            return Some(row);
        }
        "branchSummary" | "compactionSummary" if field(m, "summary").is_empty() => return None,
        // Python rebuilds custom content from text alone. Pricing and
        // serialization both concatenate these blocks without separators.
        "custom" => {
            return Some(Message {
                role: "user".into(),
                fields: serde_json::Map::from_iter([("content".into(), Value::String(m.text()))]),
            });
        }
        "branchSummary" | "compactionSummary" | "bashExecution" => (),
        _ => return None,
    }
    let mut row = m.clone();
    // Branch summaries price only the historical note, without replay anchors.
    row.fields.remove("details");
    if m.role == "bashExecution" {
        for (stored, native) in [
            ("excludeFromContext", "exclude_from_context"),
            ("exitCode", "exit_code"),
            ("fullOutputPath", "full_output_path"),
        ] {
            if let Some(value) = m.fields.get(stored) {
                row.fields.insert(native.into(), value.clone());
            }
        }
    }
    // An excluded shell still counts as a prepared row in Python, even
    // though it contributes zero tokens and no serialized conversation.
    Some(provider_history(&[row]).pop().unwrap_or_else(|| Message {
        role: "user".into(),
        fields: serde_json::Map::from_iter([("content".into(), Value::String(String::new()))]),
    }))
}

pub(super) fn prepare(rows: &[Entry], budget: usize) -> (Vec<Message>, Files) {
    let mut files = Files::default();
    for e in rows {
        let m = &e.message;
        if m.role != "branchSummary"
            || ["fromHook", "from_hook"]
                .iter()
                .any(|k| m.fields.get(*k) == Some(&Value::Bool(true)))
        {
            continue;
        }
        if let Some(details) = m.fields.get("details") {
            for key in ["readFiles", "modifiedFiles"] {
                for path in details[key]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    files.insert(path, key == "modifiedFiles");
                }
            }
        }
    }
    let mut messages = Vec::new();
    let mut total = 0;
    for e in rows.iter().rev() {
        let m = &e.message;
        let Some(converted) = convert(m) else {
            continue;
        };
        // The first row over budget contributes its operations before the cut.
        if m.role == "assistant" {
            for call in calls(m) {
                let Some(path) = call["arguments"]["path"].as_str() else {
                    continue;
                };
                match call["name"].as_str() {
                    Some("read") => files.insert(path, false),
                    Some("write" | "edit") => files.insert(path, true),
                    _ => (),
                }
            }
        }
        let cost = estimate(&converted);
        if budget > 0 && total + cost > budget {
            if matches!(m.role.as_str(), "branchSummary" | "compactionSummary")
                && total * 10 < budget * 9
            {
                messages.push(converted);
            }
            break;
        }
        messages.push(converted);
        total += cost;
    }
    messages.reverse();
    (messages, files)
}

// serialize_conversation uses json.dumps per argument (insertion order,
// spaced separators, ASCII escapes including both halves of a surrogate pair).
fn argument(value: &Value) -> String {
    match value {
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(argument).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(fields) => {
            let entries = fields
                .iter()
                .map(|(key, value)| {
                    format!(
                        "{}: {}",
                        argument(&Value::String(key.clone())),
                        argument(value)
                    )
                })
                .collect::<Vec<_>>();
            format!("{{{}}}", entries.join(", "))
        }
        Value::String(_) => {
            let mut text = String::new();
            for c in value.to_string().chars() {
                if c < '\u{7f}' {
                    text.push(c);
                } else {
                    for unit in c.encode_utf16(&mut [0; 2]) {
                        write!(text, "\\u{unit:04x}").unwrap();
                    }
                }
            }
            text
        }
        Value::Number(n) if n.is_f64() => {
            let raw = format!("{:?}", n.as_f64().unwrap());
            if let Some((mantissa, exp)) = raw.split_once('e') {
                format!("{mantissa}e{:+03}", exp.parse::<i32>().unwrap())
            } else {
                raw
            }
        }
        _ => value.to_string(),
    }
}

pub(super) fn source(messages: &[Message]) -> String {
    let mut parts = Vec::new();
    for m in messages {
        if m.role == "user" {
            let text = m.text();
            if !text.is_empty() {
                parts.push(format!("[User]: {text}"));
            }
            continue;
        }
        let text = match m.fields.get("content") {
            Some(Value::Array(blocks)) => blocks
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join("\n"),
            _ => m.text(),
        };
        let text = visible(&text);
        if !text.is_empty() {
            parts.push(format!("[Assistant]: {text}"));
        }
        let tools = calls(m)
            .map(|call| {
                let args = public(call["arguments"].clone());
                let args = args
                    .as_object()
                    .into_iter()
                    .flatten()
                    .map(|(key, value)| format!("{key}={}", argument(value)))
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{}({args})", call["name"].as_str().unwrap_or(""))
            })
            .collect::<Vec<_>>();
        if !tools.is_empty() {
            parts.push(format!("[Assistant tool calls]: {}", tools.join("; ")));
        }
    }
    parts.join("\n\n")
}
