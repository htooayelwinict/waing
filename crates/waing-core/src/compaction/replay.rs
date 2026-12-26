//! Python's to_compressor_context. Only the compressor sees converted rows.
//! A retained row always addresses the original journal, including after a
//! shell command omitted from context.
use super::{Entry, Message, Value, clean, field, provider_history};
use serde_json::json;
use std::borrow::Cow;

pub(super) fn process_line(item: &Value) -> Option<String> {
    let id = item["sessionId"].as_str()?;
    let suffix = id.strip_prefix("proc_")?;
    if suffix.len() != 32
        || !suffix
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let status = item["status"].as_str()?;
    if !matches!(
        status,
        "starting"
            | "running"
            | "stopping"
            | "draining"
            | "exited"
            | "timed_out"
            | "terminated"
            | "failed"
            | "unavailable"
    ) {
        return None;
    }
    let cursor = item["cursor"].as_u64()?;
    let size = item["outputSize"].as_u64()?;
    let mut line = format!("{id} status={status} cursor={cursor} outputSize={size}");
    let exit = &item["exitCode"];
    if exit.is_i64() || exit.is_u64() {
        line.push_str(&format!(" exitCode={exit}"));
    }
    if item["durableOutput"] == true {
        line.push_str(" durableOutput=true");
    }
    Some(line)
}

/// Shared with the provider envelope, as in compaction_summary_with_details.
pub(super) fn summary(m: &Message) -> String {
    // A path in an appended section can itself contain a later section tag.
    let original = field(m, "summary");
    let mut body = original.to_owned();
    let Some(details) = m.fields.get("details") else {
        return body;
    };
    for (key, tag) in [
        ("readFiles", "read-files"),
        ("modifiedFiles", "modified-files"),
        ("managedProcesses", "managed-processes"),
    ] {
        let Some(items) = details[key].as_array() else {
            continue;
        };
        if original.contains(&format!("<{tag}>")) {
            continue;
        }
        let mut lines = Vec::new();
        if key == "managedProcesses" {
            lines.extend(items.iter().take(16).filter_map(process_line));
        } else {
            // Replay existing details, not a newly collected tool inventory.
            // Angle brackets are legal in paths. Still omit sensitive values.
            for raw in items.iter().filter_map(Value::as_str) {
                let path = raw.trim_matches(crate::context::space);
                if !path.is_empty()
                    && !path.contains("[REDACTED]")
                    && clean(path) == path
                    && !lines.iter().any(|s| s == path)
                {
                    lines.push(path.to_owned());
                }
            }
        }
        if !lines.is_empty() {
            body.truncate(body.trim_end_matches(crate::context::space).len());
            body.push_str(&format!("\n\n<{tag}>\n{}\n</{tag}>", lines.join("\n")));
        }
    }
    body
}

// Walk backwards so the next ordinary role is known even across several
// adjacent application rows. Borrow ordinary messages on every preflight.
fn reversed<'a>(
    messages: impl DoubleEndedIterator<Item = &'a Message> + ExactSizeIterator,
    written: bool,
) -> impl Iterator<Item = (usize, Cow<'a, Message>)> {
    let mut next_user = false;
    messages.enumerate().rev().filter_map(move |(index, m)| {
        let converted = match m.role.as_str() {
            "user" | "assistant" | "toolResult" => {
                next_user = m.role == "user";
                Cow::Borrowed(m)
            }
            "branchSummary" | "custom" | "bashExecution" => {
                let mut user = provider_history(std::slice::from_ref(m)).pop()?;
                user.fields.insert("_non_turn_user".into(), true.into());
                Cow::Owned(user)
            }
            // An unsaved chat already records how the compressor placed its
            // newest checkpoint. Keep that representation for cut().
            "compactionSummary" if !written => {
                let body = summary(m);
                let text = format!(
                    "{}\n{}\n\n{}\n\n",
                    super::PREFIX,
                    body.trim_matches(crate::context::space),
                    super::END
                );
                let mut fields = serde_json::Map::new();
                fields.insert("content".into(), json!([{"type":"text","text":text}]));
                if next_user {
                    fields.insert("stop_reason".into(), "stop".into());
                    fields.insert("_compressed_summary".into(), true.into());
                }
                Cow::Owned(Message {
                    role: if next_user { "assistant" } else { "user" }.into(),
                    fields,
                })
            }
            _ => Cow::Borrowed(m),
        };
        Some((index, converted))
    })
}

pub(crate) fn rough(history: &[Message]) -> u64 {
    reversed(history.iter(), false)
        .map(|(_, m)| crate::context::estimate(&m) as u64)
        .sum()
}

pub(super) fn entries(rows: &[Entry], written: bool) -> Cow<'_, [Entry]> {
    if !rows.iter().any(|e| {
        matches!(
            e.message.role.as_str(),
            "branchSummary" | "custom" | "bashExecution" | "compactionSummary"
        )
    }) {
        return Cow::Borrowed(rows);
    }
    let mut result: Vec<_> = reversed(rows.iter().map(|e| &e.message), written)
        .map(|(index, message)| Entry {
            id: rows[index].id.clone(),
            message: message.into_owned(),
        })
        .collect();
    result.reverse();
    Cow::Owned(result)
}

pub(crate) fn view(history: &[Message], written: bool) -> (Vec<usize>, Vec<Message>) {
    let (mut indices, mut messages): (Vec<_>, Vec<_>) = reversed(history.iter(), written)
        .map(|(index, m)| (index, m.into_owned()))
        .unzip();
    indices.reverse();
    messages.reverse();
    (indices, messages)
}
