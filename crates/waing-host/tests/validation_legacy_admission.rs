//! Draft 2020-12 metaschema admission recorded through Waing on CPython
//! 3.13.13, jsonschema 4.26.0 and jsonschema-specifications 2025.9.1.
use serde_json::{Value, json};
use waing_host::validation::arguments;

const DRAFT2020: &str = "https://json-schema.org/draft/2020-12/schema";
const FLAG_CONFLICT: &str = "ASCII and UNICODE flags are incompatible";

fn validate(mut declaration: Value) -> Result<Value, String> {
    declaration["$schema"] = json!(DRAFT2020);
    arguments("check", &declaration, &json!({}))
}

fn schema_error(reason: &str) -> Result<Value, String> {
    Err(format!("invalid schema for tool check: {reason}"))
}

#[test]
fn legacy_dependencies_keyword_must_be_an_object() {
    let mut failures = Vec::new();
    for (value, representation) in [
        (json!([]), "[]"),
        (json!(null), "None"),
        (json!(true), "True"),
        (json!("value"), "'value'"),
        (
            json!([{"pattern": "(?a)(?u)x"}]),
            "[{'pattern': '(?a)(?u)x'}]",
        ),
    ] {
        let expected = schema_error(&format!("{representation} is not of type 'object'"));
        let actual = validate(json!({"dependencies": value}));
        if actual != expected {
            failures.push(format!("{value}: expected {expected:?}, got {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn legacy_dependency_schema_alternative_requires_structural_validity() {
    let mut failures = Vec::new();
    for (value, representation) in [
        (json!({"required": "missing"}), "{'required': 'missing'}"),
        (
            json!({"properties": {"child": {"required": "missing"}}}),
            "{'properties': {'child': {'required': 'missing'}}}",
        ),
        (json!({"dependencies": []}), "{'dependencies': []}"),
        (json!({"allOf": []}), "{'allOf': []}"),
    ] {
        let expected = schema_error(&format!(
            "{representation} is not valid under any of the given schemas"
        ));
        let actual = validate(json!({"dependencies": {"x": value}}));
        if actual != expected {
            failures.push(format!("{value}: expected {expected:?}, got {actual:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn earlier_metaschema_failure_precedes_a_legacy_dependency_flag_conflict() {
    for declaration in [
        json!({"dependencies": {"x": {"pattern": "(?a)(?u)x"}}, "required": "missing"}),
        json!({"required": "missing", "dependencies": {"x": {"pattern": "(?a)(?u)x"}}}),
        json!({"dependencies": [], "required": "missing"}),
    ] {
        assert_eq!(
            validate(declaration.clone()),
            schema_error("'missing' is not of type 'array'"),
            "{declaration}"
        );
    }
}

#[test]
fn typed_flags_escape_a_structurally_invalid_alternative_being_evaluated() {
    for earlier_error in [json!({"required": "missing"}), json!({"dependencies": []})] {
        let schema = json!({
            "dependencies": {"x": {"allOf": [earlier_error, {"pattern": "(?a)(?u)x"}]}},
        });
        assert_eq!(validate(schema), Err(FLAG_CONFLICT.into()));
    }
}

#[test]
fn earlier_applicator_diagnostics_precede_the_legacy_container() {
    assert_eq!(
        validate(json!({"dependencies": [], "not": {"pattern": "("}})),
        schema_error("'(' is not a 'regex'")
    );
    assert_eq!(
        validate(json!({"dependencies": [], "not": {"pattern": "(?a)(?u)x"}})),
        Err(FLAG_CONFLICT.into())
    );
}

#[test]
fn valid_legacy_alternatives_and_extension_literals_remain_admitted() {
    let declaration = json!({
        "dependencies": {
            "x": {"required": ["missing"]},
            "y": ["[", "required"],
            "z": false,
            "extension": {"x-custom": {"required": "missing", "pattern": "(?a)(?u)x"}},
        },
    });
    assert_eq!(validate(declaration), Ok(json!({})));
}
