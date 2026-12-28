#![cfg(unix)]
use serde_json::json;
use std::{fs, time::Duration};
use waing_host::orchestration::{Command, Envelope, Supervisor, TaskSpec};

fn reader() -> TaskSpec {
    TaskSpec {
        title: "Review".into(),
        instructions: "Read the selected note".into(),
        acceptance: vec!["One note".into()],
        role: "reader".into(),
        dependencies: vec![],
    }
}

#[test]
fn interrupted_check_preserves_mail_and_limits_without_a_second_launch() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let profile = root.join("profile");
    let host = Supervisor::open(&profile, "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("approve").unwrap();
    let r = run.dispatch(&task, &root, "launch").unwrap();
    let worker = run.launch(&r).unwrap();
    let msg = worker.ask("Which file?", "ask").unwrap();
    let batch = run.check("check", Duration::ZERO).unwrap();
    assert_eq!(batch[0]["id"], msg);
    assert_eq!(run.check("repeat", Duration::ZERO).unwrap(), batch);
    assert_eq!(run.execute(Command::Show, "view").unwrap()["wake_count"], 1);
    drop(worker);
    drop(run);
    drop(host);

    let host = Supervisor::open(&profile, "owner").unwrap();
    let run = host.acquire(&id).unwrap();
    assert_eq!(run.check("check", Duration::ZERO).unwrap(), batch);
    assert_eq!(
        run.execute(Command::Show, "view").unwrap()["attempt_count"],
        1
    );
    assert_eq!(run.execute(Command::Show, "view").unwrap()["wake_count"], 1);
    assert_eq!(
        run.inspect("attempt", &r.attempt_id).unwrap()["state"],
        "outcome_unknown"
    );
    run.start("fresh").unwrap();
    assert_eq!(run.dispatch(&task, &root, "launch").unwrap(), r);
    assert!(run.launch(&r).is_err());
    assert!(run.dispatch(&task, &root, "replacement").is_err());
    assert!(
        run.execute(
            Command::Reply {
                question: msg.clone(),
                body: "note".into()
            },
            "reply"
        )
        .is_err()
    );
    let ack = || Command::Ack {
        message: msg.clone(),
        reason: "Owner exited".into(),
        defer: false,
    };
    let receipt = run.execute(ack(), "ack").unwrap();
    assert_eq!(run.execute(ack(), "ack").unwrap(), receipt);
    assert_eq!(run.check("check", Duration::ZERO).unwrap(), batch);
    assert_eq!(run.check("after", Duration::ZERO).unwrap(), json!([]));
}

#[test]
fn changed_input_cannot_be_read_on_an_approved_attempt() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    fs::write(root.join("note"), "original").unwrap();
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let id = host.create("Read", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("approve").unwrap();
    let binding = json!({"input":"note","backend":"native"});
    let r = run
        .dispatch_with(&task, &root, "launch", None, &binding)
        .unwrap();
    let worker = run.launch(&r).unwrap();
    fs::write(root.join("note"), "changed").unwrap();
    assert!(worker.read("note").is_err());
    fs::write(root.join("other"), "different").unwrap();
    assert!(worker.read("other").is_err());
    fs::write(root.join("note"), "original").unwrap();
    assert_eq!(worker.read("note").unwrap(), "original");
    assert_eq!(
        run.dispatch_with(&task, &root, "launch", None, &binding)
            .unwrap(),
        r
    );
}

#[test]
fn a_stopped_owner_cannot_authorize_the_next_epoch() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let id = host.create("Inspect", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("start").unwrap();
    let r = run.dispatch(&task, &root, "launch").unwrap();
    let worker = run.launch(&r).unwrap();
    run.execute(Command::Pause, "pause").unwrap();
    assert!(worker.read("note").is_err());
    run.execute(Command::Resume, "resume").unwrap();
    assert!(worker.status().is_err());
    assert!(run.dispatch(&task, &root, "replacement").is_err());
}

#[test]
fn separate_read_approval_is_required_and_wait_time_is_excluded() {
    use std::thread;
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    fs::write(root.join("note"), "original").unwrap();
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let bounds = Envelope {
        active_timeout_seconds: 2,
        ..Envelope::default()
    };
    let id = host.create("Read", bounds, "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("approve").unwrap();
    let binding = json!({"input":"note","confirm_read":"true","backend":"native"});
    let r = run
        .dispatch_with(&task, &root, "launch", None, &binding)
        .unwrap();
    let worker = run.launch(&r).unwrap();
    assert!(worker.read("note").is_err());
    thread::scope(|s| {
        let pending =
            s.spawn(|| worker.approve("read", &json!({"path":"note"}), "read", &["read"]));
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let id = loop {
            if let Some(item) = run.list("approval").unwrap().first() {
                break item["id"].as_str().unwrap().to_owned();
            }
            assert!(std::time::Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        };
        thread::sleep(Duration::from_millis(2200));
        run.execute(
            Command::Decide {
                approval: id,
                allow: true,
            },
            "decision",
        )
        .unwrap();
        assert!(pending.join().unwrap().unwrap());
        let saved = run
            .execute(
                Command::Receipt {
                    request: "decision".into(),
                },
                "read-back",
            )
            .unwrap();
        assert_eq!(saved["approved"], true);
        assert!(
            run.execute(
                Command::Decide {
                    approval: "different".into(),
                    allow: true
                },
                "decision"
            )
            .is_err()
        );
    });
    assert_eq!(worker.read("note").unwrap(), "original");
    assert!(worker.read("note").is_err());
}

#[test]
fn a_full_wake_budget_still_allows_manual_readback() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let id = host
        .create(
            "Inspect",
            Envelope {
                max_parent_wakes: 1,
                ..Envelope::default()
            },
            "plan",
        )
        .unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("approve").unwrap();
    let r = run.dispatch(&task, &root, "launch").unwrap();
    let worker = run.launch(&r).unwrap();
    let question = worker.ask("Which file?", "ask").unwrap();
    run.check("check", Duration::ZERO).unwrap();
    run.execute(
        Command::Reply {
            question: question.clone(),
            body: "note".into(),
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
    let reply = worker.check("read", Duration::ZERO).unwrap();
    worker
        .acknowledge(reply[0]["id"].as_str().unwrap(), "received")
        .unwrap();
    worker.report("Reviewed", &[], "report").unwrap();
    let batch = run.check("next", Duration::ZERO).unwrap();
    assert_eq!(batch[0]["kind"], "report");
    assert_eq!(
        run.execute(Command::Show, "inspect").unwrap()["wake_count"],
        1
    );
}

#[test]
fn failed_worker_preserves_unread_guidance_for_the_owner() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let id = host.create("Review", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("start").unwrap();
    let r = run.dispatch(&task, &root, "launch").unwrap();
    let worker = run.launch(&r).unwrap();
    run.execute(
        Command::Send {
            attempt: r.attempt_id.clone(),
            body: "Check the new file".into(),
        },
        "send",
    )
    .unwrap();
    worker.fail("denied").unwrap();
    let inbox = run.check("inbox", Duration::ZERO).unwrap();
    assert_eq!(inbox[0]["kind"], "review");
    assert_eq!(inbox[0]["body"], "Check the new file");
    assert_eq!(inbox[0]["attempt_id"], r.attempt_id);
    run.execute(
        Command::Ack {
            message: inbox[0]["id"].as_str().unwrap().into(),
            reason: "Recorded for revision".into(),
            defer: false,
        },
        "ack",
    )
    .unwrap();
    assert_eq!(run.check("after", Duration::ZERO).unwrap(), json!([]));
    let db = rusqlite::Connection::open(root.join("profile/state.sqlite3")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT count(*) FROM deliveries WHERE acknowledged_at IS NULL",
            [],
            |r| r.get::<_, i64>(0)
        )
        .unwrap(),
        0
    );
}

#[test]
fn reader_report_ignores_unrelated_git_changes_and_invalid_reports_do_not_strand_work() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let workspace = root.join("repo");
    fs::create_dir(&workspace).unwrap();
    let git = |args: &[&str]| {
        assert!(
            std::process::Command::new("git")
                .current_dir(&workspace)
                .args([
                    "-c",
                    "core.hooksPath=/dev/null",
                    "-c",
                    "user.name=Fixture",
                    "-c",
                    "user.email=fixture@example.org",
                    "-c",
                    "commit.gpgSign=false"
                ])
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        )
    };
    git(&["init", "-q"]);
    git(&["commit", "--allow-empty", "-m", "Base"]);
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let id = host.create("Review", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("start").unwrap();
    let r = run.dispatch(&task, &workspace, "launch").unwrap();
    let worker = run.launch(&r).unwrap();
    fs::write(workspace.join("extra"), "unrelated").unwrap();
    assert!(worker.report("reviewed", &[], "report").is_ok());
    let other = run.task(&reader(), "other").unwrap();
    let second = run.dispatch(&other, &root, "other-launch").unwrap();
    let worker = run.launch(&second).unwrap();
    assert!(worker.report("", &[], "empty").is_err());
    assert_eq!(
        run.inspect("attempt", &second.attempt_id).unwrap()["state"],
        "failed"
    );
    run.execute(
        Command::Release {
            worker: second.worker_id,
        },
        "release",
    )
    .unwrap();
    run.execute(
        Command::Revise {
            task: other,
            revision: 1,
            spec: reader(),
        },
        "revise",
    )
    .unwrap();
}

#[test]
fn full_inbox_cannot_prevent_takeover_or_lose_the_first_stop_receipt() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let profile = root.join("profile");
    let host = Supervisor::open(&profile, "owner").unwrap();
    let id = host.create("Review", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let first = run.task(&reader(), "first").unwrap();
    let second = run.task(&reader(), "second").unwrap();
    run.start("start").unwrap();
    let one = run.dispatch(&first, &root, "one").unwrap();
    let two = run.dispatch(&second, &root, "two").unwrap();
    let w = run.launch(&one).unwrap();
    let other = run.launch(&two).unwrap();
    w.ask("Proceed?", "question").unwrap();
    for i in 0..256 {
        run.execute(
            Command::Send {
                attempt: one.attempt_id.clone(),
                body: format!("guidance {i}"),
            },
            &format!("send-{i}"),
        )
        .unwrap();
    }
    assert!(
        run.execute(
            Command::Send {
                attempt: one.attempt_id.clone(),
                body: "overflow".into()
            },
            "overflow"
        )
        .is_err()
    );
    let stop = || Command::Stop {
        worker: two.worker_id.clone(),
    };
    assert_eq!(
        run.execute(stop(), "initial-stop").unwrap()["state"],
        "stopping"
    );
    drop(w);
    drop(other);
    drop(run);
    drop(host);
    let host = Supervisor::open(&profile, "owner").unwrap();
    let run = host.acquire(&id).unwrap();
    assert_eq!(
        run.inspect("attempt", &one.attempt_id).unwrap()["state"],
        "outcome_unknown"
    );
    run.start("fresh").unwrap();
    let stopped = run.execute(stop(), "confirm-stop").unwrap();
    assert_eq!(run.execute(stop(), "initial-stop").unwrap(), stopped);
    let mut seen = Vec::new();
    for n in 0..3 {
        let batch = run.check(&format!("batch-{n}"), Duration::ZERO).unwrap();
        for item in batch.as_array().unwrap() {
            seen.push(item["body"].as_str().unwrap().to_owned());
            let message = item["id"].as_str().unwrap().to_owned();
            run.execute(
                Command::Ack {
                    message,
                    reason: "Review".into(),
                    defer: false,
                },
                &format!("ack-{}", seen.len()),
            )
            .unwrap();
        }
    }
    assert_eq!(seen.len(), 257);
    assert_eq!(seen[0], "Proceed?");
    for i in 0..256 {
        assert_eq!(seen[i + 1], format!("guidance {i}"));
    }
    assert_eq!(run.check("empty", Duration::ZERO).unwrap(), json!([]));
}

#[test]
fn a_plain_reader_has_no_git_snapshot_and_can_still_finish() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path().canonicalize().unwrap();
    let host = Supervisor::open(&root.join("profile"), "owner").unwrap();
    let id = host.create("Review", Envelope::default(), "plan").unwrap();
    let run = host.acquire(&id).unwrap();
    let task = run.task(&reader(), "task").unwrap();
    run.start("start").unwrap();
    let r = run.dispatch(&task, &root, "launch").unwrap();
    let report = run
        .launch(&r)
        .unwrap()
        .report("Verified", &[], "report")
        .unwrap();
    let record = run.inspect("report", &report).unwrap();
    assert!(
        run.execute(
            Command::Review {
                report: report.clone()
            },
            "review"
        )
        .is_err()
    );
    run.execute(
        Command::Accept {
            task,
            report,
            digest: record["output_digest"].as_str().unwrap().into(),
        },
        "accept",
    )
    .unwrap();
    run.execute(
        Command::Release {
            worker: r.worker_id,
        },
        "release",
    )
    .unwrap();
    let batch = run.check("check", Duration::ZERO).unwrap();
    run.execute(
        Command::Ack {
            message: batch[0]["id"].as_str().unwrap().into(),
            reason: "Verified".into(),
            defer: false,
        },
        "ack",
    )
    .unwrap();
    run.execute(
        Command::Finish {
            verification: "Evidence checked".into(),
        },
        "finish",
    )
    .unwrap();
}
