//! Rerun every other test in this binary as a child process and grep everything it
//! printed (prints, request and error renderings, callback pages, panics) for the
//! marker that prefixes every secret the fakes and fixtures hand out.
use crate::credentials_support::MARK;
use std::process::Command;

fn run(args: &[&str], leak: bool, secrets: Option<&std::path::Path>) -> (bool, String) {
    let mut cmd = Command::new(std::env::current_exe().unwrap());
    cmd.args(args);
    if let Some(path) = secrets {
        cmd.env("CRED_SECRETS_FILE", path);
    }
    if leak {
        cmd.env("CRED_LEAK_CONTROL", "1");
    }
    let out = cmd.output().unwrap();
    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

#[test]
fn marker_secret_never_reaches_output() {
    // Negative control: a printed secret is found.
    let (_, leaked) = run(
        &[
            "hygiene::leak_control",
            "--exact",
            "--ignored",
            "--nocapture",
        ],
        true,
        None,
    );
    assert!(leaked.contains(MARK), "the grep cannot see printed output");
    let dir = tempfile::tempdir().unwrap();
    let secrets = dir.path().join("generated");
    let (ok, text) = run(
        &["--skip", "hygiene::", "--nocapture", "--test-threads=1"],
        false,
        Some(&secrets),
    );
    // PKCE verifiers the engine generated and sent to the fake (Codex). The
    // Anthropic verifier is also the state in its authorize URL; see WP11a-K1.
    let generated = std::fs::read_to_string(&secrets).unwrap_or_default();
    let generated: Vec<&str> = generated.lines().collect();
    assert!(generated.len() >= 3, "no generated verifiers were recorded");
    let leaked = generated.iter().filter(|v| text.contains(*v)).count();
    assert_eq!(leaked, 0, "{leaked} generated verifiers were printed");
    let found = text.matches(MARK).count();
    // Fail without echoing the output, which is what is being checked.
    assert_eq!(found, 0, "marker secret printed {found} times");
    assert!(ok, "a credential test failed in the child run");
    assert!(text.contains("test result: ok"));
    assert!(
        text.contains("callback page"),
        "callback pages were not captured"
    );
    assert!(
        text.contains("transport HttpRequest"),
        "requests were not captured"
    );
}

#[test]
#[ignore = "negative control for the hygiene test"]
fn leak_control() {
    if std::env::var("CRED_LEAK_CONTROL").is_ok() {
        println!("{MARK}-control");
    }
}

/// No credential code starts a process, so no secret can reach process arguments.
#[test]
fn credential_code_never_starts_a_process() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/credentials");
    let mut files = vec![dir.with_extension("rs")];
    files.extend(std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()));
    assert!(files.len() >= 4);
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        for banned in [
            "Command::",
            "process::Command",
            "print!",
            "println!",
            "eprint",
            "dbg!",
            "log::",
        ] {
            assert!(!text.contains(banned), "{} uses {banned}", file.display());
        }
    }
}
