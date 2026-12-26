//! Full prompt comparison against reference/deep_source.py with synthetic evidence only.
use serde_json::Value;
use std::sync::atomic::AtomicBool;
use waing_host::{
    compaction::{Entry, Mode, Request},
    contracts::Usage,
    models::Model,
};

fn compare(name: &str) {
    let cases: Value = serde_json::from_str(
        &include_str!("reference/deep_source.json")
            .replace("{pad}", &"q".repeat(3000))
            .replace("{value}", &"v".repeat(480)),
    )
    .unwrap();
    let case = &cases[name];
    let rows: Vec<_> = case["rows"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
        .map(|(i, value)| Entry {
            id: format!("e{i}"),
            message: serde_json::from_value(value.clone()).unwrap(),
        })
        .collect();
    let active = Model {
        context_window: 64000,
        ..Model::new("fake", "main")
    };
    let mut requests = Vec::new();
    let result = Request {
        now: 0,
        date: "",
        active: &active,
        summary: None,
        mode: Mode::Deep,
        cancel: &AtomicBool::new(false),
    }
    .generate(&rows, |call| {
        requests.push(call.prompt.to_owned());
        Ok((case["reply"].as_str().unwrap().into(), Usage::default()))
    })
    .unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(case["tokens"], result.tokens_before);
    let actual = &requests[0];
    let expected = case["prompt"].as_str().unwrap();
    assert!(!actual.contains("private-block-sentinel") && !actual.contains("synthetic-field-"));
    assert!(actual.contains("public answer"));
    if let Ok(size) = name.parse::<usize>() {
        assert!(actual.contains("雪-tail") && actual.contains("[REDACTED]"));
        if size > 1000 {
            assert!(actual.contains(&format!(
                "[tool arguments compacted: {} chars omitted]",
                size - 900
            )));
        } else {
            assert!(!actual.contains("tool arguments compacted"));
        }
    } else {
        assert!(actual.contains("literal <think>sample"));
        assert!(actual.contains(if name == "open" {
            "sample trailing text"
        } else {
            "</think> end"
        }));
    }
    assert_eq!(actual.chars().count(), expected.chars().count());
    assert!(
        actual.as_bytes() == expected.as_bytes(),
        "complete prompt differs for {name}"
    );
}

#[test]
fn literal_balanced_user_markup() {
    compare("balanced");
}
#[test]
fn literal_unclosed_user_markup() {
    compare("open");
}
#[test]
fn arguments_below_limit() {
    compare("999");
}
#[test]
fn arguments_at_limit() {
    compare("1000");
}
#[test]
fn arguments_one_over_limit() {
    compare("1001");
}
#[test]
fn arguments_keep_original_head_and_tail() {
    compare("1400");
}

/// e1063. Recreate the Python boolean-only probe in memory. Never print a
/// captured request or store the generated split value in a golden file.
#[test]
fn split_sensitive_argument_masks_both_fragments_at_original_cut() {
    let cases: Value = serde_json::from_str(
        &include_str!("reference/deep_source.json").replace("{pad}", &"q".repeat(3000)),
    )
    .unwrap();
    let case = &cases["1400"];
    let mut rows = case["rows"].as_array().unwrap().clone();
    let generated = format!("synthetic-start{}synthetic-end", "a".repeat(1250));
    let raw_chars = r#"{"password": ""}"#.chars().count() + generated.chars().count();
    rows[1]["content"][0]["arguments"] = serde_json::json!({"password": generated});
    let entries: Vec<Entry> = rows
        .into_iter()
        .enumerate()
        .map(|(i, value)| Entry {
            id: format!("e{i}"),
            message: serde_json::from_value(value).unwrap(),
        })
        .collect();
    let active = Model {
        context_window: 64000,
        ..Model::new("fake", "main")
    };
    let mut observed = Vec::new();
    Request {
        now: 0,
        date: "",
        active: &active,
        summary: None,
        mode: Mode::Deep,
        cancel: &AtomicBool::new(false),
    }
    .generate(&entries, |call| {
        let marker = format!(
            "\n...[tool arguments compacted: {} chars omitted]...\n",
            raw_chars - 700 - 200
        );
        let prompt = call.prompt;
        let masked = prompt
            .split_once(&marker)
            .is_some_and(|(head, tail)| head.contains("[REDACTED]") && tail.contains("[REDACTED]"));
        observed.push((
            prompt.contains("synthetic-start"),
            prompt.contains("synthetic-end"),
            prompt.contains("aaaaaaaa"),
            prompt.contains("private-block-sentinel"),
            prompt.matches(&marker).count(),
            masked,
        ));
        Ok((case["reply"].as_str().unwrap().into(), Usage::default()))
    })
    .unwrap();
    assert_eq!(observed, [(false, false, false, false, 1, true)]);
}
