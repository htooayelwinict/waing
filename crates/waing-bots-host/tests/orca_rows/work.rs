//! Row 06, work, handoff and delivery.
use super::*;
use waing_bots_host::delegation::*;
use waing_bots_host::items::{LinkKind, Writer};
use waing_bots_host::turns::Audience::Owner;

fn bind<'a>(dispatch: &'a str) -> Bind<'a> {
    Bind {
        bot: "bot",
        source: "slack",
        address: "T1:C1:1.0",
        task: "task-1",
        dispatch,
        host: "local",
    }
}

/// 06.01, Orca `bot-work-store.test.ts` "keeps one live row per address and numbers each new one".
#[test]
fn one_current_row_per_conversation() {
    let (_d, h) = profile();
    let first = h.bind_work(&bind("dispatch-1")).unwrap().unwrap();
    assert_eq!(first.at.generation, 1);
    assert_eq!(h.bind_work(&bind("dispatch-2")).unwrap(), None);
    let live = h.live_work("bot", "slack", "T1:C1:1.0").unwrap().unwrap();
    assert_eq!(live.dispatch, "dispatch-1");
    assert!(h.close_work(first.at, CloseReason::Stopped).unwrap());
    let second = h.bind_work(&bind("dispatch-2")).unwrap().unwrap();
    assert_eq!(second.at.generation, 2);
    assert_eq!(h.live_work("bot", "slack", "T1:C1:1.0").unwrap().unwrap().at, second.at);
}

/// 06.02, Orca "closes by compare-and-swap, so a stale ref never closes a newer row".
#[test]
fn close_is_compare_and_swap() {
    let (_d, h) = profile();
    let first = h.bind_work(&bind("d1")).unwrap().unwrap();
    assert!(h.close_work(first.at, CloseReason::Stopped).unwrap());
    assert!(!h.close_work(first.at, CloseReason::TaskGone).unwrap());
    let second = h.bind_work(&bind("d1")).unwrap().unwrap();
    let stale = WorkRef {
        row: second.at.row,
        generation: first.at.generation,
    };
    assert!(!h.close_work(stale, CloseReason::Stopped).unwrap());
    assert_eq!(h.live_work("bot", "slack", "T1:C1:1.0").unwrap().unwrap().at, second.at);
}

/// 06.03, Orca "replaces the current row without closing it, and refuses a stale replacement" and
/// "leaves the old row live when Orca dies between the close and the new row".
#[test]
fn replace_keeps_the_old_row_live() {
    let (d, h) = profile();
    let first = h.bind_work(&bind("d1")).unwrap().unwrap();
    let next = h.replace_work(first.at, &bind("d2")).unwrap().unwrap();
    assert_eq!(next.at.generation, 2);
    assert_eq!(h.replace_work(first.at, &bind("d3")).unwrap(), None);
    let rows: Vec<_> = h
        .address_work("bot", "slack", "T1:C1:1.0")
        .unwrap()
        .into_iter()
        .map(|r| (r.dispatch, r.current))
        .collect();
    assert_eq!(rows, [("d2".into(), true), ("d1".into(), false)]);
    // A replacement that fails after the demote leaves the current row as it was.
    denied!(
        h.replace_work(next.at, &Bind { dispatch: "", ..bind("") }),
        "invalid_argument"
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.live_work("bot", "slack", "T1:C1:1.0").unwrap().unwrap().at, next.at);
}

/// 06.04, Orca `bot-work-worker-parity.test.ts` "records every one of several starts for one
/// conversation that land at once".
#[test]
fn concurrent_starts_each_land() {
    let (_d, h) = profile();
    let gate = std::sync::Barrier::new(4);
    let names = ["a", "b", "c", "d"];
    std::thread::scope(|s| {
        for name in names {
            let (h, gate) = (&h, &gate);
            s.spawn(move || {
                gate.wait();
                h.make_current(&bind(name)).unwrap().unwrap();
            });
        }
    });
    let rows = h.address_work("bot", "slack", "T1:C1:1.0").unwrap();
    let mut dispatches: Vec<_> = rows.iter().map(|r| r.dispatch.as_str()).collect();
    dispatches.sort();
    assert_eq!(dispatches, names);
    assert_eq!(rows.iter().filter(|r| r.current).count(), 1);
    assert!(rows[0].current, "the newest start is current");
    // The same dispatch again is already current.
    let current = rows[0].clone();
    assert_eq!(h.make_current(&bind(&current.dispatch)).unwrap().unwrap().at, current.at);
}

/// 06.05, `judge` in Orca `bot-work-row-read.ts`: an unreadable worker proves nothing; only proof
/// closes the row, and only the generation read.
#[test]
fn only_proof_closes_work() {
    let (_d, h) = profile();
    let row = h.bind_work(&bind("d1")).unwrap().unwrap();
    assert!(h.check_work(row.at, WorkerRead::Unread).unwrap());
    assert!(h.check_work(row.at, WorkerRead::Found { host: "local", stopped: false, start_failed: false, workspace_gone: false }).unwrap());
    assert!(!h.check_work(row.at, WorkerRead::Found { host: "server-2", stopped: false, start_failed: false, workspace_gone: false }).unwrap());
    assert_eq!(h.work_closed(row.at).unwrap().as_deref(), Some("task_gone"));
    for (read, reason) in [
        (WorkerRead::Absent, "task_gone"),
        (WorkerRead::Found { host: "local", stopped: true, start_failed: false, workspace_gone: false }, "stopped"),
        (WorkerRead::Found { host: "local", stopped: false, start_failed: true, workspace_gone: false }, "start_failed"),
        (WorkerRead::Found { host: "local", stopped: false, start_failed: false, workspace_gone: true }, "workspace_gone"),
    ] {
        let row = h.bind_work(&bind("d")).unwrap().unwrap();
        assert!(!h.check_work(row.at, read).unwrap());
        assert_eq!(h.work_closed(row.at).unwrap().as_deref(), Some(reason));
        // A proof read for an older generation never closes the newer row.
        let newer = h.bind_work(&bind("d")).unwrap().unwrap();
        assert!(!h.check_work(row.at, WorkerRead::Absent).unwrap());
        assert_eq!(h.work_closed(newer.at).unwrap(), None);
        h.close_work(newer.at, CloseReason::Stopped).unwrap();
    }
}

/// 06.06, Orca `forget` and `forgetBot`: superseded rows close too; only the owner forgets.
#[test]
fn forget_closes_superseded_rows() {
    let (_d, h) = profile();
    let first = h.bind_work(&bind("d1")).unwrap().unwrap();
    let next = h.replace_work(first.at, &bind("d2")).unwrap().unwrap();
    let other = h
        .bind_work(&Bind { address: "T1:C1:2.0", ..bind("d3") })
        .unwrap()
        .unwrap();
    denied!(h.forget_work(&alice(), "bot", "slack", "T1:C1:1.0"), "denied");
    assert!(h.forget_work(&Owner, "bot", "slack", "T1:C1:1.0").unwrap());
    assert!(!h.forget_work(&Owner, "bot", "slack", "T1:C1:1.0").unwrap());
    assert_eq!(h.work_closed(first.at).unwrap().as_deref(), Some("owner_reset"));
    assert_eq!(h.work_closed(next.at).unwrap().as_deref(), Some("owner_reset"));
    assert_eq!(h.work_closed(other.at).unwrap(), None);
    // Its next request starts fresh.
    assert!(h.bind_work(&bind("d4")).unwrap().is_some());
    h.forget_bot_work("bot").unwrap();
    assert_eq!(h.work_closed(other.at).unwrap().as_deref(), Some("bot_gone"));
}

/// 05.15 with 06.01: another bot may link a worker its own conversation started.
#[test]
fn another_bot_links_only_its_own_worker() {
    let (_d, h) = profile();
    h.create_room("elsewhere", "other-bot").unwrap();
    h.add_item("r", "i", "title", 1).unwrap();
    h.bind_work(&Bind { bot: "other-bot", ..bind("theirs") }).unwrap();
    h.link_item("i", Writer::Chat("elsewhere"), &[(LinkKind::Dispatch, "theirs")])
        .unwrap();
    denied!(
        h.link_item("i", Writer::Chat("elsewhere"), &[(LinkKind::Dispatch, "d-none")]),
        "not_owner"
    );
}

/// 06.09, Orca `sendRunAgain`: once ever, the named bot's run only, also after a restart.
#[test]
fn send_again_checks_the_bot_and_spends_once() {
    let (d, h) = profile();
    h.not_started("r", "run", "text").unwrap();
    denied!(h.send_again("r", &Owner, "other-bot", "run"), "run_not_found");
    denied!(h.send_again("r", &Owner, "bot", "missing"), "run_not_found");
    denied!(h.send_again("r", &alice(), "bot", "run"), "denied");
    h.send_again("r", &Owner, "bot", "run").unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    denied!(h.send_again("r", &Owner, "bot", "run"), "run_already_sent");
    assert_eq!(h.pending("r", &Owner).unwrap(), [(1, "text".into())]);
}
