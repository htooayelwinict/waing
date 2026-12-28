use super::*;
use crate::{imports::Making, turns::{Audience, Card}};
use serde_json::Map;

// A local admitted turn with its host-generated principal, request and receipt.
// No runner, network or provider is needed for these storage cases.
struct Turn {
    _profile: tempfile::TempDir,
    supervisor: Supervisor,
    actor: Actor,
    attempt: Attempt,
}

impl Turn {
    fn new() -> Self {
        let profile = crate::test_profile();
        let host = crate::open(profile.path()).unwrap();
        let bot = {
            let _guard = crate::imports::applying();
            host.make_once("test:import", "d", &Making {
                name: "Scout", agent: "claude", package: None, tool_ids: &[],
                setup: Map::new(), soul: None, finish: None,
            }).unwrap().bot
        };
        let actor = Actor {
            bot, host: "local".into(), tenant: "local".into(), role: "owner".into(),
            origin: "terminal".into(), person: "owner".into(), grant_revision: 0, policy_revision: 0,
        };
        let chats = host.chats(&actor.bot, Audience::Owner);
        let session = chats.home("waing").unwrap().id;
        let card = Card { id: "op", text: "migrate", sender: "owner", ..Default::default() };
        chats.enqueue(&session, &card, false, false).unwrap();
        chats.claim(&session, "op").unwrap().unwrap();
        let supervisor = Supervisor::native(&host).unwrap();
        let attempt = Attempt { session, generation: 1, epoch: 1 };
        let request = json!({"method":"submit","major":1,"expected_revision":0,"target":actor.bot,
            "operation_id":"op","generation":1,"turn_id":"turn","payload":"migrate"});
        let digest = sha256(waing_bots_wire::canonical(&json!({
            "actor":actor, "session":attempt.session, "request":request,
        })).as_bytes());
        let receipt = json!({"operation_id":"op","digest":digest,"status":"accepted","cursor":1,"revision":1});
        let raw = waing_bots_wire::canonical(&json!({"method":"admit","actor":actor,"request":request}));
        let principal = json!(["local","local",actor.bot,"owner","terminal","owner"]);
        let db = host.connection().unwrap();
        db.execute_batch(crate::identity::TABLES).unwrap();
        db.execute("INSERT INTO engine_principals(session,bot,principal,chat) VALUES(?,?,?,1)",
            params![attempt.session,actor.bot,principal.to_string()]).unwrap();
        let key: [u8; 32] = db.query_row(
            "INSERT INTO engine_attempts(session,secret,epoch,owner,starting,implementation)
             VALUES(?,randomblob(32),1,?,0,?) RETURNING secret",
            params![attempt.session,host.instance,supervisor.implementation()], |row| row.get(0)
        ).unwrap();
        let proof = waing_bots_wire::engine::sign(&key, "admission", &json!([attempt.session,1,receipt]));
        db.execute("INSERT INTO engine_intents(session,generation,op,digest,body,receipt,proof,dispatched)
            VALUES(?,1,'op',?,?,?,?,1)", params![attempt.session,digest,raw,receipt.to_string(),proof]).unwrap();
        drop(db);
        Self { _profile: profile, supervisor, actor, attempt }
    }
    fn call<'a>(&'a self, id: &'a str) -> CardCall<'a> {
        CardCall { attempt: &self.attempt, actor: &self.actor, operation: "op", call_id: id }
    }
    fn count(&self) -> usize {
        self.supervisor.host.chats(&self.actor.bot, Audience::Owner)
            .messages(&self.attempt.session).unwrap().iter().filter(|m| m.state == "status").count()
    }
}

fn plan() -> Value {
    json!({"app":" OpenClaw ","name":"Desk","again":true,"items":[
        {"group":"stays","what":"history","why":"private"},
        {"group":"comes","what":"identity","to":"Soul","why":"approved"}
    ]})
}

#[test]
fn plans_and_done_are_bound_status_messages_never_new_turns() {
    let turn = Turn::new();
    let s = &turn.supervisor;
    let call = turn.call("plan");
    let first = s.import_plan_card(&call, &plan()).unwrap();
    assert_eq!(first["botImportPlan"]["botId"], turn.actor.bot);
    assert_eq!(first["botImportPlan"]["app"], "OpenClaw");
    let text = first["text"].as_str().unwrap();
    assert!(text.find("identity").unwrap() < text.find("history").unwrap());
    assert_eq!(s.import_plan_card(&call, &plan()).unwrap(), first);
    let mut changed = plan();
    changed["again"] = json!(false);
    assert_eq!(s.import_plan_card(&call, &changed).unwrap_err().code, "operation_conflict");
    let done = json!({"app":"Hermes","name":"Desk","created":[
        {"kind":"automations","what":"Morning digest","detail":"paused"}],
        "stayed":["history"],"paused":1});
    let body = s.import_done_card(&turn.call("done"), &done).unwrap();
    assert_eq!(body["presentation"], "bot-import-done");
    assert!(body["text"].as_str().unwrap().contains("switched off"));
    assert_eq!(turn.count(), 2);
    let chats = s.host.chats(&turn.actor.bot, Audience::Owner);
    assert!(chats.messages(&turn.attempt.session).unwrap().iter().all(|m| m.state != "queued"));
    assert_eq!(s.host.roster(&Audience::Owner).unwrap().len(), 1);
}

#[test]
fn refuse_untrusted_identity_malformed_entries_and_stale_turns_without_writing() {
    let turn = Turn::new();
    let s = &turn.supervisor;
    for (field, value) in [
        ("botId", json!("other")), ("callerSessionId", json!("unbound")),
        ("items", json!([])), ("items", Value::Array(vec![plan()["items"][0].clone(); 41])),
        ("app", json!("😀".repeat(31))), ("again", json!(0)),
    ] {
        let mut invalid = plan();
        invalid[field] = value;
        assert!(s.import_plan_card(&turn.call("bad"), &invalid).is_err());
    }
    let invalid = json!({"app":"App","name":"Desk","created":[],"stayed":[],"paused":501});
    assert!(s.import_done_card(&turn.call("bad"), &invalid).is_err());
    let wrong = CardCall { operation: "other", ..turn.call("p") };
    assert!(s.import_plan_card(&wrong, &plan()).is_err());
    let remote = Actor {
        bot: turn.actor.bot.clone(), host: "remote".into(), tenant: "local".into(),
        role: "owner".into(), person: "owner".into(), origin: "terminal".into(),
        grant_revision: 0, policy_revision: 0,
    };
    let paired = CardCall { actor: &remote, ..turn.call("p") };
    assert!(s.import_plan_card(&paired, &plan()).is_err());
    s.host.chats(&turn.actor.bot, Audience::Owner).finish(&turn.attempt.session,"op","done").unwrap();
    assert!(s.import_plan_card(&turn.call("p"), &plan()).is_err());
    assert_eq!(turn.count(), 0);
}

#[test]
fn no_cards_in_groups_look_runs_or_replaced_or_unproven_chats() {
    for sql in [
        "UPDATE bot_chats SET retired=1",
        "UPDATE bot_chats SET viewer='account:guest'",
        "UPDATE engine_attempts SET epoch=2",
        "UPDATE engine_principals SET principal='[]'",
        "UPDATE engine_intents SET proof=NULL",
        "UPDATE engine_intents SET body='{}'",
        "UPDATE bot_chat_messages SET body=json_set(body,'$.sender','teammate')",
        "UPDATE bot_chat_messages SET body=json_set(body,'$.text','replaced')",
        "UPDATE bot_chat_messages SET body=json_set(body,'$.connector',1)",
        "INSERT INTO engine_events VALUES((SELECT id FROM bot_chats),1,'op','settled',1,'fixture',NULL)",
        "UPDATE bots SET paused=1",
        "CREATE TABLE IF NOT EXISTS rooms(id TEXT,bot TEXT);
         INSERT INTO rooms(id,bot) SELECT id,'other' FROM bot_chats",
        "CREATE TABLE look_runs(session TEXT); INSERT INTO look_runs SELECT id FROM bot_chats",
    ] {
        let turn = Turn::new();
        turn.supervisor.host.connection().unwrap().execute_batch(sql).unwrap();
        assert!(turn.supervisor.import_plan_card(&turn.call("p"), &plan()).is_err());
        let count: i64 = turn.supervisor.host.connection().unwrap().query_row(
            "SELECT count(*) FROM bot_chat_messages WHERE state='status'", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
    }
}

#[test]
fn cards_survive_reopen_but_old_turn_cannot_append_again() {
    let Turn { _profile: profile, supervisor, actor, attempt } = Turn::new();
    let call = CardCall { actor: &actor, attempt: &attempt, operation: "op", call_id: "plan" };
    let card = supervisor.import_plan_card(&call, &plan()).unwrap();
    drop(supervisor);
    let host = crate::open(profile.path()).unwrap();
    let new = Supervisor::native(&host).unwrap();
    assert!(new.import_plan_card(&call, &plan()).is_err());
    let rows = host.chats(&actor.bot, Audience::Owner).messages(&attempt.session).unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1].body, card);
    assert_eq!(rows[1].state, "status");
}

#[test]
fn board_calls_keep_the_personal_session_but_never_inherit_group_membership() {
    let turn = Turn::new();
    let s = &turn.supervisor;
    let call = turn.call("board");
    s.with_card_turn(&call, |t| {
        t.execute("INSERT INTO rooms(id,bot) VALUES(?,?)",
            params![turn.attempt.session,turn.actor.bot]).unwrap();
        t.execute("INSERT INTO work_items(id,room,title,priority) VALUES('42',?,'Review',0)",
            [&turn.attempt.session]).unwrap();
        Ok(())
    }).unwrap();
    s.with_card_turn(&call, |_| Ok(())).unwrap();
    // A handoff may move the last Item without retiring the original chat.
    s.host.connection().unwrap().execute("DELETE FROM work_items WHERE id='42'", []).unwrap();
    s.with_card_turn(&call, |_| Ok(())).unwrap();
    s.host.connection().unwrap().execute(
        "INSERT INTO members(room,actor,active,epoch) VALUES(?,'guest',0,2)",
        [&turn.attempt.session],
    ).unwrap();
    assert!(s.with_card_turn(&call, |_| Ok(())).is_err());
    s.host.connection().unwrap().execute("UPDATE members SET active=1,epoch=3", []).unwrap();
    assert!(s.with_card_turn(&call, |_| Ok(())).is_err());
}

#[test]
fn offer_card_and_proposal_commit_together_and_retry_returns_one_offer() {
    let turn = Turn::new();
    let s = &turn.supervisor;
    let call = turn.call("offer");
    let taken = json!({"name":" scout ","purpose":"Help"});
    assert!(s.create_offer_card(&call, &taken, 100).unwrap().is_none());
    let input = json!({"name":"Desk","purpose":"Help","agent":"codex"});
    let mut remote = input.clone();
    remote["on"] = json!("remote");
    assert!(s.create_offer_card(&call, &remote, 100).is_err());
    s.host.connection().unwrap().execute_batch(
        "CREATE TRIGGER reject_status BEFORE INSERT ON bot_chat_messages
         WHEN NEW.state='status' BEGIN SELECT RAISE(ABORT,'held'); END;").unwrap();
    assert!(s.create_offer_card(&call, &input, 100).is_err());
    s.host.connection().unwrap().execute_batch("DROP TRIGGER reject_status").unwrap();
    let body = s.create_offer_card(&call, &input, 200).unwrap().unwrap();
    assert_eq!(s.create_offer_card(&call, &input, 300).unwrap().unwrap(), body);
    assert_eq!(turn.count(), 1);
    let offer = &body["botCreateOfferWithAgent"];
    assert_eq!(offer["offeredAt"], 200);
    let row = s.host.offer(&Audience::Owner, &turn.actor.bot, offer["offerId"].as_str().unwrap()).unwrap();
    assert_eq!(row.name, "Desk");
    assert_eq!(row.state, "open");
    assert_eq!(s.host.roster(&Audience::Owner).unwrap().len(), 1);
    let default = s.create_offer_card(&turn.call("plain"), &json!({"name":"Scout 2","purpose":"Assist"}), 500)
        .unwrap().unwrap();
    assert_eq!(default["presentation"], "bot-create-offer");
    assert!(default["botCreateOffer"]["proposal"]["agent"].is_null());
}

#[test]
fn orchestration_channel_is_one_call_and_has_no_sender_fields() {
    use std::{io::{Read, Write}, os::unix::net::UnixStream};
    let turn = Turn::new();
    let send = |value: Value| {
        let (mut child, mut host) = UnixStream::pair().unwrap();
        let raw = waing_bots_wire::canonical(&value);
        child.write_all(&(raw.len() as u32).to_be_bytes()).unwrap();
        child.write_all(raw.as_bytes()).unwrap();
        turn.supervisor.orchestration_channel(&turn.call("board-add"), &mut host).unwrap();
        let mut header = [0;4];
        child.read_exact(&mut header).unwrap();
        let mut body = vec![0;u32::from_be_bytes(header) as usize];
        child.read_exact(&mut body).unwrap();
        serde_json::from_slice::<Value>(&body).unwrap()
    };
    assert_eq!(send(json!({"action":"item.list","sender":"owner"}))["error"],"invalid_request");
    let input = json!({"action":"item.add","text":"Check totals"});
    let result = send(input.clone());
    assert_eq!(result["data"]["version"],0);
    assert_eq!(send(input),result);
    assert_eq!(send(json!({"action":"item.add","text":"Replaced"}))["error"],"operation_conflict");
}

#[test]
fn status_card_history_does_not_invent_a_turn() {
    let status = crate::chats::Message {
        id:"status:1".into(), body:json!({"kind":"status","text":"Import ready"}),
        state:"status".into(), restart_held:false, result:None,
    };
    assert_eq!(crate::ipc::history(&[status]),"Import ready");
}
