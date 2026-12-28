//! Always-fix cases for rows 04-07 and 19 (Stop, no leak across chats or people, one terminal
//! record, memory never keeps credentials), each across a kill and restart where it can tell.
use super::*;
use waing_bots_host::delegation::*;
use waing_bots_host::items::*;
use waing_bots_host::memory::*;
use waing_bots_host::turns::Audience::Owner;

const NOW: i64 = 1_800_000_000_000;

fn second_room(h: &Host) {
    h.create_room("r2", "bot2").unwrap();
    h.membership("r2", &Owner, "bob", true, 0).unwrap();
}
fn bob() -> Audience {
    Audience::Teammate("bob".into())
}

/// Stop: messages queued before it never run, an approval asked before it can't be used, and
/// neither comes back after a restart.
#[test]
fn stop_holds_across_restart() {
    let (d, h) = profile();
    h.post("r", &Owner, "queued", 1).unwrap();
    let p = Prompt {
        room: "r",
        id: "ask",
        session: "s",
        generation: 1,
        policy: 3,
        arguments: "read",
        expires: NOW,
    };
    h.ask(&p).unwrap();
    h.approve(&p, &alice(), 1).unwrap();
    h.stop("r", &Owner, 2).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(h.pending("r", &Owner).unwrap().is_empty());
    assert!(h.consume(&p, 2).is_err(), "an approval from before Stop stays unusable");
    h.post("r", &Owner, "after", 3).unwrap();
    assert_eq!(h.pending("r", &Owner).unwrap(), [(2, "after".into())]);
}

/// A running look or tidy stopped by the host stays stopped: a restart neither resumes it nor
/// lets its late write land.
#[test]
fn stopped_tidy_and_look_stay_stopped_after_restart() {
    let (d, h) = profile();
    h.tidy_now("bot", "claude", false, false, "tidy", NOW).unwrap();
    h.look_now("bot", "look", "claude", false, NOW).unwrap();
    h.end_tidy("bot", "tidy", NOW + 1, Some("stopped")).unwrap();
    h.end_look("bot", "look", NOW + 1, None).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    denied!(h.apply_tidy("bot", "tidy", 0, "- late\n", NOW + 2), "fenced");
    let s = Suggestion { title: "Late", why: "", ask: "go", link: None };
    denied!(h.suggest("bot", "look", &s, NOW + 2), "not_a_look");
    assert_eq!(h.memory("bot", &Owner).unwrap(), (0, String::new()));
}

/// Items, the inbox and wake history belong to their chat: a member of one chat reads nothing
/// of another's.
#[test]
fn items_stay_in_their_chat() {
    let (d, h) = profile();
    second_room(&h);
    h.add_item("r2", "theirs", "Private plan", 1).unwrap();
    h.change_item("theirs", 0, Status::NeedsYou, "secret question").unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(h.inbox("r", &alice()).unwrap().is_empty());
    denied!(h.inbox("r2", &alice()), "denied");
    denied!(h.wakes("r2", &alice()), "denied");
    denied!(h.unread("theirs", &alice()), "denied");
    // Another chat's bot links into it only workers it started (Orca `assertBotItemAttach`).
    denied!(
        h.link_item("theirs", Writer::Chat("r"), &[(LinkKind::Dispatch, "theirs-worker")]),
        "not_owner"
    );
    assert_eq!(h.inbox("r2", &bob()).unwrap(), ["theirs"]);
}

/// Memory, its history, Look Around suggestions and Tidy belong to one bot, and only its owner
/// reads them.
#[test]
fn memory_stays_with_its_bot() {
    let (d, h) = profile();
    h.edit_memory("bot", &Owner, 0, "- the launch is on Friday\n", NOW).unwrap();
    h.look_now("bot", "look", "claude", false, NOW).unwrap();
    let s = Suggestion { title: "Check the launch", why: "", ask: "check", link: None };
    h.suggest("bot", "look", &s, NOW).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.memory("bot2", &Owner).unwrap(), (0, String::new()));
    assert!(h.memory_history("bot2", &Owner, NOW).unwrap().is_empty());
    assert!(h.suggestions("bot2", &Owner, NOW).unwrap().is_empty());
    denied!(h.suggest("bot2", "look", &s, NOW), "not_a_look");
    denied!(h.memory("bot", &alice()), "denied");
    denied!(h.memory_history("bot", &alice(), NOW), "denied");
    denied!(h.suggestions("bot", &alice(), NOW), "denied");
    let row = h.memory_history("bot", &Owner, NOW).unwrap()[0].id;
    denied!(h.undo_memory("bot2", &Owner, row, NOW), "not_found");
}

/// Work bound to one conversation is never another's.
#[test]
fn work_stays_with_its_conversation() {
    let (d, h) = profile();
    let bind = |address, bot| Bind {
        bot,
        source: "slack",
        address,
        task: "t",
        dispatch: "d",
        host: "local",
    };
    h.bind_work(&bind("T1:C1:1.0", "bot")).unwrap().unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(h.live_work("bot", "slack", "T1:C2:1.0").unwrap().is_none());
    assert!(h.live_work("bot2", "slack", "T1:C1:1.0").unwrap().is_none());
    assert!(h.address_work("bot2", "slack", "T1:C1:1.0").unwrap().is_empty());
}

/// One terminal record: a close, a send-again, a tidy's end and a work row's close each land
/// once, also when retried after a restart.
#[test]
fn terminal_records_land_once_across_restart() {
    let (d, h) = profile();
    h.add_item("r", "i", "Ship", 1).unwrap();
    let close = Close { to: Status::Done, note: Some("shipped"), reason: None, force: false };
    h.close_item("i", Writer::Chat("r"), &close, &[], &[]).unwrap();
    h.not_started("r", "run", "text").unwrap();
    h.send_again("r", &Owner, "bot", "run").unwrap();
    h.tidy_now("bot", "claude", false, false, "tidy", NOW).unwrap();
    h.end_tidy("bot", "tidy", NOW + 1, Some("failed")).unwrap();
    let work = h
        .bind_work(&Bind {
            bot: "bot",
            source: "slack",
            address: "a",
            task: "t",
            dispatch: "d",
            host: "local",
        })
        .unwrap()
        .unwrap();
    assert!(h.close_work(work.at, CloseReason::Stopped).unwrap());
    let wakes = h.wakes("r", &Owner).unwrap().len();
    drop(h);
    let h = open(d.path()).unwrap();
    denied!(h.close_item("i", Writer::Chat("r"), &close, &[], &[]), "item_closed");
    denied!(h.send_again("r", &Owner, "bot", "run"), "run_already_sent");
    assert_eq!(h.pending("r", &Owner).unwrap().len(), 1);
    assert!(!h.close_work(work.at, CloseReason::Stopped).unwrap());
    // A retried end is the same run: ten retries are one failure, not ten.
    for _ in 0..10 {
        assert!(!h.end_tidy("bot", "tidy", NOW + 2, Some("failed")).unwrap());
    }
    assert!(h.tidy_on("bot").unwrap());
    assert_eq!(h.wakes("r", &Owner).unwrap().len(), wakes);
}

/// Memory never keeps a credential: not from the owner's save, Tidy's write, an undo, or in
/// history, also after a restart.
#[test]
fn memory_never_keeps_credentials() {
    let (d, h) = profile();
    denied!(
        h.edit_memory("bot", &Owner, 0, "- deploys nightly\n- api_key=sk-test-123\n", NOW),
        "secret"
    );
    h.edit_memory("bot", &Owner, 0, "- deploys nightly\n", NOW).unwrap();
    let (rev, text) = h.memory("bot", &Owner).unwrap();
    h.tidy_now("bot", "claude", false, false, "tidy", NOW).unwrap();
    denied!(
        h.apply_tidy("bot", "tidy", rev, "- deploys nightly\n- password: hunter2\n", NOW + 1),
        "secret"
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.memory("bot", &Owner).unwrap(), (rev, text));
    let history = h.memory_history("bot", &Owner, NOW + 2).unwrap();
    assert_eq!(history.len(), 1);
    let all = format!("{history:?}");
    assert!(!all.contains("hunter2") && !all.contains("sk-test"), "{all}");
}
