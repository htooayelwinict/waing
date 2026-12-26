use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use waing_host::extensions::*;

#[test]
fn sources() {
    let parse = |s| Source::parse(s, Path::new("/inert"));
    assert_eq!(
        parse("./fixture"),
        Ok(Source::Local("/inert/fixture".into()))
    );
    assert_eq!(
        parse("git+fixture.git@r"),
        Ok(Source::Git("fixture.git".into(), Some("r".into())))
    );
    assert_eq!(
        parse("demo==2"),
        Ok(Source::Python("demo".into(), Some("2".into())))
    );
    assert_eq!(
        parse("-bad").unwrap_err(),
        "Invalid Python package source: -bad"
    );
    assert_eq!(parse("").unwrap_err(), "Package source cannot be empty");
}

fn echo(r: &mut Registration) -> Result<(), String> {
    r.command("run", |a, c| Ok(json!([a, c.model()?])));
    Ok(())
}

#[test]
fn selection() {
    let mut skipped = Package::python("skip.py");
    skipped.enabled = false;
    let h = Host::load(
        json!("a"),
        &[
            skipped,
            Package::native("core", echo),
            Package::python("optional.py"),
        ],
        None,
    );
    assert_eq!(
        h.diagnostics(),
        [(
            "optional.py".into(),
            "load".into(),
            "Python interpreter unavailable".into()
        )]
    );
    assert_eq!(
        h.execute("/run hi").unwrap(),
        Some(vec![json!("hi"), json!("a")])
    );
    assert!(h.allowed("read").is_ok());
}

#[test]
fn rollback() {
    let h = Host::load(
        Value::Null,
        &[
            Package::native("bad", |r| {
                echo(r)?;
                Err("broken".into())
            }),
            Package::native("ok", echo),
        ],
        None,
    );
    assert_eq!(h.commands(), [("run", "run", "ok")]);
    assert_eq!(
        h.diagnostics(),
        [("bad".into(), "load".into(), "broken".into())]
    );
}

#[test]
fn bridge() {
    let bridge = |path: &str, r: &mut Registration| {
        assert_eq!(path, "fixture.py");
        echo(r)
    };
    let p = Package::python("fixture.py");
    let h = Host::load(json!("a"), &[p.clone(), p], Some(&bridge));
    assert_eq!(h.commands(), [("run", "run", "fixture.py")]);
    assert_eq!(
        h.execute("/run hi").unwrap(),
        Some(vec![json!("hi"), json!("a")])
    );
}

#[test]
fn commands() {
    let h = Host::load(
        json!("a"),
        &[
            Package::native("a", |r| {
                r.command("run", |a, _| Ok(json!(a)));
                Ok(())
            }),
            Package::native("b", echo),
        ],
        None,
    );
    assert_eq!(h.commands(), [("run", "run", "a"), ("run:1", "run", "b")]);
    assert_eq!(
        h.execute("/run:1  y").unwrap(),
        Some(vec![json!(" y"), json!("a")])
    );
    assert_eq!(h.execute("/run x").unwrap(), Some(vec![]));
    assert_eq!(h.execute("run").unwrap(), None);
    assert_eq!(h.execute("/missing").unwrap(), None);
}

#[test]
fn errors() {
    let calls = Arc::new(Mutex::new(vec![]));
    let log = calls.clone();
    let h = Host::load(
        Value::Null,
        &[Package::native("a", move |r| {
            let log = log.clone();
            r.command("run", move |a, _| {
                log.lock().unwrap().push(a.to_owned());
                Err("inside".into())
            });
            Ok(())
        })],
        None,
    );
    assert_eq!(h.execute("/run fail"), Err("inside".into()));
    assert_eq!(*calls.lock().unwrap(), ["fail"]);
}

#[test]
fn models() {
    let log = Arc::new(Mutex::new(vec![]));
    let events = log.clone();
    let h = Host::load(
        json!("a"),
        &[Package::native("a", move |r| {
            r.on("model_select", |_, _| Err("bad".into()));
            let events = events.clone();
            r.on("model_select", move |e, c| {
                events.lock().unwrap().push(json!([e, c.model()?]));
                Ok(Value::Null)
            });
            Ok(())
        })],
        None,
    );
    h.set_model(json!("b"), "set", |a, b| {
        log.lock().unwrap().push(json!([a, b]))
    });
    assert_eq!(
        *log.lock().unwrap(),
        [
            json!(["a", "b"]),
            json!([{"type":"model_select","previousModel":"a","model":"b","source":"set"},"b"])
        ]
    );
    assert_eq!(
        h.diagnostics(),
        [("a".into(), "model_select".into(), "bad".into())]
    );
}

#[test]
fn callbacks() {
    for (event, key) in [("session_before_switch", "cancel"), ("tool_call", "block")] {
        let h = Host::load(
            Value::Null,
            &[Package::native("x", move |r| {
                r.on(event, move |_, _| Ok(json!({(key):false})));
                r.on(event, move |_, _| Ok(json!({(key):true})));
                r.on(event, |_, _| panic!("ran after veto"));
                Ok(())
            })],
            None,
        );
        assert_eq!(h.emit(json!({"type":event})), Ok(json!({(key):true})));
    }
}

#[test]
fn policy() {
    let mut p = Package::python("guard.py");
    p.required_for.push("write".into());
    let h = Host::load(Value::Null, &[p], None);
    assert_eq!(h.allowed("write"), Err("guard.py".into()));
    assert_eq!(h.allowed("read"), Ok(()));
}

#[test]
fn reload() {
    let mut h = Host::load(json!("a"), &[Package::native("old", echo)], None);
    let old = h.lease();
    h.reload(&[Package::native("updated", echo)], None);
    assert_eq!(h.commands(), [("run", "run", "updated")]);
    assert_eq!(old.commands(), [("run", "run", "old")]);
    assert_eq!(h.context().model(), Ok(json!("a")));
}

#[test]
fn disposal() {
    let log = Arc::new(Mutex::new(vec![]));
    let releases = log.clone();
    let mut h = Host::load(
        Value::Null,
        &[Package::native("x", move |r| {
            let releases = releases.clone();
            r.cleanup(move || releases.lock().unwrap().push("released"));
            Ok(())
        })],
        None,
    );
    let ctx = h.context();
    let lease = h.lease();
    h.reload(&[], None);
    assert!(log.lock().unwrap().is_empty());
    assert!(ctx.model().is_ok());
    drop(lease);
    assert_eq!(*log.lock().unwrap(), ["released"]);
    assert!(ctx.model().unwrap_err().contains("stale"));
}

#[test]
fn duplicate_path_preserves_required_policy() {
    let mut guard = Package::python("guard.py");
    let optional = guard.clone();
    guard.required_for.push("write".into());
    let h = Host::load(Value::Null, &[optional, guard], None);
    assert_eq!(h.allowed("write"), Err("guard.py".into()));
    assert_eq!(h.diagnostics().len(), 1);
}

#[test]
fn required_policy_guards_dispatch() {
    let mut guard = Package::python("guard.py");
    guard.required_for.push("run".into());
    let h = Host::load(Value::Null, &[guard, Package::native("ok", echo)], None);
    assert_eq!(h.execute("/run"), Err("guard.py".into()));
}

#[test]
fn required_policy_guards_tool() {
    let mut guard = Package::python("guard.py");
    guard.required_for.push("run".into());
    let h = Host::load(Value::Null, &[guard], None);
    assert_eq!(
        h.emit(json!({"type":"tool_call","toolName":"run"})),
        Err("guard.py".into())
    );
}
