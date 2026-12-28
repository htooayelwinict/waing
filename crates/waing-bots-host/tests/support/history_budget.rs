//! WP9-13. A single allowance can hold the existing history once, plus the
//! entire new turn and its proofs. It cannot hold two copies of the prefix.
use super::{Case, Outcome};

#[test]
fn small_append_fits_without_recharging_the_prefix_at_ack() {
    let mut c = Case::start();
    let s = c.supervisor();
    c.admit(1, &"x".repeat(256 * 1024));
    assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 3 });
    let original = s.settlement(&c.a, "op1").unwrap().unwrap();
    assert!(original.len() >= 256 * 1024);
    c.host
        .set_recovery_limits(original.len() + 128 * 1024, std::time::Duration::from_secs(60))
        .unwrap();
    // Control for the same history and allowance at a single proof boundary.
    assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 3 });
    let second = c.admit(2, "small");
    assert_eq!(s.reconcile(&c.a).unwrap(), Outcome::Attached { cursor: 6 });
    assert!(s.settlement(&c.a, "op1").unwrap().as_ref() == Some(&original));
    assert!(s.settlement(&c.a, "op2").unwrap().unwrap().len() < 16 * 1024);
    assert_eq!(c.admit(2, "small"), second);
    c.assert_calls(2);
    c.check(6);
}
