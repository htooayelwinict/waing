#![cfg(unix)]
#[path = "coordination_reference/runtime_fixture.rs"]
mod runtime_fixture;
use runtime_fixture::*;
use serde_json::json;
use waing_host::coordination::{
    pyjson::{self, Json},
    reports::*,
    store::Error::{Conflict, Denied, Value},
};
fn data(f: &Fixture) -> serde_json::Value {
    json!({"outcome":"succeeded","summary":"é","workspace":f.workspace,"base":"base","output_revision":"head","checks":[{"name":"test","result":"ok"}],"artifacts":[],"blockers":[],"changed_files":[],"uncertainty":[]})
}
fn j(v: serde_json::Value) -> Json {
    pyjson::loads(&v.to_string()).unwrap()
}
fn manifest() -> Json {
    j(json!({"base":"base","files":[]}))
}
fn reference() -> serde_json::Value {
    serde_json::from_str(include_str!(
        "coordination_reference/reports_reference.json"
    ))
    .unwrap()
}
#[test]
fn report_schema_and_validation_order() {
    let f = Fixture::new();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&pyjson::compact(&report_schema())).unwrap(),
        reference()["schema"]
    );
    let mut v = data(&f);
    let check = |v: serde_json::Value, error: &str| {
        assert_eq!(
            f.store.submit_report(&f.parent, "request", &j(v), 0),
            Err(Value(error.into()))
        )
    };
    check(json!({}), "invalid_report_fields");
    for (key, bad, error) in [
        ("outcome", json!("ok"), "explicit_outcome_required"),
        ("summary", json!("  "), "invalid_text"),
        ("checks", json!(false), "invalid_report_list"),
        ("changed_files", json!([1]), "invalid_text"),
        ("checks", json!([{"name":"check"}]), "invalid_report_check"),
        (
            "checks",
            json!([{"name":"check","result":false}]),
            "invalid_text",
        ),
        (
            "uncertainty",
            json!(vec!["a".repeat(65536); 16]),
            "report_too_large",
        ),
    ] {
        let mut wrong = v.clone();
        wrong[key] = bad;
        check(wrong, error)
    }
    assert_eq!(
        f.store.submit_report(&f.parent, "r", &j(v.clone()), 0),
        Err(Denied("worker_required".into()))
    );
    v["workspace"] = json!("other");
    assert_eq!(
        f.store.submit_report(&f.worker, "r", &j(v), 1),
        Err(Conflict("workspace_changed".into()))
    );
}
#[test]
fn settlement_and_acceptance_match_python() {
    let f = Fixture::new();
    let s = &f.store;
    let submit = || {
        s.submit_report(&f.worker, "submit", &j(data(&f)), 0)
            .unwrap()
    };
    let id = submit();
    assert_eq!(submit(), id);
    assert_eq!(
        s.submit_report(&f.worker, "new", &j(data(&f)), 0),
        Err(Conflict("attempt_not_reporting".into()))
    );
    assert_eq!(
        s.finalize_report(&id, false, &Json::Null),
        Err(Value("invalid_output_manifest".into()))
    );
    assert_eq!(
        s.finalize_report(&id, false, &manifest()),
        Err(Conflict("tools_active".into()))
    );
    assert_eq!(
        s.finalize_report(&id, true, &j(json!({"base":"wrong","files":[]}))),
        Err(Conflict("output_changed".into()))
    );
    s.finalize_report(&id, true, &manifest()).unwrap();
    s.finalize_report(&id, true, &manifest()).unwrap();
    let digest = f.sql("SELECT output_digest FROM reports");
    assert_eq!(f.sql("SELECT state FROM tasks"), "awaiting_review");
    assert_eq!(
        f.sql("SELECT kind FROM workspace_leases"),
        "candidate_review"
    );
    assert_eq!(
        s.accept_report_with(&f.parent, &f.task, &id, "bad", |_, _| panic!()),
        Err(Conflict("output_changed".into()))
    );
    assert_eq!(
        s.accept_report_with(&f.parent, &f.task, &id, &digest, |_, _| {
            f.db.execute("DELETE FROM workspace_leases WHERE kind='acceptance:1'", [])
                .unwrap();
            Ok(manifest())
        }),
        Err(Conflict("acceptance_lease_lost".into()))
    );
    s.accept_report_with(&f.parent, &f.task, &id, &digest, |worker, m| {
        assert_eq!(string(worker, "workspace"), f.workspace.to_str().unwrap());
        assert_eq!(*m, manifest());
        Ok(manifest())
    })
    .unwrap();
    s.accept_report_with(&f.parent, &f.task, &id, &digest, |_, _| panic!())
        .unwrap();
    assert_eq!(f.rows("SELECT json_array(r.state,r.output_manifest,r.output_digest,t.state,t.accepted_report_id=r.id,a.state,w.state,m.kind,d.kind,(SELECT count(*) FROM artifacts),(SELECT count(*) FROM workspace_leases)) FROM reports r,tasks t,attempts a,workers w,messages m,decisions d"),reference()["row"]);
}
#[test]
fn late_guidance_invalidates_only_quiescent_candidates() {
    let f = Fixture::new();
    let s = &f.store;
    let g = s.send(&f.parent, ATT, "wait", "g").unwrap();
    let submit = |wm| s.submit_report(&f.worker, "submit", &j(data(&f)), wm);
    assert_eq!(submit(4), Err(Conflict("guidance_unprocessed".into())));
    s.process(&f.worker, &g, "read").unwrap();
    s.ack(&f.worker, &[&g], &[]).unwrap();
    assert_eq!(submit(0), Err(Conflict("guidance_unprocessed".into())));
    let id = submit(4).unwrap();
    s.send(&f.parent, ATT, "late", "late").unwrap();
    assert_eq!(
        s.finalize_report(&id, false, &manifest()),
        Err(Conflict("tools_active".into()))
    );
    assert_eq!(f.sql("SELECT state FROM reports"), "candidate");
    assert_eq!(
        s.finalize_report(&id, true, &manifest()),
        Err(Conflict("guidance_unprocessed".into()))
    );
    assert_eq!(f.sql("SELECT state FROM reports"), "invalidated");
    assert_eq!(f.sql("SELECT state FROM tasks"), "blocked");
}
#[test]
fn failed_report_and_private_artifact_integrity() {
    let f = Fixture::new();
    let s = &f.store;
    let a = ArtifactStore::open(&s.root().join("artifacts")).unwrap();
    let published = a.publish(b"abc").unwrap();
    let key = item(&published, "id");
    assert_eq!(
        key,
        "artifact_ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
    );
    assert_eq!(
        a.read(key, None, 0).unwrap_err(),
        Value("invalid_artifact_page".into())
    );
    assert_eq!(
        a.read("bad", None, 1).unwrap_err(),
        Value("invalid_artifact_id".into())
    );
    let first = a.read(key, None, 1).unwrap();
    assert_eq!(item(&first.items[0], "data_hex"), "61");
    assert_eq!(
        item(
            &a.read(key, first.next_cursor.as_deref(), 2).unwrap().items[0],
            "data_hex"
        ),
        "6263"
    );
    assert_eq!(
        a.read(key, Some("wrong:1"), 1).unwrap_err(),
        Value("invalid_artifact_cursor".into())
    );
    let mut v = data(&f);
    v["outcome"] = json!("failed");
    v["artifacts"] = json!([{"id":key}]);
    let id = s.submit_report(&f.worker, "submit", &j(v), 0).unwrap();
    s.finalize_report(&id, true, &manifest()).unwrap();
    assert_eq!(f.sql("SELECT state FROM tasks"), "blocked");
    assert_eq!(
        s.accept_report_with(&f.parent, &f.task, &id, "", |_, _| panic!()),
        Err(Conflict("report_not_acceptable".into()))
    );
    std::fs::write(s.root().join("artifacts").join(key), "wrong").unwrap();
    assert_eq!(
        a.read(key, None, 1).unwrap_err(),
        Value("artifact_corrupt".into())
    );
}

#[test]
fn only_artifact_leaf_is_private_and_links_are_refused() {
    use std::{
        fs,
        os::unix::fs::{PermissionsExt, symlink},
    };
    let f = Fixture::new();
    let root = f.store.root();
    fs::create_dir(root.join("ordinary")).unwrap();
    let folder = root.join("outer/artifacts");
    let a = ArtifactStore::open(&folder).unwrap();
    let mode = |p: &std::path::Path| p.metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&root.join("outer")), mode(&root.join("ordinary")));
    assert_eq!(mode(&folder), 0o700);
    let published = a.publish(b"private").unwrap();
    let key = item(&published, "id");
    fs::hard_link(folder.join(key), root.join("link")).unwrap();
    assert_eq!(
        a.read(key, None, 1).unwrap_err(),
        Value("private_artifact_file".into())
    );
    symlink(&folder, root.join("alias")).unwrap();
    assert_eq!(
        ArtifactStore::open(&root.join("alias")).err(),
        Some(Value("private_artifact_path".into()))
    );
}

#[test]
fn validation_precedes_request_and_cursor_accepts_decimal_digits() {
    let f = Fixture::new();
    assert_eq!(
        f.store.submit_report(&f.parent, "", &Json::Null, 0),
        Err(Value("invalid_report_fields".into()))
    );
    let a = f.store.artifacts().unwrap();
    let published = a.publish(b"abc").unwrap();
    let key = item(&published, "id");
    assert_eq!(
        item(
            &a.read(key, Some(&format!("{key}:١")), 1).unwrap().items[0],
            "data_hex"
        ),
        "62"
    );
}

#[test]
fn acceptance_releases_only_its_lease_on_changed_snapshot_error_and_unwind() {
    let f = Fixture::new();
    let s = &f.store;
    let id = s.submit_report(&f.worker, "r", &j(data(&f)), 0).unwrap();
    s.finalize_report(&id, true, &manifest()).unwrap();
    let hash = f.sql("SELECT output_digest FROM reports");
    let unchanged = || {
        assert_eq!(f.sql("SELECT state FROM tasks"), "awaiting_review");
        assert_eq!(
            f.sql("SELECT group_concat(kind) FROM workspace_leases"),
            "candidate_review"
        );
        assert_eq!(
            f.sql("SELECT CAST(count(*) AS TEXT) FROM decisions WHERE kind='accepted_report'"),
            "0"
        );
    };
    assert_eq!(
        s.accept_report_with(&f.parent, &f.task, &id, &hash, |_, _| Ok(j(
            json!({"base":"other","files":[]})
        ))),
        Err(Conflict("output_changed".into()))
    );
    unchanged();
    assert_eq!(
        s.accept_report_with(&f.parent, &f.task, &id, &hash, |_, _| Err(Value(
            "artifact_corrupt".into()
        ))),
        Err(Value("artifact_corrupt".into()))
    );
    unchanged();
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        s.accept_report_with(&f.parent, &f.task, &id, &hash, |_, _| panic!("callback"))
    }));
    assert!(panic.is_err());
    unchanged();
}
