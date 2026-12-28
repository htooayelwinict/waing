#![cfg(any(target_os = "linux", target_os = "macos"))]
use waing_bots_host::session_adapter::*;
use serde_json::json;

#[test]
fn shared_side_allows_the_bot_default_without_an_offer_but_checks_other_agents() {
    assert_eq!(route("pi", Chat::SharedSide("pi"), &[]), Ok("pi"));
    assert_eq!(
        route("pi", Chat::SharedSide("grok"), &[]),
        Err(Denied::Agent)
    );
    assert_eq!(
        route("pi", Chat::SharedSide("codex"), &["codex"]),
        Ok("codex")
    );
    assert_eq!(
        route("bogus", Chat::SharedSide("bogus"), &[]),
        Err(Denied::Agent)
    );
}

fn row(name: &str) -> Row<'_> {
    Row {
        name,
        host: "local",
        viewer: "me",
        ..Default::default()
    }
}

#[test]
fn old_and_malformed_sidebar_preferences_default_without_hiding_rows() {
    let old = View::normalize(&json!({"sortBy":"recent","hidePausedBots":true}));
    assert_eq!(old.active_filters(), 1);
    assert_eq!(old.sort, SidebarSort::Recent);
    assert!(
        !old.hide_sleeping_workers
            && !old.hide_sleeping
            && !old.hide_shared
            && !old.hide_popped_out
    );
    for junk in [
        json!(null),
        json!({"sortBy":"future","hideSleepingBots":"yes","hidePoppedOutBots":1}),
    ] {
        let v = View::normalize(&junk);
        assert_eq!(v.active_filters(), 0);
        assert_eq!(v.sort, SidebarSort::Manual);
    }
}

#[test]
fn shared_and_sleeping_filters_keep_rooms_but_window_ownership_always_wins() {
    let all = View::normalize(&json!({
        "hidePausedBots":true, "hideSleepingBots":true, "hideSharedBots":true,
        "hidePoppedOutBots":true, "hideSleepingWorkers":true
    }));
    assert_eq!(all.active_filters(), 5);
    let rows = [
        Row {
            shared: true,
            ..row("shared")
        },
        Row {
            shared: true,
            room: true,
            paused: true,
            asleep: true,
            ..row("room")
        },
        Row {
            popped_out: true,
            signal: SidebarSignal::Attention,
            ..row("urgent")
        },
        Row {
            popped_out: true,
            room: true,
            ..row("other window")
        },
        row("mine"),
    ];
    assert_eq!(all.page(&rows, "local", "me", 0, 10), [&rows[1], &rows[4]]);
}

#[test]
fn host_picker_includes_offline_and_aliases_without_counting_shared_or_other_viewers() {
    let rows = [
        row("mine"),
        Row {
            room: true,
            host: "offline",
            ..row("room")
        },
        Row {
            host: "foreign",
            shared: true,
            ..row("share")
        },
        Row {
            viewer: "you",
            host: "private",
            ..row("secret")
        },
    ];
    let hosts = [
        SidebarHost {
            id: "local",
            aliases: &[],
        },
        SidebarHost {
            id: "foreign",
            aliases: &[],
        },
        SidebarHost {
            id: "merged",
            aliases: &["offline"],
        },
        SidebarHost {
            id: "private",
            aliases: &[],
        },
    ];
    let picked = sidebar_host_options(&hosts, &rows, "me");
    assert_eq!(picked, [&hosts[0], &hosts[2]]);
    assert!(show_host_filter(picked.len(), None));
    assert!(!show_host_filter(1, None));
    assert!(show_host_filter(1, Some(&[])));
    let view = View::default();
    let visible = |ids: Option<&[&str]>| view.arrange(&rows, "me", ids, str::cmp);
    assert_eq!(visible(None), [&rows[0], &rows[1], &rows[2]]);
    assert_eq!(visible(Some(&["offline"])), [&rows[1], &rows[2]]);
    assert_eq!(visible(Some(&[])), [&rows[2]]);
    assert_eq!(view.page(&rows, "offline", "me", 0, 10), [&rows[1]]);
}

#[test]
fn smart_and_recent_rank_before_paging_with_manual_ties_and_new_bots() {
    let rows = [
        Row {
            activity_at: 4,
            ..row("idle")
        },
        Row {
            activity_at: 3,
            signal: SidebarSignal::Working,
            ..row("working")
        },
        Row {
            activity_at: 2,
            room: true,
            signal: SidebarSignal::Unread,
            ..row("room")
        },
        Row {
            activity_at: 1,
            signal: SidebarSignal::Attention,
            ..row("needs you")
        },
        Row {
            created_at: 4,
            ..row("new")
        },
        Row {
            viewer: "you",
            activity_at: 100,
            signal: SidebarSignal::Attention,
            ..row("secret")
        },
        Row {
            created_at: 5,
            signal: SidebarSignal::Working,
            ..row("new and working")
        },
    ];
    let smart = View::normalize(&json!({"sortBy":"smart"}));
    assert_eq!(
        smart.page(&rows, "local", "me", 0, 6),
        [&rows[3], &rows[2], &rows[6], &rows[1], &rows[0], &rows[4]]
    );
    let recent = View::normalize(&json!({"sortBy":"recent"}));
    assert_eq!(
        recent.page(&rows, "local", "me", 2, 2),
        [&rows[4], &rows[1]]
    );
}

#[test]
fn name_sort_uses_the_callers_collator_and_keeps_ties_in_manual_order() {
    let rows = [row("Fay"), row("Éva"), row("eva"), row("Bob")];
    let view = View::normalize(&json!({"sortBy":"name"}));
    let key = |name: &str| name.to_lowercase().replace('é', "e");
    assert_eq!(
        view.arrange(&rows, "me", None, |a, b| key(a).cmp(&key(b))),
        [&rows[3], &rows[1], &rows[2], &rows[0]]
    );
}

#[test]
fn worker_pages_follow_the_orca_sidebar() {
    use WorkerActivity::{Finished, Running, Waiting};
    let fixtures: serde_json::Value =
        serde_json::from_str(include_str!("fixtures/orca-worker-pages.json")).unwrap();
    for case in fixtures.as_array().unwrap() {
        let mut activity = vec![Finished; case["n"].as_u64().unwrap() as usize];
        for (field, state) in [("waiting", Waiting), ("running", Running)] {
            for i in case[field].as_array().unwrap() {
                activity[i.as_u64().unwrap() as usize] = state;
            }
        }
        let page = worker_page(
            &activity,
            case["steps"].as_u64().unwrap() as usize,
            case["active"].as_u64().map(|i| i as usize),
        );
        assert_eq!(json!(page.visible), case["visible"], "{case}");
        assert_eq!(json!(page.more), case["more"], "{case}");
    }
    assert_eq!(
        worker_page(&[Finished; 20], usize::MAX, None).visible.len(),
        20
    );
}
