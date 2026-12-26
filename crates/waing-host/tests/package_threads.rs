//! A session's threads share its packages. A turn, a command beside the
//! screen and a compaction each run on their own thread
//! (`automation/console.rs`: `Running::start`, `Console::aside`), and the
//! session and its owner are `Sync` (`automation.rs`: `Session`, `Controls`).
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
    mpsc,
};
use std::time::Duration;
use waing_host::extensions::{Context, Host, Package, Registration};

fn compactor(r: &mut Registration) -> Result<(), String> {
    r.on("session_before_compact", |_, _| Ok(json!({"cancel": true})));
    Ok(())
}
fn quiet(r: &mut Registration) -> Result<(), String> {
    r.command("hello", |_, _| Ok(Value::Null));
    Ok(())
}
fn before_compact() -> Value {
    json!({"type": "session_before_compact"})
}
/// Run the body elsewhere, so that a host waiting for itself fails the test.
fn within<T: Send + 'static>(body: impl FnOnce() -> T + Send + 'static) -> T {
    let (done, result) = mpsc::channel();
    let run = std::thread::spawn(move || drop(done.send(body())));
    match result.recv_timeout(Duration::from_secs(20)) {
        Ok(value) => value,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("the host waited for itself"),
        Err(_) => std::panic::resume_unwind(run.join().unwrap_err()),
    }
}

#[test]
fn every_part_a_session_keeps_is_shared_between_threads() {
    fn shared<T: Send + Sync>() {}
    shared::<Host>();
    shared::<Package>();
    shared::<Context>();
}

#[test]
fn another_thread_reaches_the_handlers() {
    let host = Host::load(json!({}), &[Package::native("compactor", compactor)], None);
    let cancelled = std::thread::scope(|scope| {
        let turn = scope.spawn(|| {
            assert!(host.has_handlers("session_before_compact"));
            host.emit(before_compact()).unwrap()["cancel"] == true
        });
        turn.join().unwrap()
    });
    assert!(cancelled);
}

#[test]
fn a_lease_on_another_thread_keeps_its_set_through_a_reload() {
    let released = Arc::new(Mutex::new(None));
    let by = released.clone();
    let old = Package::native("compactor", move |r| {
        let by = by.clone();
        r.cleanup(move || *by.lock().unwrap() = Some(std::thread::current().id()));
        compactor(r)
    });
    let mut host = Host::load(json!({}), &[old], None);
    let lease = host.lease();
    let (go, wait) = mpsc::channel::<()>();
    let compaction = std::thread::spawn(move || {
        wait.recv().unwrap();
        lease.emit(before_compact()).unwrap()
    });

    host.reload(&[Package::native("quiet", quiet)], None);
    assert!(!host.has_handlers("session_before_compact"));
    assert_eq!(*released.lock().unwrap(), None, "the old set is in use");

    go.send(()).unwrap();
    let last = compaction.thread().id();
    assert_eq!(compaction.join().unwrap()["cancel"], true);
    assert_eq!(*released.lock().unwrap(), Some(last), "the last lease");
}

#[test]
fn a_model_chosen_while_packages_reload_is_kept() {
    let session: Arc<Mutex<Option<Host>>> = Arc::default();
    let other = session.clone();
    // Loading takes time. Its second run stands for another thread that
    // switches the model through its lease while the reload is under way.
    let slow = Package::native("slow", move |_| {
        if let Some(lease) = other.lock().unwrap().as_ref() {
            lease.set_model(json!("second"), "set", |_, _| {});
            lease.diagnostics();
        }
        Ok(())
    });
    let model = within(move || {
        let mut host = Host::load(json!("first"), std::slice::from_ref(&slow), None);
        *session.lock().unwrap() = Some(host.lease());
        host.reload(&[slow], None);
        session.lock().unwrap().take();
        host.context().model()
    });
    assert_eq!(model.unwrap(), "second");
}

#[test]
fn a_model_listener_uses_the_host_while_it_runs() {
    let seen = within(|| {
        let packages = [Package::native("compactor", compactor)];
        let host = Host::load(json!("first"), &packages, None);
        let mut seen = vec![];
        host.set_model(json!("second"), "set", |_, _| {
            seen.push(host.context().model().unwrap());
            host.set_model(json!("third"), "set", |_, _| {});
            seen.push(host.context().model().unwrap());
            assert!(host.diagnostics().is_empty());
        });
        seen
    });
    assert_eq!(seen, ["second", "third"]);
}

#[test]
fn reading_the_model_never_releases_a_set() {
    within(|| {
        for round in 0..200 {
            let releaser = Arc::new(Mutex::new(None));
            let seen = releaser.clone();
            let package = Package::native("leased", move |r| {
                let seen = seen.clone();
                r.cleanup(move || *seen.lock().unwrap() = Some(std::thread::current().id()));
                Ok(())
            });
            let host = Host::load(json!("m"), &[package], None);
            let (ctx, reading) = (host.context(), Arc::new(AtomicBool::new(false)));
            let started = reading.clone();
            let reader = std::thread::spawn(move || {
                while ctx.model().is_ok() {
                    started.store(true, SeqCst);
                }
            });
            while !reading.load(SeqCst) {
                std::thread::yield_now();
            }
            drop(host);
            reader.join().unwrap();
            let here = std::thread::current().id();
            assert_eq!(*releaser.lock().unwrap(), Some(here), "round {round}");
        }
    });
}
