#![cfg(any(target_os = "linux", target_os = "macos"))]
// The legacy turns.rs adapters wait on WP-A2. These checks use the durable host.
use waing_bots_host::{
    Host, open,
    runs::Restoration,
    turns::{
        Audience::{Other, Owner, Teammate},
        Card,
    },
};
use waing_bots_wire::{Actor, Command, decode};
use serde_json::json;
use std::{
    fs,
    path::Path,
    process, thread,
    time::{Duration, Instant},
};

fn owner(root: &Path) -> (Host, String) {
    let h = open(root).unwrap();
    let data = json!({"action":"bots.create","major":1,"operation_id":"test-create","expected_revision":0,"target":"local","name":"Atlas"}).to_string();
    let request =
        decode(&[&(data.len() as u32).to_be_bytes()[..], data.as_bytes()].concat()).unwrap();
    let actor = Actor {
        bot: "local".into(),
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        role: "owner".into(),
        tenant: "local".into(),
        policy_revision: 0,
        grant_revision: 0,
    };
    h.apply(Command { actor, request }).unwrap();
    let id = fs::read_dir(root.join("bots/homes"))
        .unwrap()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
        .find(|id| id.len() == 32)
        .unwrap();
    (h, id)
}
fn card(id: &str) -> Card<'_> {
    Card {
        id,
        text: "private river",
        sender: "recipient",
        ..Default::default()
    }
}

#[test]
fn scoped_tabs_marks_closed_search_and_agent_choices_survive_reopen() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let them = h.chats(&b, Teammate("owner".into()));
    assert!(h.chats(&b, Other).home("pi").is_err());
    let a = me.home("pi").unwrap();
    let t = them.home("pi").unwrap();
    assert_ne!(a.id, t.id);
    assert!(a.visible && !t.visible);
    assert_eq!(me.home("claude").unwrap(), a);
    assert!(them.side("pi", "codex", &[], false).is_err());
    let alt = them.side("pi", "codex", &["codex"], false).unwrap();
    assert!(them.adopt(&t.id, &alt.id, "pi", true).is_err());
    assert!(them.side("pi", "pi", &[], false).is_ok());
    let side = me.side("pi", "codex", &[], false).unwrap();
    assert_eq!(me.side("pi", "codex", &[], false).unwrap(), side);
    me.enqueue(&side.id, &card("same"), false, true).unwrap();
    them.enqueue(
        &t.id,
        &Card {
            text: "private lake",
            ..card("same")
        },
        false,
        true,
    )
    .unwrap();
    assert_ne!(me.side("codex", "codex", &[], false).unwrap().id, side.id);
    me.claim(&side.id, "same").unwrap().unwrap();
    me.finish(&side.id, "same", "reply").unwrap();
    me.visible(&side.id, false).unwrap();
    assert!(them.visible(&side.id, true).is_err());
    assert!(them.seen(&side.id).is_err());
    assert!(them.messages(&side.id).is_err());
    assert!(them.search("river", 10).unwrap().0.is_empty());
    assert!(me.search("lake", 10).unwrap().0.is_empty());
    drop(h);
    let h = open(&root).unwrap();
    let me = h.chats(&b, Owner);
    let (hits, more) = me.search(" RIVER ", 1).unwrap();
    assert_eq!(more, 0);
    assert_eq!(hits[0].agent, "codex");
    assert!(hits[0].unread && !hits[0].visible);
    me.seen(&side.id).unwrap();
    me.visible(&side.id, true).unwrap();
    assert_eq!(me.search("reply", 1).unwrap().0[0], side);
    assert_eq!(me.home("codex").unwrap(), a);
}

#[test]
fn adoption_checks_stopped_root_and_person_then_carries_only_eligible_input() {
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    let new = me.side("pi", "codex", &[], false).unwrap().id;
    let bg = me.side("pi", "codex", &[], true).unwrap();
    assert!(!bg.visible);
    assert!(me.adopt(&old, &bg.id, "pi", false).is_err());
    let other = h.chats(&b, Teammate("x".into())).home("pi").unwrap();
    assert!(me.adopt(&old, &other.id, "pi", false).is_err());
    assert!(me.reset(&old, "pi", Some(&new), false).is_err());
    me.visible(&new, false).unwrap();
    assert!(me.adopt(&old, &new, "pi", false).is_err());
    me.visible(&new, true).unwrap();
    for c in [
        Card {
            images: vec!["image"],
            hold: Some("hold"),
            model: Some("a"),
            effort: Some("b"),
            mode: Some("plan"),
            ..card("a")
        },
        Card {
            editing: true,
            ..card("e")
        },
        Card {
            mail: true,
            ..card("m")
        },
        Card {
            connector: true,
            ..card("d")
        },
        Card {
            returned: true,
            ..card("f")
        },
        card("last"),
    ] {
        me.enqueue(&old, &c, false, true).unwrap();
    }
    assert_eq!(me.messages(&old).unwrap()[0].body["steer"], true);
    me.adopt(&old, &new, "pi", true).unwrap();
    assert!(me.adopt(&old, &new, "pi", true).is_err());
    assert!(me.enqueue(&old, &card("late"), false, true).is_err());
    let moved = me.messages(&new).unwrap();
    assert_eq!(
        moved.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["a", "f", "last"]
    );
    assert_eq!(moved[0].body["images"], json!(["image"]));
    assert_eq!(moved[0].body["sender"], "recipient");
    assert_eq!(moved[0].body["hold"], "hold");
    assert_eq!(moved[0].body["mode"], "plan");
    assert!(moved[0].body["model"].is_null() && moved[0].body["effort"].is_null());
    assert_eq!(moved[0].body["steer"], false);
    assert_eq!(moved[1].body["hold"], "send_failed");
    assert!(me.claim(&new, "a").unwrap().is_none());
    assert!(!me.resume_card(&new, "a").unwrap());
    let left = me.messages(&old).unwrap();
    assert_eq!(
        left.iter().map(|m| m.state.as_str()).collect::<Vec<_>>(),
        ["queued", "dropped", "withdrawn"]
    );
    assert!(me.claim(&old, "e").is_err());
    assert_eq!(me.home("pi").unwrap().id, new);
    h.save_bot_launch(
        &waing_bots_host::turns::Scope {
            bot: b.clone(),
            host: "local".into(),
            audience: Owner,
            session: new.clone(),
        },
        &waing_bots_host::identity::BotLaunch {
            agent: "claude".into(),
            ..Default::default()
        },
        &Default::default(),
        &[],
    )
    .unwrap();
    assert_eq!(
        me.reset(&new, "claude", Some(&new), false).unwrap().agent,
        "claude"
    );
}

#[test]
fn reset_serializes_with_send_and_restart_mail_waits_for_known_idle() {
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    let (sent, next) = thread::scope(|scope| {
        let sending = scope.spawn(|| me.enqueue(&old, &card("race"), false, false));
        let next = me.reset(&old, "codex", None, true).unwrap();
        (sending.join().unwrap(), next.id)
    });
    assert_eq!(me.messages(&next).unwrap().len(), usize::from(sent.is_ok()));
    me.enqueue(
        &next,
        &Card {
            mail: true,
            ..card("mail")
        },
        true,
        true,
    )
    .unwrap();
    for state in [
        Restoration::Unknown,
        Restoration::Cut,
        Restoration::GoneCut,
        Restoration::Continued,
    ] {
        assert!(me.restored_mail(&next, state).unwrap().is_empty());
    }
    assert_eq!(
        me.restored_mail(&next, Restoration::Idle).unwrap(),
        ["mail"]
    );
    assert_eq!(
        me.messages(&next).unwrap().last().unwrap().body["steer"],
        false
    );
}

#[test]
fn killed_continuation_reopens_without_second_effect_or_terminal() {
    if let Some(root) = std::env::var_os("WPC2_CHAT_CHILD") {
        let root = Path::new(&root);
        let (h, b) = owner(root);
        let me = h.chats(&b, Owner);
        let old = me.home("pi").unwrap().id;
        me.enqueue(&old, &card("send"), false, true).unwrap();
        let new = me.side("pi", "codex", &[], false).unwrap().id;
        me.adopt(&old, &new, "pi", true).unwrap();
        assert!(me.claim(&new, "send").unwrap().is_some());
        fs::write(root.join("effect.partial"), format!("{b} {old} {new}")).unwrap();
        fs::rename(root.join("effect.partial"), root.join("effect")).unwrap();
        loop {
            thread::park();
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let mut child = process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "killed_continuation_reopens_without_second_effect_or_terminal",
        ])
        .env("WPC2_CHAT_CHILD", &root)
        .spawn()
        .unwrap();
    let limit = Instant::now() + Duration::from_secs(20);
    let effect = root.join("effect");
    while !effect.is_file() && Instant::now() < limit && child.try_wait().unwrap().is_none() {
        thread::sleep(Duration::from_millis(10))
    }
    let _ = child.kill();
    assert!(!child.wait().unwrap().success());
    let content = fs::read_to_string(effect).unwrap();
    let mut parts = content.split_whitespace();
    let (b, old, new) = (
        parts.next().unwrap(),
        parts.next().unwrap(),
        parts.next().unwrap(),
    );
    let h = open(&root).unwrap();
    let me = h.chats(b, Owner);
    assert_eq!(me.home("pi").unwrap().id, new);
    assert!(me.adopt(old, new, "pi", false).is_err());
    assert!(me.reset(new, "pi", None, false).is_err());
    assert!(me.claim(new, "send").unwrap().is_none());
    assert!(me.finish(new, "send", "done").unwrap());
    assert!(!me.finish(new, "send", "done").unwrap());
    assert!(!me.enqueue(new, &card("send"), false, true).unwrap());
    assert_eq!(me.messages(new).unwrap().len(), 1);
    assert_eq!(me.messages(new).unwrap()[0].state, "terminal");
}

#[test]
fn queue_replay_is_bound_to_chat_and_content_and_linked_side_cannot_be_adopted() {
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap();
    let linked = me.side("pi", "pi", &[], false).unwrap().id;
    me.link_thread(&linked).unwrap();
    assert!(me.adopt(&old.id, &linked, "pi", false).is_err());
    let next = me.side("pi", "pi", &[], false).unwrap().id;
    assert_ne!(next, linked);
    me.rename(&next, "Mountain").unwrap();
    assert_eq!(me.search("mountain", 1).unwrap().0[0].id, next);
    assert_eq!(me.list(false).unwrap().len(), 3);
    me.enqueue(&old.id, &card("x"), false, false).unwrap();
    assert!(
        me.enqueue(
            &old.id,
            &Card {
                text: "other",
                ..card("x")
            },
            false,
            false
        )
        .is_err()
    );
    assert!(me.enqueue(&linked, &card("x"), false, false).is_err());
    me.enqueue_claim(&old.id, &card("reserved")).unwrap();
    me.enqueue(&next, &card("earlier"), false, false).unwrap();
    me.adopt(&old.id, &next, "pi", false).unwrap();
    assert_eq!(me.messages(&old.id).unwrap()[0].id, "reserved");
    assert_eq!(
        me.messages(&next)
            .unwrap()
            .iter()
            .map(|x| x.id.as_str())
            .collect::<Vec<_>>(),
        ["earlier", "x"]
    );
    assert!(me.claim(&next, "x").unwrap().is_none());
    assert!(me.claim(&next, "earlier").unwrap().is_some());
    assert!(me.finish(&next, "earlier", "ok").unwrap());
    assert!(me.claim(&next, "x").unwrap().is_some());
    assert!(me.finish(&next, "x", "ok").unwrap());
    assert!(me.finish(&next, "x", "other").is_err());
}

#[test]
fn failed_replacement_rolls_back_pointer_queue_and_unread() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    me.enqueue(&old, &card("delivered"), false, false).unwrap();
    me.claim(&old, "delivered").unwrap().unwrap();
    me.finish(&old, "delivered", "reply").unwrap();
    me.enqueue(&old, &card("waiting"), false, false).unwrap();
    let db = rusqlite::Connection::open(root.join("bots/bots.sqlite3")).unwrap();
    db.execute_batch("CREATE TRIGGER interrupt_transfer AFTER UPDATE OF session ON bot_chat_messages BEGIN SELECT RAISE(ABORT, 'interrupt'); END;").unwrap();
    assert_eq!(
        me.reset(&old, "pi", None, true).unwrap_err().code,
        "storage_error"
    );
    assert_eq!(me.list(true).unwrap().len(), 1);
    assert!(me.home("pi").unwrap().unread);
    assert_eq!(me.messages(&old).unwrap().len(), 2);
    db.execute_batch("DROP TRIGGER interrupt_transfer").unwrap();
    let next = me.reset(&old, "pi", None, true).unwrap();
    assert_eq!(me.messages(&next.id).unwrap()[0].id, "waiting");
    assert!(me.list(true).unwrap().iter().all(|c| !c.unread));
}

#[test]
fn blocked_dispatch_preserves_queue_and_existing_status() {
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    me.enqueue(&old, &card("message"), false, false).unwrap();
    h.set_team_blocked(true).unwrap();
    assert!(me.side("pi", "pi", &[], false).is_err());
    assert!(me.claim(&old, "message").is_err());
    assert_eq!(me.messages(&old).unwrap()[0].state, "queued");
    h.set_team_blocked(false).unwrap();
    assert!(me.claim(&old, "message").unwrap().is_some());
    h.set_team_blocked(true).unwrap();
    assert!(me.finish(&old, "message", "complete").unwrap());
    assert_eq!(me.messages(&old).unwrap()[0].state, "terminal");
}

#[test]
fn interrupted_mail_stays_held_until_restoration_resolves() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    me.enqueue(
        &old,
        &Card {
            mail: true,
            ..card("m")
        },
        true,
        false,
    )
    .unwrap();
    drop(h);
    let h = open(&root).unwrap();
    let me = h.chats(&b, Owner);
    assert!(me.claim(&old, "m").unwrap().is_none());
    assert!(me.restored_mail(&old, Restoration::Cut).unwrap().is_empty());
    assert!(me.claim(&old, "m").unwrap().is_none());
    assert_eq!(me.restored_mail(&old, Restoration::Idle).unwrap(), ["m"]);
    assert!(me.claim(&old, "m").unwrap().is_some());
    assert!(
        me.restored_mail(&old, Restoration::Idle)
            .unwrap()
            .is_empty()
    );
}

#[test]
fn ready_mail_can_pass_a_restarted_card_while_the_persons_card_remains_held() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    me.enqueue(&old, &card("person"), true, false).unwrap();
    drop(h);
    let h = open(&root).unwrap();
    let me = h.chats(&b, Owner);
    me.enqueue(
        &old,
        &Card {
            mail: true,
            ..card("mail")
        },
        true,
        false,
    )
    .unwrap();
    assert!(me.messages(&old).unwrap()[0].restart_held);
    assert!(me.claim(&old, "mail").unwrap().is_some());
    me.finish(&old, "mail", "reply").unwrap();
    assert!(me.claim(&old, "person").unwrap().is_none());
}

#[test]
fn delete_retires_private_chat_records_even_when_home_folder_is_kept() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    me.enqueue(&old, &card("x"), true, false).unwrap();
    me.claim(&old, "x").unwrap().unwrap();
    h.create_room(&old, &b).unwrap();
    h.set_room_sidebar_order(&b, &old, &Owner, 0).unwrap();
    h.post(&old, &Owner, "question", 0).unwrap();
    h.ask_remote_member(&old, 1, "mac", "bob", "q").unwrap();
    let address = format!("bot-group-room:{old}");
    let mail = waing_bots_host::groups::RoomMail {
        home: true,
        local_party: &address,
        to: &address,
        environment: "mac",
        thread: "q",
        payload: Some(r#"{"requestId":"q","botAnswer":true}"#),
        body: "yes",
    };
    assert!(h.collect_room_mail(mail).unwrap());
    assert!(
        h.room_answer(&old, 1, "remote:mac:bob", &Owner)
            .unwrap()
            .is_some()
    );
    let delete = || {
        let data = json!({"action":"bots.delete","major":1,"operation_id":"delete","expected_revision":1,"target":b,"delete_folder":false}).to_string();
        let request =
            decode(&[&(data.len() as u32).to_be_bytes()[..], data.as_bytes()].concat()).unwrap();
        let actor = Actor {
            bot: b.clone(),
            host: "local".into(),
            origin: "terminal".into(),
            person: "owner".into(),
            role: "owner".into(),
            tenant: "local".into(),
            policy_revision: 0,
            grant_revision: 0,
        };
        h.apply(Command { actor, request })
    };
    assert_eq!(delete().unwrap_err().code, "work_active");
    assert!(me.finish(&old, "x", "reply").unwrap());
    delete().unwrap();
    assert!(h.room_answer(&old, 1, "remote:mac:bob", &Owner).is_err());
    assert!(h.ask_remote_member(&old, 1, "mac", "eve", "q2").is_err());
    assert_eq!(h.room_sidebar(&b, &Owner).unwrap_err().code, "bot_missing");
    assert_eq!(
        h.set_room_sidebar_order(&b, &old, &Owner, 1)
            .unwrap_err()
            .code,
        "bot_missing"
    );
    assert!(root.join("bots/homes").join(&b).is_dir());
    assert!(me.messages(&old).is_err());
    let db = rusqlite::Connection::open(root.join("bots/bots.sqlite3")).unwrap();
    let counts: (i64, i64) = db.query_row("SELECT (SELECT count(*) FROM bot_chats WHERE bot=?1),(SELECT count(*) FROM bot_chat_messages WHERE bot=?1)", [&b], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
    assert_eq!(counts, (0, 0));
}

#[test]
fn release_a_returned_or_restarted_card_only_in_its_own_live_chat() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let old = me.home("pi").unwrap().id;
    me.enqueue(
        &old,
        &Card {
            returned: true,
            ..card("returned")
        },
        true,
        false,
    )
    .unwrap();
    me.enqueue(&old, &card("second"), true, false).unwrap();
    let next = me.reset(&old, "pi", None, false).unwrap().id;
    assert!(me.claim(&next, "second").unwrap().is_some());
    me.finish(&next, "second", "ok").unwrap();
    assert!(me.claim(&next, "returned").unwrap().is_none());
    assert!(
        h.chats(&b, Teammate("x".into()))
            .resume_card(&next, "returned")
            .is_err()
    );
    assert!(me.resume_card(&next, "returned").unwrap());
    assert!(!me.resume_card(&next, "returned").unwrap());
    let ready = me.claim(&next, "returned").unwrap().unwrap();
    assert_eq!(ready.body["steer"], false);
    me.finish(&next, "returned", "ok").unwrap();
    me.enqueue(&next, &card("resumed"), true, false).unwrap();
    me.enqueue(
        &next,
        &Card {
            mail: true,
            ..card("mail")
        },
        true,
        false,
    )
    .unwrap();
    drop(h);
    let h = open(&root).unwrap();
    let me = h.chats(&b, Owner);
    assert!(me.claim(&next, "resumed").unwrap().is_none());
    assert!(!me.resume_card(&next, "mail").unwrap());
    assert!(me.resume_card(&next, "resumed").unwrap());
    assert!(me.claim(&next, "resumed").unwrap().is_some());
    assert!(!me.resume_card(&next, "resumed").unwrap());
}

#[test]
fn adopting_another_agent_changes_only_future_defaults_and_clears_the_old_launch() {
    use waing_bots_host::{
        identity::{BotLaunch, TemplatePlan},
        turns::Scope,
    };
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("profile");
    let (h, b) = owner(&root);
    let me = h.chats(&b, Owner);
    let them = h.chats(&b, Teammate("alice".into()));
    let old = me.home("pi").unwrap();
    let alice = them.home("pi").unwrap();
    let side = me.side("pi", "claude", &[], false).unwrap();
    let scope = Scope {
        host: "local".into(),
        bot: b.clone(),
        audience: Owner,
        session: old.id.clone(),
    };
    let old_launch = BotLaunch {
        agent: "pi".into(),
        model: Some("old-model".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    let template = TemplatePlan {
        template: Some("review"),
        skills: vec!["read"],
        ..Default::default()
    };
    h.save_bot_launch(&scope, &old_launch, &template, &["project"])
        .unwrap();
    let next = me.side("pi", "codex", &[], false).unwrap();
    me.adopt(&old.id, &next.id, "pi", true).unwrap();
    let launch = h.bot_launch(&b).unwrap();
    assert_eq!(launch.agent, "codex");
    assert!(launch.model.is_none() && launch.effort.is_none());
    assert_eq!(launch.template.as_deref(), Some("review"));
    assert_eq!(launch.skills, ["read"]);
    assert_eq!(launch.projects, ["project"]);
    assert_eq!(them.home("pi").unwrap(), alice);
    assert!(me.list(true).unwrap().contains(&side));
    assert_eq!(
        them.reset(&alice.id, "pi", None, true).unwrap().agent,
        "codex"
    );
    assert!(them.side("pi", "pi", &[], false).is_err());
    assert!(them.side("pi", "codex", &[], false).is_ok());
    h.save_bot_launch(
        &Scope {
            session: next.id.clone(),
            ..scope
        },
        &old_launch,
        &template,
        &[],
    )
    .unwrap();
    assert_eq!(me.home("pi").unwrap().agent, "codex");
    assert_eq!(me.reset(&next.id, "codex", None, true).unwrap().agent, "pi");
    assert_eq!(
        h.bot_launch(&b).unwrap().model.as_deref(),
        Some("old-model")
    );
}

#[test]
fn sidebar_order_excludes_private_chat_rooms() {
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let mine = h.chats(&b, Owner).home("pi").unwrap();
    let theirs = h.chats(&b, Teammate("friend".into())).home("pi").unwrap();
    for id in [&mine.id, &theirs.id] {
        h.create_room(id, &b).unwrap();
    }
    h.set_room_sidebar_order(&b, &mine.id, &Owner, 5).unwrap();
    assert_eq!(
        h.set_room_sidebar_order(&b, &theirs.id, &Owner, 0)
            .unwrap_err()
            .code,
        "denied"
    );
    assert_eq!(
        h.room_sidebar(&b, &Owner).unwrap(),
        [(mine.id.clone(), Some(5))]
    );
    h.set_team_blocked(true).unwrap();
    assert!(h.set_room_sidebar_order(&b, &mine.id, &Owner, 3).is_err());
    assert!(h.room_sidebar(&b, &Owner).is_err());
    h.set_team_blocked(false).unwrap();
    assert_eq!(h.room_sidebar(&b, &Owner).unwrap(), [(mine.id, Some(5))]);
}

#[test]
fn remote_answers_require_the_current_chat_scope() {
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let hidden = h
        .chats(&b, Teammate("friend".into()))
        .home("pi")
        .unwrap()
        .id;
    h.create_room(&hidden, &b).unwrap();
    h.post(&hidden, &Owner, "unavailable", 0).unwrap();
    assert!(h.ask_remote_member(&hidden, 1, "mac", "bob", "q").is_err());
    let chats = h.chats(&b, Owner);
    let room = chats.side("pi", "codex", &[], false).unwrap().id;
    h.create_room(&room, &b).unwrap();
    h.post(&room, &Owner, "one", 0).unwrap();
    h.ask_remote_member(&room, 1, "mac", "bob", "q").unwrap();
    let address = format!("bot-group-room:{room}");
    let mail = waing_bots_host::groups::RoomMail {
        home: true,
        local_party: &address,
        to: &address,
        environment: "mac",
        thread: "q",
        payload: Some(r#"{"requestId":"q","botAnswer":true}"#),
        body: "yes",
    };
    chats.visible(&room, false).unwrap();
    assert!(h.collect_room_mail(mail).is_err());
    chats.visible(&room, true).unwrap();
    assert!(h.collect_room_mail(mail).unwrap());
    chats.visible(&room, false).unwrap();
    assert!(h.room_answer(&room, 1, "remote:mac:bob", &Owner).is_err());
}

#[test]
fn a_thread_turn_counts_as_unfinished_until_core_settles() {
    use waing_core::runtime::{Driver, LocalModel, Tools};
    struct NoTools;
    impl Tools for NoTools {
        fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(
            &self,
            _: &serde_json::Value,
            _: &std::sync::atomic::AtomicBool,
        ) -> waing_core::r#loop::ToolResult {
            unreachable!()
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let actor = Actor {
        bot: b.clone(),
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        role: "owner".into(),
        tenant: "local".into(),
        policy_revision: 0,
        grant_revision: 0,
    };
    let sdk = waing_core::Sdk::local(waing_core::Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    h.create_room("r", &b).unwrap();
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "active", 0).unwrap();
    let observed = std::sync::atomic::AtomicI64::new(-1);
    let on_text = |_: &str| {
        observed.store(
            h.bot_status(&actor).unwrap().unfinished,
            std::sync::atomic::Ordering::SeqCst,
        )
    };
    let mut driver = Driver::new(&LocalModel, &NoTools);
    driver.on_text = Some(&on_text);
    h.run_thread("r", &id, &Owner, &sdk, &driver)
        .unwrap()
        .unwrap();
    assert_eq!(observed.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert_eq!(h.bot_status(&actor).unwrap().unfinished, 0);
}

#[test]
fn thread_delete_is_blocked_and_pause_still_allows_stop() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use waing_core::runtime::{Driver, LocalModel, Model, Tools};
    struct Blocking(std::sync::mpsc::Sender<()>, AtomicBool);
    impl Tools for Blocking {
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
    impl Model for Blocking {
        fn respond(
            &self,
            history: &[waing_core::Message],
            abort: &AtomicBool,
            emit: &mut dyn FnMut(&str),
        ) -> waing_core::r#loop::Response {
            self.0.send(()).unwrap();
            let start = Instant::now();
            while !abort.load(Ordering::SeqCst)
                && !self.1.load(Ordering::SeqCst)
                && start.elapsed() < Duration::from_secs(5)
            {
                thread::sleep(Duration::from_millis(5));
            }
            LocalModel.respond(history, abort, emit)
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let (h, b) = owner(&temp.path().join("profile"));
    let actor = || Actor {
        bot: b.clone(),
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        role: "owner".into(),
        tenant: "local".into(),
        policy_revision: 0,
        grant_revision: 0,
    };
    let manage = |mut data: serde_json::Value| {
        data["major"] = json!(1);
        data["target"] = json!(b);
        data["expected_revision"] = json!(1);
        let bytes = data.to_string();
        let request =
            decode(&[&(bytes.len() as u32).to_be_bytes()[..], bytes.as_bytes()].concat()).unwrap();
        h.apply(Command {
            actor: actor(),
            request,
        })
    };
    let sdk = waing_core::Sdk::local(waing_core::Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    h.create_room("r", &b).unwrap();
    let id = h.create_thread("r", &Owner, &sdk, 1).unwrap().id;
    h.post_thread("r", &id, &Owner, "active", 0).unwrap();
    let (send, recv) = std::sync::mpsc::channel();
    let model = Blocking(send, AtomicBool::new(false));
    thread::scope(|s| {
        let task = s.spawn(|| h.run_thread("r", &id, &Owner, &sdk, &Driver::new(&model, &model)));
        recv.recv_timeout(Duration::from_secs(5)).unwrap();
        let deleted =
            manage(json!({"action":"bots.delete","operation_id":"delete","delete_folder":false}));
        if deleted.is_ok() {
            model.1.store(true, Ordering::SeqCst);
        }
        assert_eq!(deleted.unwrap_err().code, "work_active");
        manage(json!({"action":"bots.update","operation_id":"pause","paused":true})).unwrap();
        let stopped = h.stop_thread("r", &id, &Owner, &sdk, 1);
        if stopped.is_err() {
            model.1.store(true, Ordering::SeqCst);
        }
        stopped.unwrap();
        task.join().unwrap().unwrap();
    });
    assert_eq!(h.bot_status(&actor()).unwrap().unfinished, 0);
    assert!(h.post_thread("r", &id, &Owner, "no", 2).is_err());
}

fn chat_thread_sdk() -> waing_core::Sdk {
    waing_core::Sdk::local(waing_core::Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap()
}

#[test]
fn linked_chat_waiting_work_blocks_reset_adoption_and_hiding_until_stopped() {
    let temp = tempfile::tempdir().unwrap();
    let (h, bot) = owner(&temp.path().join("profile"));
    let me = h.chats(&bot, Owner);
    let home = me.home("pi").unwrap().id;
    let side = me.side("pi", "codex", &[], false).unwrap().id;
    let sdk = chat_thread_sdk();
    h.create_room(&home, &bot).unwrap();
    let thread = h.create_thread(&home, &Owner, &sdk, 1).unwrap().id;
    h.post_thread(&home, &thread, &Owner, "waiting", 0).unwrap();
    assert_eq!(
        me.reset(&home, "pi", None, true).unwrap_err().code,
        "work_active"
    );
    assert_eq!(
        me.adopt(&home, &side, "pi", true).unwrap_err().code,
        "work_active"
    );
    assert_eq!(me.visible(&home, false).unwrap_err().code, "work_active");
    me.visible(&side, false).unwrap();
    assert_eq!(me.home("pi").unwrap().id, home);
    h.stop_thread(&home, &thread, &Owner, &sdk, 1).unwrap();
    let new = me.reset(&home, "pi", None, true).unwrap();
    assert_ne!(home, new.id);
    assert!(
        h.post_thread(&home, &thread, &Owner, "too late", 2)
            .is_err()
    );
}

#[test]
fn linked_chat_group_side_is_neither_empty_nor_adoptable() {
    let temp = tempfile::tempdir().unwrap();
    let (h, bot) = owner(&temp.path().join("profile"));
    let me = h.chats(&bot, Owner);
    let home = me.home("pi").unwrap().id;
    let group = me.side("pi", "codex", &[], false).unwrap().id;
    let sdk = chat_thread_sdk();
    h.create_room(&group, &bot).unwrap();
    let id = h.create_thread(&group, &Owner, &sdk, 1).unwrap().id;
    h.post_thread(&group, &id, &Owner, "queued", 0).unwrap();
    assert_eq!(
        me.adopt(&home, &group, "pi", true).unwrap_err().code,
        "invalid_continuation"
    );
    let fresh = me.side("pi", "codex", &[], false).unwrap().id;
    assert_ne!(fresh, group);
    assert_eq!(me.side("pi", "codex", &[], false).unwrap().id, fresh);
    me.visible(&fresh, false).unwrap();
    assert_ne!(me.side("pi", "codex", &[], false).unwrap().id, group);
    assert!(me.reset(&home, "pi", None, true).is_ok());
    assert_eq!(me.visible(&group, false).unwrap_err().code, "work_active");
    h.stop_thread(&group, &id, &Owner, &sdk, 1).unwrap();
    me.visible(&group, false).unwrap();
    assert!(h.post_thread(&group, &id, &Owner, "closed", 2).is_err());
}

#[test]
fn linked_chat_active_turn_blocks_replacement_until_core_settles() {
    use waing_core::runtime::{Driver, LocalModel, Tools};
    struct NoTools;
    impl Tools for NoTools {
        fn authorize(&self, _: &serde_json::Value) -> Result<(), String> {
            unreachable!()
        }
        fn execute(
            &self,
            _: &serde_json::Value,
            _: &std::sync::atomic::AtomicBool,
        ) -> waing_core::r#loop::ToolResult {
            unreachable!()
        }
    }
    let temp = tempfile::tempdir().unwrap();
    let (h, bot) = owner(&temp.path().join("profile"));
    let me = h.chats(&bot, Owner);
    let home = me.home("pi").unwrap().id;
    let sdk = chat_thread_sdk();
    h.create_room(&home, &bot).unwrap();
    let id = h.create_thread(&home, &Owner, &sdk, 1).unwrap().id;
    h.post_thread(&home, &id, &Owner, "active", 0).unwrap();
    let checked = std::sync::atomic::AtomicBool::new(false);
    let on_text = |_: &str| {
        assert_eq!(
            me.reset(&home, "pi", None, true).unwrap_err().code,
            "work_active"
        );
        assert_eq!(me.visible(&home, false).unwrap_err().code, "work_active");
        checked.store(true, std::sync::atomic::Ordering::SeqCst);
    };
    let mut driver = Driver::new(&LocalModel, &NoTools);
    driver.on_text = Some(&on_text);
    h.run_thread(&home, &id, &Owner, &sdk, &driver)
        .unwrap()
        .unwrap();
    assert!(checked.load(std::sync::atomic::Ordering::SeqCst));
    me.reset(&home, "pi", None, true).unwrap();
}
