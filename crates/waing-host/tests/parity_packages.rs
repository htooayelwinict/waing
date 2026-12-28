#![cfg(unix)]
//! Package lifecycle parity, observed only through the public service.
use Scope::{Global, Project};
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::PathBuf,
    sync::Arc,
};
use waing_host::package_api::{LocalHost, PackageError, Profile, Scope, Service};

struct Lab {
    _temp: tempfile::TempDir,
    home: PathBuf,
    pin: String,
}
impl Lab {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        for dir in ["project", "elsewhere"] {
            fs::create_dir(home.join(dir)).unwrap();
        }
        let pin = Service::initialize(&home.join("native"), Arc::new(LocalHost)).unwrap();
        Self {
            _temp: temp,
            home,
            pin,
        }
    }
    fn open_in(&self, cwd: &str) -> Service {
        Service::open(
            Profile {
                agent: self.home.join("native"),
                cwd: self.home.join(cwd),
                expected_profile: Some(self.pin.clone()),
                trusted: true,
                offline: true,
            },
            Arc::new(LocalHost),
        )
        .unwrap()
    }
    fn open(&self) -> Service {
        self.open_in("project")
    }
    /// Create or replace a source package's manifest.
    fn source(&self, name: &str, manifest: &str) -> PathBuf {
        let dir = self.home.join("project").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), manifest).unwrap();
        dir
    }
    fn settings(&self) -> PathBuf {
        self.home.join("native/settings.json")
    }
    /// Private directories below the package store, excluding its locator.
    fn hidden(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.home.join("native/packages"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.starts_with('.') && n != ".package-owner")
            .collect();
        names.sort();
        names
    }
}
fn run(s: &Service, scope: Scope, verb: &str, source: &str) -> serde_json::Value {
    s.execute(scope, &s.reserve(scope).unwrap(), verb, Some(source))
        .unwrap()
}
fn versions(s: &Service, scope: Scope) -> Vec<Option<String>> {
    let rows = s.inventory(scope).unwrap();
    rows.into_iter().map(|r| r.version).collect()
}

#[test]
fn update_uses_the_recorded_location() {
    let lab = Lab::new();
    lab.source("demo", r#"{"version":"1"}"#);
    run(&lab.open(), Global, "install", "./demo");
    lab.source("demo", r#"{"version":"2"}"#);
    // A same-named directory below another cwd is a different package.
    let decoy = lab.home.join("elsewhere/demo");
    fs::create_dir(&decoy).unwrap();
    fs::write(decoy.join("package.json"), r#"{"version":"decoy"}"#).unwrap();
    let other = lab.open_in("elsewhere");
    run(&other, Global, "update", "./demo");
    assert_eq!(versions(&other, Global), [Some("2".into())]);
}

#[test]
fn refused_source_does_not_claim_the_scope() {
    let lab = Lab::new();
    lab.source("demo", "{}");
    let s = lab.open();
    for source in [
        "sample==1.2",
        "git+https://invalid.invalid/a.git",
        "-x",
        "./typo",
    ] {
        let id = s.reserve(Global).unwrap();
        assert!(s.execute(Global, &id, "install", Some(source)).is_err());
        assert_eq!(
            s.lookup(Global, &id).unwrap()["state"],
            "reserved",
            "{source}"
        );
    }
    run(&s, Global, "install", "./demo");
    assert_eq!(s.inventory(Global).unwrap().len(), 1);
}

#[test]
fn unsafe_resource_manifests_are_refused() {
    let lab = Lab::new();
    let s = lab.open();
    fs::write(lab.home.join("project/outside.md"), "x").unwrap();
    let mut accepted = vec![];
    for (name, manifest) in [
        ("list", r#"{"waing":[]}"#),
        ("type", r#"{"waing":{"skills":[1]}}"#),
        ("escape", r#"{"waing":{"prompts":["../outside.md"]}}"#),
        ("missing", r#"{"waing":{"themes":"none.json"}}"#),
        ("suffix", r#"{"waing":{"extensions":["index.js"]}}"#),
    ] {
        let dir = lab.source(name, manifest);
        fs::write(dir.join("index.js"), "").unwrap();
        let id = s.reserve(Global).unwrap();
        if s.execute(Global, &id, "install", Some(&format!("./{name}")))
            .is_ok()
        {
            accepted.push(name);
        } else {
            s.abandon(Global, &id).unwrap();
        }
    }
    assert!(accepted.is_empty(), "{accepted:?}");
    assert!(s.inventory(Global).unwrap().is_empty());
    let dir = lab.source(
        "good",
        r#"{"waing":{"prompts":["a.md","!gone.md"],"skills":null}}"#,
    );
    fs::write(dir.join("a.md"), "a").unwrap();
    run(&s, Global, "install", "./good");
}

#[test]
fn copies_directory_modes_and_contained_links() {
    let lab = Lab::new();
    let dir = lab.source("demo", "{}");
    fs::create_dir(dir.join("tools")).unwrap();
    fs::write(dir.join("tools/run"), "run").unwrap();
    symlink("tools", dir.join("alias")).unwrap();
    symlink("tools/run", dir.join("shortcut")).unwrap();
    fs::set_permissions(dir.join("tools"), fs::Permissions::from_mode(0o500)).unwrap();
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let row = &s.inventory(Global).unwrap()[0];
    let mode = |p: &str| row.path.join(p).metadata().unwrap().permissions().mode() & 0o777;
    assert_eq!(mode("tools"), 0o500);
    for file in ["tools/run", "alias/run", "shortcut"] {
        assert_eq!(fs::read_to_string(row.path.join(file)).unwrap(), "run");
        assert!(
            row.path
                .join(file)
                .canonicalize()
                .unwrap()
                .starts_with(row.payload())
        );
    }
    fs::set_permissions(dir.join("tools"), fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn escaping_or_broken_links_are_refused() {
    let lab = Lab::new();
    fs::write(lab.home.join("secret"), "secret").unwrap();
    let s = lab.open();
    for (name, target) in [
        ("escape", "../../secret"),
        ("broken", "none"),
        ("cycle", "."),
    ] {
        let dir = lab.source(name, "{}");
        symlink(target, dir.join("link")).unwrap();
        let id = s.reserve(Global).unwrap();
        assert!(
            s.execute(Global, &id, "install", Some(&format!("./{name}")))
                .is_err()
        );
        s.abandon(Global, &id).unwrap();
    }
    assert!(s.inventory(Global).unwrap().is_empty());
    assert!(lab.hidden().is_empty(), "{:?}", lab.hidden());
}

#[test]
fn config_add_compares_literal_entries() {
    let lab = Lab::new();
    let s = lab.open();
    fs::write(
        lab.settings(),
        r#"{"packages":[{"source":"./demo","enabled":false}]}"#,
    )
    .unwrap();
    run(&s, Global, "add", "./demo");
    run(&s, Global, "add", "./demo");
    assert_eq!(s.config(Global).unwrap(), ["./demo", "./demo"]);
    run(&s, Global, "drop", "./demo");
    assert!(s.config(Global).unwrap().is_empty());
}

#[test]
fn deliberate_settings_edit_becomes_a_revision() {
    let lab = Lab::new();
    let s = lab.open();
    run(&s, Global, "add", "./first");
    fs::write(lab.settings(), r#"{"theme":"dark","packages":["./mine"]}"#).unwrap();
    // Inspection alone never adopts an edit.
    assert!(s.config(Global).is_err());
    run(&s, Global, "add", "./next");
    assert_eq!(s.config(Global).unwrap(), ["./mine", "./next"]);
    let doc: serde_json::Value =
        serde_json::from_slice(&fs::read(lab.settings()).unwrap()).unwrap();
    assert_eq!(doc["theme"], "dark");
    for broken in ["{", "[]", r#"{"packages":{}}"#] {
        fs::write(lab.settings(), broken).unwrap();
        assert!(s.reserve(Global).is_err(), "{broken}");
        assert_eq!(fs::read_to_string(lab.settings()).unwrap(), broken);
    }
}

#[test]
fn failed_update_rolls_back_to_the_committed_version() {
    let lab = Lab::new();
    let dir = lab.source("demo", r#"{"version":"1"}"#);
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let before = (fs::read(lab.settings()).unwrap(), lab.hidden());
    let serving = s.inventory(Global).unwrap()[0].path.canonicalize().unwrap();
    lab.source("demo", r#"{"version":"2","waing":{"skills":["gone"]}}"#);
    let id = s.reserve(Global).unwrap();
    assert!(s.execute(Global, &id, "update", Some("./demo")).is_err());
    let again = lab.open();
    assert_eq!(versions(&again, Global), [Some("1".into())]);
    assert_eq!(
        again.inventory(Global).unwrap()[0]
            .path
            .canonicalize()
            .unwrap(),
        serving
    );
    assert_eq!((fs::read(lab.settings()).unwrap(), lab.hidden()), before);
    again.abandon(Global, &id).unwrap();
    fs::write(dir.join("package.json"), r#"{"version":"3"}"#).unwrap();
    run(&again, Global, "update", "./demo");
    assert_eq!(versions(&again, Global), [Some("3".into())]);
}

#[test]
fn retirement_follows_the_last_reader() {
    let lab = Lab::new();
    lab.source("demo", r#"{"version":"1"}"#);
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let reader = s.inventory(Global).unwrap();
    let old = reader[0].payload().to_owned();
    lab.source("demo", r#"{"version":"2"}"#);
    run(&s, Global, "update", "./demo");
    s.reserve(Global).unwrap();
    assert!(old.exists(), "a live reader keeps its bytes");
    drop(reader);
    // Any later write access collects. No further publication is required.
    s.reserve(Global).unwrap();
    assert!(!old.exists());
    assert_eq!(lab.hidden().len(), 1);
}

#[test]
fn read_only_payloads_are_reclaimed() {
    let lab = Lab::new();
    let dir = lab.source("demo", "{}");
    fs::create_dir_all(dir.join("a/b")).unwrap();
    fs::write(dir.join("a/b/file"), "x").unwrap();
    for (path, mode) in [("a/b", 0o500), ("a", 0o500)] {
        fs::set_permissions(dir.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    run(&s, Global, "remove", "./demo");
    let left = lab.hidden();
    for path in ["a", "a/b"] {
        fs::set_permissions(dir.join(path), fs::Permissions::from_mode(0o700)).unwrap();
    }
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn disposable_profile_reopens_with_both_scopes() {
    let lab = Lab::new();
    lab.source("demo", r#"{"version":"1"}"#);
    let s = lab.open();
    s.enroll_project(&lab.home.join("project")).unwrap();
    for scope in [Global, Project] {
        run(&s, scope, "install", "./demo");
    }
    drop(s);
    for _ in 0..2 {
        let again = lab.open();
        for scope in [Global, Project] {
            assert_eq!(versions(&again, scope), [Some("1".into())]);
            assert_eq!(again.config(scope).unwrap(), ["./demo"]);
        }
    }
    let stranger = Service::open(
        Profile {
            agent: lab.home.join("native"),
            cwd: lab.home.join("project"),
            expected_profile: Some("33333333-3333-4333-8333-333333333333".into()),
            trusted: true,
            offline: true,
        },
        Arc::new(LocalHost),
    );
    assert!(matches!(stranger.err(), Some(PackageError::Unavailable)));
}

#[test]
fn project_write_settles_a_global_edit_first() {
    let lab = Lab::new();
    let s = lab.open();
    s.enroll_project(&lab.home.join("project")).unwrap();
    fs::write(lab.settings(), r#"{"theme":"dark"}"#).unwrap();
    run(&s, Project, "add", "./demo");
    assert_eq!(s.config(Project).unwrap(), ["./demo"]);
    assert!(s.config(Global).unwrap().is_empty());
}

#[test]
fn temporary_references_live_with_their_service() {
    let lab = Lab::new();
    let dir = lab.source("demo", r#"{"version":"1"}"#);
    let s = lab.open();
    let before = fs::read_dir(lab.home.join("native")).unwrap().count();
    assert!(s.inventory(Scope::Temporary).unwrap().is_empty());
    let row = s.attach("./demo").unwrap();
    assert_eq!(
        (row.path.as_path(), row.version.as_deref()),
        (dir.as_path(), Some("1"))
    );
    s.attach("./demo").unwrap();
    assert_eq!(s.inventory(Scope::Temporary).unwrap().len(), 1);
    assert!(s.config(Global).unwrap().is_empty());
    assert!(s.attach("sample==1").is_err());
    assert!(lab.open().inventory(Scope::Temporary).unwrap().is_empty());
    assert!(s.detach("demo").unwrap());
    assert!(!s.detach("demo").unwrap());
    assert!(dir.join("package.json").exists());
    assert_eq!(
        fs::read_dir(lab.home.join("native")).unwrap().count(),
        before
    );
}

/// Create a package whose prompts and extension identify their version.
fn bundle(lab: &Lab, name: &str, text: &str) {
    let dir = lab.source(name, &format!(r#"{{"version":"{text}"}}"#));
    for (file, body) in [("prompts/p.md", text), ("extensions/index.py", text)] {
        let path = dir.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, body).unwrap();
    }
}
macro_rules! sources {
    ($selection:expr, $kind:expr) => {
        $selection
            .resources
            .iter()
            .filter(|r| r.kind == $kind)
            .map(|r| r.source.clone().unwrap_or_default())
            .collect::<Vec<_>>()
    };
}

#[test]
fn selection_follows_configured_order_and_flags() {
    let lab = Lab::new();
    for name in ["a", "b", "off", "loose", "asked"] {
        bundle(&lab, name, name);
    }
    let s = lab.open();
    for name in ["./loose", "./a"] {
        run(&s, Global, "install", name);
    }
    // First insertion sets the order. The last entry sets the flag.
    fs::write(
        lab.settings(),
        r#"{"packages":["./b",{"source":"./off","enabled":false},"./a","-bad","gone",
            {"source":"./b","enabled":false},"./off",{"source":"./off","enabled":false},
            {"source":"./b"},{"note":1}]}"#,
    )
    .unwrap();
    s.reserve(Global).unwrap();
    let seen = s.select(&["./asked", "./a"]).unwrap();
    assert_eq!(
        sources!(seen, "prompts"),
        ["./b", "./a", "./asked", "./loose"]
    );
    assert_eq!(
        sources!(seen, "extensions"),
        ["./b", "./a", "./asked", "./loose"]
    );
    let notes: Vec<_> = seen
        .diagnostics
        .iter()
        .map(|(kind, source, _)| (kind.as_str(), source.as_str()))
        .collect();
    assert_eq!(notes, [("error", "-bad"), ("warning", "gone")]);
    // An explicit request selects a source whose configured entry is disabled.
    assert_eq!(
        sources!(s.select(&["./off"]).unwrap(), "prompts"),
        ["./b", "./a", "./off", "./loose"]
    );
}

#[test]
fn selection_respects_trust_and_pretrust() {
    let lab = Lab::new();
    for name in ["shared", "local"] {
        bundle(&lab, name, name);
    }
    let s = lab.open();
    s.enroll_project(&lab.home.join("project")).unwrap();
    run(&s, Global, "install", "./shared");
    run(&s, Project, "install", "./local");
    for base in ["native", "project/.waing"] {
        fs::create_dir(lab.home.join(base).join("prompts")).unwrap();
        fs::write(lab.home.join(base).join("prompts/top.md"), base).unwrap();
    }
    let full = s.select(&[]).unwrap();
    assert_eq!(sources!(full, "prompts"), ["./shared", "./local", "", ""]);
    let early = s.select_pretrust().unwrap();
    assert_eq!(sources!(early, "extensions"), ["./shared"]);
    assert_eq!(early.resources.len(), 1);
    let untrusted = Service::open(
        Profile {
            agent: lab.home.join("native"),
            cwd: lab.home.join("project"),
            expected_profile: Some(lab.pin.clone()),
            trusted: false,
            offline: true,
        },
        Arc::new(LocalHost),
    )
    .unwrap();
    assert_eq!(
        sources!(untrusted.select(&[]).unwrap(), "prompts"),
        ["./shared", ""]
    );
}

#[test]
fn extension_discovery_honors_manifest_and_ignore_files() {
    let lab = Lab::new();
    let dir = lab.source("walk", "{}");
    for file in [
        "b.py",
        "a/x.py",
        "build/no.py",
        "skip/no.py",
        "keep.txt",
        "gen_1.py",
    ] {
        let path = dir.join("extensions").join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "").unwrap();
    }
    fs::write(
        dir.join("extensions/.gitignore"),
        "# note\nskip/\ngen_*\n!b.py\n",
    )
    .unwrap();
    let listed = lab.source(
        "listed",
        r#"{"waing":{"extensions":["only.py","!other.py"]}}"#,
    );
    for file in ["only.py", "other.py"] {
        fs::write(listed.join(file), "").unwrap();
    }
    let s = lab.open();
    let found = s.select(&["./walk", "./listed"]).unwrap();
    let names: Vec<_> = found
        .resources
        .iter()
        .map(|r| {
            r.path()
                .strip_prefix(lab.home.join("project"))
                .unwrap()
                .to_str()
                .unwrap()
        })
        .collect();
    assert_eq!(
        names,
        [
            "walk/extensions/a/x.py",
            "walk/extensions/b.py",
            "listed/only.py"
        ]
    );
}

#[test]
fn selected_resources_lease_only_what_they_use() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    lab.source("empty", "{}");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    run(&s, Global, "install", "./empty");
    let first = s.select(&[]).unwrap();
    for version in ["2", "3"] {
        bundle(&lab, "demo", version);
        run(&s, Global, "update", "./demo");
        run(&s, Global, "update", "./empty");
    }
    // Current demo and empty, plus the one version still selected.
    assert_eq!(lab.hidden().len(), 3);
    assert_eq!(first.resources.len(), 2);
    for resource in &first.resources {
        assert_eq!(resource.read().unwrap(), b"1");
    }
    drop(first);
    s.reserve(Global).unwrap();
    assert_eq!(lab.hidden().len(), 2);
}

#[test]
fn exported_paths_outlive_their_selection() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let escaped = s.select(&[]).unwrap().resources[0].export_path();
    run(&s, Global, "remove", "./demo");
    s.reserve(Global).unwrap();
    assert_eq!(fs::read_to_string(escaped).unwrap(), "1");
}

#[test]
fn aliases_into_the_store_select_only_served_versions() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let row = s.inventory(Global).unwrap().remove(0);
    fs::create_dir(lab.home.join("native/prompts")).unwrap();
    symlink(
        row.payload().join("prompts/p.md"),
        lab.home.join("native/prompts/alias.md"),
    )
    .unwrap();
    let served = s.select(&[]).unwrap();
    assert_eq!(sources!(served, "prompts"), ["./demo", ""]);
    bundle(&lab, "demo", "2");
    run(&s, Global, "update", "./demo");
    // The old bytes survive for `row`, but nobody may select them anew.
    let after = s.select(&[]).unwrap();
    assert_eq!(sources!(after, "prompts"), ["./demo"]);
    assert_eq!(after.diagnostics.len(), 1);
    assert_eq!(served.resources.last().unwrap().read().unwrap(), b"1");
}

#[test]
fn reload_swaps_resources_and_callbacks_together() {
    use waing_host::extensions::{Host, Package, Registration};
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    // The bridge names a command after the bytes it was given.
    let bridge = |path: &str, r: &mut Registration| {
        let body = fs::read_to_string(path).map_err(|e| e.to_string())?;
        if body == "bad" {
            return Err("bad candidate".into());
        }
        r.command(&body, |_, _| Ok(serde_json::json!([])));
        Ok(())
    };
    let names = |h: &Host| -> Vec<String> { h.commands().iter().map(|c| c.0.to_owned()).collect() };
    let mut host = Host::load(serde_json::json!("model"), &[], None);
    host.reload_selected(s.select(&[]).unwrap(), &[], Some(&bridge))
        .unwrap();
    assert_eq!(names(&host), ["1"]);
    let session = host.lease();

    bundle(&lab, "demo", "bad");
    run(&s, Global, "update", "./demo");
    let refused = host.reload_selected(s.select(&[]).unwrap(), &[], Some(&bridge));
    assert_eq!(refused.unwrap_err()[0].2, "bad candidate");
    assert_eq!(names(&host), ["1"]);
    let prompt = |h: &Host| {
        let held = h.selection().unwrap();
        let found = held.resources.iter().find(|r| r.kind == "prompts").unwrap();
        String::from_utf8(found.read().unwrap()).unwrap()
    };
    assert_eq!(prompt(&host), "1");

    bundle(&lab, "demo", "3");
    run(&s, Global, "update", "./demo");
    host.reload_selected(
        s.select(&[]).unwrap(),
        &[Package::native("n", |_| Ok(()))],
        Some(&bridge),
    )
    .unwrap();
    assert_eq!(
        (names(&host), prompt(&host)),
        (vec!["3".to_owned()], "3".into())
    );
    assert_eq!(
        (names(&session), prompt(&session)),
        (vec!["1".to_owned()], "1".into())
    );
    assert_eq!(host.context().model().unwrap(), "model");
}

#[test]
fn absent_interpreter_does_not_block_a_reload() {
    use waing_host::extensions::{Host, Package, Registration};
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let native = |name: &'static str| {
        Package::native(name, move |r: &mut Registration| {
            r.command(name, |_, _| Ok(serde_json::json!([])));
            Ok(())
        })
    };
    let mut host = Host::load(serde_json::Value::Null, &[native("old")], None);
    host.reload_selected(s.select(&[]).unwrap(), &[native("new")], None)
        .unwrap();
    assert_eq!(host.commands()[0].0, "new");
    assert_eq!(host.diagnostics().len(), 1);
    // Losing an extension that works now is a failed reload.
    let bridge = |_: &str, r: &mut Registration| {
        r.command("python", |_, _| Ok(serde_json::json!([])));
        Ok(())
    };
    host.reload_selected(s.select(&[]).unwrap(), &[], Some(&bridge))
        .unwrap();
    // A new version has a new path but is still the same working extension.
    bundle(&lab, "demo", "2");
    run(&s, Global, "update", "./demo");
    assert!(
        host.reload_selected(s.select(&[]).unwrap(), &[], None)
            .is_err()
    );
    assert_eq!(host.commands()[0].0, "python");
}

#[test]
fn vanished_temporary_reference_is_reported_not_fatal() {
    let lab = Lab::new();
    bundle(&lab, "gone", "1");
    bundle(&lab, "kept", "1");
    let s = lab.open();
    s.attach("./gone").unwrap();
    s.attach("./kept").unwrap();
    fs::rename(lab.home.join("project/gone"), lab.home.join("moved")).unwrap();
    let seen = s.select(&[]).unwrap();
    assert_eq!(sources!(seen, "prompts"), ["./kept"]);
    assert_eq!(seen.diagnostics[0].1, "./gone");
    assert_eq!(s.inventory(Scope::Temporary).unwrap().len(), 1);
    assert!(s.detach("./gone").unwrap());
}

fn untrusted(lab: &Lab, cwd: &str) -> Service {
    Service::open(
        Profile {
            agent: lab.home.join("native"),
            cwd: lab.home.join(cwd),
            expected_profile: Some(lab.pin.clone()),
            trusted: false,
            offline: true,
        },
        Arc::new(LocalHost),
    )
    .unwrap()
}

#[test]
fn foreign_files_under_a_retired_name_survive() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let reader = s.inventory(Global).unwrap();
    bundle(&lab, "demo", "2");
    run(&s, Global, "update", "./demo");
    let old = reader[0].payload().parent().unwrap().to_owned();
    let name = old.file_name().unwrap().to_str().unwrap();
    let moved = old.with_file_name(name.replace("generation", "retired"));
    fs::rename(&old, &moved).unwrap();
    fs::write(moved.join("mine"), "keep").unwrap();
    drop(reader);
    s.reserve(Global).unwrap();
    assert_eq!(fs::read_to_string(moved.join("mine")).unwrap(), "keep");
}

#[test]
fn untrusted_directories_supply_no_configured_packages() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let shared = lab.home.join("shared");
    fs::rename(lab.source("away", "{}"), &shared).unwrap();
    fs::create_dir(shared.join("extensions")).unwrap();
    fs::write(shared.join("extensions/index.py"), "").unwrap();
    let absolute = shared.to_str().unwrap();
    let s = lab.open();
    run(&s, Global, "add", "./demo");
    run(&s, Global, "add", absolute);
    s.attach("./demo").unwrap();
    assert_eq!(
        sources!(s.select_pretrust().unwrap(), "extensions"),
        [absolute]
    );
    let closed = untrusted(&lab, "project");
    assert_eq!(
        sources!(closed.select(&[]).unwrap(), "extensions"),
        [absolute]
    );
    // Naming it for this run is an explicit choice.
    assert_eq!(
        sources!(closed.select(&["./demo"]).unwrap(), "prompts"),
        ["./demo"]
    );
}

#[test]
fn links_into_another_enrolled_store_are_refused() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    s.enroll_project(&lab.home.join("project")).unwrap();
    run(&s, Project, "install", "./demo");
    let file = s.inventory(Project).unwrap()[0]
        .payload()
        .join("prompts/p.md");
    fs::create_dir(lab.home.join("native/prompts")).unwrap();
    symlink(file, lab.home.join("native/prompts/alias.md")).unwrap();
    let seen = lab.open_in("elsewhere").select(&[]).unwrap();
    assert!(seen.resources.is_empty());
    assert_eq!(seen.diagnostics.len(), 1);
}

#[test]
fn installed_versions_cannot_be_attached() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let row = s.inventory(Global).unwrap().remove(0);
    for path in [&row.path, row.payload()] as [&std::path::Path; 2] {
        assert!(s.attach(path.to_str().unwrap()).is_err(), "{path:?}");
    }
}

#[test]
fn git_syntax_never_names_a_directory() {
    let lab = Lab::new();
    lab.source("git+repo.git", "{}");
    let s = lab.open();
    let id = s.reserve(Global).unwrap();
    assert!(matches!(
        s.execute(Global, &id, "install", Some("git+repo.git")),
        Err(PackageError::Offline)
    ));
}

#[test]
fn reload_refuses_to_lose_a_broken_package() {
    use waing_host::extensions::{Host, Package, Registration};
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    s.attach("./demo").unwrap();
    let mut host = Host::load(serde_json::Value::Null, &[], None);
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    lab.source("demo", "{");
    assert!(
        host.reload_selected(s.select(&[]).unwrap(), &[], None)
            .is_err()
    );
    assert_eq!(host.selection().unwrap().resources.len(), 2);
    // Dropping it on purpose is an ordinary reload.
    assert!(s.detach("demo").unwrap());
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    // Only a missing bridge is optional, not any error with the same words.
    let copycat = Package::native("n", |_: &mut Registration| {
        Err("Python interpreter unavailable".into())
    });
    assert!(
        host.reload_selected(s.select(&[]).unwrap(), &[copycat], None)
            .is_err()
    );
}

#[test]
fn selection_accepts_a_hand_edited_settings_file() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    s.enroll_project(&lab.home.join("project")).unwrap();
    run(&s, Global, "install", "./demo");
    let off = r#"{"packages":[{"source":"./demo","enabled":false}]}"#;
    fs::write(lab.settings(), off).unwrap();
    assert!(s.select_pretrust().unwrap().resources.is_empty());
    let local = lab.home.join("project/.waing/settings.json");
    fs::write(&local, r#"{"packages":["./demo"]}"#).unwrap();
    assert_eq!(sources!(s.select(&[]).unwrap(), "prompts"), ["./demo"]);
    // Broken JSON is refused and left for its author.
    fs::write(lab.settings(), "{").unwrap();
    assert!(s.select(&[]).is_err());
    assert_eq!(fs::read(lab.settings()).unwrap(), b"{");
}

#[test]
fn one_bad_path_does_not_hide_the_rest() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let base = lab.home.join("native");
    let shared = lab.home.join("shared");
    fs::create_dir_all(shared.join("deep")).unwrap();
    fs::write(shared.join("SKILL.md"), "linked").unwrap();
    for dir in ["prompts/closed", "skills", "extensions/pack"] {
        fs::create_dir_all(base.join(dir)).unwrap();
    }
    fs::write(base.join("prompts/good.md"), "good").unwrap();
    symlink("nowhere.md", base.join("prompts/old.md")).unwrap();
    symlink("nowhere.py", base.join("extensions/old.py")).unwrap();
    symlink("..", base.join("extensions/pack/loop")).unwrap();
    symlink(&shared, base.join("skills/linked")).unwrap();
    let closed = base.join("prompts/closed");
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let seen = s.select(&[]);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    let seen = seen.unwrap();
    let own: Vec<_> = seen
        .resources
        .iter()
        .filter(|r| r.source.is_none())
        .collect();
    let own: Vec<_> = own.iter().map(|r| (r.kind, r.read().unwrap())).collect();
    assert_eq!(
        own,
        [
            ("skills", b"linked".to_vec()),
            ("prompts", b"good".to_vec())
        ]
    );
    assert_eq!(sources!(seen, "prompts").len(), 2);
    let mut about: Vec<_> = seen
        .diagnostics
        .iter()
        .map(|d| d.1.rsplit('/').next().unwrap())
        .collect();
    about.sort();
    assert_eq!(about, ["closed", "loop", "old.md", "old.py"]);
}

#[test]
fn referenced_packages_are_validated_before_they_are_searched() {
    let lab = Lab::new();
    fs::write(lab.home.join("secret.md"), "x").unwrap();
    lab.source("demo", r#"{"waing":{"prompts":["../.."]}}"#);
    let s = lab.open();
    let seen = s.select(&["./demo"]).unwrap();
    assert!(seen.resources.is_empty());
    assert_eq!(seen.diagnostics.len(), 1, "{:?}", seen.diagnostics);
    assert_eq!(seen.diagnostics[0].1, "./demo");
    // A directory link may not lead the search out of the package either.
    let dir = lab.source("demo", "{}");
    fs::create_dir(dir.join("prompts")).unwrap();
    symlink(&lab.home, dir.join("prompts/out")).unwrap();
    let seen = s.select(&["./demo"]).unwrap();
    assert!(seen.resources.is_empty());
    assert_eq!(seen.diagnostics.len(), 1, "{:?}", seen.diagnostics);
}

#[test]
fn a_session_in_flight_keeps_the_version_it_started_with() {
    use waing_host::extensions::{Host, Package};
    let lab = Lab::new();
    let put = |text: &str| {
        let dir = lab.source("plain", "{}");
        fs::create_dir_all(dir.join("prompts")).unwrap();
        fs::write(dir.join("prompts/p.md"), text).unwrap();
    };
    put("1");
    let s = lab.open();
    run(&s, Global, "install", "./plain");
    let mut host = Host::load(serde_json::Value::Null, &[], None);
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    let session = host.lease();
    put("2");
    run(&s, Global, "update", "./plain");
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    s.reserve(Global).unwrap();
    let text = |h: &Host| h.selection().unwrap().resources[0].read().unwrap();
    assert_eq!(
        (text(&session), text(&host)),
        (b"1".to_vec(), b"2".to_vec())
    );
    assert_eq!(lab.hidden().len(), 2);
    drop(session);
    s.reserve(Global).unwrap();
    assert_eq!(lab.hidden().len(), 1);
    // A reload that names no resources may not silently drop them.
    host.reload(&[Package::native("n", |_| Ok(()))], None);
    assert!(host.selection().is_some());
    assert_eq!(host.diagnostics().len(), 1);
}

#[test]
fn a_vanished_package_in_use_refuses_the_reload() {
    use waing_host::extensions::Host;
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "add", "./demo");
    let mut host = Host::load(serde_json::Value::Null, &[], None);
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    fs::rename(lab.home.join("project/demo"), lab.home.join("moved")).unwrap();
    assert!(
        host.reload_selected(s.select(&[]).unwrap(), &[], None)
            .is_err()
    );
    assert_eq!(host.selection().unwrap().resources.len(), 2);
}

#[cfg(target_os = "macos")]
#[test]
fn locked_source_files_do_not_lock_their_copies() {
    let lab = Lab::new();
    let file = lab.source("demo", "{}").join("locked");
    fs::write(&file, "x").unwrap();
    let flag = |value: &str| {
        let mut tool = std::process::Command::new("/usr/bin/chflags");
        assert!(tool.arg(value).arg(&file).status().unwrap().success());
    };
    flag("uchg");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    run(&s, Global, "remove", "./demo");
    s.reserve(Global).unwrap();
    let left = lab.hidden();
    flag("nouchg");
    for name in &left {
        let copy = lab
            .home
            .join("native/packages")
            .join(name)
            .join("payload/locked");
        let _ = std::process::Command::new("/usr/bin/chflags")
            .arg("nouchg")
            .arg(copy)
            .status();
    }
    assert!(left.is_empty(), "{left:?}");
}

#[test]
fn a_missing_version_is_not_forgotten_before_its_deletion_was_authorized() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let reader = s.inventory(Global).unwrap();
    bundle(&lab, "demo", "2");
    run(&s, Global, "update", "./demo");
    let old = reader[0].payload().parent().unwrap().to_owned();
    let away = lab.home.join("away");
    fs::rename(&old, &away).unwrap();
    s.reserve(Global).unwrap();
    fs::rename(&away, &old).unwrap();
    drop(reader);
    s.reserve(Global).unwrap();
    assert!(!old.exists());
    assert_eq!(lab.hidden().len(), 1);
}

#[test]
fn a_project_cannot_redirect_a_global_source() {
    let lab = Lab::new();
    let code = lab.home.join("code");
    fs::create_dir_all(code.join("extensions")).unwrap();
    fs::write(code.join("extensions/index.py"), "").unwrap();
    symlink(&code, lab.home.join("project/~vendor")).unwrap();
    symlink(&code, lab.home.join("project/link")).unwrap();
    let through = lab.home.join("project/link");
    let s = lab.open();
    for source in ["~vendor", through.to_str().unwrap()] {
        run(&s, Global, "add", source);
    }
    let seen = s.select_pretrust().unwrap();
    assert_eq!(sources!(seen, "extensions"), [""; 0]);
    let closed = untrusted(&lab, "project").select(&[]).unwrap();
    assert_eq!(sources!(closed, "extensions"), [""; 0]);
    assert_eq!(sources!(s.select(&[]).unwrap(), "extensions").len(), 2);
}

#[test]
fn a_reload_refuses_to_lose_an_extension_that_cannot_be_read() {
    use waing_host::extensions::Host;
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    s.attach("./demo").unwrap();
    let own = lab.home.join("native/extensions");
    fs::create_dir(&own).unwrap();
    fs::write(own.join("tool.py"), "").unwrap();
    let mut host = Host::load(serde_json::Value::Null, &[], None);
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    for file in [
        own.join("tool.py"),
        lab.home.join("project/demo/extensions/index.py"),
    ] {
        let kept = fs::read(&file).unwrap();
        fs::remove_file(&file).unwrap();
        symlink("nowhere", &file).unwrap();
        assert!(
            host.reload_selected(s.select(&[]).unwrap(), &[], None)
                .is_err(),
            "{file:?}"
        );
        assert_eq!(host.selection().unwrap().resources.len(), 3);
        fs::remove_file(&file).unwrap();
        fs::write(&file, kept).unwrap();
    }
    // Deleting one on purpose is an ordinary reload.
    fs::remove_file(own.join("tool.py")).unwrap();
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
}

#[test]
fn cleanup_never_writes_through_a_planted_link() {
    let lab = Lab::new();
    bundle(&lab, "demo", "1");
    let s = lab.open();
    run(&s, Global, "install", "./demo");
    let reader = s.inventory(Global).unwrap();
    bundle(&lab, "demo", "2");
    run(&s, Global, "update", "./demo");
    let old = reader[0].payload().parent().unwrap().to_owned();
    let outside = lab.home.join("outside");
    fs::write(&outside, "").unwrap();
    symlink(&outside, old.join("contents")).unwrap();
    drop(reader);
    s.reserve(Global).unwrap();
    s.reserve(Global).unwrap();
    assert_eq!(fs::read(&outside).unwrap(), b"");
    assert!(old.join("payload/prompts/p.md").exists());
}

#[test]
fn an_unreadable_entry_file_is_reported_not_replaced() {
    use waing_host::extensions::Host;
    let lab = Lab::new();
    let own = lab.home.join("native/extensions");
    fs::create_dir(&own).unwrap();
    let (first, second) = (own.join("__init__.py"), own.join("index.py"));
    fs::write(&first, "first").unwrap();
    fs::write(&second, "second").unwrap();
    let s = lab.open();
    let mut host = Host::load(serde_json::Value::Null, &[], None);
    let path = |h: &Host| h.selection().unwrap().resources[0].path().to_owned();
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    assert_eq!(path(&host), first);
    fs::set_permissions(&first, fs::Permissions::from_mode(0o000)).unwrap();
    for round in ["no permission", "broken link"] {
        if round == "broken link" {
            fs::remove_file(&first).unwrap();
            symlink("nowhere", &first).unwrap();
        }
        let seen = s.select(&[]).unwrap();
        assert!(seen.resources.is_empty(), "{round}");
        assert_eq!(seen.diagnostics.len(), 1, "{round}");
        assert!(host.reload_selected(seen, &[], None).is_err(), "{round}");
        assert_eq!(path(&host), first, "{round}");
    }
    // Really deleted, so the second entry file takes over as before.
    fs::remove_file(&first).unwrap();
    host.reload_selected(s.select(&[]).unwrap(), &[], None)
        .unwrap();
    assert_eq!(path(&host), second);
}

#[test]
fn an_entry_that_is_a_pipe_does_not_hang_selection() {
    let lab = Lab::new();
    let own = lab.home.join("native/extensions");
    fs::create_dir(&own).unwrap();
    let pipe = own.join("__init__.py");
    let made = std::process::Command::new("/usr/bin/mkfifo")
        .arg(&pipe)
        .status();
    assert!(made.unwrap().success());
    let s = lab.open();
    let (done, result) = std::sync::mpsc::channel();
    std::thread::spawn(move || done.send(s.select(&[]).unwrap().diagnostics.len()));
    let seen = result.recv_timeout(std::time::Duration::from_secs(20));
    assert_eq!(seen, Ok(1), "selection waited for the pipe");
}

// WP6: one engine call loads a new session; one call reloads it.
mod session {
    use super::*;
    use std::sync::Mutex;
    use waing_host::extensions::{Host as Runtime, Registration};
    use waing_host::resources::Kind;

    /// Names a command after the bytes it was given and logs its disposal.
    fn bridge(
        log: Arc<Mutex<Vec<String>>>,
    ) -> impl Fn(&str, &mut Registration) -> Result<(), String> {
        move |path: &str, r: &mut Registration| {
            let body = fs::read_to_string(path).map_err(|e| e.to_string())?;
            if body == "bad" {
                return Err("bad candidate".into());
            }
            r.command(&body, |_, _| Ok(serde_json::json!([])));
            let log = log.clone();
            r.cleanup(move || log.lock().unwrap().push(format!("disposed {body}")));
            Ok(())
        }
    }
    fn names(h: &Runtime) -> Vec<String> {
        h.commands().iter().map(|c| c.0.to_owned()).collect()
    }
    fn found(h: &Runtime, kind: Kind) -> Vec<String> {
        h.candidates(kind).into_iter().map(|c| c.name).collect()
    }
    fn prompts(h: &Runtime) -> Vec<String> {
        let held = h.selection().unwrap();
        let mut texts: Vec<String> = held
            .resources
            .iter()
            .filter(|r| r.kind == "prompts")
            .map(|r| String::from_utf8(r.read().unwrap()).unwrap())
            .collect();
        texts.sort();
        texts
    }
    fn full(lab: &Lab, name: &str, text: &str) {
        bundle(lab, name, text);
        let dir = lab.home.join("project").join(name);
        for (file, body) in [
            ("skills/helper/SKILL.md", "---\nname: helper\n---\nHelp."),
            ("themes/dusk.json", "{}"),
            ("roles/critic.json", "{}"),
        ] {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
    }

    #[test]
    fn a_new_session_sees_installed_resources_and_extensions_through_one_call() {
        let lab = Lab::new();
        full(&lab, "demo", "one");
        let s = lab.open();
        run(&s, Global, "install", "./demo");
        let log = Arc::new(Mutex::new(vec![]));
        let host = s
            .load_session(serde_json::json!("model"), &[], &[], Some(&bridge(log)))
            .unwrap();
        assert_eq!(names(&host), ["one"]);
        assert_eq!(found(&host, Kind::Skills), ["helper"]);
        assert_eq!(found(&host, Kind::Prompts), ["p"]);
        assert_eq!(found(&host, Kind::Themes), ["dusk"]);
        assert_eq!(found(&host, Kind::Roles), ["critic"]);
        let skill = &host.candidates(Kind::Skills)[0];
        assert!(skill.invoke("").unwrap().contains("Help."));
        assert_eq!(host.context().model().unwrap(), "model");
    }

    #[test]
    fn a_broken_extension_does_not_block_the_first_load() {
        let lab = Lab::new();
        bundle(&lab, "good", "good");
        bundle(&lab, "broken", "bad");
        let s = lab.open();
        run(&s, Global, "install", "./good");
        run(&s, Global, "install", "./broken");
        let log = Arc::new(Mutex::new(vec![]));
        let host = s
            .load_session(serde_json::Value::Null, &[], &[], Some(&bridge(log)))
            .unwrap();
        assert_eq!(names(&host), ["good"]);
        assert_eq!(prompts(&host), ["bad", "good"]);
        let problems = host.diagnostics();
        assert_eq!(problems.len(), 1, "{problems:?}");
        assert_eq!(problems[0].2, "bad candidate");
    }

    #[test]
    fn an_unreadable_preferred_extension_file_never_falls_back() {
        let lab = Lab::new();
        bundle(&lab, "demo", "index");
        let entry = lab.home.join("project/demo/extensions/__init__.py");
        // Present but not a readable file: a link to a directory.
        fs::create_dir_all(lab.home.join("project/demo/extensions/lib")).unwrap();
        symlink("lib", &entry).unwrap();
        let s = lab.open();
        run(&s, Global, "install", "./demo");
        let log = Arc::new(Mutex::new(vec![]));
        let host = s
            .load_session(serde_json::Value::Null, &[], &[], Some(&bridge(log)))
            .unwrap();
        assert!(names(&host).is_empty(), "{:?}", names(&host));
        let held = host.selection().unwrap();
        assert!(
            held.diagnostics
                .iter()
                .any(|(_, about, _)| about.ends_with("__init__.py")),
            "{:?}",
            held.diagnostics
        );
    }

    #[test]
    fn a_reload_that_fails_midway_keeps_the_old_set() {
        let lab = Lab::new();
        bundle(&lab, "a", "a1");
        bundle(&lab, "b", "b1");
        let s = lab.open();
        run(&s, Global, "install", "./a");
        run(&s, Global, "install", "./b");
        let log = Arc::new(Mutex::new(vec![]));
        let load = bridge(log.clone());
        let mut host = s
            .load_session(serde_json::json!("m"), &[], &[], Some(&load))
            .unwrap();
        // The first extension loads, the second fails.
        bundle(&lab, "a", "a2");
        bundle(&lab, "b", "bad");
        run(&s, Global, "update", "./a");
        run(&s, Global, "update", "./b");
        let refused = s.reload_session(&mut host, &[], &[], Some(&load));
        assert_eq!(refused.unwrap_err()[0].2, "bad candidate");
        assert_eq!(names(&host), ["a1", "b1"]);
        assert_eq!(prompts(&host), ["a1", "b1"]);
        assert_eq!(*log.lock().unwrap(), ["disposed a2"]);
        assert!(host.execute("/a1").unwrap().is_some());
        assert_eq!(host.context().model().unwrap(), "m");
        // A selection that cannot be read is also refused without loss.
        fs::write(s.inventory(Global).unwrap()[0].path.join("extra"), "x").unwrap();
        assert!(s.reload_session(&mut host, &[], &[], Some(&load)).is_err());
        assert_eq!(names(&host), ["a1", "b1"]);
        assert_eq!(prompts(&host), ["a1", "b1"]);
        assert_eq!(*log.lock().unwrap(), ["disposed a2"]);
    }

    #[test]
    fn an_extension_broken_at_start_does_not_block_later_reloads() {
        let lab = Lab::new();
        bundle(&lab, "good", "good");
        bundle(&lab, "broken", "bad");
        let s = lab.open();
        run(&s, Global, "install", "./good");
        run(&s, Global, "install", "./broken");
        let log = Arc::new(Mutex::new(vec![]));
        let load = bridge(log);
        let mut host = s
            .load_session(serde_json::Value::Null, &[], &[], Some(&load))
            .unwrap();
        bundle(&lab, "good", "better");
        run(&s, Global, "update", "./good");
        s.reload_session(&mut host, &[], &[], Some(&load)).unwrap();
        assert_eq!(names(&host), ["better"]);
        // A new failure is still refused.
        bundle(&lab, "good", "bad");
        run(&s, Global, "update", "./good");
        assert!(s.reload_session(&mut host, &[], &[], Some(&load)).is_err());
        assert_eq!(names(&host), ["better"]);
    }
}

// WP6: a local folder described by pyproject.toml.
mod pyproject {
    use super::*;

    fn write(lab: &Lab, name: &str, toml: &str, prompt: &str) -> PathBuf {
        let dir = lab.home.join("project").join(name);
        for sub in ["prompts", "other"] {
            fs::create_dir_all(dir.join(sub)).unwrap();
            fs::write(dir.join(sub).join(format!("{sub}.md")), prompt).unwrap();
        }
        fs::write(dir.join("pyproject.toml"), toml).unwrap();
        dir
    }
    fn valid(version: &str) -> String {
        format!(
            "[project]\nname = \"py-demo\"\nversion = \"{version}\"\n\n\
             [tool.waing]\nprompts = [\"prompts\"]\n\n[tool.other]\nprompts = \"other\"\n"
        )
    }
    fn state(lab: &Lab) -> (Vec<u8>, Vec<String>, Vec<String>) {
        let mut served: Vec<String> = fs::read_dir(lab.home.join("native/packages"))
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        served.sort();
        let prompts = lab
            .open()
            .select(&[])
            .unwrap()
            .resources
            .iter()
            .map(|r| String::from_utf8(r.read().unwrap()).unwrap())
            .collect();
        (fs::read(lab.settings()).unwrap(), served, prompts)
    }

    #[test]
    fn a_pyproject_package_installs_lists_updates_and_removes() {
        let lab = Lab::new();
        write(&lab, "py", &valid("1"), "first");
        let s = lab.open();
        run(&s, Global, "install", "./py");
        assert_eq!(versions(&s, Global), [Some("1".into())]);
        let seen = s.select(&[]).unwrap();
        let files: Vec<_> = seen
            .resources
            .iter()
            .map(|r| r.path().file_name().unwrap().to_owned())
            .collect();
        assert_eq!(
            files,
            ["prompts.md"],
            "Only tool.waing declares Waing resources"
        );
        assert!(
            s.inventory(Global).unwrap()[0]
                .path
                .file_name()
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("py-demo-")
        );
        write(&lab, "py", &valid("2"), "second");
        run(&s, Global, "update", "./py");
        assert_eq!(versions(&lab.open(), Global), [Some("2".into())]);
        run(&s, Global, "remove", "./py");
        assert!(versions(&s, Global).is_empty());
    }

    #[test]
    fn malformed_toml_is_refused_and_changes_nothing() {
        let lab = Lab::new();
        let dir = write(&lab, "py", &valid("1"), "first");
        let s = lab.open();
        run(&s, Global, "install", "./py");
        let before = state(&lab);
        for broken in [
            "[project\nname = \"py-demo\"\n",
            "[project]\nname = \"py-demo\"\nname = \"twice\"\n",
            "[tool.waing]\nprompts = 3\n",
            "[tool.waing]\nprompts = [\"../outside\"]\n",
            "[project]\nname = \"py-demo\"\nbad = \"\u{0}\"\n",
        ] {
            fs::write(dir.join("pyproject.toml"), broken).unwrap();
            let s = lab.open();
            let id = s.reserve(Global).unwrap();
            let refused = s.execute(Global, &id, "update", Some("./py"));
            assert!(
                matches!(refused, Err(PackageError::Invalid)),
                "{broken}: {:?}",
                refused.err()
            );
            s.abandon(Global, &id).unwrap();
            assert_eq!(state(&lab), before, "{broken}");
            let fresh = lab.home.join("project/fresh");
            fs::create_dir_all(&fresh).unwrap();
            fs::write(fresh.join("pyproject.toml"), broken).unwrap();
            let id = s.reserve(Global).unwrap();
            assert!(
                s.execute(Global, &id, "install", Some("./fresh")).is_err(),
                "{broken}"
            );
            s.abandon(Global, &id).unwrap();
            assert_eq!(state(&lab), before, "{broken}");
        }
    }

    #[test]
    fn package_json_wins_beside_a_broken_pyproject() {
        let lab = Lab::new();
        let dir = lab.source("both", r#"{"version":"json"}"#);
        fs::write(dir.join("pyproject.toml"), "[[[ not toml").unwrap();
        let s = lab.open();
        run(&s, Global, "install", "./both");
        assert_eq!(versions(&s, Global), [Some("json".into())]);
    }
}

// WP6: a local Git repository at a revision. Fixtures use the git program on
// local paths only, never the network.
mod git {
    use super::*;
    use std::process::Command;

    pub(super) fn git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }
    /// A work tree that pushes to a bare `NAME.git` beside it.
    pub(super) struct Repo {
        pub work: PathBuf,
        pub bare: PathBuf,
    }
    impl Repo {
        pub fn new(lab: &Lab, name: &str) -> Self {
            let work = lab.home.join(format!("{name}-work"));
            let bare = lab.home.join(format!("{name}.git"));
            fs::create_dir_all(&work).unwrap();
            git(&lab.home, &["init", "-q", "--bare", bare.to_str().unwrap()]);
            git(&work, &["init", "-q"]);
            git(&work, &["remote", "add", "origin", bare.to_str().unwrap()]);
            Self { work, bare }
        }
        /// Commit version `v` with one prompt and return the commit ID.
        pub fn commit(&self, v: &str) -> String {
            fs::create_dir_all(self.work.join("prompts")).unwrap();
            fs::write(self.work.join("prompts/p.md"), v).unwrap();
            fs::write(
                self.work.join("package.json"),
                format!(r#"{{"name":"gitdemo","version":"{v}"}}"#),
            )
            .unwrap();
            git(&self.work, &["add", "-A"]);
            git(&self.work, &["commit", "-q", "-m", v]);
            git(
                &self.work,
                &[
                    "push",
                    "-q",
                    "-f",
                    "origin",
                    "HEAD:refs/heads/main",
                    "--tags",
                ],
            );
            git(&self.work, &["rev-parse", "HEAD"])
        }
        /// Commit the work tree as it is.
        pub fn commit_files(&self, message: &str) -> String {
            git(&self.work, &["add", "-A"]);
            git(&self.work, &["commit", "-q", "-m", message]);
            git(
                &self.work,
                &["push", "-q", "-f", "origin", "HEAD:refs/heads/main"],
            );
            git(&self.work, &["rev-parse", "HEAD"])
        }
        pub fn tag(&self, name: &str, at: &str) {
            git(&self.work, &["tag", "-f", name, at]);
            git(
                &self.work,
                &["push", "-q", "-f", "origin", &format!("refs/tags/{name}")],
            );
        }
        pub fn source(&self, revision: &str) -> String {
            match revision {
                "" => format!("git+file://{}", self.bare.display()),
                r => format!("git+file://{}@{r}", self.bare.display()),
            }
        }
    }
    pub(super) fn online(lab: &Lab) -> Service {
        Service::open(
            Profile {
                agent: lab.home.join("native"),
                cwd: lab.home.join("project"),
                expected_profile: Some(lab.pin.clone()),
                trusted: true,
                offline: false,
            },
            Arc::new(LocalHost),
        )
        .unwrap()
    }
    /// Settings bytes, store entries and served prompt bytes.
    pub(super) fn state(lab: &Lab) -> (Vec<u8>, Vec<String>, Vec<String>) {
        let mut served: Vec<String> = fs::read_dir(lab.home.join("native/packages"))
            .map(|d| {
                d.map(|e| e.unwrap().file_name().into_string().unwrap())
                    .collect()
            })
            .unwrap_or_default();
        served.sort();
        let prompts = online(lab)
            .select(&[])
            .unwrap()
            .resources
            .iter()
            .map(|r| String::from_utf8(r.read().unwrap()).unwrap())
            .collect();
        (
            fs::read(lab.settings()).unwrap_or_default(),
            served,
            prompts,
        )
    }
    fn attempt(s: &Service, verb: &str, source: &str) -> Result<serde_json::Value, PackageError> {
        let id = s.reserve(Global).unwrap();
        let result = s.execute(Global, &id, verb, Some(source));
        if result.is_err() {
            let _ = s.abandon(Global, &id);
        }
        result
    }

    #[test]
    fn a_git_package_installs_lists_updates_and_removes_at_a_pinned_tag() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        let first = repo.commit("1");
        repo.tag("v1", &first);
        let s = online(&lab);
        let source = repo.source("v1");
        run(&s, Global, "install", &source);
        let rows = s.inventory(Global).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].source, source);
        assert_eq!(rows[0].version.as_deref(), Some("1"));
        assert!(!rows[0].path.join(".git").exists());
        let record: serde_json::Value =
            serde_json::from_slice(&fs::read(rows[0].path.join(".waing-package.json")).unwrap())
                .unwrap();
        assert_eq!(record["source"]["kind"], "git");
        assert_eq!(record["source"]["commit"], first.as_str());
        assert_eq!(state(&lab).2, ["1"]);
        // A later commit on the branch does not move the tag.
        repo.commit("2");
        run(&s, Global, "update", &source);
        assert_eq!(versions(&online(&lab), Global), [Some("1".into())]);
        assert_eq!(state(&lab).2, ["1"]);
        // Update and remove by the repository's name.
        run(&s, Global, "update", "demo");
        run(&s, Global, "remove", "demo");
        assert!(versions(&s, Global).is_empty());
        assert_eq!(state(&lab).2, Vec::<String>::new());
    }

    #[test]
    fn a_branch_or_bare_source_follows_its_branch() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        repo.commit("1");
        let s = online(&lab);
        for source in [repo.source("main"), repo.source("")] {
            run(&s, Global, "install", &source);
        }
        repo.commit("2");
        run(&s, Global, "update", &repo.source("main"));
        run(&s, Global, "update", &repo.source(""));
        assert_eq!(versions(&s, Global), [Some("2".into()), Some("2".into())]);
    }

    #[test]
    fn a_moved_tag_is_refused_and_changes_nothing() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        let first = repo.commit("1");
        repo.tag("v1", &first);
        let s = online(&lab);
        run(&s, Global, "install", &repo.source("v1"));
        let before = state(&lab);
        let second = repo.commit("2");
        repo.tag("v1", &second);
        for verb in ["update", "install"] {
            let refused = attempt(&s, verb, &repo.source("v1"));
            assert!(
                matches!(refused, Err(PackageError::Invalid)),
                "{verb}: {refused:?}"
            );
            assert_eq!(state(&lab), before, "{verb}");
        }
    }

    #[test]
    fn a_commit_pin_must_match_the_fetched_commit() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        let first = repo.commit("1");
        repo.commit("2");
        let s = online(&lab);
        run(&s, Global, "install", &repo.source(&first));
        assert_eq!(state(&lab).2, ["1"]);
        let before = state(&lab);
        let absent = "0123456789abcdef0123456789abcdef01234567";
        for source in [
            repo.source(absent),
            repo.source("no-such-ref"),
            repo.source("-bad"),
        ] {
            assert!(attempt(&s, "install", &source).is_err(), "{source}");
            assert_eq!(state(&lab), before, "{source}");
        }
    }

    #[test]
    fn offline_and_network_sources_are_refused_before_anything_starts() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        repo.commit("1");
        let offline = lab.open();
        let id = offline.reserve(Global).unwrap();
        let refused = offline.execute(Global, &id, "install", Some(&repo.source("main")));
        assert!(matches!(refused, Err(PackageError::Offline)), "{refused:?}");
        assert_eq!(offline.lookup(Global, &id).unwrap()["state"], "reserved");
        let s = online(&lab);
        for remote in [
            "git+https://example.invalid/x.git@v1",
            "git+ssh://example.invalid/x.git",
            "git+example.invalid:x.git",
        ] {
            let id = s.reserve(Global).unwrap();
            let refused = s.execute(Global, &id, "install", Some(remote));
            assert!(
                matches!(refused, Err(PackageError::Unsupported)),
                "{remote}: {refused:?}"
            );
            assert_eq!(s.lookup(Global, &id).unwrap()["state"], "reserved");
        }
        assert!(lab.hidden().is_empty(), "{:?}", lab.hidden());
    }

    #[test]
    fn fetching_runs_no_package_code_and_follows_no_outside_link() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        fs::write(repo.work.join(".gitattributes"), "* filter=evil\n").unwrap();
        repo.commit("1");
        // Armed after the push, which runs the bare repository's own hooks.
        let marker = lab.home.join("ran");
        let script = format!("#!/bin/sh\ntouch '{}'\ncat\n", marker.display());
        // Hooks and configured programs in the source repository itself.
        // The user's own Git configuration is covered by the command-line
        // test `git_runs_without_user_configuration_and_needs_the_program`.
        for hook in [
            "post-checkout",
            "pre-upload-pack",
            "reference-transaction",
            "post-index-change",
        ] {
            let path = repo.bare.join("hooks").join(hook);
            fs::write(&path, &script).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let program = lab.home.join("program.sh");
        fs::write(&program, &script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        let program = program.to_str().unwrap();
        for (key, value) in [
            ("filter.evil.smudge", program),
            ("filter.evil.process", program),
            ("core.fsmonitor", program),
            ("uploadpack.packObjectsHook", program),
            ("core.hooksPath", repo.bare.join("hooks").to_str().unwrap()),
        ] {
            git(&repo.bare, &["config", key, value]);
        }
        let s = online(&lab);
        run(&s, Global, "install", &repo.source("main"));
        assert_eq!(state(&lab).2, ["1"]);
        assert!(!marker.exists(), "package code ran");

        // A committed link out of the package is refused.
        fs::write(lab.home.join("secret"), "secret").unwrap();
        symlink("../../secret", repo.work.join("prompts/leak.md")).unwrap();
        repo.commit("2");
        assert!(marker.exists(), "control: a push runs the armed hooks");
        let before = state(&lab);
        assert!(attempt(&s, "update", &repo.source("main")).is_err());
        assert_eq!(state(&lab), before);
    }

    #[test]
    fn exported_files_are_the_committed_bytes() {
        let lab = Lab::new();
        let repo = Repo::new(&lab, "demo");
        // The package's own attributes would rewrite bytes on checkout.
        fs::write(repo.work.join(".gitattributes"), "* text eol=crlf ident\n").unwrap();
        repo.commit("1");
        fs::write(repo.work.join("prompts/p.md"), "line $Id$\nnext\n").unwrap();
        let commit = repo.commit_files("2");
        let committed = git(
            &repo.work,
            &["cat-file", "blob", &format!("{commit}:prompts/p.md")],
        );
        let s = online(&lab);
        run(&s, Global, "install", &repo.source("main"));
        let served = fs::read(s.inventory(Global).unwrap()[0].path.join("prompts/p.md")).unwrap();
        assert_eq!(String::from_utf8_lossy(&served).trim_end(), committed);
    }

    #[test]
    fn an_update_that_cannot_reach_a_git_source_is_refused_up_front() {
        let lab = Lab::new();
        bundle(&lab, "local", "1");
        let repo = Repo::new(&lab, "demo");
        repo.commit("1");
        let s = online(&lab);
        run(&s, Global, "install", "./local");
        run(&s, Global, "install", &repo.source("main"));
        bundle(&lab, "local", "2");
        repo.commit("2");
        let before = state(&lab);
        let offline = lab.open();
        let id = offline.reserve(Global).unwrap();
        let refused = offline.execute(Global, &id, "update", None);
        assert!(matches!(refused, Err(PackageError::Offline)), "{refused:?}");
        assert_eq!(offline.lookup(Global, &id).unwrap()["state"], "reserved");
        assert_eq!(state(&lab), before);
        assert!(lab.hidden().iter().all(|n| !n.starts_with(".stage-")));
    }
}

#[test]
fn global_extension_links_into_a_denied_project_never_reach_the_loader() {
    let lab = Lab::new();
    let extensions = lab.home.join("native/extensions");
    fs::create_dir(&extensions).unwrap();
    let project = lab.home.join("project");
    fs::write(project.join("linked.py"), "raise AssertionError()").unwrap();
    fs::create_dir(project.join("folder")).unwrap();
    fs::write(project.join("folder/index.py"), "raise AssertionError()").unwrap();
    symlink(project.join("linked.py"), extensions.join("link.py")).unwrap();
    symlink(project.join("folder"), extensions.join("folder")).unwrap();
    fs::write(extensions.join("safe.py"), "").unwrap();
    let open = lab.open();
    let closed = untrusted(&lab, "project");
    assert_eq!(open.select(&[]).unwrap().resources.len(), 3);
    for result in [open.select_pretrust().unwrap(), closed.select(&[]).unwrap()] {
        assert_eq!(result.resources.len(), 1, "untrusted extension selected");
        assert_eq!(result.resources[0].path(), extensions.join("safe.py"));
        assert_eq!(
            result
                .diagnostics
                .iter()
                .filter(|(_, _, text)| text.contains("untrusted"))
                .count(),
            2
        );
    }
}
