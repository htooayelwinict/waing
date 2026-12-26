//! Line-based plain and interactive sessions. The reference TUI reports a failed
//! turn and accepts the next prompt. Plain mode prints assistant text only.
use serde_json::{Value, json};
use std::{collections::VecDeque, sync::Mutex};
use waing_host::{
    automation::*,
    cli::{Mode, Options},
};

/// Each turn consumes one scripted reply. None is an executor failure.
struct Script(Mutex<VecDeque<Option<Value>>>);
impl Session for Script {
    fn bind(&self, _: &str, _: bool) {}
    fn dispose(&self) {}
    fn state(&self) -> Reply<SessionState> {
        Ok(SessionState {
            session_id: "s".into(),
            cwd: "/fixture".into(),
            provider: "local".into(),
            model: "echo".into(),
            thinking: "off".into(),
            count: 0,
        })
    }
    fn history(&self) -> Vec<Value> {
        vec![]
    }
    fn turn(&self, _: Turn, _: &Cancellation, _: &mut dyn FnMut(Value)) -> Reply<Vec<Value>> {
        let reply = self.0.lock().unwrap().pop_front().expect("unscripted turn");
        reply.map(|m| vec![m]).ok_or(SessionError)
    }
    fn set_model(&self, _: &str, _: &str) -> Reply<bool> {
        Ok(false)
    }
    fn set_thinking(&self, _: &str) -> Reply<String> {
        Err(SessionError)
    }
    fn compact(&self, _: Option<&str>, _: bool) -> Reply<Value> {
        Err(SessionError)
    }
}

fn reply(reason: &str, text: &str, error: Value) -> Option<Value> {
    let content = if text.is_empty() {
        json!([])
    } else {
        json!([{"type":"text","text":text}])
    };
    Some(json!({"role":"assistant","content":content,"stop_reason":reason,"error_message":error}))
}

fn run(mode: Mode, replies: Vec<Option<Value>>, input: &str) -> (std::io::Result<i32>, String) {
    let app = Script(Mutex::new(replies.into()));
    let mut out = vec![];
    let code = run_mode(
        &app,
        mode,
        "",
        &Options::default(),
        input.as_bytes(),
        &mut out,
    );
    assert!(
        app.0.lock().unwrap().is_empty(),
        "a scripted turn never ran"
    );
    (code, String::from_utf8(out).unwrap())
}

#[test]
fn a_failed_interactive_turn_accepts_the_next_prompt() {
    let replies = vec![None, reply("stop", "recovered", Value::Null)];
    let (code, out) = run(Mode::Interactive, replies, "first\nsecond\n/exit\n");
    assert_eq!(code.unwrap(), 0);
    assert_eq!(out, "Turn failed\nrecovered\n");
}

#[test]
fn interactive_turns_explain_why_they_stopped() {
    for (message, want) in [
        (reply("error", "", json!("bad key")), "Error: bad key\n"),
        (reply("error", "", Value::Null), "Error: Unknown error\n"),
        (
            reply("error", "partial", json!("lost")),
            "partial\nError: lost\n",
        ),
        (reply("aborted", "", Value::Null), "Operation aborted\n"),
        (
            reply("length", "cut", Value::Null),
            "cut\nResponse was truncated before completion.\n",
        ),
    ] {
        let (code, out) = run(Mode::Interactive, vec![message], "go\n/exit\n");
        assert_eq!((code.unwrap(), out.as_str()), (0, want));
    }
}

#[test]
fn plain_mode_prints_nothing_without_text() {
    let replies = vec![reply("error", "", json!("bad key"))];
    let (code, out) = run(Mode::Plain, replies, "go\n/exit\n");
    assert_eq!((code.unwrap(), out.as_str()), (0, "waing> waing> "));
}
