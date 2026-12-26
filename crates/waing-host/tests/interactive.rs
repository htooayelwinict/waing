use waing_host::contracts::{
    self, Config, Cursor, Decision, DecisionId, Observation, OperationId, Owner, SessionId,
    SessionKey, SessionSpec, Turn, TurnRequest,
};
use waing_host::interactive::*;
use waing_host::terminal;
use waing_host::{
    processes::State,
    terminal::Event::{Key, Paste},
};

fn ui() -> Session {
    let mut s = Session::new("s");
    s.model = "p/one".into();
    s
}

#[test]
fn unknown() {
    let mut s = ui();
    assert_eq!(
        s.submit("/does-not-exist"),
        Action::Notice(
            "Unknown command: /does-not-exist. Type /help for available commands.".into()
        )
    );
    assert_eq!(s.submit("/tmp/a"), Action::Prompt("/tmp/a".into()));
}

#[test]
fn multiline() {
    let mut s = ui();
    assert_eq!(
        s.submit("  /subagents review\nmore "),
        Action::Prompt("/subagents review\nmore".into())
    );
    assert_eq!(s.submit(" "), Action::None);
    assert_eq!(s.submit("/quit"), Action::Exit);
}

#[test]
fn session() {
    let mut s = ui();
    assert_eq!(
        s.submit("/session"),
        Action::Notice("Session\nID: s\nModel: p/one".into())
    );
    assert_eq!(s.submit("/new"), Action::Local("/new".into()));
    assert_eq!(
        s.submit("/name Release repair"),
        Action::Local("/name Release repair".into())
    );
}

#[test]
fn busy() {
    let mut s = ui();
    s.compacting = true;
    assert_eq!(
        s.submit("/clone"),
        Action::Notice("session command unavailable while compaction is active".into())
    );
    s.compacting = false;
    s.active = Some("t".into());
    assert_eq!(
        s.submit("/clone"),
        Action::Notice("session command unavailable while turn is active".into())
    );
}

#[test]
fn steering() {
    let mut s = ui();
    s.active = Some("t".into());
    assert_eq!(s.submit("more"), Action::Steer("t".into(), "more".into()));
}

#[test]
fn extensions() {
    let mut s = ui();
    s.active = Some("t".into());
    s.extensions.push("ext".into());
    s.skills.push("skill".into());
    assert_eq!(s.submit("/ext"), Action::Local("/ext".into()));
    assert_eq!(
        s.submit("/skill x"),
        Action::Queue("t".into(), "/skill x".into())
    );
    assert_eq!(s.submit("/agents"), Action::Local("/agents".into()));
}

#[test]
fn help() {
    let mut s = ui();
    s.supported.extend(["resume".into(), "processes".into()]);
    let Action::Notice(t) = s.submit("/help") else {
        panic!("help went to model")
    };
    assert!(t.contains("/resume - Switch to a previous session."));
    assert!(t.contains("/processes - Inspect and control managed processes."));
}

/// Help lists what this session can do and nothing it cannot.
#[test]
fn help_lists_only_commands_that_work() {
    let mut s = ui();
    let Action::Notice(t) = s.submit("/help") else {
        panic!("help went to model")
    };
    assert_eq!(
        t,
        "TUI commands\n/help - Show this help.\n/session - Show active session details.\n/motion [on|off] - Inspect or change restrained TUI motion for this process.\n/exit or /quit - Exit the interactive session."
    );
    for missing in [
        "/resume", "/new", "/fork", "/clone", "/tree", "/import", "/compact", "/bots", "/params",
    ] {
        assert!(!t.contains(missing), "{missing}: {t}");
    }
    // An owner that can switch, compact and open Bots adds exactly those.
    s.supported
        .extend(["bots".into(), "resume".into(), "compact".into()]);
    let Action::Notice(t) = s.submit("/help") else {
        panic!("help went to model")
    };
    for line in [
        "/bots - Open Bots and return to this session.",
        "/compact or /compress - Safely compress conversation context.",
        "/resume - Switch to a previous session.",
    ] {
        assert!(t.contains(line), "{line}: {t}");
    }
    assert!(!t.contains("deep"), "{t}");
}

/// /compact and /compress are session commands with Python's options; the
/// bare word and other spellings stay chat text.
#[test]
fn compact_commands_and_chat_text() {
    let mut s = ui();
    let compact = |focus: Option<&str>, deep| Action::Compact {
        focus: focus.map(String::from),
        deep,
    };
    assert_eq!(s.submit("/compact"), compact(None, false));
    assert_eq!(s.submit("/compress"), compact(None, false));
    assert_eq!(s.submit("/compact   "), compact(None, false));
    assert_eq!(
        s.submit("/compact keep the API notes"),
        compact(Some("keep the API notes"), false)
    );
    assert_eq!(s.submit("/compress DEEP"), compact(None, true));
    assert_eq!(
        s.submit("/compact deep tests"),
        compact(Some("tests"), true)
    );
    assert_eq!(s.submit("compact"), Action::Prompt("compact".into()));
    assert_eq!(s.submit(".sessions"), Action::Prompt(".sessions".into()));
    assert_eq!(
        s.submit("/sessions"),
        Action::Notice("Unknown command: /sessions. Type /help for available commands.".into())
    );
    // A running turn owns the history, as in Python.
    s.active = Some("t".into());
    assert_eq!(
        s.submit("/compact"),
        Action::Notice(
            "Compression failed: Compaction deferred until the active run completes".into()
        )
    );
}

/// Settings come from the owner: each choice is a request the owner made,
/// sent back unchanged, after a confirmation where the owner asks for one.
#[test]
fn bots_settings_return_the_owners_request() {
    let mut s = ui();
    s.bot_settings = vec![
        Setting {
            label: "Bots are on. Turn them off".into(),
            request: Some("off".into()),
            confirm: Some("Turn Bots off?".into()),
        },
        Setting {
            label: "New bot".into(),
            request: Some("create".into()),
            confirm: None,
        },
        Setting {
            label: "Avatar: unavailable, the Bots host does not offer it yet".into(),
            request: None,
            confirm: None,
        },
    ];
    let mut titles = vec![];
    let action = s.run("/bots", |p| {
        titles.push((p.title.clone(), p.items.clone()));
        match titles.len() {
            1 => Some(1),
            _ => Some(1),
        }
    });
    assert_eq!(action, Action::Bot("create".into()));
    assert_eq!(titles[1].0, "Bots · Settings");
    assert_eq!(
        titles[1].1,
        [
            "Bots are on. Turn them off",
            "New bot",
            "Avatar: unavailable, the Bots host does not offer it yet",
            "Back"
        ]
    );
    // A confirmation that is cancelled sends nothing.
    let mut n = 0;
    let action = s.run("/bots", |_| {
        n += 1;
        match n {
            1 => Some(1),
            2 => Some(0),
            _ => Some(1),
        }
    });
    assert_eq!(action, Action::None);
    let mut n = 0;
    let action = s.run("/bots", |p| {
        n += 1;
        if n == 3 {
            assert_eq!(
                (p.title.as_str(), p.items.clone()),
                (
                    "Turn Bots off?",
                    vec!["Confirm".to_string(), "Cancel".to_string()]
                )
            );
            assert!(p.typed, "Enter alone does not confirm");
        }
        Some(usize::from(n == 1))
    });
    assert_eq!(action, Action::Bot("off".into()));
    // An unavailable setting says why and sends nothing.
    let mut n = 0;
    let action = s.run("/bots", |_| {
        n += 1;
        Some(if n == 1 { 1 } else { 2 })
    });
    assert_eq!(
        action,
        Action::Notice("Avatar: unavailable, the Bots host does not offer it yet".into())
    );
    // Back and Escape send nothing.
    let mut n = 0;
    assert_eq!(
        s.run("/bots", |_| {
            n += 1;
            Some(if n == 1 { 1 } else { 3 })
        }),
        Action::None
    );
    let mut n = 0;
    assert_eq!(
        s.run("/bots", |_| {
            n += 1;
            if n == 1 { Some(1) } else { None }
        }),
        Action::None
    );
}

#[test]
fn completion() {
    let s = ui();
    assert_eq!(s.complete("/proc"), ["processes"]);
    assert_eq!(s.complete("/params reset top_p"), ["reset top_p"]);
}
fn key(s: &mut Session, k: &str) -> Action {
    s.input(Key(k.into()))
}

#[test]
fn paste() {
    let mut s = ui();
    s.input(Paste("abcd\r\nx\rabcdef".into()));
    assert_eq!(s.draft(), "abcd\nx\nabcdef");
    for _ in 0..3 {
        key(&mut s, "\x1b[D");
    }
    key(&mut s, "\x1b[A");
    assert_eq!(s.cursor(), 6);
    key(&mut s, "\x1b[A");
    assert_eq!(s.cursor(), 3);
    key(&mut s, "\x1b[45;5u");
    assert_eq!(s.draft(), "");
}

#[test]
fn enter() {
    let mut s = ui();
    key(&mut s, "a");
    key(&mut s, "\x1b[13;2u");
    key(&mut s, "b");
    assert_eq!(key(&mut s, "\r"), Action::Prompt("a\nb".into()));
    assert_eq!(s.draft(), "");
}

#[test]
fn history() {
    let mut s = ui();
    s.submit("older");
    s.submit("newest");
    s.replace("draft");
    key(&mut s, "\x1b[D");
    key(&mut s, "\x1b[A");
    assert_eq!(s.draft(), "newest");
    key(&mut s, "\x1b[45;5u");
    assert_eq!((s.draft(), s.cursor()), ("draft", 4));
    key(&mut s, "\x1b[A");
    assert_eq!(s.draft(), "newest");
    key(&mut s, "\x1b[B");
    assert_eq!(s.cursor(), 4);
}

#[test]
fn yank() {
    let mut s = ui();
    for v in ["old", "abc"] {
        s.replace(v);
        key(&mut s, "\x15");
    }
    key(&mut s, "\x19");
    assert_eq!(s.draft(), "abc");
    s.replace("new");
    key(&mut s, "\x1by");
    assert_eq!(s.draft(), "new");
    key(&mut s, "\x19");
    key(&mut s, "\x1by");
    assert_eq!(s.draft(), "newold");
}

#[test]
fn editing() {
    let mut s = ui();
    s.input(Paste("a\r\n\te\u{301}!".into()));
    key(&mut s, "\x1b[D");
    key(&mut s, "\x7f");
    assert_eq!(s.draft(), "a\n    !");
    assert!(!s.rows(1, 1).is_empty());
    key(&mut s, "\x1b");
    assert_eq!(s.draft(), "");
}

#[test]
fn cancellation() {
    let mut s = ui();
    s.active = Some("a".into());
    assert_eq!(key(&mut s, "\x03"), Action::Cancel("a".into()));
    assert_eq!(key(&mut s, "\x1b"), Action::None);
}

#[test]
fn focused() {
    let mut s = ui();
    s.active = Some("a".into());
    s.focused_job = Some("j".into());
    assert_eq!(key(&mut s, "\x1b"), Action::Interrupt("j".into()));
}

#[test]
fn tab() {
    let mut s = ui();
    key(&mut s, "/proc");
    key(&mut s, "\t");
    assert_eq!(s.draft(), "/processes ");
}

#[test]
fn bots() {
    let mut s = ui();
    s.active = Some("turn".into());
    s.replace("draft");
    key(&mut s, "\x1b[D");
    let mut shown = vec![];
    let result = s.run("/bots", |p| {
        shown.push(p.title.clone());
        match shown.len() {
            1 => Some(0),
            _ => None,
        }
    });
    assert_eq!(shown, ["Bots", "Bots · List"]);
    assert_eq!(result, Action::None);
    assert_eq!(
        (s.id.as_str(), s.active.as_deref(), s.draft(), s.cursor()),
        ("s", Some("turn"), "draft", 4)
    );
    assert_eq!(
        s.submit("continue"),
        Action::Steer("turn".into(), "continue".into())
    );
}

#[test]
fn model() {
    let mut s = ui();
    s.models = vec!["p/one".into(), "p/two".into()];
    assert_eq!(
        s.run("/model", |p| {
            assert_eq!(p.items, ["p/one (current)", "p/two"]);
            Some(1)
        }),
        Action::Model("p/two".into())
    );
    assert_eq!(
        s.run("/model TWO", |_| panic!()),
        Action::Model("p/two".into())
    );
    assert_eq!(s.run("/model", |_| None), Action::None);
}

#[test]
fn auth() {
    let mut s = ui();
    s.providers = vec!["test".into()];
    assert_eq!(
        s.run("/login", |p| {
            if p.title == "Select authentication method:" {
                assert_eq!(p.items, ["Use a subscription", "Use an API key"]);
                Some(1)
            } else {
                Some(0)
            }
        }),
        Action::Auth(Auth::Key, "test".into())
    );
    assert_eq!(s.run("/logout", |_| None), Action::None);
}

#[test]
fn resume() {
    let mut s = ui();
    s.sessions = vec!["other".into()];
    let mut answers = [Some(8), Some(0)].into_iter();
    assert_eq!(
        s.run("/resume", |_| answers.next().unwrap()),
        Action::Resume("other".into())
    );
    assert_eq!(s.id, "s");
}

#[test]
fn resume_without_controls_says_how_to_open_a_saved_chat() {
    let mut s = ui();
    let Action::Notice(text) = s.run("/resume", |_| panic!("no panel")) else {
        panic!("expected a notice")
    };
    assert!(!text.contains("No previous sessions"), "{text}");
    assert!(text.contains("not available") && text.contains("--resume"));
    // An owner that can switch chats really has none to offer.
    s.switchable = true;
    assert_eq!(
        s.run("/resume", |_| panic!("no panel")),
        Action::Notice("No previous sessions available.".into())
    );
}

#[test]
fn modal_cleanup() {
    let mut s = ui();
    s.providers = vec!["test".into()];
    s.submit("old");
    s.replace("draft");
    key(&mut s, "\x1b[D");
    key(&mut s, "\x1b[A");
    let err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        s.run("/login", |_| panic!("handler"))
    }));
    assert!(err.is_err());
    assert_eq!(s.draft(), "old");
    key(&mut s, "\x1b[B");
    assert_eq!((s.draft(), s.cursor()), ("draft", 4));
}

#[test]
fn process() {
    let mut s = ui();
    s.jobs.push(Job {
        id: "j".into(),
        state: State::Foreground,
        cursor: 7,
    });
    for (i, c) in [
        Control::Refresh {
            cursor: 7,
            max_bytes: 8192,
            wait_ms: 0,
        },
        Control::Interrupt { wait_ms: 0 },
        Control::Terminate { wait_ms: 250 },
        Control::Kill,
    ]
    .into_iter()
    .enumerate()
    {
        assert_eq!(
            s.run("/processes", |p| if p.title == "Process action" {
                assert_eq!(p.items, ["Refresh", "Interrupt", "Terminate", "Kill"]);
                Some(i)
            } else {
                Some(0)
            }),
            Action::Process("j".into(), c)
        );
    }
}

#[test]
fn stopping() {
    let mut s = ui();
    s.jobs.push(Job {
        id: "j".into(),
        state: State::Stopping,
        cursor: 0,
    });
    assert_eq!(
        s.run("/processes", |_| Some(0)),
        Action::Process(
            "j".into(),
            Control::Refresh {
                cursor: 0,
                max_bytes: 8192,
                wait_ms: 0
            }
        )
    );
    for (state, labels) in [
        (State::Stopping, vec!["Refresh", "Kill"]),
        (State::Exited(0), vec!["Refresh"]),
        (State::Draining, vec!["Refresh"]),
    ] {
        s.jobs[0].state = state;
        assert_eq!(
            s.run("/processes", |p| if p.title == "Process action" {
                assert_eq!(p.items, labels);
                Some(3)
            } else {
                Some(0)
            }),
            Action::None
        );
    }
}
fn sdk() -> (Owner, SessionKey, contracts::Handle, OperationId) {
    let o = Owner::open(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let k = SessionKey {
        id: SessionId::new("s").unwrap(),
        generation: 1,
    };
    let h = o.session(SessionSpec::Create(k.clone())).unwrap();
    let op = OperationId::new("t").unwrap();
    h.submit(TurnRequest {
        operation: op.clone(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    })
    .unwrap();
    o.observe(&k, 1, &op, Observation::Running).unwrap();
    (o, k, h, op)
}

#[test]
fn sdk_source() {
    let (o, k, h, op) = sdk();
    let old = h.token(Cursor(0), 100).unwrap();
    o.observe(&k, 1, &op, Observation::Settled("reply".into()))
        .unwrap();
    let page = h.resume(old).unwrap();
    assert_eq!(page.next, Cursor(2));
    assert_eq!(
        h.events(page.next)
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .payload,
        "reply"
    );
}

#[test]
fn reconnect() {
    let (o, k, _, op) = sdk();
    let mut s = Session::resume(&o, k.clone()).unwrap();
    s.replace("draft");
    s.detach();
    o.observe(&k, 1, &op, Observation::Settled("reply".into()))
        .unwrap();
    assert_eq!(s.submit("duplicate"), Action::None);
    s.reconnect().unwrap();
    s.reconnect().unwrap();
    assert_eq!(s.transcript, ["reply"]);
    assert_eq!(s.draft(), "draft");
    assert!(s.active.is_none());
}

#[test]
fn replay_cancellation() {
    let (o, k, h, op) = sdk();
    h.cancel(op.clone()).unwrap();
    let mut s = Session::resume(&o, k.clone()).unwrap();
    assert_eq!(s.active.as_deref(), Some("t"));
    assert_eq!(key(&mut s, "\x03"), Action::None);
    o.observe(&k, 1, &op, Observation::Settled("cancelled".into()))
        .unwrap();
    s.reconnect().unwrap();
    assert_eq!(s.submit("next"), Action::Prompt("next".into()));
}

#[test]
fn uncertain() {
    let (o, k, _, op) = sdk();
    o.observe(&k, 1, &op, Observation::Uncertain).unwrap();
    let mut s = Session::resume(&o, k).unwrap();
    assert_eq!(
        s.submit("retry"),
        Action::Notice("Reconciliation required".into())
    );
}

#[test]
fn transcript() {
    let (o, k, _, op) = sdk();
    o.observe(&k, 1, &op, Observation::Settled("persisted marker".into()))
        .unwrap();
    let mut s = Session::resume(&o, k).unwrap();
    s.submit("follow up");
    s.submit("/session");
    assert_eq!(s.transcript, ["persisted marker", "follow up", "/session"]);
}

#[test]
fn process_event() {
    let mut s = ui();
    s.jobs.push(Job {
        id: "j".into(),
        state: State::Detached,
        cursor: 0,
    });
    for id in ["foreign", "j", "j"] {
        s.process_event(id, State::Exited(0));
    }
    assert_eq!(s.transcript, ["Process j exited (0)"]);
    assert_eq!(s.jobs[0].state, State::Exited(0));
}

#[test]
fn replay_once() {
    let (o, k, _, op) = sdk();
    o.observe(&k, 1, &op, Observation::Settled("answer".into()))
        .unwrap();
    let mut s = Session::resume(&o, k).unwrap();
    s.detach();
    s.reconnect().unwrap();
    assert_eq!(s.transcript, ["answer"]);
}

#[test]
fn lookup() {
    let (o, k, _, op) = sdk();
    let text = "m".repeat(1_048_576);
    o.observe(&k, 1, &op, Observation::Settled(text.clone()))
        .unwrap();
    let s = Session::resume(&o, k).unwrap();
    assert_eq!(s.transcript.first().map(String::len), Some(text.len()));
}
fn approval_ui() -> (Session, Decision, contracts::Handle) {
    let (o, k, h, op) = sdk();
    let d = Decision {
        id: DecisionId::new("d").unwrap(),
        operation: op,
        arguments_digest: [0xaa; 32],
        policy_revision: 1,
        allow: false,
    };
    o.request_decision(
        &k,
        1,
        d.id.clone(),
        d.operation.clone(),
        d.arguments_digest,
        100,
    )
    .unwrap();
    (Session::resume(&o, k).unwrap(), d, h)
}
fn tool(task: bool) -> Review {
    Review::Tool {
        tool: "write".into(),
        effects: vec!["file".into()],
        context: "safe.txt".into(),
        task,
        guarded: false,
        child: None,
    }
}

#[test]
fn approval() {
    let (mut s, d, _) = approval_ui();
    s.replace("draft");
    let result = s.review(&d, &tool(false), (80, 25), |p| {
        assert!(p.title.contains("safe.txt"));
        assert!(p.title.contains("aaaaaaaaaaaa"));
        assert_eq!(p.items, ["allow once", "allow for session", "deny"]);
        assert!(p.typed, "Enter alone refuses");
        Some(1)
    });
    assert_eq!(result, Scope::Session);
    assert_eq!(s.draft(), "draft");
    assert_eq!(
        s.review(&d, &tool(false), (80, 25), |_| Some(0)),
        Scope::Deny
    );
}

#[test]
fn task_scope() {
    let (mut s, d, _) = approval_ui();
    assert_eq!(
        s.review(&d, &tool(true), (80, 25), |p| {
            assert_eq!(p.items, ["allow once", "allow for task", "deny"]);
            Some(1)
        }),
        Scope::Task
    );
}

#[test]
fn stale() {
    let (mut s, d, h) = approval_ui();
    h.cancel(d.operation.clone()).unwrap();
    assert_eq!(
        s.review(&d, &tool(false), (80, 25), |_| panic!("cancelled")),
        Scope::Deny
    );
}

#[test]
fn handoff() {
    let (mut s, d, _) = approval_ui();
    let mut pages = vec![];
    let result = s.review(
        &d,
        &Review::Start(vec!["first".into(), "│ next".into(), "end".into()]),
        (40, 13),
        |p| {
            assert!(p.typed, "Enter alone refuses");
            pages.push(p.items.clone());
            Some(0)
        },
    );
    assert_eq!(
        pages,
        [
            ["Next page", "Cancel"],
            ["Next page", "Cancel"],
            ["Start handoff", "Cancel"]
        ]
    );
    assert_eq!(result, Scope::Once);
    assert!(s.transcript[1].contains("│ next"));
}

#[test]
fn send_stop() {
    for (review, label) in [
        (Review::Send(vec!["exact text".into()]), "Send message"),
        (Review::Stop(vec!["end".into()]), "Stop handoff"),
    ] {
        let (mut s, d, _) = approval_ui();
        assert_eq!(
            s.review(&d, &review, (80, 25), |p| {
                assert_eq!(p.items, [label, "Cancel"]);
                assert!(p.typed, "Enter alone refuses");
                Some(0)
            }),
            Scope::Once
        );
        assert!(!s.transcript[0].contains("setup"));
    }
}

#[test]
fn preview_cancel() {
    let (mut s, d, _) = approval_ui();
    let mut seen = 0;
    let result = s.review(
        &d,
        &Review::Start(vec![format!("│ {}\x1b", "x".repeat(30))]),
        (28, 13),
        |_| {
            seen += 1;
            (seen == 1).then_some(0)
        },
    );
    assert_eq!(seen, 2);
    assert_eq!(result, Scope::Deny);
    assert!(
        s.transcript
            .iter()
            .all(|p| p.contains("│ ") && !p.contains('\x1b'))
    );
}

#[test]
fn fifo() {
    let (o, k, _, op) = sdk();
    let mut ds = vec![];
    for name in ["first", "second"] {
        let id = DecisionId::new(name).unwrap();
        o.request_decision(&k, 1, id.clone(), op.clone(), [0; 32], 100)
            .unwrap();
        ds.push(Decision {
            id,
            operation: op.clone(),
            arguments_digest: [0; 32],
            policy_revision: 1,
            allow: false,
        });
    }
    let mut s = Session::resume(&o, k).unwrap();
    assert_eq!(
        s.review(&ds[1], &tool(false), (80, 25), |_| panic!("out of order")),
        Scope::Deny
    );
    assert_eq!(
        s.review(&ds[0], &tool(false), (80, 25), |_| None),
        Scope::Deny
    );
    assert_eq!(
        s.review(&ds[1], &tool(false), (80, 25), |_| Some(0)),
        Scope::Once
    );
}

#[test]
fn cancel_during() {
    let (mut s, d, h) = approval_ui();
    assert_eq!(
        s.review(&d, &tool(false), (80, 25), |_| {
            h.cancel(d.operation.clone()).unwrap();
            Some(0)
        }),
        Scope::Deny
    );
}

#[test]
fn preview_content() {
    let (mut s, d, _) = approval_ui();
    let text = "abcdefghijklmnopqr雪abcde";
    assert_eq!(
        s.review(
            &d,
            &Review::Send(vec![format!("│ {text}")]),
            (28, 13),
            |_| Some(0)
        ),
        Scope::Once
    );
    assert_eq!(s.transcript, ["│ abcdefghijklmnopqr", "│ 雪abcde"]);
}

#[test]
fn panel_preview() {
    let (mut s, d, _) = approval_ui();
    s.review(&d, &Review::Send(vec!["exact".into()]), (80, 25), |panel| {
        assert_eq!(panel.body, "exact");
        None
    });
}

#[test]
fn blanks() {
    let mut s = ui();
    s.submit(" ");
    s.submit("/exit");
    assert_eq!(s.transcript, ["", "/exit"]);
}

#[test]
fn exact_commands() {
    for p in [
        "/processes bad",
        "/login arg",
        "/logout arg",
        "/resume x",
        "/new x",
        "/lsp other",
        "/session x",
    ] {
        assert!(
            matches!(ui().submit(p),Action::Notice(x) if x.starts_with("Unknown command:")),
            "{p}"
        );
    }
}

#[test]
fn template() {
    let mut s = ui();
    s.templates.push("template".into());
    assert_eq!(
        s.submit("/template a"),
        Action::Prompt("/template a".into())
    );
}

#[test]
fn package_usage() {
    for (p, error) in [
        ("/packages extra", "Usage: /packages [--local]"),
        ("/install", "Usage: /install <source> [--local]"),
        ("/remove first second", "Usage: /remove <source> [--local]"),
        ("/update one two", "Usage: /update [source] [--local]"),
        (
            "/install 'unfinished",
            "Invalid package command: No closing quotation",
        ),
    ] {
        assert_eq!(ui().run(p, |_| panic!()), Action::Notice(error.into()));
    }
}

#[test]
fn package_confirmation() {
    let mut s = ui();
    assert_eq!(
        s.run("/install 'local file' --local", |_| None),
        Action::Notice("Package install cancelled.".into())
    );
    assert_eq!(
        s.run("/install 'local file' --local", |p| {
            assert!(p.title.contains("local file"));
            assert!(p.typed, "Enter alone does not confirm");
            Some(0)
        }),
        Action::Package {
            command: "install".into(),
            source: Some("local file".into()),
            local: true
        }
    );
}

#[test]
fn idle() {
    let mut s = ui();
    s.replace("draft");
    assert_eq!(
        key(&mut s, "\x03"),
        Action::Notice("Press Ctrl-C again to exit".into())
    );
    assert_eq!(s.draft(), "draft");
    assert_eq!(key(&mut s, "\x03"), Action::Exit);
}

#[test]
fn late() {
    let (o, k, _, op) = sdk();
    let mut s = Session::resume(&o, k.clone()).unwrap();
    o.observe(&k, 1, &op, Observation::Settled("done".into()))
        .unwrap();
    s.reconnect().unwrap();
    assert_eq!(key(&mut s, "\x03"), Action::Notice("Idle".into()));
    assert_ne!(key(&mut s, "\x03"), Action::Exit);
}

#[test]
fn terminal_session() {
    let mut s = ui();
    let mut input = terminal::Input::default();
    let mut shown = vec![];
    let mut actions = vec![];
    for event in input.feed(b"/bots\rhello\r/exit\r") {
        let a = s.step(event, |p| {
            shown.push(p.title.clone());
            None
        });
        if a != Action::None {
            actions.push(a)
        }
    }
    assert_eq!(shown, ["Bots"]);
    assert_eq!(actions, [Action::Prompt("hello".into()), Action::Exit]);
    assert_eq!(s.id, "s");
}

#[test]
fn prompt() {
    let mut s = ui();
    s.replace("draft");
    assert!(s.rows(40, 2)[0].starts_with("waing> draft"));
}

#[test]
fn exit_denies() {
    let (mut s, d, _) = approval_ui();
    s.submit("/exit");
    assert_eq!(
        s.review(&d, &tool(false), (80, 25), |_| Some(0)),
        Scope::Deny
    );
    assert_eq!(s.submit("late"), Action::None);
}

#[test]
fn startup() {
    let mut s = ui();
    s.sessions.push("other".into());
    assert_eq!(s.startup_resume(|_| None), Action::Exit);
    assert!(s.transcript.is_empty());
}

#[test]
fn setup() {
    let s = ui();
    let files = ["file\x1b.txt".into(), "file\\u001b.txt".into()];
    let result = s.setup("s", "Files", &files, |p| {
        assert_ne!(p.items[0], p.items[1]);
        assert!(p.typed, "Enter alone picks nothing");
        Some(1)
    });
    assert_eq!(result, Some(files[1].clone()));
}

/// Python returns nothing, and shows nothing, when there is no choice.
#[test]
fn setup_without_choices_asks_nothing() {
    assert_eq!(ui().setup("s", "Files", &[], |_| panic!("shown")), None);
}

#[test]
fn setup_origin() {
    assert_eq!(
        ui().setup("old", "Files", &["item".into()], |_| Some(0)),
        None
    );
}

#[test]
fn busy_model() {
    let mut s = ui();
    s.active = Some("a".into());
    s.models.push("p/two".into());
    assert_eq!(
        s.run("/model two", |_| None),
        Action::Notice("session command unavailable while turn is active".into())
    );
}

#[test]
fn motion() {
    let mut s = ui();
    assert_eq!(
        s.submit("/motion off"),
        Action::Notice("Motion disabled for this TUI process.".into())
    );
    assert_eq!(
        s.submit("/motion"),
        Action::Notice("Motion is disabled for this TUI process.".into())
    );
}

#[test]
fn bind() {
    let (o, k, _, op) = sdk();
    o.observe(&k, 1, &op, Observation::Settled("persisted marker".into()))
        .unwrap();
    let mut s = Session::new("previous");
    s.submit("previous message");
    s.jobs.push(Job {
        id: "old".into(),
        state: State::Detached,
        cursor: 10,
    });
    s.rebind(&o, k).unwrap();
    assert_eq!(s.transcript, ["persisted marker"]);
    assert!(s.jobs.is_empty());
    assert_eq!(s.id, "s");
}

#[test]
fn retained_editor_on_dismissal() {
    let mut s = ui();
    s.providers = vec!["test".into()];
    s.replace("draft");
    for _ in 0..3 {
        key(&mut s, "\x1b[D");
    }
    s.run("/login", |_| None);
    assert_eq!((s.draft(), s.cursor()), ("draft", 2));
    key(&mut s, "Z");
    assert_eq!(s.draft(), "drZaft");
}
#[test]
fn multiline_tab_paste() {
    let mut s = ui();
    s.input(Paste("a\r\n\tb".into()));
    assert_eq!(s.draft(), "a\n    b");
}

#[test]
fn reviewed_choice_reaches_bound_owner() {
    for (choice, expected) in [
        (Some(0), contracts::DecisionState::Consumed),
        (None, contracts::DecisionState::Rejected),
    ] {
        let (mut s, d, h) = approval_ui();
        s.review_and_decide(d.clone(), &tool(false), (80, 25), |_| choice)
            .unwrap();
        assert_eq!(h.decision(d.id.clone()), Ok(expected));
        assert_eq!(
            s.review(&d, &tool(false), (80, 25), |_| panic!("duplicate dialog")),
            Scope::Deny
        );
    }
}

#[test]
fn wrong_digest_does_not_displace_original() {
    let (mut s, d, h) = approval_ui();
    let mut changed = d.clone();
    changed.arguments_digest[0] ^= 1;
    let mut shown = false;
    s.review(&changed, &tool(false), (80, 25), |_| {
        shown = true;
        Some(0)
    });
    assert!(!shown);
    assert_eq!(
        h.decision(d.id.clone()),
        Ok(contracts::DecisionState::Pending)
    );
    assert_eq!(
        s.review(&d, &tool(false), (80, 25), |_| Some(0)),
        Scope::Once
    );
}

#[test]
fn revoke_during_bound_review() {
    let (owner, key, handle, op) = sdk();
    let d = Decision {
        id: DecisionId::new("revoke").unwrap(),
        operation: op,
        arguments_digest: [7; 32],
        policy_revision: 1,
        allow: true,
    };
    owner
        .request_decision(
            &key,
            1,
            d.id.clone(),
            d.operation.clone(),
            d.arguments_digest,
            100,
        )
        .unwrap();
    let mut session = Session::resume(&owner, key).unwrap();
    let answer = session.review_and_decide(d.clone(), &tool(false), (80, 25), |_| {
        owner.authority(2, false).unwrap();
        Some(0)
    });
    assert!(matches!(answer, Err(contracts::Error::Revoked)));
    assert_eq!(
        handle.decision(d.id),
        Ok(contracts::DecisionState::Rejected)
    );
}

#[test]
fn empty_preview_retains_decision_for_corrected_review() {
    for make in [Review::Start, Review::Stop, Review::Send] {
        let (mut s, d, h) = approval_ui();
        assert!(matches!(
            s.review_and_decide(d.clone(), &make(vec![]), (80, 25), |_| panic!("empty")),
            Err(contracts::Error::Invalid)
        ));
        assert!(s.transcript.is_empty());
        assert_eq!(
            h.decision(d.id.clone()),
            Ok(contracts::DecisionState::Pending)
        );
        let corrected = make(vec!["ready".into()]);
        let result = s.review_and_decide(d.clone(), &corrected, (80, 25), |panel| {
            assert!(panel.body.ends_with("ready"));
            Some(0)
        });
        assert!(matches!(result, Ok((Scope::Once, _))));
        assert_eq!(h.decision(d.id), Ok(contracts::DecisionState::Consumed));
    }
}

#[test]
fn joined_preview_wraps_before_the_whole_sanitized_grapheme() {
    let (mut s, d, _) = approval_ui();
    let review = Review::Send(vec!["│ abcdefghijklmnop👩‍💻!".into()]);
    let mut pages = vec![];
    assert_eq!(
        s.review(&d, &review, (28, 13), |panel| {
            pages.push(panel.body.clone());
            Some(0)
        }),
        Scope::Once
    );
    assert_eq!(pages, ["│ abcdefghijklmnop", "│ 👩\\u200d💻!"]);
    assert_eq!(s.transcript, pages);
}

#[test]
fn oversized_preview_grapheme_blocks_all_pages_without_dequeue() {
    let (mut s, d, _) = approval_ui();
    let review = Review::Send(vec!["first".into(), "👩‍👩‍👧‍👦".into()]);
    let mut shown = false;
    let scope = s.review(&d, &review, (28, 13), |_| {
        shown = true;
        Some(0)
    });
    assert!(!shown);
    assert_eq!(scope, Scope::Deny);
    assert!(s.transcript.is_empty());
    assert_eq!(s.review(&d, &review, (80, 25), |_| Some(0)), Scope::Once);
}

#[test]
fn model_names_and_cycle_use_the_current_catalog_order_even_after_reopen(){
    let mut s=ui();
    s.models=vec!["p/two".into(),"p/one".into(),"p/three".into()];
    s.model="p/two".into();
    s.model_names=vec![("p/one".into(),"First choice".into()),("p/two".into(),"Second".into()),
        ("p/three".into(),"Third choice".into()),("other/hidden".into(),"Hidden".into())];
    for name in ["next","forward","Third Choice"] {
        assert_eq!(s.run(&format!("/model {name}"),|_|panic!()),Action::Model("p/three".into()));
    }
    for name in ["prev","back","backward","previous","FIRST CHOICE"] {
        assert_eq!(s.run(&format!("/model {name}"),|_|panic!()),Action::Model("p/one".into()));
    }
    s.model="p/one".into();
    assert_eq!(s.run("/model previous",|_|panic!()),Action::Model("p/three".into()));
    s.models=vec!["p/one".into()];
    assert!(matches!(s.run("/model next",|_|panic!()),Action::Notice(s) if s.contains("No alternate")));
    assert!(matches!(s.run("/model Hidden",|_|panic!()),Action::Notice(_)));
}

#[test]
fn owner_settings_open_scoped_pages_without_submitting_page_data_as_a_command() {
    let mut s=ui();
    s.supported.push("bots".into());
    s.bot_settings.push(Setting{label:"Permissions · Atlas".into(),confirm:None,
        request:Some(serde_json::json!({"settingsPage":{"view":"permissions"}}).to_string())});
    s.bot_page=Some(|q|{
        assert_eq!(q["view"],"permissions");
        Some(serde_json::json!({"title":"Permissions","body":"Host servers off","choices":[
            {"label":"Allow","confirm":"Share host tools?","request":{"action":"settingsControl"}}]}))
    });
    for (last,expected) in [(1,Action::None),(0,Action::Bot(r#"{"action":"settingsControl"}"#.into()))]{
        let mut choices=[1,0,0,last].into_iter();
        let reply=s.run("/bots",|p|{
            if p.title=="Permissions"{assert_eq!(p.body,"Host servers off");}
            choices.next()
        });
        assert_eq!(reply,expected);
        assert_eq!(choices.next(),None);
    }
    let mut choices=[1,0,1].into_iter();
    assert_eq!(s.run("/bots",|_|choices.next()),Action::None);
}

#[test]
fn models_filters_the_list_and_cycles_through_a_local_route(){
    let mut s=ui();
    s.models=vec!["p/local".into(),"p/a".into(),"p/b".into()];
    s.model="p/local".into();
    s.model_names=vec![("p/a".into(),"Tree One".into()),("p/b".into(),"Tree Two".into())];
    assert_eq!(s.run("/models tree",|_|panic!()),Action::Notice("p/a\np/b".into()));
    assert_eq!(s.run("/models next",|_|panic!()),Action::Model("p/a".into()));
    assert_eq!(s.run("/models Tree Two",|_|panic!()),Action::Model("p/b".into()));
    s.model="p/b".into();
    assert_eq!(s.run("/model forward",|_|panic!()),Action::Model("p/local".into()));
}
