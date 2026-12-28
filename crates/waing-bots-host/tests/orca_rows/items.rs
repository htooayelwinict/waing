//! Row 05, items and inbox.
use super::*;
use waing_bots_host::items::*;
use waing_bots_host::turns::Audience::Owner;

fn item(h: &Host) -> &'static str {
    h.add_item("r", "i", "Ship guard", 1).unwrap();
    h.change_item("i", 0, Status::Working, "").unwrap();
    "i"
}
fn done<'a>() -> Close<'a> {
    Close {
        to: Status::Done,
        note: None,
        reason: None,
        force: false,
    }
}

/// 05.02, Orca `bot-item-close-guard.test.ts` "blocks done and cancel on open/draft PRs, live
/// workers, and active waits with actionable guidance".
#[test]
fn close_guard_blocks_open_work_and_names_it() {
    let (_d, h) = profile();
    let i = item(&h);
    let links = [
        (LinkKind::Pr, "stablyai/orca#54340"),
        (LinkKind::Dispatch, "w1"),
        (LinkKind::Automation, "auto_1"),
    ];
    h.link_item(i, Writer::Chat("r"), &links).unwrap();
    let fresh = [
        Live::Pr("stablyai/orca#54340", PrState::Draft),
        Live::Worker("w1", WorkerState::Working),
        Live::Wait("auto_1", true),
    ];
    let guard = h.close_guard(i, &fresh).unwrap();
    assert_eq!(
        guard.blockers,
        [
            "Open PR: stablyai/orca#54340 (draft)",
            "Live worker: dispatch:w1 (working)",
            "Active wait: automation:auto_1",
        ]
    );
    denied!(
        h.close_item(i, Writer::Chat("r"), &done(), &fresh, &guard.checked),
        "item_has_open_work"
    );
    let cancel = Close {
        to: Status::Canceled,
        reason: Some("Dropped"),
        ..done()
    };
    denied!(
        h.close_item(i, Writer::Chat("r"), &cancel, &fresh, &guard.checked),
        "item_has_open_work"
    );
    let rev = h.item(i).unwrap().0;
    denied!(
        h.change_item(i, rev, Status::Done, ""),
        "item_has_open_work"
    );
    assert_eq!(h.item(i).unwrap().1, Status::Working);
}

/// 05.02, an unreadable worker counts as live (`isLiveBotItemWorker`): a missing state fails closed.
#[test]
fn unreadable_worker_blocks_close() {
    let (_d, h) = profile();
    let i = item(&h);
    h.link_item(i, Writer::Chat("r"), &[(LinkKind::Dispatch, "w1")])
        .unwrap();
    let guard = h.close_guard(i, &[]).unwrap();
    assert_eq!(guard.blockers, ["Live worker: dispatch:w1 (unknown)"]);
    let ended = [Live::Worker("w1", WorkerState::Completed)];
    let guard = h.close_guard(i, &ended).unwrap();
    assert!(guard.blockers.is_empty());
    h.close_item(i, Writer::Chat("r"), &done(), &ended, &guard.checked)
        .unwrap();
    assert_eq!(h.item(i).unwrap().1, Status::Done);
}

/// 05.04, Orca "refreshes stale cached open PR once and allows close when PR is actually merged"
/// and "keeps cached open PRs blocked when live refresh fails".
#[test]
fn merged_refresh_allows_close_and_failed_refresh_keeps_cached_open() {
    let (_d, h) = profile();
    let i = item(&h);
    h.link_item(i, Writer::Chat("r"), &[(LinkKind::Pr, "o/r#777")])
        .unwrap();
    // The first read caches open.
    let open = [Live::Pr("o/r#777", PrState::Open)];
    assert_eq!(
        h.close_guard(i, &open).unwrap().blockers,
        ["Open PR: o/r#777 (open)"]
    );
    // A later refresh that fails gives no state: the cached open still blocks.
    let guard = h.close_guard(i, &[]).unwrap();
    assert_eq!(guard.blockers, ["Open PR: o/r#777 (open)"]);
    denied!(
        h.close_item(i, Writer::Chat("r"), &done(), &[], &guard.checked),
        "item_has_open_work"
    );
    let merged = [Live::Pr("o/r#777", PrState::Merged)];
    let guard = h.close_guard(i, &merged).unwrap();
    h.close_item(i, Writer::Chat("r"), &done(), &merged, &guard.checked)
        .unwrap();
    assert_eq!(h.item(i).unwrap().1, Status::Done);
}

/// 05.03, Orca "skips GitHub refresh for already-merged PRs and allows override with --force
/// --reason" and `assertBotItemCloseForceArgs`.
#[test]
fn force_and_cancel_need_a_reason() {
    let (_d, h) = profile();
    let i = item(&h);
    h.link_item(i, Writer::Chat("r"), &[(LinkKind::Pr, "o/r#202")])
        .unwrap();
    let open = [Live::Pr("o/r#202", PrState::Open)];
    let checked = h.close_guard(i, &open).unwrap().checked;
    let close = |c: Close| h.close_item(i, Writer::Chat("r"), &c, &open, &checked);
    denied!(
        close(Close {
            force: true,
            ..done()
        }),
        "invalid_argument"
    );
    denied!(
        close(Close {
            reason: Some("why"),
            ..done()
        }),
        "invalid_argument"
    );
    denied!(
        close(Close {
            to: Status::Canceled,
            ..done()
        }),
        "invalid_argument"
    );
    denied!(
        close(Close {
            to: Status::Working,
            ..done()
        }),
        "invalid_argument"
    );
    close(Close {
        force: true,
        reason: Some("Review-only audit on external PR"),
        ..done()
    })
    .unwrap();
    assert_eq!(
        h.close_note(i).unwrap().as_deref(),
        Some("Review-only audit on external PR")
    );
}

/// 05.05, Orca "aborts close with item_changed if a new link arrives while PR refresh is in flight".
#[test]
fn link_during_close_check_aborts_close() {
    let (_d, h) = profile();
    let i = item(&h);
    h.link_item(i, Writer::Chat("r"), &[(LinkKind::Pr, "o/r#800")])
        .unwrap();
    let merged = [Live::Pr("o/r#800", PrState::Merged)];
    let checked = h.close_guard(i, &merged).unwrap().checked;
    h.link_item(i, Writer::Chat("r"), &[(LinkKind::Pr, "o/r#801")])
        .unwrap();
    denied!(
        h.close_item(i, Writer::Chat("r"), &done(), &merged, &checked),
        "item_changed"
    );
    assert_eq!(h.item(i).unwrap().1, Status::Working);
}

/// 05.06 and 05.07, Orca `ownerSnooze` and `movedBySomeoneElse`: only a status change by someone
/// else after the view refuses a snooze; comments neither refuse nor wake it; a comment ends it.
#[test]
fn snooze_refused_only_by_anothers_status_change() {
    let (_d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    let seen = h.item("i").unwrap().0;
    h.comment("i", &Owner, "first", None, None).unwrap();
    let wakes = h.wakes("r", &Owner).unwrap().len();
    h.snooze("i", &Owner, seen, 1, Some(10)).unwrap();
    assert_eq!(h.wakes("r", &Owner).unwrap().len(), wakes, "a snooze sends no mail");
    assert!(h.inbox_at("r", &Owner, 5).unwrap().is_empty());
    // Un-snooze brings it back.
    h.snooze("i", &Owner, seen, 2, None).unwrap();
    assert_eq!(h.inbox_at("r", &Owner, 5).unwrap(), ["i"]);
    // The bot moves it after the owner's view: a snooze from that view is refused.
    let rev = h.item("i").unwrap().0;
    h.change_item("i", rev, Status::NeedsYou, "choose").unwrap();
    denied!(h.snooze("i", &Owner, seen, 3, Some(10)), "item_changed");
    let seen = h.item("i").unwrap().0;
    h.snooze("i", &Owner, seen, 3, Some(10)).unwrap();
    // A comment ends it.
    h.comment("i", &Owner, "later", None, None).unwrap();
    assert_eq!(h.inbox_at("r", &Owner, 5).unwrap(), ["i"]);
    let rev = h.item("i").unwrap().0;
    h.change_item("i", rev, Status::Canceled, "dropped").unwrap();
    denied!(h.snooze("i", &Owner, rev + 1, 4, Some(10)), "item_closed");
}

/// 05.08, Orca `bots-items-answer-attachments.test.ts` "claims an item answer for the chat it
/// actually mails and replays the same answer after restart".
#[test]
fn comment_replays_by_request_id_after_restart() {
    let (d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    let first = h.comment("i", &Owner, "CSV", Some("reply"), None).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(
        h.comment("i", &Owner, "CSV", Some("reply"), None).unwrap(),
        first
    );
    assert_eq!(h.wakes("r", &Owner).unwrap(), [("i".to_string(), first)]);
    assert_eq!(h.item("i").unwrap().0, first);
}

/// 05.09, Orca `ownerComment` with `questionEventId`: a reply hands the item back to the bot; a
/// reply to a question the item no longer asks is `item_changed`; a closed item is `item_closed`.
#[test]
fn answer_names_its_question() {
    let (_d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    h.change_item("i", 0, Status::NeedsYou, "Is it green?").unwrap();
    let asked = h.item("i").unwrap().0;
    h.comment("i", &Owner, "Yes", None, Some(asked)).unwrap();
    assert_eq!(h.item("i").unwrap().1, Status::Working);
    denied!(
        h.comment("i", &Owner, "Again", None, Some(asked)),
        "item_changed"
    );
    let rev = h.item("i").unwrap().0;
    h.change_item("i", rev, Status::NeedsYou, "And now?").unwrap();
    denied!(
        h.comment("i", &Owner, "Late", None, Some(asked)),
        "item_changed"
    );
    let rev = h.item("i").unwrap().0;
    h.change_item("i", rev, Status::Canceled, "dropped").unwrap();
    denied!(
        h.comment("i", &Owner, "Closed", None, Some(rev)),
        "item_closed"
    );
}

/// 05.10, an item answer never consumes a permission.
#[test]
fn item_answer_never_grants_a_permission() {
    let (_d, h) = profile();
    let p = Prompt {
        id: "ask",
        room: "r",
        session: "s",
        generation: 1,
        policy: 1,
        arguments: "rm",
        expires: 20,
    };
    h.ask(&p).unwrap();
    h.add_item("r", "i", "title", 1).unwrap();
    h.change_item("i", 0, Status::NeedsYou, "May I run rm?").unwrap();
    h.comment("i", &Owner, "yes", Some("ask"), Some(1)).unwrap();
    denied!(h.consume(&p, 2), "denied");
}

/// 05.13, Orca `bot-items-reassign.test.ts` "records owner as assignee without waking any bot and
/// wakes the bot when reassigned back".
#[test]
fn reassign_to_owner_wakes_no_bot() {
    let (_d, h) = profile();
    h.add_item("r", "i", "title", 1).unwrap();
    let before = h.wakes("r", &Owner).unwrap().len();
    assert!(h.reassign("i", &Owner, Assignee::Owner).unwrap().is_some());
    assert_eq!(h.wakes("r", &Owner).unwrap().len(), before);
    assert_eq!(h.reassign("i", &Owner, Assignee::Owner).unwrap(), None);
    assert!(h.reassign("i", &Owner, Assignee::Chat("r")).unwrap().is_some());
    assert_eq!(h.wakes("r", &Owner).unwrap().len(), before + 1);
    denied!(h.reassign("i", &alice(), Assignee::Owner), "denied");
    let rev = h.item("i").unwrap().0;
    h.change_item("i", rev, Status::Canceled, "dropped").unwrap();
    denied!(h.reassign("i", &Owner, Assignee::Owner), "item_closed");
}

/// 05.15, Orca `link` and `picksUpOnWorker`: a worker the item's own bot links moves Planned,
/// Waiting or Needs you without an open ask to Working; a repeat is unchanged; closed takes none.
#[test]
fn own_worker_link_moves_item_to_working() {
    let (_d, h) = profile();
    h.create_room("elsewhere", "other-bot").unwrap();
    h.add_item("r", "i", "title", 1).unwrap();
    // Another bot links only workers it started, and never moves the item.
    denied!(
        h.link_item("i", Writer::Chat("elsewhere"), &[(LinkKind::Dispatch, "w0")]),
        "not_owner"
    );
    h.link_item("i", Writer::Chat("elsewhere"), &[(LinkKind::Url, "https://w0")])
        .unwrap();
    assert_eq!(h.item("i").unwrap().1, Status::Planned);
    assert!(
        h.link_item("i", Writer::Chat("r"), &[(LinkKind::Dispatch, "w1")])
            .unwrap()
            .is_some()
    );
    assert_eq!(h.item("i").unwrap().1, Status::Working);
    assert_eq!(
        h.link_item("i", Writer::Chat("r"), &[(LinkKind::Dispatch, "w1")])
            .unwrap(),
        None
    );
    // An open question keeps the item on its owner.
    let rev = h.item("i").unwrap().0;
    h.change_item("i", rev, Status::NeedsYou, "Which base?").unwrap();
    h.link_item("i", Writer::Chat("r"), &[(LinkKind::Dispatch, "w2")])
        .unwrap();
    assert_eq!(h.item("i").unwrap().1, Status::NeedsYou);
    let checked = h
        .close_guard(
            "i",
            &[
                Live::Worker("w1", WorkerState::Completed),
                Live::Worker("w2", WorkerState::Failed),
            ],
        )
        .unwrap()
        .checked;
    let cancel = Close {
        to: Status::Canceled,
        note: None,
        reason: Some("dropped"),
        force: true,
    };
    h.close_item("i", Writer::Owner, &cancel, &[], &checked)
        .unwrap();
    denied!(
        h.link_item("i", Writer::Chat("r"), &[(LinkKind::Url, "https://x")]),
        "item_closed"
    );
}

/// 05.18, `BOT_ITEM_LIMITS`: title 200, text 8,000.
#[test]
fn text_limits() {
    let (_d, h) = profile();
    denied!(h.add_item("r", "x", &"t".repeat(201), 1), "invalid_title");
    h.add_item("r", "i", &"t".repeat(200), 1).unwrap();
    denied!(
        h.change_item("i", 0, Status::Working, &"b".repeat(8001)),
        "invalid_body"
    );
    h.change_item("i", 0, Status::Working, &"b".repeat(8000))
        .unwrap();
    denied!(
        h.comment("i", &Owner, &"c".repeat(8001), None, None),
        "invalid_argument"
    );
    denied!(h.comment("i", &Owner, "  ", None, None), "invalid_argument");
}
