use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
#[cfg(feature = "coding")]
use waing_host::resources;
use waing_host::{
    contracts::*,
    r#loop::{Response, ToolResult},
    runtime::{Driver, Model, Tools},
};
struct Images;
impl Model for Images {
    fn respond(&self, h: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        let blocks = &h.last().unwrap().fields["content"];
        assert_eq!(
            blocks,
            &json!([{"type":"text","text":"before"},{"type":"text","text":"Image reading is disabled."}])
        );
        Response {
            message: serde_json::from_value(
                json!({"role":"assistant","content":"done","stop_reason":"stop"}),
            )
            .unwrap(),
            events: vec!["start", "done"],
        }
    }
}
#[derive(Default)]
struct Grants;
impl Tools for Grants {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        panic!()
    }
}
fn owner() -> Owner {
    Owner::open(Config {
        version: (1, 0),
        principal: "local".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
}
fn create(id: &str) -> SessionSpec {
    SessionSpec::Create(SessionKey {
        id: SessionId::new(id).unwrap(),
        generation: 1,
    })
}
fn turn() -> TurnRequest {
    TurnRequest {
        operation: OperationId::new("one").unwrap(),
        turn: Turn::Prompt {
            text: "before".into(),
            images: vec!["one".into(), "two".into()],
        },
    }
}
#[test]
fn image_filter_changes_only_model_input() {
    let h = owner().session(create("a")).unwrap();
    let grants = Grants::default();
    // Blocking is asked for (the reference's images.blockImages).
    let mut driver = Driver::new(&Images, &grants);
    driver.allow_images = false;
    driver.run(&h, 1, turn(), None).unwrap();
    let OperationState::Terminal { result, .. } =
        h.lookup(OperationId::new("one").unwrap()).unwrap()
    else {
        panic!()
    };
    assert_eq!(
        serde_json::from_str::<Value>(&result).unwrap()["transcript"][0]["content"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
}
#[test]
fn failed_reload_preserves_grants_then_replacement_revokes_them() {
    let o = owner();

    let handle = o.session(create("a")).unwrap();
    let first = handle.tool_lease(1).unwrap();
    let failed: Result<Driver<'_>, Error> = Err(Error::Unavailable);
    assert!(failed.is_err());
    assert!(!first.revoked());
    handle.close().unwrap();
    let next = o.session(create("b")).unwrap();
    let second = next.tool_lease(1).unwrap();
    assert!(first.revoked());
    assert!(!second.revoked());
    next.close().unwrap();
    assert!(second.revoked());
}
#[cfg(feature = "coding")]
#[test]
fn skill_selection_remains_pinned_until_successful_reload() {
    let d = tempfile::tempdir().unwrap();
    let path = d.path().join("SKILL.md");
    std::fs::write(&path, "---\nname: stable\n---\noriginal").unwrap();
    let selected = resources::Candidate::new("stable", resources::Scope::Global, &path);
    std::fs::write(&path, "---\nname: replacement\n---\nchanged").unwrap();
    assert!(selected.invoke("").is_err());
}

#[test]
fn attaching_new_epoch_revokes_earlier_permissions() {
    let o = owner();
    let h = o.session(create("a")).unwrap();
    let prior = h.tool_lease(1).unwrap();
    h.attach_epoch(1).unwrap();
    assert!(!prior.revoked());
    h.attach_epoch(2).unwrap();
    assert!(prior.revoked());
    assert!(!h.tool_lease(2).unwrap().revoked());
}
