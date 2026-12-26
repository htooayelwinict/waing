//! CPython 3.13 lookbehind widths at the tool-argument validation boundary.
use serde_json::json;
use waing_host::validation;

fn assert_match(pattern: &str, text: &str, expected_match: bool) {
    let schema = json!({"properties": {"value": {"pattern": pattern}}});
    let arguments = json!({"value": text});
    let expected = if expected_match {
        Ok(arguments.clone())
    } else {
        Err(format!(
            "Validation failed for tool \"check\":\n  - check.value: '{text}' does not match '{pattern}'\n\nReceived arguments:\n{}",
            serde_json::to_string_pretty(&arguments).unwrap(),
        ))
    };
    assert_eq!(
        validation::arguments("check", &schema, &arguments),
        expected,
        "{pattern} against {text}",
    );
}

#[test]
fn zero_repeat_has_fixed_width_in_positive_lookbehind() {
    assert_match(r"(?<=(?:a+){0})x", "x", true);
    assert_match(r"(?<=(?:a+){0})x", "y", false);
    assert_match(r"(?<=a(?:b+){,0})x", "ax", true);
    assert_match(r"(?<=a(?:b+){,0})x", "abx", false);
    assert_match(r"(?P<empty>(?:b+){0})a(?<=a(?P=empty))x", "ax", true);
}

#[test]
fn zero_repeat_has_fixed_width_in_negative_lookbehind() {
    assert_match(r"(?<!(?:a+){0})x", "x", false);
    assert_match(r"(?<!a(?:b+){0}+)x", "abx", true);
    assert_match(r"(?<!a(?:b+){0}+)x", "ax", false);
}

#[test]
fn lookbehind_still_distinguishes_fixed_and_variable_repeats() {
    assert_match(r"(?<=a(?:b){2})x", "abbx", true);
    assert_match(r"(?<=a(?:b){2})x", "abx", false);
    for pattern in [r"(?<=a(?:b+){0,1})x", r"(?<!a(?:b+){1})x"] {
        let schema = json!({"properties": {"value": {"pattern": pattern}}});
        assert_eq!(
            validation::arguments("check", &schema, &json!({"value": "ax"})),
            Err(format!(
                "invalid schema for tool check: '{pattern}' is not a 'regex'"
            )),
        );
    }
}
