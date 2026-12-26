#![cfg(unix)]
#[path = "coordination_reference/runtime_fixture.rs"]
mod runtime_fixture;
use runtime_fixture::*;
use serde_json::json;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};
use waing_host::coordination::{
    pyjson::{self, Json},
    store::Error::{Conflict, Denied, Value},
};

fn git(root: &Path, args: &[&str]) -> String {
    let result = Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(result.status.success(), "git {args:?}");
    String::from_utf8(result.stdout).unwrap().trim().into()
}
fn seed(root: &Path) {
    fs::create_dir_all(root).unwrap();
    fs::write(root.join("a"), "base").unwrap();
    fs::write(root.join("b"), "delete").unwrap();
}
fn repo(f: &Fixture) -> String {
    let w = &f.workspace;
    seed(w);
    git(w, &["init", "-q"]);
    git(w, &["add", "a", "b"]);
    git(
        w,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    );
    let base = git(w, &["rev-parse", "HEAD"]);
    f.db.execute(
        "INSERT INTO task_inputs VALUES (?,1,'digest','ready',?)",
        [
            &f.task,
            &json!({"repository":w,"base":base,"files":[]}).to_string(),
        ],
    )
    .unwrap();
    fs::write(w.join("a"), "changed").unwrap();
    fs::set_permissions(w.join("a"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_file(w.join("b")).unwrap();
    fs::write(w.join("c"), "new").unwrap();
    base
}
fn submit(f: &Fixture, base: &str, names: &[&str]) -> String {
    let body = json!({"outcome":"succeeded","summary":"done","workspace":f.workspace,"base":base,"output_revision":base,"checks":[],"artifacts":[],"blockers":[],"changed_files":names,"uncertainty":[]});
    f.store
        .submit_report(
            &f.worker,
            "submit",
            &pyjson::loads(&body.to_string()).unwrap(),
            0,
        )
        .unwrap()
}
fn assert_output(path: &Path) {
    assert_eq!(fs::read(path.join("a")).unwrap(), b"changed");
    assert_eq!(
        path.join("a").metadata().unwrap().permissions().mode() & 0o777,
        0o755
    );
    assert!(!path.join("b").exists());
    assert_eq!(fs::read(path.join("c")).unwrap(), b"new");
}
fn target(f: &Fixture, name: &str) -> PathBuf {
    let p = f.store.root().parent().unwrap().join(name);
    seed(&p);
    p
}
#[test]
fn snapshot_review_accept_integrate() {
    let f = Fixture::new();
    let s = &f.store;
    let p = &f.parent;
    let worker = &f.worker.session_id;
    let base = repo(&f);
    let id = submit(&f, &base, &["a", "b", "c"]);
    assert_eq!(
        s.review_snapshot(p, &id),
        Err(Conflict("finalized_report_required".into()))
    );
    let output = s.snapshot_output(&f.worker, worker).unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&pyjson::compact(output.get("files").unwrap()))
            .unwrap(),
        serde_json::from_str::<serde_json::Value>(include_str!(
            "coordination_reference/outputs_reference.json"
        ))
        .unwrap()
    );
    s.finalize_report(&id, true, &output).unwrap();
    let t = target(&f, "dest");
    assert_eq!(
        s.integrate(p, &id, &t),
        Err(Conflict("accepted_output_required".into()))
    );
    let lease = s.acquire_review(p, worker, &id).unwrap();
    s.release_review(p, &lease).unwrap();
    assert_eq!(
        s.release_review(p, &lease),
        Err(Denied("review_not_owned".into()))
    );
    let review = s.review_snapshot(p, &id).unwrap();
    assert_output(Path::new(item(&review, "path")));
    s.release_review(p, item(&review, "lease_id")).unwrap();
    let digest = f.sql("SELECT output_digest FROM reports");
    fs::write(f.workspace.join("a"), "edited").unwrap();
    assert_eq!(
        s.accept_report(p, &f.task, &id, &digest),
        Err(Conflict("output_changed".into()))
    );
    fs::write(f.workspace.join("a"), "changed").unwrap();
    // All declared files still match. Only the fresh snapshot sees this one.
    fs::write(f.workspace.join("undeclared"), "late").unwrap();
    assert_eq!(
        s.accept_report(p, &f.task, &id, &digest),
        Err(Conflict("output_changed".into()))
    );
    assert_eq!(f.sql("SELECT state FROM tasks"), "awaiting_review");
    assert_eq!(
        f.sql("SELECT group_concat(kind) FROM workspace_leases"),
        "candidate_review"
    );
    fs::remove_file(f.workspace.join("undeclared")).unwrap();
    s.accept_report(p, &f.task, &id, &digest).unwrap();
    fs::write(t.join("b"), "other").unwrap();
    assert_eq!(
        s.integrate(p, &id, &t),
        Err(Conflict("base_changed".into()))
    );
    assert_eq!(fs::read(t.join("a")).unwrap(), b"base");
    assert_eq!(
        f.sql("SELECT state FROM integrations ORDER BY rowid DESC LIMIT 1"),
        "unsettled"
    );
    assert_eq!(
        f.sql("SELECT CAST(count(*) AS TEXT) FROM workspace_leases"),
        "0"
    );
    fs::write(t.join("b"), "delete").unwrap();
    assert_eq!(item(&s.integrate(p, &id, &t).unwrap(), "state"), "applied");
    assert_output(&t);

}
#[test]
fn reader_without_git_and_guarded_workspace_leases() {
    let f = Fixture::new();
    let s = &f.store;
    let p = &f.parent;
    let worker = &f.worker.session_id;
    assert_eq!(
        s.snapshot_output(p, worker),
        Err(Conflict("worker_not_quiescent".into()))
    );
    let id = submit(&f, "none", &[]);
    let output = s.snapshot_output(p, worker).unwrap();
    assert_eq!(output.get("files"), Some(&Json::List(vec![])));
    s.finalize_report(&id, true, &output).unwrap();
    assert_eq!(
        s.review_snapshot(p, &id),
        Err(Conflict("input_snapshot_required".into()))
    );
    let hash = f.sql("SELECT output_digest FROM reports");
    s.accept_report(p, &f.task, &id, &hash).unwrap();
    let lease = s.acquire_review(p, worker, &id).unwrap();
    assert_eq!(
        s.integrate(p, &id, &f.workspace),
        Err(Conflict("workspace_review_active".into()))
    );
    s.release_review(p, &lease).unwrap();
    assert_eq!(
        s.integrate(&f.worker, &id, &f.workspace.join("missing")),
        Err(Value("invalid_workspace".into()))
    );
}
#[test]
fn unsafe_output_paths_and_symlinks_are_rejected() {
    let f = Fixture::new();
    let base = repo(&f);
    submit(&f, &base, &[]);
    let snapshot = || f.store.snapshot_output(&f.parent, &f.worker.session_id);
    assert_eq!(snapshot(), Err(Conflict("changed_files_mismatch".into())));
    symlink("a", f.workspace.join("link")).unwrap();
    assert_eq!(snapshot(), Err(Value("unsafe_input".into())));
    fs::remove_file(f.workspace.join("link")).unwrap();
    fs::create_dir(f.workspace.join(".agents")).unwrap();
    fs::write(f.workspace.join(".agents/x"), "x").unwrap();
    assert_eq!(snapshot(), Err(Value("unsafe_input".into())));
}
#[test]
fn selected_input_is_the_output_baseline() {
    let f = Fixture::new();
    let base = repo(&f);
    let id = submit(&f, &base, &["a", "b"]);
    let inputs = json!({"repository":f.workspace,"base":base,"files":[{"path":"c","sha256":"11507a0e2f5e69d5dfa40a62a1bd7b6ee57e6bcd85c67c9b8431b36fff21c437","mode":420}]});
    f.db.execute("UPDATE task_inputs SET body=?", [inputs.to_string()])
        .unwrap();
    let out = f
        .store
        .snapshot_output(&f.parent, &f.worker.session_id)
        .unwrap();
    assert!(matches!(out.get("files"),Some(Json::List(files)) if files.len()==2));
    f.store.finalize_report(&id, true, &out).unwrap();
}

#[test]
fn failure_after_one_replacement_keeps_the_bytes_and_unsettled_journal() {
    let f = Fixture::new();
    let base = repo(&f);
    let id = submit(&f, &base, &["a", "b", "c"]);
    let s = &f.store;
    let p = &f.parent;
    let output = s.snapshot_output(p, &f.worker.session_id).unwrap();
    s.finalize_report(&id, true, &output).unwrap();
    s.accept_report(p, &f.task, &id, &f.sql("SELECT output_digest FROM reports"))
        .unwrap();
    // A duplicate entry deterministically changes the second base after
    // preflight, without relying on the timing of an external writer.
    let mut manifest = f.rows("SELECT output_manifest FROM reports");
    let first = manifest["files"][0].clone();
    manifest["files"] = json!([first, first]);
    f.db.execute(
        "UPDATE reports SET output_manifest=?",
        [manifest.to_string()],
    )
    .unwrap();
    let t = target(&f, "partial");
    assert_eq!(
        s.integrate(p, &id, &t),
        Err(Conflict("base_changed".into()))
    );
    assert_eq!(fs::read(t.join("a")).unwrap(), b"changed");
    assert_eq!(f.sql("SELECT state FROM integrations"), "unsettled");
    assert_eq!(
        f.sql("SELECT CAST(count(*) AS TEXT) FROM workspace_leases"),
        "0"
    );
}
