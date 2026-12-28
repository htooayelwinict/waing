#![cfg(unix)]
use serde_json::Value;
use std::process::Command;

#[test]
fn killing_a_foreground_owner_fences_the_worker_and_preserves_mail() {
    recover_mail(false, false);
}

#[test]
fn large_returned_batch_survives_takeover_and_replay() {
    recover_mail(true, false);
}

#[test]
fn denial_replay_preserves_exit() {
    recover_mail(true, true);
}

fn recover_mail(large_batch: bool, deny: bool) {
    use std::io::{BufRead, BufReader};
    use std::process::{Child, Stdio};
    struct Owner(Child);
    impl Drop for Owner {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let home = dir.path().canonicalize().unwrap();
    let cmd = |args: &[&str]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_waing"));
        c.env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&home)
            .arg("orchestration")
            .args(args)
            .arg("--json")
            .stdout(Stdio::piped());
        c
    };
    let call = |args: &[&str]| {
        let out = cmd(args).output().unwrap();
        let body: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(body["ok"], true, "{body}");
        body["result"].clone()
    };
    std::fs::write(home.join("spec.json"),r#"{"title":"Read","instructions":"Review","acceptance":["Evidence"],"role":"reader","dependencies":[]}"#).unwrap();
    let run = call(&["run", "create", "--goal", "Interrupt"]);
    let id = run["run_id"].as_str().unwrap();
    let task = call(&["task", "create", "--run", id, "--spec-file", "spec.json"]);
    let start = |req: &str| {
        let mut owner = Owner(
            cmd(&[
                "run",
                "start",
                "--run",
                id,
                "--foreground",
                "--approve",
                "--request-id",
                req,
            ])
            .spawn()
            .unwrap(),
        );
        let mut line = String::new();
        BufReader::new(owner.0.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&line).unwrap()["ok"],
            true,
            "{line}"
        );
        owner
    };
    let owner = start("initial");
    let mut args = vec![
        "worker",
        "start",
        "--run",
        id,
        "--task",
        task["task_id"].as_str().unwrap(),
        "--input",
        "spec.json",
        "--workspace",
        ".",
        "--approve",
        "--request-id",
        "worker",
    ];
    if large_batch {
        // A worker waiting for a reply can consume guidance immediately.
        // Keep the mailbox unread by waiting for a separate read grant.
        args.push("--confirm-read");
    } else {
        args.extend(["--question", "Continue?"]);
    }
    let mut worker = cmd(&args).spawn().unwrap();
    let batch = if large_batch {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let approvals = call(&["approval", "list", "--run", id]);
            if !approvals["items"].as_array().unwrap().is_empty() {
                break approvals["items"].clone();
            }
            assert!(
                std::time::Instant::now() < deadline,
                "missing read approval"
            );
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    } else {
        call(&[
            "message",
            "check",
            "--run",
            id,
            "--wait-ms",
            "5000",
            "--request-id",
            "batch",
        ])
    };
    if deny {
        call(&["approval","deny","--run",id,"--approval",batch[0]["id"].as_str().unwrap(),"--request-id","deny"]);
        let first = worker.wait_with_output().unwrap();
        let retry = cmd(&args).output().unwrap();
        assert!(!first.status.success());
        assert_eq!(first.status.code(), retry.status.code());
        let error = |out: &[u8]| serde_json::from_slice::<Value>(out).unwrap()["error"].clone();
        assert_eq!(error(&first.stdout), error(&retry.stdout));
        drop(owner);
        let _resumed = start("restart-after-denial");
        let replay = cmd(&args).output().unwrap();
        assert_eq!(first.status.code(), replay.status.code());
        assert_eq!(error(&first.stdout), error(&replay.stdout));
        assert_eq!(call(&["worker","list","--run",id])["items"].as_array().unwrap().len(),1);
        return;
    }

    let attempt = batch[0]["attempt_id"].as_str().unwrap();
    let guidance = "A".repeat(4096);
    for i in 0..if large_batch { 16 } else { 0 } {
        call(&[
            "message",
            "send",
            "--run",
            id,
            "--to",
            attempt,
            "--body",
            &guidance,
            "--request-id",
            &format!("guidance-{i}"),
        ]);
    }
    drop(owner);
    assert!(!worker.wait().unwrap().success());
    let show = || call(&["dispatch", "show", "--run", id, "--attempt", attempt]);
    let waiting = if large_batch {
        "waiting_approval"
    } else {
        "waiting_reply"
    };
    assert_eq!(show()["state"], waiting);
    let _again = start("fresh");
    assert_eq!(show()["state"], "outcome_unknown");
    if large_batch {
        let check = || call(&["message", "check", "--run", id, "--request-id", "recovered"]);
        let recovered = check();
        let messages = recovered.as_array().unwrap();
        assert_eq!(messages.len(), 16);
        assert!(messages.iter().all(|msg| msg["body"] == guidance));
        assert_eq!(check(), recovered);
    }
    assert_eq!(call(&args)["state"], "outcome_unknown");
    if !large_batch {
        assert_eq!(
            call(&["message", "check", "--run", id, "--request-id", "batch"]),
            batch
        );
    }
    assert_eq!(
        call(&["worker", "list", "--run", id])["items"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
