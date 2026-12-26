//! First regex declaration diagnostics from Waing on CPython 3.13.13 with
//! jsonschema 4.26.0 and jsonschema-specifications 2025.9.1.
use serde_json::{Value, json};
use waing_host::validation::arguments;

const DRAFT7: &str = "http://json-schema.org/draft-07/schema#";
const DRAFT2019: &str = "https://json-schema.org/draft/2019-09/schema";
const DRAFT2020: &str = "https://json-schema.org/draft/2020-12/schema";

fn schema(draft: &str, body: &str) -> Value {
    // Parse the object so the test controls the input order explicitly.
    serde_json::from_str(&format!("{{\"$schema\":{},{body}}}", json!(draft))).unwrap()
}

fn expect_first(draft: &str, cases: &[(&str, &str)]) {
    let mut mismatches = Vec::new();
    for (body, pattern) in cases {
        let schema = schema(draft, body);
        let expected = Err(regex_error(pattern));
        let actual = arguments("check", &schema, &json!({}));
        if actual != expected {
            mismatches.push(format!(
                "{body}\n  expected {expected:?}\n  actual   {actual:?}"
            ));
        }
    }
    assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
}

#[test]
fn declaration_draft_uses_python_metaschema_identifiers() {
    let competing = r#""pattern":"[","properties":{"x":{"pattern":"("}}"#;
    for (uri, first) in [
        ("https://json-schema.org/draft-07/schema#", "("),
        ("http://json-schema.org/draft-04/schema#", "["),
        ("https://json-schema.org/draft-04/schema#", "("),
        ("http://json-schema.org/draft-06/schema#", "["),
        ("https://json-schema.org/draft-06/schema#", "("),
        (DRAFT7, "["),
        ("http://json-schema.org/draft-07/schema", "["),
        ("HTTP://json-schema.org/draft-07/schema#", "["),
        ("http://json-schema.org/draft-07/schema?", "["),
        ("http://json-schema.org/draft-07/schema?#", "["),
        ("\n\t http://json-schema.org/draft-07/schema#", "["),
        ("http://json-\nschema.org/draft-07/schema#", "["),
        ("http://json-schema.org/draft-07/schema?x", "("),
        ("http://JSON-SCHEMA.ORG/draft-07/schema#", "("),
        ("http://json-schema.org/draft-07/schema##", "("),
        ("http://json-schema.org/draft-07/schema#abc", "("),
        ("https://json-schema.org/draft-07/schema", "("),
        (DRAFT2020, "("),
    ] {
        let schema = schema(uri, competing);
        assert_eq!(schema["$schema"], uri);
        check_first(uri, &schema, first);
    }

    let competing = r#""items":{"pattern":"["},"unevaluatedItems":{"pattern":"("}"#;
    for (uri, first) in [
        (DRAFT2019, "("),
        ("http://json-schema.org/draft/2019-09/schema", "["),
        (DRAFT2020, "["),
        ("http://json-schema.org/draft/2020-12/schema", "["),
    ] {
        check_first(uri, &schema(uri, competing), first);
    }
}

fn regex_error(pattern: &str) -> String {
    format!("invalid schema for tool check: '{pattern}' is not a 'regex'")
}

fn check_first(context: &str, schema: &Value, pattern: &str) {
    let expected = regex_error(pattern);
    assert_eq!(
        arguments("check", schema, &json!({})),
        Err(expected),
        "{context}"
    );
}

#[test]
fn draft7_checks_pattern_before_applicator_keywords() {
    expect_first(
        DRAFT7,
        &[
            (r#""pattern":"[","properties":{"x":{"pattern":"("}}"#, "["),
            (r#""properties":{"x":{"pattern":"("}},"pattern":"[""#, "["),
            (
                r#""allOf":[{"pattern":"["}],"additionalProperties":{"pattern":"("}"#,
                "(",
            ),
            (
                r#""additionalProperties":{"pattern":"("},"allOf":[{"pattern":"["}]"#,
                "(",
            ),
            (r#""pattern":"[","additionalItems":{"pattern":"("}"#, "["),
            (r#""additionalItems":{"pattern":"("},"pattern":"[""#, "["),
        ],
    );
}

#[test]
fn draft2020_checks_core_then_applicators_then_validation() {
    expect_first(
        DRAFT2020,
        &[
            (r#""pattern":"[","properties":{"x":{"pattern":"("}}"#, "("),
            (r#""properties":{"x":{"pattern":"("}},"pattern":"[""#, "("),
            (
                r#""allOf":[{"pattern":"["}],"additionalProperties":{"pattern":"("}"#,
                "(",
            ),
            (
                r#""additionalProperties":{"pattern":"("},"allOf":[{"pattern":"["}]"#,
                "(",
            ),
            (
                r#""pattern":"[","definitions":{"a":{"pattern":"("}},"$defs":{"b":{"pattern":")"}}"#,
                ")",
            ),
            (
                r#""$defs":{"b":{"pattern":")"}},"definitions":{"a":{"pattern":"("}},"pattern":"[""#,
                ")",
            ),
            (
                r#""unevaluatedItems":{"pattern":"("},"items":{"pattern":"["}"#,
                "[",
            ),
            (
                r#""items":{"pattern":"["},"unevaluatedItems":{"pattern":"("}"#,
                "[",
            ),
            (
                r#""dependencies":{"a":{"pattern":"["}},"not":{"pattern":"("}"#,
                "(",
            ),
        ],
    );
    let default_draft: Value =
        serde_json::from_str(r#"{"pattern":"[","properties":{"x":{"pattern":"("}}}"#).unwrap();
    assert_eq!(
        arguments("check", &default_draft, &json!({})),
        Err("invalid schema for tool check: '(' is not a 'regex'".into())
    );
}

#[test]
fn draft2019_checks_unevaluated_items_with_the_applicators() {
    expect_first(
        DRAFT2019,
        &[
            (
                r#""items":{"pattern":"["},"unevaluatedItems":{"pattern":"("}"#,
                "(",
            ),
            (
                r#""unevaluatedItems":{"pattern":"("},"items":{"pattern":"["}"#,
                "(",
            ),
        ],
    );
}

#[test]
fn pattern_properties_checks_all_children_before_regex_keys() {
    for draft in [DRAFT7, DRAFT2020] {
        expect_first(
            draft,
            &[
                (r#""patternProperties":{"[":{},"x":{"pattern":"("}}"#, "("),
                (r#""patternProperties":{"x":{"pattern":"("},"[":{}}"#, "("),
                (r#""patternProperties":{")":{},"[":{}}"#, ")"),
                (r#""patternProperties":{"[":{},")":{}}"#, "["),
                (r#""allOf":[{"pattern":"("},{"pattern":"["}]"#, "("),
            ],
        );
    }
}

#[test]
fn either_invalid_child_can_be_reported_in_schema_maps() {
    // The Python metaschema visits these children through additionalProperties,
    // which iterates a set. Both diagnostics occur across Python hash seeds.
    let expected = ["(", "["].map(regex_error);
    for draft in [DRAFT7, DRAFT2020] {
        for body in [
            r#""properties":{"z":{"pattern":"("},"a":{"pattern":"["}}"#,
            r#""properties":{"a":{"pattern":"["},"z":{"pattern":"("}}"#,
            r#""patternProperties":{"z":{"pattern":"("},"a":{"pattern":"["}}"#,
            r#""patternProperties":{"a":{"pattern":"["},"z":{"pattern":"("}}"#,
        ] {
            let result = arguments("check", &schema(draft, body), &json!({}));
            let error = result.expect_err("both child schemas contain invalid patterns");
            assert!(expected.contains(&error), "{draft}: {body}: {error}");
        }
    }
}

#[test]
fn admission_and_coercion_controls() {
    for draft in [DRAFT7, DRAFT2020] {
        let valid = schema(
            draft,
            r#"
            "properties":{"count":{"type":"integer"},"v":{"pattern":"x"}},
            "default":{"pattern":"["},"examples":[{"pattern":"("}]"#,
        );
        assert_eq!(
            arguments("check", &valid, &json!({"count":"2","v":"x"})),
            Ok(json!({"count":2,"v":"x"}))
        );
        let lazy = schema(
            draft,
            r#""patternProperties":{"(?i)a":{},"(?m)b":{}},"additionalProperties":false"#,
        );
        assert_eq!(arguments("check", &lazy, &json!({})), Ok(json!({})));
    }
    let legacy = r#""additionalItems":{"pattern":"["}"#;
    expect_first(DRAFT7, &[(legacy, "[")]);
    assert_eq!(
        arguments("check", &schema(DRAFT2020, legacy), &json!({})),
        Ok(json!({}))
    );
}
