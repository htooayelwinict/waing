//! Regressions from review round 1 of WP-A2; each names its finding in known-issues.md.
use super::*;
use waing_bots_host::delegation::*;
use waing_bots_host::items::*;
use waing_bots_host::memory::*;
use waing_bots_host::turns::Audience::Owner;

const NOW: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;

fn database(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().map(|e| e.path()).find_map(|path| {
        if path.file_name().is_some_and(|n| n == "bots.sqlite3") {
            Some(path)
        } else {
            path.is_dir().then(|| database(&path)).flatten()
        }
    })
}

/// WPA2-R1 (Class 3 rewrite): a text holding a credential, however it is spread over lines, is
/// refused whole and nothing is written; ordinary headings and rules are not mistaken for one.
#[test]
fn multi_line_secrets_are_refused() {
    let (_d, h) = profile();
    let refused = [
        "- deploy key:\n-----BEGIN PRIVATE KEY-----\nMIIEvQIBADANBgkqhkiG9w0BAQEFAASC\n-----END PRIVATE KEY-----\n",
        "- SSH private key:\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY-----\n",
        "-----BEGIN PGP PRIVATE KEY BLOCK-----\nlQOYBF0\n-----END PGP PRIVATE KEY BLOCK-----\n",
        "- db password:\nhunter2\n",
        "- staging password\n: hunter2\n",
    ];
    for text in refused {
        denied!(h.edit_memory("bot", &Owner, 0, text, NOW), "secret");
    }
    assert_eq!(h.memory("bot", &Owner).unwrap(), (0, String::new()));
    assert!(h.memory_history("bot", &Owner, NOW).unwrap().is_empty());
    let ordinary = "Password\n========\n- rotate it monthly\n\nAPI key\n-------\n- kept in the vault\n";
    h.edit_memory("bot", &Owner, 0, ordinary, NOW).unwrap();
    assert_eq!(h.memory("bot", &Owner).unwrap().1, ordinary);
}

/// WPA2-R1b: a success end arriving after the run's bound is a time-out: it replaces nothing a
/// newer look suggested (Orca stops a look at `LOOK_RUN_LIMIT_MS` as `timedOut`).
#[test]
fn a_late_end_past_the_bound_replaces_nothing() {
    let (_d, h) = profile();
    h.look_now("bot", "one", "claude", false, NOW).unwrap();
    h.look_now("bot", "two", "claude", false, NOW + 11 * 60_000).unwrap();
    let s = Suggestion { title: "Review PR 12", why: "", ask: "review", link: None };
    let id = h.suggest("bot", "two", &s, NOW + 11 * 60_000).unwrap();
    h.end_look("bot", "two", NOW + 12 * 60_000, None).unwrap();
    h.end_look("bot", "one", NOW + 15 * 60_000, None).unwrap();
    assert_eq!(h.suggestions("bot", &Owner, NOW + 16 * 60_000).unwrap(), [(id, "Review PR 12".to_string())]);
}

/// WPA2-R2: a replace naming another conversation is refused and leaves the current row current.
#[test]
fn replace_for_another_conversation_is_refused() {
    let (_d, h) = profile();
    let bind = |address| Bind { bot: "bot", source: "slack", address, task: "t", dispatch: "d", host: "local" };
    let a = h.bind_work(&bind("A")).unwrap().unwrap();
    h.bind_work(&bind("B")).unwrap().unwrap();
    denied!(h.replace_work(a.at, &bind("B")), "invalid_argument");
    assert_eq!(h.live_work("bot", "slack", "A").unwrap().unwrap().at, a.at);
}

/// WPA2-R3: a tidy past its apply bound is fenced even before the sweep ends it.
#[test]
fn late_tidy_is_fenced_without_the_sweep() {
    let (_d, h) = profile();
    h.tidy_now("bot", "claude", false, false, "tidy", NOW).unwrap();
    denied!(h.apply_tidy("bot", "tidy", 0, "- late\n", NOW + 61_000), "fenced");
    assert_eq!(h.memory("bot", &Owner).unwrap(), (0, String::new()));
}

/// WPA2-R4: a look never ended stops counting as running after Orca's `LOOK_RUN_LIMIT_MS`, so
/// Look Around is not off for good.
#[test]
fn a_look_that_never_ended_stops_blocking() {
    let (_d, h) = profile();
    h.look_now("bot", "one", "claude", false, NOW).unwrap();
    denied!(h.look_now("bot", "two", "claude", false, NOW + 60_000), "running");
    h.look_now("bot", "two", "claude", false, NOW + 10 * 60_000 + 1).unwrap();
    let s = Suggestion { title: "Late", why: "", ask: "go", link: None };
    denied!(h.suggest("bot", "one", &s, NOW + 10 * 60_000 + 2), "not_a_look");
}

/// WPA2-R5: an open suggestion past three days is replaced (Orca `expired`), so suggesting it
/// again lists it anew.
#[test]
fn a_suggestion_made_again_after_it_expired_is_listed() {
    let (_d, h) = profile();
    let s = Suggestion { title: "Review PR 12", why: "", ask: "review", link: None };
    h.look_now("bot", "one", "claude", false, NOW).unwrap();
    let first = h.suggest("bot", "one", &s, NOW).unwrap();
    h.look_now("bot", "two", "claude", false, NOW + 4 * DAY).unwrap();
    let again = h.suggest("bot", "two", &s, NOW + 4 * DAY).unwrap();
    assert_ne!(again, first);
    assert_eq!(h.suggestions("bot", &Owner, NOW + 4 * DAY).unwrap(), [(again, "Review PR 12".to_string())]);
    denied!(h.resolve_suggestion("bot", &Owner, first, true, NOW + 4 * DAY), "no_longer_listed");
}

/// WPA2-R6: a closed item reopens only to Planned or Working (Orca `assertBotItemOpen`), and
/// reopening clears its close note (`writeStatus`).
#[test]
fn closed_item_reopens_only_to_planned_or_working() {
    let (_d, h) = profile();
    h.add_item("r", "i", "Ship", 1).unwrap();
    let close = Close { to: Status::Done, note: Some("shipped"), reason: None, force: false };
    let rev = h.close_item("i", Writer::Chat("r"), &close, &[], &[]).unwrap();
    denied!(h.change_item("i", rev, Status::Waiting, ""), "item_closed");
    h.change_item("i", rev, Status::Working, "").unwrap();
    assert_eq!(h.close_note("i").unwrap(), None);
}

/// WPA2-R7: Send again on a card whose chat is gone is `run_not_found`, not a storage error.
#[test]
fn send_again_without_its_chat_is_not_found() {
    let (_d, h) = profile();
    h.not_started("gone", "run", "text").unwrap();
    denied!(h.send_again("gone", &Owner, "bot", "run"), "run_not_found");
}

/// WPA2-R8: an end for a run that never existed counts nothing, and a run released before it
/// ended is a failure, not a success that resets the streak.
#[test]
fn tidy_streak_counts_only_real_runs() {
    let (_d, h) = profile();
    for i in 0..9 {
        let session = format!("s{i}");
        h.tidy_now("bot", "claude", false, false, &session, NOW + i).unwrap();
        assert!(!h.end_tidy("bot", &session, NOW + i, Some("failed")).unwrap());
    }
    assert!(!h.end_tidy("bot", "bogus", NOW + 20, Some("failed")).unwrap());
    assert!(h.tidy_on("bot").unwrap());
    h.tidy_now("bot", "claude", false, false, "s9", NOW + 30).unwrap();
    h.release_tidy("bot", "s9").unwrap();
    h.tidy_now("bot", "claude", false, false, "s10", NOW + 40).unwrap();
    assert!(h.end_tidy("bot", "s10", NOW + 41, Some("failed")).unwrap());
}

/// WPA2-R9: who started a dispatch is its newest binding, whatever the generations.
#[test]
fn started_by_is_the_newest_binding() {
    let (_d, h) = profile();
    h.create_room("r2", "bot2").unwrap();
    h.add_item("r2", "theirs", "Plan", 1).unwrap();
    let bind = |bot, address| Bind { bot, source: "slack", address, task: "t", dispatch: "D", host: "local" };
    for _ in 0..3 {
        let row = h.bind_work(&bind("bot2", "x")).unwrap().unwrap();
        h.close_work(row.at, CloseReason::Stopped).unwrap();
    }
    h.bind_work(&bind("bot", "y")).unwrap().unwrap();
    h.link_item("theirs", Writer::Chat("r"), &[(LinkKind::Dispatch, "D")]).unwrap();
}

/// WPA2-R10: an unknown work row is `not_found`, not a storage error.
#[test]
fn unknown_work_row_is_not_found() {
    let (_d, h) = profile();
    denied!(h.work_closed(WorkRef { row: 99, generation: 1 }), "not_found");
}

/// WPA2-R11: a Forget leaves no earlier full text of the note behind.
#[test]
fn forgotten_fact_leaves_no_old_revision() {
    let (d, h) = profile();
    h.edit_memory("bot", &Owner, 0, "- Alice is on medical leave\n- deploys nightly\n", NOW).unwrap();
    assert!(h.forget_memory("bot", &Owner, "Alice is on medical leave", NOW + 1).unwrap());
    drop(h);
    let db = rusqlite::Connection::open(database(d.path()).unwrap()).unwrap();
    let old: i64 = db
        .query_row("SELECT count(*) FROM notes WHERE body LIKE '%medical%'", [], |r| r.get(0))
        .unwrap();
    assert_eq!(old, 0);
}

/// WPA2-R12: runs a restart cut off end as unfinished (Orca `closeAbandoned`) and hold nothing,
/// and their late writes stay fenced.
#[test]
fn restart_ends_abandoned_runs() {
    let (d, h) = profile();
    h.tidy_now("bot", "claude", false, false, "tidy", NOW).unwrap();
    h.look_now("bot", "look", "claude", false, NOW).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    h.abandon_runs(NOW + 1).unwrap();
    h.tidy_now("bot", "claude", false, false, "tidy2", NOW + 2).unwrap();
    h.look_now("bot", "look2", "claude", false, NOW + 2).unwrap();
    denied!(h.apply_tidy("bot", "tidy", 0, "- late\n", NOW + 3), "fenced");
    let s = Suggestion { title: "Late", why: "", ask: "go", link: None };
    denied!(h.suggest("bot", "look", &s, NOW + 3), "not_a_look");
}

/// WPA2-R13: a look that failed leaves the earlier suggestions open (Orca `endRun` with an error).
#[test]
fn a_failed_look_keeps_earlier_suggestions() {
    let (_d, h) = profile();
    let s = Suggestion { title: "Review PR 12", why: "", ask: "review", link: None };
    h.look_now("bot", "one", "claude", false, NOW).unwrap();
    let id = h.suggest("bot", "one", &s, NOW).unwrap();
    h.end_look("bot", "one", NOW + 1, None).unwrap();
    h.look_now("bot", "two", "claude", false, NOW + 2).unwrap();
    h.end_look("bot", "two", NOW + 3, Some("crashed")).unwrap();
    assert_eq!(h.suggestions("bot", &Owner, NOW + 4).unwrap(), [(id, "Review PR 12".to_string())]);
}

/// WPA2-R14: Look now is refused for a paused bot and while Look Around is off (Orca `lookNow`).
#[test]
fn look_now_refuses_paused_and_off() {
    let (_d, h) = profile();
    denied!(h.look_now("bot", "one", "claude", true, NOW), "paused");
    let off = LookSetting { on: false, every: Preset::Four, weekdays_only: true, focus: "" };
    h.set_look_around("bot", &Owner, &off, NOW).unwrap();
    denied!(h.look_now("bot", "one", "claude", false, NOW), "off");
}

/// WPA2-R15: a link naming a credential in its userinfo or a parameter is refused
/// (`linkCarriesCredential`).
#[test]
fn links_carrying_credentials_are_refused() {
    let (_d, h) = profile();
    h.look_now("bot", "one", "claude", false, NOW).unwrap();
    for link in ["https://u:p@example.com/x", "https://example.com/x?sig=abc", "https://example.com/#access_token=x"] {
        let s = Suggestion { title: "Open it", why: link, ask: "go", link: Some(link) };
        denied!(h.suggest("bot", "one", &s, NOW), "secret");
    }
    let s = Suggestion { title: "Docs", why: "", ask: "go", link: Some("https://example.com/docs?page=2") };
    h.suggest("bot", "one", &s, NOW).unwrap();
}

/// WPA2-R16: Look Around's focus is readable back and refuses a credential.
#[test]
fn look_focus_is_kept_and_checked() {
    let (_d, h) = profile();
    let set = LookSetting { on: true, every: Preset::Two, weekdays_only: false, focus: "release blockers" };
    h.set_look_around("bot", &Owner, &set, NOW).unwrap();
    assert_eq!(h.look_focus("bot", &Owner).unwrap(), "release blockers");
    denied!(h.look_focus("bot", &alice()), "denied");
    let secret = LookSetting { focus: "password: hunter2", ..set };
    denied!(h.set_look_around("bot", &Owner, &secret, NOW), "secret");
}

/// WPA2-R17: an end after the run already applied leaves it a success.
#[test]
fn an_end_after_apply_keeps_the_success() {
    let (_d, h) = profile();
    for i in 0..9 {
        let session = format!("s{i}");
        h.tidy_now("bot", "claude", false, false, &session, NOW + i).unwrap();
        h.end_tidy("bot", &session, NOW + i, Some("failed")).unwrap();
    }
    h.tidy_now("bot", "claude", false, false, "ok", NOW + 10).unwrap();
    h.apply_tidy("bot", "ok", 0, "- tidy\n", NOW + 11).unwrap();
    assert!(!h.end_tidy("bot", "ok", NOW + 12, Some("late error")).unwrap());
    h.tidy_now("bot", "claude", false, false, "s10", NOW + 13).unwrap();
    assert!(!h.end_tidy("bot", "s10", NOW + 14, Some("failed")).unwrap(), "the streak restarted at the success");
}
