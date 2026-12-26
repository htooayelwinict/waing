use crate::{Host, Result, ipc};
use serde_json::{Value,json};

fn make(h: &Host, name: &str) -> String {
    h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":format!("create-{name}"),"name":name})).unwrap()["bot"]["id"]
        .as_str().unwrap().to_owned()
}
fn call(h: &Host, bot: &str, request: Value) -> Result<Value> {
    let q = json!({"panel":"memory","roster":h.roster_id,"bot":bot,"request":request});
    ipc::panel(h,&q,None,&ipc::telegram::State::default()).map(|v| v["data"].clone())
}

#[test]
fn fact_edit_rejects_stale_revision_and_keeps_journals_separate() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = make(&h,"Atlas");
    let b = make(&h,"Iris");
    let run = |q| call(&h,&a,q).unwrap();
    for text in [" ",":","–","-"] {
        assert!(call(&h,&a,json!({"action":"edit","text":text})).is_err());
    }
    let add = json!({"action":"edit","text":"tea at noon"});
    assert_eq!(run(add.clone())["alreadyInMemory"],false);
    assert_eq!(run(add)["alreadyInMemory"],true);
    assert!(call(&h,&a,json!({"action":"edit","revision":0,"text":"stale"})).is_err());
    let edit = run(json!({"action":"edit","fact":"tea at noon","text":"coffee at noon"}));
    let journal = run(json!({"action":"history"}));
    let id = &journal["rows"][0]["id"];
    assert_eq!(journal["rows"].as_array().unwrap().len(),2);
    assert!(call(&h,&b,json!({"action":"undo","id":id})).is_err());
    assert!(call(&h,&a,json!({"action":"tidyUp.undo","rowId":id})).is_err());
    assert_eq!(run(json!({"action":"undo","id":id}))["undone"],true);
    let restored = run(json!({"action":"read"}));
    assert!(restored["revision"].as_i64() > edit["revision"].as_i64());
    assert!(restored["text"].as_str().unwrap().contains("tea at noon"));
    assert_eq!(run(json!({"action":"forget","fact":"tea at noon"}))["forgot"],true);
}

#[test]
fn settings_do_not_confer_session_or_runner_authority() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = make(&h,"Atlas");
    let run = |q| call(&h,&a,q);
    assert!(run(json!({"action":"suggest","session":"forged"})).is_err());
    assert!(run(json!({"action":"lookAround.lookNow","agent":"claude"})).is_err());
    run(json!({"action":"lookAround.set","enabled":false,"focus":"weekly","schedule":"mornings","weekdaysOnly":false})).unwrap();
    assert_eq!(run(json!({"action":"read"})).unwrap()["lookAround"]["focus"],"weekly");
    assert_eq!(run(json!({"action":"upNext.unseen"})).unwrap()["unseen"],false);
    assert!(run(json!({"action":"upNext.seen","through":999})).is_err());
}

#[test]
fn manual_memory_run_is_explicit_replayable_and_fenced_by_newer_edits() {
    use crate::memory::manual::run;
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=make(&h,"Atlas");
    let ask=|action:&str,op:&str|json!({"panel":"memory-run","roster":h.roster_id,"botId":bot,
        "action":action,"op":op.repeat(32),"revision":0});
    let look=ask("lookAround.lookNow","1");
    assert!(ipc::panel(&h,&look,None,&ipc::telegram::State::default()).is_err());
    let response=run(&h,&look,"fixture",|_|Some(json!({"suggestions":[{
        "title":"Check meeting","why":"Tomorrow","ask":"Show details"
    }]}).to_string())).unwrap();
    assert_eq!(response["count"],1);
    assert_eq!(run(&h,&look,"fixture",|_|panic!("repeated")).unwrap(),response);
    assert!(run(&h,&look,"other",|_|panic!("changed route")).is_err());
    assert_eq!(call(&h,&bot,json!({"action":"upNext.unseen"})).unwrap()["unseen"],true);
    let tidy=ask("tidyUp.now","2");
    assert!(run(&h,&tidy,"fixture",|_|{
        call(&h,&bot,json!({"action":"edit","text":"preserve me"})).unwrap();
        Some(json!({"text":"- stale"}).to_string())
    }).is_err());
    assert!(run(&h,&tidy,"fixture",|_|panic!("uncertain replay")).is_err());
    assert!(call(&h,&bot,json!({"action":"read"})).unwrap()["text"].as_str().unwrap().contains("preserve me"));
}

#[test]
fn opening_hosts_without_memory_runs_keeps_memory_schema_lazy() {
    let dir=crate::test_profile();
    for _ in 0..2 {
        let h=crate::open(dir.path()).unwrap();
        let count:i64=h.connection().unwrap().query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name IN ('look_runs','tidy_runs')",
            [],|r|r.get(0)).unwrap();
        assert_eq!(count,0);
    }
}

#[test]
fn reopening_after_interrupted_tidy_releases_only_the_hold_and_never_replays() {
    use crate::memory::manual::run;
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=make(&h,"Atlas");
    h.edit_memory(&bot,&crate::turns::Audience::Owner,0,"- two\n- one",1).unwrap();
    let first=json!({"panel":"memory-run","roster":h.roster_id,"botId":bot,
        "action":"tidyUp.now","op":"1".repeat(32),"revision":1});
    let mut next=first.clone();
    next["op"]=json!("2".repeat(32));
    let lost=std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run(&h,&first,"fixture",|_|panic!("lost after claim"))
    }));
    assert!(lost.is_err());
    let running=|host:&Host|call(host,&bot,json!({"action":"tidyUp.get"})).unwrap()["tidyUp"]["running"].clone();
    assert_eq!(running(&h),true);
    assert!(run(&h,&next,"fixture",|_|panic!("overlap")).is_err());
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    assert_eq!(running(&h),false);
    assert!(run(&h,&first,"fixture",|_|panic!("replayed interrupted call")).is_err());
    let response=run(&h,&next,"fixture",|_|Some(json!({"text":"- one\n- two"}).to_string())).unwrap();
    assert_eq!(response["revision"],2);
}

#[test]
fn revoked_tidy_setting_refuses_before_the_provider_is_created() {
    use crate::memory::manual::run;
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = make(&h, "Atlas");
    call(&h, &bot, json!({"action":"tidyUp.set","enabled":true})).unwrap();
    // The caller's prior approval cannot survive a live setting revocation.
    call(&h, &bot, json!({"action":"tidyUp.set","enabled":false})).unwrap();
    let request = json!({"panel":"memory-run","roster":h.roster_id,"botId":bot,
        "action":"tidyUp.now","op":"1".repeat(32),"revision":0,"rule":"approved"});
    assert!(run(&h, &request, "fixture", |_| panic!("revoked tidy called provider")).is_err());
}

#[test]
fn tidy_reorders_only_intact_facts_within_sections() {
    use crate::memory::manual::run;
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=make(&h,"Atlas");
    let note="# Plans\n- 2026-10-20: coffee · from: Iris\n- tea\n- tea\n~~~md\n- original\n~~~\n";
    let owner=crate::turns::Audience::Owner;
    h.edit_memory(&bot,&owner,0,note,1).unwrap();
    let tidy=|op:usize,text:String|run(&h,&json!({"panel":"memory-run","roster":h.roster_id,
        "botId":bot,"action":"tidyUp.now","op":format!("{op:032x}"),"revision":1}),
        "fixture",|_|Some(json!({"text":text}).to_string()));
    for (i,changed) in [
        note.replace("10-20","12-21"),
        note.replace("Iris","Atlas"),
        note.replace("original","edited"),
        note.replace("Plans","Other"),
        note.replacen("- tea\n","",1),
        note.replace("- tea","-  tea"),
        format!("{note}~~~\nhidden\n~~~"),
    ].into_iter().enumerate(){
        assert!(tidy(i,changed).is_err());
        assert_eq!(h.memory(&bot,&owner).unwrap(),(1,note.to_owned()));
    }
    let sorted=note.replace("- 2026-10-20: coffee · from: Iris\n- tea","- tea\n- 2026-10-20: coffee · from: Iris");
    tidy(10,sorted.clone()).unwrap();
    assert_eq!(h.memory(&bot,&owner).unwrap(),(2,sorted));
}
