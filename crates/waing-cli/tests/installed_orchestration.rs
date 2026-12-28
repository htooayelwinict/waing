//! Runs only against a staged native package, in a private temporary profile.
#![cfg(unix)]
use serde_json::Value;
use std::{
    io::{BufRead, BufReader},
    process::{Child, Command, Stdio},
};

struct Owner(Child);
impl Drop for Owner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
#[test]
#[ignore = "requires an authorized staged native package"]
fn installed_reader_replay_and_finish() {
    let source = std::env::var_os("WAING_INSTALLED_BIN").unwrap();
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().canonicalize().unwrap();
    let prefix = home.join("waing");
    let installer = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../distribution/native/install-rust.sh"
    );
    let install = |verb: &str, source: &std::ffi::OsStr| {
        let status = Command::new("/bin/sh")
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .arg(installer)
            .arg(verb)
            .arg(source)
            .arg(&prefix)
            .status()
            .unwrap();
        assert!(status.success());
    };
    install("install", &source);
    let cmd = |args: &[&str]| {
        let mut c = Command::new(prefix.join("bin/waing"));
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
        assert!(out.status.success(), "{body}");
        body["result"].clone()
    };
    std::fs::write(home.join("spec.json"),r#"{"title":"Inspect","instructions":"Read one note","acceptance":["Evidence"],"role":"reader","dependencies":[]}"#).unwrap();
    std::fs::write(home.join("note"), "Cedar").unwrap();
    let run = call(&["run", "create", "--goal", "Review", "--max-workers", "2"]);
    let id = run["run_id"].as_str().unwrap();
    let mut owner = Owner(
        cmd(&["run", "start", "--run", id, "--foreground", "--approve"])
            .spawn()
            .unwrap(),
    );
    let mut ready = String::new();
    let mut events = BufReader::new(owner.0.stdout.take().unwrap());
    events.read_line(&mut ready).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&ready).unwrap()["result"]["state"],
        "running"
    );
    let args = [
        "worker",
        "start",
        "--run",
        id,
        "--spec-file",
        "spec.json",
        "--input",
        "note",
        "--workspace",
        ".",
        "--approve",
        "--request-id",
        "read",
    ];
    let result = call(&args);
    assert_eq!(result, call(&args));
    let report = result["report_id"].as_str().unwrap();
    let task = result["task_id"].as_str().unwrap();
    let worker = result["worker_id"].as_str().unwrap();
    let read = call(&["worker", "read", "--run", id, "--worker", worker]);
    assert!(read["text"].as_str().unwrap().contains("Cedar"));
    let evidence = call(&["report", "show", "--run", id, "--report", report]);
    let digest = evidence["output_digest"].as_str().unwrap();
    call(&[
        "task", "accept", "--run", id, "--task", task, "--report", report, "--digest", digest,
    ]);
    call(&["worker", "release", "--run", id, "--worker", worker]);
    let batch = call(&["message", "inbox", "--run", id]);
    for message in batch.as_array().unwrap() {
        call(&[
            "message",
            "ack",
            "--run",
            id,
            "--id",
            message["id"].as_str().unwrap(),
            "--reason",
            "verified",
        ]);
    }
    call(&[
        "run",
        "finish",
        "--run",
        id,
        "--verification",
        "Verified Cedar",
    ]);
    let mut final_event = String::new();
    events.read_line(&mut final_event).unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&final_event).unwrap()["result"]["state"],
        "completed"
    );
    assert!(owner.0.wait().unwrap().success());
    assert_eq!(call(&["run", "show", "--run", id])["state"], "completed");
    install("remove", prefix.as_os_str());
}

#[test]
fn managed_and_foreground_owners_exclude_each_other() {
    let home=tempfile::tempdir_in("/tmp").unwrap();
    let home=home.path().canonicalize().unwrap();
    let agent=home.join("agent");
    let cmd=|args:&[&str]| {
        let mut c=Command::new(env!("CARGO_BIN_EXE_waing"));
        c.env_clear().env("HOME",&home).env("WAING_CODING_AGENT_DIR",&agent)
            .env("PATH","/usr/bin:/bin").current_dir(&home)
            .args(args).stdout(Stdio::piped());
        c
    };
    let create=cmd(&["orchestration","run","create","--goal","Review","--json"]).output().unwrap();
    let run=serde_json::from_slice::<Value>(&create.stdout).unwrap()["result"]["run_id"].as_str().unwrap().to_owned();
    let start=["orchestration","run","start","--run",&run,"--managed","--approve","--request-id","start"];
    assert!(!cmd(&start).output().unwrap().status.success());
    let mut owner=Owner(cmd(&["--waingd",agent.to_str().unwrap()]).spawn().unwrap());
    let socket=agent.join("coordination/managed.sock");
    for _ in 0..100 {
        if socket.exists() || owner.0.try_wait().unwrap().is_some(){break}
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    if !cfg!(feature="managed-runs"){
        assert!(!socket.exists());
        return
    }
    assert!(socket.exists());
    assert!(!cmd(&["orchestration","run","start","--run",&run,"--foreground","--approve"]).output().unwrap().status.success());
    let lifecycle=cmd(&["orchestration","service","stop"]).output().unwrap();
    assert!(!lifecycle.status.success(), "internal service stop was reachable through the public parser");
    let first=cmd(&start).output().unwrap();
    assert!(first.status.success(),"{}",String::from_utf8_lossy(&first.stdout));
    assert_eq!(first.stdout,cmd(&start).output().unwrap().stdout);
    {
        use std::{io::Write,os::unix::net::UnixStream};
        let mut channel=BufReader::new(UnixStream::connect(&socket).unwrap());
        let mut greeting=String::new();
        channel.read_line(&mut greeting).unwrap();
        let hello:Value=serde_json::from_str(&greeting).unwrap();
        let body=serde_json::json!({"waingd":1,"instance":hello["instance"],"request":{
            "run":run,"request-id":"inspect","action":"assignment","binding":{"operation":"receipt","request":"start"}
        }});
        writeln!(channel.get_mut(),"{}",body).unwrap();
        let mut response=String::new();
        channel.read_line(&mut response).unwrap();
        let result:Value=serde_json::from_str(&response).unwrap();
        assert_eq!(result["ok"],true,"{result}");
    }
    let attempt=cmd(&["orchestration","run","pause","--approve"]).output().unwrap();
    assert!(!attempt.status.success());
    assert!(cmd(&["orchestration","run","show","--run",&run]).output().unwrap().status.success());
    owner.0.kill().unwrap();
    owner.0.wait().unwrap();
    assert!(!cmd(&start).output().unwrap().status.success());
    assert!(!cmd(&["orchestration","run","pause","--run",&run,"--approve"]).output().unwrap().status.success());
    // A dead service must be observable without clearing its endpoint or
    // silently executing a mutation in another owner.
    let status=cmd(&["service","status"]).output().unwrap();
    assert!(status.status.success(),"{}",String::from_utf8_lossy(&status.stderr));
    assert_eq!(serde_json::from_slice::<Value>(&status.stdout).unwrap()["host"],"offline");
    assert!(socket.exists());
    let mut foreground=Owner(cmd(&["orchestration","run","start","--run",&run,"--foreground","--approve","--request-id","fresh"]).spawn().unwrap());
    let mut line=String::new();
    BufReader::new(foreground.0.stdout.take().unwrap()).read_line(&mut line).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&line).unwrap()["ok"],true);
    assert!(!socket.exists());
    assert!(cmd(&["orchestration","run","show","--run",&run]).output().unwrap().status.success());
}

#[cfg(feature="managed-runs")]
#[test]
fn stopping_managed_owner_interrupts_an_unanswered_worker() {
    use std::time::{Duration,Instant};
    let tmp=tempfile::tempdir_in("/tmp").unwrap();
    let home=tmp.path().canonicalize().unwrap();
    let agent=home.join("agent");
    let cmd=|args:&[&str]| {
        let mut c=Command::new(env!("CARGO_BIN_EXE_waing"));
        c.env_clear().env("HOME",&home).env("WAING_CODING_AGENT_DIR",&agent)
            .env("PATH","/usr/bin:/bin").current_dir(&home)
            .args(args).stdout(Stdio::piped());
        c
    };
    let create=cmd(&["orchestration","run","create","--goal","Review"]).output().unwrap();
    let run=serde_json::from_slice::<Value>(&create.stdout).unwrap()["result"]["run_id"].as_str().unwrap().to_owned();
    let mut owner=Owner(cmd(&["--waingd",agent.to_str().unwrap()]).spawn().unwrap());
    for _ in 0..100 {
        if agent.join("coordination/managed.sock").exists(){break}
        std::thread::sleep(Duration::from_millis(30));
    }
    assert!(cmd(&["orchestration","run","start","--run",&run,"--managed","--approve"]).output().unwrap().status.success());
    std::fs::write(home.join("spec.json"),r#"{"title":"Inspect","instructions":"Read one note","acceptance":["Evidence"],"role":"reader","dependencies":[]}"#).unwrap();
    std::fs::write(home.join("note"),"fixture").unwrap();
    let mut reader=Owner(cmd(&["orchestration","worker","start","--run",&run,"--spec-file","spec.json",
        "--workspace",".","--input","note","--question","Which file?","--approve"]).spawn().unwrap());
    let batch=cmd(&["orchestration","message","check","--wait-ms","5000","--run",&run]).output().unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&batch.stdout).unwrap()["result"][0]["kind"],"question");
    let began=Instant::now();
    let stop=cmd(&["service","stop","--approve"]).output().unwrap();
    assert!(stop.status.success(),"{}",String::from_utf8_lossy(&stop.stderr));
    assert!(began.elapsed()<Duration::from_secs(10));
    assert!(owner.0.wait().unwrap().success());
    let _=reader.0.wait().unwrap();
    assert!(!agent.join("coordination/managed.sock").exists());
}
