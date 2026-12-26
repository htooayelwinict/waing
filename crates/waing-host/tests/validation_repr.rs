//! Diagnostic text recorded from Waing on CPython 3.13.13, Unicode 15.1.0.
use serde_json::{Value, json};
use waing_host::validation::arguments;

const DRAFT7: &str = "http://json-schema.org/draft-07/schema#";
const AGGREGATE: &str = "is not valid under any of the given schemas";

fn aggregate(value: &str) -> String {
    format!("invalid schema for tool check: {value} {AGGREGATE}")
}

fn error(schema: Value) -> String {
    arguments("check", &schema, &json!({})).unwrap_err()
}

#[test]
fn draft7_items_escapes_the_arabic_letter_mark() {
    let schema = json!({
        "$schema": DRAFT7,
        "items": {"pattern": "[", "description": "a\u{061c}b"},
    });
    assert_eq!(
        error(schema),
        aggregate(r"{'pattern': '[', 'description': 'a\u061cb'}")
    );
}

#[test]
fn draft7_items_uses_python_scalar_printability_and_escape_widths() {
    let description = concat!(
        "\0\u{0008}\t\n\u{000b}\u{000c}\r ~\u{007f}\u{0085}\u{00a0}\u{00ad}þĀ",
        "\u{0378}\u{061c}\u{0654}\u{115f}\u{180e}\u{200d}\u{2028}\u{2029}\u{202f}",
        "\u{2065}\u{3000}\u{e000}\u{f8ff}\u{fe0f}\u{feff}\u{fffd}\u{fffe}\u{ffff}",
        "\u{10000}\u{1000b}\u{1000c}\u{1d173}\u{1fae8}\u{1fae9}\u{2ebf0}",
        "\u{323af}\u{323b0}\u{e0001}\u{f0000}\u{10ffff}",
    );
    let expected = concat!(
        r"{'description': '\x00\x08\t\n\x0b\x0c\r ~\x7f\x85\xa0\xadþĀ\u0378\u061c",
        "\u{0654}\u{115f}",
        r"\u180e\u200d\u2028\u2029\u202f\u2065\u3000\ue000\uf8ff",
        "\u{fe0f}",
        r"\ufeff",
        "\u{fffd}",
        r"\ufffe\uffff",
        "\u{10000}\u{1000b}",
        r"\U0001000c\U0001d173",
        "\u{1fae8}",
        r"\U0001fae9",
        "\u{2ebf0}\u{323af}",
        r"\U000323b0\U000e0001\U000f0000\U0010ffff', 'pattern': '['}",
    );
    let schema = json!({
        "$schema": DRAFT7,
        "items": {"description": description, "pattern": "["},
    });
    assert_eq!(error(schema), aggregate(expected));
}

#[test]
fn draft7_dependencies_preserve_python_quoting() {
    for (description, expected) in [
        (
            "café\u{061c} 'single' \"double\" \\ 🫨",
            r#"{'description': 'café\u061c \'single\' "double" \\ 🫨', 'pattern': '['}"#,
        ),
        (
            "it's café\u{061c}",
            r#"{'description': "it's café\u061c", 'pattern': '['}"#,
        ),
    ] {
        let schema = json!({
            "$schema": DRAFT7,
            "dependencies": {"c": {"description": description, "pattern": "["}},
        });
        assert_eq!(error(schema), aggregate(expected));
    }
}

#[test]
fn draft7_dependency_siblings_allow_either_python_set_order() {
    let expected = [
        aggregate(r"{'description': 'a\u061cb', 'pattern': '['}"),
        aggregate(r"{'description': 'x\U000e0001y', 'pattern': '('}"),
    ];
    for dependencies in [
        json!({"z": {"description": "a\u{061c}b", "pattern": "["}, "a": {"description": "x\u{e0001}y", "pattern": "("}}),
        json!({"a": {"description": "x\u{e0001}y", "pattern": "("}, "z": {"description": "a\u{061c}b", "pattern": "["}}),
    ] {
        let actual = error(json!({"$schema": DRAFT7, "dependencies": dependencies}));
        assert!(expected.contains(&actual), "{actual:?}");
    }
}

#[test]
fn shared_regex_diagnostics_escape_repr_and_keep_the_received_value() {
    assert_eq!(
        error(json!({"properties": {"x": {"pattern": "[\u{061c}"}}})),
        r"invalid schema for tool check: '[\u061c' is not a 'regex'"
    );
    let schema = json!({"properties": {"x": {"pattern": "^z$"}}});
    let input = json!({"x": "a\u{061c}b"});
    let expected = concat!(
        "Validation failed for tool \"check\":\n",
        "  - check.x: 'a\\u061cb' does not match '^z$'\n\n",
        "Received arguments:\n{\n  \"x\": \"a\u{061c}b\"\n}",
    );
    assert_eq!(arguments("check", &schema, &input), Err(expected.into()));
}
