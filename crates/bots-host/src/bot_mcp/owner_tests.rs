use super::*;

use serde_json::{Value,json};

#[test]
fn catalog_has_nineteen_apps_and_rejects_forged_endpoints_and_command_configs() {
    let root=crate::test_profile();
    let h=crate::open(root.path()).unwrap();
    let created=h.roster_change("local",json!({"action":"bots.create","operation_id":"make-demo",
        "target":"local","name":"Demo"})).unwrap();
    let bot=created["bot"]["id"].as_str().unwrap();
    let session=h.chats(bot,Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let call=|mut request:Value| {
        request["sessionId"]=json!(session);
        panel::handle(&h,&json!({"panel":"tools","bot":bot,"request":request})).map(|v|v["data"].clone())
    };
    let apps=call(json!({"action":"catalog"})).unwrap();
    assert_eq!(apps["apps"].as_array().unwrap().len(),19);
    assert_eq!(apps["apps"].as_array().unwrap().iter().filter(|v|v["signIn"]==false).count(),1);
    for bad in [json!({"action":"add","name":"x","command":"program"}),
        json!({"action":"add","name":"x","url":"https://example.org/mcp?key=never"}),
        json!({"action":"add","name":"x","app":"datadog","site":"example.org"}),
        json!({"action":"add","name":"x","app":"context7","url":"https://example.org/mcp"}),
        json!({"action":"add","name":"x","url":"http://example.org/mcp"})] {
        assert!(call(bad).is_err());
    }
    let item=call(json!({"action":"add","name":"docs","app":"context7"})).unwrap();
    assert_eq!(item["approved"],false);
    assert!(!item.to_string().contains("https://"));
    let approve=json!({"action":"approve","name":"docs","revision":item["revision"],
        "generation":item["generation"],"id":item["id"],"approved":true});
    call(approve.clone()).unwrap();
    assert!(call(approve).is_err());
    let list=call(json!({"action":"list"})).unwrap();
    assert_eq!(list["servers"][0]["approved"],true);

}

#[test]
fn call_needs_the_approved_entry_and_explicit_confirmation() {
    let root=crate::test_profile();
    let host=crate::open(root.path()).unwrap();
    let created=host.roster_change("local",json!({"action":"bots.create","operation_id":"setup-tools",
        "target":"local","name":"Doc"})).unwrap();
    let bot=created["bot"]["id"].as_str().unwrap();
    let session=host.chats(bot,Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let call=|mut q:Value| {
        q["sessionId"]=json!(session);
        panel::handle(&host,&json!({"bot":bot,"request":q})).map(|r|r["data"].clone())
    };
    let e=call(json!({"action":"add","app":"context7","name":"docs"})).unwrap();
    let mut q=json!({"action":"call","name":"docs","revision":e["revision"],"generation":e["generation"],
        "id":e["id"],"operationId":"c".repeat(32),"request":{"server":"docs","operation":"tools.list"}});
    assert!(call(q.clone()).is_err());
    q["approve"]=json!(true);
    assert!(call(q).is_err());
}

#[test]
fn connector_restart_withdraws_only_the_named_chat_and_hidden_chats_lose_access(){
    let root=crate::test_profile();
    let h=crate::open(root.path()).unwrap();
    let bot=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"restart-tools","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_string();
    let chats=h.chats(&bot,Audience::Owner);
    let agent=crate::session_adapter::EXECUTOR;
    let scope=Scope{bot:bot.clone(),session:chats.home(agent).unwrap().id,host:"local".into(),audience:Audience::Owner};
    let second=Scope{session:chats.side(agent,agent,&[agent],false).unwrap().id,..scope.clone()};
    let m=BotMcp::open(&h,&scope,Some(Caller::Person),false).unwrap();
    let other=BotMcp::open(&h,&second,Some(Caller::Person),false).unwrap();
    let prior=m.launch(agent).unwrap();
    let still=other.launch(agent).unwrap();
    m.restart(&prior).unwrap();
    assert!(m.stale(&prior).unwrap());
    assert!(m.restart(&prior).is_err());
    assert!(!other.stale(&still).unwrap());
    h.connection().unwrap().execute("UPDATE bot_chats SET visible=0 WHERE id=?",[&second.session]).unwrap();
    assert!(other.launch(agent).is_err());
}
