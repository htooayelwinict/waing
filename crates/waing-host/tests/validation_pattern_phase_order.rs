//! CPython 3.13 parser and compiler diagnostic precedence in tool schemas.
use serde_json::{Value, json};
use waing_host::validation;

fn schema(pattern: &str) -> Value {
    json!({"properties": {"value": {"pattern": pattern}}})
}

#[test]
fn global_mode_conflict_precedes_lookbehind_compilation() {
    for pattern in [
        r"(?a)(?u)(?<=a+)x",
        r"(?u)(?a)(?<!a+)x",
        r"(?a)(?u)(?=(?<=[ab]+)x)x",
        r"(?a)(?u)(?<=a+)x)",
        r"(?a)(?u)(?<=a+)(?(9)x|y)",
    ] {
        let expected = Err("ASCII and UNICODE flags are incompatible".to_owned());
        assert_eq!(
            validation::arguments("check", &schema(pattern), &json!({"value":"x"})),
            expected,
            "{pattern}"
        );
        assert_eq!(
            validation::arguments(
                "check",
                &json!({"patternProperties": {pattern: {}}}),
                &json!({}),
            ),
            expected,
            "{pattern} as a property-name pattern",
        );
    }
}

#[test]
fn grammar_errors_and_real_variable_lookbehinds_remain_invalid() {
    for pattern in [
        r"(?a)(?u)(?<=a+)x[",
        r"(?a)(?u)(?<=(a)\1)x",
        r"(?<=a+)x)",
        r"(?<=a+)(?(9)x|y)",
        r"(?<=a+)x",
        r"(?<!a+)x",
    ] {
        let quoted = pattern.replace('\\', "\\\\");
        assert_eq!(
            validation::arguments("check", &schema(pattern), &json!({"value":"x"})),
            Err(format!(
                "invalid schema for tool check: '{quoted}' is not a 'regex'"
            )),
            "{pattern}",
        );
    }
}

#[test]
fn compiled_lookbehinds_keep_zero_and_nonzero_fixed_widths() {
    for (pattern, value) in [
        (r"(?a)(?<=(?:a+){0})x", "x"),
        (r"(?<=a{2})x", "aax"),
        (r"(?<=(?<=a)b)x", "abx"),
        (r"(?<=a)x|(?<=bc)y", "bcy"),
    ] {
        let args = json!({"value": value});
        assert_eq!(
            validation::arguments("check", &schema(pattern), &args),
            Ok(args),
            "{pattern}",
        );
    }
    let pattern = r"(?u)(?<!(?:a+){0})x";
    assert_eq!(
        validation::arguments("check", &schema(pattern), &json!({"value":"x"})),
        Err(concat!(
            "Validation failed for tool \"check\":\n",
            "  - check.value: 'x' does not match '(?u)(?<!(?:a+){0})x'\n\n",
            "Received arguments:\n{\n  \"value\": \"x\"\n}",
        )
        .into()),
    );
}
