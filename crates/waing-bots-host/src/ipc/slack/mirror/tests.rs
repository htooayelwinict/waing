use super::*;
use crate::{ingress::Ack, provider_routing::{Delivery, Message, Order, Poll, Step}, turns::Audience::Owner};
use std::cell::{Cell,RefCell};

fn panel(h:&Host,bot:&str,q:Value)->Result<Value>{
    crate::ipc::panel(h,&json!({"panel":"slack","roster":h.roster_id,"bot":bot,"request":q}),
        None,&crate::ipc::telegram::State::default()).map(|v|v["data"].clone())
}
fn setup(h:&Host)->String{
    let bot=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"mirror","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.create_room("room",&bot).unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("room",&Owner,"p",true,0).unwrap();
    for team in ["T1","T2"] {
        super::super::configure(h,&bot,&json!({"team_id":team,"app_id":"A1","bot_id":"U1"}),
            &[("U42".to_owned(),"p".to_owned())]).unwrap();
    }
    bot
}
fn receive(h:&Host,bot:&str,thread:&str,offset:i64)->String {
    let channel=thread.split(':').nth(1).unwrap();
    let id=format!("slack:T1:{channel}:123.{offset:06}");
    let e=Event{actor:waing_bots_wire::Actor{bot:bot.into(),grant_revision:1,host:"h".into(),origin:"slack".into(),
        person:"p".into(),policy_revision:1,role:"member".into(),tenant:"T1:U1".into()},
        room:"room",account:"T1:U1",installation:"A1",device:"d",thread,id:&id,body:"hello",expires:100000};
    let mut poll=Poll::take(h,&e,Order::Increasing,0,1000).unwrap();
    poll.slack_sources.insert(offset,crate::provider_host::slack_actions::Source::new(&e,"U42",&[]));
    let message=Message::Slack{muted:false,mentioned:!thread.starts_with("T1:D"),app:false,via:false,resume:false};
    let step=poll.deliver(Delivery{event:&e,current:&e,message,offset,now:1},
        ||crate::outbox::Submission::Accepted("ok".into())).unwrap();
    assert!(matches!(step,Step::Done(Ack::Received(_),_)));
    crate::session_adapter::personal_session(&e,thread,None).unwrap().as_str().into()
}
fn status(session:&str)->Value {
    json!({"teamId":"T1","action":"mirror.status","sessionId":session})
}
fn set(session:&str,on:bool)->Value {
    json!({"teamId":"T1","action":"mirror.set","sessionId":session,"on":on})
}
fn post(session:&str,operation:&str)->Value {
    json!({"teamId":"T1","action":"mirror.post","sessionId":session,"operation":operation,"itemId":"orca:msg-1"})
}

#[test]
fn only_admitted_current_sessions_have_a_switch_and_local_state_never_proves_a_post(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let dm=receive(&h,&bot,"T1:D1:D1:U1",1);
    let channel=receive(&h,&bot,"T1:C1:123.000001:U1",2);
    let state=panel(&h,&bot,json!({"teamId":"T1","action":"state"})).unwrap();
    assert_eq!(state["sessions"].as_array().unwrap().len(),2);
    assert_eq!(panel(&h,&bot,status(&dm)).unwrap()["on"],false);
    let view=panel(&h,&bot,status(&channel)).unwrap();
    assert_eq!(view["on"],true);
    assert_eq!(view["chosen"],false);
    assert_eq!(view["canPost"],false);
    assert!(view["status"].is_null());
    let mut wrong_team=set(&channel,true);
    wrong_team["teamId"]=json!("T2");
    assert!(panel(&h,&bot,wrong_team).is_err());
    assert!(panel(&h,&bot,set("home",true)).is_err());
    let mut forged=post(&channel,"retry");
    forged["text"]=json!("do not send");
    assert!(panel(&h,&bot,forged).is_err());
    assert_eq!(panel(&h,&bot,set(&channel,false)).unwrap()["ok"],true);
    assert_eq!(receive(&h,&bot,"T1:C1:123.000001:U1",3),channel);
    assert_eq!(panel(&h,&bot,status(&channel)).unwrap()["on"],false);
    assert_eq!(panel(&h,&bot,set(&dm,true)).unwrap()["ok"],true);
    assert_eq!(panel(&h,&bot,status(&dm)).unwrap()["canPost"],false);
    h.membership("room",&Owner,"p",false,h.test_room_revision("room")).unwrap();
    h.membership("room",&Owner,"p",true,h.test_room_revision("room")).unwrap();
    assert!(panel(&h,&bot,set(&dm,true)).is_err());
    assert!(panel(&h,&bot,status(&channel)).is_err());
}

#[test]
fn changing_the_slack_actor_cannot_restore_an_old_switch_or_event_ids(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let sid=receive(&h,&bot,"T1:C1:123.000001:U1",1);
    panel(&h,&bot,set(&sid,true)).unwrap();
    for actor in ["U43","U42"] {
        super::super::configure(&h,&bot,&json!({"team_id":"T1","app_id":"A1","bot_id":"U1"}),
            &[(actor.to_owned(),"p".to_owned())]).unwrap();
        assert!(panel(&h,&bot,status(&sid)).is_err());
        assert_eq!(panel(&h,&bot,json!({"action":"state","teamId":"T1"})).unwrap()["eventIds"],json!([]));
    }
    assert_eq!(receive(&h,&bot,"T1:C1:123.000001:U1",2),sid);
    assert_eq!(panel(&h,&bot,status(&sid)).unwrap()["chosen"],false);
}

#[derive(Default)]
struct Fixture {
    body:RefCell<Option<String>>,
    facts:RefCell<Option<Facts>>,
    failure:Cell<Option<&'static str>>,
    sends:Cell<u32>,
    deletes:Cell<u32>,
}
impl Adapter for Fixture {
    fn status(&self,target:&Target)->Option<Facts>{
        assert_eq!((target.team.as_str(),target.app.as_str()),("T1","A1"));
        self.facts.take()
    }
    fn owner_text(&self,_:&Target,item:&str)->Option<String>{
        assert_eq!(item,"orca:msg-1");
        self.body.borrow().clone()
    }
    fn post(&self,target:&Target,id:&str,text:&str)->Receipt {
        assert_eq!((target.thread.as_str(),id,text),("T1:C1:123.000001:U1","msg-1","owner words"));
        self.sends.set(self.sends.get()+1);
        self.failure.get().map_or(Ok(()),Err)
    }
    fn delete(&self,_:&Target,id:&str)->Receipt {
        assert_eq!(id,"msg-1");
        self.deletes.set(self.deletes.get()+1);
        self.failure.get().map_or(Ok(()),Err)
    }
}

#[test]
fn an_external_thread_needs_a_choice_and_cached_status_expires(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let sid=receive(&h,&bot,"T1:G1:123.000001:U1",1);
    let a=Fixture::default();
    let read=||control(&h,&bot,&status(&sid),Some(&a)).unwrap();
    a.facts.replace(Some(Facts{external:true,channel_name:Some("ops".into()),..Default::default()}));
    assert_eq!(read()["on"],false);
    a.facts.replace(Some(Facts{archived:true,..Default::default()}));
    panel(&h,&bot,set(&sid,true)).unwrap();
    let view=read();
    assert_eq!(view["status"]["external"],true);
    assert_eq!(view["status"]["channelName"],"ops");
    assert_eq!(view["canPost"],true);
    h.lifecycle(|t|t.execute("UPDATE slack_mirrors SET checked=0 WHERE session=?",
        [&sid]).map(|_|()).map_err(db)).unwrap();
    let view=read();
    assert_eq!(view["blocked"],"thread_unavailable");
    assert_eq!(view["canPost"],false);
    assert_eq!(panel(&h,&bot,set(&sid,true)).unwrap()["ok"],false);
}

#[test]
fn a_revoked_grant_during_journal_readback_prevents_dispatch(){
    struct Revoke<'a>(&'a Host);
    impl Adapter for Revoke<'_>{
        fn owner_text(&self,_:&Target,_:&str)->Option<String>{
            self.0.membership("room",&Owner,"p",false,self.0.test_room_revision("room")).unwrap();
            Some("owner words".into())
        }
        fn post(&self,_:&Target,_:&str,_:&str)->Receipt {panic!("revoked before dispatch")}
        fn delete(&self,_:&Target,_:&str)->Receipt {panic!("no delete")}
    }
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let sid=receive(&h,&bot,"T1:C1:123.000001:U1",1);
    panel(&h,&bot,set(&sid,true)).unwrap();
    assert!(admitted(&h,&bot,"T1",&sid,"orca:msg-1",&Revoke(&h)).is_err());
}

#[test]
fn post_requires_owner_readback_and_explicit_choice_and_keeps_one_client_message_id(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let sid=receive(&h,&bot,"T1:C1:123.000001:U1",1);
    let a=Fixture::default();
    let send=||admitted(&h,&bot,"T1",&sid,"orca:msg-1",&a).unwrap();
    assert!(!send());
    panel(&h,&bot,set(&sid,true)).unwrap();
    assert!(!send()); // No owner journal message for a connector, command or automation.
    a.body.replace(Some("owner words".into()));
    a.failure.set(Some("not_in_channel"));
    assert!(send());
    let view=panel(&h,&bot,status(&sid)).unwrap();
    assert_eq!(view["blocked"],"not_in_channel");
    assert_eq!(view["posts"][0]["state"],"failed");
    assert_eq!(panel(&h,&bot,set(&sid,true)).unwrap()["ok"],false);
    assert_eq!(receive(&h,&bot,"T1:C1:123.000001:U1",2),sid);
    assert!(panel(&h,&bot,post(&sid,"retry")).is_err());
    let perform=|op|control(&h,&bot,&post(&sid,op),Some(&a)).unwrap()["ok"].clone();
    a.body.replace(Some("substitution".into()));
    assert_eq!(perform("retry"),false);
    a.body.replace(Some("owner words".into()));
    a.failure.set(None);
    assert_eq!(perform("retry"),true);
    assert_eq!(perform("retry"),false);
    assert_eq!(perform("dismiss"),false);
    assert_eq!(a.sends.get(),2);
    a.failure.set(Some("transient"));
    assert_eq!(perform("delete"),false);
    a.failure.set(Some("deleted"));
    assert_eq!(perform("delete"),true);
    assert_eq!(perform("delete"),false);
    assert!(!send());
    assert_eq!(a.deletes.get(),2);
    assert_eq!(panel(&h,&bot,status(&sid)).unwrap()["posts"],json!([]));
}

#[test]
fn interruption_needs_an_owner_decision_and_revocation_invalidates_the_link(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let sid=receive(&h,&bot,"T1:C1:123.000001:U1",1);
    panel(&h,&bot,set(&sid,true)).unwrap();
    h.lifecycle(|t|t.execute("INSERT INTO slack_mirror_posts(session,item,digest,state,at)
        VALUES(?,'orca:msg-1',zeroblob(32),'posting',1)",[&sid]).map(|_|()).map_err(db)).unwrap();
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let view=panel(&h,&bot,status(&sid)).unwrap();
    assert_eq!(view["posts"][0]["error"],"interrupted");
    assert_eq!(panel(&h,&bot,post(&sid,"dismiss")).unwrap()["ok"],true);
    assert_eq!(panel(&h,&bot,post(&sid,"dismiss")).unwrap()["ok"],false);
    panel(&h,&bot,json!({"teamId":"T1","action":"remove","appId":"A1"})).unwrap();
    assert!(panel(&h,&bot,status(&sid)).is_err());
}

#[test]
fn event_discovery_uses_the_same_admitted_source_as_files(){
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=setup(&h);
    let ids=|team:&str|panel(&h,&bot,json!({"action":"state","teamId":team})).unwrap()["eventIds"].clone();
    assert_eq!(ids("T1"),json!([]));
    let event="slack:T1:D1:123.000001";
    let sid=receive(&h,&bot,"T1:D1:D1:U1",1);
    assert_eq!(ids("T1"),json!([event]));
    assert_eq!(ids("T2"),json!([]));
    let q=json!({"action":"files","teamId":"T1","appId":"A1","eventId":event});
    assert_eq!(panel(&h,&bot,q.clone()).unwrap()["files"],json!([]));
    h.lifecycle(|t|t.execute("UPDATE posts SET withdrawn=1 WHERE room='room'",[]).map(|_|()).map_err(db)).unwrap();
    assert_eq!(ids("T1"),json!([]));
    assert!(panel(&h,&bot,q).is_err());
    assert!(panel(&h,&bot,status(&sid)).is_err());
}
