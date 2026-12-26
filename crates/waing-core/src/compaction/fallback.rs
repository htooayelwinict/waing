//! The summary written when no model could write one: a port of
//! `_static_fallback_summary` and its helpers in
//! `waing/compaction/compressor.py` (`:282-303`, `:347-358`, `:416-418`,
//! `:447-460`, `:545-592`, `:900-934`, `:1556-1677`, `:1853-1882`).
//!
//! Three things are not Python's. Secrets are masked by this program's own
//! rule and Python's list of known tokens (`super::clean`), not by all of
//! Python's patterns. Tool arguments are
//! read in key order, because that is how they are held here. And a summary
//! that replaces an earlier one carries that earlier summary on, in one
//! bounded section at the end (see [`carried`]); Python drops it.
use super::{calls, clean, field, provider_history};
use crate::{context::space, contracts::Message};
use serde_json::Value;
use std::collections::HashMap;

/// `false` gives Python's text exactly: the earlier summary is dropped.
const CARRY_PREVIOUS: bool = true;
const TEMPLATE: &str = include_str!("fallback.txt");
const TURN_MAX: usize = 700;
const SUMMARY_MAX: usize = 8000;
const SUMMARY_TAIL: usize = 1200;
const CARRIED_MAX: usize = 2000;
const CARRIED_TURNS_MAX: usize = 800;
const CARRIED_HEADING: &str = "## Previous Summary";
const TURNS_HEADING: &str = "\n## Last Dropped Turns\n";
const CRITICAL: &str = "\n\n## Critical Context\nSummary generation was unavailable, so this is a best-effort deterministic fallback for ";
const NEEDLES: [&str; 3] = [
    "Historical write tool call omitted from provider replay.",
    "[File mutation recovery: code=write_omitted_historical_content;",
    "[waing omitted historical write content:",
];

fn strip(s: &str) -> &str {
    s.trim_matches(space)
}
fn word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}
/// The first `n` characters.
fn head(s: &str, n: usize) -> &str {
    s.char_indices().nth(n).map_or(s, |(i, _)| &s[..i])
}
/// `text[: n - 15].rstrip() + " ...[truncated]"` for a text longer than `n`.
fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_owned();
    }
    format!("{} ...[truncated]", head(s, n - 15).trim_end_matches(space))
}
/// `_scrub_internal_replay_markers`: lines that hold a marker are removed.
/// Lines end where Python's `str.splitlines` ends them.
pub(super) fn scrub(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while !rest.is_empty() {
        let end = rest
            .char_indices()
            .find(|(_, c)| {
                matches!(
                    c,
                    '\n' | '\r'
                        | '\u{b}'
                        | '\u{c}'
                        | '\u{1c}'
                        | '\u{1d}'
                        | '\u{1e}'
                        | '\u{85}'
                        | '\u{2028}'
                        | '\u{2029}'
                )
            })
            .map_or(rest.len(), |(i, c)| {
                let next = i + c.len_utf8();
                if c == '\r' && rest[next..].starts_with('\n') {
                    next + 1
                } else {
                    next
                }
            });
        let (line, tail) = rest.split_at(end);
        if !NEEDLES.iter().any(|needle| line.contains(needle)) {
            out.push_str(line);
        }
        rest = tail;
    }
    out
}
/// `MEDIA:\S+` becomes `[media attachment]`.
fn media(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("MEDIA:") {
        let after = &rest[i + 6..];
        let run = after.find(space).unwrap_or(after.len());
        if run == 0 {
            out.push_str(&rest[..i + 6]);
            rest = after;
        } else {
            out.push_str(&rest[..i]);
            out.push_str("[media attachment]");
            rest = &after[run..];
        }
    }
    out + rest
}
/// `_sanitize_summary_source_text`.
pub(super) fn sanitize(text: &str) -> String {
    media(&clean(&scrub(text)))
}
/// `\bgh[pousr]_[A-Za-z0-9_.-]+` becomes `[REDACTED]`.
fn tokens(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let body = |c: &char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-');
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let starts = chars[i] == 'g'
            && (i == 0 || !word(chars[i - 1]))
            && chars.get(i + 1) == Some(&'h')
            && chars.get(i + 2).is_some_and(|c| "pousr".contains(*c))
            && chars.get(i + 3) == Some(&'_')
            && chars.get(i + 4).is_some_and(body);
        if starts {
            i += 4;
            while chars.get(i).is_some_and(body) {
                i += 1;
            }
            out.push_str("[REDACTED]");
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}
/// Python's `repr` of a string, as far as it matters for finding paths:
/// the quote, and escapes for backslashes, controls and other whitespace.
fn quoted(s: &str, out: &mut String) {
    let quote = if s.contains('\'') && !s.contains('"') {
        '"'
    } else {
        '\''
    };
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c)
            }
            c if c != ' ' && (c.is_control() || space(c)) => match c as u32 {
                n @ 0..=0xff => out.push_str(&format!("\\x{n:02x}")),
                n @ 0x100..=0xffff => out.push_str(&format!("\\u{n:04x}")),
                n => out.push_str(&format!("\\U{n:08x}")),
            },
            c => out.push(c),
        }
    }
    out.push(quote);
}
/// Python's `str` of tool arguments: `{'path': '/a', 'n': 2}`.
fn repr(v: &Value, out: &mut String) {
    match v {
        Value::Null => out.push_str("None"),
        Value::Bool(true) => out.push_str("True"),
        Value::Bool(false) => out.push_str("False"),
        Value::Number(n) => out.push_str(&n.to_string()),
        Value::String(s) => quoted(s, out),
        Value::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                repr(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (i, (key, item)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                quoted(key, out);
                out.push_str(": ");
                repr(item, out);
            }
            out.push('}');
        }
    }
}
/// `_message_text`: the text blocks, and for an answer each tool call as
/// its name followed by its arguments.
fn raw(m: &Message) -> String {
    match m.role.as_str() {
        "user" | "toolResult" => m.text(),
        "assistant" => match m.fields.get("content") {
            Some(Value::Array(blocks)) => {
                let mut out = String::new();
                for block in blocks {
                    if block["type"] == "text" {
                        out.push_str(block["text"].as_str().unwrap_or(""));
                    } else if block["type"] == "toolCall" {
                        out.push_str(block["name"].as_str().unwrap_or(""));
                        repr(&block["arguments"], &mut out);
                    }
                }
                out
            }
            _ => m.text(),
        },
        _ => String::new(),
    }
}
/// `_compact_fallback_turn`: one message on one line of at most 700
/// characters.
fn turn(m: &Message) -> String {
    let text = tokens(&sanitize(&raw(m)));
    let line = text
        .split(space)
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    clip(&line, TURN_MAX)
}
/// `_dedupe_append`.
fn dedupe(items: &mut Vec<String>, value: &str, limit: usize) {
    let value = strip(value);
    if !value.is_empty() && !items.iter().any(|item| item == value) && items.len() < limit {
        items.push(value.to_owned());
    }
}
/// `_collect_path_mentions`: `(?:/|~/?|[A-Za-z]:\\)[^\s`'")\]}<>]+`, each
/// without trailing `.,:;`.
fn mentions(text: &str, files: &mut Vec<String>) {
    let ends = |c: char| space(c) || matches!(c, '`' | '\'' | '"' | ')' | ']' | '}' | '<' | '>');
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let lead = match chars[i] {
            '/' | '~' => 1,
            c if c.is_ascii_alphabetic()
                && chars.get(i + 1) == Some(&':')
                && chars.get(i + 2) == Some(&'\\') =>
            {
                3
            }
            _ => 0,
        };
        let mut end = i + lead;
        while lead > 0 && chars.get(end).is_some_and(|c| !ends(*c)) {
            end += 1;
        }
        if lead == 0 || end == i + lead {
            i += 1;
            continue;
        }
        let found: String = chars[i..end].iter().collect();
        dedupe(files, found.trim_end_matches(['.', ',', ':', ';']), 12);
        i = end;
    }
}
/// `_fallback_tool_path`: `arguments.get("path") or arguments.get("file_path")`.
fn tool_path(arguments: &Value) -> &str {
    let truthy = |v: &&Value| match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(fields) => !fields.is_empty(),
    };
    arguments
        .get("path")
        .filter(truthy)
        .or_else(|| arguments.get("file_path"))
        .and_then(Value::as_str)
        .unwrap_or("")
}
/// `_fallback_bullets`.
fn bullets(items: &[String], limit: usize) -> String {
    let mut unique: Vec<&str> = vec![];
    for item in items {
        let item = strip(item);
        if !item.is_empty() && !unique.contains(&item) {
            unique.push(item);
        }
        if unique.len() >= limit {
            break;
        }
    }
    if unique.is_empty() {
        return "None.".into();
    }
    unique
        .iter()
        .map(|item| format!("- {item}"))
        .collect::<Vec<_>>()
        .join("\n")
}
/// `\b(error|failed|exception|traceback|timeout|timed out|fatal)\b`, any case.
fn blocked(text: &str) -> bool {
    let lower = text.to_lowercase();
    [
        "error",
        "failed",
        "exception",
        "traceback",
        "timeout",
        "timed out",
        "fatal",
    ]
    .iter()
    .any(|sign| {
        lower.match_indices(sign).any(|(i, _)| {
            !lower[..i].chars().next_back().is_some_and(word)
                && !lower[i + sign.len()..].chars().next().is_some_and(word)
        })
    })
}
/// `_research_receipt_summary`: the IDs and states of a research result.
pub(super) fn receipts(text: &str) -> Option<String> {
    const KEYS: [&str; 4] = ["discovery_id", "candidate_id", "run_id", "state"];
    const STATES: [&str; 9] = [
        "queued",
        "running",
        "paused",
        "pending",
        "succeeded",
        "completed",
        "partial",
        "failed",
        "cancelled",
    ];
    fn fits(slot: usize, s: &str) -> bool {
        match ["discovery-", "candidate-", "run-"].get(slot) {
            Some(prefix) => s.strip_prefix(prefix).is_some_and(|hex| {
                hex.len() == 32 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
            }),
            None => STATES.contains(&s),
        }
    }
    fn visit(v: &Value, found: &mut [Vec<String>; 4]) {
        match v {
            Value::Object(fields) => {
                for (key, item) in fields {
                    let slot = KEYS.iter().position(|k| k == key);
                    if let (Some(slot), Some(s)) = (slot, item.as_str())
                        && fits(slot, s)
                        && !found[slot].iter().any(|f| f == s)
                        && found[slot].len() < 20
                    {
                        found[slot].push(s.to_owned());
                    }
                    if item.is_object() || item.is_array() {
                        visit(item, found);
                    }
                }
            }
            Value::Array(items) => items.iter().take(20).for_each(|item| visit(item, found)),
            _ => {}
        }
    }
    let document: Value = serde_json::from_str(text).ok()?;
    if !document.is_object() && !document.is_array() {
        return None;
    }
    let mut found: [Vec<String>; 4] = Default::default();
    visit(&document, &mut found);
    let fields: Vec<String> = ["discovery IDs", "candidate IDs", "run IDs", "states"]
        .iter()
        .zip(&found)
        .filter(|(_, values)| !values.is_empty())
        .map(|(label, values)| format!("{label}: {}", values.join(", ")))
        .collect();
    (!fields.is_empty()).then(|| {
        format!(
            "[research] durable receipt metadata — {}",
            fields.join("; ")
        )
    })
}
/// `_summarize_tool_result` on the one-line text of a result.
fn tool_result(m: &Message, text: &str) -> String {
    super::prune::elided(field(m, "tool_name"), text)
}
/// `_truncate_fallback_summary`: at most 8,000 characters, the middle cut.
fn truncate(summary: &str) -> String {
    let len = summary.chars().count();
    if len <= SUMMARY_MAX {
        return summary.to_owned();
    }
    let marker = "\n...[fallback summary middle truncated]...\n";
    let keep = SUMMARY_MAX - SUMMARY_TAIL - marker.chars().count();
    let tail = summary
        .char_indices()
        .nth(len - SUMMARY_TAIL)
        .map_or("", |(i, _)| &summary[i..]);
    format!(
        "{}{marker}{}",
        head(summary, keep).trim_end_matches(space),
        tail.trim_start_matches(space)
    )
}
/// The template with each `{name}` replaced once, in one pass, so that a
/// value which holds a name is left as it is.
fn fill(values: &[(&str, &str)]) -> String {
    let mut out = String::new();
    let mut rest = TEMPLATE;
    while let Some(open) = rest.find('{') {
        out.push_str(&rest[..open]);
        let close = open + rest[open..].find('}').unwrap_or(rest.len() - open - 1);
        let name = &rest[open + 1..close];
        match values.iter().find(|(key, _)| *key == name) {
            Some((_, value)) => out.push_str(value),
            None => out.push_str(&rest[open..=close]),
        }
        rest = &rest[close + 1..];
    }
    out + rest
}

/// `_static_fallback_summary`, with the focus of `_fallback_summary_text`:
/// `kept` is the tail the compaction keeps, `reason` why no model wrote the
/// summary.
pub(super) fn summary(middle: &[Message], kept: &[Message], reason: Option<&str>) -> String {
    let middle = provider_history(middle);
    let (mut asks, mut actions, mut results) = (vec![], vec![], vec![]);
    let (mut relevant, mut read, mut modified) = (vec![], vec![], vec![]);
    let (mut blockers, mut turns): (Vec<String>, Vec<String>) = (vec![], vec![]);
    let mut arguments: HashMap<&str, String> = HashMap::new();
    for m in middle.iter().filter(|m| m.role == "assistant") {
        for call in calls(m) {
            let given = &call["arguments"];
            let mut text = String::new();
            if given.as_object().is_some_and(|fields| !fields.is_empty()) {
                repr(given, &mut text);
            }
            arguments.insert(call["id"].as_str().unwrap_or(""), text);
            match call["name"].as_str() {
                Some("read") => dedupe(&mut read, tool_path(given), 12),
                Some("write" | "edit") => dedupe(&mut modified, tool_path(given), 12),
                _ => {}
            }
            for value in given
                .as_object()
                .into_iter()
                .flat_map(|fields| fields.values())
            {
                if let Some(s) = value.as_str() {
                    mentions(s, &mut relevant);
                }
            }
        }
    }
    for m in &middle {
        let text = turn(m);
        mentions(&text, &mut relevant);
        let mut shown = text.clone();
        match m.role.as_str() {
            "assistant" => {
                let names: Vec<&str> = calls(m)
                    .take(6)
                    .map(|call| call["name"].as_str().unwrap_or(""))
                    .collect();
                if !names.is_empty() {
                    let names = names.join(", ");
                    actions.push(format!("Called tool(s): {names}"));
                    shown = format!("tool calls: {names}");
                } else if !text.is_empty() {
                    actions.push(text.clone());
                }
            }
            "toolResult" => {
                results.push(tool_result(m, &text));
                let given = arguments.get(field(m, "tool_call_id"));
                mentions(given.map_or("", String::as_str), &mut relevant);
                if blocked(&text) {
                    blockers.push(head(&text, 500).to_owned());
                }
            }
            "user" if !text.is_empty() => asks.push(text.clone()),
            _ => {}
        }
        // `_remember_fallback_turn`: the last eight.
        let shown = strip(&shown);
        if !shown.is_empty() {
            turns.push(format!("{}: {shown}", m.role.to_uppercase()));
            if turns.len() > 8 {
                turns.remove(0);
            }
        }
    }
    let completed: Vec<String> = actions
        .iter()
        .chain(&results)
        .take(12)
        .enumerate()
        .map(|(i, item)| format!("{}. {item}", i + 1))
        .collect();
    let completed = if completed.is_empty() {
        "None recoverable from compacted turns.".to_owned()
    } else {
        completed.join("\n")
    };
    // The newest kept message of the user that has text.
    let focus = provider_history(kept)
        .iter()
        .rev()
        .filter(|m| m.role == "user")
        .map(raw)
        .find(|text| !strip(text).is_empty() && !text.starts_with(super::PREFIX))
        .map(|text| sanitize(&text))
        .map(|text| strip(&text).to_owned())
        .filter(|text| !text.is_empty())
        .map_or_else(
            || "Use the newest retained user message after this summary.".to_owned(),
            |text| format!("Newest retained user focus: {text}"),
        );
    let reason = reason
        .filter(|reason| !reason.is_empty())
        .map(|reason| format!(" Summary failure reason: {reason}."))
        .unwrap_or_default();
    let ask = asks
        .last()
        .map_or("Unknown from deterministic fallback.", String::as_str);
    let (modified, read) = (bullets(&modified, 12), bullets(&read, 12));
    let (blockers, relevant) = (bullets(&blockers, 5), bullets(&relevant, 12));
    let (turns, count) = (bullets(&turns, 8), middle.len().to_string());
    let body = fill(&[
        ("ask", ask),
        ("completed", completed.as_str()),
        ("modified", modified.as_str()),
        ("read", read.as_str()),
        ("blockers", blockers.as_str()),
        ("relevant", relevant.as_str()),
        ("focus", focus.as_str()),
        ("turns", turns.as_str()),
        ("count", count.as_str()),
        ("reason", reason.as_str()),
    ]);
    clean(&truncate(&clean(&scrub(strip(&body)))))
}

/// What is carried on from the summary this one replaces, at most 2,000
/// characters, newest first. Python carries nothing (an approved difference).
///
/// A summary a model wrote is carried from its start. A fallback summary is
/// carried as its dropped turns, newest first and at most 800 characters,
/// followed by what it carried itself. The section therefore never holds a
/// section of its own, and never grows: the oldest text falls off the end.
pub(super) fn carried(previous: &str) -> Option<String> {
    if !CARRY_PREVIOUS {
        return None;
    }
    // File tags are written again from the new summary's own lists.
    let mut text = previous.to_owned();
    for tag in ["read-files", "modified-files"] {
        let (open, close) = (format!("<{tag}>"), format!("</{tag}>"));
        while let Some(start) = text.find(&open)
            && let Some(len) = text[start..].find(&close)
        {
            text.replace_range(start..start + len + close.len(), "");
        }
    }
    let text = match text.split_once(CRITICAL) {
        Some((before, after)) => {
            let turns = before
                .rsplit_once(TURNS_HEADING)
                .map_or("", |(_, turns)| turns);
            let newest: Vec<&str> = turns
                .lines()
                .rev()
                .filter(|line| *line != "None.")
                .collect();
            let older = after
                .split_once(&format!("\n\n{CARRIED_HEADING}\n"))
                .map_or("", |(_, older)| strip(older));
            match (newest.is_empty(), older.is_empty()) {
                (_, true) => newest.join("\n"),
                (true, false) => older.to_owned(),
                (false, false) => {
                    format!("{}\n{older}", clip(&newest.join("\n"), CARRIED_TURNS_MAX))
                }
            }
        }
        None => text,
    };
    // A summary that holds the heading itself must not look like a section.
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| line.trim() != CARRIED_HEADING)
        .collect();
    let text = clip(strip(&clean(&lines.join("\n"))), CARRIED_MAX);
    (!text.is_empty()).then_some(text)
}
/// The section [`carried`] text is written under, after the Python text.
pub(super) fn section(previous: &str) -> String {
    carried(previous)
        .map(|text| format!("\n\n{CARRIED_HEADING}\n{text}"))
        .unwrap_or_default()
}

/// Auth and network failures keep the chat as it is; any other failure
/// writes the fallback summary (`compressor.py:128-166`, `:2016-2024`).
/// Python also reads the status of the exception: here the status arrives in
/// the text, as `HTTP 401` or `HTTP 403`.
pub(super) fn keeps_chat(error: &str) -> bool {
    let text = error.to_lowercase();
    let holds = |signs: &[&str]| signs.iter().any(|sign| text.contains(sign));
    let status = ["http 401", "http 403"].iter().any(|sign| {
        text.match_indices(sign)
            .any(|(i, _)| !text[i + sign.len()..].starts_with(|c: char| c.is_ascii_digit()))
    });
    status
        || holds(&[
            "invalid api key",
            "invalid x-api-key",
            "unauthorized",
            "authentication failed",
            "authentication error",
            "permission denied",
        ])
        || text.contains("api key") && holds(&["invalid", "blocked", "expired"])
        || holds(&[
            "connection refused",
            "name or service not known",
            "no route to host",
            "network is unreachable",
            "timed out",
            "connection reset",
            "incomplete chunked read",
            "peer closed connection",
            "response ended prematurely",
            "unexpected eof",
            "remoteprotocolerror",
            "localprotocolerror",
        ])
        // Python names the class by the exception's type too. This
        // program's clients report a failed transfer in these words
        // (`waing-host/src/openai.rs`, `openai/anthropic.rs`,
        // `openai/replay.rs`, `openai/transport.rs`, `openai/stream.rs`).
        || holds(&[
            "transfer interrupted",
            "connection failed",
            "http initialization failed",
            "stream truncated",
        ])
}
/// `_compact_error_text`: at most 220 characters.
pub(super) fn error_text(error: &str) -> String {
    let text = strip(error);
    if text.chars().count() > 220 {
        format!("{}...", head(text, 217).trim_end_matches(space))
    } else {
        text.to_owned()
    }
}
