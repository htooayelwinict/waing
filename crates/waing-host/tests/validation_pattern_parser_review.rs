//! Admission regressions reproduced with CPython 3.13's re module.
use serde_json::{Value, json};
use waing_host::validation::arguments;

fn check(pattern: &str, text: &str) -> Result<Value, String> {
    arguments(
        "check",
        &json!({"properties": {"value": {"type": "string", "pattern": pattern}}}),
        &json!({"value": text}),
    )
}

fn rejects_pattern(pattern: &str) {
    let result = check(pattern, "x");
    assert!(
        result
            .as_ref()
            .is_err_and(|err| err.ends_with("is not a 'regex'")),
        "{pattern:?}: {result:?}"
    );
}

#[test]
fn global_ascii_and_unicode_flags_cannot_conflict_across_groups() {
    assert_eq!(check(r"(?a)(?a)(?i)\Ax\Z", "X"), Ok(json!({"value": "X"})));
    assert_eq!(check(r"(?a)\A(?u:\w)\Z", "é"), Ok(json!({"value": "é"})));
    assert_eq!(check(r"(?u)\A(?a:\w)\Z", "x"), Ok(json!({"value": "x"})));
    for pattern in [r"(?a)(?u)x", r"(?u)(?i)(?a)x", r"(?a)(?#comment)(?u)x"] {
        assert!(check(pattern, "x").is_err(), "{pattern:?}");
    }
}

#[test]
fn lookbehind_conditions_require_closed_prior_captures() {
    assert_eq!(
        check(r"\A(a)(?<=(?(1)a|b))x\Z", "ax"),
        Ok(json!({"value": "ax"}))
    );
    assert_eq!(check(r"\A(a(?(1)b|c))\Z", "ac"), Ok(json!({"value": "ac"})));
    for pattern in [
        r"(a(?<=(?(1)a|b)))",
        r"(?P<open>a(?<=(?(open)a|b)))",
        r"(?<=(a)(?(1)b|a))x",
    ] {
        rejects_pattern(pattern);
    }
}

#[test]
fn overflowing_brace_digits_are_literal_without_a_closing_brace() {
    let digits = "9".repeat(40);
    for tail in [format!("{{{digits}"), format!("{{1,{digits}q}}")] {
        let value = format!("x{tail}");
        let pattern = format!(r"\A{value}\Z");
        assert_eq!(
            check(&pattern, &value),
            Ok(json!({"value": value})),
            "{pattern}"
        );
    }
    let pattern = format!("x{{{digits}}}");
    let result = check(&pattern, "x");
    assert!(
        result
            .as_ref()
            .is_err_and(|err| err.contains("could not compile regex")),
        "{pattern:?}: {result:?}"
    );
    assert_eq!(check(r"\Ax{2,3}\Z", "xx"), Ok(json!({"value": "xx"})));
}
