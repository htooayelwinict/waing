//! 25.05. CLI and loopback model. Expectations captured with Python
//! skills.py, prompt_templates.py and DefaultResourceLoader at 0365b96b.
#[path = "../../waing-host/tests/credentials_support/mod.rs"]
mod fixture;
use serde_json::{Value, json};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

fn write(path: impl AsRef<Path>, body: &str) {
    let path = path.as_ref();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
}
fn run(bin: &Path, home: &Path, flags: &[&str], lines: &str) -> (Vec<Value>, String) {
    profile_run(bin, home, flags, lines, None)
}
fn profile_run(
    bin: &Path,
    home: &Path,
    flags: &[&str],
    lines: &str,
    profile: Option<&str>,
) -> (Vec<Value>, String) {
    let fake = fixture::Fake::start(|_, _| {
        let end = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok"}]}]}});
        (200, format!("data: {end}\n\n"))
    });
    let mut child = Command::new(bin)
        .env_clear()
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", home)
        .current_dir(home)
        .env("PATH", "/usr/bin:/bin")
        .env("OPENAI_API_KEY", "synthetic-loopback")
        .envs(profile.map(|id| ("WAING_PACKAGE_PROFILE_ID", id)))
        .envs(profile.map(|_| ("WAING_CODING_AGENT_DIR", home.join("agent"))))
        .env(
            "WAING_TEST_LOOPBACK_PORT",
            fake.url().rsplit(':').next().unwrap(),
        )
        .args([
            "--provider",
            "openai",
            "--model",
            "gpt-5.4",
            "--approve",
            "--no-session",
            "--tools",
            "read",
        ])
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(lines.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    (
        fake.hits().iter().map(|h| h.json()).collect(),
        String::from_utf8(out.stdout).unwrap(),
    )
}
fn binary() -> PathBuf {
    env!("CARGO_BIN_EXE_waing").into()
}
fn instructions(body: &Value) -> &str {
    body["input"][0]["content"].as_str().unwrap()
}
fn sent(body: &Value) -> &str {
    body["input"].as_array().unwrap().last().unwrap()["content"][0]["text"]
        .as_str()
        .unwrap()
}

#[test]
fn python_skill_metadata_reaches_the_model_and_explicit_invocations() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join(".waing/agent/skills");
    for (dir, meta) in [
        (
            "folded",
            "name: \"report\" # retained\ndescription: >-\n  First line\n  then second\nallowed-tools: [read, \"grep\", read, 3, null]",
        ),
        (
            "private",
            "description: Kept hidden\ndisable-model-invocation: Yes",
        ),
        (
            "quoted",
            "description: \"literal # text\"\ndisable-model-invocation: \"true\"",
        ),
        ("bad", "description: [broken"),
        (
            "child",
            "base: &defaults {description: Reused}\n<<: *defaults",
        ),
    ] {
        write(
            root.join(dir).join("SKILL.md"),
            &format!("---\n{meta}\n---\nDo work."),
        );
    }
    write(
        root.join("long/SKILL.md"),
        &format!("---\ndescription: {}\n---\nUnicode", "界".repeat(400)),
    );
    write(
        home.path().join("extra/input"),
        "---\nname: plain\ndescription: No suffix\nallowed-tools: read, grep read\n---\nPlain body",
    );
    let (bodies, screen) = run(
        &binary(),
        home.path(),
        &["--skill", "extra/input"],
        "hello\n/skill:report task\n/skill:plain\n/skill:private\n/skill:bad\n",
    );
    let text = instructions(&bodies[0]);
    for expected in [
        "<name>report</name>",
        "First line then second",
        "literal # text",
        "No suffix",
        "<name>long</name>",
        "Reused",
    ] {
        assert!(text.contains(expected), "missing {expected}");
    }
    assert!(!text.contains("Kept hidden") && !text.contains("[broken"));
    assert_eq!(bodies.len(), 3);
    assert!(sent(&bodies[1]).ends_with("Do work.\n</skill>\n\ntask"));
    assert!(sent(&bodies[2]).ends_with("Plain body\n</skill>"));
    assert!(
        screen.contains("Unknown command: /skill:private.")
            && screen.contains("Unknown command: /skill:bad.")
    );
}

#[test]
fn malformed_and_nonmapping_prompts_do_not_shadow_a_valid_template() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let agent = home.join(".waing/agent");
    write(
        agent.join("trust.json"),
        &json!({(home.to_str().unwrap()):true}).to_string(),
    );
    write(
        agent.join("prompts/greet.md"),
        "---\ndescription: [oops\n---\nInvalid",
    );
    write(agent.join("prompts/nonmap.md"), "---\n- thing\n---\nBad");
    write(
        home.join(".waing/prompts/greet.md"),
        "---\u{2028}description: |\u{2028}  hi\u{2028}---\u{2028}Hello $1, from ${2:-nobody}.\n",
    );
    let (bodies, screen) = run(&binary(), &home, &[], "/greet Ada\n/nonmap\n");
    assert_eq!(bodies.len(), 1);
    assert_eq!(sent(&bodies[0]), "Hello Ada, from nobody.");
    assert!(screen.contains("Unknown command: /nonmap."));
}

#[test]
fn shipped_resources_are_read_only_defaults_across_an_offline_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let bin = dir.path().join("install/bin/waing");
    let resources = dir.path().join("install/share/waing/resources");
    fs::create_dir_all(bin.parent().unwrap()).unwrap();
    fs::copy(binary(), &bin).unwrap();
    let profile = home.join(".waing/agent/skills/summary/SKILL.md");
    let user = "---\nname: summary\ndescription: Personal summary\n---\nPersonal body";
    write(&profile, user);
    for version in ["old", "new"] {
        write(resources.join("README.md"), "Reference");
        write(
            resources.join("skills/summary/SKILL.md"),
            &format!("---\nname: summary\ndescription: Default {version}\n---\nDefault"),
        );
        write(
            resources.join("skills/notes/SKILL.md"),
            &format!("---\nname: notes\ndescription: Notes {version}\n---\nNotes body {version}"),
        );
        let (bodies, _) = run(&bin, &home, &[], "/skill:summary\n/skill:notes\n");
        assert_eq!(bodies.len(), 2);
        let text = instructions(&bodies[0]);
        assert!(
            text.contains("Personal summary")
                && !text.contains("Default ")
                && text.contains(&format!("Notes {version}"))
        );
        assert!(
            text.contains(
                &resources
                    .join("README.md")
                    .canonicalize()
                    .unwrap()
                    .display()
                    .to_string()
            )
        );
        assert!(sent(&bodies[0]).contains("Personal body"));
        assert!(sent(&bodies[1]).contains(&format!("Notes body {version}")));
        assert_eq!(fs::read_to_string(&profile).unwrap(), user);
    }
}

#[test]
fn a_duplicate_role_has_one_winner_per_name_with_python_priority() {
    use waing_host::resources::{Candidate, Scope::*, roles};
    let entries = [
        Candidate::new("reviewer", Packaged, "pkg.json"),
        Candidate::new("reviewer", Global, "user.json"),
        Candidate::new("reviewer", Temporary, "extra.json"),
        Candidate::new("reviewer", Project, "a.json"),
        Candidate::new("reviewer", Project, "b.json"),
    ];
    for (trusted, path) in [(false, "extra.json"), (true, "a.json")] {
        let winners = roles(&entries, trusted, false);
        assert_eq!(winners.len(), 1);
        assert_eq!(winners[0].path, Path::new(path));
    }
}

#[test]
fn lazy_skill_read_accepts_quoted_name_comment_and_rejects_broken_metadata() {
    use waing_host::resources::{Candidate, Scope};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("SKILL.md");
    let selected = Candidate::new("report", Scope::Global, &path);
    write(&path, "---\nname: \"report\" # current\n---\nBody");
    assert!(
        selected
            .invoke("task")
            .unwrap()
            .ends_with("Body\n</skill>\n\ntask")
    );
    write(
        &path,
        "---\nname: report\ndescription: [unclosed\n---\nInvalid",
    );
    assert!(selected.invoke("task").is_err());
}

#[test]
fn installed_resources_use_validated_names_and_win_collisions() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let agent = home.join("agent");
    fs::create_dir_all(&agent).unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
    let cmd = || {
        let mut c = Command::new(binary());
        c.env_clear()
            .env("TMPDIR", std::env::temp_dir())
            .env("HOME", &home)
            .env("WAING_CODING_AGENT_DIR", &agent)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&home);
        c
    };
    let mut init = cmd()
        .arg("package-init")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(init.stdin.take().unwrap(), "{}", agent.display()).unwrap();
    let result = init.wait_with_output().unwrap();
    assert!(result.status.success());
    let id = String::from_utf8(result.stdout).unwrap();
    let demo = home.join("demo");
    write(
        demo.join("package.json"),
        r#"{"name":"demo","version":"1.0"}"#,
    );
    write(
        demo.join("skills/folder/SKILL.md"),
        "---\nname: summary\ndescription: Package summary\n---\nPackage body",
    );
    write(
        demo.join("skills/quiet/SKILL.md"),
        "---\nname: quiet\ndescription: Private\ndisable-model-invocation: true\n---\nHidden",
    );
    write(
        demo.join("prompts/broken.md"),
        "---\ndescription: [oops\n---\nInvalid",
    );
    write(
        agent.join("skills/summary/SKILL.md"),
        "---\nname: summary\ndescription: User summary\n---\nPersonal body",
    );
    assert!(
        cmd()
            .env("WAING_PACKAGE_PROFILE_ID", id.trim())
            .args(["install", "./demo", "--offline"])
            .output()
            .unwrap()
            .status
            .success()
    );
    let (bodies, shown) = profile_run(
        &binary(),
        &home,
        &[],
        "/skill:summary\n/skill:folder\n/skill:quiet\n/broken\n",
        Some(id.trim()),
    );
    assert_eq!(bodies.len(), 1);
    assert!(instructions(&bodies[0]).contains("Package summary"));
    assert!(sent(&bodies[0]).contains("Package body"));
    for name in ["skill:folder", "skill:quiet", "broken"] {
        assert!(
            shown.contains(&format!("Unknown command: /{name}.")),
            "{name}"
        );
    }
}

#[test]
fn an_untrusted_project_cannot_supply_global_skills_or_prompts_through_links() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let agent = home.join(".waing/agent");
    write(
        agent.join("trust.json"),
        &json!({(home.to_str().unwrap()):false}).to_string(),
    );
    for (sub, body) in [
        (
            "skills/dubious/SKILL.md",
            "---\ndescription: Denied text\n---\nRejected",
        ),
        ("prompts/dubious.md", "Rejected"),
    ] {
        let path = home.join(".waing").join(sub);
        write(&path, body);
        let link = agent.join(sub);
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(path, link).unwrap();
    }
    write(
        agent.join("skills/personal/SKILL.md"),
        "---\ndescription: Personal text\n---\nAccepted",
    );
    let aliases = tempfile::tempdir().unwrap();
    let alias = aliases.path().join("home");
    std::os::unix::fs::symlink(&home, &alias).unwrap();
    let (bodies, screen) = run(&binary(), &alias, &[], "hello\n/dubious\n/skill:dubious\n");
    assert!(instructions(&bodies[0]).contains("Personal text"));
    assert!(!instructions(&bodies[0]).contains("Denied text"));
    assert_eq!(bodies.len(), 1);
    assert!(
        screen.contains("Unknown command: /dubious.")
            && screen.contains("Unknown command: /skill:dubious.")
    );
}

#[test]
fn shipped_skill_is_discovered_next_to_the_binary_without_an_agent_copy() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    fs::create_dir(&home).unwrap();
    let bin = dir.path().join("waing");
    fs::copy(binary(), &bin).unwrap();
    let skill = "resources/skills/researching-with-evidence/SKILL.md";
    let shipped = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join(skill);
    let path = dir.path().join(skill);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::copy(shipped, &path).unwrap();
    let (bodies, _) = run(&bin, &home, &[], "/skill:researching-with-evidence\n");
    assert_eq!(bodies.len(), 1);
    assert!(instructions(&bodies[0]).contains("<name>researching-with-evidence</name>"));
    assert!(sent(&bodies[0]).contains("# Researching with Evidence"));
    assert!(!home.join(".waing/agent/skills").exists());
}
