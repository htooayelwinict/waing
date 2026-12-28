#![cfg(unix)]
use serde_json::json;
use waing_host::orchestration::{Command, Envelope, Supervisor, TaskSpec};

fn task() -> TaskSpec {
    TaskSpec {
        title: "Review".into(),
        instructions: "Read the note".into(),
        role: "reader".into(),
        acceptance: vec!["Identify the release".into()],
        dependencies: vec![],
    }
}

#[test]
fn planning_is_fenced_and_gate_decisions_survive_restart() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("private");
    let host = Supervisor::open(&root, "owner").unwrap();
    let run = host
        .create("Review release", Envelope::default(), "prepare")
        .unwrap();
    assert_eq!(
        host.create("Review release", Envelope::default(), "prepare")
            .unwrap(),
        run
    );
    assert!(Supervisor::open(&root, "owner").is_err());
    let session = host.acquire(&run).unwrap();
    let id = session.task(&task(), "add").unwrap();
    assert_eq!(id, session.task(&task(), "add").unwrap());
    assert!(session.dispatch(&id, dir.path(), "dispatch").is_err());
    let gate = session.gate(&id, 1, "Review required", "gate").unwrap();
    assert_eq!(session.inspect("gate", &gate).unwrap()["task_id"], id);
    drop(session);
    drop(host);
    let host = Supervisor::open(&root, "owner").unwrap();
    let s = host.acquire(&run).unwrap();
    s.start("approval").unwrap();
    assert!(s.dispatch(&id, dir.path(), "dispatch").is_err());
    assert!(s.resolve(&gate, 2, "ready", "wrong").is_err());
    s.resolve(&gate, 1, "ready", "resolve").unwrap();
    s.resolve(&gate, 1, "ready", "resolve").unwrap();
    assert!(s.resolve(&gate, 1, "other", "resolve").is_err());
    let result = s.dispatch(&id, dir.path(), "dispatch").unwrap();
    assert_eq!(s.dispatch(&id, dir.path(), "dispatch").unwrap(), result);
    assert!(s.dispatch(&id, dir.path(), "other").is_err());
    assert_eq!(
        s.execute(
            Command::Receipt {
                request: "dispatch".into()
            },
            "read"
        )
        .unwrap()["attempt_id"],
        json!(result.attempt_id)
    );
}

#[test]
fn question_resume_and_review_are_bound_to_the_attempt() {
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "prep").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&task(), "add").unwrap();
    run.start("approved").unwrap();
    let reservation = run.dispatch(&task, &root, "request").unwrap();
    let worker = run.launch(&reservation).unwrap();
    assert!(run.launch(&reservation).is_err());
    let question = worker.ask("Include timeouts?", "question").unwrap();
    let batch = run.check("batch", Duration::ZERO).unwrap();
    assert_eq!(batch[0]["id"], question);
    run.execute(
        Command::Reply {
            question: question.clone(),
            body: "Yes".into(),
        },
        "reply",
    )
    .unwrap();
    run.execute(
        Command::Ack {
            message: question,
            reason: "Answered".into(),
            defer: false,
        },
        "ack",
    )
    .unwrap();
    assert_eq!(batch, run.check("batch", Duration::ZERO).unwrap());
    let reply = worker.check("receive", Duration::ZERO).unwrap();
    assert_eq!(reply[0]["body"], "Yes");
    worker
        .acknowledge(reply[0]["id"].as_str().unwrap(), "included")
        .unwrap();
    let report = worker.report("Reviewed timeouts", &[], "report").unwrap();
    let record = run.inspect("report", &report).unwrap();
    assert_eq!(record["state"], "finalized");
    let accept = |digest: String| Command::Accept {
        task: task.clone(),
        report: report.clone(),
        digest,
    };
    assert!(run.execute(accept("wrong".into()), "bad").is_err());
    run.execute(
        accept(record["output_digest"].as_str().unwrap().to_owned()),
        "accept",
    )
    .unwrap();
    assert_eq!(run.inspect("task", &task).unwrap()["state"], "succeeded");
}

#[test]
fn reopening_never_replays_a_reserved_launch() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "prep").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&task(), "add").unwrap();
    run.start("approved").unwrap();
    let r = run.dispatch(&task, &root, "dispatch").unwrap();
    drop(run);
    drop(host);
    let again = Supervisor::open(&root.join("store"), "owner").unwrap();
    let run = again.acquire(&id).unwrap();
    assert_eq!(
        run.inspect("attempt", &r.attempt_id).unwrap()["state"],
        "outcome_unknown"
    );
    assert!(run.launch(&r).is_err());
    assert!(
        run.execute(
            Command::Release {
                worker: r.worker_id
            },
            "release"
        )
        .is_err()
    );
}

#[test]
fn tools_replay_the_typed_receipt_but_cannot_elevate() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&task(), "task").unwrap();
    let note = json!({"operation":"note","task":task,"revision":1,"body":"review underway"});
    let one = run
        .execute(serde_json::from_value(note.clone()).unwrap(), "note")
        .unwrap();
    let tool = Command::for_tool("coordination_task", note.clone()).unwrap();
    assert_eq!(run.execute(tool, "note").unwrap(), one);
    let mut conflict = note;
    conflict["body"] = json!("different");
    assert!(
        run.execute(
            Command::for_tool("coordination_task", conflict).unwrap(),
            "note"
        )
        .is_err()
    );
    assert_eq!(run.list("note").unwrap().len(), 1);
    assert!(Command::for_tool("coordination_run", json!({"operation":"start"})).is_err());
    assert!(
        Command::for_tool(
            "coordination_message",
            json!({"operation":"decide","approval":"a","allow":true})
        )
        .is_err()
    );
    assert!(
        Command::for_tool(
            "coordination_task",
            json!({"operation":"list","kind":"worker"})
        )
        .is_err()
    );
}

#[test]
fn inspection_is_passive_and_restart_requires_new_approval() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap().join("private");
    let host = Supervisor::open(&root, "owner").unwrap();
    let id = host.create("Test", Envelope::default(), "prep").unwrap();
    let run = host.acquire(&id).unwrap();
    run.start("yes").unwrap();
    let original = run.execute(Command::Show, "view").unwrap();
    drop(run);
    drop(host);
    let host = Supervisor::open(&root, "owner").unwrap();
    host.choose(&id).unwrap();
    assert_eq!(host.observe(&id, &Command::Show).unwrap(), original);
    assert!(host.observe(&id, &Command::Pause).is_err());
    let run = host.acquire(&id).unwrap();
    assert!(run.start("yes").is_err());
    run.start("fresh").unwrap();
    assert_eq!(
        run.execute(Command::Show, "show").unwrap()["state"],
        "running"
    );
}

#[test]
fn revision_replay_is_atomic_and_retention_is_scoped() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let t = run.task(&task(), "task").unwrap();
    run.start("start").unwrap();
    let first = run.dispatch(&t, &root, "one").unwrap();
    run.launch(&first).unwrap().fail("offline").unwrap();
    run.execute(
        Command::Retain {
            worker: first.worker_id.clone(),
        },
        "retain",
    )
    .unwrap();
    std::fs::write(root.join("b"), "Revised task").unwrap();
    let reuse = || {
        run.dispatch_with(
            &t,
            &root,
            "two",
            Some(&first.worker_id),
            &json!({"input":"b"}),
        )
    };
    assert!(reuse().is_err());
    let revise = || Command::Revise {
        task: t.clone(),
        revision: 1,
        spec: task(),
    };
    assert_eq!(run.execute(revise(), "change").unwrap()["revision"], 2);
    assert_eq!(run.execute(revise(), "change").unwrap()["revision"], 2);
    assert!(run.execute(revise(), "stale").is_err());
    let next = reuse().unwrap();
    assert_eq!(first.worker_id, next.worker_id);
    assert_ne!(first.attempt_id, next.attempt_id);
    assert!(
        run.dispatch_with(
            &t,
            &root,
            "two",
            Some(&first.worker_id),
            &json!({"input":"changed"})
        )
        .is_err()
    );
    let w = run.launch(&next).unwrap();
    let stop = || Command::Stop {
        worker: first.worker_id.clone(),
    };
    assert_eq!(run.execute(stop(), "cancel").unwrap()["state"], "stopping");
    assert!(w.status().is_err());
    assert!(w.cancellation().load(std::sync::atomic::Ordering::Acquire));
    assert!(
        run.execute(
            Command::Release {
                worker: first.worker_id.clone()
            },
            "early"
        )
        .is_err()
    );
    w.fail("cancelled").unwrap();
    assert_eq!(
        run.execute(stop(), "cancel").unwrap()["disposition"],
        "stopped"
    );
    run.execute(stop(), "confirm").unwrap();
    assert_eq!(
        run.inspect("attempt", &next.attempt_id).unwrap()["state"],
        "stopped"
    );
}

#[test]
fn approved_worktree_output_is_verified_before_integration() {
    review_output(false);
}

#[test]
fn interrupted_review_reconciles_receipt() {
    review_output(true);
}

fn review_output(interrupt: bool) {
    use std::{fs, thread, time::Duration};
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let target = root.join("target");
    fs::create_dir(&target).unwrap();
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .current_dir(&target)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "commit.gpgSign=false",
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org"
                ])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        )
    };
    git(&["init", "-q"]);
    git(&["commit", "--allow-empty", "-m", "base"]);
    git(&["worktree", "add", "--detach", "../worker", "HEAD"]);
    let workspace = root.join("worker");
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Draft", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let input = run.task(&task(), "review").unwrap();
    let work = run
        .task(
            &TaskSpec {
                role: "worker".into(),
                dependencies: vec![input.clone()],
                ..task()
            },
            "change",
        )
        .unwrap();
    run.start("start").unwrap();
    assert!(run.dispatch(&work, &workspace, "too_early").is_err());
    let first = run.dispatch(&input, &root, "reader").unwrap();
    let reader = run.launch(&first).unwrap();
    assert!(reader.stage("result", "no").is_err());
    let report = reader.report("Verified", &[], "evidence").unwrap();
    let digest = run.inspect("report", &report).unwrap()["output_digest"]
        .as_str()
        .unwrap()
        .to_string();
    run.execute(
        Command::Accept {
            task: input,
            report,
            digest,
        },
        "accept_reader",
    )
    .unwrap();
    let r = run.dispatch(&work, &workspace, "dispatch").unwrap();
    let w = run.launch(&r).unwrap();
    thread::scope(|s| {
        let handle = s.spawn(|| w.stage("result.txt", "approved"));
        for _ in 0..300 {
            if handle.is_finished() {
                break;
            }
            if let Some(item) = run.list("approval").unwrap().first() {
                run.execute(
                    Command::Decide {
                        approval: item["id"].as_str().unwrap().to_owned(),
                        allow: true,
                    },
                    "grant",
                )
                .unwrap();
                break;
            }
            thread::sleep(Duration::from_millis(10))
        }
        handle.join().unwrap().unwrap()
    });
    let report = w
        .report("Created result", &["result.txt".into()], "report")
        .unwrap();
    let record = run.inspect("report", &report).unwrap();
    let review = || Command::Review {
        report: report.clone(),
    };
    let lease = run.execute(review(), "review-output").unwrap();
    assert_eq!(run.execute(review(), "review-output").unwrap(), lease);
    let release = || Command::ReleaseReview {
        lease: lease["lease_id"].as_str().unwrap().to_owned(),
    };
    if interrupt {
        // Recreate the durable state after publication but before the receipt commits.
        let db = rusqlite::Connection::open(root.join("store/state.sqlite3")).unwrap();
        assert_eq!(db.execute("UPDATE integrations SET state='preparing' WHERE id=?",
            [lease["lease_id"].as_str().unwrap()]).unwrap(), 1);
        assert_eq!(db.execute("UPDATE requests SET receipt_json=json_set(receipt_json,'$.state','pending') WHERE request_id='review-output'", []).unwrap(), 1);
        assert!(run.execute(review(), "review-output").is_err());
        // A damaged or mismatched receipt cannot authorize dropping the lease.
        let saved:String=db.query_row("SELECT receipt_json FROM requests WHERE request_id='review-output'",
            [], |r|r.get(0)).unwrap();
        db.execute("UPDATE requests SET receipt_json=json_set(receipt_json,'$.lease_id','other') WHERE request_id='review-output'", []).unwrap();
        assert!(run.execute(release(), "wrong-review").is_err());
        db.execute("UPDATE requests SET receipt_json=? WHERE request_id='review-output'",[saved]).unwrap();
        // A supervisor exit does not establish that its checkout child exited.
        use std::os::unix::fs::MetadataExt;
        let guard = root.join("store").join(format!("{}.writer", lease["lease_id"].as_str().unwrap()));
        use std::os::unix::fs::OpenOptionsExt;
        let writer = fs::File::options().create_new(true).write(true).mode(0o600).open(&guard).unwrap();
        writer.try_lock().unwrap();
        let meta = writer.metadata().unwrap();
        let identity = format!("{}:{}", meta.dev(), meta.ino());
        assert!(run.execute(release(), "missing-proof").is_err());
        db.execute("UPDATE requests SET receipt_json=json_set(receipt_json,'$.writer',?) WHERE request_id='review-output'", [identity]).unwrap();
        assert!(run.execute(release(), "live-writer").is_err());
        drop(writer);
        let old = guard.with_extension("old");
        fs::rename(&guard, &old).unwrap();
        assert!(run.execute(release(), "missing-writer").is_err());
        fs::File::create_new(&guard).unwrap();
        assert!(run.execute(release(), "wrong-writer").is_err());
        fs::rename(old, guard).unwrap();
    }
    let done = run.execute(release(), "release-review").unwrap();
    assert_eq!(run.execute(release(), "release-review").unwrap(), done);
    if interrupt {
        let settled = run.execute(Command::Receipt {request:"review-output".into()}, "inspect-review").unwrap();
        assert_eq!(settled["state"], "abandoned");
        assert_eq!(settled["lease_id"], lease["lease_id"]);
        assert_eq!(run.execute(review(), "review-output").unwrap_err().reason(), "review_abandoned");
        let db = rusqlite::Connection::open(root.join("store/state.sqlite3")).unwrap();
        assert_eq!(db.query_row("SELECT count(*) FROM integrations WHERE state!='applied'",
            [],|r|r.get::<_,i64>(0)).unwrap(),0);
    }
    let accept = || Command::Accept {
        task: work.clone(),
        report: report.clone(),
        digest: record["output_digest"].as_str().unwrap().into(),
    };
    fs::write(workspace.join("result.txt"), "unexpected").unwrap();
    assert!(run.execute(accept(), "reject").is_err());
    fs::write(workspace.join("result.txt"), "approved").unwrap();
    let accepted = run.execute(accept(), "accept").unwrap();
    assert_eq!(
        run.execute(
            Command::Receipt {
                request: "accept".into()
            },
            "lookup"
        )
        .unwrap(),
        accepted
    );
    assert!(
        run.execute(
            Command::Note {
                task: work.clone(),
                revision: 1,
                body: "changed".into()
            },
            "accept"
        )
        .is_err()
    );
    let integrate = || Command::Integrate {
        report: report.clone(),
        target: target.clone(),
    };
    fs::write(target.join("result.txt"), "conflict").unwrap();
    assert!(run.execute(integrate(), "conflict").is_err());
    fs::remove_file(target.join("result.txt")).unwrap();
    let artifact = record["output_manifest"]["files"][0]["artifact_id"]
        .as_str()
        .unwrap();
    let path = root.join("store/artifacts").join(artifact);
    let data = fs::read(&path).unwrap();
    fs::remove_file(&path).unwrap();
    assert!(run.execute(integrate(), "missing").is_err());
    assert!(!target.join("result.txt").exists());
    fs::write(&path, data).unwrap();
    let receipt = run.execute(integrate(), "apply").unwrap();
    let db = rusqlite::Connection::open(root.join("store/state.sqlite3")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM integrations WHERE state='unsettled'",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
    drop(db);
    assert_eq!(receipt["state"], "applied");
    assert_eq!(
        fs::read_to_string(target.join("result.txt")).unwrap(),
        "approved"
    );
    assert_eq!(run.execute(integrate(), "apply").unwrap(), receipt);
    // Recreate the precise cut after the target was written and before
    // the transaction recording completion. The next owner may verify
    // the target, but must never apply the change a second time.
    let lease = receipt["integration_id"].as_str().unwrap();
    let db = rusqlite::Connection::open(root.join("store/state.sqlite3")).unwrap();
    db.execute(
        "UPDATE integrations SET state='preparing' WHERE id=?",
        [lease],
    )
    .unwrap();
    db.execute(
        "UPDATE requests SET receipt_json=? WHERE run_id=? AND request_id='apply'",
        rusqlite::params![
            json!({"integration_id":lease,"state":"pending","epoch":1}).to_string(),
            id
        ],
    )
    .unwrap();
    db.execute(
        "INSERT INTO workspace_leases VALUES (?,?,NULL,?,?,'integration')",
        rusqlite::params![lease, id, report, target.to_str().unwrap()],
    )
    .unwrap();
    drop(db);
    drop(run);
    drop(host);
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let run = host.acquire(&id).unwrap();
    run.start("fresh").unwrap();
    assert!(run.execute(integrate(), "apply").is_err());
    let recover = || Command::ReconcileIntegration {
        request: "apply".into(),
    };
    fs::write(target.join("result.txt"), "different").unwrap();
    assert!(run.execute(recover(), "recover").is_err());
    assert_eq!(
        fs::read_to_string(target.join("result.txt")).unwrap(),
        "different"
    );
    fs::write(target.join("result.txt"), "approved").unwrap();
    let before = fs::metadata(target.join("result.txt"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(run.execute(recover(), "recover").unwrap(), receipt);
    assert_eq!(run.execute(integrate(), "apply").unwrap(), receipt);
    assert_eq!(
        fs::metadata(target.join("result.txt"))
            .unwrap()
            .modified()
            .unwrap(),
        before
    );
}

#[test]
fn cannot_accept_a_report_after_an_input_revision_changes() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Read", Envelope::default(), "prep").unwrap();
    let run = host.acquire(&id).unwrap();
    let source = run.task(&task(), "source").unwrap();
    let child = run
        .task(
            &TaskSpec {
                dependencies: vec![source.clone()],
                ..task()
            },
            "child",
        )
        .unwrap();
    run.start("grant").unwrap();
    let accept = |t: &str, name: &str| {
        let r = run.dispatch(t, &root, name).unwrap();
        let report = run
            .launch(&r)
            .unwrap()
            .report("Read", &[], &format!("{name}-report"))
            .unwrap();
        let digest = run.inspect("report", &report).unwrap()["output_digest"]
            .as_str()
            .unwrap()
            .to_owned();
        Command::Accept {
            task: t.to_string(),
            report,
            digest,
        }
    };
    run.execute(accept(&source, "one"), "accept-one").unwrap();
    let candidate = accept(&child, "two");
    run.execute(
        Command::Revise {
            task: source,
            revision: 1,
            spec: task(),
        },
        "revise",
    )
    .unwrap();
    assert!(run.execute(candidate, "stale").is_err());
}

#[test]
fn version_mismatch_preserves_the_unrecognized_store() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap().join("store");
    drop(Supervisor::open(&root, "owner").unwrap());
    let db = rusqlite::Connection::open(root.join("state.sqlite3")).unwrap();
    db.execute_batch("DROP TABLE supervision_meta; CREATE TABLE supervision_meta(version INTEGER); INSERT INTO supervision_meta VALUES(77);").unwrap();
    assert!(Supervisor::open(&root, "owner").is_err());
    assert_eq!(
        db.query_row("SELECT version FROM supervision_meta", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        77
    );
}

#[test]
fn abandoned_work_is_fenced_and_old_grants_cannot_be_reused() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "prep").unwrap();
    let run = host.acquire(&id).unwrap();
    let t = run.task(&task(), "add").unwrap();
    run.start("first").unwrap();
    let r = run.dispatch(&t, &root, "dispatch").unwrap();
    let worker = run.launch(&r).unwrap();
    run.execute(
        Command::Abandon {
            worker: r.worker_id.clone(),
        },
        "abandon",
    )
    .unwrap();
    assert_eq!(
        run.inspect("worker", &r.worker_id).unwrap()["shutdown_confirmed"],
        0
    );
    assert!(worker.status().is_err());
    assert!(run.dispatch(&t, &root, "retry").is_err());
    drop(worker);
    drop(run);
    drop(host);
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    host.acquire(&id).unwrap().start("second").unwrap();
    drop(host);
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let run = host.acquire(&id).unwrap();
    assert!(run.start("first").is_err());
    assert!(run.start("second").is_err());
    run.start("third").unwrap();
}

#[test]
fn wait_and_ack_receipts_survive_duplicate_requests() {
    use std::time::Duration;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("store"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "prep").unwrap();
    let run = host.acquire(&id).unwrap();
    let t = run.task(&task(), "add").unwrap();
    run.start("start").unwrap();
    let r = run.dispatch(&t, &root, "dispatch").unwrap();
    let worker = run.launch(&r).unwrap();
    let batch = std::thread::scope(|s| {
        let wait = s.spawn(|| run.check("check", Duration::from_secs(3)).unwrap());
        worker.ask("ready?", "ask").unwrap();
        wait.join().unwrap()
    });
    let ack = |reason: &str| Command::Ack {
        message: batch[0]["id"].as_str().unwrap().into(),
        reason: reason.into(),
        defer: true,
    };
    let first = run.execute(ack("defer"), "ack").unwrap();
    assert_eq!(run.execute(ack("defer"), "ack").unwrap(), first);
    assert!(run.execute(ack("alternate"), "ack").is_err());
    assert_eq!(run.check("check", Duration::ZERO).unwrap(), batch);
    assert_eq!(run.list("decision").unwrap().len(), 1);
}

#[test]
fn new_occurrence_invalidates_investigation(){
    let dir=tempfile::tempdir().unwrap();
    let root=dir.path().canonicalize().unwrap();
    let host=Supervisor::open(&root.join("store"),"owner").unwrap();
    let run_id=host.create("Read",Envelope::default(),"prep").unwrap();
    let run=host.acquire(&run_id).unwrap();
    let task_id=run.task(&task(),"task").unwrap();
    run.start("start").unwrap();
    let mut scope=json!({"bot":"atlas","item":"item","events":1,"revision":1});
    let r=run.dispatch_with(&task_id,&root,"reserve",None,&scope).unwrap();
    scope["events"]=json!(2);
    assert!(run.dispatch_with(&task_id,&root,"reserve",None,&scope).is_err());
    assert_eq!(run.list("attempt").unwrap().len(),1);
    let worker=run.launch(&r).unwrap();
    assert!(worker.read("other").is_err());
    assert!(worker.stage("out","untrusted").is_err());
}

#[test]
fn managed_takeover_preserves_start_and_requires_fresh_consent() {
    let d=tempfile::tempdir().unwrap();
    let root=d.path().canonicalize().unwrap().join("store");
    let host=Supervisor::open(&root,"owner").unwrap();
    let id=host.create("read",Envelope::default(),"prepare").unwrap();
    host.acquire(&id).unwrap().start_managed("begin").unwrap();
    let receipt=host.observe(&id,&Command::Receipt{request:"begin".into()}).unwrap();
    drop(host);
    let new=Supervisor::open(&root,"owner").unwrap();
    let run=new.acquire(&id).unwrap();
    assert!(run.start_managed("begin").is_err());
    run.start_managed("resume").unwrap();
    let renewed=new.observe(&id,&Command::Receipt{request:"resume".into()}).unwrap();
    assert_ne!(renewed["epoch"],receipt["epoch"]);
}
