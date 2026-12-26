//! The extension interface the launch hook and the compaction port call.
//! Reference: `waing/coding_agent/extensions.py:1073-1074` (`has_handlers`),
//! used by `compaction_coordinator.py:594-633` before it emits
//! `session_before_compact`.
use serde_json::{Value, json};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use waing_host::extensions::{Host, Package, Registration};

fn compactor(r: &mut Registration) -> Result<(), String> {
    r.on("session_before_compact", |_, _| Ok(json!({"cancel": true})));
    Ok(())
}
fn quiet(r: &mut Registration) -> Result<(), String> {
    r.command("hello", |_, _| Ok(Value::Null));
    Ok(())
}
/// Two events from one package, loaded after a package that handles none.
fn watcher(r: &mut Registration) -> Result<(), String> {
    r.on("input", |_, _| Ok(Value::Null));
    r.on("session_compact", |_, _| Ok(Value::Null));
    Ok(())
}

#[test]
fn only_handled_events_have_handlers() {
    let packages = [
        Package::native("quiet", quiet),
        Package::native("watcher", watcher),
    ];
    let host = Host::load(json!({}), &packages, None);
    assert!(host.has_handlers("input"));
    assert!(host.has_handlers("session_compact"));
    assert!(!host.has_handlers("session_before_compact"));
    assert!(
        !host.has_handlers("hello"),
        "a command is not an event handler"
    );
    for part in ["", "session", "session_comp", "session_compact_end", "put"] {
        assert!(
            !host.has_handlers(part),
            "{part:?} is not a whole event name"
        );
    }
}

#[test]
fn a_host_with_nothing_loaded_has_no_handlers() {
    let host = Host::load(json!({}), &[], None);
    assert!(!host.has_handlers("session_before_compact"));
}

#[test]
fn a_package_that_failed_to_load_handles_nothing() {
    let broken = Package::native("broken", |r| {
        compactor(r)?;
        Err("broken on purpose".into())
    });
    let host = Host::load(json!({}), &[broken], None);
    assert!(!host.has_handlers("session_before_compact"));
}

#[test]
fn a_reload_that_drops_the_package_drops_its_handlers() {
    let mut host = Host::load(json!({}), &[Package::native("compactor", compactor)], None);
    assert!(host.has_handlers("session_before_compact"));
    host.reload(&[Package::native("quiet", quiet)], None);
    assert!(!host.has_handlers("session_before_compact"));
}

#[test]
fn the_answer_matches_what_emit_would_reach() {
    let runs = Arc::new(AtomicUsize::new(0));
    let count = runs.clone();
    let counting = Package::native("counting", move |r| {
        let count = count.clone();
        r.on("session_before_compact", move |_, _| {
            count.fetch_add(1, SeqCst);
            Ok(json!({"cancel": true}))
        });
        Ok(())
    });
    let host = Host::load(json!({}), &[counting], None);

    assert!(!host.has_handlers("session_compact"));
    let unhandled = host.emit(json!({"type": "session_compact"})).unwrap();
    assert!(unhandled.is_null());
    assert_eq!(runs.load(SeqCst), 0);

    assert!(host.has_handlers("session_before_compact"));
    let event = json!({"type": "session_before_compact", "reason": "threshold"});
    assert_eq!(host.emit(event).unwrap()["cancel"], true);
    assert_eq!(runs.load(SeqCst), 1);
}
