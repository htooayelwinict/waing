#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{runs::*, session_adapter::*, turns::*};
use std::{
    future::Future,
    task::{Context as Task, Poll, Waker},
};
fn ready<T>(f: impl Future<Output = T>) -> T {
    let Poll::Ready(v) = std::pin::pin!(f).poll(&mut Task::from_waker(Waker::noop())) else {
        panic!("double blocked")
    };
    v
}
#[derive(Default)]
struct Double {
    seen: Vec<Context>,
    rejected: bool,
}
impl BotSession for Double {
    type SessionId = u32;
    type Cursor = u64;
    type TurnRequest = u8;
    type Receipt = u8;
    type EventStream = (u32, u64);
    type Error = &'static str;
    async fn start(&mut self, c: Context, r: u8) -> Result<u8, Self::Error> {
        self.seen.push(c);
        if self.rejected {
            Err("conflict")
        } else {
            Ok(r)
        }
    }
    async fn resume(&mut self, id: u32, c: u64) -> Result<(u32, u64), Self::Error> {
        Ok((id, c))
    }
}
#[test]
fn defaults_and_skip() {
    assert!(Policy::default().enabled());
    for p in [
        Policy {
            enabled: Some(false),
            ..Default::default()
        },
        Policy {
            team_blocked: true,
            ..Default::default()
        },
    ] {
        assert!(!p.enabled());
        assert_eq!(p.admit(Action::Manage), Ok(()));
        for a in [Action::Create, Action::Chat, Action::Schedule] {
            assert_eq!(p.admit(a), Err(Denied::Disabled))
        }
    }
}
#[test]
fn sidebar_keeps_rooms_and_scopes_before_paging() {
    let row = Row {
        host: "a",
        viewer: "v",
        name: "z",
        ..Default::default()
    };
    let rows = [
        Row { host: "b", ..row },
        Row {
            viewer: "other",
            ..row
        },
        Row {
            paused: true,
            ..row
        },
        Row {
            asleep: true,
            ..row
        },
        Row {
            room: true,
            asleep: true,
            name: "room",
            ..row
        },
        row,
    ];
    let v = View {
        hide_paused: true,
        hide_sleeping: true,
        ..Default::default()
    };
    assert_eq!(v.page(&rows, "a", "v", 0, 1), [&rows[4]]);
    assert_eq!(v.page(&rows, "a", "v", 1, 9), [&row])
}
#[test]
fn shutdown_pre_and_post_install() {
    let count = std::cell::Cell::new(0);
    let mut h = StructuredHost::default();
    let stop = std::cell::Cell::new(true);
    assert_eq!(
        ready(h.require(true, &stop, || async { || Some(1) })),
        Err(Denied::Shutdown)
    );
    stop.set(false);
    assert_eq!(
        ready(h.require(true, &stop, || async {
            stop.set(true);
            || {
                count.set(count.get() + 1);
                Some(2)
            }
        })),
        Err(Denied::Shutdown)
    );
    assert_eq!(count.get(), 0);
    assert_eq!(
        ready(h.require(false, &stop, || async { || Some(3) })),
        Ok(&mut 3)
    );
    assert_eq!(
        ready(h.require(false, &stop, || async { || None })),
        Ok(&mut 3)
    );
    assert_eq!(
        ready(StructuredHost::<u8>::default().require(false, &stop, || async { || None })),
        Err(Denied::Unavailable)
    )
}
#[test]
fn side_agent_and_home_defaults() {
    assert_eq!(route("claude", Chat::NewHome, &[]), Ok("claude"));
    assert_eq!(route("claude", Chat::Existing("codex"), &[]), Ok("codex"));
    assert_eq!(route("claude", Chat::SharedSide("pi"), &["pi"]), Ok("pi"));
    assert_eq!(
        route("claude", Chat::SharedSide("pi"), &[]),
        Err(Denied::Agent)
    );
    assert_eq!(
        route("claude", Chat::Existing("unknown"), &[]),
        Err(Denied::Agent)
    );
}
#[test]
fn follow_up_requires_steer_capability() {
    assert_eq!(follow_up(false, true), FollowUp::Steer);
    assert_eq!(follow_up(true, true), FollowUp::Queue);
    assert_eq!(follow_up(false, false), FollowUp::Queue)
}
#[test]
fn registry_is_not_model_availability() {
    assert_eq!(AGENTS.len(), 25);
    assert_eq!(
        AGENTS
            .iter()
            .copied()
            .filter(|a| wakes(a))
            .collect::<Vec<_>>(),
        ["claude", "antigravity", "grok", "qwen-code", "codebuddy"]
    );
    assert!(!wakes("waing"))
}
#[test]
fn restart_excludes_interruption_and_unknown() {
    let r = Restoration::Idle;
    assert!(r.wake(true, false, true));
    for x in [
        Restoration::Cut,
        Restoration::Unknown,
        Restoration::Continued,
        Restoration::GoneCut,
    ] {
        assert!(!x.wake(true, false, true))
    }
    assert!(!r.wake(true, true, true));
    assert!(!r.wake(false, false, true));
    assert!(!r.wake(true, false, false))
}
#[test]
fn kickoff_retry_only_after_unanswered_end() {
    use Dispatch::*;
    assert!(retry(&[Accepted], 1, false, false, false));
    assert!(retry(&[Rejected], 0, false, false, false));
    assert!(retry(&[Recovered], 0, false, false, false));
    for d in [Pending, Accepted, Other] {
        assert!(!retry(&[d], 0, false, false, false))
    }
    assert!(!retry(&[Accepted, Accepted], 2, false, false, false));
    assert!(!retry(&[Accepted], 1, true, false, false));
    assert!(!retry(&[Accepted], 1, false, true, false));
    assert!(retry(&[Accepted, OtherRejected], 1, false, false, true))
}
fn scope(id: &str) -> Scope {
    Scope {
        host: "local".into(),
        bot: "bot".into(),
        session: id.into(),
        audience: Audience::Owner,
    }
}
fn notes() -> Vec<Note> {
    use Section::*;
    [Question, Work, Recent, Skills, Memory, Soul, First, Rules]
        .into_iter()
        .map(|kind| Note {
            scope: scope("h"),
            kind,
            text: format!("{kind:?}"),
        })
        .collect()
}
#[test]
fn session_context_order_resume_and_rewind() {
    let mut t = Turns::default();
    let mut s = Double::default();
    let h = scope("h");
    assert_eq!(
        ready(t.start(&mut s, &h, Policy::default(), Input::Person, &notes(), 7)),
        Ok(7)
    );
    assert_eq!(
        s.seen[0].text,
        "Rules\n\nFirst\n\nSoul\n\nMemory\n\nSkills\n\nRecent\n\nWork\n\nQuestion"
    );
    ready(t.start(&mut s, &h, Policy::default(), Input::Person, &notes(), 8)).unwrap();
    assert_eq!(s.seen[1].text, "First\n\nWork\n\nQuestion");
    assert_eq!(ready(t.resume(&mut s, &h, 4, 9)), Ok((4, 9)));
    ready(t.start(&mut s, &h, Policy::default(), Input::Mail, &notes(), 9)).unwrap();
    assert_eq!(
        s.seen[2].text,
        "Rules\n\nFirst\n\nSoul\n\nMemory\n\nSkills\n\nQuestion"
    );
    ready(t.start(&mut s, &h, Policy::default(), Input::Mail, &notes(), 10)).unwrap();
    assert_eq!(s.seen[3].text, "First\n\nQuestion")
}
#[test]
fn no_cross_chat_memory_or_owner_questions() {
    let mut t = Turns::default();
    let mut s = Double::default();
    let mut n = notes();
    let mut peer = scope("side");
    peer.audience = Audience::Teammate("p".into());
    n.extend(notes().into_iter().map(|mut x| {
        x.scope = peer.clone();
        x
    }));
    ready(t.start(
        &mut s,
        &scope("other"),
        Policy::default(),
        Input::Person,
        &n,
        1,
    ))
    .unwrap();
    assert_eq!(s.seen[0].text, "");
    ready(t.start(&mut s, &peer, Policy::default(), Input::Person, &n, 2)).unwrap();
    assert_eq!(s.seen[1].text, "Rules\n\nSoul\n\nMemory\n\nSkills\n\nWork");
    ready(t.start(
        &mut s,
        &scope("h"),
        Policy::default(),
        Input::Automation,
        &n,
        3,
    ))
    .unwrap();
    assert!(!s.seen[2].text.contains("Question"))
}
#[test]
fn failed_start_keeps_context_and_policy_rechecked() {
    let mut t = Turns::default();
    let mut s = Double::default();
    let h = scope("h");
    assert_eq!(
        ready(t.start(
            &mut s,
            &h,
            Policy {
                team_blocked: true,
                ..Default::default()
            },
            Input::Person,
            &notes(),
            1
        )),
        Err(StartError::Disabled)
    );
    assert!(s.seen.is_empty());
    s.rejected = true;
    assert_eq!(
        ready(t.start(&mut s, &h, Policy::default(), Input::Person, &notes(), 1)),
        Err(StartError::Sdk("conflict"))
    );
    s.rejected = false;
    ready(t.start(&mut s, &h, Policy::default(), Input::Person, &notes(), 1)).unwrap();
    assert!(s.seen[1].text.contains("Memory"))
}
#[test]
fn first_run_owner_reply_before_end() {
    let mut h = Hooks::default();
    assert_eq!(h.reply("s", 1, "h", true), [Hook::Unread, Hook::NoteReply]);
    assert_eq!(h.reply("h", 2, "h", false), [Hook::Unread, Hook::NoteReply]);
    assert_eq!(
        h.reply("h", 3, "h", true),
        [Hook::Unread, Hook::NoteReply, Hook::EndFirst]
    );
    assert!(h.reply("h", 3, "h", true).is_empty());
    assert_eq!(h.reply("h", 4, "h", true), [Hook::Unread, Hook::NoteReply])
}
#[test]
fn terminal_once_and_own_turn_only() {
    let mut w = Watch::new("h", "op", "hash");
    let mut hooks = Hooks::default();
    let event = Observation {
        session: "h",
        message: "op",
        fingerprint: "hash",
        turn: 5,
        state: State::Success,
        prose: "answer",
        ..Default::default()
    };
    assert_eq!(
        w.observe(
            Observation {
                message: "other",
                ..event
            },
            &mut hooks
        ),
        None
    );
    assert_eq!(
        w.observe(
            Observation {
                asking: true,
                ..event
            },
            &mut hooks
        ),
        None
    );
    assert_eq!(w.observe(event, &mut hooks), Some(End::Success("answer")));
    assert_eq!(w.observe(event, &mut hooks), None);
    assert_eq!(hooks.end("h", 5, End::Interrupted), []);
    assert_eq!(hooks.records.len(), 1);
    assert_eq!(hooks.records[0].2, End::Success("answer"));
    assert_eq!(
        hooks.end("side", 5, End::Interrupted),
        [Hook::Settle, Hook::CloseTask]
    )
}
#[test]
fn shared_failure_and_cut() {
    let e = Observation {
        session: "h",
        message: "op",
        fingerprint: "hash",
        turn: 1,
        state: State::Success,
        prose: "private",
        shared: true,
        ..Default::default()
    };
    let check = |x| Watch::new("h", "op", "hash").observe(x, &mut Hooks::default());
    assert_eq!(check(e), Some(End::Shared));
    assert_eq!(
        check(Observation {
            state: State::Failure,
            ..e
        }),
        Some(End::Failure(""))
    );
    assert_eq!(
        check(Observation {
            state: State::Interrupted,
            ..e
        }),
        Some(End::Interrupted)
    );
    assert_eq!(
        check(Observation {
            fingerprint: "new",
            ..e
        }),
        Some(End::Edited)
    );
    assert_eq!(
        check(Observation {
            state: State::Queued,
            ..e
        }),
        None
    );
    assert_eq!(
        check(Observation {
            state: State::Removed,
            ..e
        }),
        Some(End::Removed)
    )
}
#[test]
fn reset_carries_order_and_drops_unread() {
    let card = Card {
        id: "a",
        sender: "p",
        images: vec!["img"],
        hold: Some("held"),
        steer: true,
        ..Default::default()
    };
    let mut old = Home {
        id: "old",
        agent: "pi",
        unread: true,
        cards: vec![
            card.clone(),
            Card {
                id: "edit",
                editing: true,
                ..Default::default()
            },
            Card {
                id: "delivery",
                connector: true,
                ..Default::default()
            },
            Card {
                id: "b",
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut next = Home {
        id: "next",
        agent: "claude",
        ..Default::default()
    };
    assert!(!old.replace("stale", &mut next));
    assert!(old.replace("old", &mut next));
    assert_eq!(
        next.cards,
        [
            Card {
                steer: false,
                ..card
            },
            Card {
                id: "b",
                ..Default::default()
            }
        ]
    );
    assert_eq!(old.cards.iter().map(|x| x.id).collect::<Vec<_>>(), ["edit"]);
    assert!(!old.unread);
    assert!(!old.replace("old", &mut next))
}
#[test]
fn names_use_first_gap_and_reject_duplicates() {
    use waing_bots_wire::{Actor, Command, read_frame};
    // Use the runner's private scratch hierarchy for the writable profile.
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let host = waing_bots_host::open(&root).unwrap();
    let create = |rev, name: &str| {
        let data=serde_json::to_vec(&serde_json::json!({"action":"bots.create","target":"local","expected_revision":rev,"major":1,"operation_id":format!("create{rev}"),"name":name})).unwrap();
        let frame = [&(data.len() as u32).to_be_bytes()[..], &data].concat();
        let request = read_frame(&mut &frame[..]).unwrap();
        let actor = Actor {
            bot: "local".into(),
            grant_revision: 0,
            host: "local".into(),
            origin: "terminal".into(),
            person: "owner".into(),
            policy_revision: 0,
            role: "owner".into(),
            tenant: "local".into(),
        };
        host.apply(Command { actor, request })
    };
    create(0, "New BOT").unwrap();
    create(1, "New bot 3").unwrap();
    create(2, " ").unwrap();
    assert_eq!(create(3, " NEW BOT 2 ").unwrap_err().code, "bot_name_taken");
}
#[test]
fn launch_defaults_dont_mix_models() {
    let own = Launch {
        effort: Some("high"),
        ..Default::default()
    };
    let defaults = Launch {
        model: Some("default"),
        ..Default::default()
    };
    assert_eq!(own.seed(defaults, true).model, Some("default"));
    assert_eq!(own.seed(defaults, false), own);
    let picked = Launch {
        model: Some("other"),
        ..Default::default()
    };
    assert_eq!(picked.seed(own, true), picked)
}
#[test]
fn stale_avatar_after_outfit_or_color() {
    let mut picture = Picture::default();
    let before = picture.stamp;
    picture.choose("A", "blue");
    picture.choose("A", "blue");
    assert_eq!(picture.stamp.revision, 2);
    assert!(!picture.upload(before, "old"));
    let current = picture.stamp;
    assert!(picture.upload(current, "first"));
    assert!(!picture.upload(current, "second"));
    assert_eq!(picture.image, Some("first"))
}
#[test]
fn switch_keeps_side() {
    let mut chats = Chats::default();
    let peer = Audience::Teammate("p".into());
    let home = scope("old");
    let mut p = scope("peer");
    p.audience = peer.clone();
    chats.open(home.clone(), "claude");
    chats.open(p.clone(), "claude");
    let mut side = scope("side");
    side.bot = "else".into();
    assert!(!chats.adopt(&home, side, "pi", true));
    assert!(!chats.adopt(
        &p,
        Scope {
            session: "next".into(),
            ..p.clone()
        },
        "pi",
        true
    ));
    assert!(!chats.adopt(&home, scope("new"), "pi", false));
    assert!(chats.adopt(&home, scope("new"), "pi", true));
    assert!(!chats.adopt(&home, scope("stale"), "codex", true));
    assert_eq!(chats.home(&home), Some(("new", "pi")));
    assert_eq!(chats.home(&p), Some(("peer", "claude")));
    assert_eq!(
        route(chats.home(&home).unwrap().1, Chat::Existing("codex"), &[]),
        Ok("codex")
    )
}
#[test]
fn search_and_seen_are_private() {
    let first = Listing {
        scope: scope("closed"),
        title: "Find",
        unread: true,
        origin: "",
        preview: "",
        group: false,
        content_match: false,
    };
    let mut other = first.clone();
    other.scope.audience = Audience::Teammate("p".into());
    let mut list = [
        other,
        first,
        Listing {
            scope: scope("active"),
            preview: "find",
            title: "",
            unread: false,
            origin: "",
            group: false,
            content_match: false,
        },
    ];
    assert_eq!(
        search(&list, &scope("old"), " FIND ", 1),
        (vec!["closed"], 1)
    );
    assert_eq!(search(&list, &scope("old"), " ", 1), (vec![], 0));
    mark_seen(&mut list, &scope("closed"));
    assert!(list[0].unread);
    assert!(!list[1].unread)
}
#[test]
fn carry_drops_agent_specific_options() {
    let mut old = Home {
        id: "old",
        agent: "pi",
        cards: vec![
            Card {
                id: "q",
                model: Some("m"),
                mode: Some("plan"),
                ..Default::default()
            },
            Card {
                id: "mail",
                mail: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    let mut next = Home {
        id: "new",
        agent: "codex",
        accepts_mode: true,
        ..Default::default()
    };
    assert!(old.replace("old", &mut next));
    assert_eq!(next.cards[0].model, None);
    assert_eq!(next.cards[0].mode, Some("plan"));
    assert_eq!(old.cards[0].id, "mail")
}
#[test]
fn background_uses_only_unsteered_descendants() {
    let second = WakeTurn {
        origin: 5,
        state: State::Success,
        prose: "second",
        steered: false,
    };
    let children = [
        second,
        WakeTurn {
            steered: true,
            prose: "steer",
            ..second
        },
        WakeTurn {
            origin: 2,
            prose: "other",
            ..second
        },
    ];
    let event = Observation {
        session: "h",
        message: "m",
        fingerprint: "f",
        turn: 5,
        state: State::Success,
        prose: "first",
        ..Default::default()
    };
    let mut w = Watch::new("h", "m", "f");
    let mut hooks = Hooks::default();
    assert_eq!(
        w.background(event, &children, true, false, &mut hooks),
        None
    );
    assert!(hooks.records.is_empty());
    assert_eq!(
        w.background(event, &children, false, false, &mut hooks),
        Some(End::Success("second"))
    );
    assert_eq!(hooks.records, [("h", 5, End::Success("second"))]);
}
#[test]
fn expired_wait_preserves_failure() {
    let event = Observation {
        session: "h",
        message: "m",
        fingerprint: "f",
        turn: 5,
        state: State::Success,
        prose: "first",
        ..Default::default()
    };
    let failed = WakeTurn {
        origin: 5,
        state: State::Failure,
        prose: "failed",
        steered: false,
    };
    let check = |children| {
        Watch::new("h", "m", "f").background(event, children, true, true, &mut Hooks::default())
    };
    assert_eq!(check(&[]), Some(End::TimedOut("first")));
    assert_eq!(check(&[failed]), Some(End::Failure("failed")))
}
#[test]
fn rewind_resends_home_files_once() {
    let mut t = Turns::default();
    let mut s = Double::default();
    let h = scope("h");
    ready(t.start(&mut s, &h, Policy::default(), Input::Person, &notes(), 1)).unwrap();
    t.rewind(&h);
    for id in 2..=3 {
        ready(t.start(&mut s, &h, Policy::default(), Input::Person, &notes(), id)).unwrap();
    }
    assert_eq!(
        s.seen[1].text,
        "First\n\nSoul\n\nMemory\n\nWork\n\nQuestion"
    );
    assert_eq!(s.seen[2].text, "First\n\nWork\n\nQuestion")
}
#[test]
fn linked_project_prefers_agents_folder() {
    let linked = project_skills(&["one"], &["two"]);
    assert_eq!(linked, ["one"]);
    assert_eq!(project_skills(&[], &["two"]), ["two"])
}
#[test]
fn waing_only_session_without_upstream_install() {
    let mut host = StructuredHost::default();
    let stop = std::cell::Cell::new(false);
    let session =
        ready(host.require(false, &stop, || async { || Some(Double::default()) })).unwrap();
    let mut turns = Turns::default();
    assert_eq!(route("waing", Chat::NewHome, &[]), Ok("waing"));
    assert_eq!(
        route("waing", Chat::Existing("waing"), &[]),
        Ok("waing")
    );
    assert!(!AGENTS.contains(&"waing"));
    assert!(!wakes("waing"));
    let receipt = ready(turns.start(
        session,
        &scope("h"),
        Policy::default(),
        Input::Person,
        &notes(),
        1,
    ))
    .unwrap();
    assert_eq!(receipt, 1);
    assert_eq!(session.seen[0].scope, scope("h"));
    assert_eq!(ready(turns.resume(session, &scope("h"), 8, 1)), Ok((8, 1)))
}
#[test]
fn returned_card_keeps_same_agent_effort_and_failed_hold() {
    let mut old = Home {
        id: "old",
        agent: "pi",
        cards: vec![Card {
            id: "q",
            effort: Some("high"),
            returned: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut new = Home {
        id: "new",
        agent: "pi",
        ..Default::default()
    };
    assert!(old.replace("old", &mut new));
    assert_eq!(new.cards[0].hold, Some("send_failed"));
    assert_eq!(new.cards[0].effort, Some("high"));
    assert!(!new.cards[0].returned)
}
#[test]
fn refusal_keeps_reason_without_creating_a_turn() {
    let mut h = Hooks::default();
    let mut w = Watch::new("h", "op", "f");
    let refusal = Observation {
        session: "h",
        message: "op",
        fingerprint: "f",
        state: State::Refused,
        rejection: Some("unavailable"),
        ..Default::default()
    };
    assert_eq!(
        w.observe(refusal, &mut h),
        Some(End::Refused(Some("unavailable")))
    );
    assert!(h.records.is_empty());
    assert_eq!(h.failures, [("h", "op", Some("unavailable"))]);
    assert_eq!(w.observe(refusal, &mut h), None)
}
