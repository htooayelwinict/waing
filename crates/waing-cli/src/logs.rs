//! `--event-trace` and `--conversation-log`: the two files a person can ask
//! a chat to keep, as Python writes them (`waing/coding_agent/eval_trace.py`).
//!
//! The trace has one event per line with the run's ID. The conversation log
//! has one row per turn: the prompt as typed, the answer, and how the turn
//! ended. Both files are private to the person and appended to. A line is
//! plain ASCII with the keys in Python's order.
//!
//! Written here: `tui_ready`, `turn_start`, `tool_end`, `turn_end` and
//! `shutdown`. The tool events of a turn are written when the turn ends, in
//! the order the tools ran.
use crate::compose::failed;
use serde_json::{Value, json};
use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use waing_host::cli::{Exit, Options};

pub(crate) struct Logs {
    trace: Option<PathBuf>,
    talk: Option<PathBuf>,
    /// Python's `run_id`: one for each start of the program.
    run: String,
    ready: AtomicBool,
    /// Every key this run was given, once the session knows them.
    secrets: Mutex<crate::compose::Secrets>,
}
/// One turn being logged.
pub(crate) struct Turn {
    id: String,
    prompt: String,
    started: Instant,
}

/// The file to append to: its folder made, the file private.
fn open(what: &str, path: &str) -> Result<PathBuf, Exit> {
    let named = |why: std::io::Error| failed(&format!("{what} {path}"), why);
    let path = match (path.strip_prefix("~/"), crate::compose::home()) {
        (Some(rest), Some(home)) => home.join(rest),
        _ => PathBuf::from(path),
    };
    let path = std::path::absolute(&path).map_err(named)?;
    if let Some(folder) = path.parent() {
        std::fs::create_dir_all(folder).map_err(named)?;
    }
    let file = append(&path).map_err(named)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600)).map_err(named)?;
    }
    drop(file);
    Ok(path)
}
fn append(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
/// Python's `json.dumps(..., ensure_ascii=True, separators=(",", ":"))` of an
/// object with these keys in this order.
fn line(pairs: &[(&str, Value)]) -> String {
    let mut out = String::from("{");
    for (at, (key, value)) in pairs.iter().enumerate() {
        if at > 0 {
            out.push(',');
        }
        out.push_str(&Value::from(*key).to_string());
        out.push(':');
        out.push_str(&value.to_string());
    }
    out.push_str("}\n");
    let mut ascii = String::with_capacity(out.len());
    let mut units = [0; 2];
    for c in out.chars() {
        if c.is_ascii() && c != '\u{7f}' {
            ascii.push(c);
        } else {
            for unit in c.encode_utf16(&mut units) {
                ascii.push_str(&format!("\\u{unit:04x}"));
            }
        }
    }
    ascii
}
/// Python's `SecretRedactor.redact_text`: anything shaped like a key or a
/// bearer token, then every key this run was given.
fn redact(text: &str, secrets: &[String]) -> String {
    const MARK: &str = "[REDACTED]";
    let chars: Vec<char> = text.chars().collect();
    let starts = |at: usize, word: &str| {
        let end = at + word.len();
        end <= chars.len() && chars[at..end].iter().zip(word.chars()).all(|(a, b)| a.eq_ignore_ascii_case(&b))
    };
    let (mut out, mut at) = (String::new(), 0);
    while at < chars.len() {
        if starts(at, "sk-") {
            let body = |c: &char| c.is_ascii_alphanumeric() || *c == '_' || *c == '-';
            let run = chars[at + 3..].iter().take_while(|c| body(c)).count();
            if run >= 8 {
                out.push_str(MARK);
                at += 3 + run;
                continue;
            }
        }
        if starts(at, "bearer") {
            let blanks = chars[at + 6..].iter().take_while(|c| c.is_whitespace()).count();
            let rest = &chars[at + 6 + blanks..];
            let token = rest.iter().take_while(|c| !c.is_whitespace()).count();
            if blanks > 0 && token > 0 {
                out.push_str(MARK);
                at += 6 + blanks + token;
                continue;
            }
        }
        out.push(chars[at]);
        at += 1;
    }
    let mut known: Vec<&String> = secrets.iter().filter(|s| s.len() >= 4).collect();
    known.sort_by_key(|s| std::cmp::Reverse(s.len()));
    known.iter().fold(out, |text, secret| text.replace(secret.as_str(), MARK))
}
/// A random lower-case hex string of `len` characters.
fn hex(len: usize) -> String {
    let mut bytes = [0; 16];
    // The ID only tells runs and turns apart; the clock does when the
    // system has no random bytes to give.
    if getrandom::fill(&mut bytes).is_err() {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        bytes = now.map(|d| d.as_nanos()).unwrap_or_default().to_be_bytes();
    }
    let mut text = format!("{:032x}", u128::from_be_bytes(bytes));
    text.truncate(len);
    text
}
/// The text of the turn's answer and how the turn ended (Python:
/// `app.py`, `_assistant_log_text` and the status of `run_turn`).
fn ending(last: Option<&Value>) -> (String, &'static str) {
    let Some(last) = last else {
        return (String::new(), "ok");
    };
    let text = match &last["content"] {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => {
            let texts = blocks.iter().filter(|b| b["type"] == "text");
            texts.filter_map(|b| b["text"].as_str()).collect()
        }
        _ => String::new(),
    };
    let mut parts: Vec<String> = vec![text.trim().to_owned()];
    parts.retain(|part| !part.is_empty());
    let why = last["error_message"].as_str().filter(|why| !why.is_empty());
    let status = match last["stop_reason"].as_str() {
        Some("error") => {
            parts.push(format!("Error: {}", why.unwrap_or("Unknown error")));
            "error"
        }
        Some("aborted") => {
            parts.push(why.unwrap_or("Operation aborted").to_owned());
            "aborted"
        }
        _ => "ok",
    };
    (parts.join("\n\n"), status)
}

impl Logs {
    /// Make both files now, so that a path that cannot be written stops the
    /// start instead of losing the log.
    pub(crate) fn open(o: &Options<'_>) -> Result<Self, Exit> {
        let flag = |name: &str| o.flags.iter().rev().find(|f| f.0 == name).and_then(|f| f.1);
        let file = |what: &str, name: &str| flag(name).map(|path| open(what, path)).transpose();
        Ok(Self {
            trace: file("the event trace", "--event-trace")?,
            talk: file("the conversation log", "--conversation-log")?,
            run: hex(32),
            ready: AtomicBool::new(false),
            secrets: Mutex::default(),
        })
    }
    /// The keys of the session being logged. Nothing that holds one is
    /// written to either file.
    pub(crate) fn guard(&self, secrets: crate::compose::Secrets) {
        *self.secrets.lock().unwrap_or_else(PoisonError::into_inner) = secrets;
    }
    /// The keys as they are now; they can change while the chat runs.
    fn known(&self) -> Vec<String> {
        let shared = self.secrets.lock().unwrap_or_else(PoisonError::into_inner);
        crate::compose::known(&shared)
    }
    /// Append one event. A log that can no longer be written is said once
    /// per event on stderr; the chat goes on.
    fn event(&self, kind: &str, fields: &[(&str, Value)]) {
        let Some(path) = &self.trace else { return };
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
        let now = now.map(|d| d.as_millis() as u64).unwrap_or_default();
        let mut pairs = vec![("event", json!(kind)), ("timestamp_ms", json!(now)), ("run_id", json!(self.run))];
        pairs.extend(fields.iter().cloned());
        let text = line(&pairs);
        // Python refuses an event that holds a key or something shaped
        // like one (`EvalTraceWriter.write`).
        if redact(&text, &self.known()) != text {
            eprintln!("Warning: a {kind} trace event was not written: it held secret material.");
            return;
        }
        write(path, &text);
    }
    /// The full-screen chat is on the terminal. Written once per run.
    pub(crate) fn ready(&self, provider: &str, model: &str, session: &str, file: Option<&Path>) {
        if self.ready.swap(true, Ordering::SeqCst) {
            return;
        }
        let file = file.map(|file| file.to_string_lossy().into_owned());
        let fields = [
            ("provider", json!(provider)),
            ("model", json!(model)),
            ("session_id", json!(session)),
            // Null for a chat that is not saved, as in Python.
            ("session_path", json!(file)),
        ];
        self.event("tui_ready", &fields);
    }
    /// The full-screen chat ended because the person left it.
    pub(crate) fn shutdown(&self) {
        if self.ready.load(Ordering::SeqCst) {
            self.event("shutdown", &[("status", json!("ok"))]);
        }
    }
    pub(crate) fn begin(&self, prompt: &str, provider: &str, model: &str) -> Turn {
        let turn = Turn {
            id: hex(12),
            prompt: prompt.to_owned(),
            started: Instant::now(),
        };
        let fields = [("turn_id", json!(turn.id)), ("provider", json!(provider)), ("model", json!(model))];
        self.event("turn_start", &fields);
        turn
    }
    /// The turn is over. `transcript` is what the run recorded for this turn
    /// (text a person sent while it ran is in it as further user messages),
    /// or None when the run itself failed.
    pub(crate) fn end(&self, turn: Turn, transcript: Option<&[Value]>) {
        let messages = transcript.unwrap_or_default();
        let secrets = self.known();
        let secrets = &secrets[..];
        let name = |id: &Value| {
            let blocks = messages.iter().filter_map(|m| m["content"].as_array()).flatten();
            let call = blocks.filter(|b| b["type"] == "toolCall").find(|b| &b["id"] == id);
            call.map(|b| b["name"].clone())
        };
        for result in messages.iter().filter(|m| m["role"] == "toolResult") {
            let id = &result["tool_call_id"];
            let tool = result["tool_name"].as_str().map(|n| json!(n)).or_else(|| name(id));
            let status = if result["is_error"] == true { "error" } else { "ok" };
            let fields = [
                ("tool_call_id", id.clone()),
                ("tool", tool.unwrap_or_else(|| json!(""))),
                ("status", json!(status)),
            ];
            self.event("tool_end", &fields);
        }
        let last = messages.iter().rev().find(|m| m["role"] == "assistant");
        let (response, status) = match transcript {
            Some(_) => ending(last),
            None => (String::new(), "error"),
        };
        if let Some(path) = &self.talk {
            let pairs = [
                ("turn_id", json!(turn.id)),
                ("prompt", json!(redact(&turn.prompt, secrets))),
                ("response", json!(redact(&response, secrets))),
                ("status", json!(status)),
            ];
            write(path, &line(&pairs));
        }
        let spent = turn.started.elapsed().as_millis() as u64;
        let fields = [("turn_id", json!(turn.id)), ("status", json!(status)), ("duration_ms", json!(spent))];
        self.event("turn_end", &fields);
    }
}
fn write(path: &Path, line: &str) {
    let done = append(path).and_then(|mut file| file.write_all(line.as_bytes()));
    if let Err(why) = done {
        eprintln!("Warning: {} could not be written: {why}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_line_is_ascii_with_its_keys_in_order() {
        let pairs = [("event", json!("e")), ("b", json!("caf\u{e9} \u{1f600}")), ("a", json!(["x", 1, null]))];
        assert_eq!(line(&pairs), "{\"event\":\"e\",\"b\":\"caf\\u00e9 \\ud83d\\ude00\",\"a\":[\"x\",1,null]}\n");
        assert_eq!(line(&[("k", json!("a\u{7f}\u{1}"))]), "{\"k\":\"a\\u007f\\u0001\"}\n");
    }
    #[test]
    fn keys_and_bearer_tokens_are_redacted_as_the_reference_does() {
        let secrets = ["abcd".to_owned(), "abcdefgh".to_owned(), "abc".to_owned()];
        let clean = |text: &str| redact(text, &secrets);
        assert_eq!(clean("use SK-abcdefgh_12 now"), "use [REDACTED] now");
        assert_eq!(clean("sk-short1"), "sk-short1");
        assert_eq!(clean("Authorization: bearer  tok.en next"), "Authorization: [REDACTED] next");
        assert_eq!(clean("bearer"), "bearer");
        // The longest given key first; one shorter than four is not a key.
        assert_eq!(clean("xabcdefghx abc"), "x[REDACTED]x abc");
    }
    /// Text sent while a turn runs is a user message inside it: the tools
    /// before it are still traced, an event that holds a key is not written,
    /// and the row has the turn's last answer without the key.
    #[test]
    fn a_turn_with_a_message_sent_while_it_ran_is_logged_whole() {
        let dir = tempfile::tempdir().unwrap();
        let (trace, talk) = (dir.path().join("e.jsonl"), dir.path().join("t.jsonl"));
        let logs = Logs {
            trace: Some(trace.clone()),
            talk: Some(talk.clone()),
            run: "r".into(),
            ready: AtomicBool::new(false),
            secrets: Mutex::default(),
        };
        let keys = vec!["synthetic-key-0123".to_owned()];
        logs.guard(std::sync::Arc::new(std::sync::RwLock::new(keys)));
        let turn = logs.begin("go synthetic-key-0123", "p", "m");
        let transcript = [
            json!({"role":"assistant","content":[{"type":"toolCall","id":"c1","name":"read"},{"type":"toolCall","id":"c2","name":"synthetic-key-0123"}]}),
            json!({"role":"toolResult","tool_call_id":"c1","is_error":false}),
            json!({"role":"toolResult","tool_call_id":"c2","is_error":true}),
            json!({"role":"user","content":"and hurry"}),
            json!({"role":"assistant","content":[{"type":"text","text":"done synthetic-key-0123"}],"stop_reason":"stop"}),
        ];
        logs.end(turn, Some(&transcript));
        let lines = |path: &Path| -> Vec<Value> {
            let text = std::fs::read_to_string(path).unwrap();
            assert!(!text.contains("synthetic-key-0123"), "{text}");
            text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
        };
        let events = lines(&trace);
        let kinds: Vec<_> = events.iter().map(|e| e["event"].as_str().unwrap()).collect();
        assert_eq!(kinds, ["turn_start", "tool_end", "turn_end"]);
        assert_eq!(events[1]["tool"], "read");
        let rows = lines(&talk);
        assert_eq!(rows[0]["prompt"], "go [REDACTED]");
        assert_eq!(rows[0]["response"], "done [REDACTED]");
        // A chat that is not saved has a null path.
        logs.ready("p", "m", "s", None);
        assert!(lines(&trace)[3]["session_path"].is_null());
    }
    #[test]
    fn the_answer_and_status_of_a_turn_follow_its_last_message() {
        let ok = json!({"role":"assistant","content":[{"type":"text","text":" OK "},{"type":"toolCall"}],"stop_reason":"stop"});
        assert_eq!(ending(Some(&ok)), ("OK".into(), "ok"));
        let failed = json!({"role":"assistant","content":[{"type":"text","text":"half"}],"stop_reason":"error","error_message":"no"});
        assert_eq!(ending(Some(&failed)), ("half\n\nError: no".into(), "error"));
        let stopped = json!({"role":"assistant","content":[],"stop_reason":"aborted"});
        assert_eq!(ending(Some(&stopped)), ("Operation aborted".into(), "aborted"));
        assert_eq!(ending(None), (String::new(), "ok"));
    }
}
