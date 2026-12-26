use serde_json::json;
use waing_host::config::*;
#[test]
fn readonly() {
    let h = tempfile::tempdir().unwrap();
    let p = agent_dir(h.path(), None);
    assert_eq!(p, h.path().join(".waing/agent"));
    assert!(!p.exists());
    assert_eq!(agent_dir(h.path(), Some("~/demo")), h.path().join("demo"))
}
#[test]
fn inherited() {
    let t = json!({"/a":true,"/a/b":false,"/a/b/c":null});
    assert_eq!(trusted("/a/b/c".as_ref(), &t), Ok(Some(false)));
    assert!(trusted("/a".as_ref(), &json!({"/b":1})).is_err())
}
#[test]
fn settings() {
    assert_eq!(
        merge(json!({"a":{"b":1},"x":2}), &json!({"a":{"c":3},"x":null})),
        json!({"a":{"b":1,"c":3},"x":2})
    )
}
#[test]
fn process_precedence() {
    let m = environment("A='ab # c' # d\nX=file\nY=x#y", &[("X", "process")]);
    assert_eq!(m.get("A").map(String::as_str), Some("ab # c"));
    assert_eq!(m["X"], "process");
    assert_eq!(m["Y"], "x#y")
}
#[test]
fn roots() {
    let h = tempfile::tempdir().unwrap();
    let root = h.path().join("projects");
    let sub = root.join("repo");
    std::fs::create_dir_all(root.join(".agents/skills")).unwrap();
    assert!(needs_trust(&sub, h.path()));
}
#[test]
fn provider() {
    let c = selection("WORK", &environment("", &[]));
    assert_eq!(c.model.as_deref(), Some("moonshotai/kimi-k2.6"));
    assert!(!c.enabled);
    let c = selection(
        "WORK",
        &environment("WORK_ENABLED=yes\nWORK_PROVIDER=OpenAI", &[]),
    );
    assert!(c.enabled);
    assert_eq!(c.model.as_deref(), Some("gpt-5.4"));
}
#[test]
fn interpolation() {
    let local = environment("A=x", &[]);
    let fallback = environment("B=y", &[]);
    assert_eq!(
        resolve("$A/${B}/$!$$", &local, &fallback)
            .unwrap()
            .as_deref(),
        Some("x/y/!$")
    );
    assert!(resolve("!disabled", &local, &fallback).is_err());
    assert_eq!(resolve("$C", &local, &fallback), Ok(None))
}
#[test]
fn provenance() {
    let s = source_info("p", &json!({"baseDir":"b"}));
    assert_eq!(
        s,
        json!({"path":"p","source":"","scope":"temporary","origin":"top-level","base_dir":"b","baseDir":"b"})
    )
}
#[test]
fn environment_scope() {
    let vars = environment(
        "",
        &[
            ("OPENAI_API_KEY", ""),
            ("OK", ""),
            ("WAING_WORKER_LLM_API_KEY", ""),
            (
                "WAING_TOOL_ENV_PASSTHROUGH",
                " WAING_WORKER_LLM_API_KEY ",
            ),
        ],
    );
    let clean = tool_environment(&vars);
    assert_eq!(clean.len(), 2);
    assert!(clean.contains_key("OK") && clean.contains_key("WAING_WORKER_LLM_API_KEY"));
    assert_eq!(vars.len(), 4)
}
#[test]
fn alias_before_default() {
    let v = selection("DEMO", &environment("DEMO_PROVIDER=STEP", &[]));
    assert_eq!(v.provider, "stepfun");
    assert_eq!(v.model.as_deref(), Some("step-3.7-flash"))
}
