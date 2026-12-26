#![cfg(unix)]

#[allow(dead_code, unused_imports)]
mod package_support;

use package_support::snapshot;
use serde_json::Value;
use std::{
    fs,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
};
use waing_host::package_api::{LocalHost, Profile, Scope, Service};

fn copy_tree(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let dest = to.join(entry.file_name());
        let kind = entry.file_type().unwrap();
        if kind.is_dir() {
            copy_tree(&entry.path(), &dest);
        } else {
            assert!(kind.is_file());
            fs::copy(entry.path(), dest).unwrap();
        }
    }
}

fn fixture(version: &str) -> (tempfile::TempDir, PathBuf, Value) {
    let source = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../waing-host/tests/fixtures/historical")
        .join(version);
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().canonicalize().unwrap().join(".waing/agent");
    copy_tree(&source.join("agent"), &agent);
    let oracle: Value =
        serde_json::from_slice(&fs::read(source.join("previous_reader.json")).unwrap()).unwrap();
    (home, agent, oracle["packages"].clone())
}

fn run(home: &Path, agent: &Path, args: &[&str], expected_id: Option<&str>) -> Output {
    let before = snapshot(home);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_waing"));
    cmd.env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_CODING_AGENT_DIR", agent)
        .current_dir(home)
        .args(args);
    if let Some(id) = expected_id {
        cmd.env("WAING_PACKAGE_PROFILE_ID", id);
    }
    let out = cmd.output().unwrap();
    assert_eq!(snapshot(home), before);
    out
}

fn compare(version: &str) {
    let (home, agent, mut expected) = fixture(version);
    let mut text = String::new();
    for row in expected.as_array_mut().unwrap() {
        let path = agent.join(row["path"].as_str().unwrap());
        row["path"] = Value::from(path.to_str().unwrap());
        text.push_str(&format!(
            "{} ({}) [{}] {}\n",
            row["source"].as_str().unwrap(),
            row["version"].as_str().unwrap(),
            row["scope"].as_str().unwrap(),
            path.display()
        ));
    }
    if text.is_empty() {
        text.push_str("No installed packages\n");
    }
    let json = run(home.path(), &agent, &["list", "--offline", "--json"], None);
    assert!(json.status.success(), "{json:?}");
    assert!(json.stderr.is_empty());
    assert_eq!(
        serde_json::from_slice::<Value>(&json.stdout).unwrap(),
        expected
    );
    let plain = run(home.path(), &agent, &["list", "--offline"], None);
    assert!(plain.status.success(), "{plain:?}");
    assert!(plain.stderr.is_empty());
    assert_eq!(plain.stdout, text.as_bytes());
}

#[test]
fn released_332_inventory_is_read_only() {
    compare("3.3.2");
}

#[test]
fn released_0371_inventory_is_read_only() {
    compare("0.37.1");
}

fn refused(out: Output) {
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    assert!(out.stdout.is_empty());
    assert_eq!(out.stderr, b"Package storage unavailable.\n");
}

#[test]
fn native_identity_never_falls_back_to_released_records() {
    let (home, agent, _) = fixture("3.3.2");
    let args = ["list", "--offline"];
    refused(run(
        home.path(),
        &agent,
        &args,
        Some(package_support::PROFILE),
    ));
    for name in [
        ".package-activation",
        ".package-prepare",
        ".package-transition",
        ".package-revision",
        "packages/.package-owner",
        "packages/.package-catalog.sqlite3",
    ] {
        let marker = agent.join(name);
        fs::write(&marker, "damaged").unwrap();
        refused(run(home.path(), &agent, &args, None));
        fs::remove_file(marker).unwrap();
    }
}

#[test]
fn linked_package_paths_are_not_followed() {
    for rel in [
        "packages",
        "packages/fixture-package-ef59892ee6",
        "packages/fixture-package-ef59892ee6/.waing-package.json",
    ] {
        let (home, agent, _) = fixture("3.3.2");
        let path = agent.join(rel);
        let moved = home.path().join("outside");
        fs::rename(&path, &moved).unwrap();
        symlink(&moved, path).unwrap();
        refused(run(home.path(), &agent, &["list", "--offline"], None));
    }
}

#[test]
fn released_inventory_does_not_authorize_loading_writes_or_replacement() {
    let (home, agent, _) = fixture("3.3.2");
    let before = snapshot(home.path());
    let open = |offline| {
        Service::open(
            Profile {
                agent: agent.clone(),
                cwd: home.path().into(),
                expected_profile: None,
                trusted: false,
                offline,
            },
            Arc::new(LocalHost::new()),
        )
    };
    assert!(open(false).is_err());
    let service = open(true).unwrap();
    assert!(service.inventory(Scope::Project).is_err());
    assert!(service.config(Scope::Global).is_err());
    assert!(service.select_pretrust().is_err());
    assert!(service.reserve(Scope::Global).is_err());
    assert_eq!(snapshot(home.path()), before);
    let store = agent.join("packages");
    let old = home.path().join("old");
    fs::rename(&store, &old).unwrap();
    copy_tree(&old, &store);
    assert!(service.inventory(Scope::Global).is_err());
}
