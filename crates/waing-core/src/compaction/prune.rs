//! What the summary model is given: a port of the deterministic prune
//! (`prune_old_tool_results`, `waing/compaction/compressor.py:860-934`), of
//! the argument record that replaces large old arguments (`:241-275`), of
//! `_serialize_for_summary` (`:1456-1555`) and of the image rule for a
//! compacted chat (`_strip_historical_media`, `:1079-1112`).
//!
//! Secrets are masked by this program's own rule (`super::clean`), as in the
//! fallback summary.
use super::{calls, clean, fallback, field, provider_history, repr_chars};
use crate::{context::space, contracts::Message};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::HashSet;

/// `_TOOL_RESULT_SUMMARY_MIN`.
const RESULT_MIN: usize = 200;
/// `_TOOL_ARGS_MAX`.
const ARGS_MAX: usize = 500;
const DUPLICATE: &str = "[Duplicate tool output - same content as a more recent call]";
const STRIPPED: &str = "[Attached image - stripped after compression]";
const TAGS: [&str; 5] = ["think", "thinking", "reasoning", "thought", "reasoning_scratchpad"];

fn chars(s: &str) -> usize {
    s.chars().count()
}
fn text_block(text: &str) -> Value {
    json!([{"type": "text", "text": text}])
}
/// Python's `str.splitlines`, without the line ends.
fn lines(text: &str) -> Vec<&str> {
    let mut out = vec![];
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest.char_indices().find(|(_, c)| {
            matches!(
                c,
                '\n' | '\r' | '\u{b}' | '\u{c}' | '\u{1c}' | '\u{1d}' | '\u{1e}' | '\u{85}' | '\u{2028}' | '\u{2029}'
            )
        });
        let Some((i, c)) = end else {
            out.push(rest);
            break;
        };
        out.push(&rest[..i]);
        let mut next = i + c.len_utf8();
        if c == '\r' && rest[next..].starts_with('\n') {
            next += 1;
        }
        rest = &rest[next..];
    }
    out
}
/// `_summarize_tool_result`: what stands for an old tool result.
pub(super) fn elided(name: &str, text: &str) -> String {
    let count = chars(text);
    let line_count = text.matches('\n').count() + 1;
    if name == "research" {
        if text.starts_with("[research] durable receipt metadata —") {
            return text.to_owned();
        }
        if let Some(receipt) = fallback::receipts(text) {
            return receipt;
        }
    }
    if name == "expand_subagent_result" {
        const WANTED: [&str; 7] = [
            "taskId",
            "section",
            "offset",
            "budget",
            "truncated",
            "nextOffset",
            "totalChars",
        ];
        let mut found: Vec<(&str, &str)> = vec![];
        for line in lines(text) {
            if line.trim_matches(space).is_empty() && !found.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':')
                && WANTED.contains(&key)
            {
                found.retain(|(k, _)| *k != key);
                found.push((key, value.trim_matches(space)));
            }
        }
        let get = |wanted: &str| found.iter().find(|(k, _)| *k == wanted).map(|(_, v)| *v);
        let extra = |key: &str, keep_empty: bool| {
            get(key)
                .filter(|v| keep_empty || !v.is_empty())
                .map(|v| format!(", {key}={v}"))
                .unwrap_or_default()
        };
        return format!(
            "[expand_subagent_result] child result expansion elided ({count} chars, {line_count} lines; taskId={}, section={}, offset={}{}{}{}). Use expand_subagent_result with the same taskId/section/offset if the child detail is needed again.",
            get("taskId").unwrap_or("unknown"),
            get("section").unwrap_or("unknown"),
            get("offset").unwrap_or("0"),
            extra("nextOffset", false),
            extra("truncated", false),
            extra("totalChars", true),
        );
    }
    format!("[{name}] result elided ({count} chars, {line_count} lines)")
}
fn sha256(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}
/// `_sanitize_tool_argument_value`: a string over 500 characters becomes a
/// record of its length and hash.
fn argument(value: &Value, field: Option<&str>) -> Value {
    match value {
        Value::String(s) if chars(s) > 500 => {
            let mut record = Map::new();
            record.insert("_waing_omitted_tool_argument".into(), json!(true));
            record.insert("chars".into(), json!(chars(s)));
            record.insert("sha256".into(), json!(sha256(s)));
            if let Some(field) = field.filter(|f| !f.is_empty()) {
                record.insert("field".into(), json!(field));
            }
            Value::Object(record)
        }
        Value::Object(fields) => Value::Object(
            fields
                .iter()
                .map(|(key, inner)| (key.clone(), argument(inner, Some(key))))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|inner| argument(inner, None)).collect()),
        other => other.clone(),
    }
}
/// `sanitize_tool_call_arguments`: a written file's content over 256
/// characters is left out whole.
fn arguments(name: &str, given: &Value) -> Value {
    let Some(fields) = given.as_object() else {
        return given.clone();
    };
    let content = fields
        .get("content")
        .and_then(Value::as_str)
        .filter(|content| name == "write" && chars(content) > 256);
    let Some(content) = content else {
        return argument(given, None);
    };
    let mut out: Map<String, Value> = fields
        .iter()
        .filter(|(key, _)| *key != "content")
        .map(|(key, value)| (key.clone(), argument(value, Some(key))))
        .collect();
    out.insert("content_omitted".into(), json!(true));
    out.insert("content_chars".into(), json!(chars(content)));
    out.insert("content_sha256".into(), json!(sha256(content)));
    Value::Object(out)
}
/// `prune_old_tool_results`: a copy in which a tool output that a later
/// call repeats is one line, a tool result in front of the last twenty
/// messages is one line and holds text only, and tool arguments there over
/// 500 characters are records.
pub(super) fn prune(messages: &[Message]) -> Vec<Message> {
    let mut pruned = messages.to_vec();
    // The last twenty messages, counted as Python counts them: a row that
    // never reaches the model (a shell command kept out of context, a row
    // of no known role) is no message there.
    let mut behind = 0;
    let boundary = pruned
        .iter()
        .rposition(|m| {
            behind += provider_history(std::slice::from_ref(m)).len();
            behind >= super::PROTECT_LAST
        })
        .unwrap_or(0);
    let mut seen: HashSet<String> = HashSet::new();
    for m in pruned.iter_mut().rev().filter(|m| m.role == "toolResult") {
        let text = m.text();
        if chars(&text) < RESULT_MIN {
            continue;
        }
        if seen.contains(&text) {
            m.fields.insert("content".into(), text_block(DUPLICATE));
        } else {
            seen.insert(text);
        }
    }
    for m in &mut pruned[..boundary] {
        match m.role.as_str() {
            "toolResult" => {
                let text = m.text();
                if chars(&text) > RESULT_MIN {
                    let line = elided(field(m, "tool_name"), &text);
                    m.fields.insert("content".into(), text_block(&line));
                }
                if let Some(Value::Array(blocks)) = m.fields.get_mut("content") {
                    blocks.retain(|block| block["type"] == "text");
                }
            }
            "assistant" => {
                let Some(Value::Array(blocks)) = m.fields.get_mut("content") else {
                    continue;
                };
                for block in blocks.iter_mut().filter(|block| block["type"] == "toolCall") {
                    if block["arguments"].is_object() && repr_chars(&block["arguments"]) > ARGS_MAX {
                        let name = block["name"].as_str().unwrap_or("").to_owned();
                        block["arguments"] = arguments(&name, &block["arguments"]);
                    }
                }
            }
            _ => {}
        }
    }
    pruned
}

/// The word of a tag that opens at `at` (a `<`, or `</` when `close`), if it
/// is one of the reasoning tags, and where the tag's `>` is.
fn tag(text: &str, at: usize) -> Option<(String, bool, usize)> {
    let rest = text[at..].strip_prefix('<')?;
    let (rest, close) = match rest.strip_prefix('/') {
        Some(rest) => (rest, true),
        None => (rest, false),
    };
    let word: String = rest
        .chars()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .collect();
    let lower = word.to_ascii_lowercase();
    if !TAGS.contains(&lower.as_str()) {
        return None;
    }
    let end = text[at..].find('>')? + at;
    Some((lower, close, end))
}
/// `_strip_inline_reasoning_blocks`: the model's scratch work is not kept.
fn reasoning(text: &str) -> String {
    // 1. `<tag ...>...</tag>`, the nearest closing tag of the same name.
    let lower = text.to_ascii_lowercase();
    let mut first = String::new();
    let mut at = 0;
    while let Some(offset) = text[at..].find('<') {
        let open = at + offset;
        first.push_str(&text[at..open]);
        let closed = tag(text, open)
            .filter(|(_, close, _)| !close)
            .and_then(|(name, _, end)| {
                let closing = format!("</{name}>");
                lower[end + 1..].find(&closing).map(|i| end + 1 + i + closing.len())
            });
        match closed {
            Some(next) => at = next,
            None => {
                first.push('<');
                at = open + 1;
            }
        }
    }
    first.push_str(&text[at..]);
    // 2. An opening tag at the start of a line that is never closed: the
    // rest of the text goes, with the line break in front of it.
    let mut second = first.as_str();
    let mut start = Some(0);
    while let Some(line) = start {
        let body = second[line..].trim_start_matches([' ', '\t']);
        if tag(second, second.len() - body.len()).is_some_and(|(_, close, _)| !close) {
            second = &second[..line.saturating_sub(1)];
            break;
        }
        start = second[line..].find('\n').map(|i| line + i + 1);
    }
    // 3. Any tag left, with the space behind it.
    let mut out = String::new();
    let mut at = 0;
    while let Some(offset) = second[at..].find('<') {
        let open = at + offset;
        out.push_str(&second[at..open]);
        match tag(second, open) {
            Some((_, _, end)) => {
                let rest = second[end + 1..].trim_start_matches(space);
                at = second.len() - rest.len();
            }
            None => {
                out.push('<');
                at = open + 1;
            }
        }
    }
    out + &second[at..]
}
/// `_summary_content`: at most 6,000 characters, the middle cut, then cleaned.
fn content(text: &str) -> String {
    let count = chars(text);
    if count <= 6000 {
        return fallback::sanitize(text);
    }
    let head: String = text.chars().take(4000).collect();
    let tail: String = text.chars().skip(count - 1500).collect();
    fallback::sanitize(&format!("{head}\n...[truncated]...\n{tail}"))
}
/// `json.dumps(value, ensure_ascii=False, sort_keys=True)` of arguments whose
/// strings went through `_scrub_internal_replay_markers`.
fn dumps(value: &Value, out: &mut String) {
    match value {
        Value::String(s) => out.push_str(&Value::String(fallback::scrub(s)).to_string()),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                dumps(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            let mut keys: Vec<&String> = fields.keys().collect();
            keys.sort();
            out.push('{');
            for (i, key) in keys.into_iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&Value::String(key.clone()).to_string());
                out.push_str(": ");
                dumps(&fields[key], out);
            }
            out.push('}');
        }
        Value::Number(n) if n.is_f64() => {
            // Python writes an exponent with its sign and two digits.
            let text = format!("{:?}", n.as_f64().unwrap_or(0.0));
            match text.split_once('e') {
                Some((base, exponent)) => {
                    let (sign, digits) = match exponent.strip_prefix('-') {
                        Some(digits) => ('-', digits),
                        None => ('+', exponent),
                    };
                    out.push_str(&format!("{base}e{sign}{digits:0>2}"));
                }
                None => out.push_str(&text),
            }
        }
        other => out.push_str(&other.to_string()),
    }
}
/// `_tool_args_for_summary`: at most 1,500 characters.
fn call_arguments(given: &Value) -> String {
    let mut text = String::new();
    // `arguments or {}`: nothing, or an empty value, is `{}`.
    let empty = match given {
        Value::Null => true,
        Value::Bool(b) => !b,
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::String(s) => s.is_empty(),
        Value::Array(items) => items.is_empty(),
        Value::Object(fields) => fields.is_empty(),
    };
    if empty {
        text.push_str("{}");
    } else {
        dumps(given, &mut text);
    }
    let text = clean(&text);
    if chars(&text) > 1500 {
        format!("{}...", text.chars().take(1200).collect::<String>())
    } else {
        text
    }
}
/// One message as `_serialize_for_summary` writes it.
fn one(m: &Message) -> String {
    match m.role.as_str() {
        "toolResult" => format!("[TOOL RESULT {}]: {}", field(m, "tool_call_id"), content(&m.text())),
        "assistant" => {
            let mut text = content(&reasoning(&m.text()));
            let listed: Vec<String> = calls(m)
                .map(|call| {
                    format!(
                        "  {}({})",
                        call["name"].as_str().unwrap_or(""),
                        call_arguments(&call["arguments"])
                    )
                })
                .collect();
            if !listed.is_empty() {
                text.push_str(&format!("\n[Tool calls:\n{}\n]", listed.join("\n")));
            }
            format!("[ASSISTANT]: {text}")
        }
        role => format!("[{}]: {}", role.to_uppercase(), content(&m.text())),
    }
}
/// `_serialize_for_summary`. A row that is no message of the model (a shell
/// command of the user, a note of an extension) is written as the request
/// would hold it; an earlier checkpoint keeps its own label.
pub(super) fn serialize(middle: &[Message]) -> String {
    let mut parts = vec![];
    for m in middle {
        match m.role.as_str() {
            "user" | "assistant" | "toolResult" => parts.push(one(m)),
            "compactionSummary" => parts.push(format!("[PREVIOUS CHECKPOINT]: {}", field(m, "summary"))),
            "branchSummary" => parts.push(format!("[BRANCH CHECKPOINT]: {}", field(m, "summary"))),
            _ => parts.extend(provider_history(std::slice::from_ref(m)).iter().map(one)),
        }
    }
    parts.join("\n\n")
}

fn pictured(m: &Message) -> bool {
    matches!(m.fields.get("content"), Some(Value::Array(blocks)) if blocks.iter().any(|b| b["type"] == "image"))
}
/// `_strip_historical_media`: in front of the newest question that holds an
/// image, every image becomes one line of text.
pub(super) fn strip_images(messages: &mut [Message]) {
    // An extension's note is a message of the user by the time Python's
    // compressor sees it.
    let Some(anchor) = messages
        .iter()
        .rposition(|m| matches!(m.role.as_str(), "user" | "custom") && pictured(m))
    else {
        return;
    };
    for m in &mut messages[..anchor] {
        if let Some(Value::Array(blocks)) = m.fields.get_mut("content") {
            for block in blocks.iter_mut().filter(|b| b["type"] == "image") {
                *block = json!({"type": "text", "text": STRIPPED});
            }
        }
    }
}
