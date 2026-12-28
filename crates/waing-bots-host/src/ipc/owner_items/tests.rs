use crate::{Host, Result, ipc, items::{LinkKind, Prompt, Status, Writer},
    session_adapter::EXECUTOR, turns::Audience};
use serde_json::{Value, json};
mod resources;

fn call(h: &Host, bot: &str, request: Value) -> Result<Value> {
    let q = json!({"panel":"items","roster":h.roster_id,"bot":bot,"request":request});
    ipc::panel(h, &q, None, &ipc::telegram::State::default()).map(|v| v["data"].clone())
}

fn setup() -> (tempfile::TempDir, Host, String, String) {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":"create","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    let home = h.chats(&bot, Audience::Owner).home(EXECUTOR).unwrap().id;
    let add = json!({"action":"add","chatId":home,"requestId":"a".repeat(32),"title":"Plan"});
    assert_eq!(call(&h, &bot, add.clone()).unwrap(), call(&h, &bot, add).unwrap());
    (dir, h, bot, home)
}

#[test]
fn owner_board_revisions_snooze_history_and_opened_survive_restart() {
    let (dir, h, bot, _) = setup();
    let id = "a".repeat(32);
    let run = |r| call(&h, &bot, r);
    let first = run(json!({"action":"list"})).unwrap();
    assert_eq!(first["items"][0]["status"], "planned");
    run(json!({"action":"mark","item":id,"revision":0})).unwrap();
    assert!(!h.unread(&id, &Audience::Owner).unwrap());
    run(json!({"action":"status","item":id,"revision":0,"status":"working"})).unwrap();
    let seen = run(json!({"action":"list"})).unwrap()["latestEventId"].clone();
    assert!(run(json!({"action":"status","item":id,"revision":1,"status":"waiting"})).is_err());
    run(json!({"action":"status","item":id,"revision":1,"status":"waiting","note":"Check back"})).unwrap();
    run(json!({"action":"opened","seenEventId":seen})).unwrap();
    assert!(h.unread(&id, &Audience::Owner).unwrap(), "newer event must stay unread");
    let until = crate::imports::now_ms() + 60_000;
    assert_eq!(run(json!({"action":"snooze","item":id,"revision":1,"until":until}))
        .unwrap_err().code, "item_changed");
    run(json!({"action":"snooze","item":id,"revision":2,"until":until})).unwrap();
    assert_eq!(run(json!({"action":"inbox"})).unwrap()["items"], json!([]));
    run(json!({"action":"snooze","item":id,"revision":3,"until":"clear"})).unwrap();
    run(json!({"action":"reassign","item":id,"revision":4,"assignee":"owner"})).unwrap();
    run(json!({"action":"status","item":id,"revision":5,"status":"done","note":"Wrapped"})).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    let saved = call(&h, &bot, json!({"action":"show","item":id})).unwrap();
    assert_eq!(saved["item"]["status"], "done");
    assert_eq!(saved["item"]["assignee"], "owner");
    assert_eq!(saved["events"].as_array().unwrap().len(), 6);
    call(&h, &bot, json!({"action":"status","item":id,"revision":6,"status":"planned"})).unwrap();
    call(&h, &bot, json!({"action":"status","item":id,"revision":7,"status":"canceled","reason":"No longer needed"})).unwrap();
    assert_eq!(h.item(&id).unwrap().1, Status::Canceled);
}

#[test]
fn one_question_answer_never_authorizes_a_prompt_or_bypasses_close_guards() {
    let (_dir, h, bot, room) = setup();
    let id = "a".repeat(32);
    let p = Prompt { id:"permission", room:&room, session:&room, generation:1,
                     policy:1, arguments:"{}", expires:100 };
    h.ask(&p).unwrap();
    h.change_item(&id, 0, Status::NeedsYou, "Continue?").unwrap();
    let run = |r| call(&h, &bot, r);
    let question = run(json!({"action":"show","item":id})).unwrap()["item"]["questionId"].clone();
    let mut reply = json!({"action":"comment","item":id,"revision":1,
        "requestId":"reply","text":"Yes","questionId":question});
    run(reply.clone()).unwrap();
    run(reply.clone()).unwrap();
    assert_eq!(h.item(&id).unwrap().0, 3);
    assert_eq!(h.consume(&p, 1).unwrap_err().code, "denied");
    reply["text"] = json!("Different");
    assert_eq!(run(reply.clone()).unwrap_err().code, "operation_conflict");
    h.change_item(&id, 3, Status::NeedsYou, "Really?").unwrap();
    reply["requestId"] = json!("second");
    reply["revision"] = json!(4);
    assert_eq!(run(reply).unwrap_err().code, "item_changed");
    h.link_item(&id, Writer::Owner, &[(LinkKind::Dispatch, "private-worker")]).unwrap();
    let page = run(json!({"action":"show","item":id})).unwrap();
    assert!(!page.to_string().contains("private-worker"));
    assert_eq!(run(json!({"action":"status","item":id,"revision":5,"status":"done","note":"OK"}))
        .unwrap_err().code, "item_has_open_work");
    assert!(run(json!({"action":"status","item":id,"revision":5,"status":"done","force":true})).is_err());
}

#[test]
fn hidden_chats_are_excluded_before_counts_and_writes() {
    let (_dir, h, bot, _) = setup();
    let hidden = h.chats(&bot, Audience::Teammate("guest".into())).home(EXECUTOR).unwrap();
    h.create_room(&hidden.id, &bot).unwrap();
    h.add_item(&hidden.id, "hidden", "Private", 8).unwrap();
    let data = call(&h, &bot, json!({"action":"list","limit":1})).unwrap();
    assert_eq!(data["more"], 0);
    assert!(!data.to_string().contains("Private"));
    for request in [
        json!({"action":"show","item":"hidden"}),
        json!({"action":"comment","item":"hidden","revision":0,"text":"no"}),
        json!({"action":"reassign","item":"a".repeat(32),"revision":0,"assignee":hidden.id}),
        json!({"action":"list","actor":"guest"}),
    ] {
        assert!(call(&h, &bot, request).is_err());
    }
    assert_eq!(h.item("hidden").unwrap().0, 0);
}
