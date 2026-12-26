use serde_json::json;
use waing_host::policy::fingerprint;
#[test]
fn python_arguments() {
    assert_eq!(
        fingerprint(&json!({"path":"after"})),
        "64cebbf0eb6b5361d5c9b4e193075da2dd462dff28d97d52808481f25f6d0b3d"
    );
    assert_eq!(
        fingerprint(&json!({"b":"曲🌈","a":[true,1e-6,null]})),
        "f5c2f3a534d104c2338becfcf81595f01a4d8feae69ec163a2117f377ea300d0"
    );
}
use waing_host::policy::{Effect::*, Mode::*, Policy};
#[test]
fn decision_table() {
    for (mode, effects, allowed, reason) in [
        (Disabled, vec![], true, "policy_disabled"),
        (Disabled, vec![Write], true, "policy_disabled"),
        (Audit, vec![Read], true, "auto_allowed"),
        (Audit, vec![Write], true, "approval_required"),
        (Audit, vec![], true, "undeclared_effects"),
        (Enforce, vec![Read], true, "auto_allowed"),
        (Enforce, vec![Write], false, "approval_required"),
        (Enforce, vec![], false, "undeclared_effects"),
    ] {
        assert_eq!(
            Policy::new(mode, [Read]).evaluate("probe", &effects.into_iter().collect()),
            (allowed, reason)
        );
    }
}

use std::sync::atomic::{AtomicBool, Ordering};
use waing_host::policy::Scope;
#[test]
fn exact_grant() {
    let mut p = Policy::new(Enforce, [Read]);
    let signal = AtomicBool::new(false);
    let args = json!({"path":"after"});
    let write = [Write].into();
    assert_eq!(
        p.authorize("probe", &write, &args, &signal, |key| {
            assert_eq!(key, fingerprint(&args));
            Some(Scope::Session)
        }),
        (true, "session_grant")
    );
    assert_eq!(
        p.authorize("probe", &write, &args, &signal, |_| panic!("duplicate")),
        (true, "session_grant")
    );
    for (name, effects) in [("other", write.clone()), ("probe", [Write, Execute].into())] {
        assert_eq!(
            p.authorize(name, &effects, &args, &signal, |_| None),
            (false, "approval_unavailable")
        );
    }
    let mut other = Policy::new(Enforce, [Read]);
    assert_eq!(
        other.authorize("probe", &write, &args, &signal, |_| None),
        (false, "approval_unavailable")
    );
}
#[test]
fn once_denial_and_unavailable() {
    let mut p = Policy::new(Enforce, [Read]);
    for (reply, expected) in [
        (Some(Scope::Once), (true, "approval_required")),
        (Some(Scope::Deny), (false, "approval_denied")),
        (None, (false, "approval_unavailable")),
    ] {
        assert_eq!(
            p.authorize(
                "probe",
                &[Write].into(),
                &json!({}),
                &AtomicBool::new(false),
                |_| reply
            ),
            expected
        );
    }
}
#[test]
fn cancelled_grant() {
    let mut p = Policy::new(Enforce, [Read]);
    let signal = AtomicBool::new(false);
    let args = json!({});
    assert_eq!(
        p.authorize("probe", &[Write].into(), &args, &signal, |_| {
            signal.store(true, Ordering::SeqCst);
            Some(Scope::Session)
        }),
        (false, "approval_cancelled")
    );
    assert_eq!(
        p.authorize("probe", &[Write].into(), &args, &signal, |_| panic!(
            "late broker"
        )),
        (false, "approval_cancelled")
    );
    signal.store(false, Ordering::SeqCst);
    assert_eq!(
        p.authorize("probe", &[Write].into(), &args, &signal, |_| None),
        (false, "approval_unavailable")
    );
}
