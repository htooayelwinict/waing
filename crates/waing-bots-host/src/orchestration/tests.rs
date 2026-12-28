use super::*;
use crate::{Host, turns::Audience};
#[path="../../tests/support/matched_runner.rs"]
mod matched_runner;

fn actor(host: &Host, name: &str) -> Actor {
    let made = host.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":format!("make-{name}"),"name":name})).unwrap();
    let bot = made["bot"]["id"].as_str().unwrap().to_owned();
    let session = host.chats(&bot, Audience::Owner).home("waing").unwrap().id;
    host.create_room(&session, &bot).unwrap();
    Actor { bot, session, owner:false }
}

fn run(host: &Host, actor: &Actor, n: u64, request: Value) -> Result<Value> {
    let request = Request::parse(&request)?;
    host.lifecycle(|t| dispatch(t, actor, &request, &format!("{n:032x}"), 1_000))
}

#[test]
fn status_without_an_item_requires_one_open_item_in_the_sending_chat() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let atlas = actor(&host, "Atlas");
    let iris = actor(&host, "Iris");
    let note = json!({"action":"send","type":"status","to":"bot:Atlas",
        "subject":"Checking","body":"Waiting on totals"});
    for (key, value) in [("itemId", json!("42")), ("expectedVersion", json!(0))] {
        let mut partial = note.clone();
        partial[key] = value;
        assert!(Request::parse(&partial).is_err());
    }
    host.add_item(&atlas.session, "41", "Other chat", 0).unwrap();
    assert_eq!(run(&host, &iris, 1, note.clone()).unwrap_err().code, "invalid_request");
    host.add_item(&iris.session, "42", "Check totals", 0).unwrap();
    let result = run(&host, &iris, 2, note.clone()).unwrap();
    assert_eq!(result["itemId"], "42");
    assert_eq!(result["version"], 1);
    assert_eq!(result["recipients"], 0);
    assert_eq!(result["messages"], json!([]));
    assert_eq!(run(&host, &atlas, 3, json!({"action":"inbox"})).unwrap()["messages"], json!([]));
    let ask = json!({"action":"send","type":"question","to":"bot:Iris",
        "subject":"Totals?","itemId":"42"});
    // Only the owning bot can reference the item. An unscoped question also blocks a status.
    assert!(run(&host, &atlas, 4, ask).is_err());
    run(&host, &atlas, 5, json!({"action":"send","type":"question",
        "to":"bot:Iris","subject":"Totals?"})).unwrap();
    assert_eq!(run(&host, &iris, 6, note.clone()).unwrap_err().code, "bot_ask_waiting");
    host.add_item(&iris.session, "43", "Second task", 0).unwrap();
    assert_eq!(run(&host, &iris, 7, note.clone()).unwrap_err().code, "invalid_request");
    assert_eq!(run(&host, &iris, 2, note).unwrap(), result);
}

#[test]
fn status_does_not_wake() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let atlas = actor(&host,"Atlas");
    let iris = actor(&host,"Iris");
    host.add_item(&iris.session,"42","Check totals",0).unwrap();
    let status = json!({"action":"send","type":"status","to":"bot:Atlas",
        "subject":"Checking","itemId":"42","expectedVersion":0});
    let result = run(&host,&iris,1,status.clone()).unwrap();
    assert_eq!(result["recipients"],0);
    assert_eq!(result["messages"],json!([]));
    assert_eq!(run(&host,&iris,1,status.clone()).unwrap(),result);
    let mut changed = status.clone();
    changed["subject"] = json!("Different");
    assert_eq!(run(&host,&iris,1,changed).unwrap_err().code,"operation_conflict");
    assert_eq!(run(&host,&atlas,2,json!({"action":"inbox"})).unwrap()["messages"],json!([]));
    let question = json!({"action":"send","to":"bot:Iris","type":"question",
        "subject":"Check totals","body":"Are refunds included?"});
    let sent = run(&host,&atlas,3,question.clone()).unwrap();
    assert_eq!(sent,run(&host,&atlas,3,question).unwrap());
    let mail = run(&host,&iris,4,json!({"action":"inbox"})).unwrap();
    assert_eq!(mail["messages"][0]["message_id"],sent["message_id"]);
    assert_eq!(run(&host,&iris,5,json!({"action":"check"})).unwrap()["messages"].as_array().unwrap().len(),1);
    assert_eq!(run(&host,&iris,6,json!({"action":"check"})).unwrap()["messages"],json!([]));
    let reply = json!({"action":"reply","id":sent["message_id"],"body":"Still looking"});
    assert!(run(&host,&atlas,7,reply.clone()).is_err());
    let answered = run(&host,&iris,7,reply.clone()).unwrap();
    assert_eq!(run(&host,&iris,7,reply).unwrap(),answered);
    let mut update = status;
    update["expectedVersion"] = result["version"].clone();
    assert_eq!(run(&host,&iris,8,update.clone()).unwrap_err().code,"bot_ask_waiting");
    let request = Request::parse(&update).unwrap();
    host.lifecycle(|t| dispatch(t,&iris,&request,&format!("{:032x}",8),86_401_001)).unwrap();
    let replies = run(&host,&atlas,9,json!({"action":"check"})).unwrap();
    assert_eq!(replies["messages"].as_array().unwrap().len(),1);
    assert_eq!(replies["messages"][0]["root"],sent["message_id"]);
    assert_eq!(replies["messages"][0]["sequence"],1);
}

#[test]
fn reassignment_does_not_redirect_old_mail() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let mut atlas = actor(&host,"Atlas");
    let iris = actor(&host,"Iris");
    let dawn = actor(&host,"Dawn");
    host.add_item(&atlas.session,"42","Check totals",0).unwrap();
    let first = run(&host,&atlas,1,json!({"action":"send","type":"question","itemId":"42",
        "to":"bot:Iris","subject":"Check totals"})).unwrap();
    atlas.owner = true;
    let transfer = json!({"action":"item.reassign","itemId":"42","expectedVersion":0,"to":"bot:Dawn"});
    let assigned = run(&host,&atlas,2,transfer.clone()).unwrap();
    assert_eq!(assigned,run(&host,&atlas,2,transfer).unwrap());
    let iris_box = run(&host,&iris,3,json!({"action":"inbox"})).unwrap();
    assert_eq!(iris_box["messages"][0]["message_id"],first["message_id"]);
    let dawn_box = run(&host,&dawn,4,json!({"action":"inbox"})).unwrap();
    assert_eq!(dawn_box["messages"].as_array().unwrap().len(),1);
    assert_eq!(dawn_box["messages"][0]["type"],"handoff");
    assert!(run(&host,&dawn,5,json!({"action":"reply","id":first["message_id"],"body":"forged"})).is_err());
    host.chats(&iris.bot,Audience::Owner).reset(&iris.session,"waing",None,false).unwrap();
    assert!(run(&host,&iris,6,json!({"action":"check"})).is_err());
}

#[test]
fn a_returned_assignment_does_not_reauthorize_an_old_handoff() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let mut atlas = actor(&host, "Atlas");
    let mut iris = actor(&host, "Iris");
    atlas.owner = true;
    iris.owner = true;
    host.add_item(&atlas.session,"42","Check totals",0).unwrap();
    let transfer = |source:&Actor, op, version, recipient:&str| {
        let receipt = run(&host, source, op, json!({"action":"item.reassign","itemId":"42",
            "expectedVersion":version,"to":recipient})).unwrap();
        receipt["handoff"]["message_id"].as_str().unwrap().to_owned()
    };
    let first = transfer(&atlas, 1, 0, "bot:Iris");
    transfer(&iris, 2, 1, "bot:Atlas");
    let latest = transfer(&atlas, 3, 2, "bot:Iris");
    let check = |id:&str| host.reserve_handoff(&iris.bot, &iris.session, id, "42");
    assert!(check(&first).is_err());
    check(&latest).unwrap();
}

#[test]
#[ignore = "requires the matched native runner"]
fn a_stale_reserved_handoff_does_not_block_the_recipient_chat() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let mut atlas = actor(&host, "Atlas");
    let mut iris = actor(&host, "Iris");
    atlas.owner = true;
    iris.owner = true;
    host.add_item(&atlas.session,"42","Check totals",0).unwrap();
    let receipt = run(&host, &atlas, 1, json!({"action":"item.reassign","itemId":"42",
        "expectedVersion":0,"to":"bot:Iris"})).unwrap();
    let latest = receipt["handoff"]["message_id"].as_str().unwrap().to_owned();
    host.reserve_handoff(&iris.bot, &iris.session, &latest, "42").unwrap();
    // The assignment changes after the durable reservation and before the
    // runner writes its first card. This cannot hold the recipient's Home.
    run(&host, &iris, 2, json!({"action":"item.reassign","itemId":"42",
        "expectedVersion":1,"to":"bot:Atlas"})).unwrap();
    let supervisor = Supervisor::openai_mail(&host,
        waing_host::openai::OpenAi::loopback("gpt-5.4", 1).unwrap(), &latest).unwrap();
    let result = delivery::deliver_with(&supervisor,&iris.bot,&iris.session,&latest,
        &matched_runner::runner());
    assert!(result.is_err());
    assert!(host.chats(&iris.bot, Audience::Owner).messages(&iris.session).unwrap().is_empty());
}
