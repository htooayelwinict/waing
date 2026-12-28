use super::trackers::*;
use crate::{ipc,Host,Result};
use serde_json::{Value,json};
fn call(h:&Host,bot:&str,kind:&str,request:Value)->Result<Value> {
    ipc::panel(h,&json!({"panel":kind,"roster":h.roster_id,"bot":bot,"request":request}),
        None,&ipc::telegram::State::default()).map(|v|v["data"].clone())
}

#[test]
fn legacy_repo_unlink_does_not_revoke_a_user_or_another_repository() {
    let d=crate::test_profile();
    let h=crate::open(d.path()).unwrap();
    let v=h.roster_change("local",json!({"action":"bots.create","name":"Atlas",
        "target":"local","operation_id":"create-atlas"})).unwrap();
    let bot=v["bot"]["id"].as_str().unwrap();
    let legacy=json!({"kind":"github","repo":"acme/web","repo_id":42});
    let provider=waing_bots_transport::github::GitHub::new("fixture",waing_bots_transport::Origin::Loopback(1),
        "acme/web",42,&[200]).unwrap();
    let active=send_guard(&h,bot,&provider);
    assert!(!active());
    configure(&h,bot,&legacy,&[("200".into(),"person".into())]).unwrap();
    assert!(active());
    configure(&h,bot,&json!({"kind":"github","repo":"acme/ui","repo_id":43}),
        &[("201".into(),"person".into())]).unwrap();
    configure(&h,bot,&json!({"kind":"github","repo":"acme/api","repo_id":44,"user_id":42}),
        &[("202".into(),"person".into())]).unwrap();
    for bad in [json!({"action":"unlink","repoId":44}),
        json!({"action":"unlink","repoId":42,"userId":42}),
        json!({"action":"unlink","repoId":"042"})] {
        assert!(call(&h,bot,"github",bad).is_err());
    }
    call(&h,bot,"github",json!({"action":"unlink","repoId":"42"})).unwrap();
    assert!(!active());
    assert!(require(&h,bot,"github","long-poll","42").is_err());
    assert!(configure(&h,bot,&legacy,&[]).is_err());
    for id in ["43","44"] {require(&h,bot,"github","long-poll",id).unwrap();}
    assert_eq!(call(&h,bot,"github",json!({"action":"users"})).unwrap()["actors"],json!(["201","202"]));
}

#[test]
fn defaults_clear_without_unlinking_or_accepting_ambiguous_intent() {
    let d=crate::test_profile();
    let h=crate::open(d.path()).unwrap();
    let v=h.roster_change("local",json!({"action":"bots.create","name":"Atlas",
        "target":"local","operation_id":"create-atlas"})).unwrap();
    let bot=v["bot"]["id"].as_str().unwrap();
    for (p,mut request) in [
        (json!({"kind":"github","repo":"acme/web","repo_id":42,"user_id":100}),
            json!({"action":"setDefaultBot","userId":100})),
        (json!({"kind":"linear","workspace":"w1","issue":"i1","author":"u1"}),
            json!({"action":"setDefaultBot","workspaceId":"w1"})),
    ] {
        let kind=p["kind"].as_str().unwrap();
        configure(&h,bot,&p,&[]).unwrap();
        call(&h,bot,kind,request.clone()).unwrap();
        request["clear"]=json!("yes");
        assert!(call(&h,bot,kind,request.clone()).is_err());
        request["clear"]=json!(true);
        let mut mixed=request.clone();
        mixed["defaultBotId"]=json!(bot);
        assert!(call(&h,bot,kind,mixed).is_err());
        let state=||call(&h,bot,kind,json!({"action":"state"})).unwrap();
        assert_eq!(state()["watches"][0]["default"],true);
        call(&h,bot,kind,request).unwrap();
        assert_eq!(state()["watches"][0]["default"],false);
    }
}
#[test]
fn unlink_all_watches_for_the_selected_account_only() {
    let d=crate::test_profile();
    let h=crate::open(d.path()).unwrap();
    let v=h.roster_change("local",json!({"action":"bots.create","name":"Atlas",
        "target":"local","operation_id":"create-atlas"})).unwrap();
    let bot=v["bot"]["id"].as_str().unwrap();
    for issue in ["i1","i2"] {
        let p=json!({"kind":"linear","workspace":"w1","issue":issue,"author":"u1","token":"do-not-copy"});
        configure(&h,bot,&p,&[("u1".into(),"person".into())]).unwrap();
    }
    let g=json!({"kind":"github","repo":"acme/web","repo_id":42,"user_id":100});
    configure(&h,bot,&g,&[("200".into(),"person".into())]).unwrap();
    let state=call(&h,bot,"linear",json!({"action":"state"})).unwrap();
    assert_eq!(state["watches"].as_array().unwrap().len(),2);
    assert!(!state.to_string().contains("do-not-copy"));
    call(&h,bot,"linear",json!({"action":"setDefaultBot","workspaceId":"w1"})).unwrap();
    call(&h,bot,"linear",json!({"action":"unlink","workspaceId":"w1"})).unwrap();
    for issue in ["i1","i2"] { assert!(require(&h,bot,"linear",issue,"w1").is_err()); }
    assert!(require(&h,bot,"github","long-poll","42").is_ok());
    assert!(call(&h,bot,"github",json!({"action":"unlink","userId":"200"})).is_err());
    call(&h,bot,"github",json!({"action":"unlink","userId":"100"})).unwrap();
    assert!(require(&h,bot,"github","long-poll","42").is_err());
    assert!(configure(&h,bot,&g,&[("200".into(),"person".into())]).is_err());
}
