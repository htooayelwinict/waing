//! Owner routes against the local store. Orca 3036a454 bot-work-store,
//! bots-run-send-again, bots-take-over and bots-home-release.
use super::*;
use crate::{delegation::Bind, ipc, items::Assignee, turns::Card};
mod approval;

fn setup() -> (tempfile::TempDir, Host, String, String) {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":"create","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    let home = h.chats(&bot, Audience::Owner).home(EXECUTOR).unwrap().id;
    h.create_room(&home, &bot).unwrap();
    (dir, h, bot, home)
}

fn panel(h: &Host, bot: &str, request: Value) -> Result<Value> {
    let q = json!({"panel":"work","roster":h.roster_id,"bot":bot,"request":request});
    ipc::panel(h, &q, None, &ipc::telegram::State::default()).map(|v| v["data"].clone())
}

#[test]
fn list_and_forget_filter_before_paging_and_leave_other_sessions_alone() {
    let (_dir, h, bot, home) = setup();
    let side = h.chats(&bot, Audience::Owner).side(EXECUTOR, EXECUTOR, &[], false).unwrap().id;
    let other = h.chats(&bot, Audience::Teammate("alice".into())).home(EXECUTOR).unwrap().id;
    for (address, dispatch) in [(&home, "d1"), (&home, "d2"), (&side, "d3"), (&other, "d4")] {
        h.make_current(&Bind { bot:&bot, source:"chat", address, task:"internal-task",
            dispatch, host:"remote-host" }).unwrap();
    }
    let page = panel(&h, &bot, json!({"action":"list","limit":1})).unwrap();
    assert_eq!(page["more"], 2);
    assert_eq!(page["work"][0]["state"], "unknown");
    assert!(!page.to_string().contains("remote-host"));
    assert!(!page.to_string().contains("internal-task"));
    let forget = |id: &str| panel(&h, &bot, json!({"action":"forget","chatId":id}));
    assert_eq!(forget(&other).unwrap_err().code, "chat_missing");
    for key in ["source","address","workspace","callerSessionId","workerState","actor"] {
        let mut q = json!({"action":"forget","chatId":home});
        q[key] = json!("forged");
        assert_eq!(panel(&h, &bot, q).unwrap_err().code, "invalid_request");
    }
    assert_eq!(forget(&home).unwrap()["forgotten"], true);
    assert_eq!(forget(&home).unwrap()["forgotten"], false);
    assert!(h.address_work(&bot, "chat", &home).unwrap().is_empty());
    for address in [&side, &other] {
        assert!(h.live_work(&bot, "chat", address).unwrap().is_some());
    }
}

#[test]
fn send_again_spends_the_exact_card_once_even_after_reopening() {
    let (dir, h, bot, home) = setup();
    let side = h.chats(&bot, Audience::Owner).side(EXECUTOR, EXECUTOR, &[], false).unwrap().id;
    h.not_started(&home, "run-1", "saved instructions").unwrap();
    h.not_started(&home, "run-2", "already in the chat").unwrap();
    h.chats(&bot, Audience::Owner).enqueue(&home, &Card {
        id:"run-2", text:"already in the chat", sender:"owner", ..Default::default()
    }, true, false).unwrap();
    let retry = |id: &str, run: &str| json!({"action":"sendRunAgain","sessionId":id,"runId":run});
    assert_eq!(panel(&h, &bot, retry(&side, "run-1")).unwrap_err().code, "run_not_found");
    assert_eq!(panel(&h, &bot, retry(&home, "run-2")).unwrap_err().code, "run_already_sent");
    assert_eq!(panel(&h, &bot, retry(&home, "run-1")).unwrap()["sessionId"], home);
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert_eq!(panel(&h, &bot, retry(&home, "run-1")).unwrap_err().code, "run_already_sent");
    assert_eq!(h.pending(&home, &Audience::Owner).unwrap(), [(1,"saved instructions".to_owned())]);
    assert!(h.address_work(&bot, "chat", &home).unwrap().is_empty());
}

#[test]
fn report_stays_with_the_original_chat_and_personal_requests_cannot_control_workers() {
    let (_dir, h, bot, home) = setup();
    h.add_item(&home, "item", "Fix the totals", 1).unwrap();
    let job = h.delegate("item", &Audience::Owner, "/private/path", 0).unwrap();
    let inspect = json!({"action":"inspect","workId":job.id,"generation":job.generation});
    assert_eq!(panel(&h, &bot, inspect.clone()).unwrap()["state"], "unknown");
    let mut stale = inspect.clone();
    stale["generation"] = json!(job.generation + 1);
    assert_eq!(panel(&h, &bot, stale).unwrap_err().code, "work_unavailable");
    for mut q in [
        json!({"action":"chooseBase","base":"a".repeat(40)}),
        json!({"action":"steer","text":"Check the totals"}),
        json!({"action":"stop"}),
        json!({"action":"takeOver","chat":"home"}),
        json!({"action":"takeOver","chat":"new","goal":"Check the totals"}),
        json!({"action":"releaseBotHome"}),
    ] {
        q["workId"] = json!(job.id);
        q["generation"] = json!(job.generation);
        q["operationId"] = json!("1".repeat(32));
        assert_eq!(panel(&h, &bot, q).unwrap_err().code, "coding_context_required");
    }
    assert_eq!(h.chats(&bot, Audience::Owner).list(true).unwrap().len(), 1);
    assert!(h.settle(&job, true, "Verified checks").unwrap());
    let next = h.chats(&bot, Audience::Owner).side(EXECUTOR, EXECUTOR, &[], false).unwrap().id;
    h.create_room(&next, &bot).unwrap();
    h.reassign("item", &Audience::Owner, Assignee::Chat(&next)).unwrap();
    let saved = panel(&h, &bot, inspect).unwrap();
    assert_eq!(saved["state"], "settled");
    assert_eq!(saved["report"], "Verified checks");
    assert_eq!(saved["chatId"], home);
    assert!(!saved.to_string().contains("/private/path"));
}

#[test]
fn trusted_controls_match_the_grant_and_replay_the_original_operation() {
    use super::coding::*;
    use std::sync::{Mutex, atomic::AtomicBool};
    use waing_core::runtime::Tools;

    struct Driver(Mutex<Vec<String>>, [u8; 32]);
    impl Tools for Driver {
        fn workspace_identity(&self) -> std::result::Result<Option<[u8;32]>, waing_core::Error> {
            Ok(Some(self.1))
        }
        fn authorize(&self, _: &Value) -> std::result::Result<(), String> {
            Err("unavailable".into())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> waing_core::r#loop::ToolResult {
            panic!("workspace control never uses a general-purpose tool")
        }
    }
    impl Coding for Driver {
        fn approve(&self, work: &Target) -> Result<Grant> {
            assert_eq!(work.workspace, "retained");
            Ok(Grant { identity:[4;32], bases:vec!["a".repeat(40)], branch:"topic".into(),
                checks:Some("passed".into()), pull_request:Some("#42".into()) })
        }
        fn apply(&self, _: &Target, op: &str, command: Control<'_>) -> Result<Outcome> {
            self.0.lock().unwrap().push(op.into());
            match command {
                Control::ChooseBase(_) => Ok(Outcome::BaseChosen),
                Control::TakeOver { home:Some(session), .. } => Ok(Outcome::TookOver(session.into())),
                Control::TakeOver { home:None, .. } => Err(fault("admission_refused")),
                Control::Steer(_) => Ok(Outcome::Steered),
                Control::Stop => Ok(Outcome::StopRequested),
                Control::ReleaseBotHome => Ok(Outcome::Released(1)),
            }
        }
    }
    let (_dir, h, bot, home) = setup();
    h.add_item(&home, "item", "Fix totals", 1).unwrap();
    let job = h.delegate("item", &Audience::Owner, "retained", 0).unwrap();
    let allowed = Driver(Mutex::default(), [4;32]);
    let revoked = Driver(Mutex::default(), [5;32]);
    let authorized=h.coding_work(&bot,&job,&allowed).unwrap();
    assert!(h.coding_work(&bot,&job,&revoked).is_err());
    assert_eq!(authorized.request(json!({"action":"inspect"})).unwrap()["workspace"]["branch"],"topic");
    for q in [
        json!({"action":"inspect","workId":job.id}),
        json!({"action":"inspect","generation":job.generation}),
        json!({"action":"list"}),
        json!({"action":"forget","chatId":home}),
        json!({"action":"stop","approved":true,"operationId":"b".repeat(32)}),
    ] {assert!(authorized.request(q).is_err());}
    let call = |driver: &Driver, op: i32, mut request: Value| {
        request["operationId"] = json!(format!("{op:032x}"));
        h.coding_work(&bot,&job,driver)?.request(request)
    };
    let base = json!({"action":"chooseBase","base":"a".repeat(40)});
    let first = call(&allowed, 1, base.clone()).unwrap();
    assert_eq!(first["base"], "a".repeat(40));
    assert_eq!(authorized.request(json!({"action":"chooseBase","base":"a".repeat(40),
        "operationId":format!("{:032x}",1)})).unwrap(),first);
    assert_eq!(call(&allowed, 1, base.clone()).unwrap(), first);
    assert_eq!(allowed.0.lock().unwrap().len(), 1);
    assert_eq!(call(&revoked, 1, base).unwrap_err().code, "coding_context_required");
    assert_eq!(call(&allowed, 1, json!({"action":"stop"})).unwrap_err().code, "operation_conflict");
    assert_eq!(call(&allowed, 2, json!({"action":"takeOver","chat":"new"})).unwrap_err().code,
        "admission_refused");
    assert_eq!(h.chats(&bot, Audience::Owner).list(true).unwrap().len(), 1);
    assert_eq!(call(&allowed, 3, json!({"action":"takeOver","chat":"home"})).unwrap()["sessionId"], home);
    assert_eq!(call(&allowed, 4, json!({"action":"steer","text":"Check it"})).unwrap()["steered"], true);
    assert_eq!(call(&allowed, 5, json!({"action":"stop"})).unwrap()["stopRequested"], true);
    assert_eq!(call(&allowed, 6, json!({"action":"releaseBotHome"})).unwrap()["released"], 1);
    assert!(revoked.0.lock().unwrap().is_empty());
    assert!(h.settle(&job, true, "verified exit").unwrap(), "stop request is not proof of exit");
}
