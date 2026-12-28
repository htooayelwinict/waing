//! Row 07, memory, Look Around and Tidy.
use super::*;
use waing_bots_host::memory::*;
use waing_bots_host::turns::Audience::Owner;

const DAY: i64 = 86_400_000;
const HOUR: i64 = 3_600_000;
const NOW: i64 = 1_800_000_000_000;

fn seeded(h: &Host, text: &str) {
    h.edit_memory("bot", &Owner, 0, text, NOW).unwrap();
}
fn reword(h: &Host, from: &str, to: &str, at: i64) {
    let (rev, text) = h.memory("bot", &Owner).unwrap();
    h.edit_memory("bot", &Owner, rev, &text.replace(from, to), at)
        .unwrap();
}
fn rows(h: &Host, at: i64) -> Vec<HistoryRow> {
    h.memory_history("bot", &Owner, at).unwrap()
}

/// 07.01, Orca `bot-memory-editor-save.test.ts` "leaves the file as a later save wrote it when an
/// earlier save is recorded after it": the save that landed stands; the stale one changes nothing.
#[test]
fn later_save_stands() {
    let (_d, h) = profile();
    seeded(&h, "- a\n- b\n");
    let (rev, _) = h.memory("bot", &Owner).unwrap();
    h.edit_memory("bot", &Owner, rev, "- a\n", NOW + 1).unwrap();
    denied!(
        h.edit_memory("bot", &Owner, rev, "- a\n- b\n- c\n", NOW + 2),
        "memory_changed"
    );
    assert_eq!(h.memory("bot", &Owner).unwrap().1, "- a\n");
    let history = rows(&h, NOW + 3);
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].removed, ["- b"]);
    assert!(history[0].added.is_empty());
    assert_eq!(history[0].by, "owner");
}

/// 07.03, Orca "undoes the owner's rewording, putting the old words back where they were".
#[test]
fn undo_puts_old_words_back_in_place() {
    let (_d, h) = profile();
    let old = "# Memory\n- 2026-11-01 owner fact\n- 2026-11-02 deploys at noon\n- tail\n";
    seeded(&h, old);
    reword(&h, "deploys at noon", "deploys at 1pm", NOW + 1);
    let edit = rows(&h, NOW + 2)[0].id;
    assert!(h.undo_memory("bot", &Owner, edit, NOW + 2).unwrap());
    assert_eq!(h.memory("bot", &Owner).unwrap().1, old);
    assert_eq!(rows(&h, NOW + 3)[0].by, format!("undo:{edit}"));
}

/// 07.03, Orca `bot-memory-history.test.ts` "leaves an edit alone once its new words were changed
/// again or forgotten".
#[test]
fn undo_leaves_a_superseded_edit_alone() {
    let (_d, h) = profile();
    seeded(&h, "# Memory\n- releases on Monday\n");
    reword(&h, "Monday", "Tuesday", NOW + 1);
    reword(&h, "Tuesday", "Wednesday", NOW + 2);
    let first = rows(&h, NOW + 3)[1].id;
    assert!(!h.undo_memory("bot", &Owner, first, NOW + 3).unwrap());
    assert_eq!(
        h.memory("bot", &Owner).unwrap().1,
        "# Memory\n- releases on Wednesday\n"
    );

    let (_d, h) = profile();
    seeded(&h, "# Memory\n- releases on Monday\n");
    reword(&h, "Monday", "Tuesday", NOW + 1);
    assert!(
        h.forget_memory("bot", &Owner, "releases on Tuesday", NOW + 2)
            .unwrap()
    );
    let first = rows(&h, NOW + 3)[1].id;
    assert!(!h.undo_memory("bot", &Owner, first, NOW + 3).unwrap());
    assert_eq!(h.memory("bot", &Owner).unwrap().1, "# Memory\n");
}

/// 07.04, a Forget is a history row of its own, and can be undone.
#[test]
fn forget_is_undoable() {
    let (_d, h) = profile();
    let text = "# Memory\n- keep\n- drop\n";
    seeded(&h, text);
    assert!(h.forget_memory("bot", &Owner, "drop", NOW + 1).unwrap());
    assert!(!h.forget_memory("bot", &Owner, "drop", NOW + 1).unwrap());
    assert_eq!(h.memory("bot", &Owner).unwrap().1, "# Memory\n- keep\n");
    let forgot = rows(&h, NOW + 2)[0].id;
    assert!(h.undo_memory("bot", &Owner, forgot, NOW + 2).unwrap());
    assert_eq!(h.memory("bot", &Owner).unwrap().1, text);
    denied!(h.forget_memory("bot", &alice(), "keep", NOW), "denied");
}

/// 07.02, memory never holds a credential. Orca keeps the file and redacts history; the host
/// refuses the save instead, so nothing is cut out of what the owner wrote (WPA2-R1).
#[test]
fn a_save_holding_a_credential_is_refused() {
    let (_d, h) = profile();
    seeded(&h, "# Memory\n- 2026-11-01 owner fact\n");
    let before = h.memory("bot", &Owner).unwrap();
    let rows_before = rows(&h, NOW + 1).len();
    let text = format!("{}- 2026-11-06 staging password=hunter2\n- 2026-11-06 deploys run nightly\n", before.1);
    denied!(h.edit_memory("bot", &Owner, before.0, &text, NOW + 1), "secret");
    assert_eq!(h.memory("bot", &Owner).unwrap(), before);
    assert_eq!(rows(&h, NOW + 2).len(), rows_before);
    assert!(rows(&h, NOW + 2).iter().all(|r| !format!("{r:?}").contains("hunter2")));
}

/// 07.05, history keeps 90 days and at most 1,000 rows.
#[test]
fn history_is_bounded() {
    let (_d, h) = profile();
    seeded(&h, "- 0\n");
    for i in 1..=1000 {
        reword(&h, &format!("- {}", i - 1), &format!("- {i}"), NOW + i);
    }
    let all = rows(&h, NOW + 1001);
    assert_eq!(all.len(), 1000);
    assert_eq!(all[0].added, ["- 1000"]);
    assert!(rows(&h, NOW + 1001 + 91 * DAY).is_empty());
    assert_eq!(h.memory("bot", &Owner).unwrap().1, "- 1000\n");
}

fn tick(hour: u8, minute: u8) -> Tick<'static> {
    // 2026-12-02 is a Wednesday.
    Tick {
        zone: "UTC",
        day: 20_789,
        weekday: 3,
        hour,
        minute,
        now: 20_789 * DAY + i64::from(hour) * HOUR + i64::from(minute) * 60_000,
        armed_hours: 24 * 30,
        agent: "claude",
        paused: false,
        session: "look",
    }
}
fn setting(every: Preset) -> LookSetting<'static> {
    LookSetting {
        on: true,
        every,
        weekdays_only: true,
        focus: "",
    }
}

/// 07.12, Orca `bot-look-around-schedule.test.ts` "names the slot that runs, not one a recent
/// look skips": a look at 9:30 stands in for the 10:00 slot.
#[test]
fn recent_look_stands_in_for_the_slot() {
    let (_d, h) = profile();
    h.set_look_around("bot", &Owner, &setting(Preset::Two), 0)
        .unwrap();
    let early = tick(9, 30);
    h.look_now("bot", "manual", "claude", false, early.now).unwrap();
    h.end_look("bot", "manual", early.now + 4 * 60_000, None).unwrap();
    assert_eq!(h.look("bot", &tick(10, 0)).unwrap(), None);
    assert_eq!(h.look("bot", &tick(12, 0)).unwrap(), Some(12));
}

/// 07.08, 07.09 and 07.13: weekdays only can be turned off; focus is at most 500 characters;
/// turning Look Around on stamps when, so a slot before it is never caught up.
#[test]
fn look_around_setting() {
    let (_d, h) = profile();
    let saturday = Tick {
        weekday: 6,
        day: 20_792,
        now: 20_792 * DAY + 9 * HOUR,
        ..tick(9, 0)
    };
    assert_eq!(h.look("bot", &saturday).unwrap(), None);
    let all_week = LookSetting {
        weekdays_only: false,
        ..setting(Preset::Four)
    };
    h.set_look_around("bot", &Owner, &all_week, 0).unwrap();
    assert_eq!(h.look("bot", &saturday).unwrap(), Some(8));
    let long = "f".repeat(501);
    denied!(
        h.set_look_around("bot", &Owner, &LookSetting { focus: &long, ..all_week }, 0),
        "invalid_argument"
    );
    denied!(h.set_look_around("bot", &alice(), &all_week, 0), "denied");
    // Off, then on again at 12:30: the 12:00 slot is from before and is never caught up.
    let off = LookSetting { on: false, ..all_week };
    h.set_look_around("bot2", &Owner, &off, 0).unwrap();
    let on_at = tick(12, 30).now;
    h.set_look_around("bot2", &Owner, &all_week, on_at).unwrap();
    assert_eq!(h.look("bot2", &tick(13, 0)).unwrap(), None);
    assert_eq!(h.look("bot2", &tick(16, 5)).unwrap(), Some(16));
}

fn idea<'a>(title: &'a str) -> Suggestion<'a> {
    Suggestion {
        title,
        why: "it waits on you",
        ask: "Look at it",
        link: None,
    }
}

/// 07.14, Orca `suggest`: five per look, a repeat in the same look refused, a dismissed one
/// refused for 30 days, a secret-looking one refused, and only a look's run suggests.
#[test]
fn suggestions_are_bounded() {
    let (_d, h) = profile();
    denied!(h.suggest("bot", "nobody", &idea("x"), NOW), "not_a_look");
    h.look_now("bot", "run", "codex", false, NOW).unwrap();
    for i in 0..5 {
        h.suggest("bot", "run", &idea(&format!("Item {i}")), NOW)
            .unwrap();
    }
    denied!(h.suggest("bot", "run", &idea("Item 5"), NOW), "full");
    h.end_look("bot", "run", NOW + 1, None).unwrap();
    denied!(h.suggest("bot", "run", &idea("late"), NOW + 2), "not_a_look");
    h.look_now("bot", "run2", "codex", false, NOW + 10).unwrap();
    let id = h.suggest("bot", "run2", &idea("Review PR"), NOW + 10).unwrap();
    denied!(
        h.suggest("bot", "run2", &idea("review   pr"), NOW + 10),
        "repeated"
    );
    h.resolve_suggestion("bot", &Owner, id, false, NOW + 11)
        .unwrap();
    denied!(h.look_now("bot", "run3", "codex", false, NOW + 12), "running");
    h.end_look("bot", "run2", NOW + 13, None).unwrap();
    h.look_now("bot", "run3", "codex", false, NOW + 20).unwrap();
    denied!(
        h.suggest("bot", "run3", &idea("Review PR"), NOW + 20),
        "dismissed"
    );
    denied!(
        h.suggest(
            "bot",
            "run3",
            &Suggestion {
                ask: "use token=abc123",
                ..idea("Rotate")
            },
            NOW + 20
        ),
        "secret"
    );
    h.end_look("bot", "run3", NOW + 21, None).unwrap();
    h.look_now("bot", "run4", "codex", false, NOW + 31 * DAY).unwrap();
    h.suggest("bot", "run4", &idea("Review PR"), NOW + 31 * DAY)
        .unwrap();
    denied!(h.look_now("bot", "run5", "gemini", false, NOW), "unsupported");
}

/// 07.15, Orca `resolve`: Start or Dismiss moves an open suggestion out of open exactly once.
#[test]
fn suggestion_resolves_once() {
    let (_d, h) = profile();
    h.look_now("bot", "run", "claude", false, NOW).unwrap();
    let a = h.suggest("bot", "run", &idea("A"), NOW).unwrap();
    let b = h.suggest("bot", "run", &idea("B"), NOW).unwrap();
    h.resolve_suggestion("bot", &Owner, a, true, NOW).unwrap();
    denied!(
        h.resolve_suggestion("bot", &Owner, a, false, NOW),
        "already_started"
    );
    h.resolve_suggestion("bot", &Owner, b, false, NOW).unwrap();
    denied!(
        h.resolve_suggestion("bot", &Owner, b, true, NOW),
        "already_dismissed"
    );
    denied!(
        h.resolve_suggestion("bot", &Owner, 999, true, NOW),
        "not_found"
    );
    denied!(h.resolve_suggestion("bot", &alice(), a, true, NOW), "denied");
    assert!(h.suggestions("bot", &Owner, NOW).unwrap().is_empty());
    // A later look that ends replaces what an earlier one left open.
    let c = h.suggest("bot", "run", &idea("C"), NOW).unwrap();
    h.end_look("bot", "run", NOW + 1, None).unwrap();
    h.look_now("bot", "next", "claude", false, NOW + 2).unwrap();
    h.end_look("bot", "next", NOW + 3, None).unwrap();
    denied!(
        h.resolve_suggestion("bot", &Owner, c, true, NOW + 4),
        "no_longer_listed"
    );
}

fn night(now: i64) -> Tidy<'static> {
    Tidy {
        slot: 864_000_000,
        now,
        weekly: false,
        busy: false,
        paused: false,
        since: 1,
        session: "tidy",
    }
}

/// 07.17, Orca `tidyNowRefusal`: an unknown agent, a paused bot, a running tidy, a busy bot.
#[test]
fn tidy_now_refusals() {
    let (_d, h) = profile();
    denied!(h.tidy_now("bot", "nonesuch", false, false, "s", NOW), "unsupported");
    denied!(h.tidy_now("bot", "claude", true, false, "s", NOW), "paused");
    denied!(h.tidy_now("bot", "claude", false, true, "s", NOW), "busy");
    h.tidy_now("bot", "claude", false, false, "s", NOW).unwrap();
    denied!(h.tidy_now("bot", "claude", false, false, "t", NOW), "running");
    h.end_tidy("bot", "s", NOW + 1, None).unwrap();
    h.tidy_now("bot", "codex", false, false, "t", NOW + 2).unwrap();
}

/// 07.19, Orca `bot-memory-tidy-up-failures.test.ts` "reports Orca turning it off once a new streak
/// reaches the limit": ten failures in a row turn Tidy off; an owner turn-on starts a new streak.
#[test]
fn ten_failures_turn_tidy_off() {
    let (_d, h) = profile();
    for i in 0..10 {
        let session = format!("s{i}");
        h.tidy_now("bot", "claude", false, false, &session, NOW + i)
            .unwrap();
        let off = h.end_tidy("bot", &session, NOW + i, Some("model failed")).unwrap();
        assert_eq!(off, i == 9);
    }
    assert!(!h.tidy_on("bot").unwrap());
    assert!(!h.tidy("bot", &night(864_000_000 + 2 * HOUR)).unwrap());
    h.set_tidy("bot", &Owner, true, NOW + 100).unwrap();
    assert!(h.tidy_on("bot").unwrap());
    h.tidy_now("bot", "claude", false, false, "again", NOW + 101)
        .unwrap();
    assert!(!h.end_tidy("bot", "again", NOW + 102, Some("x")).unwrap());
}

/// 07.20 and 07.21, Orca `bot-memory-tidy-up-runner.test.ts` "bounds stalled apply runs, fences late
/// writers, preserves same-bot ownership, and lets other bots progress".
#[test]
fn stalled_tidy_is_bounded_and_fenced() {
    let (_d, h) = profile();
    seeded(&h, "- keep\n");
    h.tidy_now("bot", "claude", false, false, "slow", NOW).unwrap();
    h.tidy_now("other", "claude", false, false, "fast", NOW + 50_000)
        .unwrap();
    // The slow apply passes its bound: its run ends, but the bot stays held until it settles.
    h.expire_tidy(NOW + 61_000).unwrap();
    denied!(h.tidy_now("bot", "claude", false, false, "again", NOW + 62_000), "running");
    let (rev, _) = h.memory("bot", &Owner).unwrap();
    denied!(
        h.apply_tidy("bot", "slow", rev, "- tidied\n", NOW + 63_000),
        "fenced"
    );
    assert_eq!(h.memory("bot", &Owner).unwrap().1, "- keep\n");
    h.release_tidy("bot", "slow").unwrap();
    h.tidy_now("bot", "claude", false, false, "again", NOW + 64_000)
        .unwrap();
    // The other bot's run, inside its bound, applies.
    h.apply_tidy("other", "fast", 0, "- learned\n", NOW + 65_000)
        .unwrap();
    assert_eq!(h.memory("other", &Owner).unwrap().1, "- learned\n");
    assert_eq!(h.memory_history("other", &Owner, NOW + 65_001).unwrap()[0].by, "tidy");
    // An applied run is over: applying again is fenced.
    denied!(
        h.apply_tidy("other", "fast", 1, "- again\n", NOW + 66_000),
        "fenced"
    );
    // A busy bot at begin does not start (07.20).
    denied!(h.tidy_now("third", "claude", false, true, "x", NOW), "busy");
}
