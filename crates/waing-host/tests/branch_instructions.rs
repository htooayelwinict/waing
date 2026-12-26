//! Compare the branch provider request with the saved Python navigation captures.
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_host::compaction::{Entry, Mode, Request};
use waing_host::models::Model;

fn compare(name: &str) {
    let fixture: Value =
        serde_json::from_str(include_str!("reference/branch_instructions.json")).unwrap();
    let case = &fixture["cases"][name];
    let expected = case.get("request").unwrap_or(&fixture["default_request"]);
    let rows: Vec<_> = fixture["selected"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| Entry {
            id: row["id"].as_str().unwrap().into(),
            message: serde_json::from_value(row["message"].clone()).unwrap(),
        })
        .collect();
    let mut active = Model::new("fake", "main");
    active.context_window = 16384 + fixture["budget"].as_u64().unwrap();

    let options = &case["options"];
    let mut requests = Vec::new();
    Request {
        now: 1000,
        date: "2026-06-07",
        active: &active,
        summary: Some(&Model::new("fake", "aux")),
        mode: Mode::Branch,
        cancel: &AtomicBool::new(false),
    }
    .generate_branch(
        &rows,
        options["customInstructions"].as_str(),
        options["replaceInstructions"].as_bool().unwrap_or(false),
        |call| {
            requests.push(json!({
                "model": call.model.id, "system": call.system,
                "prompt": call.prompt, "limit": call.max_tokens,
            }));
            Ok(("checkpoint".into(), Default::default()))
        },
    )
    .unwrap();

    assert_eq!(requests.len(), 1, "{name} {options}: request count");
    let actual = &requests[0];
    for key in ["system", "model", "limit"] {
        assert_eq!(actual[key], expected[key], "{name} {options}: {key}");
    }
    assert_eq!(actual["prompt"], expected["prompt"], "{name} {options}");
}

#[test]
fn branch_instructions_appends_focus_to_default_prompt() {
    compare("focus");
}

#[test]
fn branch_instructions_replace_only_the_default_instructions() {
    compare("replace");
}

#[test]
fn branch_instructions_preserve_default_when_absent() {
    compare("absent");
}

#[test]
fn branch_instructions_preserve_default_when_empty_even_with_replace() {
    compare("empty_focus");
    compare("empty_replace");
}
