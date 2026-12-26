//! Non-dependency metaschema precedence recorded through Waing on
//! CPython 3.13.13, jsonschema 4.26.0 and jsonschema-specifications 2025.9.1.
use serde_json::{Value, json};
use waing_host::validation::arguments;

fn declaration_error(source: &str) -> String {
    let schema: Value = serde_json::from_str(source).unwrap();
    arguments("check", &schema, &json!({})).unwrap_err()
}

#[test]
fn earlier_structural_error_precedes_unvisited_regex_conflict() {
    for source in [
        r#"{"pattern":"(?a)(?u)x","properties":[]}"#,
        r#"{"properties":[],"pattern":"(?a)(?u)x"}"#,
    ] {
        assert_eq!(
            declaration_error(source),
            "invalid schema for tool check: [] is not of type 'object'",
            "{source}",
        );
    }
}

#[test]
fn earlier_regex_conflict_precedes_unvisited_structural_error() {
    for source in [
        r#"{"required":"missing","properties":{"x":{"pattern":"(?a)(?u)x"}}}"#,
        r#"{"properties":{"x":{"pattern":"(?a)(?u)x"}},"required":"missing"}"#,
    ] {
        assert_eq!(
            declaration_error(source),
            "ASCII and UNICODE flags are incompatible",
            "{source}",
        );
    }
}
