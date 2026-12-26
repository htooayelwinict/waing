use super::package_support::snapshot;
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};

fn run(
    home: &Path,
    agent: &Path,
    pin: Option<&str>,
    args: &[&str],
    confirm: Option<&Path>,
) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_waing"));
    cmd.env_clear()
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_CODING_AGENT_DIR", agent)
        .current_dir(home)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(id) = pin {
        cmd.env("WAING_PACKAGE_PROFILE_ID", id);
    }
    let mut child = cmd.spawn().unwrap();
    let mut input = child.stdin.take().unwrap();
    if let Some(target) = confirm {
        let _ = writeln!(input, "{}", target.display());
    }
    drop(input);
    child.wait_with_output().unwrap()
}
fn ok(out: Output) -> String {
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}
fn init(home: &Path) -> String {
    let agent = home.join("native");
    let out = run(home, &agent, None, &["package-init"], Some(&agent));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(agent.to_str().unwrap()),
        "{:?}",
        out
    );
    let pin = ok(out).trim().to_owned();
    assert_eq!(pin.len(), 36);
    pin
}
#[test]
fn provision_is_explicit() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let agent = home.join("native");
    fs::create_dir(&agent).unwrap();
    let old = home.join(".waing/agent");
    fs::create_dir_all(&old).unwrap();
    let legacy = snapshot(&old);
    let other = home.join("other");
    fs::create_dir(&other).unwrap();
    fs::write(other.join("keep"), b"keep").unwrap();
    for (dir, answer) in [
        (&agent, None),
        (&agent, Some(&other)),
        (&old, Some(&old)),
        (&other, Some(&other)),
    ] {
        let before = snapshot(&home);
        let out = run(
            &home,
            dir,
            None,
            &["package-init"],
            answer.map(|p| p.as_path()),
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(out.stdout.is_empty());
        assert_eq!(snapshot(&home), before);
    }
    let pin = init(&home);
    assert_eq!(snapshot(&old), legacy);
    let before = snapshot(&home);
    assert_eq!(
        ok(run(
            &home,
            &agent,
            Some(&pin),
            &["list", "--offline", "--json"],
            None
        )),
        "[]\n"
    );
    for id in [None, Some("bad")] {
        assert_eq!(
            run(&home, &agent, id, &["list", "--offline", "--json"], None)
                .status
                .code(),
            Some(1)
        );
    }
    assert_eq!(
        run(&home, &agent, None, &["package-init"], Some(&agent))
            .status
            .code(),
        Some(1)
    );
    assert_eq!(snapshot(&home), before);
}
#[test]
fn provision_missing_and_linked() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let target = home.join("target");
    fs::create_dir(&target).unwrap();
    let link = home.join("link");
    std::os::unix::fs::symlink(&target, &link).unwrap();
    for dir in [
        link.clone(),
        link.join("child"),
        home.join(".waing/agent"),
    ] {
        let before = snapshot(&home);
        assert_eq!(
            run(&home, &dir, None, &["package-init"], Some(&dir))
                .status
                .code(),
            Some(1)
        );
        assert_eq!(snapshot(&home), before);
    }
    let pin = init(&home);
    assert_eq!(
        ok(run(
            &home,
            &home.join("native"),
            Some(&pin),
            &["list", "--offline", "--json"],
            None
        )),
        "[]\n"
    );
}

fn enroll(home: &Path, pin: &str, project: &Path) -> Output {
    run(
        home,
        &home.join("native"),
        Some(pin),
        &["package-enroll", "--cwd", project.to_str().unwrap()],
        Some(project),
    )
}

#[test]
fn enrollment_is_separate_and_extends_one_roster() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let agent = home.join("native");
    let pin = init(&home);
    let existing = home.join("existing");
    fs::create_dir_all(existing.join(".waing")).unwrap();
    let p = home.join("p");
    fs::create_dir(&p).unwrap();
    let q = home.join("q");
    fs::create_dir(&q).unwrap();
    let before = snapshot(&home);
    for output in [
        enroll(&home, &pin, &existing),
        enroll(&home, "wrong", &p),
        enroll(&home, &pin, &agent),
        run(
            &home,
            &agent,
            Some(&pin),
            &["package-enroll", "--cwd", "p"],
            None,
        ),
    ] {
        assert_eq!(output.status.code(), Some(1));
        assert!(output.stdout.is_empty());
    }
    assert_eq!(before, snapshot(&home));
    let anchor = agent.join(".package-activation");
    let old = fs::read(&anchor).unwrap();
    assert_eq!(ok(enroll(&home, &pin, &p)), "");
    let read = || serde_json::from_slice::<serde_json::Value>(&fs::read(&anchor).unwrap()).unwrap();
    let first = read();
    assert_eq!(first["membership"], 2);
    assert!(p.join(".waing/.package-revision").is_file());
    fs::rename(&p, home.join("away")).unwrap();
    assert_eq!(ok(enroll(&home, &pin, &q)), "");
    assert_eq!(read()["membership"], 3);
    assert_eq!(read()["profile"], pin);
    assert_eq!(read()["epoch"], 1);
    assert_eq!(read()["bindings"][1], first["bindings"][1]);
    assert_eq!(
        ok(run(
            &home,
            &agent,
            Some(&pin),
            &["list", "--offline", "--json"],
            None
        )),
        "[]\n"
    );
    fs::write(anchor, old).unwrap();
    let before = snapshot(&home);
    assert_eq!(
        run(
            &home,
            &agent,
            Some(&pin),
            &["list", "--offline", "--json"],
            None
        )
        .status
        .code(),
        Some(1)
    );
    assert_eq!(snapshot(&home), before);
}

#[test]
fn config_is_read_only_and_preserves_source_order() {
    use super::package_support::{PROFILE, enrolled, seal};
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let agent = home.join("native");
    enrolled(&home, &[], false);
    let settings=br#"{"unknown":{"keep":1},"packages":["first",{"source":"off","enabled":false},{},"first"]}"#;
    fs::write(agent.join("settings.json"), settings).unwrap();
    let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
    db.execute(
        "UPDATE bindings SET document=?,digest=?",
        rusqlite::params![
            settings.as_slice(),
            format!("{:x}", Sha256::digest(settings))
        ],
    )
    .unwrap();
    seal(&agent, &db);
    drop(db);
    let before = snapshot(&home);
    assert_eq!(
        ok(run(
            &home,
            &agent,
            Some(PROFILE),
            &["config", "--offline"],
            None
        )),
        "first\noff\nfirst\n"
    );
    assert_eq!(snapshot(&home), before);
    ok(run(
        &home,
        &agent,
        Some(PROFILE),
        &["config", "--add", "x"],
        None,
    ));
    assert_eq!(
        ok(run(
            &home,
            &agent,
            Some(PROFILE),
            &["config", "--offline"],
            None
        )),
        "first\noff\nfirst\nx\n"
    );
}

#[test]
fn trust_matrix() {
    use super::package_support::{PROFILE, enrolled, seal};
    use sha2::{Digest, Sha256};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let agent = home.join("native");
    let p = home.join("project");
    fs::create_dir(&p).unwrap();
    enrolled(&home, &[], false);
    let settings = br#"{"defaultProjectTrust":"always","packages":["global"]}"#;
    fs::write(agent.join("settings.json"), settings).unwrap();
    let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
    db.execute(
        "UPDATE bindings SET document=?,digest=?",
        rusqlite::params![
            settings.as_slice(),
            format!("{:x}", Sha256::digest(settings))
        ],
    )
    .unwrap();
    seal(&agent, &db);
    drop(db);
    ok(enroll(&home, PROFILE, &p));
    let check = |value: serde_json::Value, flags: &[&str], code: i32| {
        fs::write(agent.join("trust.json"), value.to_string()).unwrap();
        let before = snapshot(&home);
        for verb in ["config", "list"] {
            let mut args = vec![verb, "--offline", "--local", "--cwd", p.to_str().unwrap()];
            if verb == "list" {
                args.push("--json")
            }
            args.extend_from_slice(flags);
            let out = run(&home, &agent, Some(PROFILE), &args, None);
            assert_eq!(out.status.code(), Some(code), "{out:?}");
            assert_eq!(
                out.stdout,
                if code == 0 && verb == "list" {
                    b"[]\n".to_vec()
                } else {
                    vec![]
                }
            );
        }
        assert_eq!(
            ok(run(
                &home,
                &agent,
                Some(PROFILE),
                &["config", "--no-approve"],
                None
            )),
            "global\n"
        );
        assert_eq!(before, snapshot(&home));
    };
    use serde_json::json;
    check(json!({(p.to_str().unwrap()):false}), &["--approve"], 0);
    check(json!({(p.to_str().unwrap()):true}), &["--no-approve"], 1);
    check(
        json!({(p.to_str().unwrap()):false,(home.to_str().unwrap()):true}),
        &[],
        1,
    );
    check(json!({}), &[], 0);
    check(
        json!({(p.to_str().unwrap()):null,(home.to_str().unwrap()):false}),
        &[],
        1,
    );
    check(json!({}), &["--approve", "--no-approve"], 2);
    let second = home.join("other");
    fs::create_dir(&second).unwrap();
    let pin = init(&second);
    let agent2 = second.join("native");
    let read = |flags: &[&str]| {
        run(
            &second,
            &agent2,
            Some(&pin),
            &[
                &["config", "--local", "--cwd", p.to_str().unwrap()][..],
                flags,
            ]
            .concat(),
            None,
        )
    };
    assert_eq!(read(&["--approve"]).status.code(), Some(1));
    let q = second.join("q");
    fs::create_dir(&q).unwrap();
    ok(enroll(&second, &pin, &q));
    assert_eq!(
        run(
            &second,
            &agent2,
            Some(&pin),
            &["config", "--local", "--cwd", q.to_str().unwrap()],
            None
        )
        .status
        .code(),
        Some(1)
    );
}

#[test]
fn plain_and_invalid_cwd() {
    let t = tempfile::tempdir().unwrap();
    let home = t.path().canonicalize().unwrap();
    let agent = home.join("native");
    let pin = init(&home);
    let read = |args: &[&str]| run(&home, &agent, Some(&pin), args, None);
    let before = snapshot(&home);
    let plain = read(&["list"]);
    let invalid = read(&["config", "--cwd", "missing"]);
    let expanded = read(&["list", "--json", "--cwd", "~"]);
    assert_eq!(
        [
            plain.status.code(),
            invalid.status.code(),
            expanded.status.code()
        ],
        [Some(0), Some(1), Some(0)]
    );
    assert_eq!(ok(plain), "No installed packages\n");
    assert_eq!(ok(expanded), "[]\n");
    assert_eq!(snapshot(&home), before);
}

#[test]
fn legacy_agent_alias() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let legacy = home.join(".waing");
    let external = home.join("external");
    fs::create_dir(&legacy).unwrap();
    fs::create_dir(&external).unwrap();
    std::os::unix::fs::symlink(&external, legacy.join("agent")).unwrap();
    let before = snapshot(&external);
    for target in [external.clone(), external.join("child")] {
        let out = run(&home, &target, None, &["package-init"], Some(&target));
        assert_eq!(out.status.code(), Some(1));
        assert_eq!(snapshot(&external), before);
    }
}
#[test]
fn enrollment_usage() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    for args in [
        &["package-enroll"][..],
        &["package-enroll", "--cwd"],
        &["package-enroll", "--cwd", "--approve"],
        &["package-enroll", "extra"],
    ] {
        let out = run(&home, &home.join("native"), None, args, None);
        assert_eq!(out.status.code(), Some(2));
        assert!(out.stdout.is_empty());
    }
    assert_eq!(fs::read_dir(home).unwrap().count(), 0);
}

#[test]
fn private_namespace_isolation() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let agent = home.join("native");
    let pin = init(&home);
    let checkout = home.join("legacy");
    let store = checkout.join(".waing/packages");
    fs::create_dir_all(&store).unwrap();
    let before = snapshot(&home);
    let mut codes = vec![];
    for target in [
        store.join("new"),
        home.join(".WAING"),
        agent.join("packages").join("child"),
    ] {
        codes.push(
            run(&home, &target, None, &["package-init"], Some(&target))
                .status
                .code(),
        );
    }
    codes.push(enroll(&home, &pin, &store).status.code());
    assert_eq!(codes, [Some(1); 4]);
    assert_eq!(before, snapshot(&home));
}

#[test]
fn sibling_owner_is_not_a_workspace() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let pin = init(&home);
    let sibling = home.join("sibling");
    ok(run(
        &home,
        &sibling,
        None,
        &["package-init"],
        Some(&sibling),
    ));
    let before = snapshot(&home);
    let out = enroll(&home, &pin, &sibling);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(before, snapshot(&home));
}
