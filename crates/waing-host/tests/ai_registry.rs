//! Provider registration, request pinning and synthetic credential rotation.
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    mpsc,
};
use std::thread;
use std::time::{Duration, Instant};
use waing_ai::{Message, Response, registry::*};

const DEST: &str = "https://example.invalid/v1";
static NEVER: AtomicBool = AtomicBool::new(false);
const ACTIVE: &AtomicBool = &NEVER;
fn grant(value: &str) -> Grant {
    Grant::new(value, None).unwrap()
}
fn stale() -> Grant {
    Grant::new("expired", Some(Instant::now())).unwrap()
}
fn bind(m: &Models, account: &str) -> Binding {
    m.bind("fixture", "custom", "unknown", "owner", account)
        .unwrap()
}
fn registry(c: Arc<Credentials>) -> Models {
    let mut m = Models::default();
    m.set_credentials(c);
    m.register("fixture", "custom", DEST, Arc::new(Custom("first")))
        .unwrap();
    m
}
struct Custom(&'static str);
impl Adapter for Custom {
    fn encode(
        &self,
        b: &Binding,
        _: &[Message],
        _: &[Value],
        _: Option<u64>,
    ) -> Result<Value, Error> {
        Ok(json!({"model":b.model(),"version":self.0}))
    }
    fn authenticate(&self, _: &Binding, secret: &str) -> Result<String, Error> {
        Ok(format!("Custom {secret}"))
    }
    fn decode(&self, _: &Binding, frames: &[Vec<u8>], _: &AtomicBool) -> Result<Response, Error> {
        let text = std::str::from_utf8(&frames[0]).unwrap();
        Ok(Response {
            message: serde_json::from_value(json!({"role":"assistant","content":text})).unwrap(),
            events: vec!["done"],
        })
    }
    fn translate(&self, _: u16) -> Error {
        Error::Unsupported
    }
}
fn call(b: &Binding, abort: &AtomicBool) -> Result<String, Error> {
    b.dispatch(&[], &[], None, abort, |body, auth| {
        Ok(vec![
            format!("{}:{auth}", body["version"].as_str().unwrap()).into_bytes(),
        ])
    })
    .map(|r| r.message.text())
}
#[test]
fn pinned_adapter_separate_accounts_and_restoration() {
    let store = Arc::new(MemoryStore::default());
    let m = registry(Arc::new(Credentials::new(store.clone())));
    let first = bind(&m, "a");
    let second = bind(&m, "b");
    store.install(first.scope(), grant("one")).unwrap();
    store.install(second.scope(), grant("two")).unwrap();
    let id = m
        .register("fixture", "custom", DEST, Arc::new(Custom("override")))
        .unwrap();
    assert_eq!(call(&first, ACTIVE).unwrap(), "first:Custom one");
    assert_eq!(call(&second, ACTIVE).unwrap(), "first:Custom two");
    let pinned = bind(&m, "a");
    assert_eq!(call(&pinned, ACTIVE).unwrap(), "override:Custom one");
    assert!(m.remove(id));
    store.install(first.scope(), grant("three")).unwrap();
    assert_eq!(call(&bind(&m, "a"), ACTIVE).unwrap(), "first:Custom three");
    assert_eq!(call(&pinned, ACTIVE).unwrap(), "override:Custom three");
    assert!(matches!(
        first.dispatch(&[], &[], None, ACTIVE, |_, _| Err(429)),
        Err(Error::Unsupported)
    ));
    let other = m.bind("fixture", "custom", "m", "another", "a").unwrap();
    assert_eq!(call(&other, ACTIVE), Err(Error::MissingGrant));
}
#[test]
fn bad_routes_never_publish_or_replace_a_binding() {
    let m = registry(Arc::new(Credentials::default()));
    let first = bind(&m, "a");
    for dest in [
        "",
        "http://example.invalid",
        "https://user@other.invalid",
        "https://other.invalid",
        "https://example.invalid/v1?redirect=x",
    ] {
        assert!(
            m.register("fixture", "custom", dest, Arc::new(Custom("bad")))
                .is_err()
        );
    }
    assert!(m.bind("fixture", "unknown", "m", "owner", "a").is_err());
    assert!(m.bind("fixture", "custom", "m", "owner", "").is_err());
    assert_eq!(first.generation(), bind(&m, "a").generation());
    assert!(
        m.register(
            "fresh",
            "ok",
            "https://user@other.invalid",
            Arc::new(Custom("bad"))
        )
        .is_err()
    );
    assert!(m.bind("fresh", "ok", "m", "p", "a").is_err());
}
#[test]
fn builtins_use_shipped_model_limits_and_handle_unlisted_models() {
    let m = waing_host::provider_registry();
    let known = m
        .bind("openai", "openai-responses", "gpt-5.4", "p", "a")
        .unwrap();
    assert!(known.metadata().context_window > 0);
    assert!(known.metadata().has_price());
    let unknown = m
        .bind("openai", "openai_responses", "future", "p", "a")
        .unwrap();
    assert_eq!(unknown.metadata().input, ["text"]);
    assert!(!unknown.metadata().has_price());
    let msgs: Vec<Message> =
        serde_json::from_value(json!([{"role":"user","content":"input"}])).unwrap();
    assert_eq!(
        unknown.encode(&msgs, &[], Some(32)).unwrap()["max_output_tokens"],
        32
    );
    assert!(m.bind("openai", "not-exposed", "future", "p", "a").is_err());
}

#[test]
fn logout_and_replacement_fence_stale_refresh() {
    for logout in [true, false] {
        let store = Arc::new(MemoryStore::default());
        let writer = store.clone();
        let creds = Credentials::new(store.clone()).with_refresh(
            Duration::from_secs(2),
            move |scope, _, _| {
                if logout {
                    writer.logout(scope)?
                } else {
                    writer.install(scope, grant("replacement"))?
                }
                Ok(grant("obsolete"))
            },
        );
        let m = registry(Arc::new(creds));
        let b = bind(&m, "a");
        store.install(b.scope(), stale()).unwrap();
        assert_eq!(call(&b, ACTIVE), Err(Error::StaleGrant));
        if logout {
            assert_eq!(call(&b, ACTIVE), Err(Error::MissingGrant));
        } else {
            assert_eq!(call(&b, ACTIVE).unwrap(), "first:Custom replacement");
        }
    }
}
#[test]
fn deadline_and_cancellation_prevent_sends() {
    let store = Arc::new(MemoryStore::default());
    let creds =
        Credentials::new(store.clone()).with_refresh(Duration::from_millis(40), |_, _, _| {
            thread::sleep(Duration::from_millis(100));
            Ok(grant("late"))
        });
    let m = registry(Arc::new(creds));
    let b = bind(&m, "a");
    store.install(b.scope(), stale()).unwrap();
    assert_eq!(call(&b, &AtomicBool::new(true)), Err(Error::Cancelled));
    assert_eq!(call(&b, ACTIVE), Err(Error::Timeout));
    thread::sleep(Duration::from_millis(120));
    assert_eq!(call(&b, ACTIVE), Err(Error::Timeout));
}

#[test]
fn provider_identity_cannot_move_after_route_removal() {
    let m = Models::default();
    let id = m
        .register("fixture", "custom", DEST, Arc::new(Custom("first")))
        .unwrap();
    let original = bind(&m, "a");
    assert!(m.remove(id));
    assert!(matches!(
        m.register(
            "fixture",
            "different",
            "https://other.invalid",
            Arc::new(Custom("bad"))
        ),
        Err(Error::Isolation)
    ));
    assert_eq!(original.destination(), DEST);
}

#[test]
fn final_authentication_check_fences_cancel_and_grant_change() {
    struct Change(Arc<MemoryStore>, Arc<AtomicBool>, bool);
    impl Adapter for Change {
        fn decode(&self, _: &Binding, _: &[Vec<u8>], _: &AtomicBool) -> Result<Response, Error> {
            panic!("cancelled or stale requests cannot be decoded")
        }
        fn encode(
            &self,
            _: &Binding,
            _: &[Message],
            _: &[Value],
            _: Option<u64>,
        ) -> Result<Value, Error> {
            Ok(json!({}))
        }
        fn authenticate(&self, b: &Binding, _: &str) -> Result<String, Error> {
            if self.2 {
                self.1.store(true, SeqCst)
            } else {
                self.0.install(b.scope(), grant("new"))?;
            }
            Ok("synthetic".into())
        }
    }
    for cancel in [true, false] {
        let store = Arc::new(MemoryStore::default());
        let m = registry(Arc::new(Credentials::new(store.clone())));
        let flag = Arc::new(AtomicBool::new(false));
        m.register(
            "fixture",
            "custom",
            DEST,
            Arc::new(Change(store.clone(), flag.clone(), cancel)),
        )
        .unwrap();
        let b = bind(&m, "a");
        store.install(b.scope(), grant("old")).unwrap();
        let result = b.dispatch(&[], &[], None, &flag, |_, _| panic!("must never send"));
        assert_eq!(
            result.err(),
            Some(if cancel {
                Error::Cancelled
            } else {
                Error::StaleGrant
            })
        );
    }
}

#[test]
fn built_in_dispatch_decodes_a_fragmented_response() {
    let store = Arc::new(MemoryStore::default());
    let mut m = Models::default();
    m.set_credentials(Arc::new(Credentials::new(store.clone())));
    let b = m
        .bind("together", "openai-completions", "unlisted", "p", "a")
        .unwrap();
    store.install(b.scope(), grant("synthetic")).unwrap();
    let input: Vec<Message> =
        serde_json::from_value(json!([{"role":"user","content":"hi"}])).unwrap();
    let out=b.dispatch(&input,&[],Some(60),ACTIVE,|body,auth|{
 assert_eq!(body["max_tokens"],60);
 assert_eq!(auth,"synthetic");
 Ok(b"data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n".chunks(3).map(|x|x.to_vec()).collect())
 }).unwrap();
    assert_eq!(out.message.text(), "ok");
    assert_eq!(out.events.last(), Some(&"done"));
}

#[test]
fn a_waiter_cannot_join_a_refresh_for_a_different_grant_version() {
    let store = Arc::new(MemoryStore::default());
    let (entered, started) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let release = Mutex::new(release);
    let creds =
        Credentials::new(store.clone()).with_refresh(Duration::from_secs(2), move |_, _, _| {
            entered.send(()).unwrap();
            release
                .lock()
                .unwrap()
                .recv_timeout(Duration::from_secs(3))
                .unwrap();
            Ok(grant("rotated"))
        });
    let m = registry(Arc::new(creds));
    let b = bind(&m, "a");
    store.install(b.scope(), stale()).unwrap();
    thread::scope(|s| {
        let old = s.spawn(|| call(&b, ACTIVE));
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        store.install(b.scope(), stale()).unwrap();
        let changed = call(&b, ACTIVE);
        resume.send(()).unwrap();
        let original = old.join().unwrap();
        assert_eq!(changed, Err(Error::StaleGrant));
        assert_eq!(original, Err(Error::StaleGrant));
    });
}

#[test]
fn a_reader_paused_with_the_old_snapshot_shares_the_completed_rotation() {
    exercise_paused_reader(Ok("first:Custom rotated".into()));
}

#[test]
fn failed_refresh_is_retired_even_while_an_old_reader_is_paused() {
    exercise_paused_reader(Err(Error::Provider(503)));
}

fn exercise_paused_reader(first_result: Result<String, Error>) {
    struct Paused {
        store: MemoryStore,
        first: AtomicBool,
        started: mpsc::Sender<()>,
        release: Mutex<mpsc::Receiver<()>>,
    }
    impl GrantStore for Paused {
        fn load(&self, s: &Scope) -> Result<Snapshot, Error> {
            let snapshot = self.store.load(s)?;
            if self.first.swap(false, SeqCst) {
                self.started.send(()).unwrap();
                self.release
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(3))
                    .unwrap();
            }
            Ok(snapshot)
        }
        fn rotate(&self, s: &Scope, v: u64, g: Grant, d: Instant) -> Result<Snapshot, Error> {
            self.store.rotate(s, v, g, d)
        }
    }
    let (started, ready) = mpsc::channel();
    let (resume, release) = mpsc::channel();
    let store = Arc::new(Paused {
        store: MemoryStore::default(),
        first: AtomicBool::new(true),
        started,
        release: Mutex::new(release),
    });
    let count = Arc::new(AtomicUsize::new(0));
    let creds = Credentials::new(store.clone()).with_refresh(Duration::from_secs(2), {
        let count = count.clone();
        let first_failure = first_result.as_ref().err().copied();
        move |_, _, _| {
            if count.fetch_add(1, SeqCst) == 0 {
                if let Some(error) = first_failure {
                    return Err(error);
                }
            }
            Ok(grant("rotated"))
        }
    });
    let m = registry(Arc::new(creds));
    let b = bind(&m, "a");
    store.store.install(b.scope(), stale()).unwrap();
    thread::scope(|s| {
        let paused = s.spawn(|| call(&b, ACTIVE));
        ready.recv_timeout(Duration::from_secs(2)).unwrap();
        let first = call(&b, ACTIVE);
        // The paused reader owns the first snapshot. A new request must
        // be able to rotate again before that reader resumes.
        let fresh = call(&b, ACTIVE);
        resume.send(()).unwrap();
        assert_eq!(first, first_result);
        assert_eq!(paused.join().unwrap(), first_result);
        assert_eq!(fresh, Ok("first:Custom rotated".into()));
    });

    assert_eq!(
        count.load(SeqCst),
        if first_result.is_err() { 2 } else { 1 }
    );
}
