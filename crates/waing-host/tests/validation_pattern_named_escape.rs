//! Named regex escape expectations from CPython 3.13 and Unicode 15.1.
use serde_json::{Value, json};
use waing_host::validation::arguments;

fn check(pattern: &str, text: &str) -> Result<Value, String> {
    arguments(
        "check",
        &json!({"properties": {"value": {"type": "string", "pattern": pattern}}}),
        &json!({"value": text}),
    )
}

#[test]
fn named_escapes_resolve_canonical_names_aliases_and_numbered_names() {
    for (pattern, value) in [
        (
            r"\A\N{latin small letter a}\N{EM DASH}\N{KAKTOVIK NUMERAL ZERO}\Z",
            "a—𝋀",
        ),
        (r"\A\N{NuL}\N{LF}\N{LATIN CAPITAL LETTER GHA}\Z", "\0\nƢ"),
        (
            r"\A\N{CJK UNIFIED IDEOGRAPH-2ee5d}\N{HANGUL SYLLABLE GAG}\Z",
            "𮹝각",
        ),
        (
            r"\A\N{TANGUT IDEOGRAPH-17000}\N{KHITAN SMALL SCRIPT CHARACTER-18B00}\N{NUSHU CHARACTER-1B170}\Z",
            "𗀀𘬀𛅰",
        ),
        (
            r"(?x)\A\N{NUMBER SIGN}\N{SPACE}\N{LATIN SMALL LETTER A}\Z",
            "# a",
        ),
    ] {
        assert_eq!(
            check(pattern, value),
            Ok(json!({"value": value})),
            "{pattern}"
        );
    }
}

#[test]
fn named_escapes_work_in_classes_ranges_and_ascii_mode() {
    for (pattern, value) in [
        (
            r"\A[\N{LATIN SMALL LETTER A}-\N{LATIN SMALL LETTER C}]\Z",
            "b",
        ),
        (r"(?a)\A[\N{GREEK SMALL LETTER OMEGA}]\Z", "ω"),
        (r"(?i)\A[\N{GREEK CAPITAL LETTER OMEGA}]\Z", "ω"),
        (
            r"\A[^\N{RIGHT SQUARE BRACKET}]\N{RIGHT SQUARE BRACKET}\Z",
            "x]",
        ),
        (r"\A\\N\{a\}\x61\u03A9\U0001F600\Z", r"\N{a}aΩ😀"),
    ] {
        assert_eq!(
            check(pattern, value),
            Ok(json!({"value": value})),
            "{pattern}"
        );
    }
    let result = check(r"\A[\N{LATIN SMALL LETTER A}]\Z", "b");
    assert!(
        result
            .as_ref()
            .is_err_and(|err| err.contains("does not match")),
        "{result:?}"
    );
}

#[test]
fn unknown_malformed_and_sequence_names_are_invalid_regexes() {
    for pattern in [
        r"\N{KEYCAP NUMBER SIGN}",
        r"[\N{KEYCAP NUMBER SIGN}]",
        r"\N{CYRILLIC CAPITAL LETTER TJE}",
        r"\N{HANGUL SYLLABLE NGA}",
        r"\N{CJK UNIFIED IDEOGRAPH-2EE5E}",
        r"\N{TANGUT IDEOGRAPH-017000}",
        r"\N{LATIN  SMALL LETTER A}",
        r"\N{LATIN SMALL LETTER A }",
        r"\N{ſPACE}",
        r"\N{}",
        r"\N{SPACE",
        r"\N",
    ] {
        let result = check(pattern, "x");
        assert!(
            result
                .as_ref()
                .is_err_and(|err| err.ends_with("is not a 'regex'")),
            "{pattern}: {result:?}"
        );
    }
}
