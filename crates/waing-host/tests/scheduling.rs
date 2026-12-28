use waing_host::orchestration::scheduling::{Dispatch, Refusal};

#[test]
fn duplicate_capacity_and_stop_are_distinct_and_release_is_scoped() {
    let dispatch = Dispatch::new(1);
    let first = dispatch.reserve("schedule:1").unwrap();
    assert_eq!(dispatch.reserve("schedule:1").unwrap_err(), Refusal::Duplicate);
    assert_eq!(dispatch.reserve("mail:2").unwrap_err(), Refusal::Busy);
    drop(first);
    let active = dispatch.reserve("mail:2").unwrap();
    dispatch.drain();
    assert_eq!(dispatch.reserve("schedule:1").unwrap_err(), Refusal::Draining);
    assert!(!active.current());
    drop(active);
    assert_eq!(dispatch.active(), 0);
}
