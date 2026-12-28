use super::{Actor, item};
use crate::{Host, Result, items::{Prompt, Status}, turns::Audience};
use serde_json::{Value, json};

fn actor(host: &Host, name: &str, owner: bool) -> Actor {
    let made = host.roster_change("local", json!({
        "action":"bots.create","target":"local","operation_id":format!("create-{name}"),"name":name
    })).unwrap();
    let bot = made["bot"]["id"].as_str().unwrap().to_owned();
    let session = host.chats(&bot, Audience::Owner).home("waing").unwrap().id;
    Actor { bot, session, owner }
}

fn request(host: &Host, who: &Actor, mut input: Value) -> Result<Value> {
    if !matches!(input["action"].as_str(), Some("item.list" | "item.show")) && input.get("op").is_none() {
        input["op"] = json!(format!("{:032x}", input["expectedVersion"].as_i64().unwrap_or(0) + 1));
    }
    host.lifecycle(|t| item(t, who, &input))
}

#[test]
fn stale_edit_and_reply() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let bot = actor(&host, "Atlas", false);
    let owner = Actor { bot: bot.bot.clone(), session: bot.session.clone(), owner: true };
    host.create_room(&bot.session, &bot.bot).unwrap();
    host.add_item(&bot.session, "42", "Check totals", 0).unwrap();
    for version in 0..7 {
        host.change_item("42", version, Status::Working, "Review").unwrap();
    }
    let prompt = Prompt {
        id: "approval", room: &bot.session, session: &bot.session,
        generation: 1, policy: 1, arguments: "review", expires: 100,
    };
    host.ask(&prompt).unwrap();
    host.approve(&prompt, &Audience::Owner, 1).unwrap();
    let edited = request(&host, &bot, json!({
        "action":"item.set","itemId":"42","expectedVersion":7,"status":"needs_you","text":"Check?"
    })).unwrap();
    assert_eq!(edited["version"], 8);
    let mut reply = json!({"action":"item.comment","itemId":"42","expectedVersion":7,"text":"Context"});
    assert_eq!(request(&host, &owner, reply.clone()).unwrap_err().code, "item_changed");
    reply["expectedVersion"] = json!(8);
    assert_eq!(request(&host, &owner, reply).unwrap()["version"], 9);
    let shown = request(&host, &bot, json!({"action":"item.show","itemId":"42"})).unwrap();
    assert_eq!(shown["status"], "needs_you");
    assert_eq!(shown["version"], 9);
    assert_eq!(shown["history"].as_array().unwrap().last().unwrap()["text"], "Context");
    assert!(host.unread("42", &Audience::Owner).unwrap());
    assert!(host.consume(&prompt, 2).unwrap());
    assert!(!host.consume(&prompt, 3).unwrap());
}

#[test]
fn visibility_precedes_paging_and_rechecks_chat_and_bot() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let atlas = actor(&host, "Atlas", false);
    let iris = actor(&host, "Iris", true);
    let foreign = host.chats(&atlas.bot, Audience::Teammate("guest".into())).home("claude").unwrap();
    for (room, bot, id) in [
        (&iris.session, &iris.bot, "foreign"),
        (&foreign.id, &atlas.bot, "private"),
        (&atlas.session, &atlas.bot, "mine"),
    ] {
        host.create_room(room, bot).unwrap();
        host.add_item(room, id, id, 1).unwrap();
    }
    let list = json!({"action":"item.list","offset":0,"limit":1});
    let page = request(&host, &atlas, list.clone()).unwrap();
    assert_eq!(page["total"], 1);
    assert_eq!(page["items"][0]["itemId"], "mine");
    assert_eq!(page["items"][0]["version"], 0);
    for id in ["foreign", "private", "missing"] {
        let read = json!({"action":"item.show","itemId":id});
        assert_eq!(request(&host, &atlas, read).unwrap_err().code, "item_missing");
    }
    let forged = Actor { bot: atlas.bot.clone(), session: iris.session.clone(), owner: false };
    assert!(request(&host, &forged, list.clone()).is_err());
    host.chats(&atlas.bot, Audience::Owner).reset(&atlas.session, "waing", None, false).unwrap();
    assert!(request(&host, &atlas, list).is_err());
}

#[test]
fn status_does_not_wake_and_close_obeys_live_work() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let atlas = actor(&host, "Atlas", false);
    let add = json!({"action":"item.add","text":"Test wait","op":"11111111111111111111111111111111"});
    let added = request(&host, &atlas, add).unwrap();
    let id = added["itemId"].as_str().unwrap();
    let before = host.wakes(&atlas.session, &Audience::Owner).unwrap();
    let note = request(&host, &atlas, json!({"action":"item.status","itemId":id,
        "expectedVersion":added["version"],"text":"Rechecking"})).unwrap();
    assert_eq!(note["recipients"], 0);
    assert_eq!(note["messages"], json!([]));
    assert_eq!(host.wakes(&atlas.session, &Audience::Owner).unwrap(), before);
    assert_eq!(host.item(id).unwrap().1, Status::Planned);
    host.wait("wait", &atlas.session, 1, None).unwrap();
    let version = note["version"].as_i64().unwrap();
    host.link_wait(id, "wait", version).unwrap();
    let close = json!({"action":"item.done","itemId":id,"expectedVersion":version+1,"text":"Finished"});
    assert_eq!(request(&host, &atlas, close.clone()).unwrap_err().code, "item_has_open_work");
    assert!(host.wake("wait", 2, true).unwrap());
    let closed = request(&host, &atlas, close).unwrap();
    assert_eq!(closed["status"], "done");
    assert_eq!(host.close_note(id).unwrap().as_deref(), Some("Finished"));
    assert_eq!(request(&host, &atlas, json!({"action":"item.status","itemId":id,
        "expectedVersion":closed["version"],"text":"Too late"})).unwrap_err().code, "item_closed");
}

#[test]
fn human_assignment_blocks_bot_edits_and_bot_handoffs_keep_history() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let atlas = actor(&host, "Atlas", true);
    let iris = actor(&host, "Iris", false);
    let bot = Actor { bot: atlas.bot.clone(), session: atlas.session.clone(), owner: false };
    host.create_room(&atlas.session, &atlas.bot).unwrap();
    host.add_item(&atlas.session, "42", "Review", 0).unwrap();
    let human = request(&host, &atlas, json!({"action":"item.reassign","itemId":"42",
        "expectedVersion":0,"to":"human"})).unwrap();
    assert_eq!(human["version"], 1);
    assert!(human.get("recipientBotId").is_none());
    assert!(request(&host, &bot, json!({"action":"item.cancel","itemId":"42",
        "expectedVersion":1,"text":"No"})).is_err());
    let reassign = json!({"action":"item.reassign","itemId":"42","expectedVersion":1,"to":"bot:Iris"});
    assert!(request(&host, &bot, reassign.clone()).is_err());
    let rollback: Result<()> = host.lifecycle(|t| {
        let mut staged = reassign.clone();
        staged["op"] = json!("22222222222222222222222222222222");
        item(t, &atlas, &staged)?;
        Err(crate::fault("mail_failed"))
    });
    assert_eq!(rollback.unwrap_err().code, "mail_failed");
    assert_eq!(host.item("42").unwrap().0, 1);
    let moved = request(&host, &atlas, reassign).unwrap();
    assert_eq!(moved["changed"], true);
    assert_eq!(moved["recipientBotId"], iris.bot);
    assert_eq!(moved["recipientSession"], iris.session);
    let show = json!({"action":"item.show","itemId":"42"});
    assert!(request(&host, &atlas, show.clone()).is_err());
    let shown = request(&host, &iris, show).unwrap();
    assert_eq!(shown["history"].as_array().unwrap().len(), 2);
    let same = request(&host, &iris, json!({"action":"item.reassign","itemId":"42",
        "expectedVersion":2,"to":"bot:Iris"})).unwrap();
    assert_eq!(same["changed"], false);
    assert_eq!(same["version"], 2);
}

#[test]
fn a_bot_cannot_reopen_an_owner_cancellation_or_bypass_guard_via_set() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let atlas = actor(&host, "Atlas", false);
    let owner = Actor { bot: atlas.bot.clone(), session: atlas.session.clone(), owner: true };
    host.create_room(&atlas.session, &atlas.bot).unwrap();
    host.add_item(&atlas.session, "42", "Test", 0).unwrap();
    host.wait("hold", &atlas.session, 0, None).unwrap();
    host.link_wait("42", "hold", 0).unwrap();
    let close = json!({"action":"item.set","itemId":"42","expectedVersion":1,
        "status":"canceled","text":"Not needed"});
    assert_eq!(request(&host, &owner, close.clone()).unwrap_err().code, "item_has_open_work");
    host.wake("hold", 1, true).unwrap();
    request(&host, &owner, close).unwrap();
    let reopen = json!({"action":"item.set","itemId":"42","expectedVersion":2,"status":"planned"});
    assert_eq!(request(&host, &atlas, reopen.clone()).unwrap_err().code, "item_closed");
    assert_eq!(request(&host, &owner, reopen).unwrap()["version"], 3);
    assert!(host.close_note("42").unwrap().is_none());
}
