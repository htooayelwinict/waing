use waing_host::cli::{self, Exit};
fn status(args: &[&str]) -> i32 {
    cli::main(args, "3.3.2", |_| Exit {
        code: 0,
        stdout: String::new(),
        stderr: String::new(),
    })
    .code
}
#[test]
fn generation_rejected_before_dispatch() {
    for args in [
        ["--temperature", "-0.01"],
        ["--temperature", "2.1"],
        ["--top-p", "NaN"],
        ["--top-p", "1.01"],
        ["--timeout-seconds", "0"],
        ["--timeout-seconds", "inf"],
        ["--stop", "[1]"],
        ["--stop", "[broken"],
    ] {
        assert_eq!(status(&args), 2, "{args:?}");
    }
}
#[test]
fn only_last_generation_option_takes_effect() {
    assert_eq!(
        status(&["--max-tokens", "0", "--max-tokens", "42", "hello"]),
        0
    );
    assert_eq!(
        status(&["--temperature", "3", "--temperature", "1", "hello"]),
        0
    );
    assert_eq!(
        status(&[
            "--temperature",
            "0",
            "--top-p",
            "1",
            "--timeout-seconds",
            ".1",
            "--stop",
            r#"["\n", "end"]"#
        ]),
        0
    );
}
