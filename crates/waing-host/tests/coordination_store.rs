//! The coordination store against what the Python reference writes
//! (`coordination_reference/capture_store.py`, reference commit `0365b96b`),
//! and against a store file the reference wrote.
#![cfg(unix)]
use std::{
    collections::BTreeMap,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use rusqlite::{Connection, types::Value as Sql};
use serde_json::{Value, json};
use waing_host::coordination::{
    pyjson::Json,
    scheduling::Reservation,
    store::{Caller, Envelope, Error, Store, TaskSpec},
};

const REFERENCE: &str = include_str!("coordination_reference/store_reference.json");
/// A store the reference wrote, with two runs (the 26.17 inspection fixture).
const WRITTEN_BY_PYTHON: &[u8] =
    include_bytes!("../../waing-cli/tests/coordination_reference/store.bin");

fn folder() -> (tempfile::TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    (temp, root)
}

fn spec(title: &str, role: &str, dependencies: &[&str]) -> TaskSpec {
    TaskSpec {
        title: title.into(),
        instructions: "Do it".into(),
        acceptance: vec!["Done".into()],
        role: role.into(),
        dependencies: dependencies.iter().map(|d| (*d).to_owned()).collect(),
    }
}

fn value(reason: &str) -> Error {
    Error::Value(reason.into())
}
fn conflict(reason: &str) -> Error {
    Error::Conflict(reason.into())
}
fn denied(reason: &str) -> Error {
    Error::Denied(reason.into())
}

fn schema(path: &Path) -> Value {
    let db = Connection::open(path).unwrap();
    let mut found = db
        .prepare("SELECT type,name,tbl_name,sql FROM sqlite_master ORDER BY type,name")
        .unwrap();
    let objects: Vec<Value> = found
        .query_map([], |r| {
            Ok(json!([
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?
            ]))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect();
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    let mode: String = db.query_row("PRAGMA journal_mode", [], |r| r.get(0)).unwrap();
    let bits = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    json!({
        "objects": objects,
        "user_version": version,
        "journal_mode": mode,
        "directory_mode": bits(path.parent().unwrap()),
        "file_mode": bits(path),
    })
}

/// The capture script's `mask`: random ids and hashes become placeholders in
/// order of first use.
fn rows(path: &Path, workspace: &str) -> Value {
    rows_of(path, workspace, &["runs", "tasks", "workers", "requests", "sequences"])
}

fn rows_of(path: &Path, workspace: &str, tables: &[&str]) -> Value {
    let db = Connection::open(path).unwrap();
    let mut names: Vec<(String, String)> = Vec::new();
    let mut out = serde_json::Map::new();
    for &table in tables {
        let mut found = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY rowid"))
            .unwrap();
        let columns: Vec<String> = found.column_names().into_iter().map(String::from).collect();
        let mut listed = Vec::new();
        let mut query = found.query([]).unwrap();
        while let Some(row) = query.next().unwrap() {
            let mut record = serde_json::Map::new();
            for (index, column) in columns.iter().enumerate() {
                let stored = match row.get::<_, Sql>(index).unwrap() {
                    Sql::Null => Value::Null,
                    Sql::Integer(n) => json!(n),
                    Sql::Real(x) => json!(x),
                    Sql::Text(text) => json!(mask(&text, workspace, &mut names)),
                    Sql::Blob(_) => panic!("blob"),
                };
                let stored = match (table, column.as_str(), &stored) {
                    ("runs", "lease_until", Value::Number(n)) if n.as_f64() != Some(0.0) => {
                        // About a minute from now, as the reference stamps it.
                        let now = std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .unwrap()
                            .as_secs_f64();
                        let until = n.as_f64().unwrap();
                        assert!((until - now - 60.0).abs() < 30.0, "{until} {now}");
                        json!("<now+60>")
                    }
                    ("runs", "lease_until", _) => json!(0),
                    _ => stored,
                };
                record.insert(column.clone(), stored);
            }
            listed.push(Value::Object(record));
        }
        out.insert(table.into(), Value::Array(listed));
    }
    Value::Object(out)
}

fn mask(text: &str, workspace: &str, names: &mut Vec<(String, String)>) -> String {
    if text == workspace {
        return "<workspace>".into();
    }
    let prefix = text.split('_').next().unwrap();
    if text.contains('_')
        && text.len() == prefix.len() + 25
        && matches!(prefix, "run" | "task" | "worker" | "attempt" | "delivery" | "wake")
    {
        if let Some((_, label)) = names.iter().find(|(known, _)| known == text) {
            return label.clone();
        }
        let count = names.iter().filter(|(known, _)| known.starts_with(prefix)).count();
        let label = format!("<{prefix}:{count}>");
        names.push((text.to_owned(), label.clone()));
        return label;
    }
    if text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit()) {
        return "<sha256>".into();
    }
    let mut text = text.to_owned();
    for (known, label) in names.iter() {
        text = text.replace(known, label);
    }
    text.replace(workspace, "<workspace>")
}

fn reference() -> Value {
    serde_json::from_str(REFERENCE).unwrap()
}

#[test]
fn a_new_store_has_the_reference_schema_version_and_permissions() {
    let (_temp, root) = folder();
    let store = Store::open(&root.join("agent/coordination")).unwrap();
    assert_eq!(store.root(), root.join("agent/coordination"));
    let path = root.join("agent/coordination/state.sqlite3");
    assert_eq!(schema(&path), reference()["empty"]);
    // Opening again changes nothing.
    Store::open(&root.join("agent/coordination")).unwrap();
    assert_eq!(schema(&path), reference()["empty"]);
}

/// The scenario of `capture_store.py`, step for step.
#[test]
fn runs_tasks_and_workers_are_stored_as_the_reference_stores_them() {
    let (_temp, root) = folder();
    let store = Store::open(&root.join("coordination")).unwrap();
    let bounds = Envelope::default();
    let run = store
        .create_run("parent", "Review fixture", &bounds, Some("user-0"))
        .unwrap();
    assert_eq!(
        store.create_run("parent", "Review fixture", &bounds, Some("user-0")),
        Ok(run.clone())
    );
    let caller = store.bind_coordinator(&run, "parent").unwrap();
    let review = TaskSpec {
        title: "Review".into(),
        instructions: "Inspect \u{e9} fixture".into(),
        acceptance: vec!["Report evidence".into(), "Second".into()],
        role: "reader".into(),
        dependencies: vec![],
    };
    let first = store.add_task(&caller, &review, Some("req-1")).unwrap();
    assert_eq!(store.add_task(&caller, &review, Some("req-1")), Ok(first.clone()));
    let change = TaskSpec {
        title: "Change".into(),
        instructions: "Edit it".into(),
        acceptance: vec!["Done".into()],
        role: "worker".into(),
        dependencies: vec![first.clone()],
    };
    store.add_task(&caller, &change, None).unwrap();
    let context = Json::map([
        ("b", Json::int(1)),
        ("a", Json::List(vec![Json::Bool(true), Json::Null])),
    ]);
    let worker = store
        .add_worker(&caller, &root, Some("req-2"), Some(&context))
        .unwrap();
    assert_eq!(
        store.add_worker(&caller, &root, Some("req-2"), Some(&context)),
        Ok(worker)
    );
    let authority = Json::map([
        ("source", Json::text("user")),
        ("supervision_requested", Json::Bool(true)),
    ]);
    store.approve_run(&caller, "user-1", &authority).unwrap();
    let wide = Envelope {
        max_workers: 3,
        max_attempts: 5,
        ..Envelope::default()
    };
    let other = store.create_run("o'wner", "Second run", &wide, None).unwrap();
    let taken = store.takeover(&other, "o'wner", true).unwrap();
    assert_eq!(taken.epoch, 2);
    let path = root.join("coordination/state.sqlite3");
    assert_eq!(rows(&path, root.to_str().unwrap()), reference()["rows"]);
    // The masked comparison hides hashes; this one is the reference's own
    // value for the first request, which holds nothing random.
    let hashed: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT payload_digest FROM requests WHERE request_id='req-1'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(hashed, "9acc6214dc8ee40c24f47c965a89eaf260f016fa8aa9abe9d2ae510fec854f2a");
}

#[test]
fn only_the_bound_owner_of_the_current_epoch_acts_on_a_run() {
    let (_temp, root) = folder();
    let store = Store::open(&root).unwrap();
    let run = store
        .create_run("parent", "Goal", &Envelope::default(), None)
        .unwrap();
    assert_eq!(
        store.bind_coordinator(&run, "stranger").err(),
        Some(denied("wrong_owner"))
    );
    assert_eq!(
        store.bind_coordinator("run_missing", "parent").err(),
        Some(value("record_unavailable"))
    );
    let caller = store.bind_coordinator(&run, "parent").unwrap();
    assert_eq!(
        store.bind_coordinator(&run, "parent").err(),
        Some(denied("owner_fencing_required"))
    );
    let forged = |change: &dyn Fn(&mut Caller)| {
        let mut caller = caller.clone();
        change(&mut caller);
        store.add_task(&caller, &spec("T", "reader", &[]), None)
    };
    for attempt in [
        forged(&|c| c.capability = "guess".into()),
        forged(&|c| c.capability.clear()),
        forged(&|c| c.session_id = "stranger".into()),
        forged(&|c| c.epoch = 2),
        forged(&|c| c.role = "worker"),
        forged(&|c| c.attempt_id = Some("attempt_x".into())),
    ] {
        assert_eq!(attempt, Err(denied("caller_not_authorized")));
    }
    assert_eq!(
        store.takeover(&run, "parent", false).err(),
        Some(denied("owner_fencing_required"))
    );
    assert_eq!(
        store.takeover(&run, "stranger", true).err(),
        Some(denied("wrong_owner"))
    );
    let next = store.takeover(&run, "parent", true).unwrap();
    assert_eq!((next.epoch, next.capability != caller.capability), (2, true));
    // The old owner is fenced out; the new one acts.
    assert_eq!(
        store.add_task(&caller, &spec("T", "reader", &[]), None),
        Err(denied("caller_not_authorized"))
    );
    store.add_task(&next, &spec("T", "reader", &[]), None).unwrap();
    // The capability itself is nowhere in the file.
    drop(store);
    for name in ["state.sqlite3", "state.sqlite3-wal"] {
        let bytes = std::fs::read(root.join(name)).unwrap_or_default();
        for secret in [&caller.capability, &next.capability] {
            assert!(!bytes.windows(secret.len()).any(|w| w == secret.as_bytes()));
        }
    }
}

#[test]
fn bad_values_and_conflicts_are_refused_with_the_reference_reasons() {
    let (_temp, root) = folder();
    let store = Store::open(&root.join("store")).unwrap();
    let bounds = Envelope::default();
    for (envelope, reason) in [
        (Envelope { max_attempts: 0, ..bounds }, "invalid_bound"),
        (Envelope { active_timeout_seconds: -1, ..bounds }, "invalid_bound"),
        (Envelope { max_workers: 4, ..bounds }, "invalid_worker_limit"),
    ] {
        assert_eq!(store.create_run("p", "Goal", &envelope, None), Err(value(reason)));
    }
    assert_eq!(store.create_run(" ", "Goal", &bounds, None), Err(value("invalid_text")));
    assert_eq!(store.create_run("p", "\n", &bounds, None), Err(value("invalid_text")));
    assert_eq!(
        store.create_run(&"p".repeat(4097), "Goal", &bounds, None),
        Err(value("invalid_text"))
    );
    let run = store.create_run("p", "Goal", &bounds, Some("m1")).unwrap();
    assert_eq!(
        store.create_run("p", "Other goal", &bounds, Some("m1")),
        Err(conflict("preparation_changed"))
    );
    assert_eq!(
        store.create_run("p", "Goal", &Envelope { max_workers: 1, ..bounds }, Some("m1")),
        Err(conflict("preparation_changed"))
    );
    let caller = store.bind_coordinator(&run, "p").unwrap();
    for (bad, reason) in [
        (TaskSpec { title: " ".into(), ..spec("T", "reader", &[]) }, "invalid_text"),
        (TaskSpec { title: "t".repeat(1025), ..spec("T", "reader", &[]) }, "invalid_text"),
        (TaskSpec { acceptance: vec![], ..spec("T", "reader", &[]) }, "invalid_task"),
        (spec("T", "manager", &[]), "invalid_task"),
        (TaskSpec { acceptance: vec!["".into()], ..spec("T", "reader", &[]) }, "invalid_text"),
        (spec("T", "reader", &["task_missing"]), "record_unavailable"),
    ] {
        assert_eq!(store.add_task(&caller, &bad, None), Err(value(reason)));
    }
    // A dependency must be a task of the same run.
    let other = store.create_run("p", "Other", &bounds, None).unwrap();
    let other_caller = store.bind_coordinator(&other, "p").unwrap();
    let foreign = store.add_task(&other_caller, &spec("F", "reader", &[]), None).unwrap();
    assert_eq!(
        store.add_task(&caller, &spec("T", "reader", &[&foreign]), None),
        Err(denied("wrong_run"))
    );
    store.add_task(&caller, &spec("T", "reader", &[]), Some("r1")).unwrap();
    assert_eq!(
        store.add_task(&caller, &spec("Changed", "reader", &[]), Some("r1")),
        Err(conflict("request_payload_changed"))
    );
    assert_eq!(
        store.add_worker(&caller, &root, Some("r1"), None),
        Err(conflict("request_payload_changed"))
    );
    std::os::unix::fs::symlink(&root, root.join("link")).unwrap();
    std::fs::write(root.join("file"), b"").unwrap();
    for bad in ["link", "file", "missing"] {
        assert_eq!(
            store.add_worker(&caller, &root.join(bad), None, None),
            Err(value("invalid_workspace"))
        );
    }
    let authority = Json::map([("source", Json::text("user"))]);
    assert_eq!(store.approve_run(&caller, " ", &authority), Err(value("invalid_text")));
    store.approve_run(&caller, "m2", &authority).unwrap();
    assert_eq!(store.approve_run(&caller, "m2", &authority), Ok(()));
    assert_eq!(
        store.approve_run(&caller, "m2", &Json::map([("source", Json::text("tool"))])),
        Err(conflict("authorization_changed"))
    );
    assert_eq!(
        store.approve_run(&caller, "m3", &authority),
        Err(conflict("run_already_authorized"))
    );
    // A closed run takes no more tasks or workers; a repeated request still
    // gets its receipt.
    let db = Connection::open(root.join("store/state.sqlite3")).unwrap();
    db.execute("UPDATE runs SET state='cancelling' WHERE id=?", [&run]).unwrap();
    drop(db);
    assert_eq!(
        store.add_task(&caller, &spec("Late", "reader", &[]), None),
        Err(conflict("run_closed"))
    );
    assert_eq!(
        store.add_worker(&caller, &root, None, None),
        Err(conflict("run_closed"))
    );
    assert!(store.add_task(&caller, &spec("T", "reader", &[]), Some("r1")).is_ok());
}

#[test]
fn a_store_written_by_the_reference_is_opened_and_continued() {
    let (_temp, root) = folder();
    let path = root.join("state.sqlite3");
    std::fs::write(&path, WRITTEN_BY_PYTHON).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    let before = {
        let db = Connection::open(&path).unwrap();
        let count = |table: &str| -> i64 {
            db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
                .unwrap()
        };
        let counts: BTreeMap<&str, i64> = ["runs", "tasks", "workers", "attempts", "sequences"]
            .into_iter()
            .map(|t| (t, count(t)))
            .collect();
        let run: String = db
            .query_row("SELECT id FROM runs WHERE owner_session_id='parent'", [], |r| r.get(0))
            .unwrap();
        (counts, run)
    };
    let (counts, run) = before;
    let store = Store::open(&root).unwrap();
    assert_eq!(schema(&path), reference()["empty"]);
    let stored = store.read("run", &run).unwrap();
    let field = |name: &str| stored.iter().find(|(k, _)| k == name).unwrap().1.clone();
    assert_eq!(field("goal"), Json::text("Review fixture"));
    assert_eq!(field("state"), Json::text("running"));
    // Its coordinator's capability is gone with the reference process; the
    // owner takes the run over and continues it.
    let caller = store.takeover(&run, "parent", true).unwrap();
    let task = store.add_task(&caller, &spec("Next", "reader", &[]), None).unwrap();
    let db = Connection::open(&path).unwrap();
    let count = |table: &str| -> i64 {
        db.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    assert_eq!(count("runs"), counts["runs"]);
    assert_eq!(count("attempts"), counts["attempts"]);
    assert_eq!(count("tasks"), counts["tasks"] + 1);
    let order: i64 = db
        .query_row("SELECT created_sequence FROM tasks WHERE id=?", [&task], |r| r.get(0))
        .unwrap();
    assert_eq!(order, counts["sequences"] + 1);
}

#[test]
fn an_unsafe_or_unknown_store_is_refused_and_an_older_one_is_upgraded() {
    let (_temp, root) = folder();
    std::fs::create_dir(root.join("real")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    assert_eq!(
        Store::open(&root.join("link/coordination")).err(),
        Some(value("private_store_symlink"))
    );
    assert!(!root.join("real/coordination").exists());
    // A store file with a second name.
    Store::open(&root.join("linked")).unwrap();
    std::fs::hard_link(root.join("linked/state.sqlite3"), root.join("other-name")).unwrap();
    assert_eq!(
        Store::open(&root.join("linked")).err(),
        Some(value("private_store_file"))
    );
    // A version from a later build.
    Store::open(&root.join("later")).unwrap();
    let db = Connection::open(root.join("later/state.sqlite3")).unwrap();
    db.execute_batch("PRAGMA user_version=5").unwrap();
    drop(db);
    assert_eq!(
        Store::open(&root.join("later")).err(),
        Some(value("unsupported_coordination_version"))
    );
    // A version-2 store without a later column, holding one handoff.
    Store::open(&root.join("older")).unwrap();
    let path = root.join("older/state.sqlite3");
    let db = Connection::open(&path).unwrap();
    db.execute_batch(
        "ALTER TABLE handoffs DROP COLUMN created_sequence;
         ALTER TABLE attempts DROP COLUMN dispatch_authorized;
         INSERT INTO handoffs(id,owner_session_id,request_id,state,body) VALUES ('handoff_a','p','r','ready','{}');
         PRAGMA user_version=2",
    )
    .unwrap();
    drop(db);
    Store::open(&root.join("older")).unwrap();
    let db = Connection::open(&path).unwrap();
    let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0)).unwrap();
    let order: i64 = db
        .query_row("SELECT created_sequence FROM handoffs WHERE id='handoff_a'", [], |r| r.get(0))
        .unwrap();
    let authorized: i64 = db
        .query_row("SELECT count(*) FROM pragma_table_info('attempts') WHERE name='dispatch_authorized' AND \"notnull\"=1 AND dflt_value='0'", [], |r| r.get(0))
        .unwrap();
    assert_eq!((version, order, authorized), (4, 1, 1));
}

/// Round 1 review of the store (WP10b-15 to 19).
#[test]
fn a_trailing_slash_neither_hides_a_link_nor_reaches_the_stored_path() {
    let (_temp, root) = folder();
    std::fs::create_dir(root.join("real")).unwrap();
    std::os::unix::fs::symlink(root.join("real"), root.join("link")).unwrap();
    let slashed = |name: &str| PathBuf::from(format!("{}/{name}/", root.display()));
    assert_eq!(
        Store::open(&slashed("link")).err(),
        Some(value("private_store_symlink"))
    );
    assert!(!root.join("real/state.sqlite3").exists());
    let store = Store::open(&slashed("store")).unwrap();
    assert_eq!(store.root(), root.join("store"));
    let run = store.create_run("p", "Goal", &Envelope::default(), None).unwrap();
    let caller = store.bind_coordinator(&run, "p").unwrap();
    assert_eq!(
        store.add_worker(&caller, &slashed("link"), None, None),
        Err(value("invalid_workspace"))
    );
    // With and without the slash it is one request for one folder.
    let worker = store.add_worker(&caller, &slashed("real"), Some("r"), None).unwrap();
    assert_eq!(
        store.add_worker(&caller, &root.join("real"), Some("r"), None),
        Ok(worker.clone())
    );
    let stored = store.read("worker", &worker).unwrap();
    let workspace = &stored.iter().find(|(k, _)| k == "workspace").unwrap().1;
    assert_eq!(*workspace, Json::text(root.join("real").to_str().unwrap()));
}

#[test]
fn values_the_reference_refuses_are_refused_and_change_nothing() {
    let (_temp, root) = folder();
    let store = Store::open(&root.join("store")).unwrap();
    let bounds = Envelope::default();
    // Python's strip also removes the four separator controls.
    for blank in ["\u{1c}", " \u{1d}\u{1e}\u{1f}\n"] {
        assert_eq!(store.create_run("p", blank, &bounds, None), Err(value("invalid_text")));
    }
    let run = store.create_run("p", "Goal", &bounds, None).unwrap();
    let caller = store.bind_coordinator(&run, "p").unwrap();
    for number in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let bad = Json::map([("x", Json::List(vec![Json::Float(number)]))]);
        assert!(matches!(store.approve_run(&caller, "m1", &bad), Err(Error::Value(_))));
        assert!(matches!(
            store.add_worker(&caller, &root, Some("r"), Some(&bad)),
            Err(Error::Value(_))
        ));
    }
    let db = Connection::open(root.join("store/state.sqlite3")).unwrap();
    let left: (String, i64, i64) = db
        .query_row(
            "SELECT state,(SELECT count(*) FROM workers),(SELECT count(*) FROM requests) FROM runs",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(left, ("planning".to_owned(), 0, 0));
    // An epoch that cannot grow is an error, not a crash or a wrapped number.
    db.execute("UPDATE runs SET epoch=9223372036854775807", []).unwrap();
    drop(db);
    assert!(store.takeover(&run, "p", true).is_err());
}

#[test]
fn only_the_store_folder_is_made_private_and_an_open_one_is_closed() {
    let (_temp, root) = folder();
    std::fs::create_dir(root.join("plain")).unwrap();
    let bits = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
    Store::open(&root.join("agent/inner/coordination")).unwrap();
    // The folders above it are made as any folder is, as the reference does.
    assert_eq!(bits(&root.join("agent")), bits(&root.join("plain")));
    assert_eq!(bits(&root.join("agent/inner")), bits(&root.join("plain")));
    assert_eq!(bits(&root.join("agent/inner/coordination")), 0o700);
    std::fs::create_dir(root.join("open")).unwrap();
    std::fs::set_permissions(root.join("open"), std::fs::Permissions::from_mode(0o755)).unwrap();
    Store::open(&root.join("open")).unwrap();
    assert_eq!(bits(&root.join("open")), 0o700);
}

#[test]
fn a_capability_for_one_run_does_not_act_on_another() {
    let (_temp, root) = folder();
    let store = Store::open(&root).unwrap();
    let bounds = Envelope::default();
    let first = store.create_run("p", "One", &bounds, None).unwrap();
    let second = store.create_run("p", "Two", &bounds, None).unwrap();
    let caller = store.bind_coordinator(&first, "p").unwrap();
    store.bind_coordinator(&second, "p").unwrap();
    let mut crossed = caller.clone();
    crossed.run_id = second;
    assert_eq!(
        store.add_task(&crossed, &spec("T", "reader", &[]), None),
        Err(denied("caller_not_authorized"))
    );
}

const SCHEDULING: &str = include_str!("coordination_reference/scheduling_reference.json");

/// The reference's exception for a refused call, as the capture prints it.
fn reason<T>(result: Result<T, Error>) -> String {
    match result {
        Ok(_) => "ok".into(),
        Err(Error::Value(why)) => format!("ValueError:{why}"),
        Err(Error::Conflict(why)) => format!("RuntimeConflict:{why}"),
        Err(Error::Denied(why)) => format!("RuntimeDenied:{why}"),
    }
}

/// The scenario of `capture_scheduling.py`, step for step: the rows and
/// every refusal are what the reference gives.
#[test]
fn reserving_revising_and_waking_store_and_refuse_as_the_reference_does() {
    let (_temp, root) = folder();
    for name in ["a", "b", "c"] {
        std::fs::create_dir(root.join(name)).unwrap();
    }
    let store = Store::open(&root.join("coordination")).unwrap();
    let path = root.join("coordination/state.sqlite3");
    let task = |title: &str, instructions: &str, acceptance: &[&str], role: &str, deps: &[&String]| TaskSpec {
        title: title.into(),
        instructions: instructions.into(),
        acceptance: acceptance.iter().map(|a| (*a).to_owned()).collect(),
        role: role.into(),
        dependencies: deps.iter().map(|d| (*d).clone()).collect(),
    };
    let mut refused = serde_json::Map::new();
    let mut note = |name: &str, why: String| {
        refused.insert(name.into(), json!(why));
    };
    let bounds = Envelope {
        max_parent_wakes: 2,
        ..Envelope::default()
    };
    let run = store.create_run("parent", "Schedule fixture", &bounds, None).unwrap();
    let caller = store.bind_coordinator(&run, "parent").unwrap();
    let review = store.add_task(&caller, &task("Review", "Inspect", &["Evidence"], "reader", &[]), None).unwrap();
    let change = store.add_task(&caller, &task("Change", "Edit", &["Done"], "worker", &[]), None).unwrap();
    let after = store.add_task(&caller, &task("After", "Then", &["Done"], "reader", &[&review]), None).unwrap();
    let spare = store.add_task(&caller, &task("Spare", "Maybe", &["Done"], "reader", &[]), None).unwrap();
    let one = store.add_worker(&caller, &root.join("a"), None, None).unwrap();
    let two = store.add_worker(&caller, &root.join("b"), None, None).unwrap();
    let three = store.add_worker(&caller, &root.join("c"), None, None).unwrap();
    note("before_approval", reason(store.reserve(&caller, &review, &one, "r0")));
    store
        .approve_run(&caller, "user-1", &Json::map([("source", Json::text("user"))]))
        .unwrap();
    note("blank_request", reason(store.reserve(&caller, &review, &one, " ")));
    note("missing_task", reason(store.reserve(&caller, "task_missing", &one, "r0")));
    note("dependencies_pending", reason(store.reserve(&caller, &after, &one, "r0")));
    let first: Reservation = store.reserve(&caller, &review, &one, "r1").unwrap();
    assert_eq!(store.reserve(&caller, &review, &one, "r1"), Ok(first.clone()));
    assert_eq!(first.worker_id, one);
    note("request_changed", reason(store.reserve(&caller, &review, &two, "r1")));
    note("task_active", reason(store.reserve(&caller, &review, &two, "r0")));
    note("worker_task_affinity", reason(store.reserve(&caller, &spare, &one, "r0")));
    note(
        "revise_active",
        reason(store.revise_task(&caller, &review, &task("Review", "Again", &["Evidence"], "reader", &[]), None)),
    );
    store.reserve(&caller, &change, &two, "r2").unwrap();
    note("worker_limit", reason(store.reserve(&caller, &spare, &three, "r0")));
    note(
        "cycle",
        reason(store.revise_task(&caller, &spare, &task("Spare", "Maybe", &["Done"], "reader", &[&spare]), None)),
    );
    note(
        "cycle_through",
        reason(store.revise_task(&caller, &review, &task("Review", "x", &["E"], "reader", &[&after]), None)),
    );
    let x = store.add_task(&caller, &task("X", "x", &["D"], "reader", &[]), None).unwrap();
    let y = store.add_task(&caller, &task("Y", "y", &["D"], "reader", &[&x]), None).unwrap();
    let z = store.add_task(&caller, &task("Z", "z", &["D"], "reader", &[&y]), None).unwrap();
    note(
        "cycle_two_steps",
        reason(store.revise_task(&caller, &x, &task("X", "x", &["D"], "reader", &[&z]), None)),
    );
    note(
        "cycle_one_step",
        reason(store.revise_task(&caller, &x, &task("X", "x", &["D"], "reader", &[&spare, &y]), None)),
    );
    note(
        "no_cycle",
        reason(store.revise_task(&caller, &z, &task("Z", "z again", &["D"], "reader", &[&x, &y]), None)),
    );
    Connection::open(&path)
        .unwrap()
        .execute(
            "INSERT INTO task_dependency_inputs VALUES (?,1,?,1,'report_a','digest_a')",
            [&spare, &review],
        )
        .unwrap();
    let changed = task("Spare", "Changed \u{e9}", &["Done", "Twice"], "reader", &[&review]);
    assert_eq!(store.revise_task(&caller, &spare, &changed, Some("v1")), Ok(2));
    assert_eq!(store.revise_task(&caller, &spare, &changed, Some("v1")), Ok(2));
    note(
        "revise_changed",
        reason(store.revise_task(&caller, &spare, &task("Spare", "Other", &["Done"], "reader", &[]), Some("v1"))),
    );
    assert_eq!(
        store.revise_task(&caller, &spare, &task("Spare", "Third", &["Done"], "reader", &[]), None),
        Ok(3)
    );
    let wake = store.admit_parent_wake(&caller, "batch-1").unwrap();
    assert_eq!(store.admit_parent_wake(&caller, "batch-1"), Ok(wake));
    store.admit_parent_wake(&caller, "batch-2").unwrap();
    note("wake_limit", reason(store.admit_parent_wake(&caller, "batch-3")));
    note("blank_batch", reason(store.admit_parent_wake(&caller, "")));
    let expected: Value = serde_json::from_str(SCHEDULING).unwrap();
    let tables = [
        "runs", "tasks", "workers", "attempts", "ownership", "deliveries", "wakes",
        "task_dependency_inputs", "requests", "sequences",
    ];
    assert_eq!(rows_of(&path, root.to_str().unwrap(), &tables), expected["rows"]);
    let db = Connection::open(&path).unwrap();
    db.execute("UPDATE runs SET state='cancelling'", []).unwrap();
    drop(db);
    note("closed_reserve", reason(store.reserve(&caller, &spare, &three, "r9")));
    note(
        "closed_revise",
        reason(store.revise_task(&caller, &spare, &task("Spare", "x", &["D"], "reader", &[]), None)),
    );
    note("closed_wake", reason(store.admit_parent_wake(&caller, "batch-9")));
    // A repeated request still gets its receipt after the run closed.
    assert_eq!(store.reserve(&caller, &review, &one, "r1"), Ok(first));
    assert_eq!(Value::Object(refused), expected["refused"]);
}

/// The checks of a reservation the capture does not reach, in the
/// reference's order (`store.py:182-220`).
#[test]
fn a_reservation_is_refused_for_each_reason_the_reference_names() {
    let (_temp, root) = folder();
    let store = Store::open(&root.join("store")).unwrap();
    let path = root.join("store/state.sqlite3");
    let sql = |text: &str| {
        // Rows set up by hand, without the records they would point at.
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute_batch(text).unwrap();
    };
    let run = store.create_run("p", "Goal", &Envelope::default(), None).unwrap();
    let caller = store.bind_coordinator(&run, "p").unwrap();
    store.approve_run(&caller, "m", &Json::map([("source", Json::text("user"))])).unwrap();
    let base = store.add_task(&caller, &spec("Base", "reader", &[]), None).unwrap();
    let next = store.add_task(&caller, &spec("Next", "reader", &[&base]), None).unwrap();
    let edit = store.add_task(&caller, &spec("Edit", "worker", &[]), None).unwrap();
    let worker = store.add_worker(&caller, &root, None, None).unwrap();
    let other = store.add_worker(&caller, &root, None, None).unwrap();
    let try_it = |task: &str, worker: &str| reason(store.reserve(&caller, task, worker, "r"));
    // A worker of another run.
    let foreign_run = store.create_run("p", "Other", &Envelope::default(), None).unwrap();
    let foreign = store.bind_coordinator(&foreign_run, "p").unwrap();
    let stranger = store.add_worker(&foreign, &root, None, None).unwrap();
    assert_eq!(try_it(&base, &stranger), "RuntimeDenied:wrong_run");
    sql(&format!("INSERT INTO workspace_leases(id,run_id,report_id,workspace,kind) VALUES ('lease_x','{run}','report_x','{}','review')", root.display()));
    assert_eq!(try_it(&base, &worker), "RuntimeConflict:workspace_review_active");
    sql("DELETE FROM workspace_leases");
    sql(&format!("UPDATE workers SET disposition='released' WHERE id='{worker}'"));
    assert_eq!(try_it(&base, &worker), "RuntimeConflict:worker_unavailable");
    sql(&format!("UPDATE workers SET disposition=NULL,state='running' WHERE id='{worker}'"));
    assert_eq!(try_it(&base, &worker), "RuntimeConflict:worker_not_idle");
    sql(&format!("UPDATE workers SET state='idle' WHERE id='{worker}'"));
    sql(&format!("UPDATE tasks SET state='succeeded',accepted_report_id='report_a',output_digest='d' WHERE id='{base}'"));
    assert_eq!(try_it(&base, &worker), "RuntimeConflict:task_not_ready");
    // The dependency succeeded, but this revision was never bound to it.
    assert_eq!(try_it(&next, &worker), "RuntimeConflict:dependency_changed");
    // Bound, but to another output of the dependency.
    sql(&format!("INSERT INTO task_dependency_inputs VALUES ('{next}',1,'{base}',1,'report_a','other')"));
    assert_eq!(try_it(&next, &worker), "RuntimeConflict:dependency_changed");
    sql("UPDATE task_dependency_inputs SET output_digest='d',dependency_revision=2");
    assert_eq!(try_it(&next, &worker), "RuntimeConflict:dependency_changed");
    sql("UPDATE task_dependency_inputs SET dependency_revision=1");
    // A changing task needs the workspace to itself.
    sql(&format!("INSERT INTO ownership VALUES ('workspace','{}','{run}','attempt_x')", root.display()));
    assert_eq!(try_it(&edit, &other), "RuntimeConflict:workspace_active");
    sql("DELETE FROM ownership");
    sql(&format!("UPDATE runs SET attempt_count=12 WHERE id='{run}'"));
    assert_eq!(try_it(&next, &worker), "RuntimeConflict:attempt_limit");
    sql(&format!("UPDATE runs SET attempt_count=0 WHERE id='{run}'; UPDATE tasks SET attempt_count=4 WHERE id='{next}'"));
    assert_eq!(try_it(&next, &worker), "RuntimeConflict:task_attempt_limit");
    sql(&format!("UPDATE tasks SET attempt_count=0 WHERE id='{next}'"));
    // With the bound input in place the task is reserved, and a changing
    // task then owns its workspace.
    assert_eq!(try_it(&next, &worker), "ok");
    assert_eq!(reason(store.reserve(&caller, &edit, &other, "r2")), "ok");
    let owned: i64 = Connection::open(&path)
        .unwrap()
        .query_row("SELECT count(*) FROM ownership WHERE resource_kind='workspace'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(owned, 1);
}

/// Stored values no writer produces are refused, not read as something
/// else (review of the scheduling slice). The reference fails on a missing
/// role and on text in a counter; it would carry a stored 1.5 on as 2.5
/// and read an unknown role as not a worker, which is refused here.
#[test]
fn malformed_stored_tasks_and_counters_reserve_nothing() {
    let (_temp, root) = folder();
    let store = Store::open(&root.join("store")).unwrap();
    let path = root.join("store/state.sqlite3");
    let sql = |text: &str| {
        let db = Connection::open(&path).unwrap();
        db.execute_batch("PRAGMA foreign_keys=OFF").unwrap();
        db.execute_batch(text).unwrap();
    };
    let count = |table: &str| -> i64 {
        Connection::open(&path)
            .unwrap()
            .query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))
            .unwrap()
    };
    let run = store.create_run("p", "Goal", &Envelope::default(), None).unwrap();
    let caller = store.bind_coordinator(&run, "p").unwrap();
    store.approve_run(&caller, "m", &Json::map([("source", Json::text("user"))])).unwrap();
    let task = store.add_task(&caller, &spec("T", "reader", &[]), None).unwrap();
    let worker = store.add_worker(&caller, &root, None, None).unwrap();
    let good: String = Connection::open(&path)
        .unwrap()
        .query_row("SELECT spec FROM tasks", [], |r| r.get(0))
        .unwrap();
    for (damage, repair) in [
        // A spec without a role is not a reading task.
        ("UPDATE tasks SET spec='{\"dependencies\":[]}'".to_owned(), format!("UPDATE tasks SET spec='{good}'")),
        ("UPDATE tasks SET attempt_count=3.5".to_owned(), "UPDATE tasks SET attempt_count=0".to_owned()),
        ("UPDATE runs SET attempt_count=12.5".to_owned(), "UPDATE runs SET attempt_count=0".to_owned()),
        ("UPDATE tasks SET revision='one'".to_owned(), "UPDATE tasks SET revision=1".to_owned()),
    ] {
        sql(&damage);
        assert!(store.reserve(&caller, &task, &worker, "r").is_err(), "{damage}");
        assert_eq!((count("attempts"), count("ownership"), count("requests")), (0, 0, 0), "{damage}");
        sql(&repair);
    }
    sql("UPDATE tasks SET revision=1.5");
    assert!(store.revise_task(&caller, &task, &spec("T", "reader", &[]), None).is_err());
    sql("UPDATE tasks SET revision=1; UPDATE runs SET wake_count='x'");
    assert!(store.admit_parent_wake(&caller, "b").is_err());
    assert_eq!(count("wakes"), 0);
    sql("UPDATE runs SET wake_count=0");
    // Whole again, everything works.
    assert!(store.reserve(&caller, &task, &worker, "r").is_ok());
    assert!(store.admit_parent_wake(&caller, "b").is_ok());
}
