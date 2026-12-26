//! Manual generational checkpoints (deep_compaction_command.py).
use super::*;
use std::collections::{BTreeSet, HashSet};

/// The command reports the precise reason while the ordinary generator
/// exposes only the failure class.
#[derive(Debug)]
pub struct DeepFailure {
    pub failure: Failure,
    pub warning: Option<String>,
}

impl From<Failure> for DeepFailure {
    fn from(failure: Failure) -> Self {
        let warning = match &failure {
            Failure::Unavailable(error) | Failure::Access(error) => {
                Some(clean(&fallback::error_text(error)))
            }
            _ => None,
        };
        Self { failure, warning }
    }
}

impl DeepFailure {
    pub(super) fn rejected(failure: Failure, reason: &str) -> Self {
        Self {
            failure,
            warning: Some(reason.into()),
        }
    }
}

/// Apply the same source boundary to generation and recovery without
/// copying the transcript or requiring journal IDs on replay.
pub(super) fn boundary<'a>(
    rows: impl DoubleEndedIterator<Item = &'a Message> + ExactSizeIterator + Clone,
) -> Result<(), DeepFailure> {
    if rows.len() == 1
        && let Some(only) = rows.clone().next()
        && only.role == "compactionSummary"
        && tokens(field(only, "summary")) <= 2048
    {
        return Err(Failure::InsufficientReduction.into());
    }
    let visible = rows.filter(|m| matches!(m.role.as_str(), "user" | "assistant" | "toolResult"));
    let Some(last) = visible.clone().next_back() else {
        return Ok(());
    };
    let refuse = |reason| DeepFailure::rejected(Failure::UnsafeBoundary, reason);
    match last.role.as_str() {
        "user" => return Err(refuse("unanswered_user")),
        "toolResult" => return Err(refuse("unfinished_tool_turn")),
        _ => match stop(last) {
            "stop" => (),
            "aborted" => return Err(refuse("aborted_assistant")),
            "error" => return Err(refuse("errored_assistant")),
            "toolUse" => return Err(refuse("unmatched_tool_call")),
            _ => return Err(refuse("unfinished_turn")),
        },
    }
    let results: HashSet<_> = visible
        .clone()
        .filter(|m| m.role == "toolResult")
        .map(|m| field(m, "tool_call_id"))
        .collect();
    if visible
        .filter(|m| m.role == "assistant")
        .flat_map(calls)
        .any(|call| !call["id"].as_str().is_some_and(|id| results.contains(id)))
    {
        return Err(refuse("unmatched_tool_call"));
    }
    Ok(())
}

// The raw JSON is local to this encoder. Offsets are byte indices into that
// buffer, but both cuts and the omitted count use Python character units.
#[derive(Default)]
struct Arguments {
    raw: String,
    masks: Vec<(std::ops::Range<usize>, String)>,
}

impl Arguments {
    fn string(&mut self, text: &str) {
        let start = self.raw.len();
        self.raw.push_str(&serde_json::to_string(text).unwrap());
        let masked = clean(text);
        if masked != text {
            self.masks.push((
                start..self.raw.len(),
                serde_json::to_string(&masked).unwrap(),
            ));
        }
    }

    // Python json.dumps(..., ensure_ascii=False, sort_keys=True) uses
    // spaced separators even inside nested arrays and objects.
    fn encode(&mut self, value: &Value) {
        match value {
            Value::Object(fields) => {
                self.raw.push('{');
                for (index, (key, child)) in fields.iter().enumerate() {
                    if index != 0 {
                        self.raw.push_str(", ");
                    }
                    self.string(key);
                    self.raw.push_str(": ");
                    let start = self.raw.len();
                    let prior = self.masks.len();
                    self.encode(child);
                    if !crate::contracts::values::safe_field(key, child) {
                        // A sensitive parent covers its entire subtree.
                        self.masks.truncate(prior);
                        self.masks
                            .push((start..self.raw.len(), r#""[REDACTED]""#.into()));
                    }
                }
                self.raw.push('}');
            }
            Value::Array(items) => {
                self.raw.push('[');
                for (index, child) in items.iter().enumerate() {
                    if index != 0 {
                        self.raw.push_str(", ");
                    }
                    self.encode(child);
                }
                self.raw.push(']');
            }
            Value::String(text) => self.string(text),
            Value::Number(n) if n.is_f64() => {
                let text = format!("{:?}", n.as_f64().unwrap());
                if let Some((base, exponent)) = text.split_once('e') {
                    self.raw
                        .push_str(&format!("{base}e{:+03}", exponent.parse::<i32>().unwrap()));
                } else {
                    self.raw.push_str(&text);
                }
            }
            _ => self.raw.push_str(&serde_json::to_string(value).unwrap()),
        }
    }

    fn retained(&self, start: usize, end: usize) -> String {
        let mut out = String::new();
        let mut cursor = start;
        for (range, masked) in &self.masks {
            if range.end <= start {
                continue;
            }
            if range.start >= end {
                break;
            }
            out.push_str(&self.raw[cursor..range.start.max(start)]);
            // e1063: an incomplete field cannot be recognized reliably by
            // the final text masker. Mask its intersection on each side.
            if range.start < start || range.end > end {
                out.push_str("[REDACTED]");
            } else {
                out.push_str(masked);
            }
            cursor = range.end.min(end);
        }
        out.push_str(&self.raw[cursor..end]);
        out
    }

    fn render(value: &Value) -> String {
        let mut args = Self::default();
        args.encode(&crate::contracts::sorted(value));
        let len = args.raw.chars().count();
        if len <= 1000 {
            return args.retained(0, args.raw.len());
        }
        let head = args.raw.char_indices().nth(700).unwrap().0;
        let tail = args.raw.char_indices().nth_back(199).unwrap().0;
        format!(
            "{}\n...[tool arguments compacted: {} chars omitted]...\n{}",
            args.retained(0, head),
            len - 900,
            args.retained(tail, args.raw.len())
        )
    }
}

/// Select evidence by typed role and block before applying each field's
/// limit. Message::text already excludes thinking blocks and signatures.
/// Literal tags inside text are evidence, including examples supplied by users.
pub(super) fn source(messages: &[Message]) -> String {
    let mut records = Vec::new();
    for m in messages {
        let content = |label| bounded(&m.text(), 4000, 3000, 800, label);
        let record = match m.role.as_str() {
            "compactionSummary" => format!("[PREVIOUS CHECKPOINT]\n{}", field(m, "summary")),
            "branchSummary" => format!("[BRANCH CHECKPOINT]\n{}", field(m, "summary")),
            "user" => format!("[USER]\n{}", content("user content")),
            "custom" => format!("[CUSTOM CONTEXT]\n{}", content("custom context")),
            "assistant" => {
                let mut body = format!("[ASSISTANT]\n{}", content("assistant content"));
                for (index, call) in calls(m).enumerate() {
                    if index == 0 {
                        body.push_str("\n[TOOL CALLS]");
                    }
                    let name = call["name"].as_str().unwrap_or("");
                    let args = Arguments::render(&call["arguments"]);
                    body.push_str(&format!("\n{name}({args})"));
                }
                body
            }
            "toolResult" => format!(
                "[TOOL RESULT {} {}]\n{}",
                field(m, "tool_name"),
                field(m, "tool_call_id"),
                bounded(&m.text(), 2000, 1400, 500, "tool output")
            ),
            "bashExecution" => {
                let shell = format!("$ {}\n{}", field(m, "command"), field(m, "output"));
                format!(
                    "[USER SHELL EXECUTION]\n{}",
                    bounded(&shell, 2000, 1400, 500, "shell output")
                )
            }
            _ => continue,
        };
        records.push(record);
    }
    records.join("\n\n")
}

pub(super) fn candidate(body: &str, limit: usize) -> Result<String, &'static str> {
    if let Some(reason) = validation(body, limit) {
        return Err(reason);
    }
    // File tags are replaced with recorded evidence. Removing them must
    // leave a body that will still validate when the checkpoint reopens.
    let retained = strip_tags(body);
    if dangling_tag(&retained) {
        return Err("invalid_structure");
    }
    if retained != body
        && let Some(reason) = validation(retained.trim(), limit)
    {
        return Err(reason);
    }
    Ok(retained)
}

// A dangling opening tag would consume the real file list on the next read.
pub(super) fn dangling_tag(body: &str) -> bool {
    ["<read-files>", "</read-files>", "<modified-files>", "</modified-files>"]
        .iter()
        .any(|tag| body.contains(tag))
}

pub(super) fn validation(body: &str, limit: usize) -> Option<&'static str> {
    if visible(body).trim() != body {
        return Some("reasoning_present");
    }
    if body != clean(body) {
        return Some("secret_present");
    }
    if body.contains(PREFIX) || body.contains(END) {
        return Some("wrapper_present");
    }
    if !body
        .lines()
        .filter(|l| l.starts_with("## "))
        .map(str::trim)
        .eq(HEADINGS.lines())
    {
        return Some("invalid_structure");
    }
    (tokens(body) > limit).then_some("over_budget")
}

pub(super) fn strip_tags(body: &str) -> String {
    let mut rest = body;
    let mut out = String::new();
    while let Some((start, tag)) = ["read-files", "modified-files"]
        .into_iter()
        .filter_map(|tag| rest.find(&format!("<{tag}>")).map(|at| (at, tag)))
        .min()
    {
        out.push_str(&rest[..start]);
        let open = start + tag.len() + 2;
        rest = &rest[open..];
        if let Some((_, after)) = rest.split_once(&format!("</{tag}>")) {
            rest = after;
        } else {
            out.push_str(&format!("<{tag}>"));
        }
    }
    out.push_str(rest);
    let mut newlines = 0;
    out.trim_end()
        .chars()
        .filter(|&ch| {
            newlines = if ch == '\n' { newlines + 1 } else { 0 };
            newlines <= 2
        })
        .collect()
}

fn mutations(command: &str) -> BTreeSet<String> {
    let words = crate::shell_words::shell_words(command).unwrap_or_default();
    let mut paths = BTreeSet::new();
    let separator = |s: &str| matches!(s, "|" | "||" | "&&" | ";");
    let sink = |s: &str| matches!(s, "/dev/null" | "/dev/stdout" | "/dev/stderr" | "-");
    fn redirect<'a>(word: &'a str, next: &'a str) -> Option<&'a str> {
        if matches!(word, ">" | ">>" | "1>" | "1>>" | "&>") {
            return (!next.is_empty() && !matches!(next, "|" | "||" | "&&" | ";")).then_some(next);
        }
        ["1>>", "1>", ">>", ">", "&>"]
            .into_iter()
            .find_map(|p| word.strip_prefix(p).filter(|s| !s.is_empty()))
    }
    for (i, word) in words.iter().enumerate() {
        if let Some(path) = redirect(word, words.get(i + 1).map_or("", String::as_str)) {
            if !sink(path) {
                paths.insert(path.to_owned());
            }
        } else if word == "tee" {
            for candidate in &words[i + 1..] {
                if separator(candidate) {
                    break;
                }
                if !candidate.starts_with('-')
                    && redirect(candidate, "").is_none()
                    && !sink(candidate)
                {
                    paths.insert(candidate.clone());
                    break;
                }
            }
        }
    }
    paths
}

pub(super) fn inventory(messages: &[Message]) -> (Vec<String>, Vec<String>) {
    fn add(paths: &mut Vec<String>, path: &str, limit: usize) {
        if safe_path(path) && !paths.iter().any(|s| s == path) {
            paths.push(path.to_owned());
            if paths.len() > limit {
                paths.remove(0);
            }
        }
    }
    let (mut reads, mut modified) = (vec![], vec![]);
    for call in messages
        .iter()
        .filter(|m| m.role == "assistant")
        .flat_map(calls)
    {
        let args = &call["arguments"];
        let path = args["path"].as_str().unwrap_or("");
        match call["name"].as_str() {
            Some("bash") => {
                for p in mutations(args["command"].as_str().unwrap_or("")) {
                    add(&mut modified, &p, 32);
                }
            }
            Some("read") => add(&mut reads, path, 16),
            Some("write" | "edit") => add(&mut modified, path, 32),
            _ => (),
        }
    }
    reads.retain(|p| !modified.contains(p));
    (reads, modified)
}

pub(super) fn sufficient_savings(before: usize, handoff: usize) -> bool {
    before.saturating_sub(handoff) >= 256.max(before / 20)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn minimum_wrapped_savings_is_inclusive() {
        for (before, minimum) in [(3_000, 256), (20_000, 1_000), (20_019, 1_000)] {
            assert!(!super::sufficient_savings(before, before - minimum + 1));
            assert!(super::sufficient_savings(before, before - minimum));
            assert!(!super::sufficient_savings(before, before + 1));
        }
    }

    #[test]
    #[cfg(unix)]
    fn deep_recovery_checks_the_wrapped_count_and_the_exact_legacy_count() {
        let source: Vec<Message> = serde_json::from_value(json!([
            {"role":"user","content":"x".repeat(2999 * 4)},
            {"role":"assistant","content":"done"}
        ]))
        .unwrap();
        let body = format!("{HEADINGS}\nDone.");
        let wrapped = tokens(&format!("{PREFIX}\n{body}\n\n{END}"));
        // Replacing a leading file list can leave whitespace in the saved summary.
        let summary = format!("\n  \n{body}");
        let legacy = tokens(&format!("{PREFIX}\n{summary}\n\n{END}"));
        assert_eq!(legacy, wrapped + 1);
        for (count, accepted) in [
            (legacy, true),
            (legacy + 1, false),
            (wrapped - 1, false),
            (wrapped, true),
        ] {
            let cut = json!({
                "summary":summary,"tokensBefore":3000,
                "details":{"repairCount":0,"targetTokens":2048,"handoffTokens":count,
                           "readFiles":[],"modifiedFiles":[]}
            });
            assert_eq!(valid_deep_checkpoint(&cut, &source), accepted, "{count}");
        }
    }

    #[test]
    fn verified_inventory_limits_and_precedence() {
        let mut blocks = Vec::new();
        for (name, count) in [("read", 17), ("write", 33)] {
            for index in 0..count {
                let path = format!("{name}-{index}");
                blocks.push(serde_json::json!({"type":"toolCall","name":name,"id":path,"arguments":{"path":path}}));
            }
        }
        let message = |blocks: &[Value]| -> Message {
            serde_json::from_value(serde_json::json!({"role":"assistant","content":blocks}))
                .unwrap()
        };
        let (reads, writes) = inventory(&[message(&blocks)]);
        assert_eq!(
            reads,
            (1..=16).map(|i| format!("read-{i}")).collect::<Vec<_>>()
        );
        assert_eq!(
            writes,
            (1..=32).map(|i| format!("write-{i}")).collect::<Vec<_>>()
        );
        blocks.push(serde_json::json!({"type":"toolCall","name":"edit","id":"edit","arguments":{"path":"read-16"}}));
        let (reads, writes) = inventory(&[message(&blocks)]);
        assert_eq!(reads.len(), 15);
        assert!(!reads.iter().any(|p| p == "read-16"));
        assert_eq!(writes.len(), 32);
        assert_eq!(writes.last().unwrap(), "read-16");
    }
}
