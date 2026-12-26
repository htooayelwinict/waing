//! Offline comparisons against reference/branch_generation.py.
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_host::compaction::{Entry, Mode, Request};
use waing_host::models::Model;

fn case(name: &str) -> Value {
    let cases: Value =
        serde_json::from_str(include_str!("reference/branch_generation.json")).unwrap();
    cases[name].clone()
}

// Feed Python's selected path to the generation API. This isolates generation
// from the separate navigation decision and does not exercise journal writes.
fn generate(name: &str) -> (Value, Vec<Value>, Entry) {
    let fixture = case(name);
    let selected = fixture["selected"].as_array().unwrap();
    let rows = fixture["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| selected.contains(&row["id"]))
        .map(|row| {
            let message = match row["type"].as_str().unwrap() {
                "message" => row["message"].clone(),
                "custom_message" => json!({"role":"custom","content":row["content"]}),
                "compaction" => json!({"role":"compactionSummary","summary":row["summary"]}),
                "branch_summary" => json!({"role":"branchSummary","summary":row["summary"],
                    "details":row["details"],"fromHook":row["fromHook"]}),
                other => panic!("unexpected {other}"),
            };
            Entry {
                id: row["id"].as_str().unwrap().into(),
                message: serde_json::from_value(message).unwrap(),
            }
        })
        .collect::<Vec<_>>();
    let mut active = Model::new("fake", "main");
    active.context_window = 16384 + fixture["budget"].as_u64().unwrap();
    let mut calls = Vec::new();
    let checkpoint = Request {
        now: 1000,
        date: "2026-06-07",
        active: &active,
        summary: Some(&Model::new("fake", "aux")),
        mode: Mode::Branch,
        cancel: &AtomicBool::new(false),
    }
    .generate(&rows, |call| {
        calls.push(json!({"system":call.system,"prompt":call.prompt,
                          "model":call.model.id,"limit":call.max_tokens}));
        Ok(("checkpoint".into(), Default::default()))
    })
    .unwrap();
    let entry = checkpoint.branch_entry("new").unwrap();
    (fixture, calls, entry)
}

fn compare(name: &str) {
    let (fixture, calls, entry) = generate(name);
    assert_eq!(json!(calls), fixture["calls"], "{name}");
    let expected = &fixture["append"];
    assert_eq!(entry.id, expected["id"].as_str().unwrap());
    assert_eq!(entry.message.role, "branchSummary");
    assert_eq!(entry.message.fields["summary"], expected["summary"]);
    assert_eq!(entry.message.fields["details"], expected["details"]);
}

#[test]
fn branch_converted_history_and_tool_request() {
    compare("mixed");
}

#[test]
fn branch_file_history_across_cut_and_first_omitted_call() {
    compare("inventory");
}

#[test]
fn branch_overflowing_summary_below_ninety_percent() {
    compare("below");
}

#[test]
fn branch_overflowing_summary_at_ninety_percent() {
    compare("equal");
}

#[test]
fn branch_tool_result_only_appends_empty_inventory_without_request() {
    compare("empty");
}

#[test]
fn branch_wrapped_summary_consumes_remaining_budget() {
    compare("priced");
}

#[test]
fn branch_custom_text_fits_exact_budget() {
    compare("custom_text");
}

#[test]
fn branch_custom_image_does_not_displace_text() {
    compare("custom_image");
}
