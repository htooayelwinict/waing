//! Public Draft 2020-12 declaration boundary controls from pinned Waing Python.
//! Rejections past the native depth budget need a separate resource diagnostic.
use serde_json::{Map, Value, json};
use waing_host::validation::arguments;

const DRAFT2020: &str = "https://json-schema.org/draft/2020-12/schema";
const DECLARATION_DEPTH: usize = 128;
const INVALID_PATTERN: &str = "invalid schema for tool check: '[' is not a 'regex'";
const INVALID_LEGACY_SCHEMA: &str = "invalid schema for tool check: {'required': 'missing'} is not valid under any of the given schemas";
const FLAG_CONFLICT: &str = "ASCII and UNICODE flags are incompatible";

fn validate(mut schema: Value) -> Result<Value, String> {
    schema["$schema"] = json!(DRAFT2020);
    arguments("check", &schema, &json!({}))
}

fn nested_properties(levels: usize, mut leaf: Value) -> Value {
    for _ in 0..levels {
        let children = Value::Object(Map::from_iter([("child".into(), leaf)]));
        leaf = Value::Object(Map::from_iter([("properties".into(), children)]));
    }
    leaf
}

fn legacy_dependency(value: Value) -> Value {
    json!({"dependencies": {"x": value}})
}

// Isolate the admission result from the test harness's own stack ceiling
// while WP9 observes the frozen recursive declaration evaluator.
fn on_boundary_stack(probe: impl FnOnce() + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(probe)
        .expect("start boundary probe")
        .join()
        .expect("finish boundary probe");
}

#[test]
fn null_tool_parameters_are_the_absent_declaration() {
    let input = json!({"x": 7});
    let missing = json!({});
    for declaration in [&Value::Null, &missing["parameters"], &missing] {
        assert_eq!(arguments("check", declaration, &input), Ok(input.clone()));
    }
}

#[test]
fn nested_nulls_are_checked_in_schema_positions() {
    assert_eq!(
        validate(json!({"properties": {"x": null}})),
        Err("invalid schema for tool check: None is not of type 'object', 'boolean'".into())
    );
    assert_eq!(
        validate(legacy_dependency(Value::Null)),
        Err(
            "invalid schema for tool check: None is not valid under any of the given schemas"
                .into()
        )
    );
    assert_eq!(validate(json!({"default": null})), Ok(json!({})));
}

#[test]
fn root_walk_keeps_its_last_supported_schema_level() {
    on_boundary_stack(|| {
        assert_eq!(
            validate(nested_properties(
                DECLARATION_DEPTH,
                json!({"pattern": "["})
            )),
            Err(INVALID_PATTERN.into())
        );
        assert_eq!(
            validate(nested_properties(
                DECLARATION_DEPTH,
                json!({"pattern": "(?a)(?u)x"}),
            )),
            Err(FLAG_CONFLICT.into())
        );
        assert_eq!(
            validate(nested_properties(
                DECLARATION_DEPTH,
                json!({"pattern": "^x$"}),
            )),
            Ok(json!({}))
        );
    });
}

#[test]
fn root_walk_cannot_admit_an_unexamined_nested_schema() {
    on_boundary_stack(|| {
        let schema = nested_properties(DECLARATION_DEPTH + 1, json!({"pattern": "["}));
        let result = validate(schema);
        assert!(result.is_err(), "unexamined nested declaration: {result:?}");
    });
}

#[test]
fn legacy_schema_branch_keeps_its_last_supported_level_and_typed_precedence() {
    on_boundary_stack(|| {
        let invalid = legacy_dependency(json!({"required": "missing"}));
        assert_eq!(
            validate(nested_properties(DECLARATION_DEPTH - 1, invalid)),
            Err(INVALID_LEGACY_SCHEMA.into())
        );
        let typed = legacy_dependency(json!({"properties": [], "pattern": "(?a)(?u)x"}));
        assert_eq!(
            validate(nested_properties(DECLARATION_DEPTH - 1, typed)),
            Err(FLAG_CONFLICT.into())
        );
    });
}

#[test]
fn legacy_any_of_cannot_admit_an_unexamined_schema_branch() {
    on_boundary_stack(|| {
        let invalid = legacy_dependency(json!({"required": "missing"}));
        let result = validate(nested_properties(DECLARATION_DEPTH, invalid));
        assert!(
            result.is_err(),
            "unexamined legacy schema branch: {result:?}"
        );
    });
}

#[test]
fn legacy_string_array_branch_remains_checkable_at_the_schema_depth_boundary() {
    on_boundary_stack(|| {
        let valid = legacy_dependency(json!(["missing"]));
        assert_eq!(
            validate(nested_properties(DECLARATION_DEPTH, valid)),
            Ok(json!({}))
        );

        let invalid = legacy_dependency(json!(["missing", "missing"]));
        assert_eq!(
            validate(nested_properties(DECLARATION_DEPTH, invalid)),
            Err("invalid schema for tool check: ['missing', 'missing'] is not valid under any of the given schemas".into())
        );
    });
}

#[test]
fn depth_budget_applies_only_to_nested_schema_positions_that_are_reached() {
    on_boundary_stack(|| {
        let deep = || nested_properties(DECLARATION_DEPTH + 1, json!({"pattern": "["}));
        assert_eq!(validate(json!({"default": deep()})), Ok(json!({})));
        assert_eq!(
            validate(json!({"allOf": [{"properties": []}, deep()]})),
            Err("invalid schema for tool check: [] is not of type 'object'".into())
        );
    });
}
