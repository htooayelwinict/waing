use super::*;

fn fixture() -> (tempfile::TempDir,Host,Scope) {
    let root=crate::test_profile();
    let h=crate::open(root.path()).unwrap();
    let made=h.roster_change("local",json!({"action":"bots.create","operation_id":"test",
        "target":"local","name":"Atlas"})).unwrap();
    let bot=made["bot"]["id"].as_str().unwrap().to_owned();
    let session=h.chats(&bot,Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    (root,h,Scope{bot,session,host:"local".into(),audience:Audience::Owner})
}

fn run(h:&Host,s:&Scope,mut q:Value)->Result<Value> {
    q["sessionId"]=json!(s.session);
    handle(h,&json!({"panel":"tools","bot":s.bot,"request":q})).map(|r|r["data"].clone())
}

fn start(e:&Entry)->Value {
    json!({"action":"signIn.start","catalog":if e.catalog==Catalog::Bot {"bot"} else {"host"},
        "id":e.id,"name":e.name,"revision":e.revision,"generation":e.generation})
}

#[test]
fn owner_start_needs_a_live_provider_offer_and_cannot_authorize_its_own_callback() {
    let (_dir,h,s)=fixture();
    let m=BotMcp::open(&h,&s,Some(Caller::Person),false).unwrap();
    let agent=crate::session_adapter::EXECUTOR;
    let web=m.add(Catalog::Bot,"docs",&json!({"url":"https://example.org/private"})).unwrap();
    assert!(m.offer_sign_in(&m.launch(agent).unwrap(),&web).is_err());
    m.approve(&web,true).unwrap();
    let web=m.list(Catalog::Bot).unwrap().pop().unwrap();
    let call=|q|run(&h,&s,q);
    assert_eq!(call(start(&web)).unwrap_err().code,"connector_unavailable");
    let launch=m.launch(agent).unwrap();
    let offer=m.offer_sign_in(&launch,&web).unwrap();
    assert!(offer.claim().unwrap().is_none());
    let mut forged=start(&web);
    forged["callback"]=json!("not accepted");
    assert!(call(forged).is_err());
    let other=Scope{session:h.chats(&s.bot,Audience::Owner).side(agent,agent,&[agent],false).unwrap().id,..s.clone()};
    assert!(run(&h,&other,start(&web)).is_err());
    let started=call(start(&web)).unwrap();
    assert_eq!(started["state"],"starting");
    assert_eq!(started.as_object().unwrap().len(),2);
    let token=&started["attempt"];
    assert!(call(start(&web)).is_err());
    let attempt=offer.claim().unwrap().unwrap();
    assert!(offer.claim().is_err());
    assert!(call(json!({"action":"signIn.finish","attempt":token})).is_err());
    assert!(run(&h,&other,json!({"action":"signIn.wait","attempt":token})).is_err());
    call(json!({"action":"signIn.cancel","attempt":token})).unwrap();
    assert!(m.ready(&attempt).is_err());
    let abandoned=m.offer_sign_in(&launch,&web).unwrap();
    let second=call(start(&web)).unwrap();
    drop(abandoned);
    assert_eq!(call(json!({"action":"signIn.wait","attempt":second["attempt"]})).unwrap()["state"],"failed");
    let pending=m.offer_sign_in(&launch,&web).unwrap();
    let cancelled=call(start(&web)).unwrap();
    call(json!({"action":"signIn.cancel","attempt":cancelled["attempt"]})).unwrap();
    let replacement=m.offer_sign_in(&launch,&web).unwrap();
    assert!(pending.claim().is_err());
    assert!(replacement.claim().unwrap().is_none());
}

#[test]
fn only_the_opted_bot_may_start_a_host_sign_in_and_regrant_does_not_revive_it() {
    let (_dir,h,s)=fixture();
    let m=BotMcp::open(&h,&s,Some(Caller::Person),false).unwrap();
    let e=m.add(Catalog::Host,"docs",&json!({"url":"https://example.org/mcp"})).unwrap();
    m.approve(&e,true).unwrap();
    let e=m.list(Catalog::Host).unwrap().pop().unwrap();
    let call=|q|run(&h,&s,q);
    let listed=call(json!({"action":"list"})).unwrap();
    assert_eq!(listed["hostMcpServers"],false);
    assert!(call(start(&e)).is_err());
    assert!(m.sign_in(&e).is_err());
    let enable=json!({"action":"setHostMcpServers","enabled":true,"expectedEpoch":listed["epoch"]});
    let yes=call(enable.clone()).unwrap();
    assert_eq!(yes["hostMcpServers"],true);
    assert_eq!(call(json!({"action":"context"})).unwrap()["hostMcpServers"],true);
    let launch=m.launch(crate::session_adapter::EXECUTOR).unwrap();
    let offer=m.offer_sign_in(&launch,&e).unwrap();
    let mut wrong=start(&e);
    wrong["catalog"]=json!("bot");
    assert!(call(wrong).is_err());
    let key=call(start(&e)).unwrap()["attempt"].clone();
    let a=offer.claim().unwrap().unwrap();
    m.ready(&a).unwrap();
    assert!(call(json!({"action":"signIn.cancel","catalog":"bot","attempt":key})).is_err());
    assert_eq!(call(json!({"action":"signIn.wait","attempt":key})).unwrap()["state"],"waiting");
    let other=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"second","name":"Blue"})).unwrap();
    let bot=other["bot"]["id"].as_str().unwrap().to_owned();
    let session=h.chats(&bot,Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let scope=Scope{bot,session,..s.clone()};
    let other=BotMcp::open(&h,&scope,Some(Caller::Person),false).unwrap();
    assert!(other.sign_in(&e).is_err());
    assert_eq!(m.status(&a).unwrap(),SignIn::Waiting);
    let off=call(json!({"action":"setHostMcpServers","enabled":false,"expectedEpoch":yes["epoch"]})).unwrap();
    assert_eq!(off["hostMcpServers"],false);
    assert_eq!(call(enable).unwrap_err().code,"stale_revision");
    assert!(m.launch(crate::session_adapter::EXECUTOR).unwrap().servers().is_empty());
    m.set_host_servers(true).unwrap();
    assert!(call(json!({"action":"signIn.wait","attempt":key})).is_err());
    assert_eq!(m.status(&a).unwrap(),SignIn::Failed);
    assert!(m.finish(&a).is_err());
    h.set_team_blocked(true).unwrap();
    assert!(m.set_host_servers(false).is_ok());
    assert!(m.set_host_servers(true).is_err());
}

#[test]
fn restarted_or_hidden_sessions_cannot_accept_an_old_offer_or_complete_an_old_sign_in(){
    let (_dir,h,s)=fixture();
    let m=BotMcp::open(&h,&s,Some(Caller::Person),false).unwrap();
    let e=m.add(Catalog::Bot,"docs",&json!({"url":"https://example.org/mcp"})).unwrap();
    m.approve(&e,true).unwrap();
    let e=m.list(Catalog::Bot).unwrap().pop().unwrap();
    let before=m.launch(crate::session_adapter::EXECUTOR).unwrap();
    let offer=m.offer_sign_in(&before,&e).unwrap();
    let a=m.sign_in(&e).unwrap();
    m.ready(&a).unwrap();
    m.restart(&before).unwrap();
    assert!(run(&h,&s,start(&e)).is_err());
    assert!(offer.claim().is_err());
    assert!(m.finish(&a).is_err());
    let b=m.sign_in(&e).unwrap();
    m.ready(&b).unwrap();
    h.connection().unwrap().execute("UPDATE bot_chats SET visible=0 WHERE id=?",[&s.session]).unwrap();
    assert!(m.finish(&b).is_err());
    assert!(m.sign_in(&e).is_err());
}

#[test]
fn paste_is_a_remote_only_preview_with_no_write_or_launch() {
    let (_dir,h,s)=fixture();
    let preview=|source:Value|run(&h,&s,json!({"action":"previewPaste","source":source.to_string()}));
    let rows=preview(json!({"mcpServers":{"docs":{"url":"https://example.org/private"}}})).unwrap();
    assert_eq!(rows,json!({"servers":[{"name":"docs","remote":true}]}));
    assert_eq!(run(&h,&s,json!({"action":"list"})).unwrap()["servers"],json!([]));
    for bad in [
        json!({"command":"runner"}),json!({"url":"https://example.org/mcp?token=hidden"}),
        json!({"url":"https://docs.LOCALHOST/mcp"}),json!({"url":"https://docs.Local/mcp"}),
        json!({"url":"https://example.org/mcp","headers":{"Authorization":"fixture"}}),
        json!({"servers":{"ok":{"url":"https://example.org"},"bad":{"command":"runner"}}}),
    ] {assert!(preview(bad).is_err());}
    for action in ["signIn.start","agentFiles.allow"] {
        assert_eq!(run(&h,&s,json!({"action":action})).unwrap_err().code,"connector_unavailable");
    }
}

#[test]
fn stale_and_restart_use_an_observed_session_snapshot() {
    let (_dir,h,s)=fixture();
    let call=|q|run(&h,&s,q);
    let initial=call(json!({"action":"discover"})).unwrap()["launchId"].clone();
    let stale=json!({"action":"sessions.stale","launchId":initial});
    let restart=json!({"action":"sessions.restart","launchId":initial});
    assert_eq!(call(stale.clone()).unwrap()["stale"],false);
    let next=call(restart.clone()).unwrap()["launchId"].clone();
    assert_ne!(next,initial);
    assert_eq!(call(stale).unwrap()["stale"],true);
    assert!(call(restart).is_err());
    assert_eq!(call(json!({"action":"context"})).unwrap()["launchId"],next);
    let entry=call(json!({"action":"add","name":"docs","app":"context7"})).unwrap();
    let report=call(json!({"action":"problems"})).unwrap();
    assert_eq!(report["source"],"configuration");
    assert_eq!(report["problems"][0]["name"],entry["name"]);
}

#[test]
fn only_a_registered_provider_attempt_or_check_can_be_observed_or_cancelled() {
    let (_dir,h,s)=fixture();
    let m=BotMcp::open(&h,&s,Some(Caller::Person),false).unwrap();
    let e=m.add(Catalog::Bot,"docs",&json!({"url":"https://example.org/mcp"})).unwrap();
    m.approve(&e,true).unwrap();
    let e=m.list(Catalog::Bot).unwrap().pop().unwrap();
    let call=|q|run(&h,&s,q);
    let a=m.sign_in(&e).unwrap();
    let key=m.owner_sign_in_handle(&a).unwrap();
    let other=h.roster_change("local",json!({"action":"bots.create","operation_id":"other",
        "target":"local","name":"Blue"})).unwrap();
    let bot=other["bot"]["id"].as_str().unwrap().to_owned();
    let session=h.chats(&bot,Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let other=Scope{bot,session,..s.clone()};
    assert!(run(&h,&other,json!({"action":"signIn.cancel","attempt":key})).is_err());
    assert_eq!(call(json!({"action":"signInStatus","attempt":key})).unwrap()["state"],"starting");
    assert!(call(json!({"action":"signIn.finish","attempt":key})).is_err());
    assert_eq!(m.status(&a).unwrap(),SignIn::Starting);
    assert!(call(json!({"action":"signIn.wait","attempt":"0".repeat(32)})).is_err());
    assert!(call(json!({"action":"signIn.cancel","attempt":key,"code":"fixture"})).is_err());
    call(json!({"action":"signIn.cancel","attempt":key})).unwrap();
    assert_eq!(m.status(&a).unwrap(),SignIn::Failed);
    let check=m.problems(crate::session_adapter::EXECUTOR,true).unwrap();
    let id=m.owner_problem_handle(&check).unwrap();
    assert_eq!(call(json!({"action":"problems","checkId":id})).unwrap()["pending"],true);
    assert!(run(&h,&other,json!({"action":"cancelProblems","checkId":id})).is_err());
    let waiter=m.problems(crate::session_adapter::EXECUTOR,true).unwrap();
    assert!(!waiter.leader());
    let waiter_id=m.owner_problem_handle(&waiter).unwrap();
    assert_eq!(call(json!({"action":"cancelProblems","checkId":waiter_id})).unwrap()["stopRequested"],false);
    assert!(call(json!({"action":"cancelProblems","checkId":key})).is_err());
    assert_eq!(call(json!({"action":"cancelProblems","checkId":id})).unwrap()["stopRequested"],true);
    assert!(m.result(&check).is_err());
    let next=m.problems(crate::session_adapter::EXECUTOR,true).unwrap();
    let token=m.owner_problem_handle(&next).unwrap();
    let current=call(json!({"action":"context"})).unwrap();
    call(json!({"action":"sessions.restart","launchId":current["launchId"]})).unwrap();
    assert!(call(json!({"action":"problems","checkId":token})).is_err());
    let fresh=m.problems(crate::session_adapter::EXECUTOR,true).unwrap();
    assert!(fresh.leader(),"a restart must not join an obsolete leader");
    assert!(m.complete(&next,&["docs"]).is_err());
    let fresh_id=m.owner_problem_handle(&fresh).unwrap();
    m.complete(&fresh,&["docs"]).unwrap();
    assert_eq!(call(json!({"action":"problems","checkId":fresh_id})).unwrap(),
        json!({"pending":false,"source":"remote","problems":["docs"]}));
}

#[test]
fn receipt_survives_reopen_without_enabling_connectors_or_retrying_an_effect() {
    let (root,h,s)=fixture();
    let op="b".repeat(32);
    let q=json!({"action":"receipt","operationId":op});
    let read=|h:&Host|run(h,&s,q.clone());
    assert_eq!(read(&h).unwrap(),json!({"operationId":op,"state":"unrecorded"}));
    h.lifecycle(|t|{
        t.execute_batch("CREATE TABLE IF NOT EXISTS bot_connector_receipts(
            bot TEXT,session TEXT,op TEXT,digest TEXT NOT NULL,state TEXT NOT NULL,
            PRIMARY KEY(bot,session,op))").map_err(db)?;
        for (bot,session,state) in [("other",s.session.as_str(),"settled"),
            (s.bot.as_str(),"other","settled"),(s.bot.as_str(),s.session.as_str(),"pending")]{
            t.execute("INSERT INTO bot_connector_receipts VALUES(?,?,?,'hidden',?)",
                [bot,session,op.as_str(),state]).map_err(db)?;
        }
        Ok(())
    }).unwrap();
    drop(h);
    let h=crate::open(root.path()).unwrap();
    assert_eq!(read(&h).unwrap(),json!({"operationId":op,"state":"unknown"}));
    assert!(run(&h,&s,json!({"action":"receipt","operationId":op,"approve":true})).is_err());
    for state in ["settled","withdrawn","error","unexpected"]{
        h.lifecycle(|t|{
            t.execute("UPDATE bot_connector_receipts SET state=? WHERE bot=? AND session=? AND op=?",
                params![state,s.bot,s.session,op]).map_err(db)?;
            Ok(())
        }).unwrap();
        if state=="unexpected" {assert!(read(&h).is_err());}
        else{assert_eq!(read(&h).unwrap(),json!({"operationId":op,"state":state}));}
    }
}

#[cfg(feature="connectors")]
#[test]
fn owner_grant_covers_one_explicit_request_on_one_server() {
    for request in [
        json!({"operation":"tools.list"}),
        json!({"operation":"tools.search","query":"echo"}),
        json!({"operation":"tools.describe","name":"echo"}),
        json!({"operation":"tools.call","name":"echo","arguments":{"n":1}}),
        json!({"operation":"prompts.list","query":"review"}),
        json!({"operation":"prompts.get","prompt":"review","arguments":{"subject":"one"}}),
    ] {
        let mut q=request;
        q["server"]=json!("docs");
        let granted=owner_request("docs",&q).unwrap();
        assert_eq!(granted["operation"],q["operation"]);
        assert!(owner_request("other",&q).is_err());
        q["tool"]=json!("alias");
        assert!(owner_request("docs",&q).is_err());
    }
    for mut q in [
        json!({"operation":"tools.call","name":"echo"}),
        json!({"operation":"tools.describe","name":" echo"}),
        json!({"operation":"prompts.get","prompt":"review","arguments":{"subject":3}}),
        json!({"operation":"resources.read","resource":"file:///private"}),
        json!({"operation":"reconnect"}),
        json!({"tool":"echo"}),
    ] {
        q["server"]=json!("docs");
        assert!(owner_request("docs",&q).is_err());
    }
}

#[cfg(feature="connectors")]
#[test]
fn owner_connect_advertises_only_explicit_single_session_requests() {
    let schema=owner_schema("docs");
    let rows=schema["oneOf"].as_array().unwrap();
    assert_eq!(rows.len(),6);
    for operation in ["tools.list","tools.search","tools.describe","tools.call","prompts.list","prompts.get"] {
        let row=rows.iter().find(|r|r["properties"]["operation"]["const"]==operation).unwrap();
        assert_eq!(row["properties"]["server"]["const"],"docs");
        assert_eq!(row["additionalProperties"],false);
        let needed=row["required"].as_array().unwrap();
        for key in ["server","operation"] {assert!(needed.contains(&json!(key)));}
        assert_eq!(needed.contains(&json!("arguments")),operation=="tools.call");
        assert!(row["properties"].get("tool").is_none());
    }
}
