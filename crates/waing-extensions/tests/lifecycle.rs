#[path = "../../../tests/fixtures/word_count/mod.rs"]
mod word_count;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};
use waing_extensions::{Capability::*, Context, Error, Plugin, Registry, Scope, Value, json};

#[test]
fn invalid_registration_never_leaks_part_of_a_catalog() {
    let mut registry = Registry::new(["sample_taken"]);
    for fault in 0..6 {
        let mut m = word_count::manifest();
        let mut bad = m.tools[0].clone();
        bad.name = "sample_second".into();
        match fault {
            0 => m.contract += 1,
            1 => bad.output = json!({"type":"nonexistent"}),
            2 => bad.name = "sample_taken".into(),
            3 => bad.name = "sample_words".into(),
            4 => bad.name = "other_words".into(),
            _ => bad.max_bytes = usize::MAX,
        }
        m.tools.push(bad);
        assert!(
            registry
                .register(m, || panic!("unexpected activation"))
                .is_err()
        );
    }
    word_count::register(&mut registry).unwrap();
    assert!(word_count::register(&mut registry).is_err());
}

#[test]
fn grants_arguments_and_identity_are_checked_before_dispatch() {
    let mut registry = Registry::default();
    word_count::register(&mut registry).unwrap();
    let scope = Scope::new("a", "session", 7);
    let names = ["sample_words"];
    assert!(registry.bind(scope.clone(), &names, &[Compute]).is_err());
    let b = registry
        .bind(scope.clone(), &names, &[Compute, Progress])
        .unwrap();
    let h = b.handle();
    let call = |who: &Scope, args: Value, stop: bool| {
        h.invoke(
            who,
            names[0],
            "1",
            &args,
            &AtomicBool::new(stop),
            &mut |_| panic!("handler ran"),
        )
    };
    for other in [
        Scope::new("b", "session", 7),
        Scope::new("a", "session", 8),
        Scope::new("a", "other", 7),
    ] {
        assert_eq!(call(&other, json!({"text":"x"}), false), Err(Error::Denied));
    }
    assert_eq!(call(&scope, json!({"text":3}), false), Err(Error::Input));
    assert_eq!(
        call(&scope, json!({"text":"x".repeat(5000)}), false),
        Err(Error::Limit)
    );
    assert_eq!(
        call(&scope, json!({"text":"x"}), true),
        Err(Error::Cancelled)
    );
}

struct Waiting(Arc<Barrier>, Arc<AtomicUsize>);
impl Drop for Waiting {
    fn drop(&mut self) {
        self.1.fetch_add(1, Ordering::SeqCst);
    }
}
impl Plugin for Waiting {
    fn invoke(&self, ctx: &mut Context<'_>, _: &Value) -> Result<Value, Error> {
        self.0.wait();
        self.0.wait();
        assert!(ctx.cancelled());
        assert!(ctx.progress("late").is_err());
        Ok(json!(1))
    }
}

#[test]
fn revoke_closes_admission_then_drains_and_drops_once() {
    let mut registry = Registry::default();
    let barrier = Arc::new(Barrier::new(2));
    let dropped = Arc::new(AtomicUsize::new(0));
    let (gate, count) = (barrier.clone(), dropped.clone());
    registry
        .register(word_count::manifest(), move || {
            Ok(Box::new(Waiting(gate.clone(), count.clone())))
        })
        .unwrap();
    let scope = Scope::new("p", "s", 1);
    let b = registry
        .bind(scope.clone(), &["sample_words"], &[Compute, Progress])
        .unwrap();
    let handle = b.handle();
    std::thread::scope(|threads| {
        let current = threads.spawn(|| {
            handle.invoke(
                &scope,
                "sample_words",
                "c",
                &json!({"text":"one"}),
                &AtomicBool::new(false),
                &mut |_| panic!("stale progress"),
            )
        });
        barrier.wait();
        b.revoke();
        assert_eq!(dropped.load(Ordering::SeqCst), 0);
        barrier.wait();
        assert_eq!(current.join().unwrap(), Err(Error::Cancelled));
    });
    b.revoke();
    assert_eq!(dropped.load(Ordering::SeqCst), 1);
    assert!(handle.definitions().is_empty());
}
