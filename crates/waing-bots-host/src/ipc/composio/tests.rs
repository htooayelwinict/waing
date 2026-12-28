use super::*;
use crate::ipc;
fn bot(h:&Host,name:&str)->String {
    h.roster_change("local",json!({"action":"bots.create","target":"local",
        "name":name,"operation_id":format!("add-{name}")})).unwrap()["bot"]["id"].as_str().unwrap().into()
}
fn call(h:&Host,b:&str,r:Value)->Result<Value>{
    ipc::panel(h,&json!({"panel":"composio","bot":b,"roster":h.roster_id,"request":r}),
        None,&ipc::telegram::State::default()).map(|v|v["data"].clone())
}

#[test]
fn connection_requires_trusted_completion_and_a_distinct_owner_opt_in() {
    let root=crate::test_profile();
    let h=crate::open(root.path()).unwrap();
    let a=bot(&h,"Atlas");
    let b=bot(&h,"Blue");
    let get=|r|call(&h,&a,r);
    assert!(get(json!({"action":"setKey","key":"forged"})).is_err());
    let project=Project::install(&h,"project-1",&["docs","task_board"]).unwrap();
    let req=get(json!({"action":"connect","app":"docs"})).unwrap();
    let attempt=req["attempt"].as_str().unwrap();
    assert!(project.connected(&b,"docs",attempt,"acct1").is_err());
    assert!(project.connected(&a,"task_board",attempt,"acct1").is_err());
    project.connected(&a,"docs",attempt,"acct1").unwrap();
    assert!(project.permit(&a,"docs","acct1").is_err());
    get(json!({"action":"add","app":"docs","accountId":"acct1"})).unwrap();
    let grant=project.permit(&a,"docs","acct1").unwrap();
    assert!(project.live(&grant));
    assert!(project.permit(&b,"docs","acct1").is_err());
    get(json!({"action":"disconnect","accountId":"acct1"})).unwrap();
    assert!(!project.live(&grant));
    assert!(project.connected(&a,"docs",attempt,"acct1").is_err());
}

#[test]
fn replacement_and_cancellation_invalidate_pending_handoffs() {
    let root=crate::test_profile();
    let h=crate::open(root.path()).unwrap();
    let a=bot(&h,"Atlas");
    let old=Project::install(&h,"project-1",&["docs"]).unwrap();
    let start=||call(&h,&a,json!({"action":"connect","app":"docs"})).unwrap()["attempt"].as_str().unwrap().to_owned();
    let first=start();
    call(&h,&a,json!({"action":"cancelConnect","app":"docs","attempt":first})).unwrap();
    assert!(old.connected(&a,"docs",&first,"acc").is_err());
    let next=start();
    Project::install(&h,"project-2",&["docs"]).unwrap();
    assert!(old.connected(&a,"docs",&next,"acc").is_err());
    assert!(call(&h,&a,json!({"action":"setUpEvents","hookId":"unknown","trigger":"DOC_CREATED","approve":true})).is_err());
}

struct Vault;
impl ipc::webhooks::OwnerVault for Vault {
    fn create(&self,_:&str,_:ipc::webhooks::Material<'_>)->Result<()>{Ok(())}
    fn read(&self,_:&str)->Result<String>{Err(denied())}
    fn authenticates(&self,_:&str,_:&str)->Result<bool>{Ok(false)}
}

const HOOK:&str="wh_7Kx2pQ9mZbV4tL1r";
const KIND:&str="DOC_CREATED";

fn route(h:&Host,bot:&str)->Project {
    h.chats(bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    let rule=ipc::panel(h,&json!({"panel":"schedules","bot":bot,"roster":h.roster_id,
        "request":{"action":"create","name":"Docs","prompt":"Review","rrule":"FREQ=DAILY"}}),
        None,&ipc::telegram::State::default()).unwrap()["data"]["automation"]["id"].as_str().unwrap().to_owned();
    let filters=json!({"where":[{"path":"body.metadata.trigger_slug","op":"=","values":[KIND]}]});
    ipc::webhooks::Webhooks::new(h,&Vault).install(bot,HOOK,&rule,&filters).unwrap();
    Project::install(h,"project-a",&["docs"]).unwrap()
}

fn connect(h:&Host,p:&Project,bot:&str,account:&str) {
    let r=call(h,bot,json!({"action":"connect","app":"docs"})).unwrap();
    p.connected(bot,"docs",r["attempt"].as_str().unwrap(),account).unwrap();
    call(h,bot,json!({"action":"add","app":"docs","accountId":account})).unwrap();
}

fn setup(h:&Host,bot:&str,account:&str)->String {
    call(h,bot,json!({"action":"setUpEvents","approve":true,"hookId":HOOK,"trigger":KIND,
        "app":"docs","accountId":account})).unwrap()["attempt"].as_str().unwrap().to_owned()
}

fn event(p:&Project,bot:&str,account:&str,id:&str)->Result<Value>{
    let payload=json!({"type":"composio.trigger.message","metadata":{"user_id":format!("orca-bot-{bot}"),
        "trigger_slug":KIND,"connected_account_id":account},"data":{"text":"New document"}});
    p.verified_event(bot,HOOK,KIND,id,&payload,crate::imports::now_ms())
}

#[test]
fn a_signed_event_is_bound_to_the_connected_account_and_its_current_approval() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let b=bot(&h,"Atlas");
    let p=route(&h,&b);
    for id in ["acct1","acct2"] {connect(&h,&p,&b,id);}
    assert!(call(&h,&b,json!({"action":"setUpEvents","hookId":HOOK,"trigger":KIND,"approve":true})).is_err());
    let first=setup(&h,&b,"acct1");
    let second=setup(&h,&b,"acct2");
    assert_eq!(setup(&h,&b,"acct1"),first);
    assert!(event(&p,&b,"acct1","one").is_err());
    p.activated(&b,HOOK,KIND,&first).unwrap();
    assert!(event(&p,&b,"acct2","one").is_err());
    let saved=event(&p,&b,"acct1","one").unwrap();
    assert_eq!(saved["state"],"delivered");
    assert_eq!(event(&p,&b,"acct1","one").unwrap(),saved);
    p.activated(&b,HOOK,KIND,&second).unwrap();
    let other=event(&p,&b,"acct2","one").unwrap();
    assert_ne!(other["callId"],saved["callId"]);
    let unsigned=waing_bots_transport::webhook::Signed{id:"fake",timestamp:"0",signature:"",body:b"{}"};
    assert!(p.receive(&b,HOOK,KIND,&unsigned,"invalid").is_err());
    assert!(event(&p,&b,"","missing_account").is_err());
    call(&h,&b,json!({"action":"disconnect","accountId":"acct1"})).unwrap();
    assert!(event(&p,&b,"acct1","two").is_err());
    assert!(event(&p,&b,"acct2","two").is_ok());
    call(&h,&b,json!({"action":"remove","app":"docs","accountId":"acct2"})).unwrap();
    call(&h,&b,json!({"action":"add","app":"docs","accountId":"acct2"})).unwrap();
    assert!(event(&p,&b,"acct2","three").is_err());
    let new=setup(&h,&b,"acct2");
    assert_ne!(new,second);
    assert!(p.activated(&b,HOOK,KIND,&second).is_err());
    p.activated(&b,HOOK,KIND,&new).unwrap();
    assert!(event(&p,&b,"acct2","three").is_ok());
}

#[test]
fn removing_a_catalog_app_key_or_project_fences_pending_and_active_triggers() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let b=bot(&h,"Atlas");
    let old=route(&h,&b);
    connect(&h,&old,&b,"acct1");
    let pending=setup(&h,&b,"acct1");
    Project::install(&h,"project-a",&[]).unwrap();
    assert!(old.activated(&b,HOOK,KIND,&pending).is_err());
    let current=Project::install(&h,"project-a",&["docs"]).unwrap();
    connect(&h,&current,&b,"acct1");
    let attempt=setup(&h,&b,"acct1");
    assert_ne!(attempt,pending);
    current.activated(&b,HOOK,KIND,&attempt).unwrap();
    let epoch=call(&h,&b,json!({"action":"status"})).unwrap()["projectEpoch"].clone();
    let removal=json!({"action":"removeKey","approve":true,"alsoEvents":false,"expectedEpoch":epoch});
    assert!(call(&h,&b,json!({"action":"removeKey","approve":true})).is_err());
    assert!(call(&h,&"0".repeat(32),removal.clone()).is_err());
    call(&h,&b,removal.clone()).unwrap();
    assert!(event(&current,&b,"acct1","old").is_err());
    let reinstalled=Project::install(&h,"project-a",&["docs"]).unwrap();
    assert!(call(&h,&b,removal).is_err());
    connect(&h,&reinstalled,&b,"acct1");
    assert!(event(&reinstalled,&b,"acct1","old").is_err());
    let pending=setup(&h,&b,"acct1");
    let replacement=Project::install(&h,"project-b",&["docs"]).unwrap();
    assert!(reinstalled.activated(&b,HOOK,KIND,&pending).is_err());
    assert!(replacement.activated(&b,HOOK,KIND,&pending).is_err());
    assert!(event(&replacement,&b,"acct1","old").is_err());
}

#[cfg(feature="connectors")]
#[test]
fn relay_rejects_lookalike_origins_and_wrong_app_tool_names() {
    assert!(relay::router("https://backend.composio.dev/tool_router/abcd_123-5/mcp"));
    for url in ["https://backend.composio.dev.example.test/tool_router/x/mcp",
        "https://backend.composio.dev/tool_router/../mcp","https://backend.composio.dev/tool_router/x/mcp?q=1"] {
        assert!(!relay::router(url));
    }
    assert!(relay::allows("task_board",&json!({"operation":"tools.call","name":"TASK_BOARD_LIST"})));
    assert!(!relay::allows("task_board",&json!({"operation":"tools.call","name":"TASK_BOARDS_LIST"})));
    assert!(!relay::allows("task_board",&json!({"operation":"tools.call","name":"COMPOSIO_MULTI_EXECUTE_TOOL"})));
}

#[test]
fn project_setup_preserves_other_apps_and_late_account_checks_lose_to_cancellation() {
    let root=crate::test_profile();
    let h=crate::open(root.path()).unwrap();
    let b=bot(&h,"Atlas");
    let app=|project:&str,slug:&str|local::add_verified(&h,&b,project,slug);
    let p=app("project-1","docs").unwrap();
    app("project-1","calendar").unwrap();
    assert!(app("project-2","other").is_err());
    let attempt=call(&h,&b,json!({"action":"connect","app":"docs"})).unwrap()["attempt"].clone();
    let check=||{
        call(&h,&b,json!({"action":"cancelConnect","app":"docs","attempt":attempt})).unwrap();
        Ok(())
    };
    assert!(local::finish(&p,&b,"docs",attempt.as_str().unwrap(),"ca_42",check).is_err());
    assert!(p.permit(&b,"docs","ca_42").is_err());
    let next=call(&h,&b,json!({"action":"connect","app":"docs"})).unwrap()["attempt"].clone();
    local::finish(&p,&b,"docs",next.as_str().unwrap(),"ca_42",||Ok(())).unwrap();
    assert!(p.permit(&b,"docs","ca_42").is_err());
    assert!(local::finish(&p,&b,"docs",next.as_str().unwrap(),"ca_42",||panic!()).is_err());
    call(&h,&b,json!({"action":"add","app":"docs","accountId":"ca_42"})).unwrap();
    assert!(p.permit(&b,"docs","ca_42").is_ok());
}

#[test]
fn private_subscription_binds_one_project_and_routes_by_signed_account(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=bot(&h,"Events");
    let p=route(&h,&bot);
    connect(&h,&p,&bot,"acct1");
    connect(&h,&p,&bot,"acct2");
    let attempt=setup(&h,&bot,"acct1");
    let reads=std::cell::Cell::new(0);
    let bind=|account:&str,attempt:&str,secret:&str|events::bind(&p,&bot,"docs",account,attempt,secret,
        ||{reads.set(reads.get()+1);Ok(())});
    let secret="whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
    assert!(bind("acct2",&attempt,secret).is_err());
    assert!(bind("acct1",&attempt,"bad").is_err());
    bind("acct1",&attempt,secret).unwrap();
    assert!(bind("acct1",&attempt,secret).is_err());
    let second=setup(&h,&bot,"acct2");
    assert!(bind("acct2",&second,"whsec_BAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=").is_err());
    assert_eq!(reads.get(),1);
    assert!(events::bind(&p,&bot,"docs","acct2",&second,secret,||{
        call(&h,&bot,json!({"action":"disconnect","accountId":"acct2"}))?;
        Ok(())
    }).is_err());
    let at=crate::imports::now_ms()+2000;
    let body=|account:&str|json!({"type":"composio.trigger.message","metadata":{
        "user_id":format!("orca-bot-{bot}"),"trigger_slug":KIND,"connected_account_id":account},
        "data":{"text":"Status"}});
    let unsigned=json!({"action":"composio","eventId":"one","timestamp":(at/1000).to_string(),
        "signature":"v1,bad","body":body("acct1").to_string()});
    assert!(ipc::webhooks::test_sender_request(&h, &unsigned).is_err());
    let dispatch=|account:&str|events::dispatch(&p,"one",&body(account),at/1000,at);
    assert!(dispatch("acct2").is_err());
    assert!(events::dispatch(&p,"old",&body("acct1"),1,at).is_err());
    let receipt=dispatch("acct1").unwrap();
    assert_eq!(receipt["calls"][0]["state"],"delivered");
    assert_eq!(dispatch("acct1").unwrap(),receipt);
    call(&h,&bot,json!({"action":"disconnect","accountId":"acct1"})).unwrap();
    assert!(dispatch("acct1").is_err());
}

#[test]
fn fanout_skips_stale_targets_and_replays_consumed_waits_without_reserving_again() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=bot(&h,"Fanout");
    let project=route(&h,&bot);
    connect(&h,&project,&bot,"acct1");
    let schedule=|request:Value| ipc::panel(&h,&json!({"panel":"schedules","bot":bot,
        "roster":h.roster_id,"request":request}),None,&ipc::telegram::State::default()).unwrap()["data"].clone();
    let bind=|hook:&str| {
        let status=call(&h,&bot,json!({"action":"setUpEvents","approve":true,"hookId":hook,
            "trigger":KIND,"app":"docs","accountId":"acct1"})).unwrap();
        events::bind(&project,&bot,"docs","acct1",status["attempt"].as_str().unwrap(),
            "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=",||Ok(())).unwrap();
    };
    bind(HOOK);
    let deadline=crate::imports::now_ms()+3_600_000;
    for (i,kind) in ["wait","disabled","deleted","expired"].into_iter().enumerate() {
        let mut request=json!({"action":"create","name":kind,"prompt":"Review"});
        if matches!(kind,"wait"|"expired") {
            request["once"]=json!({"by":if kind=="expired" {deadline} else {deadline+3_600_000}});
        } else {
            request["rrule"]=json!("FREQ=DAILY");
        }
        let rule=schedule(request)["automation"]["id"].as_str().unwrap().to_owned();
        let hook=format!("wh_{i:016}");
        let filters=json!({"where":[{"path":"body.metadata.trigger_slug","op":"=","values":[KIND]}]});
        ipc::webhooks::Webhooks::new(&h,&Vault).install(&bot,&hook,&rule,&filters).unwrap();
        bind(&hook);
        match kind {
            "disabled"=>{schedule(json!({"action":"update","id":rule,"updates":{"enabled":false}}));}
            "deleted"=>{schedule(json!({"action":"delete","id":rule}));}
            _=>{}
        }
    }
    let payload=json!({"type":"composio.trigger.message","metadata":{"user_id":format!("orca-bot-{bot}"),
        "trigger_slug":KIND,"connected_account_id":"acct1"},"data":{"text":"Status"}});
    // Older hooks whose schedules were deleted must not fill the fanout limit.
    h.lifecycle(|t|{
        for i in 4..105 {
            let hook=format!("wh_{i:016}");
            let attempt=format!("{i:032x}");
            t.execute("INSERT INTO bot_webhooks(hook,bot,rule,filters,access)
                SELECT ?,bot,?,filters,access FROM bot_webhooks WHERE hook=?",
                params![hook,format!("{i:032x}"),HOOK]).map_err(db)?;
            t.execute("INSERT INTO composio_event_grants
                SELECT bot,?,trigger_name,project,app,account,account_epoch,project_epoch,?,enabled
                FROM composio_event_grants WHERE hook=?",params![hook,attempt,HOOK]).map_err(db)?;
            t.execute("INSERT INTO composio_subscriptions
                SELECT bot,?,kind,account,epoch,?,since FROM composio_subscriptions WHERE hook=?",
                params![hook,attempt,HOOK]).map_err(db)?;
        }
        Ok(())
    }).unwrap();
    let dispatch=|id:&str|events::dispatch(&project,id,&payload,deadline/1000,deadline).unwrap();
    let first=dispatch("first");
    assert_eq!(first["calls"].as_array().unwrap().len(),2);
    assert_eq!(dispatch("first"),first);
    let second=dispatch("second");
    assert_eq!(second["calls"].as_array().unwrap().len(),1);
    assert_eq!(second["calls"][0]["state"],"delivered");
    assert_eq!(dispatch("second"),second);
    h.lifecycle(|t|{
        let n:i64=t.query_row("SELECT count(*) FROM owner_schedule_runs",[],|r|r.get(0)).map_err(db)?;
        assert_eq!(n,3);
        let n:i64=t.query_row("SELECT count(*) FROM composio_event_grants WHERE enabled",[],|r|r.get(0)).map_err(db)?;
        assert_eq!(n,2);
        Ok(())
    }).unwrap();
}
