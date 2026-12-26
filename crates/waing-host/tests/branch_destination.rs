//! Offline branch navigation comparisons with reference/branch_destination.py.
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use waing_host::compaction::{BranchPlan, BranchPlanError, Failure, Mode, Request, plan_branch};
use waing_host::models::Model;

struct Scenario {
    rows: Vec<Value>,
    old_leaf: String,
    target: String,
    budget: u64,
    summarize: bool,
    expected: Value,
}

impl Scenario {
    fn load(name: &str) -> Self {
        let fixture: Value =
            serde_json::from_str(include_str!("reference/branch_destination.json")).unwrap();
        let case = &fixture["cases"][name];
        let mut expected = case["expected"].clone();
        let rows = if let Some(source) = case["source"].as_str() {
            let generation: Value =
                serde_json::from_str(include_str!("reference/branch_generation.json")).unwrap();
            expected["calls"] = generation[source]["calls"].clone();
            generation[source]["rows"].as_array().unwrap().clone()
        } else {
            fixture["rows"].as_array().unwrap().clone()
        };
        Self {
            rows,
            old_leaf: case["old_leaf"].as_str().unwrap().into(),
            target: case["target"].as_str().unwrap().into(),
            budget: case["budget"].as_u64().unwrap(),
            summarize: case["summarize"].as_bool().unwrap(),
            expected,
        }
    }
}

fn observe(case: &Scenario) -> Result<Value, BranchPlanError> {
    let mut active = Model::new("fake", "main");
    active.context_window = 16384 + case.budget;
    let request = Request {
        now: 1000,
        date: "2026-06-07",
        active: &active,
        summary: None,
        mode: Mode::Branch,
        cancel: &AtomicBool::new(false),
    };
    let mut calls = Vec::new();
    let plan = plan_branch(
        &case.rows,
        Some(&case.old_leaf),
        &case.target,
        case.summarize.then_some(&request),
        |call| {
            calls.push(json!({"model":call.model.id,"system":call.system,
                              "prompt":call.prompt,"limit":call.max_tokens}));
            Ok(("checkpoint".into(), Default::default()))
        },
    )
    .inspect_err(|_| assert!(calls.is_empty()))?;
    let (selected, parent, editor, append) = match plan {
        BranchPlan::NoOp { target } => {
            assert_eq!(target, case.target);
            assert_eq!(target, case.old_leaf);
            (Vec::new(), Some(target), None, None)
        }
        BranchPlan::Move(movement) => {
            assert_eq!(movement.target, case.target);
            assert_eq!(movement.old_leaf, Some(case.old_leaf.as_str()));
            assert_ne!(movement.target, case.old_leaf);
            let selected: Vec<_> = movement.departing.iter().map(|row| &row["id"]).collect();
            (selected, movement.parent, movement.editor, movement.append)
        }
    };
    Ok(json!({
        "selected":selected,
        "parent":parent, "editor":editor, "append":append, "calls":calls
    }))
}

fn compare(name: &str) {
    let case = Scenario::load(name);
    let actual = observe(&case).unwrap();
    for key in ["selected", "parent", "editor", "append", "calls"] {
        assert_eq!(actual[key], case.expected[key], "{name}: {key}");
    }
}

#[test]
fn branch_destination_uses_raw_departing_suffix() {
    compare("mixed");
}

#[test]
fn branch_destination_user_edits_at_parent() {
    compare("custom_text");
}

#[test]
fn branch_destination_custom_edits_at_parent() {
    compare("below");
}

#[test]
fn branch_destination_assistant_keeps_target_and_builds_summary() {
    compare("priced");
}

#[test]
fn branch_destination_root_candidate_has_null_parent() {
    compare("root");
}

#[test]
fn branch_destination_root_without_summary_keeps_editor_text() {
    compare("root_without_summary");
}

#[test]
fn branch_destination_assistant_without_summary_makes_no_request() {
    compare("assistant_without_summary");
}

#[test]
fn branch_destination_descendant_has_no_departing_suffix() {
    compare("descendant");
}

#[test]
fn branch_destination_same_leaf_is_noop() {
    compare("same_leaf");
}

#[test]
fn branch_destination_rejects_unknown_target() {
    let case = Scenario::load("unknown");
    assert_eq!(case.expected["error"], "unknown target");
    assert_eq!(observe(&case), Err(BranchPlanError::UnknownTarget));
}

#[test]
fn branch_destination_rejects_bad_traversed_ancestry_before_generation() {
    let mut case = Scenario::load("root");
    for parent in [json!("absent"), json!("old"), json!(42)] {
        case.rows[2]["parentId"] = parent;
        assert_eq!(observe(&case), Err(BranchPlanError::InvalidAncestry));
    }
    case.rows[2]["parentId"] = json!("answer");
    case.rows.push(case.rows[1].clone());
    assert_eq!(observe(&case), Err(BranchPlanError::InvalidAncestry));
}

#[test]
fn branch_destination_without_old_leaf_can_move_without_a_request() {
    let case = Scenario::load("root");
    let plan = plan_branch(&case.rows, None, &case.target, None, |_| {
        panic!("provider called")
    });
    let BranchPlan::Move(movement) = plan.unwrap() else {
        panic!("expected navigation from the empty leaf");
    };
    assert_eq!(movement.old_leaf, None);
    assert_eq!(movement.parent, None);
    assert_eq!(movement.editor.as_deref(), Some("edit root"));
    assert!(movement.departing.is_empty());
    assert!(movement.append.is_none());
}

#[test]
fn branch_destination_summary_failure_or_cancellation_returns_no_plan() {
    let case = Scenario::load("root");
    let cancel = AtomicBool::new(false);
    let mut active = Model::new("fake", "main");
    active.context_window = 16384 + case.budget;
    let request = Request {
        now: 1000,
        date: "2026-06-07",
        active: &active,
        summary: None,
        mode: Mode::Branch,
        cancel: &cancel,
    };
    for (pre_cancel, cancel_during_call) in [(false, false), (false, true), (true, false)] {
        cancel.store(pre_cancel, Ordering::SeqCst);
        let mut calls = 0;
        let plan = plan_branch(
            &case.rows,
            Some(&case.old_leaf),
            &case.target,
            Some(&request),
            |_| {
                calls += 1;
                if cancel_during_call {
                    cancel.store(true, Ordering::SeqCst);
                    Ok(("checkpoint".into(), Default::default()))
                } else {
                    Err(Failure::Provider)
                }
            },
        );
        let failure = if pre_cancel || cancel_during_call {
            Failure::Cancelled
        } else {
            Failure::Provider
        };
        assert_eq!(plan, Err(BranchPlanError::Summary(failure)));
        assert_eq!(calls, usize::from(!pre_cancel));
    }
}
