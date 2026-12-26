//! Exact tool diagnostics recorded from Waing on CPython 3.13.13 with jsonschema 4.26.0.
use serde_json::{Value, json};
use waing_host::validation::arguments;

const CONFLICT: &str = "ASCII and UNICODE flags are incompatible";
const CONFLICTING_PATTERNS: &[&str] = &[
    "(?a)(?u)x",
    "(?u)(?i)(?a)x",
    "(?a)(?#comment)(?u)x",
    "(?a)(?u)x)",
    "(?a)(?u)(?(1)x|y)",
];

fn pattern_schema(pattern: &str) -> Value {
    json!({"properties": {"value": {"pattern": pattern}}})
}

fn pattern_properties_schema(pattern: &str) -> Value {
    json!({"patternProperties": {(pattern): {}}})
}

#[test]
fn pattern_reports_bare_conflicting_global_flags() {
    for pattern in CONFLICTING_PATTERNS {
        assert_eq!(
            arguments("check", &pattern_schema(pattern), &json!({})),
            Err(CONFLICT.into()),
            "{pattern}"
        );
    }
}

#[test]
fn pattern_properties_reports_bare_conflicting_global_flags() {
    for pattern in CONFLICTING_PATTERNS {
        assert_eq!(
            arguments("check", &pattern_properties_schema(pattern), &json!({})),
            Err(CONFLICT.into()),
            "{pattern}"
        );
    }
}

#[test]
fn flag_diagnostic_preserves_draft_declaration_order() {
    for (draft, expected) in [
        ("http://json-schema.org/draft-07/schema#", CONFLICT),
        (
            "https://json-schema.org/draft/2020-12/schema",
            "invalid schema for tool check: '[' is not a 'regex'",
        ),
    ] {
        let schema = json!({
            "$schema": draft,
            "pattern": "(?a)(?u)x",
            "properties": {"unused": {"pattern": "["}},
        });
        assert_eq!(
            arguments("check", &schema, &json!({})),
            Err(expected.into()),
            "{draft}"
        );
    }
}

#[test]
fn flag_diagnostic_preserves_ordinary_invalid_regex_and_coercion() {
    let input = json!({"value": "x"});
    for make_schema in [
        pattern_schema as fn(&str) -> Value,
        pattern_properties_schema,
    ] {
        for pattern in ["(?a)(?u)[", "(?au)x", "["] {
            assert_eq!(
                arguments("check", &make_schema(pattern), &input),
                Err(format!(
                    "invalid schema for tool check: '{pattern}' is not a 'regex'"
                ))
            );
        }
        for pattern in ["(?a)(?a)(?i)x", "(?a)(?u:x)"] {
            assert_eq!(
                arguments("check", &make_schema(pattern), &input),
                Ok(input.clone())
            );
        }
    }
    let schema = json!({
        "properties": {"value": {"pattern": "(?a)(?u:x)"}, "count": {"type": "integer"}},
    });
    assert_eq!(
        arguments("check", &schema, &json!({"value": "x", "count": "2"})),
        Ok(json!({"value": "x", "count": 2}))
    );
}
