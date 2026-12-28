//! Host regressions for Orca groups and scheduling.
use super::*;
use waing_bots_host::groups::Remote;
use waing_bots_host::runs::*;
use waing_bots_host::turns::Audience::Owner;

const DAY: i64 = 86_400_000;

/// 04.11, Orca `bot-group-stop.ts` (`roomMessages(groupId, threadId, 40)`): Stop marks
/// unanswered remote asks only in the latest 40 messages. Current behaviour, pinned.
#[test]
fn stop_marks_remote_asks_only_in_the_latest_forty() {
    let (_d, h) = profile();
    for rev in 1..=41 {
        h.post("r", &Owner, "m", rev).unwrap();
    }
    h.remote_ask("r", 1, "far").unwrap();
    h.remote_ask("r", 2, "near").unwrap();
    h.stop("r", &Owner, 42).unwrap();
    assert_eq!(h.remote_state("r", 1, "far").unwrap(), Remote::Open);
    assert_eq!(h.remote_state("r", 2, "near").unwrap(), Remote::StoppedUnknown);
}

/// 06.11, Orca `bot-run-background-work-watch.test.ts:311`: a watch whose child work clears just
/// before it waits settles once, with the child's words. Current behaviour, pinned.
#[test]
fn background_watch_settles_when_child_work_clears() {
    let event = Observation {
        session: "h",
        message: "m",
        fingerprint: "f",
        turn: 5,
        state: State::Success,
        prose: "first",
        ..Default::default()
    };
    let child = |state| WakeTurn { origin: 5, state, prose: "child", steered: false };
    let mut w = Watch::new("h", "m", "f");
    let mut hooks = Hooks::default();
    assert_eq!(w.background(event, &[child(State::Running)], false, false, &mut hooks), None);
    assert_eq!(
        w.background(event, &[child(State::Success)], false, false, &mut hooks),
        Some(End::Success("child"))
    );
    assert_eq!(w.background(event, &[child(State::Success)], false, false, &mut hooks), None);
    assert_eq!(hooks.records, [("h", 5, End::Success("child"))]);
}

/// 04.09, Orca `bot-group-stop.ts:14` `stopping(member)`: stopping one local member cuts off that
/// member's queue.
#[test]
fn stop_one_local_member_cuts_its_queue() {
    let (_d, h) = profile();
    h.post("r", &Owner, "one", 1).unwrap();
    h.post("r", &Owner, "two", 2).unwrap();
    h.stop_target("r", &Owner, 3, "bot").unwrap();
    assert!(h.pending("r", &Owner).unwrap().is_empty());
}

/// Always-fix, Stop means stop: a wait the bot set before Stop does not wake it after Stop.
/// Stricter than Orca, whose group Stop leaves waits alone (`bot-group-stop.ts`).
#[test]
fn wait_set_before_stop_never_wakes_after_it() {
    let (d, h) = profile();
    h.wait("w", "r", 0, Some(10)).unwrap();
    h.stop("r", &Owner, 1).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(!h.wake("w", 20, false).unwrap());
}

/// 19.03, Orca 3036a454 src/shared/automation-once.ts:15,233-244.
/// The spread test at line 375 uses 30 days as an accepted example.
#[test]
fn explicit_wait_deadline_matches_orca_once_range() {
    let (_d, h) = profile();
    h.wait("example", "r", 0, Some(30 * DAY)).unwrap();
    h.wait("beyond", "r", 0, Some(30 * DAY + 1)).unwrap();
    h.wait("limit", "r", 0, Some(360 * DAY)).unwrap();
    denied!(
        h.wait("late", "r", 0, Some(360 * DAY + 1)),
        "invalid_argument"
    );
}

#[test]
fn explicit_wait_must_follow_creation() {
    let (_dir, host) = profile();
    for due in [9, 10] {
        denied!(host.wait("wait", "r", 10, Some(due)), "invalid_argument");
    }
    host.wait("wait", "r", 10, Some(11)).unwrap();
    assert!(!host.wake("wait", 10, false).unwrap());
    assert!(host.wake("wait", 11, false).unwrap());
}

/// 04.01, Orca bot-group-store.ts:174 and bot-homes.ts manual order.
#[test]
fn sidebar_order_persists_apart_from_room_order() {
    let (dir, h) = profile();
    h.create_room("second", "bot").unwrap();
    h.create_room("foreign", "other").unwrap();
    let list = |h: &waing_bots_host::Host| h.room_sidebar("bot", &Owner).unwrap();
    assert_eq!(list(&h), [("second".into(), None), ("r".into(), None)]);
    assert_eq!(h.post("r", &Owner, "one", 1).unwrap(), 1);
    h.set_room_sidebar_order("bot", "r", &Owner, 9).unwrap();
    h.set_room_sidebar_order("bot", "second", &Owner, 9)
        .unwrap();
    assert_eq!(list(&h)[0].0, "second");
    h.set_room_sidebar_order("bot", "r", &Owner, 0).unwrap();
    h.membership("r", &Owner, "alice", false, 2).unwrap();
    h.create_room("new", "bot").unwrap();
    drop(h);
    let h = open(dir.path()).unwrap();
    assert_eq!(h.post("r", &Owner, "two", 3).unwrap(), 2);
    assert_eq!(
        list(&h),
        [
            ("new".into(), None),
            ("r".into(), Some(0)),
            ("second".into(), Some(9))
        ]
    );
}

#[test]
fn sidebar_order_requires_a_local_owner_and_valid_position() {
    let (_dir, h) = profile();
    denied!(h.room_sidebar("bot", &alice()), "denied");
    denied!(h.set_room_sidebar_order("bot", "r", &alice(), 0), "denied");
    denied!(h.set_room_sidebar_order("other", "r", &Owner, 0), "denied");
    denied!(
        h.set_room_sidebar_order("bot", "missing", &Owner, 0),
        "denied"
    );
    for position in [-1, 1_i64 << 53] {
        denied!(
            h.set_room_sidebar_order("bot", "r", &Owner, position),
            "invalid_argument"
        );
    }
    assert_eq!(h.room_sidebar("bot", &Owner).unwrap(), [("r".into(), None)]);
}
/// 04.03, Orca bot-group-mentions.test.ts:79. Both membership and the bot must exist.
#[test]
fn draft_mention_of_departed_member_falls_back() {
    use waing_bots_host::groups::quoted_reply_draft;
    let roster = [("a", "Alice"), ("b", "Bob")];
    for (room, bots) in [(&["b"][..], &roster[..]), (&["a", "b"][..], &roster[1..])] {
        assert_eq!(
            quoted_reply_draft("a", "why?", room, bots, &[]).as_deref(),
            Some("why?")
        );
    }
}

/// 04.04, Orca bot-group-mentions.test.ts:85. Reparse after prefixing.
#[test]
fn draft_start_that_renames_a_member_is_refused() {
    use waing_bots_host::groups::quoted_reply_draft;
    let room = ["a", "ab", "b"];
    let roster = [("a", "Alice"), ("ab", "Alice Bot"), ("b", "Bob")];
    let quote = |draft| quoted_reply_draft("a", draft, &room, &roster, &[]);
    assert_eq!(quote("Bot, are you there?"), None);
    assert_eq!(quote("> @Bob"), None);
    assert_eq!(quote("[Image](orca-image:id)Bot!"), None);
    assert_eq!(
        quote("are you there?").as_deref(),
        Some("@Alice are you there?")
    );
    assert_eq!(quote("Bot.build").as_deref(), Some("@Alice Bot.build"));
    assert_eq!(
        quoted_reply_draft("a", "Bot!", &["a"], &roster, &[("peer/b", "Alice Bot")]),
        None
    );
    assert_eq!(
        quoted_reply_draft("a", "hi", &room, &roster, &[("peer/c", "ALICE")]),
        None
    );
    for draft in [
        "@Bob why?",
        "ask @Bob.",
        "@everyone hi",
        "@missing hi",
        "why @bob?",
    ] {
        assert_eq!(quote(draft).as_deref(), Some(draft));
    }
    for draft in [
        "@Bo",
        "x@Bob",
        "ask @unknown please",
        "`@Bob`",
        "note\n> @Bob",
        "“@Bob”",
        "@'/a @Bob'",
        "@~/src/@Bob",
        "~~~
@Bob
~~~",
    ] {
        assert_eq!(quote(draft), Some(format!("@Alice {draft}")));
    }
}
/// 04.15 correction per bot-group-remote-answers.ts and bot-group-stop.ts.
/// Stop records uncertainty. The first actual answer can replace a notice.
#[test]
fn late_remote_answer_replaces_notice_once_without_reopening_the_turn() {
    use waing_bots_host::groups::RoomMail;
    let (dir, h) = profile();
    h.post("r", &Owner, "one", 1).unwrap();
    h.ask_remote_member("r", 1, "mac", "bob", "question")
        .unwrap();
    h.stop("r", &Owner, 2).unwrap();
    let key = "remote:mac:bob";
    assert_eq!(h.remote_state("r", 1, key).unwrap(), Remote::StoppedUnknown);
    let notice = RoomMail {
        home: true,
        local_party: "bot-group-room:r",
        to: "bot-group-room:r",
        environment: "mac",
        thread: "question",
        payload: None,
        body: "no response",
    };
    assert!(h.collect_room_mail(notice).unwrap());
    assert_eq!(h.remote_state("r", 1, key).unwrap(), Remote::Notice);
    drop(h);
    let h = open(dir.path()).unwrap();
    let text = format!("{}🦀", "z".repeat(63999));
    let answer = RoomMail {
        payload: Some(r#"{"requestId":"question","botAnswer":{}}"#),
        body: &text,
        ..notice
    };
    assert!(h.collect_room_mail(answer).unwrap());
    assert!(
        !h.collect_room_mail(RoomMail {
            body: "duplicate",
            ..answer
        })
        .unwrap()
    );
    assert!(!h.collect_room_mail(notice).unwrap());
    assert_eq!(h.remote_state("r", 1, key).unwrap(), Remote::Answered);
    assert!(h.pending("r", &Owner).unwrap().is_empty());
    assert_eq!(h.post("r", &Owner, "two", 3).unwrap(), 2);
    drop(h);
    let h = open(dir.path()).unwrap();
    assert_eq!(
        h.room_answer("r", 1, key, &Owner).unwrap(),
        Some(("z".repeat(63999), true))
    );
}

#[test]
fn only_matching_home_mail_can_answer_a_remote_question() {
    use waing_bots_host::groups::RoomMail;
    let (_dir, h) = profile();
    h.post("r", &Owner, "one", 1).unwrap();
    h.ask_remote_member("r", 1, "mac", "bob", "q").unwrap();
    assert!(h.ask_remote_member("r", 1, "mac", "eve", "q").is_err());
    assert!(
        h.ask_remote_member("r", 2, "mac", "bob", "missing")
            .is_err()
    );
    let key = "remote:mac:bob";
    let answer = RoomMail {
        home: true,
        local_party: "bot-group-room:r",
        to: "bot-group-room:r",
        environment: "mac",
        thread: "q",
        payload: Some(r#"{"requestId":"q","botAnswer":true}"#),
        body: "yes",
    };
    for wrong in [
        RoomMail {
            home: false,
            ..answer
        },
        RoomMail {
            local_party: "bot-group-room:b",
            ..answer
        },
        RoomMail {
            to: "bot-group-room:b",
            ..answer
        },
        RoomMail {
            thread: "other",
            ..answer
        },
        RoomMail {
            environment: "linux",
            ..answer
        },
    ] {
        assert!(!h.collect_room_mail(wrong).unwrap());
    }
    assert_eq!(h.remote_state("r", 1, key).unwrap(), Remote::Open);
    let malformed = RoomMail {
        payload: Some(r#"{"requestId":"another","botAnswer":true}"#),
        ..answer
    };
    assert!(h.collect_room_mail(malformed).unwrap());
    h.stop("r", &Owner, 2).unwrap();
    assert_eq!(h.remote_state("r", 1, key).unwrap(), Remote::Notice);
    assert!(h.room_answer("r", 1, key, &Owner).unwrap().is_none());
    assert!(h.collect_room_mail(answer).unwrap());
    assert_eq!(
        h.room_answer("r", 1, key, &Owner).unwrap(),
        Some(("yes".into(), false))
    );
    h.membership("r", &Owner, "alice", false, 3).unwrap();
    denied!(h.room_answer("r", 1, key, &alice()), "denied");
}
fn thread_sdk(dir: &std::path::Path) -> waing_core::Sdk {
    waing_core::Sdk::persistent(
        dir,
        waing_core::Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap()
}

/// 04.16. bot-group-membership.ts, bot-group-thread-rename.ts.
#[test]
fn threads_create_rename_and_own_membership() {
    let (dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let one = h.create_thread("r", &Owner, &sdk, 10).unwrap();
    let two = h.create_thread("r", &Owner, &sdk, 11).unwrap();
    assert_ne!(one.id, two.id);
    assert_eq!(one.members[0].bot, "bot");
    assert_ne!(one.members[0].session, two.members[0].session);
    assert!(one.title.is_none());
    h.rename_thread("r", &one.id, &Owner, "  Release\n notes ")
        .unwrap();
    h.post_thread("r", &one.id, &Owner, "first", 1).unwrap();
    h.post_thread("r", &two.id, &Owner, "Second  thread", 2)
        .unwrap();
    assert_eq!(h.post("r", &Owner, "main", 3).unwrap(), 1);
    assert_eq!(h.pending("r", &Owner).unwrap(), [(1, "main".to_owned())]);
    drop(sdk);
    drop(h);
    let h = open(dir.path()).unwrap();
    let sdk = thread_sdk(core.path());
    let saved = h.group_threads("r", &Owner).unwrap();
    assert_eq!(saved.len(), 2);
    assert_eq!(saved[0].members, one.members);
    assert_eq!(saved[0].title.as_deref(), Some("Release notes"));
    assert_eq!(saved[1].title.as_deref(), Some("Second thread"));
    assert_eq!(saved[1].created_at, 11);
    for t in saved {
        sdk.owner()
            .session(waing_core::SessionSpec::Resume(
                t.members[0].session.clone(),
            ))
            .unwrap();
    }
}

#[test]
fn thread_commands_require_the_owner_and_the_current_room() {
    let (_dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    denied!(h.create_thread("r", &alice(), &sdk, 10), "denied");
    let thread = h.create_thread("r", &Owner, &sdk, 10).unwrap().id;
    h.create_room("other", "bot").unwrap();
    denied!(h.group_threads("r", &alice()), "denied");
    denied!(h.rename_thread("r", &thread, &alice(), "no"), "denied");
    denied!(
        h.rename_thread("r", &thread, &Owner, "  \n "),
        "invalid_argument"
    );
    denied!(
        h.rename_thread("other", &thread, &Owner, "no"),
        "thread_missing"
    );
    denied!(
        h.post_thread("other", &thread, &Owner, "no", 0),
        "thread_missing"
    );
    denied!(h.post_thread("r", &thread, &alice(), "no", 1), "denied");
    h.rename_thread("r", &thread, &Owner, &format!("{}🦀", "x".repeat(79)))
        .unwrap();
    assert_eq!(
        h.group_threads("r", &Owner).unwrap()[0].title,
        Some("x".repeat(79))
    );
    h.membership("r", &Owner, "alice", false, 1).unwrap();
    denied!(
        h.post_thread("r", &thread, &Owner, "stale", 1),
        "room_changed"
    );
    h.set_team_blocked(true).unwrap();
    assert!(h.group_threads("r", &Owner).is_err());
}

/// 19.04. Orca automation-trigger-runs.ts selects by occurrence time,
/// including events folded into an earlier run.
#[test]
fn manual_run_reuses_latest_event() {
    use waing_bots_host::schedules::{Admission, Event, Rule};
    let (dir, h) = profile();
    h.save_rule(
        &Rule {
            id: "review",
            schedule: None,
            zone: None,
            grace: DAY,
            enabled: true,
        },
        0,
    )
    .unwrap();
    let event = |key, subject, at| Event {
        rule: "review",
        key,
        subject: Some(subject),
        at,
    };
    let Admission::Launch(first) = h.admit_event(event("one", "issue", 10), 10).unwrap() else {
        panic!()
    };
    assert_eq!(
        h.admit_event(event("latest", "issue", 30), 30).unwrap(),
        Admission::Joined(first)
    );
    assert!(matches!(
        h.admit_event(event("late", "other", 20), 31).unwrap(),
        Admission::Launch(_)
    ));
    let Admission::Launch(manual) = h.run_now("review", "now", 32).unwrap() else {
        panic!()
    };
    assert_ne!(first, manual);
    let source = h.manual_event(manual).unwrap().unwrap();
    assert_eq!(
        (source.key.as_str(), source.subject.as_deref(), source.at),
        ("latest", Some("issue"), 30)
    );
    assert_eq!(
        h.admit_event(event("latest", "issue", 30), 33).unwrap(),
        Admission::Known(first)
    );
    assert_eq!(
        h.admit_event(event("new", "issue", 34), 34).unwrap(),
        Admission::Joined(first)
    );
    assert!(h.scheduled_reply(manual).unwrap().is_none());
    assert!(h.finish_history(manual, None).unwrap());
    drop(h);
    let h = open(dir.path()).unwrap();
    assert_eq!(
        h.run_now("review", "now", 35).unwrap(),
        Admission::Known(manual)
    );
    assert_eq!(h.manual_event(manual).unwrap().unwrap(), source);
    let Admission::Launch(again) = h.run_now("review", "again", 36).unwrap() else {
        panic!()
    };
    assert_eq!(h.manual_event(again).unwrap().unwrap().key, "new");
}

#[test]
fn local_stop_only_retires_current_work_in_its_room() {
    let (dir, host) = profile();
    host.create_room("other", "bot").unwrap();
    host.wait("other", "other", 0, Some(10)).unwrap();
    host.wait("before", "r", 0, Some(10)).unwrap();
    host.wait("remote", "r", 0, Some(10)).unwrap();
    host.post("r", &Owner, "old", 1).unwrap();
    host.remote_ask("r", 1, "peer").unwrap();
    host.stop_target("r", &Owner, 2, "another-peer").unwrap();
    assert!(host.wake("remote", 1, true).unwrap());
    denied!(host.stop_target("r", &Owner, 2, "bot"), "room_changed");
    assert_eq!(host.pending("r", &Owner).unwrap().len(), 1);
    assert_eq!(host.stop_target("r", &Owner, 3, "bot").unwrap(), 1);
    host.post("r", &Owner, "new", 4).unwrap();
    host.wait("after", "r", 2, Some(10)).unwrap();
    drop(host);
    let host = open(dir.path()).unwrap();
    assert!(!host.wake("before", 3, true).unwrap());
    assert!(!host.wake("before", 11, false).unwrap());
    assert!(host.wake("after", 11, false).unwrap());
    assert!(host.wake("other", 11, false).unwrap());
    assert_eq!(host.remote_state("r", 1, "peer").unwrap(), Remote::Open);
    assert_eq!(host.pending("r", &Owner).unwrap(), [(2, "new".into())]);
}

#[test]
fn wait_limit_is_relative_and_rejection_leaves_the_id_available() {
    let (_dir, host) = profile();
    let start = 100 * DAY;
    denied!(
        host.wait("later", "r", start, Some(start + 360 * DAY + 1)),
        "invalid_argument"
    );
    host.wait("later", "r", start, Some(start + 360 * DAY))
        .unwrap();
    host.wait("last", "r", i64::MAX - 1, Some(i64::MAX))
        .unwrap();
    assert!(host.wake("last", i64::MAX, false).unwrap());
}

#[test]
fn draft_matches_unicode_names_and_masks_file_references_first() {
    use waing_bots_host::groups::quoted_reply_draft;
    let room = ["a", "k"];
    let bots = [("a", "Alice"), ("k", "Kai")];
    let quote = |draft| quoted_reply_draft("a", draft, &room, &bots, &[]);
    assert_eq!(quote("@Kai hi").as_deref(), Some("@Kai hi"));
    assert_eq!(
        quote("say \" @\"/docs @Alice\""),
        Some("@Alice say \" @\"/docs @Alice\"".into())
    );
    assert_eq!(quote("`code` > @Alice"), Some("`code` > @Alice".into()));
}

#[test]
fn draft_preserves_addresses_at_ecmascript_boundaries() {
    use waing_bots_host::groups::quoted_reply_draft;
    for draft in [
        "@Bob\u{feff}hello",
        "की@Bob",
        "note\n> quoted\r@Bob",
        "note\n> quoted\u{2028}@Bob",
        "note\n> quoted\u{2029}@Bob",
        "note\r> quoted\n@Bob",
    ] {
        assert_eq!(
            quoted_reply_draft(
                "a",
                draft,
                &["a", "b"],
                &[("a", "Alice"), ("b", "Bob")],
                &[]
            )
            .as_deref(),
            Some(draft)
        );
    }
}

use waing_bots_host::groups::ThreadState;
use std::sync::atomic::{AtomicBool, Ordering};
use waing_core::runtime::{Driver, LocalModel, Model, Tools};

struct NoTools;
impl Tools for NoTools {
    fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
        Err("none".into())
    }
    fn execute(&self, _: &serde_json::Value, _: &AtomicBool) -> waing_core::r#loop::ToolResult {
        panic!("unexpected effect")
    }
}

/// 04.10. Parent and sibling turns are independent of a thread cutoff.
#[test]
fn stop_one_thread_leaves_siblings_running() {
    let (_dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let left = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    let right = h.create_thread("r", &Owner, &sdk, 2).unwrap().id;
    h.post("r", &Owner, "main", 1).unwrap();
    h.post_thread("r", &left, &Owner, "left", 2).unwrap();
    h.post_thread("r", &right, &Owner, "right", 3).unwrap();
    denied!(h.stop_thread("r", &left, &alice(), &sdk, 4), "denied");
    denied!(h.stop_thread("r", &left, &Owner, &sdk, 3), "room_changed");
    h.stop_thread("r", &left, &Owner, &sdk, 4).unwrap();
    assert_eq!(h.pending("r", &Owner).unwrap().len(), 1);
    assert_eq!(
        h.thread_cards("r", &left, &Owner).unwrap()[0].state,
        ThreadState::Stopped
    );
    assert_eq!(
        h.thread_cards("r", &right, &Owner).unwrap()[0].state,
        ThreadState::Waiting
    );
    let driver = Driver::new(&LocalModel, &NoTools);
    assert!(
        h.run_thread("r", &left, &Owner, &sdk, &driver)
            .unwrap()
            .is_none()
    );
    assert!(
        h.run_thread("r", &right, &Owner, &sdk, &driver)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        h.thread_cards("r", &right, &Owner).unwrap()[0].state,
        ThreadState::Completed
    );
    h.post_thread("r", &left, &Owner, "later", 5).unwrap();
    assert!(
        h.run_thread("r", &left, &Owner, &sdk, &driver)
            .unwrap()
            .is_some()
    );
    assert_eq!(
        h.thread_cards("r", &left, &Owner).unwrap()[1].state,
        ThreadState::Completed
    );
}

/// 04.14. Return the card without claiming its operation, including after restart.
#[test]
fn stop_returns_queued_cards_as_stopped() {
    let (dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let thread = h.create_thread("r", &Owner, &sdk, 1).unwrap();
    h.post_thread("r", &thread.id, &Owner, "keep my words", 1)
        .unwrap();
    h.stop_thread("r", &thread.id, &Owner, &sdk, 2).unwrap();
    drop(h);
    let h = open(dir.path()).unwrap();
    let cards = h.thread_cards("r", &thread.id, &Owner).unwrap();
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0].body, "keep my words");
    assert_eq!(cards[0].state, ThreadState::Stopped);
    assert!(!cards[0].started);
    let handle = sdk
        .owner()
        .session(waing_core::SessionSpec::Resume(
            thread.members[0].session.clone(),
        ))
        .unwrap();
    assert_eq!(
        handle.lookup(cards[0].operation.clone()).unwrap(),
        waing_core::OperationState::Absent
    );
    assert!(
        h.run_thread(
            "r",
            &thread.id,
            &Owner,
            &sdk,
            &Driver::new(&LocalModel, &NoTools)
        )
        .unwrap()
        .is_none()
    );
}

/// 04.13. Exercise the actual Core cancellation signal inside a model call.
#[test]
fn stop_cancels_the_stopped_members_sessions() {
    struct Running(std::sync::mpsc::Sender<()>);
    impl Model for Running {
        fn respond(
            &self,
            h: &[waing_core::Message],
            abort: &AtomicBool,
            emit: &mut dyn FnMut(&str),
        ) -> waing_core::r#loop::Response {
            self.0.send(()).unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !abort.load(Ordering::SeqCst) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "model never saw cancellation"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            LocalModel.respond(h, abort, emit)
        }
    }
    let (_dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "active", 1).unwrap();
    h.post_thread("r", &id, &Owner, "queued", 2).unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    let model = Running(tx);
    std::thread::scope(|s| {
        let worker =
            s.spawn(|| h.run_thread("r", &id, &Owner, &sdk, &Driver::new(&model, &NoTools)));
        rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
        assert!(
            h.run_thread("r", &id, &Owner, &sdk, &Driver::new(&LocalModel, &NoTools))
                .unwrap()
                .is_none()
        );
        h.stop_thread("r", &id, &Owner, &sdk, 3).unwrap();
        worker.join().unwrap().unwrap();
    });
    let cards = h.thread_cards("r", &id, &Owner).unwrap();
    assert_eq!(cards[0].state, ThreadState::Cancelled);
    assert!(cards[0].started);
    assert_eq!(cards[1].state, ThreadState::Stopped);
    assert!(!cards[1].started);
}

#[test]
fn thread_binding_refusal_does_not_wedge_later_turns() {
    struct Refused;
    impl Tools for Refused {
        fn bind_session(
            &self,
            _: &waing_core::runtime::ToolContext<'_>,
        ) -> Result<(), waing_core::Error> {
            Err(waing_core::Error::Revoked)
        }
        fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(
            &self,
            _: &serde_json::Value,
            _: &AtomicBool,
        ) -> waing_core::r#loop::ToolResult {
            unreachable!()
        }
    }
    let (_dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "refused", 1).unwrap();
    h.post_thread("r", &id, &Owner, "later", 2).unwrap();
    assert!(
        h.run_thread("r", &id, &Owner, &sdk, &Driver::new(&LocalModel, &Refused))
            .is_err()
    );
    assert_eq!(
        h.thread_cards("r", &id, &Owner).unwrap()[0].state,
        ThreadState::Stopped
    );
    assert!(
        h.run_thread("r", &id, &Owner, &sdk, &Driver::new(&LocalModel, &NoTools))
            .unwrap()
            .is_some()
    );
}

#[test]
fn thread_stop_can_retire_cards_after_dispatch_is_disabled() {
    let (_dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "must stay stopped", 1)
        .unwrap();
    h.set_team_blocked(true).unwrap();
    denied!(h.stop_thread("r", &id, &alice(), &sdk, 2), "denied");
    h.stop_thread("r", &id, &Owner, &sdk, 2).unwrap();
    assert!(h.thread_cards("r", &id, &Owner).is_err());
    h.set_team_blocked(false).unwrap();
    assert_eq!(
        h.thread_cards("r", &id, &Owner).unwrap()[0].state,
        ThreadState::Stopped
    );
}

#[test]
fn thread_reopen_retires_an_unstarted_claim_only_from_the_old_host() {
    struct Interrupted<'a>(&'a waing_bots_host::Host, &'a str, &'a waing_core::Sdk);
    impl Tools for Interrupted<'_> {
        fn bind_session(
            &self,
            _: &waing_core::runtime::ToolContext<'_>,
        ) -> Result<(), waing_core::Error> {
            self.0
                .reconcile_thread("r", self.1, &Owner, self.2)
                .unwrap();
            assert_eq!(
                self.0.thread_cards("r", self.1, &Owner).unwrap()[0].state,
                ThreadState::Admitted
            );
            std::panic::panic_any(42u32)
        }
        fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(
            &self,
            _: &serde_json::Value,
            _: &AtomicBool,
        ) -> waing_core::r#loop::ToolResult {
            unreachable!()
        }
    }
    let (dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "unstarted", 1).unwrap();
    h.post_thread("r", &id, &Owner, "later", 2).unwrap();
    let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.run_thread(
            "r",
            &id,
            &Owner,
            &sdk,
            &Driver::new(&LocalModel, &Interrupted(&h, &id, &sdk)),
        )
    }));
    assert_eq!(cut.unwrap_err().downcast_ref::<u32>(), Some(&42));
    drop(h);
    drop(sdk);
    let h = open(dir.path()).unwrap();
    let sdk = thread_sdk(core.path());
    h.reconcile_thread("r", &id, &Owner, &sdk).unwrap();
    assert_eq!(
        h.thread_cards("r", &id, &Owner).unwrap()[0].state,
        ThreadState::Stopped
    );
    assert!(
        h.run_thread("r", &id, &Owner, &sdk, &Driver::new(&LocalModel, &NoTools))
            .unwrap()
            .is_some()
    );
}

#[test]
fn thread_start_uses_the_shared_dispatch_guard_until_core_begins() {
    struct Check<'a>(&'a waing_bots_host::Host);
    impl Tools for Check<'_> {
        fn bind_session(
            &self,
            _: &waing_core::runtime::ToolContext<'_>,
        ) -> Result<(), waing_core::Error> {
            denied!(self.0.set_team_blocked(true), "host_busy");
            Ok(())
        }
        fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(
            &self,
            _: &serde_json::Value,
            _: &AtomicBool,
        ) -> waing_core::r#loop::ToolResult {
            unreachable!()
        }
    }
    let (_dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "run", 1).unwrap();
    let check = Check(&h);
    let mut driver = Driver::new(&LocalModel, &check);
    let on_text = |_: &str| h.set_team_blocked(true).unwrap();
    driver.on_text = Some(&on_text);
    h.run_thread("r", &id, &Owner, &sdk, &driver)
        .unwrap()
        .unwrap();
    denied!(h.group_threads("r", &Owner), "bots_disabled");
    h.set_team_blocked(false).unwrap();
    assert_eq!(
        h.thread_cards("r", &id, &Owner).unwrap()[0].state,
        ThreadState::Completed
    );
}

#[test]
fn thread_profile_checks_workspace_before_admission_after_restart() {
    use waing_core::constraints::{Binding, Boundary, Scope, Snapshot};
    struct Workspace(AtomicBool);
    impl Tools for Workspace {
        fn workspace_identity(&self) -> Result<Option<[u8; 32]>, waing_core::Error> {
            Ok(Some([42; 32]))
        }
        fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
            Ok(())
        }
        fn execute(
            &self,
            _: &serde_json::Value,
            _: &AtomicBool,
        ) -> waing_core::r#loop::ToolResult {
            assert!(!self.0.swap(true, Ordering::SeqCst));
            waing_core::r#loop::ToolResult::Success {
                text: "one read".into(),
                terminate: false,
            }
        }
    }
    let (dir, h) = profile();
    let core = tempfile::tempdir().unwrap();
    let sdk = thread_sdk(core.path());
    let personal = h.create_thread("r", &Owner, &sdk, 1).unwrap();
    let tools = Workspace(AtomicBool::new(false));
    denied!(
        h.create_coding_thread("r", &alice(), &sdk, 2, &tools),
        "denied"
    );
    let coding = h
        .create_coding_thread("r", &Owner, &sdk, 2, &tools)
        .unwrap();
    let sibling = h
        .create_coding_thread("r", &Owner, &sdk, 3, &tools)
        .unwrap();
    let text = r#"/tool read {"path":"parser.log"}"#;
    for (rev, thread) in [(1, &personal), (2, &coding), (3, &sibling)] {
        h.post_thread("r", &thread.id, &Owner, text, rev).unwrap();
    }
    drop(h);
    drop(sdk);
    let sdk = thread_sdk(core.path());
    let h = open(dir.path()).unwrap();
    let threads = h.group_threads("r", &Owner).unwrap();
    assert_eq!(threads.len(), 3);
    for t in &threads {
        assert_eq!(t.members[0].coding, t.id != personal.id);
    }
    let mut driver = Driver::new(&LocalModel, &tools);
    let none = Driver::new(&LocalModel, &NoTools);
    let run = |thread: &waing_bots_host::groups::GroupThread, d: &Driver<'_>| {
        h.run_thread("r", &thread.id, &Owner, &sdk, d)
    };
    denied!(run(&personal, &driver), "denied");
    denied!(run(&coding, &none), "denied");
    denied!(run(&coding, &driver), "denied");
    let scope = Scope {
        session: coding.members[0].session.clone(),
        principal: "owner".into(),
        policy_revision: 1,
        account: "work".into(),
        bot: coding.members[0].bot.clone(),
        profile: "coding".into(),
        branch: "main".into(),
        task: "build".into(),
    };
    let load = |_: Boundary<'_>| {
        Ok(Snapshot {
            scope: scope.clone(),
            now: 10,
            rules: vec![],
        })
    };
    driver.constraints = Some(Binding {
        scope: &scope,
        load: &load,
        reserved_tokens: 256,
    });
    denied!(run(&personal, &driver), "denied");
    denied!(run(&sibling, &driver), "denied");
    let other = Scope {
        bot: "other".into(),
        ..scope.clone()
    };
    driver.constraints.as_mut().unwrap().scope = &other;
    denied!(run(&coding, &driver), "denied");
    let stale = Scope {
        policy_revision: 2,
        ..scope.clone()
    };
    driver.constraints.as_mut().unwrap().scope = &stale;
    denied!(run(&coding, &driver), "denied");
    let foreign = Scope {
        principal: "other".into(),
        ..scope.clone()
    };
    driver.constraints.as_mut().unwrap().scope = &foreign;
    denied!(run(&coding, &driver), "denied");
    driver.constraints.as_mut().unwrap().scope = &scope;
    for thread in [&personal, &coding, &sibling] {
        let cards = h.thread_cards("r", &thread.id, &Owner).unwrap();
        assert_eq!(cards[0].state, ThreadState::Waiting);
        let handle = sdk
            .owner()
            .session(waing_core::SessionSpec::Resume(
                thread.members[0].session.clone(),
            ))
            .unwrap();
        assert_eq!(
            handle.lookup(cards[0].operation.clone()).unwrap(),
            waing_core::OperationState::Absent
        );
    }
    run(&personal, &none).unwrap().unwrap();
    assert!(!tools.0.load(Ordering::SeqCst));
    run(&coding, &driver).unwrap().unwrap();
    assert!(tools.0.load(Ordering::SeqCst));
    assert!(run(&coding, &driver).unwrap().is_none());
}
