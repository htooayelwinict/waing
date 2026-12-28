#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{
    Host,
    delegation::*,
    groups::*,
    items::*,
    memory::*,
    open,
    schedules::*,
    turns::Audience::{Owner, Teammate},
};
use std::os::unix::fs::PermissionsExt;
fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.create_room("r", "bot").unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.membership("r", &Owner, "alice", true, 0).unwrap();
    (d, h)
}
fn alice() -> waing_bots_host::turns::Audience {
    Teammate("alice".into())
}
macro_rules! denied {
    ($e:expr,$code:literal) => {
        assert_eq!($e.unwrap_err().code, $code)
    };
}
#[test]
fn settings_require_owner() {
    let (_d, h) = profile();
    denied!(h.membership("r", &alice(), "bob", true, 1), "denied");
}
#[test]
fn stop_cutoff() {
    let (d, h) = profile();
    for i in 1..=8 {
        assert_eq!(h.post("r", &Owner, "hello", i).unwrap(), i);
    }
    assert_eq!(h.stop("r", &alice(), 9).unwrap(), 8);
    h.post("r", &alice(), "later", 10).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.pending("r", &Owner).unwrap(), vec![(9, "later".into())]);
    denied!(h.stop("r", &Owner, 9), "room_changed");
}
#[test]
fn revoked_member_loses_access() {
    let (_d, h) = profile();
    h.membership("r", &Owner, "alice", false, 1).unwrap();
    denied!(h.post("r", &alice(), "no", 2), "denied");
}
fn call() -> Prompt<'static> {
    Prompt {
        room: "r",
        id: "ask",
        session: "s",
        generation: 1,
        policy: 3,
        arguments: "read",
        expires: 20,
    }
}
#[test]
fn revocation_during_pending_approval() {
    let (d, h) = profile();
    let p = call();
    h.ask(&p).unwrap();
    h.approve(&p, &alice(), 1).unwrap();
    h.membership("r", &Owner, "alice", false, 1).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    denied!(h.consume(&p, 2), "denied");
    h.membership("r", &Owner, "alice", true, 2).unwrap();
    denied!(h.consume(&p, 3), "denied");
}
#[test]
fn only_one_winner() {
    let (_d, h) = profile();
    let p = call();
    h.ask(&p).unwrap();
    h.approve(&p, &alice(), 1).unwrap();
    assert!(h.consume(&p, 2).unwrap());
    assert!(!h.consume(&p, 3).unwrap());
}
#[test]
fn exact_prompt() {
    let (_d, h) = profile();
    let p = call();
    h.ask(&p).unwrap();
    for q in [
        Prompt {
            arguments: "write",
            ..p
        },
        Prompt { room: "other", ..p },
        Prompt { generation: 2, ..p },
        Prompt { policy: 4, ..p },
    ] {
        denied!(h.approve(&q, &Owner, 1), "approval_changed");
    }
    h.approve(&p, &Owner, 1).unwrap();
    denied!(h.consume(&p, 20), "expired");
}
#[test]
fn stale_revision_cannot_overwrite_owner() {
    let (_d, h) = profile();
    h.add_item("r", "i", "title", 2).unwrap();
    h.change_item("i", 0, Status::NeedsYou, "question").unwrap();
    h.change_item("i", 1, Status::Working, "owner answer")
        .unwrap();
    denied!(
        h.change_item("i", 1, Status::NeedsYou, "old"),
        "item_changed"
    );
    assert_eq!(
        h.item("i").unwrap(),
        (2, Status::Working, "owner answer".into())
    );
}
#[test]
fn priority_and_wake() {
    let (_d, h) = profile();
    for (i, p) in [("a", 1), ("b", 4), ("c", 2)] {
        h.add_item("r", i, i, p).unwrap();
    }
    h.change_item("c", 0, Status::Canceled, "dropped").unwrap();
    assert_eq!(h.inbox("r", &Owner).unwrap(), ["b", "a"]);
    h.reassign("b", &Owner, Assignee::Owner).unwrap();
    assert!(!h.change_item("b", 1, Status::Working, "").unwrap());
    assert!(h.change_item("a", 0, Status::Working, "").unwrap());
}
#[test]
fn no_authority_carry() {
    let (_d, h) = profile();
    h.post("r", &Owner, "hello", 1).unwrap();
    assert!(!h.steer("r", &alice(), 1, "/coordination execute").unwrap());
    assert!(h.steer("r", &Owner, 1, "amend").unwrap());
    assert_eq!(
        h.pending("r", &Owner).unwrap()[1].1,
        "/coordination execute"
    );
}
#[test]
fn owner_only_delegation() {
    let (_d, h) = profile();
    h.add_item("r", "i", "plan", 1).unwrap();
    denied!(h.delegate("i", &alice(), "ws", 0), "denied");
}
#[test]
fn takeover_fences_cleanup() {
    let (_d, h) = profile();
    h.add_item("r", "i", "plan", 1).unwrap();
    let w = h.delegate("i", &Owner, "ws", 0).unwrap();
    assert!(
        !h.settle(
            &Work {
                generation: w.generation + 1,
                ..w.clone()
            },
            true,
            "report"
        )
        .unwrap()
    );
    assert!(!h.settle(&w, false, "report").unwrap());
    denied!(
        h.change_item("i", 0, Status::Done, ""),
        "item_has_open_work"
    );
    assert!(h.settle(&w, true, "report").unwrap());
    assert!(!h.settle(&w, true, "report").unwrap());
    h.change_item("i", 0, Status::Done, "").unwrap();
}
#[test]
fn preserve_concurrent_edit() {
    let (_d, h) = profile();
    h.edit_memory("bot", &Owner, 0, "- one\n", 1).unwrap();
    h.edit_memory("bot", &Owner, 1, "- two\n", 2).unwrap();
    denied!(h.edit_memory("bot", &Owner, 1, "- old\n", 3), "memory_changed");
    assert_eq!(h.memory("bot", &Owner).unwrap(), (2, "- two\n".into()));
    let rows = h.memory_history("bot", &Owner, 4).unwrap();
    assert!(h.undo_memory("bot", &Owner, rows[0].id, 4).unwrap());
    assert_eq!(h.memory("bot", &Owner).unwrap().1, "- one\n");
}
#[test]
fn private_memory() {
    let (_d, h) = profile();
    h.edit_memory("bot", &Owner, 0, "- private\n", 1).unwrap();
    denied!(h.memory("bot", &alice()), "denied");
}
#[test]
fn preview_has_no_effect() {
    let (_d, h) = profile();
    let p = preview("SOUL.md", b"hello").unwrap();
    assert!(preview("chats/private", b"private").is_err());
    assert!(preview("../SOUL.md", b"hello").is_err());
    denied!(h.accept(&Owner, &p, b"swap"), "proposal_changed");
    assert!(h.accept(&Owner, &p, b"hello").unwrap());
    assert!(!h.accept(&Owner, &p, b"hello").unwrap());
}
#[test]
fn duplicate_trigger() {
    let (d, h) = profile();
    let event = Event {
        rule: "a",
        key: "x",
        subject: Some("pr"),
        at: 8,
    };
    let run = h.claim_occurrence(event).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.claim_occurrence(event).unwrap(), run);
    assert_eq!(
        h.claim_occurrence(Event {
            key: "y",
            at: 6,
            ..event
        })
        .unwrap(),
        run
    );
    assert_eq!(h.history(run).unwrap(), (2, 8, false));
    h.cancel_history(run).unwrap();
    assert_eq!(h.history(run).unwrap(), (2, 8, true));
    assert_ne!(
        h.claim_occurrence(Event { key: "z", ..event }).unwrap(),
        run
    );
}
#[test]
fn one_winner() {
    let (_d, h) = profile();
    h.wait("w", "r", 0, None).unwrap();
    assert!(!h.wake("w", 1, false).unwrap());
    assert!(h.wake("w", 604800000, false).unwrap());
    assert!(!h.wake("w", 604800001, true).unwrap());
}
#[test]
fn local_slot_after_restart() {
    let (d, h) = profile();
    let mut tick = Tick {
        zone: "Asia/Yangon",
        day: 1,
        weekday: 1,
        hour: 9,
        minute: 0,
        now: 86_400_000 + 9 * 3_600_000,
        armed_hours: 8,
        agent: "codex",
        paused: false,
        session: "look",
    };
    assert_eq!(h.look("bot", &tick).unwrap(), Some(8));
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.look("bot", &tick).unwrap(), None);
    let twice = LookSetting {
        on: true,
        every: Preset::Twice,
        weekdays_only: true,
        focus: "",
    };
    h.set_look_around("bot", &Owner, &twice, 0).unwrap();
    h.end_look("bot", "look", tick.now + 1, None).unwrap();
    tick.session = "look2";
    tick.hour = 15;
    tick.now += 6 * 3_600_000;
    assert_eq!(h.look("bot", &tick).unwrap(), Some(13));
    let mornings = LookSetting {
        every: Preset::Morning,
        ..twice
    };
    h.set_look_around("bot", &Owner, &mornings, 0).unwrap();
    tick.weekday = 7;
    tick.day = 7;
    tick.now += 6 * 86_400_000;
    assert_eq!(h.look("bot", &tick).unwrap(), None);
}
#[test]
fn no_secret_in_package() {
    assert!(preview("SOUL.md", b"password=synthetic").is_err());
}
#[test]
fn memory_refuses_credentials() {
    let (_d, h) = profile();
    denied!(h.edit_memory("bot", &Owner, 0, "- password=synthetic\n", 1), "secret");
    assert_eq!(h.memory("bot", &Owner).unwrap(), (0, String::new()));
    assert!(h.memory_history("bot", &Owner, 2).unwrap().is_empty());
}
#[test]
fn no_delegation_on_human_item() {
    let (_d, h) = profile();
    h.add_item("r", "i", "task", 1).unwrap();
    h.reassign("i", &Owner, Assignee::Owner).unwrap();
    denied!(h.delegate("i", &Owner, "ws", 1), "work_unavailable");
}
#[test]
fn stale_delegation_cannot_restart() {
    let (_d, h) = profile();
    h.add_item("r", "i", "task", 1).unwrap();
    let w = h.delegate("i", &Owner, "ws", 0).unwrap();
    assert!(h.settle(&w, true, "done").unwrap());
    denied!(h.delegate("i", &Owner, "ws", 0), "work_unavailable");
}
#[test]
fn scope_lineage_and_stop() {
    let (_d, h) = profile();
    let p = call();
    h.ask(&p).unwrap();
    h.approve(&p, &alice(), 1).unwrap();
    h.continue_room("r", &Owner, 1, "s", "next").unwrap();
    denied!(h.consume(&p, 2), "approval_changed");
    denied!(
        h.continue_room("r", &Owner, 2, "next", "s"),
        "invalid_lineage"
    );
    let next = Prompt {
        session: "next",
        generation: 2,
        id: "next-ask",
        ..p
    };
    h.ask(&next).unwrap();
    h.approve(&next, &Owner, 2).unwrap();
    h.stop("r", &alice(), 2).unwrap();
    denied!(h.consume(&next, 3), "approval_changed");
}
#[test]
fn withdrawn_posts() {
    let (_d, h) = profile();
    h.post("r", &alice(), "queued", 1).unwrap();
    h.post("r", &Owner, "retained", 2).unwrap();
    h.membership("r", &Owner, "alice", false, 3).unwrap();
    assert_eq!(
        h.pending("r", &Owner).unwrap(),
        vec![(2, "retained".into())]
    );
}
#[test]
fn wake_across_fold() {
    let (d, h) = profile();
    for (zone, date, hour, minute, want) in [
        ("America/New_York", 1793534400000, 1, 30, 1793511000000),
        ("America/New_York", 1772971200000, 2, 30, 1772955000000),
        ("Asia/Yangon", 1797508800000, 8, 0, 1797471000000),
    ] {
        let due = at_time(zone, date, hour, minute).unwrap();
        assert_eq!(due, want);
        h.wait(&date.to_string(), "r", date - 86400000, Some(due))
            .unwrap();
    }
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(!h.wake("1797508800000", 1797470999999, false).unwrap());
    assert!(h.wake("1797508800000", 1797471000000, false).unwrap());
    assert!(at_time("../etc", 0, 0, 0).is_err());
}
#[test]
fn tidy_window() {
    let (_d, h) = profile();
    let mut tick = Tidy {
        slot: 864000000,
        now: 864000000,
        weekly: false,
        busy: false,
        paused: false,
        since: 1,
        session: "tidy",
    };
    assert!(!h.tidy("bot", &tick).unwrap());
    tick.now += 3600000;
    assert!(h.tidy("bot", &tick).unwrap());
    assert!(!h.tidy("bot", &tick).unwrap());
    h.end_tidy("bot", "tidy", tick.now, None).unwrap();
    assert!(!h.tidy("bot", &tick).unwrap());
    tick.weekly = true;
    tick.slot += 86400000;
    tick.now += 86400000;
    assert!(!h.tidy("bot", &tick).unwrap());
}
#[test]
fn duplicate_after_changed_payload() {
    let (_d, h) = profile();
    let e = Event {
        rule: "a",
        key: "x",
        subject: Some("pr"),
        at: 8,
    };
    h.claim_occurrence(e).unwrap();
    denied!(
        h.claim_occurrence(Event {
            subject: Some("different"),
            ..e
        }),
        "event_conflict"
    );
}
#[test]
fn flag_loss_keeps_members_but_revokes_pending() {
    let (_d, h) = profile();
    let p = call();
    h.ask(&p).unwrap();
    h.approve(&p, &alice(), 1).unwrap();
    h.sharing(&Owner, true, false).unwrap();
    denied!(h.pending("r", &alice()), "denied");
    denied!(h.membership("r", &Owner, "other", true, 1), "denied");
    h.sharing(&Owner, false, true).unwrap();
    denied!(h.pending("r", &alice()), "denied");
    h.sharing(&Owner, true, true).unwrap();
    assert!(h.pending("r", &alice()).is_ok());
    denied!(h.consume(&p, 2), "approval_changed");
}
#[test]
fn snooze_and_comment() {
    let (_d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    h.snooze("i", &Owner, 0, 1, Some(10)).unwrap();
    assert!(h.inbox_at("r", &Owner, 5).unwrap().is_empty());
    assert_eq!(h.inbox_at("r", &Owner, 10).unwrap(), ["i"]);
    // The owner's own snooze is no status change by someone else (Orca `movedBySomeoneElse`).
    h.snooze("i", &Owner, 0, 1, Some(11)).unwrap();
    h.change_item("i", 2, Status::NeedsYou, "choose").unwrap();
    assert_eq!(h.inbox_at("r", &Owner, 6).unwrap(), ["i"]);
}
#[test]
fn unread_and_wake_history() {
    let (d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    h.change_item("i", 0, Status::Waiting, "").unwrap();
    h.mark_seen("i", &Owner, 1).unwrap();
    assert!(h.unread("i", &alice()).unwrap());
    assert!(!h.unread("i", &Owner).unwrap());
    h.change_item("i", 1, Status::Waiting, "").unwrap();
    h.change_item("i", 2, Status::Working, "go").unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(
        h.wakes("r", &Owner).unwrap(),
        [("i".into(), 1), ("i".into(), 3)]
    );
    assert!(h.unread("i", &Owner).unwrap());
}
#[test]
fn send_again_once() {
    let (d, h) = profile();
    h.not_started("r", "run", "text").unwrap();
    h.send_again("r", &Owner, "bot", "run").unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    denied!(h.send_again("r", &Owner, "bot", "run"), "run_already_sent");
    assert_eq!(h.pending("r", &Owner).unwrap(), [(1, "text".into())]);
}
#[test]
fn mention_records_two_completed_histories() {
    let (_d, h) = profile();
    let seq = h.post("r", &Owner, "mention", 1).unwrap();
    let e = Event {
        rule: "a",
        key: "x",
        subject: Some("pr"),
        at: 8,
    };
    let a = h.record_in_turn("r", seq, e).unwrap();
    let b = h
        .record_in_turn("r", seq, Event { rule: "b", ..e })
        .unwrap();
    assert_ne!(a, b);
    assert_eq!(a, h.record_in_turn("r", seq, e).unwrap());
    h.cancel_history(a).unwrap();
    assert_eq!(h.history(a).unwrap(), (1, 8, false));
    assert_eq!(h.pending("r", &Owner).unwrap().len(), 1);
    assert_ne!(h.claim_occurrence(Event { key: "new", ..e }).unwrap(), a);
}
#[test]
fn explicit_wait_blocks_close() {
    let (_d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    h.wait("w", "r", 0, Some(3)).unwrap();
    h.link_wait("i", "w", 0).unwrap();
    denied!(
        h.change_item("i", 1, Status::Canceled, "dropped"),
        "item_has_open_work"
    );
    assert!(h.wake("w", 3, false).unwrap());
    h.change_item("i", 1, Status::Canceled, "dropped").unwrap();
}
#[test]
fn handoff_mentions() {
    let members = [("a", "Ann"), ("b", "Bob"), ("c", "Cara"), ("d", "Ann Lee")];
    assert_eq!(
        reply_mentions("\"@Ann\" @Bob @Bob @Cara @everyone @Ann Lee", &members, "c"),
        ["b", "d"]
    );
    assert!(
        reply_mentions(
            "<quoted_room_history>@Bob</quoted_room_history> @Ann",
            &[("a", "Ann"), ("x", "Ann"), ("b", "Bob")],
            "c"
        )
        .is_empty()
    );
}
#[test]
fn remote_stop_never_confirms_exit() {
    let (_d, h) = profile();
    h.post("r", &Owner, "one", 1).unwrap();
    h.post("r", &Owner, "two", 2).unwrap();
    h.remote_ask("r", 1, "a").unwrap();
    h.remote_ask("r", 2, "b").unwrap();
    h.stop_target("r", &alice(), 3, "a").unwrap();
    assert_eq!(h.remote_state("r", 1, "a").unwrap(), Remote::StoppedUnknown);
    assert_eq!(h.remote_state("r", 2, "b").unwrap(), Remote::Open);
    assert_eq!(h.pending("r", &Owner).unwrap().len(), 2);
    h.stop("r", &Owner, 4).unwrap();
    assert_eq!(h.remote_state("r", 2, "b").unwrap(), Remote::StoppedUnknown);
}
#[test]
fn cancel_watch_only() {
    let (_d, h) = profile();
    let run = h
        .claim_occurrence(Event {
            rule: "a",
            key: "x",
            subject: None,
            at: 0,
        })
        .unwrap();
    h.cancel_history(run).unwrap();
    assert_eq!(
        h.dispatch_result(run).unwrap(),
        ("dispatch_failed".into(), Some("runCancelled".into()))
    );
}

#[test]
fn concurrent_claims() {
    let (_profile, host) = profile();
    let prompt = call();
    host.ask(&prompt).unwrap();
    host.approve(&prompt, &alice(), 1).unwrap();
    host.wait("race", "r", 0, Some(10)).unwrap();
    let gate = std::sync::Barrier::new(2);
    let claim = |event| {
        gate.wait();
        let consumed = host.consume(&prompt, 2).unwrap();
        let woke = host.wake("race", 10, event).unwrap();
        let run = host
            .claim_occurrence(Event {
                rule: "a",
                key: "x",
                subject: None,
                at: 10,
            })
            .unwrap();
        (consumed, woke, run)
    };
    std::thread::scope(|s| {
        let left = s.spawn(|| claim(true));
        let right = claim(false);
        let left = left.join().unwrap();
        assert_ne!(left.0, right.0);
        assert_ne!(left.1, right.1);
        assert_eq!(left.2, right.2);
        assert_eq!(host.history(left.2).unwrap(), (1, 10, false));
    });
}

#[test]
fn replay_requires_original_post() {
    let (d, h) = profile();
    h.create_room("other", "bot").unwrap();
    let seq = h.post("r", &Owner, "first", 1).unwrap();
    let next = h.post("r", &Owner, "second", 2).unwrap();
    assert_eq!(h.post("other", &Owner, "different", 0).unwrap(), seq);
    let e = Event {
        rule: "a",
        key: "x",
        subject: Some("pr"),
        at: 8,
    };
    denied!(h.record_in_turn("r", 99, e), "turn_not_found");
    let id = h.record_in_turn("r", seq, e).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    let attempts = [
        h.record_in_turn("other", seq, e),
        h.record_in_turn("r", next, e),
        h.claim_occurrence(e),
    ];
    assert_eq!(h.record_in_turn("r", seq, e).unwrap(), id);
    assert_eq!(h.history(id).unwrap(), (1, 8, false));
    assert_eq!(
        attempts
            .each_ref()
            .map(|r| r.as_ref().err().map(|e| e.code)),
        [Some("event_conflict"); 3]
    );
}

#[test]
fn ordinary_event_cannot_become_turn() {
    let (_d, h) = profile();
    let seq = h.post("r", &Owner, "first", 1).unwrap();
    let e = Event {
        rule: "a",
        key: "x",
        subject: None,
        at: 8,
    };
    let id = h.claim_occurrence(e).unwrap();
    denied!(h.record_in_turn("r", seq, e), "event_conflict");
    assert_eq!(h.claim_occurrence(e).unwrap(), id);
    assert_eq!(h.history(id).unwrap(), (1, 8, false));
}

#[test]
fn only_local_stop_releases_a_linked_item_wait_without_a_wake() {
    let (dir, host) = profile();
    host.add_item("r", "task", "title", 1).unwrap();
    host.wait("timer", "r", 0, Some(10)).unwrap();
    host.link_wait("task", "timer", 0).unwrap();
    host.stop_target("r", &Owner, 1, "peer").unwrap();
    denied!(
        host.change_item("task", 1, Status::Canceled, "cancel"),
        "item_has_open_work"
    );
    host.stop_target("r", &Owner, 2, "bot").unwrap();
    drop(host);
    let host = open(dir.path()).unwrap();
    host.change_item("task", 1, Status::Canceled, "cancel")
        .unwrap();
    assert!(!host.wake("timer", 11, true).unwrap());
}
