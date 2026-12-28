use super::slack::*;
use crate::{Host,Result,ipc};
use serde_json::{Value,json};

fn create(h:&Host,name:&str)->String {
    h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":format!("create-{name}"),"name":name})).unwrap()["bot"]["id"].as_str().unwrap().into()
}
fn call(h:&Host,bot:&str,r:Value)->Result<Value>{
    ipc::panel(h,&json!({"bot":bot,"roster":h.roster_id,"panel":"slack","request":r}),
        None,&ipc::telegram::State::default()).map(|v|v["data"].clone())
}

#[test]
fn slack_scopes_actor_and_mute_to_one_installation_and_denies_removed_grants() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let a=create(&h,"Atlas");
    let b=create(&h,"Iris");
    let people=vec![("U42".to_string(),"p".to_string())];
    let config=json!({"team_id":"T1","app_id":"A1","bot_id":"U1","token":"test-only-never-store"});
    configure(&h,&a,&config,&people).unwrap();
    assert!(configure(&h,&b,&config,&people).is_err());
    assert!(require(&h,&b,"A1","T1:U1").is_err());
    assert_eq!(call(&h,&a,json!({"action":"summary"})).unwrap(),json!({"installations":1}));
    assert_eq!(call(&h,&b,json!({"action":"summary"})).unwrap(),json!({"installations":0}));
    assert!(call(&h,&a,json!({"action":"summary","teamId":"T1"})).is_err());
    let state=call(&h,&a,json!({"action":"state","teamId":"T1"})).unwrap();
    assert!(!state.to_string().contains("test-only"));
    assert!(call(&h,&a,json!({"action":"saveGrant","teamId":"T1","refreshToken":"untrusted"})).is_err());
    let mut q=json!({"action":"mute","teamId":"T1","thread":"T2:D1:D1:U1","muted":true});
    assert!(call(&h,&a,q.clone()).is_err());
    q["thread"]=json!("T1:D1:D1:U1");
    call(&h,&a,q).unwrap();
    assert!(muted(&h,&a,"A1","T1:D1:D1:U1").unwrap());
    assert!(!muted(&h,&a,"A1","T1:D2:D2:U1").unwrap());
    call(&h,&a,json!({"action":"remove","teamId":"T1","appId":"A1"})).unwrap();
    assert!(require(&h,&a,"A1","T1:U1").is_err());
    assert!(configure(&h,&a,&config,&people).is_err());
}

#[test]
fn explicit_provider_routes_do_not_inherit_telegram_policy() {
    use crate::{bridge::{Agent,Ask,Binding,Bridge}, turns::Audience::Owner};
    use waing_bots_transport::{Provider,Update,Inbound,Sender,Sent,PollError};
    use std::time::Duration;
    struct Socket;
    impl Provider for Socket {
        fn origin(&self)->&'static str {"slack"}
        fn account(&self)->&str {"T1:U1"}
        fn installation(&self)->&str {"A1"}
        fn poll(&mut self,_:Option<i64>,_:Duration)->std::result::Result<Vec<Update>,PollError>{
            Ok(vec![Update{id:1,message:Some(Inbound{event:"slack:T1:D1:123.000001".into(),
                thread:"T1:D1:D1:U1".into(),sender:Some(Sender{id:"U42".into(),bot:false}),
                direct:true,text:"hello".into(),sent_at:123})}])
        }
        fn send(&mut self,thread:&str,text:&str)->Sent {
            assert_eq!((thread,text),("T1:D1:D1:U1","answer"));
            Sent::Accepted("received".into())
        }
    }
    struct Echo;
    impl Agent for Echo { fn answer(&mut self,q:&Ask)->Option<String>{
        assert_eq!(q.text,"hello"); Some("answer".into())
    }}
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let a=create(&h,"Atlas");
    h.create_room("room",&a).unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("room",&Owner,"p",true,0).unwrap();
    let people=vec![("U42".to_string(),"p".to_string())];
    configure(&h,&a,&json!({"team_id":"T1","app_id":"A1","bot_id":"U1"}),&people).unwrap();
    let binding=Binding{bot:a,room:"room".into(),device:"d".into(),host:"h".into(),people};
    let mut b=Bridge::new(h,Socket,binding,vec![],123000).unwrap();
    let report=b.step(&mut Echo,123000,Duration::ZERO).unwrap();
    assert_eq!((report.turns,report.replies),(1,1));
}

#[test]
fn mute_after_poll_wins_at_admission_and_mentions_unmute_atomically(){
    use crate::{ingress::{Ack,Event},provider_routing::{Poll,Delivery,Message,Step,Order},turns::Audience::Owner};
    use waing_bots_wire::Actor;
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=create(&h,"Atlas");
    h.create_room("room",&bot).unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("room",&Owner,"p",true,0).unwrap();
    configure(&h,&bot,&json!({"team_id":"T1","app_id":"A1","bot_id":"U1"}),
        &[("U42".to_string(),"p".to_string())]).unwrap();
    let e=Event{actor:Actor{bot:bot.clone(),grant_revision:1,host:"h".into(),origin:"slack".into(),
        person:"p".into(),policy_revision:1,role:"member".into(),tenant:"T1:U1".into()},
        room:"room",account:"T1:U1",installation:"A1",device:"d",thread:"T1:C1:123.000001:U1",
        id:"m1",body:"hello",expires:100000};
    let mut poll=Poll::take(&h,&e,Order::Increasing,0,1000).unwrap();
    let prior=muted(&h,&bot,"A1",e.thread).unwrap();
    call(&h,&bot,json!({"action":"mute","teamId":"T1","thread":e.thread,"muted":true})).unwrap();
    let msg=|mentioned|Message::Slack{muted:prior,mentioned,app:false,via:false,resume:false};
    let step=poll.deliver(Delivery{event:&e,current:&e,message:msg(false),offset:1,now:1},||panic!("muted")).unwrap();
    assert_eq!(step,Step::Done(Ack::Denied,None));
    let next=Event{id:"m2",..e};
    poll.deliver(Delivery{event:&next,current:&next,message:msg(true),offset:2,now:2},
        ||crate::outbox::Submission::Accepted("ok".into())).unwrap();
    assert!(!muted(&h,&bot,"A1",next.thread).unwrap());
}
