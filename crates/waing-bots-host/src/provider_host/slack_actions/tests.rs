use super::*;
use crate::{bridge::{Agent,Ask,Binding,Bridge},turns::Audience::Owner};
use waing_bots_transport::{Inbound,PollError,Sender,Update};

struct Socket(Vec<slack::FileMetadata>,std::rc::Rc<std::cell::Cell<usize>>);
impl Provider for Socket {
    fn origin(&self)->&'static str {"slack"}
    fn account(&self)->&str {"T1:U1"}
    fn installation(&self)->&str {"A1"}
    fn poll(&mut self,_:Option<i64>,_:Duration)->std::result::Result<Vec<Update>,PollError>{
        Ok(vec![Update{id:1,message:Some(Inbound{event:"slack:T1:D1:123.000001".into(),
            thread:"T1:D1:D1:U1".into(),sender:Some(Sender{id:"U42".into(),bot:false}),
            direct:true,text:if self.0.is_empty(){"/search payroll"}else{"file"}.into(),sent_at:123})}])
    }
    fn slack_files(&self,_:i64)->&[slack::FileMetadata]{&self.0}
    fn send(&mut self,_:&str,body:&str)->Sent {if self.0.is_empty(){assert_eq!(body,SEARCH_UNAVAILABLE);}self.1.set(self.1.get()+1);Sent::NotSent}
}
struct Echo;
impl Agent for Echo {fn answer(&mut self,_:&Ask)->Option<String>{Some("ok".into())}}

#[test]
fn attachment_and_reaction_follow_admission_and_the_exact_membership() {
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"socket-files","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.create_room("room",&bot).unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("room",&Owner,"p",true,0).unwrap();
    let people=vec![("U42".to_string(),"p".to_string())];
    crate::ipc::slack::configure(&h,&bot,&json!({"team_id":"T1","app_id":"A1","bot_id":"U1"}),&people).unwrap();
    let binding=Binding{bot:bot.clone(),room:"room".into(),device:"d".into(),host:"h".into(),people};
    let mut q=json!({"teamId":"T1","appId":"A1","eventId":"slack:T1:D1:123.000001","action":"files"});
    assert!(files(&h,&bot,&q).is_err());
    let sends=std::rc::Rc::new(std::cell::Cell::new(0));
    let socket=Socket(vec![slack::FileMetadata{id:"F1".into(),name:"note.pdf".into(),
        media_type:Some("application/pdf".into()),size:Some(12)},
        slack::FileMetadata{id:"F2".into(),name:"a".repeat(300),media_type:None,size:None}],sends.clone());
    let mut bridge=Bridge::new(h.clone(),socket,binding,vec![],123000).unwrap();
    bridge.step(&mut Echo,123000,Duration::ZERO).unwrap();
    assert_eq!(files(&h,&bot,&q).unwrap()["files"][0]["id"],"F1");
    q["appId"]=json!("A2");
    assert!(files(&h,&bot,&q).is_err());
    q["appId"]=json!("A1");
    let scope=resolve(&h,&bot,&q).unwrap();
    assert_eq!(scope.files[1]["id"],"F2");
    assert!(!active_turn(&h,&scope,123001).unwrap());
    assert_eq!(sends.get(),1);
    let op="a".repeat(32);
    let mut sent=0;
    for _ in 0..2 {
        let result=reaction(&h,&scope,&op,"eyes",false,||{sent+=1;Sent::Unknown}).unwrap();
        assert_eq!(result["state"],"unknown");
    }
    assert_eq!(sent,1);
    assert!(pin(&h,&scope,&op,false,||panic!()).is_err());
    let pin_op="c".repeat(32);
    assert_eq!(pin(&h,&scope,&pin_op,false,||Sent::Accepted("ok".into())).unwrap()["state"],"accepted");
    assert_eq!(pin(&h,&scope,&pin_op,false,||panic!()).unwrap()["state"],"accepted");
    assert!(pin(&h,&scope,&pin_op,true,||panic!()).is_err());
    assert!(reaction(&h,&scope,&op,"eyes",true,||panic!()).is_err());
    let at=now()/1000+600;
    let schedule_op="d".repeat(32);
    let schedule=scheduled::Change::Post("later",at);
    let saved=scheduled::change(&h,&scope,&schedule_op,schedule,||Sent::Accepted("Q1".into())).unwrap();
    assert_eq!(saved["scheduledId"],"Q1");
    assert_eq!(scheduled::change(&h,&scope,&schedule_op,schedule,||panic!()).unwrap(),saved);
    assert!(scheduled::change(&h,&scope,&schedule_op,scheduled::Change::Post("other",at),||panic!()).is_err());
    assert_eq!(scheduled::list(&h,&scope,0).unwrap()["posts"][0]["scheduledId"],"Q1");
    assert_eq!(h.lifecycle(|t|scheduled::outstanding(t,&bot,"T1","A1")).unwrap(),1);
    assert_eq!(scheduled::list(&h,&scope,i64::MAX).unwrap()["posts"],json!([]));
    let cancel="e".repeat(32);
    assert!(scheduled::change(&h,&scope,&cancel,scheduled::Change::Cancel("Q2"),||panic!()).is_err());
    scheduled::change(&h,&scope,&cancel,scheduled::Change::Cancel("Q1"),||Sent::Accepted("Q1".into())).unwrap();
    assert_eq!(scheduled::list(&h,&scope,0).unwrap()["posts"],json!([]));
    assert_eq!(h.lifecycle(|t|scheduled::outstanding(t,&bot,"T1","A1")).unwrap(),0);
    let install=json!({"team_id":"T1","app_id":"A1","bot_id":"U1"});
    for person in ["different","p"] {
        crate::ipc::slack::configure(&h,&bot,&install,&[("U42".into(),person.into())]).unwrap();
        assert!(files(&h,&bot,&q).is_err());
        assert!(reaction(&h,&scope,&op,"eyes",false,||panic!()).is_err());
    }
    bridge.tick(&mut Echo,140000).unwrap();
    assert_eq!(sends.get(),1);
    h.membership("room",&Owner,"p",false,h.test_room_revision("room")).unwrap();
    assert!(files(&h,&bot,&q).is_err());
    assert!(reaction(&h,&scope,&"b".repeat(32),"eyes",false,||panic!()).is_err());
}


#[test]
fn search_only_accepts_the_pinned_direct_asking_user() {
    let p=json!({"search_grant":{"appId":"A1","teamId":"T1","actor":"U42","user_token":"xoxp-fixture"}});
    assert!(Search::configured(&p,"A2","T1",&["U42"]).is_err());
    assert!(Search::configured(&p,"A1","T1",&["U41"]).is_err());
    assert!(Search::configured(&p,"A1","T2",&["U42"]).is_err());
    assert!(Search::configured(&p,"A1","T1",&["U42"]).unwrap().is_some());
    assert!(Search::configured(&json!({}),"A1","T1",&["U42"]).unwrap().is_none());
}

#[test]
fn search_is_reserved_without_a_grant_and_a_new_bridge_has_no_results() {
    struct NoModel;
    impl Agent for NoModel {
        fn answer(&mut self,_:&Ask)->Option<String>{panic!("search sent to agent")}
    }
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let bot=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"search-replay","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    h.create_room("room",&bot).unwrap();
    h.sharing(&Owner,true,true).unwrap();
    h.membership("room",&Owner,"p",true,0).unwrap();
    let people=vec![("U42".to_owned(),"p".to_owned())];
    crate::ipc::slack::configure(&h,&bot,&json!({"team_id":"T1","app_id":"A1","bot_id":"U1"}),&people).unwrap();
    let binding=Binding{bot:bot.clone(),room:"room".into(),device:"d".into(),host:"h".into(),people};
    let sends=std::rc::Rc::new(std::cell::Cell::new(0));
    let socket=Socket(vec![],sends.clone());
    let mut bridge=Bridge::new(h.clone(),socket,binding,vec![],123000).unwrap();
    bridge.step(&mut NoModel,123000,Duration::ZERO).unwrap();
    assert_eq!(sends.get(),1);
    let scope=h.lifecycle(|t|lookup(t,&bot,"T1","A1","slack:T1:D1:123.000001")).unwrap();
    let new_grant=||Search::configured(&json!({"search_grant":{"appId":"A1","teamId":"T1",
        "actor":"U42","user_token":"xoxp-fixture"}}),"A1","T1",&["U42"]).unwrap().unwrap();
    let mut grant=new_grant();
    grant.pending=Some((scope,"lookup excerpt".into()));
    let seq=h.lifecycle(|t|{
        let (seq,text):(i64,String)=t.query_row("SELECT seq,text FROM bot_replies WHERE state='held'",[],
            |r|Ok((r.get(0)?,r.get(1)?))).map_err(db)?;
        assert_eq!(text,SEARCH_UNAVAILABLE);
        t.execute("UPDATE bot_replies SET state='sending',owner=?",[&h.instance]).map_err(db)?;
        Ok(seq)
    }).unwrap();
    assert_eq!(grant.excerpt(&h,"room",seq,123001),Some("lookup excerpt"));
    assert!(grant.excerpt(&h,"room",seq+1,123001).is_none());
    assert!(grant.excerpt(&h,"room",seq,i64::MAX).is_none());
    assert!(new_grant().excerpt(&h,"room",seq,123001).is_none());
    let rev:i64=h.lifecycle(|t|t.query_row("SELECT rev FROM rooms WHERE id='room'",[],|r|r.get(0)).map_err(db)).unwrap();
    h.stop("room",&Owner,rev).unwrap();
    assert!(grant.excerpt(&h,"room",seq,123001).is_none());
    assert!(h.lifecycle(|t|recent(t,&bot,"T1","A1")).unwrap().is_empty());
    let scope=&grant.pending.as_ref().unwrap().0;
    assert!(pin(&h,scope,&"f".repeat(32),false,||panic!()).is_err());
}
