//! Draft 7 declaration diagnostics from Waing on CPython 3.13.13 and jsonschema 4.26.0.
use serde_json::{Value, json};
use waing_host::validation::arguments;

const DRAFT7: &str = "http://json-schema.org/draft-07/schema#";
const DRAFT2020: &str = "https://json-schema.org/draft/2020-12/schema";
const CONFLICT: &str = "ASCII and UNICODE flags are incompatible";
const AGGREGATE: &str = "is not valid under any of the given schemas";

fn schema(draft: &str, mut body: Value) -> Value {
    body["$schema"] = json!(draft);
    body
}

fn error(draft: &str, body: Value) -> String {
    arguments("check", &schema(draft, body), &json!({})).unwrap_err()
}

#[test]
fn draft7_items_reports_the_whole_object_or_tuple() {
    for (body, value) in [
        (json!({"items": {"pattern": "["}}), "{'pattern': '['}"),
        (
            json!({"items": [{"pattern": "(?a)(?u:x)"}, {"pattern": "["}]}),
            "[{'pattern': '(?a)(?u:x)'}, {'pattern': '['}]",
        ),
        (
            json!({"items": [{"dependencies": {"x": {"pattern": "["}}}]}),
            "[{'dependencies': {'x': {'pattern': '['}}}]",
        ),
        (
            json!({"items": [{"description": "café\nwith 'single'", "pattern": "["}]}),
            r#"[{'description': "café\nwith 'single'", 'pattern': '['}]"#,
        ),
    ] {
        assert_eq!(
            error(DRAFT7, body),
            format!("invalid schema for tool check: {value} {AGGREGATE}")
        );
    }
}

#[test]
fn draft7_dependencies_reports_only_the_failing_dependency() {
    for (body, value) in [
        (
            json!({"dependencies": {"x": {"pattern": "["}, "y": ["required"]}}),
            "{'pattern': '['}",
        ),
        (
            json!({"dependencies": {"x": {"items": {"pattern": "["}}}}),
            "{'items': {'pattern': '['}}",
        ),
    ] {
        assert_eq!(
            error(DRAFT7, body),
            format!("invalid schema for tool check: {value} {AGGREGATE}")
        );
    }
}

#[test]
fn draft7_aggregate_errors_follow_declaration_order() {
    for (body, expected) in [
        (
            json!({"properties": {"p": {"pattern": "("}}, "items": {"pattern": "["}}),
            format!("invalid schema for tool check: {{'pattern': '['}} {AGGREGATE}"),
        ),
        (
            json!({"dependencies": {"x": {"pattern": "["}}, "properties": {"p": {"pattern": "("}}}),
            "invalid schema for tool check: '(' is not a 'regex'".into(),
        ),
        (
            json!({"items": {"pattern": "["}, "pattern": "("}),
            "invalid schema for tool check: '(' is not a 'regex'".into(),
        ),
        (
            json!({"items": {"pattern": "["}, "not": {"pattern": "(?a)(?u)x"}}),
            format!("invalid schema for tool check: {{'pattern': '['}} {AGGREGATE}"),
        ),
    ] {
        assert_eq!(error(DRAFT7, body), expected);
    }
}

#[test]
fn draft7_anyof_propagates_typed_conflicts_through_the_alternative() {
    for body in [
        json!({"items": {"pattern": "(?a)(?u)x"}}),
        json!({"dependencies": {"x": {"pattern": "(?a)(?u)x"}}}),
        json!({"items": [{"pattern": "["}, {"pattern": "(?a)(?u)x"}]}),
        json!({"items": {"pattern": "[", "not": {"pattern": "(?a)(?u)x"}}}),
        json!({"dependencies": {"x": {"pattern": "[", "not": {"pattern": "(?a)(?u)x"}}}}),
        json!({"items": [{"dependencies": {"x": {"pattern": "["}}}, {"pattern": "(?a)(?u)x"}]}),
    ] {
        assert_eq!(error(DRAFT7, body), CONFLICT);
    }
}

#[test]
fn native_limit_and_nonaggregate_controls_remain_unchanged() {
    let ceiling = format!("(?a)(?u)x{{{}}}", "9".repeat(40));
    assert_eq!(
        error(DRAFT7, json!({"items": {"pattern": ceiling}})),
        format!(
            "invalid schema for tool check: could not compile regex '{ceiling}': regex resource limit exceeded"
        )
    );
    assert_eq!(
        error(DRAFT2020, json!({"items": {"pattern": "["}})),
        "invalid schema for tool check: '[' is not a 'regex'"
    );
    let valid = schema(
        DRAFT7,
        json!({
            "items": [true, {"pattern": "(?a)(?u:x)"}],
            "dependencies": {"x": ["required"], "v": true},
        }),
    );
    assert_eq!(arguments("check", &valid, &json!({})), Ok(json!({})));
}
