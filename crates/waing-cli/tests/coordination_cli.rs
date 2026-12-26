//! `waing coordination status|peek` through the real binary, against what
//! the Python reference printed for the same store file
//! (`coordination_reference/capture.py`, reference commit `0365b96b`).
use std::{
    path::{Path, PathBuf},
    process::{Command, Output},
};

const STORE: &[u8] = include_bytes!("coordination_reference/store.bin");
const CASES: &str = include_str!("coordination_reference/cases.json");
const UNAVAILABLE: &str = "{\"error\": \"coordination_record_unavailable\"}\n";

/// A private agent folder on a path without symbolic links.
fn agent(with_store: bool) -> (tempfile::TempDir, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let agent = root.path().canonicalize().unwrap().join("agent");
    std::fs::create_dir(&agent).unwrap();
    if with_store {
        std::fs::create_dir(agent.join("coordination")).unwrap();
        std::fs::write(agent.join("coordination/state.sqlite3"), STORE).unwrap();
    }
    (root, agent)
}

fn run(agent: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_waing"))
        .arg("coordination")
        .args(args)
        .env_clear()
        .env("WAING_CODING_AGENT_DIR", agent)
        .env("PATH", "")
        .current_dir(agent)
        .output()
        .unwrap()
}

fn text(out: &Output) -> (Option<i32>, String, String) {
    (
        out.status.code(),
        String::from_utf8(out.stdout.clone()).unwrap(),
        String::from_utf8(out.stderr.clone()).unwrap(),
    )
}

fn cases() -> Vec<(Vec<String>, i32, String)> {
    let cases: serde_json::Value = serde_json::from_str(CASES).unwrap();
    cases
        .as_array()
        .unwrap()
        .iter()
        .map(|case| {
            let argv = case["argv"]
                .as_array()
                .unwrap()
                .iter()
                .map(|a| a.as_str().unwrap().to_owned())
                .collect();
            (
                argv,
                case["code"].as_i64().unwrap() as i32,
                case["stdout"].as_str().unwrap().to_owned(),
            )
        })
        .collect()
}

#[test]
fn status_and_peek_print_what_the_reference_prints() {
    let (_root, agent) = agent(true);
    let cases = cases();
    assert_eq!(cases.len(), 13);
    for (argv, code, stdout) in cases {
        let args: Vec<&str> = argv.iter().map(String::as_str).collect();
        let out = run(&agent, &args);
        assert_eq!(text(&out), (Some(code), stdout, String::new()), "{argv:?}");
    }
}

#[test]
fn inspection_without_a_store_creates_nothing() {
    let (_root, agent) = agent(false);
    let out = run(&agent, &["status", "--run", "missing", "--json"]);
    assert_eq!(text(&out), (Some(1), UNAVAILABLE.into(), String::new()));
    assert_eq!(std::fs::read_dir(&agent).unwrap().count(), 0);
}

#[test]
fn inspection_leaves_the_store_file_unchanged() {
    let (_root, agent) = agent(true);
    let (_, run_id) = first_run();
    let out = run(&agent, &["status", "--run", &run_id]);
    assert_eq!(out.status.code(), Some(0));
    let file = agent.join("coordination/state.sqlite3");
    assert_eq!(std::fs::read(file).unwrap(), STORE);
}

/// The first reference case: a status call and its run.
fn first_run() -> (String, String) {
    let (argv, _, stdout) = cases().remove(0);
    assert_eq!(argv[..2], ["status", "--run"]);
    (stdout, argv[2].clone())
}

#[test]
fn a_store_in_write_ahead_mode_is_read() {
    let (_root, agent) = agent(true);
    let file = agent.join("coordination/state.sqlite3");
    let db = rusqlite::Connection::open(&file).unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
        .unwrap();
    assert_eq!(mode, "wal");
    // A row that exists only in the write-ahead log.
    db.execute("UPDATE runs SET state='paused'", []).unwrap();
    let (expected, run_id) = first_run();
    let out = run(&agent, &["status", "--run", &run_id]);
    drop(db);
    assert_eq!(
        text(&out),
        (
            Some(0),
            expected.replace("\"state\": \"running\"", "\"state\": \"paused\""),
            String::new()
        )
    );
}

#[cfg(unix)]
#[test]
fn a_store_behind_a_symbolic_link_is_refused() {
    let (root, agent) = agent(true);
    let link = root.path().canonicalize().unwrap().join("link");
    std::os::unix::fs::symlink(&agent, &link).unwrap();
    let (_, run_id) = first_run();
    let out = run(&link, &["status", "--run", &run_id, "--json"]);
    assert_eq!(text(&out), (Some(1), UNAVAILABLE.into(), String::new()));
}

#[cfg(unix)]
#[test]
fn a_store_file_with_a_second_name_is_refused() {
    let (_root, agent) = agent(true);
    let file = agent.join("coordination/state.sqlite3");
    std::fs::hard_link(&file, agent.join("other-name")).unwrap();
    let (_, run_id) = first_run();
    let out = run(&agent, &["status", "--run", &run_id, "--json"]);
    assert_eq!(text(&out), (Some(1), UNAVAILABLE.into(), String::new()));
}

#[test]
fn a_file_that_is_not_a_store_is_reported_not_crashed_on() {
    let (_root, agent) = agent(false);
    std::fs::create_dir(agent.join("coordination")).unwrap();
    std::fs::write(agent.join("coordination/state.sqlite3"), b"not a database").unwrap();
    let out = run(&agent, &["peek", "--worker", "w"]);
    assert_eq!(text(&out), (Some(1), UNAVAILABLE.into(), String::new()));
}

/// Set a worker's recorded process and return what peek says about the host.
fn host(agent: &Path, worker: &str, identity: &str) -> serde_json::Value {
    let db = rusqlite::Connection::open(agent.join("coordination/state.sqlite3")).unwrap();
    db.execute(
        "UPDATE workers SET identity=? WHERE id=?",
        rusqlite::params![identity, worker],
    )
    .unwrap();
    drop(db);
    let out = run(agent, &["peek", "--worker", worker, "--json"]);
    assert_eq!(out.status.code(), Some(0), "{:?}", text(&out));
    serde_json::from_slice::<serde_json::Value>(&out.stdout).unwrap()["host"].clone()
}

fn first_worker() -> String {
    let (argv, _, _) = cases().remove(2);
    assert_eq!(argv[..2], ["peek", "--worker"]);
    argv[2].clone()
}

#[cfg(unix)]
#[test]
fn a_running_process_with_another_start_time_proves_the_worker_exited() {
    let (_root, agent) = agent(true);
    let worker = first_worker();
    let pid = std::process::id();
    let seen = host(
        &agent,
        &worker,
        &format!("{{\"pid\": {pid}, \"created_at\": 12.5}}"),
    );
    assert_eq!(seen["pid"], pid);
    assert_eq!((&seen["alive"], &seen["proven_exit"]), (&false.into(), &true.into()));
}

/// A store written by the native store (26.15): one approved run with two
/// tasks and a worker. Returns the inspections worth asking of it.
fn written_natively(agent: &Path) -> Vec<Vec<String>> {
    use waing_host::coordination::{
        pyjson::Json,
        store::{Envelope, Store, TaskSpec},
    };
    let store = Store::open(&agent.join("coordination")).unwrap();
    let run = store
        .create_run("parent", "Native goal \u{e9}", &Envelope::default(), Some("user-0"))
        .unwrap();
    let caller = store.bind_coordinator(&run, "parent").unwrap();
    let task = |title: &str, role: &str, dependencies: Vec<String>| TaskSpec {
        title: title.into(),
        instructions: "Inspect it".into(),
        acceptance: vec!["Evidence".into()],
        role: role.into(),
        dependencies,
    };
    let first = store.add_task(&caller, &task("Review", "reader", vec![]), Some("req-1")).unwrap();
    store.add_task(&caller, &task("Change", "worker", vec![first]), None).unwrap();
    let worker = store.add_worker(&caller, agent, None, None).unwrap();
    let authority = Json::map([("source", Json::text("user"))]);
    store.approve_run(&caller, "user-1", &authority).unwrap();
    let list = |args: &[&str]| args.iter().map(|a| (*a).to_owned()).collect::<Vec<_>>();
    vec![
        list(&["status", "--run", &run]),
        list(&["status", "--run", &run, "--json"]),
        list(&["peek", "--worker", &worker]),
        list(&["peek", "--worker", &worker, "--json"]),
    ]
}

#[test]
fn a_store_written_by_the_native_store_is_inspected() {
    let (_temp, agent) = agent(false);
    let asked = written_natively(&agent);
    let args: Vec<&str> = asked[1].iter().map(String::as_str).collect();
    let (code, out, err) = text(&run(&agent, &args));
    assert_eq!((code, err.as_str()), (Some(0), ""), "{out}");
    let status: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(status["goal"], "Native goal \u{e9}");
    assert_eq!(status["state"], "running");
    let titles: Vec<&str> = status["tasks"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["spec"]["title"].as_str().unwrap())
        .collect();
    assert_eq!(titles, ["Review", "Change"]);
    let args: Vec<&str> = asked[3].iter().map(String::as_str).collect();
    let (code, out, _) = text(&run(&agent, &args));
    let peek: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(code, Some(0));
    assert_eq!(peek["worker"]["id"], asked[3][2]);
    assert_eq!(peek["worker"]["workspace"], agent.to_str().unwrap());
}

// coordination_runtime/cli.py:12-22 with Python 3.13 and COLUMNS=80.
#[test]
fn inspection_help_options_and_usage_route_before_startup() {
    let (_root, agent) = agent(false);
    let rows: Vec<(Vec<String>, i32, String, String)> =
        serde_json::from_str(include_str!("coordination_reference/routing.json")).unwrap();
    let mut failures = Vec::new();
    for (argv, code, stdout, stderr) in rows {
        let args: Vec<_> = argv.iter().map(String::as_str).collect();
        let actual = text(&run(&agent, &args));
        if actual != (Some(code), stdout, stderr) {
            failures.push((argv, actual));
        }
        assert!(!agent.join("coordination").exists());
    }
    assert!(failures.is_empty(), "{failures:?}");
}
