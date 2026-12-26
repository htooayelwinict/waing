//! PTY parity with the Python reference. The cases and the events recorded from
//! `ProcessSessionService` live in `parity_pty_reference/`; `record.py` there
//! regenerates `expected.json`. Each case runs the same script in /bin/bash on a
//! 24x80 terminal, applies the same steps and must end with the same output,
//! state and exit code.
#![cfg(unix)]
use serde_json::Value;
use std::{
    fs::File,
    path::Path,
    time::{Duration, Instant},
};
use waing_host::processes::*;

const ID: &str = "proc_0123456789abcdef0123456789abcdef";
fn owner() -> Owner {
    Owner {
        app: "parity".into(),
        workspace: "/workspace".into(),
        origin: Origin::Agent,
    }
}

fn load(name: &str) -> Value {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/parity_pty_reference")
        .join(name);
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

struct Job {
    process: Process<LocalTransport>,
    start: Instant,
}
impl Job {
    fn step(&mut self) -> State {
        std::thread::sleep(Duration::from_millis(2));
        let ms = self.start.elapsed().as_millis() as u64;
        self.process.advance(ms, false).unwrap()
    }
    fn text(&self) -> String {
        self.process.page(&owner(), 0, 51200).unwrap().to_owned()
    }
}

/// Python names the terminal states; its exit code is negative for a signal.
fn outcome(state: State) -> (&'static str, Option<i64>) {
    match state {
        State::Exited(code) => ("exited", Some(code.into())),
        State::TimedOut => ("timed_out", None),
        State::Terminated => ("terminated", None),
        State::Failed => ("failed", None),
        other => panic!("not terminal: {other:?}"),
    }
}

fn replay(case: &Value) -> (String, State) {
    let d = tempfile::tempdir().unwrap();
    let script = case["script"].as_str().unwrap();
    let child = LocalTransport::spawn(
        &File::open(d.path()).unwrap(),
        Path::new("/bin/bash"),
        &["--noprofile", "--norc", "-c", script],
        Some((24, 80)),
    )
    .unwrap();
    let timeout = case["timeout"].as_f64().map(|s| (s * 1000.0) as u64);
    let mut job = Job {
        process: Process::new(owner(), ID, child, 0, timeout, 1 << 20).unwrap(),
        start: Instant::now(),
    };
    for step in case["steps"].as_array().unwrap() {
        if let Some(wanted) = step["until"].as_str() {
            let end = Instant::now() + Duration::from_secs(5);
            while !job.text().contains(wanted) {
                assert!(Instant::now() < end, "missing {wanted:?}: {:?}", job.text());
                job.step();
            }
        } else if let Some(input) = step["input"].as_str() {
            assert_eq!(
                job.process.input(&owner(), input.as_bytes(), false),
                Ok(input.len())
            );
        } else if let Some(size) = step["resize"].as_array() {
            let (rows, cols) = (size[0].as_u64().unwrap(), size[1].as_u64().unwrap());
            job.process
                .resize(&owner(), rows as u16, cols as u16)
                .unwrap();
        } else if step["terminate"].as_bool() == Some(true) {
            let ms = job.start.elapsed().as_millis() as u64;
            job.process.stop(&owner(), Signal::Terminate, ms).unwrap();
        } else {
            panic!("unknown step {step}");
        }
    }
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let state = job.step();
        if matches!(
            state,
            State::Exited(_) | State::TimedOut | State::Terminated | State::Failed
        ) {
            return (job.text(), state);
        }
        assert!(Instant::now() < end, "stuck in {state:?}: {:?}", job.text());
    }
}

fn check(name: &str) {
    let cases = load("cases.json");
    let case = cases
        .as_array()
        .unwrap()
        .iter()
        .find(|case| case["name"] == name)
        .unwrap_or_else(|| panic!("no case {name}"));
    let expected = &load("expected.json")[name];
    let (text, state) = replay(case);
    assert_eq!(text, expected["output"].as_str().unwrap(), "{name}: output");
    let (state, code) = outcome(state);
    assert_eq!(state, expected["state"], "{name}: state");
    if let Some(code) = code {
        assert_eq!(Some(code), expected["exit_code"].as_i64(), "{name}: exit");
    }
}

#[test]
fn every_reference_case_is_replayed() {
    let cases = load("cases.json");
    let expected = load("expected.json");
    let names: Vec<_> = cases
        .as_array()
        .unwrap()
        .iter()
        .map(|case| case["name"].as_str().unwrap().to_owned())
        .collect();
    let mut recorded: Vec<_> = expected.as_object().unwrap().keys().cloned().collect();
    recorded.sort();
    let mut sorted = names.clone();
    sorted.sort();
    assert_eq!(sorted, recorded);
    let source = include_str!("parity_tools_pty.rs");
    for name in names {
        assert!(
            source.contains(&format!("fn {name}()")),
            "case {name} has no test"
        );
    }
}

#[test]
fn input_is_echoed_and_read_in_order() {
    check("input_is_echoed_and_read_in_order")
}
#[test]
fn control_sequences_are_removed_from_output() {
    check("control_sequences_are_removed_from_output")
}
#[test]
fn raw_bytes_reach_the_child_unchanged() {
    check("raw_bytes_reach_the_child_unchanged")
}
#[test]
fn interrupt_byte_is_delivered_by_the_terminal() {
    check("interrupt_byte_is_delivered_by_the_terminal")
}
#[test]
fn resize_reaches_the_child() {
    check("resize_reaches_the_child")
}
#[test]
fn timeout_stops_a_terminal_command() {
    check("timeout_stops_a_terminal_command")
}
#[test]
fn terminate_stops_a_terminal_command() {
    check("terminate_stops_a_terminal_command")
}
#[test]
fn multibyte_output_keeps_whole_characters() {
    check("multibyte_output_keeps_whole_characters")
}
