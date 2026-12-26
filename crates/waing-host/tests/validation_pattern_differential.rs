//! Tool schema pattern contract with offline CPython expectations.
use serde::Deserialize;
use serde_json::{Value, json};
use waing_host::validation;

#[derive(Deserialize)]
struct Reference {
    recorded_regressions: Vec<Scenario>,
    character_modes: Vec<Scenario>,
    schema_controls: Vec<Scenario>,
}

#[derive(Deserialize)]
struct Scenario {
    name: String,
    schema: Value,
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    arguments: Value,
    answer: Value,
}

fn reference() -> Reference {
    serde_json::from_str(include_str!(
        "reference/validation_pattern_differential.json"
    ))
    .unwrap()
}

fn assert_matches_reference(scenarios: &[Scenario]) {
    assert!(!scenarios.is_empty());
    let mut failures = Vec::new();
    for scenario in scenarios {
        assert!(!scenario.cases.is_empty(), "{}", scenario.name);
        for case in &scenario.cases {
            let actual = match validation::arguments("check", &scenario.schema, &case.arguments) {
                Ok(value) => json!({ "ok": value }),
                Err(error) => json!({ "error": error }),
            };
            if actual != case.answer {
                failures.push(format!(
                    "{} / {}\n  arguments: {}\n  native: {}\n  Python: {}",
                    scenario.name, case.name, case.arguments, actual, case.answer,
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn recorded_pattern_regressions_match_python() {
    assert_matches_reference(&reference().recorded_regressions);
}

#[test]
fn differential_new_character_modes_match_python() {
    assert_matches_reference(&reference().character_modes);
}

#[test]
fn differential_new_schema_controls_match_python() {
    assert_matches_reference(&reference().schema_controls);
}
