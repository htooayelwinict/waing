use super::{Regex, RegexError};

fn diagnostic(pattern: &str) -> String {
    match Regex::new(pattern) {
        Err(error) => error.to_string(),
        Ok(_) => panic!("{pattern:?} unexpectedly compiled"),
    }
}

#[test]
fn global_encoding_conflict_uses_the_python_message() {
    for pattern in [
        r"(?a)(?u)x",
        r"(?u)(?i)(?a)x",
        r"(?a)(?#comment)(?u)x",
        r"(?a)(?u)x)",
        r"(?a)(?u)(?(1)x|y)",
    ] {
        assert_eq!(
            diagnostic(pattern),
            "ASCII and UNICODE flags are incompatible",
            "{pattern}"
        );
    }
}

#[test]
fn global_encoding_conflict_precedes_width_compilation() {
    for pattern in [
        r"(?a)(?u)(?<=a+)x",
        r"(?u)(?a)(?<!a+)x",
        r"(?a)(?u)(?=(?<=[ab]+)x)x",
        r"(?a)(?u)(?<=a+)x)",
        r"(?a)(?u)(?<=a+)(?(9)x|y)",
    ] {
        match Regex::new(pattern) {
            Err(RegexError::IncompatibleGlobalEncodings) => {}
            Err(error) => panic!("{pattern:?} produced {error:?}"),
            Ok(_) => panic!("{pattern:?} unexpectedly compiled"),
        }
    }
}

#[test]
fn global_encoding_check_preserves_syntax_priority_and_limits() {
    for pattern in [r"(?au)x", r"(?a)(?u)["] {
        assert_eq!(diagnostic(pattern), "invalid regex syntax", "{pattern}");
    }
    let pattern = format!("(?a)(?u)x{{{}}}", "9".repeat(40));
    assert_eq!(diagnostic(&pattern), "regex resource limit exceeded");
    for pattern in [r"(?a)(?a)(?i)x", r"(?a)(?u:x)", r"(?u)(?a:x)"] {
        assert!(Regex::new(pattern).is_ok(), "{pattern}");
    }
}
