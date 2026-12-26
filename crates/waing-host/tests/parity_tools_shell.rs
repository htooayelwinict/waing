//! Shell lifecycle parity through the authorized local tool boundary.
#![cfg(unix)]
#[allow(dead_code)]
mod parity_tools_support;
use parity_tools_support::{Held, hold};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use waing_host::{
    r#loop::ToolResult,
    policy::{LocalTools, Mode, Policy},
};

fn run(dir: &Path, command: &str, timeout: Value) -> Result<String, String> {
    run_until(dir, command, timeout, &AtomicBool::new(false))
}
fn run_until(
    dir: &Path,
    command: &str,
    timeout: Value,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let tools = LocalTools::new(dir, Policy::new(Mode::Disabled, []))
        .unwrap()
        .with_shell();
    let mut args = json!({"command": command});
    if !timeout.is_null() {
        args["timeout"] = timeout;
    }
    let call = json!({"id":"1","type":"toolCall","name":"bash","arguments":args});
    tools.authorize(&call).unwrap();
    match tools.execute(&call, cancel) {
        ToolResult::Success { text, .. } | ToolResult::Detailed { text, .. } => Ok(text),
        ToolResult::Content { content, .. } => Ok(serde_json::Value::Array(content).to_string()),
        ToolResult::Error(e) => Err(e),
    }
}

const NOTICE: &str = "Some processes may still be running because cleanup was incomplete.";

#[test]
fn exit_with_descendant_holding_output_reports_status_and_cleans_up() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let start = Instant::now();
    let script = format!("{} & sleep 0.3; printf done; exit 7", hold("alive", ""));
    let result = run(d.path(), &script, Value::Null);
    assert!(start.elapsed() < Duration::from_secs(10), "not bounded");
    assert!(alive.released(1), "descendant outlived the command");
    assert_eq!(result, Err("done\nCommand exited with code 7".into()));
}

#[test]
fn quiet_background_process_survives_a_clean_exit() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let script = format!("{} >/dev/null 2>&1 &", hold("alive", ""));
    run(d.path(), &script, Value::Null).unwrap();
    alive.started(1);
    std::thread::sleep(Duration::from_millis(200));
    assert!(alive.held());
}

#[test]
fn timeout_allows_bounded_cleanup_and_keeps_output() {
    let d = tempfile::tempdir().unwrap();
    let error = run(
        d.path(),
        "trap 'echo cleaned > trapped; exit 3' TERM; printf partial; while :; do :; done",
        json!(0.5),
    )
    .unwrap_err();
    assert_eq!(
        fs::read_to_string(d.path().join("trapped")).unwrap_or_default(),
        "cleaned\n"
    );
    assert_eq!(error, "partial\nCommand timed out after 0.5 seconds");
}

#[test]
fn timeout_escalates_when_terminate_is_ignored() {
    let d = tempfile::tempdir().unwrap();
    let mut alive = Held::new(d.path(), "alive");
    let start = Instant::now();
    let error = run(
        d.path(),
        "trap '' TERM; exec 9>alive; printf x >&9; while :; do sleep 0.05; done",
        json!(0.2),
    )
    .unwrap_err();
    assert!(error.contains("timed out"), "{error}");
    let elapsed = start.elapsed();
    assert!(elapsed >= Duration::from_secs(2), "no grace: {elapsed:?}");
    assert!(elapsed < Duration::from_secs(4), "unbounded: {elapsed:?}");
    assert!(alive.released(1));
}

#[test]
fn exit_status_keeps_only_the_conventional_byte() {
    let d = tempfile::tempdir().unwrap();
    let perl = |code: &str| {
        let command = format!("exec /usr/bin/perl -MPOSIX -e 'POSIX::_exit({code})'");
        run(d.path(), &command, Value::Null)
    };
    assert_eq!(perl("-1"), Err("\nCommand exited with code 255".into()));
    assert_eq!(perl("256"), Ok(String::new()));
}

/// Session escape is tracked on macOS only.
#[cfg(target_os = "macos")]
#[test]
fn shell_tool_contains_session_escapees_within_bounds() {
    let helper = hold("alive", "POSIX::setsid(); $SIG{TERM}=\"IGNORE\";");
    for (tail, timeout, expected) in [
        (
            "sleep 0.5; printf done; exit 4",
            Value::Null,
            "done\nCommand exited with code 4",
        ),
        (
            "printf part; wait",
            json!(1),
            "part\nCommand timed out after 1 seconds",
        ),
    ] {
        let d = tempfile::tempdir().unwrap();
        let mut alive = Held::new(d.path(), "alive");
        let start = Instant::now();
        let result = run(d.path(), &format!("{helper} & {tail}"), timeout);
        let elapsed = start.elapsed();
        assert!(alive.released(1), "escapee survived: {tail}");
        assert_eq!(result, Err(expected.into()));
        assert!(elapsed < Duration::from_secs(5), "not bounded: {elapsed:?}");
    }
}

/// The helper forks twice at once, normally before the first scan, so its
/// lineage is not seen. It still holds the output, which reveals the loss. On a
/// busy machine it may be seen and stopped, and then nothing may be reported.
#[test]
fn unseen_survivors_are_reported_after_timeout_and_abort() {
    let helper = hold("alive", "exit if fork; POSIX::setsid(); exit if fork;");
    for abort in [false, true] {
        let survived = (0..10).any(|_| {
            let d = tempfile::tempdir().unwrap();
            let mut alive = Held::new(d.path(), "alive");
            let cancel = AtomicBool::new(false);
            let script = format!("{helper}; sleep 30");
            let result = std::thread::scope(|scope| {
                scope.spawn(|| {
                    std::thread::sleep(Duration::from_millis(600));
                    cancel.store(abort, Ordering::SeqCst);
                });
                run_until(d.path(), &script, json!(1), &cancel)
            });
            let message = if abort {
                "Operation aborted"
            } else {
                "\nCommand timed out after 1 seconds"
            };
            let survived = alive.held();
            let expected = if survived {
                format!("{message}\n{NOTICE}")
            } else {
                message.into()
            };
            assert_eq!(result, Err(expected), "survived={survived}");
            survived
        });
        assert!(survived, "the loss was never exercised, abort={abort}");
    }
}

/// Bash may add its own line about a child that was terminated.
#[test]
fn ordinary_timeout_with_constant_forking_is_not_reported() {
    let d = tempfile::tempdir().unwrap();
    let loops = "for i in 1 2 3 4; do (while :; do /usr/bin/true; done) & done; wait";
    let error = run(d.path(), loops, json!(1)).unwrap_err();
    assert!(
        error.ends_with("\nCommand timed out after 1 seconds"),
        "{error}"
    );
}

// Exercise the production launch path in a subprocess so no test mutates
// PATH or HOME while another thread can be spawning a child.
#[test]
fn authorized_shell_uses_the_user_tool_path_without_inheriting_other_variables() {
    use std::{os::unix::fs::PermissionsExt, process::Command};
    const NAME: &str =
        "authorized_shell_uses_the_user_tool_path_without_inheriting_other_variables";
    if let Some(root) = std::env::var_os("WAING_TEST_SHELL_PATH_ROOT") {
        let dir = Path::new(&root);
        let expected = std::env::var("WAING_TEST_SHELL_EXPECT").unwrap();
        let script = r#"test -z "${WAING_TEST_SHELL_EXPECT+x}${WAING_COMPRESSION_LLM_API_KEY+x}${WAING_TOOL_ENV_PASSTHROUGH+x}" || exit 2
printf '%s\n' "$PATH"
case "$PATH" in
  *"/user bin"*) node; pytest ;;
  *"/.waing/agent/bin") ;;
  *) exit 3 ;;
esac
agent-probe"#;
        let got = run(dir, script, Value::Null).unwrap();
        assert_eq!(got, expected);
        use waing_host::processes::{LocalTransport, Port};
        let script = format!("exec > observed\n{script}");
        for terminal in [None, Some((24, 80))] {
            let cwd = fs::File::open(dir).unwrap();
            let mut child = LocalTransport::spawn(
                &cwd,
                Path::new("/bin/bash"),
                &["--noprofile", "--norc", "-c", &script],
                terminal,
            )
            .unwrap();
            assert_eq!(child.wait(5000).unwrap(), Some(0));
            child.release();
            assert_eq!(fs::read_to_string(dir.join("observed")).unwrap(), expected);
            fs::remove_file(dir.join("observed")).unwrap();
        }
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let first = root.join("user bin");
    let second = root.join("other");
    let agent = root.join("agent");
    let bin = agent.join("bin");
    let default_bin = root.join(".waing/agent/bin");
    for (folder, name, value) in [
        (&first, "node", "node1"),
        (&second, "node", "node2"),
        (&second, "pytest", "pytest"),
        (&bin, "agent-probe", "agent"),
        (&default_bin, "agent-probe", "agent"),
    ] {
        fs::create_dir_all(folder).unwrap();
        let p = folder.join(name);
        fs::write(&p, format!("#!/bin/sh\nprintf {value}\n")).unwrap();
        fs::set_permissions(p, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let a = first.display();
    let b = second.display();
    let c = bin.display();
    for (path, expected, agent_override) in [
        (
            Some(format!(":{a}::{b}:")),
            format!("{c}:{a}:{b}\nnode1pytestagent"),
            Some(agent.as_path()),
        ),
        (
            Some(format!("{b}:{c}:{a}")),
            format!("{b}:{c}:{a}\nnode2pytestagent"),
            Some(Path::new("~/agent")),
        ),
        (None, format!("{}\nagent", default_bin.display()), None),
        (
            Some(":".into()),
            format!("{}\nagent", default_bin.display()),
            None,
        ),
    ] {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.env_clear();
        if let Some(dir) = agent_override {
            cmd.env("WAING_CODING_AGENT_DIR", dir);
        }
        if let Some(path) = path {
            cmd.env("PATH", path);
        }
        let out = cmd
            .args(["--exact", NAME, "--nocapture"])
            .env("HOME", root)
            .env("WAING_TEST_SHELL_PATH_ROOT", root)
            .env("WAING_TEST_SHELL_EXPECT", expected)
            .env("WAING_COMPRESSION_LLM_API_KEY", "synthetic")
            .env("WAING_TOOL_ENV_PASSTHROUGH", "fixture")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{} {}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(String::from_utf8_lossy(&out.stdout).contains("1 passed"));
    }
}

/// Python get_shell_env retains HOME and TMPDIR literally, including empty
/// values, and supplies neither when absent. Run each environment in its own
/// process so parallel tests cannot observe it.
#[test]
fn authorized_jobs_keep_supplied_home_and_tmpdir() {
    use std::process::Command;
    use waing_host::processes::{LocalTransport, Port};
    const NAME: &str = "authorized_jobs_keep_supplied_home_and_tmpdir";
    if let Some(root) = std::env::var_os("WAING_TEST_DIRS_ROOT") {
        let dir = Path::new(&root);
        let expected = std::env::var("WAING_TEST_DIRS_EXPECT").unwrap();
        let script = r#"test -z "${WAING_TEST_DIRS_EXPECT+x}${WAING_COMPRESSION_LLM_API_KEY+x}" || exit 2
printf '%s|%s|%s|%s' "${HOME+x}" "$HOME" "${TMPDIR+x}" "$TMPDIR""#;
        assert_eq!(run(dir, script, Value::Null).unwrap(), expected);
        let script = format!("exec > observed\n{script}");
        for terminal in [None, Some((24, 80))] {
            let cwd = fs::File::open(dir).unwrap();
            let mut child = LocalTransport::spawn(
                &cwd,
                Path::new("/bin/bash"),
                &["--noprofile", "--norc", "-c", &script],
                terminal,
            )
            .unwrap();
            assert_eq!(child.wait(5000).unwrap(), Some(0));
            child.release();
            assert_eq!(fs::read_to_string(dir.join("observed")).unwrap(), expected);
            fs::remove_file(dir.join("observed")).unwrap();
        }
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("empty home");
    let tmp = dir.path().join("scratch area");
    fs::create_dir(&home).unwrap();
    fs::create_dir(&tmp).unwrap();
    for (values, expected) in [
        (
            Some((home.as_path(), tmp.as_path())),
            format!("x|{}|x|{}", home.display(), tmp.display()),
        ),
        (Some((Path::new(""), Path::new(""))), "x||x|".into()),
        (None, "|||".into()),
    ] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.env_clear();
        if let Some((home, tmp)) = values {
            command.env("HOME", home).env("TMPDIR", tmp);
        }
        let output = command
            .args(["--exact", NAME, "--nocapture"])
            .env("WAING_TEST_DIRS_ROOT", dir.path())
            .env("WAING_TEST_DIRS_EXPECT", expected)
            .env("WAING_COMPRESSION_LLM_API_KEY", "synthetic")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}
