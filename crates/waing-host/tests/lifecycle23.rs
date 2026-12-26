#![cfg(unix)]
use Scope::{Global, Project};
use std::{fs, path::Path, sync::Arc};
use waing_host::package_api::{LocalHost, PackageError, Profile, Scope, Service};

fn open(home: &Path, pin: String, trust: bool) -> Service {
    Service::open(
        Profile {
            agent: home.join("native"),
            cwd: home.join("project"),
            expected_profile: Some(pin),
            trusted: trust,
            offline: true,
        },
        Arc::new(LocalHost),
    )
    .unwrap()
}
fn setup() -> (tempfile::TempDir, Service, String) {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    fs::create_dir(home.join("project")).unwrap();
    let pin = Service::initialize(&home.join("native"), Arc::new(LocalHost)).unwrap();
    (temp, open(&home, pin.clone(), true), pin)
}
#[test]
fn reserve_lookup() {
    let (t, s, pin) = setup();
    let dir = t.path().canonicalize().unwrap();
    let a: serde_json::Value =
        serde_json::from_slice(&fs::read(dir.join("native/.package-activation")).unwrap()).unwrap();
    let uuid = a["bindings"][0]["catalog"]
        .as_str()
        .unwrap()
        .replace("-", "");
    let id = s.reserve(Global).unwrap();
    assert_eq!(id, format!("v1-{uuid}-0000000000000001"));
    assert!(Service::valid_id(&id));
    assert!(!Service::valid_id(&id.to_uppercase()));
    assert!(!Service::valid_id(&format!("v1-{uuid}-0000000000000000")));
    assert_eq!(s.lookup(Global, &id).unwrap()["state"], "reserved");
    assert!(matches!(
        s.lookup(Global, &format!("v1-{uuid}-0000000000000002")),
        Err(PackageError::UnknownId)
    ));
    let again = open(&dir, pin.clone(), false);
    let first = again.abandon(Global, &id).unwrap();
    assert_eq!(first["state"], "abandoned");
    assert_eq!(s.abandon(Global, &id).unwrap(), first);
    s.enroll_project(&dir.join("project")).unwrap();
    assert!(matches!(
        s.lookup(Project, &id),
        Err(PackageError::WrongScope)
    ));
    assert!(again.reserve(Project).is_err());
    let local = s.reserve(Project).unwrap();
    assert_ne!(local, id);
    assert_eq!(s.lookup(Project, &local).unwrap()["state"], "reserved");
}
#[test]
fn config_only() {
    let (t, s, pin) = setup();
    let dir = t.path().canonicalize().unwrap();
    let id = s.reserve(Global).unwrap();
    let edit = || s.execute(Global, &id, "add", Some("./demo"));
    let first = edit().unwrap();
    assert_eq!(first["state"], "completed");
    assert_eq!(first["applied"], 1);
    assert_eq!(first, edit().unwrap());
    assert_eq!(first, open(&dir, pin, false).lookup(Global, &id).unwrap());
    assert!(matches!(
        s.execute(Global, &id, "drop", Some("./demo")),
        Err(PackageError::Conflict)
    ));
    assert_eq!(s.config(Global).unwrap(), ["./demo"]);
    assert!(s.inventory(Global).unwrap().is_empty());
    assert_eq!(
        fs::read_dir(dir.join("native/packages")).unwrap().count(),
        1
    );
    let drop_id = s.reserve(Global).unwrap();
    s.execute(Global, &drop_id, "drop", Some("./demo")).unwrap();
    assert!(s.config(Global).unwrap().is_empty());
    assert_eq!(first, edit().unwrap());
    assert!(s.config(Global).unwrap().is_empty());
}

#[test]
fn local_lifecycle() {
    let (t, s, pin) = setup();
    let home = t.path().canonicalize().unwrap();
    let src = home.join("project/demo");
    fs::create_dir(&src).unwrap();
    let put = |version| {
        fs::write(
            src.join("package.json"),
            format!(r#"{{"name":"a demo","version":"{version}"}}"#),
        )
        .unwrap()
    };
    put(1);
    let id = s.reserve(Global).unwrap();
    let receipt = s.execute(Global, &id, "install", Some("./demo")).unwrap();
    let records = s.inventory(Global).unwrap();
    assert_eq!(records[0].version.as_deref(), Some("1"));
    let path = &records[0].path;
    assert!(
        path.file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("a-demo-")
    );
    let old = path.canonicalize().unwrap();
    put(2);
    let update = s.reserve(Global).unwrap();
    s.execute(Global, &update, "update", Some("demo")).unwrap();
    let again = open(&home, pin, false);
    assert_eq!(
        again.inventory(Global).unwrap()[0].version.as_deref(),
        Some("2")
    );
    assert_ne!(path.canonicalize().unwrap(), old);
    assert_eq!(again.config(Global).unwrap(), ["./demo"]);
    let remove = s.reserve(Global).unwrap();
    s.execute(Global, &remove, "remove", Some("./demo"))
        .unwrap();
    assert!(again.config(Global).unwrap().is_empty());
    assert!(again.inventory(Global).unwrap().is_empty());
    assert!(fs::symlink_metadata(path).is_err());
    assert!(src.exists());
    fs::rename(&src, home.join("moved")).unwrap();
    assert_eq!(
        receipt,
        again
            .execute(Global, &id, "install", Some("./demo"))
            .unwrap()
    );
    assert!(again.inventory(Global).unwrap().is_empty());
}
#[test]
fn offline_acquisition() {
    for source in ["git+https://invalid.invalid/demo.git", "sample==1.2"] {
        let (_t, s, _) = setup();
        let id = s.reserve(Global).unwrap();
        assert!(matches!(
            s.execute(Global, &id, "install", Some(source)),
            Err(PackageError::Offline)
        ));
        assert!(s.inventory(Global).unwrap().is_empty());
        assert!(s.config(Global).unwrap().is_empty());
    }
}

#[test]
fn partial_batch() {
    let (t, s, pin) = setup();
    let home = t.path().canonicalize().unwrap();
    let put = |name: &str, v: i32| {
        let dir = home.join("project").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("package.json"), format!(r#"{{"version":"{v}"}}"#)).unwrap();
    };
    for name in ["./a", "./b", "./c"] {
        put(name, 1);
        let id = s.reserve(Global).unwrap();
        s.execute(Global, &id, "install", Some(name)).unwrap();
        put(name, 2);
    }
    fs::rename(home.join("project/b"), home.join("away")).unwrap();
    let id = s.reserve(Global).unwrap();
    assert!(s.execute(Global, &id, "update", None).is_err());
    let again = open(&home, pin, false);
    assert_eq!(again.lookup(Global, &id).unwrap()["applied"], 1);
    put("./a", 3);
    fs::rename(home.join("away"), home.join("project/b")).unwrap();
    let receipt = again.execute(Global, &id, "update", None).unwrap();
    assert_eq!(receipt["applied"], 3);
    assert_eq!(receipt, s.execute(Global, &id, "update", None).unwrap());
    assert_eq!(
        s.inventory(Global)
            .unwrap()
            .iter()
            .map(|r| r.version.clone().unwrap())
            .collect::<Vec<_>>(),
        ["2", "2", "2"]
    );
}

#[test]
fn failed_reload_keeps_commands() {
    use waing_host::extensions::{Host, Package};
    let mut host = Host::load(
        serde_json::Value::Null,
        &[Package::native("old", |r| {
            r.command("run", |_, _| Ok(serde_json::json!([])));
            Ok(())
        })],
        None,
    );
    host.reload(
        &[Package::native("broken", |_| Err("bad candidate".into()))],
        None,
    );
    assert_eq!(host.commands(), [("run", "run", "old")]);
    assert!(
        host.diagnostics()
            .iter()
            .any(|d| d.2.contains("bad candidate"))
    );
}
#[test]
fn old_settings() {
    use serde_json::json;
    let old = json!({"websockets":true,"queueMode":"all","skills":{"enableSkillCommands":false,"customDirectories":["demo"]},"keep":{"x":1}});
    let merged = waing_host::config::merge(old, &json!({"keep":{"y":2}}));
    assert_eq!(
        merged,
        json!({"transport":"websocket","steeringMode":"all","enableSkillCommands":false,"skills":["demo"],"keep":{"x":1,"y":2}})
    );
}
#[test]
fn leased_generation_retirement() {
    let (t, s, _) = setup();
    let src = t.path().join("project/demo");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("prompt"), "first").unwrap();
    let run = |verb| {
        s.execute(Global, &s.reserve(Global).unwrap(), verb, Some("./demo"))
            .unwrap()
    };
    run("install");
    let records = s.inventory(Global).unwrap();
    let old = records[0].path.canonicalize().unwrap();
    let lease = fs::File::open(old.parent().unwrap()).unwrap();
    lease.try_lock_shared().unwrap();
    fs::write(src.join("prompt"), "second").unwrap();
    run("update");
    assert_eq!(fs::read_to_string(old.join("prompt")).unwrap(), "first");
    let current = s.inventory(Global).unwrap()[0].path.canonicalize().unwrap();
    assert_eq!(
        fs::read_to_string(current.join("prompt")).unwrap(),
        "second"
    );
    drop(lease);
    drop(records);
    run("remove");
    assert!(!old.exists() && !current.exists());
}
#[test]
fn retry_legacy_settings() {
    use serde_json::json;
    let mixed = waing_host::config::merge(
        json!({"retry":{"maxDelayMs":1234,"provider":{"keep":1}}}),
        &json!({"queueMode":"one"}),
    );
    assert_eq!(
        mixed,
        json!({"retry":{"provider":{"maxRetryDelayMs":1234,"keep":1}},"steeringMode":"one"})
    );
}

#[test]
fn real_reader_pins_bytes() {
    let (t, s, _) = setup();
    let src = t.path().join("project/demo");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("prompt"), "first").unwrap();
    let run = |verb| {
        s.execute(Global, &s.reserve(Global).unwrap(), verb, Some("./demo"))
            .unwrap()
    };
    run("install");
    let records = s.inventory(Global).unwrap();
    let old = records[0].path.canonicalize().unwrap();
    let guard = fs::File::open(old.parent().unwrap()).unwrap();
    assert!(guard.try_lock().is_err());
    run("remove");
    assert_eq!(fs::read(old.join("prompt")).unwrap(), b"first");
    drop(records);
    guard.try_lock().unwrap();
}

#[test]
fn mixed_profile_read() {
    use serde_json::json;
    let t = tempfile::tempdir().unwrap();
    let h = t.path();
    let global = h.join(".waing/agent");
    let local = h.join("project/.waing");
    fs::create_dir_all(&global).unwrap();
    fs::create_dir_all(&local).unwrap();
    let old = br#"{"queueMode":"one","theme":"global","other":{"a":1}}"#;
    fs::write(global.join("settings.json"), old).unwrap();
    fs::write(
        local.join("settings.json"),
        br#"{"theme":"project","other":{"b":2}}"#,
    )
    .unwrap();
    let read = |trust: bool| {
        let over = if trust {
            serde_json::from_slice(&fs::read(local.join("settings.json")).unwrap()).unwrap()
        } else {
            json!({})
        };
        waing_host::config::merge(
            serde_json::from_slice(&fs::read(global.join("settings.json")).unwrap()).unwrap(),
            &over,
        )
    };
    assert_eq!(read(false)["theme"], "global");
    assert_eq!(
        read(true),
        json!({"theme":"project","other":{"a":1,"b":2},"steeringMode":"one"})
    );
    assert_eq!(fs::read(global.join("settings.json")).unwrap(), old);
}
