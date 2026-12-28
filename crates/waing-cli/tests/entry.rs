use sha2::{Digest, Sha256};
use std::process::{Command, Output};
fn run(args: &[&str]) -> Output {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_waing"))
        .args(args)
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "")
        .current_dir(root.path())
        .output()
        .unwrap();
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    output
}
#[test]
fn product_version() {
    let out = run(&["--version"]);
    let version = env!("CARGO_PKG_VERSION");
    assert_eq!(out.stdout, format!("waing {version}\n").into_bytes());
}
#[test]
fn no_implicit_provider() {
    let out = run(&["--offline", "hello"]);
    assert!(!out.status.success() && out.stdout.is_empty());
}
#[test]
fn usage() {
    let out = run(&["--help"]);
    assert!(out.status.success() && out.stdout.starts_with(b"usage: waing "));
    assert_eq!(run(&["--invalid-option"]).status.code(), Some(2));
}
fn catalog(args: &[&str], count: usize, digest: &str) {
    let out = run(args);
    assert!(out.status.success() && out.stderr.is_empty());
    assert_eq!(out.stdout.iter().filter(|&&x| x == b'\n').count(), count);
    assert_eq!(format!("{:x}", Sha256::digest(&out.stdout)), digest);
}
#[test]
fn models() {
    catalog(
        &["--offline", "--list-models"],
        1424,
        "8161cbd7454ad0f415fa85dfe5dafc57fadcc763a5f38c7d585e5ee3796caf13",
    );
}
#[test]
fn verbose_models() {
    catalog(
        &["--offline", "--list-models", "--verbose-models"],
        1424,
        "8a1423d255bcced93f65893be1bdb5b08038fe5056d3e002cea9f032d12ee4d7",
    );
}
#[test]
fn providers() {
    catalog(
        &["--offline", "--list-providers"],
        35,
        "7d660a25e01a8199848bf7c41ed3164cf34c579b42527054c984068d83dc4b86",
    );
}
#[test]
fn verbose_providers() {
    catalog(
        &["--offline", "--list-providers", "--verbose-models"],
        35,
        "56da9c680c78af08dd19543d03b862d48de590200c727c2f7bdac86a8253c977",
    );
}

fn offline_lines(lines: &[u8]) -> Output {
    use std::io::Write;
    use std::process::Stdio;
    let root = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", root.path())
        .env("PATH", "")
        .current_dir(root.path())
        .args(["--offline", "--mode", "interactive"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let _ = child.stdin.take().unwrap().write_all(lines);
    let out = child.wait_with_output().unwrap();
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
    out
}
#[test]
fn local_session_and_catalog() {
    let out = offline_lines(
        b"/session\n/model amazon-bedrock/amazon.nova-2-lite-v1:0\n/session\n/exit\n/session\n",
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert_eq!(text.matches("ID: offline").count(), 2);
    assert!(text.contains("Model: amazon-bedrock/amazon.nova-2-lite-v1:0"));
    assert!(out.status.success());
}
#[test]
fn offline_bots_returns_to_session() {
    let out = offline_lines(b"/bots\n1\n1\n/session\n/exit\n");
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(
        text.contains("Bots · List") && text.contains("ID: offline"),
        "{text}"
    );
    assert!(out.status.success());
}
#[test]
fn no_offline_authority() {
    for input in [
        "/bots\n2\n/exit\n",
        "!touch forbidden\n/exit\n",
        "private prompt\n/exit\n",
        "/install private\n/exit\n",
    ] {
        let out = offline_lines(input.as_bytes());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("Access denied"),
            "{input}"
        );
        assert!(!out.status.success());
        assert!(!String::from_utf8_lossy(&out.stdout).contains("private"));
    }
}
#[test]
fn escape_sequences_are_not_reflected() {
    let out = offline_lines(b"/bad\x1b[2J\n/exit\n");
    assert!(out.status.success() && !out.stdout.contains(&27));
}

#[test]
fn approved_local_shell_runs() {
    let call = "/tool bash {\"command\":\"printf tulip-$((40+2))\"}";
    let base = ["--offline", "--tools", "bash", "--no-session", call];
    let approved: Vec<_> = ["--approve"].iter().chain(&base).copied().collect();
    let out = run(&approved);
    assert!(out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("tulip-42"),
        "{out:?}"
    );
    let out = run(&base);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("tulip-42"),
        "{out:?}"
    );
    // Approval alone never enables a tool that was not named.
    let out = run(&[
        "--approve",
        "--offline",
        "--tools",
        "read",
        "--no-session",
        call,
    ]);
    assert!(
        !String::from_utf8_lossy(&out.stdout).contains("tulip-42"),
        "{out:?}"
    );
}

/// None of these may reach the network. Each stops before a request exists.
#[test]
fn openai_needs_explicit_consent_and_a_key() {
    let home = tempfile::tempdir().unwrap();
    let ask = |args: &[&str], key: Option<&str>| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_waing"));
        c.args(["--provider", "openai", "--no-session"])
            .args(args)
            .arg("hello")
            .env_clear()
            .env("HOME", home.path())
            .current_dir(home.path());
        if let Some(key) = key {
            c.env("OPENAI_API_KEY", key);
        }
        let out = c.output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{args:?}");
        assert!(out.stdout.is_empty());
        String::from_utf8(out.stderr).unwrap()
    };
    let model = ["--model", "gpt-6.1-sol"];
    let with = |more: &[&'static str]| [&model[..], more].concat();
    // A key file in the working directory is never read.
    std::fs::write(home.path().join(".env"), "OPENAI_API_KEY=from-file\n").unwrap();
    assert!(ask(&with(&["--approve"]), None).contains("OPENAI_API_KEY"));
    assert!(ask(&with(&["--approve"]), Some("")).contains("OPENAI_API_KEY"));
    assert!(ask(&with(&[]), Some("synthetic")).contains("--approve"));
    assert!(ask(&with(&["--no-approve"]), Some("synthetic")).contains("--approve"));
    assert!(ask(&with(&["--approve", "--offline"]), Some("synthetic")).contains("--offline"));
    // Only tools this executor has can be offered.
    assert!(ask(&with(&["--approve", "--tools", "read,echo"]), Some("synthetic")).contains("--tools"));
    assert!(ask(&["--approve"], Some("synthetic")).contains("--model"));
    let odd = ask(&with(&["--approve"]), Some("synthetic key"));
    assert!(odd.contains("OPENAI_API_KEY") && !odd.contains("synthetic"));
}

#[test]
fn explicit_openai_dotenv_needs_consent_and_one_unambiguous_key() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path();
    let invoke = |flags: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear()
            .env("HOME", dir)
            .current_dir(dir)
            .args(["--provider", "openai", "--model", "gpt-6-luna", "--no-session",
                "--no-tools", "--dotenv", "selected.env"])
            .args(flags)
            .arg("hello")
            .output().unwrap();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let stderr = String::from_utf8(out.stderr).unwrap();
        assert!(!stderr.contains("synthetic"));
        stderr
    };
    assert!(invoke(&[]).contains("--approve"));
    assert!(invoke(&["--approve", "--offline"]).contains("--offline"));
    assert!(invoke(&["--approve"]).contains("Cannot read --dotenv"));
    for invalid in [
        "OTHER=synthetic\n",
        "OPENAI_API_KEY=\n",
        "OPENAI_API_KEY=synthetic-one\nOPENAI_API_KEY=synthetic-two\n",
        "OPENAI_API_KEY=$(echo synthetic)\n",
    ] {
        std::fs::write(dir.join("selected.env"), invalid).unwrap();
        assert!(invoke(&["--approve"]).contains("one valid OPENAI_API_KEY"));
    }
}

#[cfg(feature = "bots-only")]
#[test]
fn personal_help_uses_the_installed_client_name() {
    let output = Command::new(env!("CARGO_BIN_EXE_waing-bots"))
        .arg("--help")
        .env_clear()
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("waing-bots bots create"));
    assert!(!help.contains("  waing bots "));
}

#[test]
fn a_bare_pipe_cannot_grant_provider_access() {
    let out = run(&[]);
    assert!(!out.status.success());
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("--offline --tools echo"));
}
