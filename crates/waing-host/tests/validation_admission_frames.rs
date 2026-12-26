use serde_json::{Map, Value, json};
use waing_host::validation::arguments;

const DRAFT2020: &str = "https://json-schema.org/draft/2020-12/schema";
const DEPTH: usize = 128;
const DEPTH_ERROR: &str = "invalid schema for tool check: declaration depth exceeds 128";
const INVALID_REGEX: &str = "invalid schema for tool check: '[' is not a 'regex'";
const FLAG_CONFLICT: &str = "ASCII and UNICODE flags are incompatible";

fn validate(mut schema: Value) -> Result<Value, String> {
    schema["$schema"] = json!(DRAFT2020);
    arguments("check", &schema, &json!({}))
}

fn nested(levels: usize, mut leaf: Value) -> Value {
    for _ in 0..levels {
        let properties = Value::Object(Map::from_iter([("child".into(), leaf)]));
        leaf = Value::Object(Map::from_iter([("properties".into(), properties)]));
    }
    leaf
}

fn dependency(value: Value) -> Value {
    json!({"dependencies": {"x": value}})
}

// These probes execute on the harness's normal test stack. The original
// eight-case boundary target remains the byte-identical frozen red.
#[test]
fn null_declaration_preserves_arguments_after_shape_validation() {
    let omitted = json!({});
    let object = json!({"x": 7});
    for schema in [&Value::Null, &omitted["parameters"], &omitted] {
        assert_eq!(arguments("check", schema, &object), Ok(object.clone()));
        assert_eq!(arguments("check", schema, &Value::Null), Ok(json!({})));
    }

    let invalid = json!(3);
    let expected = "Validation failed for tool \"check\":\n  - check: expected object\n\nReceived arguments:\n3";
    assert_eq!(
        arguments("check", &Value::Null, &invalid),
        Err(expected.into())
    );
    assert_eq!(
        arguments("check", &json!({"pattern": "(?a)(?u)x"}), &invalid),
        Err(expected.into())
    );
}

#[test]
fn nested_null_is_validated_and_literal_null_is_ignored() {
    assert_eq!(
        validate(json!({"properties": {"x": null}})),
        Err("invalid schema for tool check: None is not of type 'object', 'boolean'".into())
    );
    assert_eq!(
        validate(dependency(Value::Null)),
        Err(
            "invalid schema for tool check: None is not valid under any of the given schemas"
                .into()
        )
    );
    assert_eq!(validate(json!({"default": null})), Ok(json!({})));
}

#[test]
fn root_schema_at_the_ceiling_is_fully_checked() {
    assert_eq!(
        validate(nested(DEPTH, json!({"pattern": "["}))),
        Err(INVALID_REGEX.into())
    );
    assert_eq!(
        validate(nested(DEPTH, json!({"pattern": "(?a)(?u)x"}))),
        Err(FLAG_CONFLICT.into())
    );
    assert_eq!(
        validate(nested(DEPTH, json!({"pattern": "^x$"}))),
        Ok(json!({}))
    );
}

#[test]
fn root_reports_the_exact_error_for_an_unresolved_descent() {
    for pattern in ["[", "^x$"] {
        assert_eq!(
            validate(nested(DEPTH + 1, json!({"pattern": pattern}))),
            Err(DEPTH_ERROR.into())
        );
    }
}

#[test]
fn legacy_schema_branch_at_the_ceiling_keeps_ordinary_and_typed_outcomes() {
    assert_eq!(
        validate(nested(DEPTH - 1, dependency(json!({"required": "missing"})))),
        Err("invalid schema for tool check: {'required': 'missing'} is not valid under any of the given schemas".into())
    );
    assert_eq!(
        validate(nested(
            DEPTH - 1,
            dependency(json!({"properties": [], "pattern": "(?a)(?u)x"}))
        )),
        Err(FLAG_CONFLICT.into())
    );
}

#[test]
fn legacy_schema_branch_propagates_the_exact_depth_error() {
    assert_eq!(
        validate(nested(DEPTH, dependency(json!({"required": "missing"})))),
        Err(DEPTH_ERROR.into())
    );
    let collected_error_then_descent =
        dependency(json!({"properties": [], "dependencies": {"nested": {"pattern": "["}}}));
    assert_eq!(
        validate(nested(DEPTH - 1, collected_error_then_descent)),
        Err(DEPTH_ERROR.into())
    );
}

#[test]
fn non_object_terminals_and_array_fallback_at_the_ceiling_are_checkable() {
    for value in [json!(false), json!(["missing"]), json!([])] {
        assert_eq!(validate(nested(DEPTH, dependency(value))), Ok(json!({})));
    }
    assert_eq!(
        validate(nested(DEPTH, dependency(json!(["missing", "missing"])))),
        Err("invalid schema for tool check: ['missing', 'missing'] is not valid under any of the given schemas".into())
    );
    assert_eq!(
        validate(nested(DEPTH, json!({"properties": {"x": null}}))),
        Err("invalid schema for tool check: None is not of type 'object', 'boolean'".into())
    );
}

#[test]
fn only_reached_schema_positions_consume_admission_depth() {
    let deep = || nested(DEPTH + 1, json!({"pattern": "["}));
    assert_eq!(
        validate(Value::Object(Map::from_iter([("default".into(), deep())]))),
        Ok(json!({}))
    );
    assert_eq!(
        validate(json!({"allOf": [{"properties": []}, deep()]})),
        Err("invalid schema for tool check: [] is not of type 'object'".into())
    );
}

#[test]
fn native_regex_limit_escapes_the_root_and_an_evaluated_legacy_alternative() {
    let pattern = "x".repeat(8193);
    let expected = format!(
        "invalid schema for tool check: could not compile regex '{pattern}': regex resource limit exceeded"
    );
    assert_eq!(
        validate(nested(DEPTH, json!({"pattern": pattern}))),
        Err(expected.clone())
    );
    assert_eq!(
        validate(nested(
            DEPTH - 1,
            dependency(json!({"properties": [], "pattern": pattern}))
        )),
        Err(expected)
    );
}

#[test]
fn property_names_keep_regex_diagnostics_on_the_normal_stack() {
    assert_eq!(
        validate(nested(DEPTH, json!({"patternProperties": {"[": true}}))),
        Err(INVALID_REGEX.into())
    );
    assert_eq!(
        validate(nested(
            DEPTH,
            json!({"patternProperties": {"(?a)(?u)x": true}})
        )),
        Err(FLAG_CONFLICT.into())
    );
}
