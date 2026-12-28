#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Cadence, catch-up and run lifecycle parity. The tables were produced by running the
//! scheduling modules of Orca 3036a454 offline, then copied here.
use waing_bots_host::{Host, open, schedules::*, turns::Audience::Owner};
use rusqlite::Connection;
use std::os::unix::fs::PermissionsExt;

fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("r", "bot").unwrap();
    (d, h)
}
/// 1 January 2026, the earliest start used by the `latest` column.
const START: i64 = 1767225600000;
type Occurrence = (&'static str, &'static str, i64, Option<i64>, Option<i64>);
/// Schedule, zone, anchor, next after it, latest at or before it.
#[rustfmt::skip]
const OCCURRENCES: &[Occurrence] = &[
    ("FREQ=DAILY;BYHOUR=2;BYMINUTE=30", "America/New_York", 1772946000000, Some(1772955000000), Some(1772868600000)),
    ("FREQ=DAILY;BYHOUR=2;BYMINUTE=30", "America/New_York", 1772956800000, Some(1773037800000), Some(1772955000000)),
    ("FREQ=DAILY;BYHOUR=1;BYMINUTE=30", "America/New_York", 1793505600000, Some(1793511000000), Some(1793424600000)),
    ("FREQ=DAILY;BYHOUR=1;BYMINUTE=30", "America/New_York", 1793512800000, Some(1793601000000), Some(1793511000000)),
    ("30 1 * * 0", "America/New_York", 1793511000000, Some(1794119400000), Some(1793511000000)),
    ("*/30 1 * * *", "America/New_York", 1793511000000, Some(1793512800000), Some(1793511000000)),
    ("*/30 1 * * *", "America/New_York", 1793512800000, Some(1793514600000), Some(1793512800000)),
    ("FREQ=HOURLY;BYMINUTE=30", "America/New_York", 1793511000000, Some(1793514600000), Some(1793511000000)),
    ("FREQ=HOURLY;BYMINUTE=30", "America/New_York", 1772951400000, Some(1772955000000), Some(1772951400000)),
    ("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=9;BYMINUTE=0", "Asia/Yangon", 1797562800000, Some(1797820200000), Some(1797561000000)),
    ("FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR;BYHOUR=9;BYMINUTE=0", "Asia/Yangon", 1797561000000, Some(1797820200000), Some(1797561000000)),
    ("0 9 13 * 5", "UTC", 1797595200000, Some(1798189200000), Some(1797584400000)),
    ("0 9 */2 * 1", "UTC", 1797595200000, Some(1797843600000), Some(1796634000000)),
    ("0 0 29 2 *", "Asia/Yangon", 1797552000000, Some(1835371800000), None),
    ("15 10 1,15 JAN-jun/2 *", "Europe/London", 1797552000000, Some(1798798500000), Some(1778836500000)),
    ("0 12 * * 7", "Australia/Lord_Howe", 1797552000000, Some(1797728400000), Some(1797123600000)),
    ("5/20 8-18/3 * * *", "Asia/Kathmandu", 1797570000000, Some(1797571200000), Some(1797562800000)),
    ("30 0 * * *", "America/Havana", 1772938800000, Some(1772947800000), Some(1772861400000)),
];
/// Text, accepted as new input, still runs when already stored.
#[rustfmt::skip]
const INPUTS: &[(&str, bool, bool)] = &[
    ("0 9 * * 1-5", true, true),
    ("0 9 * * 0-7", true, true),
    ("0 9 * * 7", true, true),
    ("*/60 * * * *", true, true),
    ("*/61 * * * *", false, true),
    ("0 0 * * */8", false, true),
    ("0 0 30 2 *", false, false),
    ("0 0 29 2 *", true, true),
    ("60 * * * *", false, false),
    ("5-1 * * * *", false, false),
    ("* * * *", false, false),
    ("* * * * * *", false, false),
    ("1,,2 * * * *", false, false),
    ("*/0 * * * *", false, false),
    ("1/2/3 * * * *", false, false),
    ("0 9 * foo *", false, false),
    ("", false, false),
    ("FREQ=DAILY", true, true),
    ("FREQ=DAILY;BYHOUR=24", false, false),
    ("FREQ=DAILY;BYDAY=MO", false, true),
    ("FREQ=DAILY;INTERVAL=1;WKST=MO", true, true),
    ("FREQ=DAILY;INTERVAL=2", false, true),
    ("FREQ=WEEKLY", false, false),
    ("FREQ=WEEKLY;BYDAY=XX", false, false),
    ("FREQ=WEEKLY;BYDAY=MO,", false, true),
    ("FREQ=MONTHLY", false, false),
    ("FREQ=DAILY;BYHOUR=8;BYHOUR=9", false, true),
    ("FREQ=HOURLY;BYMINUTE=07", true, true),
    ("FREQ=HOURLY;BYHOUR=3", false, true),
];
#[rustfmt::skip]
const SPREADS: &[(&str, i64)] = &[
    ("a", 18634),
    ("b", 91945),
    ("rule-1", 4609),
    ("rule-2", 48505),
    ("ဘော့", 76931),
    ("😀", 74898),
];
const NOW: i64 = 1797552000000;

#[test]
fn occurrences_match_the_reference_across_dst() {
    for &(text, zone, anchor, next, latest) in OCCURRENCES {
        let s = Schedule::parse(text).unwrap();
        assert_eq!(
            s.next(Some(zone), 0, anchor).ok(),
            next,
            "next {text} {zone} {anchor}"
        );
        assert_eq!(
            s.latest(Some(zone), START, anchor).unwrap(),
            latest,
            "latest {text} {zone} {anchor}"
        );
    }
}
#[test]
fn new_input_is_stricter_than_stored_schedules() {
    for &(text, new, stored) in INPUTS {
        assert_eq!(Schedule::accepts(text, NOW), new, "new {text:?}");
        let runs = Schedule::parse(text).is_ok_and(|s| s.next(Some("UTC"), 0, NOW).is_ok());
        assert_eq!(runs, stored, "stored {text:?}");
    }
}
#[test]
fn start_never_precedes_the_rule() {
    let s = Schedule::parse("0 9 * * *").unwrap();
    let nine = 1797584400000;
    assert_eq!(s.next(Some("UTC"), nine, 0).unwrap(), nine);
    assert_eq!(s.latest(Some("UTC"), nine, nine - 1).unwrap(), None);
    assert_eq!(s.latest(Some("UTC"), nine + 1, nine + 5).unwrap(), None);
}
#[test]
fn unknown_zone_runs_on_the_host_clock() {
    let s = Schedule::parse("0 9 * * *").unwrap();
    let local = s.next(None, 0, NOW).unwrap();
    assert!(local > NOW && local <= NOW + 25 * 3600000);
    assert_eq!(s.next(Some("No/Such_Zone"), 0, NOW).unwrap(), local);
}
#[test]
fn spread_is_fixed_by_rule_and_skips_close_schedules() {
    let hourly = Schedule::parse("0 * * * *").unwrap();
    for &(id, want) in SPREADS {
        assert_eq!(hourly.spread(id, Some("UTC"), 0, 0), want, "{id}");
    }
    let close = Schedule::parse("*/10 * * * *").unwrap();
    assert_eq!(close.spread("a", Some("UTC"), 0, 0), 0);
}

const HOUR: i64 = 3600000;
/// Spread of rule "a", from SPREADS.
const LAG: i64 = 18634;
const LATE: i64 = 120000;
fn hourly(h: &Host, now: i64) -> Rule<'static> {
    let rule = Rule {
        id: "a",
        schedule: Some("0 * * * *"),
        zone: Some("UTC"),
        grace: HOUR,
        enabled: true,
    };
    h.save_rule(&rule, now).unwrap();
    rule
}
fn pr(key: &str, at: i64) -> Event<'_> {
    Event {
        rule: "a",
        key,
        subject: Some("pr"),
        at,
    }
}
fn launched(a: Admission) -> i64 {
    match a {
        Admission::Launch(id) => id,
        other => panic!("expected a launch, got {other:?}"),
    }
}
#[test]
fn finished_run_takes_no_later_event() {
    let (d, h) = profile();
    let first = h.claim_occurrence(pr("x", 1)).unwrap();
    assert!(h.finish_history(first, None).unwrap());
    drop(h);
    let h = open(d.path()).unwrap();
    let second = h.claim_occurrence(pr("y", 2)).unwrap();
    assert_ne!(first, second);
    assert_eq!(h.claim_occurrence(pr("x", 1)).unwrap(), first);
    assert_eq!(h.history(first).unwrap(), (1, 1, false));
}
#[test]
fn a_run_settles_once() {
    let (_d, h) = profile();
    let done = h.claim_occurrence(pr("x", 1)).unwrap();
    assert!(h.finish_history(done, None).unwrap());
    assert!(!h.finish_history(done, Some("late")).unwrap());
    h.cancel_history(done).unwrap();
    assert_eq!(h.dispatch_result(done).unwrap(), ("completed".into(), None));
    let failed = h.claim_occurrence(pr("y", 2)).unwrap();
    h.finish_history(failed, Some("agentMissing")).unwrap();
    assert_eq!(
        h.dispatch_result(failed).unwrap(),
        ("dispatch_failed".into(), Some("agentMissing".into()))
    );
    let canceled = h.claim_occurrence(pr("z", 3)).unwrap();
    h.cancel_history(canceled).unwrap();
    assert!(!h.finish_history(canceled, None).unwrap());
    assert_eq!(
        h.dispatch_result(canceled).unwrap(),
        ("dispatch_failed".into(), Some("runCancelled".into()))
    );
    assert!(!h.finish_history(99, None).unwrap());
}
#[test]
fn scheduled_occurrence_launches_once_across_restart() {
    let (d, h) = profile();
    hourly(&h, NOW + 1);
    let due = NOW + HOUR;
    assert_eq!(h.next_run("a").unwrap(), Some(due));
    assert_eq!(h.run_due("a", due + LAG - 1).unwrap(), Admission::Nothing);
    let first = launched(h.run_due("a", due + LAG).unwrap());
    assert_eq!(h.history(first).unwrap(), (1, due, false));
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.run_due("a", due + LAG + 1).unwrap(), Admission::Nothing);
    let second = launched(h.run_due("a", due + HOUR + LAG).unwrap());
    assert_ne!(first, second);
}
#[test]
fn waking_from_sleep_runs_only_the_latest_occurrence() {
    let (d, h) = profile();
    hourly(&h, NOW + 1);
    drop(h);
    let h = open(d.path()).unwrap();
    let woke = NOW + 5 * HOUR + 30 * 60000;
    let run = launched(h.run_due("a", woke).unwrap());
    assert_eq!(h.history(run).unwrap(), (1, NOW + 5 * HOUR, false));
    assert_eq!(h.run_due("a", woke).unwrap(), Admission::Nothing);
    assert_eq!(h.next_run("a").unwrap(), Some(NOW + 6 * HOUR));
}
#[test]
fn occurrence_past_its_grace_is_recorded_as_missed() {
    for late in [0, 1] {
        let (_d, h) = profile();
        let daily = Rule {
            schedule: Some("FREQ=DAILY;BYHOUR=9"),
            ..hourly(&h, NOW)
        };
        h.save_rule(&daily, NOW).unwrap();
        let due = NOW + 9 * HOUR;
        let got = h.run_due("a", due + LAG + HOUR + LATE + late).unwrap();
        assert_eq!(h.next_run("a").unwrap(), Some(due + 24 * HOUR));
        if late == 0 {
            launched(got);
            continue;
        }
        let Admission::Missed(run) = got else {
            panic!("expected a miss, got {got:?}")
        };
        assert_eq!(
            h.dispatch_result(run).unwrap(),
            ("skipped_missed".into(), Some("missedGraceWindow".into()))
        );
    }
}
#[test]
fn resuming_never_replays_a_slot_slept_through() {
    let (_d, h) = profile();
    let mut rule = hourly(&h, NOW + 1);
    rule.enabled = false;
    h.save_rule(&rule, NOW + 2).unwrap();
    let later = NOW + 3 * HOUR + 60000;
    assert_eq!(h.run_due("a", later).unwrap(), Admission::Nothing);
    assert_eq!(h.next_run("a").unwrap(), None);
    rule.enabled = true;
    h.save_rule(&rule, later).unwrap();
    assert_eq!(h.run_due("a", later).unwrap(), Admission::Nothing);
    assert_eq!(h.next_run("a").unwrap(), Some(NOW + 4 * HOUR));
}
#[test]
fn only_an_edit_of_the_time_reschedules() {
    let (_d, h) = profile();
    let mut rule = hourly(&h, NOW + 1);
    let due = NOW + HOUR;
    // Saving other fields leaves a due occurrence due.
    rule.grace = 2 * HOUR;
    h.save_rule(&rule, due + 1).unwrap();
    assert_eq!(h.next_run("a").unwrap(), Some(due));
    rule.schedule = Some("30 * * * *");
    h.save_rule(&rule, due + 1).unwrap();
    assert_eq!(h.run_due("a", due + LAG).unwrap(), Admission::Nothing);
    assert_eq!(h.next_run("a").unwrap(), Some(due + HOUR / 2));
}
#[test]
fn refused_rule_changes_nothing() {
    let (_d, h) = profile();
    let mut rule = hourly(&h, NOW + 1);
    rule.schedule = Some("*/61 * * * *");
    assert_eq!(
        h.save_rule(&rule, NOW + 2).err().map(|e| e.code),
        Some("invalid_schedule")
    );
    rule.schedule = Some("0 9 * * *");
    rule.zone = Some("No/Such_Zone");
    assert_eq!(
        h.save_rule(&rule, NOW + 2).err().map(|e| e.code),
        Some("unknown_time_zone")
    );
    assert_eq!(h.next_run("a").unwrap(), Some(NOW + HOUR));
}
#[test]
fn concurrent_ticks_launch_once() {
    let (_d, h) = profile();
    hourly(&h, NOW + 1);
    let gate = std::sync::Barrier::new(2);
    let tick = || {
        gate.wait();
        matches!(
            h.run_due("a", NOW + HOUR + LAG).unwrap(),
            Admission::Launch(_)
        )
    };
    let launches = std::thread::scope(|s| {
        let other = s.spawn(tick);
        u8::from(tick()) + u8::from(other.join().unwrap())
    });
    assert_eq!(launches, 1);
}
#[test]
fn events_need_a_listening_rule_made_before_them() {
    let (_d, h) = profile();
    assert_eq!(
        h.admit_event(pr("x", NOW), NOW).unwrap(),
        Admission::Nothing
    );
    let mut rule = hourly(&h, NOW);
    assert_eq!(
        h.admit_event(pr("x", NOW - 1), NOW).unwrap(),
        Admission::Nothing
    );
    let run = launched(h.admit_event(pr("x", NOW), NOW).unwrap());
    assert_eq!(
        h.admit_event(pr("y", NOW + 1), NOW + 1).unwrap(),
        Admission::Joined(run)
    );
    assert_eq!(
        h.admit_event(pr("y", NOW + 1), NOW + 1).unwrap(),
        Admission::Known(run)
    );
    assert_eq!(h.history(run).unwrap(), (2, NOW + 1, false));
    rule.enabled = false;
    h.save_rule(&rule, NOW + 2).unwrap();
    assert_eq!(
        h.admit_event(pr("z", NOW + 2), NOW + 2).unwrap(),
        Admission::Nothing
    );
}
#[test]
fn events_missed_while_away_read_as_one() {
    let (_d, h) = profile();
    hourly(&h, NOW);
    let back = NOW + HOUR + LATE + 10;
    let Admission::Missed(run) = h.admit_event(pr("x", NOW), back).unwrap() else {
        panic!("expected a miss")
    };
    let other = Event {
        subject: None,
        ..pr("y", NOW + 1)
    };
    assert_eq!(h.admit_event(other, back).unwrap(), Admission::Missed(run));
    assert_eq!(h.history(run).unwrap(), (2, NOW + 1, false));
    // A resend of a missed event stays missed, and a fresh one still launches.
    assert_eq!(
        h.admit_event(pr("x", NOW), back).unwrap(),
        Admission::Known(run)
    );
    launched(h.admit_event(pr("z", back), back).unwrap());
}
#[test]
fn resend_of_an_event_handled_in_a_turn_starts_nothing() {
    let (_d, h) = profile();
    hourly(&h, NOW);
    let seq = h.post("r", &Owner, "mention", 0).unwrap();
    let run = h.record_in_turn("r", seq, pr("x", NOW)).unwrap();
    assert_eq!(
        h.admit_event(pr("x", NOW), NOW).unwrap(),
        Admission::Known(run)
    );
    assert_eq!(h.history(run).unwrap(), (1, NOW, false));
}
#[test]
fn runs_interrupted_by_a_crash_are_listed_until_settled() {
    let (d, h) = profile();
    hourly(&h, NOW + 1);
    let event = launched(h.admit_event(pr("x", NOW + 1), NOW + 1).unwrap());
    let scheduled = launched(h.run_due("a", NOW + HOUR + LAG).unwrap());
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.unfinished_runs("a").unwrap(), [event, scheduled]);
    assert!(h.finish_history(event, Some("hostStopped")).unwrap());
    h.cancel_history(scheduled).unwrap();
    assert!(h.unfinished_runs("a").unwrap().is_empty());
    launched(h.admit_event(pr("y", NOW + 2), NOW + 2).unwrap());
}
#[test]
fn rule_with_a_schedule_no_longer_accepted_can_still_be_paused() {
    let (d, h) = profile();
    let mut rule = hourly(&h, NOW + 1);
    // As saved by an earlier version, on a machine that knew this zone.
    Connection::open(d.path().join("bots/bots.sqlite3"))
        .unwrap()
        .execute_batch("UPDATE automations SET schedule='*/61 * * * *',zone='No/Such_Zone'")
        .unwrap();
    rule.schedule = Some("*/61 * * * *");
    rule.zone = Some("No/Such_Zone");
    rule.enabled = false;
    h.save_rule(&rule, NOW + 2).unwrap();
    assert_eq!(h.next_run("a").unwrap(), None);
    rule.enabled = true;
    h.save_rule(&rule, NOW + 2).unwrap();
    assert!(h.next_run("a").unwrap().is_some());
}
#[test]
fn late_event_joins_its_running_run_before_a_missed_one() {
    let (_d, h) = profile();
    hourly(&h, NOW);
    let running = launched(h.admit_event(pr("x", NOW), NOW).unwrap());
    let back = NOW + HOUR + LATE + 10;
    let other = Event {
        subject: Some("other"),
        ..pr("y", NOW + 1)
    };
    assert!(matches!(
        h.admit_event(other, back).unwrap(),
        Admission::Missed(_)
    ));
    assert_eq!(
        h.admit_event(pr("z", NOW + 2), back).unwrap(),
        Admission::Joined(running)
    );
}
#[test]
fn resend_is_known_by_its_key_alone() {
    let (_d, h) = profile();
    hourly(&h, NOW);
    let run = launched(h.admit_event(pr("x", NOW), NOW).unwrap());
    let moved = Event {
        subject: Some("renamed"),
        ..pr("x", NOW + 5)
    };
    assert_eq!(
        h.admit_event(moved, NOW + 5).unwrap(),
        Admission::Known(run)
    );
}
#[test]
fn occurrence_already_launched_never_blocks_the_next() {
    let (d, h) = profile();
    hourly(&h, NOW + 1);
    let due = NOW + HOUR;
    launched(h.run_due("a", due + LAG).unwrap());
    // The host's own clock can move zones and make a launched instant due again.
    Connection::open(d.path().join("bots/bots.sqlite3"))
        .unwrap()
        .execute("UPDATE automations SET next=?", [due])
        .unwrap();
    assert_eq!(h.run_due("a", due + LAG + 1).unwrap(), Admission::Nothing);
    assert_eq!(h.next_run("a").unwrap(), Some(due + HOUR));
}
#[test]
fn rule_cannot_take_the_name_of_a_schedules_own_keys() {
    let (_d, h) = profile();
    let mut rule = hourly(&h, NOW);
    rule.id = r#"["schedule","a"]"#;
    assert_eq!(
        h.save_rule(&rule, NOW).err().map(|e| e.code),
        Some("invalid_rule")
    );
}
/// Integrator item 5: an event that joined a running run is new to the agent; a
/// resend of an event it already has is not. The two must read differently.
#[test]
fn a_joining_event_reads_differently_from_a_resend() {
    let (_d, h) = profile();
    hourly(&h, NOW);
    let run = launched(h.admit_event(pr("x", NOW), NOW).unwrap());
    assert_eq!(
        h.admit_event(pr("y", NOW + 1), NOW + 1).unwrap(),
        Admission::Joined(run)
    );
    assert_eq!(
        h.admit_event(pr("y", NOW + 1), NOW + 1).unwrap(),
        Admission::Known(run)
    );
    assert_eq!(
        h.admit_event(pr("x", NOW), NOW + 1).unwrap(),
        Admission::Known(run)
    );
}
/// Integrator item 4: a run launched by a host process that has since ended has no
/// owner. Startup finishes it, so its subject's later events start a fresh run, and
/// nothing is launched again. A run without a recorded launch is left alone.
#[test]
fn restart_finishes_runs_whose_host_has_gone() {
    let (d, h) = profile();
    hourly(&h, NOW + 1);
    let event = launched(h.admit_event(pr("x", NOW + 1), NOW + 1).unwrap());
    let scheduled = launched(h.run_due("a", NOW + HOUR + LAG).unwrap());
    let claimed = h
        .claim_occurrence(Event {
            subject: Some("claimed"),
            ..pr("c", NOW + 1)
        })
        .unwrap();
    // The process that launched them still owns them.
    assert!(h.finish_ownerless_runs().unwrap().is_empty());
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.finish_ownerless_runs().unwrap(), [event, scheduled]);
    assert_eq!(h.unfinished_runs("a").unwrap(), [claimed]);
    assert_eq!(
        h.dispatch_result(event).unwrap(),
        ("dispatch_failed".into(), Some("hostStopped".into()))
    );
    assert!(h.finish_ownerless_runs().unwrap().is_empty());
    let fresh = launched(h.admit_event(pr("y", NOW + 2), NOW + 2).unwrap());
    assert_ne!(fresh, event);
    assert_eq!(
        h.run_due("a", NOW + HOUR + LAG + 1).unwrap(),
        Admission::Nothing
    );
}
/// A run ends with its reply. A reply still held when the host stops keeps its run
/// open, and the drain after the restart sends it and finishes the run.
#[test]
fn a_run_ends_with_its_reply_and_a_held_one_waits_out_a_restart() {
    use waing_bots_host::outbox::{Reply, Submission};
    let (d, h) = profile();
    h.sharing(&Owner, true, true).unwrap();
    hourly(&h, NOW + 1);
    let route = waing_bots_host::ingress::Event {
        actor: waing_bots_wire::Actor {
            bot: "bot".into(),
            grant_revision: 0,
            host: "machine".into(),
            origin: "telegram".into(),
            person: String::new(),
            policy_revision: 1,
            role: "member".into(),
            tenant: "42".into(),
        },
        room: "r",
        account: "42",
        installation: "long-poll",
        device: "d",
        thread: "",
        id: "",
        body: "",
        expires: 0,
    };
    let at = NOW + HOUR + LAG;
    let run = launched(h.run_due("a", at).unwrap());
    h.owe_scheduled(run, &route, "42", at + HOUR).unwrap();
    assert_eq!(
        h.answer_scheduled(run, || Some("brief".into())).unwrap(),
        Reply::Held
    );
    // The route cannot take it yet; the process then ends.
    let (_, error) = h.drain_replies(&route, at, |_| Submission::Held(String::new()));
    assert!(error.is_none());
    drop(h);
    let h = open(d.path()).unwrap();
    // Its reply is still owed, so the run is left for the drain to finish.
    assert_eq!(h.finish_ownerless_runs().unwrap(), Vec::<i64>::new());
    let (settled, error) = h.drain_replies(&route, at + 1, |held| {
        assert_eq!((held.thread.as_str(), held.body.as_str()), ("42", "brief"));
        Submission::Accepted("42:7".into())
    });
    assert!(error.is_none());
    assert_eq!(settled, [(0, Reply::Delivered("42:7".into()))]);
    assert_eq!(h.dispatch_result(run).unwrap(), ("completed".into(), None));
    assert_eq!(
        h.scheduled_reply(run).unwrap(),
        Some(Reply::Delivered("42:7".into()))
    );
}

#[test]
fn manual_run_does_not_consume_a_schedule_or_relaunch_after_host_loss() {
    let (dir, h) = profile();
    hourly(&h, START);
    let due = h.next_run("a").unwrap().unwrap();
    assert!(h.run_now("missing", "now", START).is_err());
    assert!(h.run_now("a", "", START).is_err());
    let id = launched(h.run_now("a", "now", START).unwrap());
    assert!(h.manual_event(id).unwrap().is_none());
    assert_eq!(h.next_run("a").unwrap(), Some(due));
    assert_eq!(h.unfinished_runs("a").unwrap(), [id]);
    drop(h);
    let h = open(dir.path()).unwrap();
    assert_eq!(h.finish_ownerless_runs().unwrap(), [id]);
    assert_eq!(h.run_now("a", "now", due).unwrap(), Admission::Known(id));
    assert!(h.unfinished_runs("a").unwrap().is_empty());
    let automatic = launched(h.run_due("a", due + LAG).unwrap());
    assert_ne!(automatic, id);
    assert!(h.manual_event(automatic).is_err());
    let again = launched(h.run_now("a", "another", due + LAG + 1).unwrap());
    assert!(h.manual_event(again).unwrap().is_none());
    h.cancel_history(again).unwrap();
    assert_eq!(
        h.run_now("a", "another", due + LAG + 2).unwrap(),
        Admission::Known(again)
    );
    assert!(!h.finish_history(again, None).unwrap());
}

#[test]
fn replayed_event_cannot_become_the_destination_of_new_work() {
    let (_dir, h) = profile();
    hourly(&h, START);
    let source = launched(h.admit_event(pr("first", START), START).unwrap());
    h.finish_history(source, None).unwrap();
    let manual = launched(h.run_now("a", "first", START + 1).unwrap());
    assert_eq!(h.manual_event(manual).unwrap().unwrap().key, "first");
    let fresh = launched(h.admit_event(pr("next", START + 2), START + 2).unwrap());
    assert_ne!(fresh, manual);
    assert_eq!(h.history(source).unwrap(), (1, START, false));
    assert_eq!(h.history(manual).unwrap(), (0, START + 1, false));
}

#[test]
fn manual_run_can_replay_an_event_already_handled_in_a_turn() {
    let (_dir, h) = profile();
    hourly(&h, START);
    let prior = launched(h.admit_event(pr("before", START), START).unwrap());
    let seq = h.post("r", &Owner, "handled", 0).unwrap();
    let source = h
        .record_in_turn("r", seq, pr("handled", START + 1))
        .unwrap();
    let manual = launched(h.run_now("a", "explicit", START + 2).unwrap());
    assert_eq!(h.manual_event(manual).unwrap().unwrap().key, "handled");
    assert_eq!(
        h.admit_event(pr("handled", START + 1), START + 3).unwrap(),
        Admission::Known(source)
    );
    assert!(h.scheduled_reply(manual).unwrap().is_none());
    assert_eq!(h.unfinished_runs("a").unwrap(), [prior, manual]);
}
