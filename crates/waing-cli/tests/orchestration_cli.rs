#![cfg(unix)]
use serde_json::Value;
use std::process::Command;

#[test]
fn planning_replay_and_role_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let call = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear()
            .env("HOME", &home)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&home)
            .arg("orchestration")
            .args(args)
            .arg("--json")
            .output()
            .unwrap();
        serde_json::from_slice::<Value>(&output.stdout).unwrap_or_else(|_| panic!("{output:?}"))
    };
    assert_eq!(call(&["help"])["version"], 1);
    let args = ["run", "create", "--goal", "Check", "--request-id", "prep"];
    let first = call(&args);
    let id = first["result"]["run_id"].as_str().unwrap();
    assert_eq!(call(&args), first);
    let other = call(&["run", "create", "--goal", "Changed", "--request-id", "prep"]);
    assert_eq!(other["error"]["code"], "preparation_changed");
    assert_eq!(
        call(&["run", "show", "--run", id])["result"]["state"],
        "planning"
    );
    assert_eq!(
        call(&["run", "start", "--run", id, "--foreground"])["error"]["code"],
        "approval_required"
    );
    assert_eq!(
        call(&["run", "start", "--run", id, "--managed"])["error"]["code"],
        "managed_unavailable"
    );
}

#[test]
fn skill_text_never_grants_worker_authority(){
    let guide=include_str!("../../../resources/skills/coordination/SKILL.md");
    let research=include_str!("../../../resources/skills/researching-with-evidence/SKILL.md");
    assert!(guide.contains("selected input") && !guide.contains("waing_worker.start"));
    assert!(research.contains("unavailable") && research.contains("does not install"));
    for (family,action) in [("waing_worker","start"),("coordination_task","integrate"),("research","discover")]{
        assert!(waing_host::orchestration::Command::for_tool(family,serde_json::json!({"operation":action})).is_err());
    }
}
