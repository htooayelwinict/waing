//! Draft 2020-12 legacy dependency declarations, recorded through Waing
//! with CPython 3.13.13, jsonschema 4.26.0 and jsonschema-specifications 2025.9.1.
use serde_json::{Value, json};
use waing_host::validation::arguments;

const DRAFT2020: &str = "https://json-schema.org/draft/2020-12/schema";
const FLAG_CONFLICT: &str = "ASCII and UNICODE flags are incompatible";

fn validate(mut schema: Value, args: Value) -> Result<Value, String> {
    schema["$schema"] = json!(DRAFT2020);
    arguments("check", &schema, &args)
}

fn invalid_dependency(value: &str) -> Result<Value, String> {
    Err(format!(
        "invalid schema for tool check: {value} is not valid under any of the given schemas"
    ))
}

#[test]
fn legacy_dependencies_quote_the_failing_schema_value() {
    for (schema, expected) in [
        (
            json!({"dependencies": {"names": ["[", "missing"], "bad": {"pattern": "["}}}),
            "{'pattern': '['}",
        ),
        (
            json!({"dependencies": {"bad": {"allOf": [{"pattern": "x"}, {"pattern": "["}]}}}),
            "{'allOf': [{'pattern': 'x'}, {'pattern': '['}]}",
        ),
        (
            json!({"dependencies": {"bad": {"pattern": "(?a)(?u)["}}}),
            "{'pattern': '(?a)(?u)['}",
        ),
    ] {
        assert_eq!(
            validate(schema.clone(), json!({})),
            invalid_dependency(expected),
            "{schema}"
        );
    }
}

#[test]
fn legacy_dependencies_validate_the_unique_string_array_alternative() {
    let mut failures = Vec::new();
    for (dependency, expected) in [
        (json!(["name", 1]), "['name', 1]"),
        (json!([{"pattern": "["}]), "[{'pattern': '['}]"),
        (
            json!([{"pattern": "(?a)(?u)x"}]),
            "[{'pattern': '(?a)(?u)x'}]",
        ),
        (json!(["name", "name"]), "['name', 'name']"),
        (json!("name"), "'name'"),
    ] {
        let actual = validate(json!({"dependencies": {"x": dependency}}), json!({}));
        let expected = invalid_dependency(expected);
        if actual != expected {
            failures.push(format!(
                "{dependency}: expected {expected:?}, got {actual:?}"
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn legacy_dependency_schema_alternative_propagates_typed_flag_conflicts() {
    for dependency in [
        json!({"pattern": "(?a)(?u)x"}),
        json!({"pattern": "[", "not": {"pattern": "(?a)(?u)x"}}),
        json!({"allOf": [{"pattern": "["}, {"pattern": "(?a)(?u)x"}]}),
    ] {
        assert_eq!(
            validate(json!({"dependencies": {"bad": dependency}}), json!({})),
            Err(FLAG_CONFLICT.into()),
            "{dependency}"
        );
    }
}

#[test]
fn modern_applicators_keep_their_order_and_diagnostic_shape() {
    let earlier_applicator = json!({
        "dependencies": {"bad": {"pattern": "(?a)(?u)x"}},
        "not": {"pattern": "("},
    });
    assert_eq!(
        validate(earlier_applicator, json!({})),
        Err("invalid schema for tool check: '(' is not a 'regex'".into())
    );
    let modern_dependency = json!({"dependentSchemas": {"x": {"pattern": "["}}});
    assert_eq!(
        validate(modern_dependency, json!({})),
        Err("invalid schema for tool check: '[' is not a 'regex'".into())
    );
}

#[test]
fn valid_legacy_values_are_admitted_without_applying_them_to_arguments() {
    let schema = json!({
        "dependencies": {
            "x": ["[", "missing"],
            "empty": [],
            "y": false,
            "z": {"required": ["missing"], "pattern": "^z$"},
        },
    });
    let input = json!({"x": "x", "empty": "x", "y": "x", "z": "x"});
    assert_eq!(validate(schema, input.clone()), Ok(input));
}
