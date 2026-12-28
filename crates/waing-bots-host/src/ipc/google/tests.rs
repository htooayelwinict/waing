use super::*;
use crate::ipc;

fn setup() -> (tempfile::TempDir, Host, String) {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let bot = host.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"create","name":"Atlas"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    (dir,host,bot)
}

fn panel(host: &Host, bot: &str, request: Value) -> Result<Value> {
    let q = json!({"panel":"google","bot":bot,"roster":host.roster_id,"request":request});
    ipc::panel(host,&q,None,&ipc::telegram::State::default()).map(|v| v["data"].clone())
}

fn grant(h: &Host, email: &str, choices: &[&str]) {
    let scopes = services::requested_scopes(&[],choices).unwrap();
    h.record_google_grant(email, &scopes).unwrap();
}

#[test]
fn opt_in_and_account_binding_survive_restart_without_moving_an_existing_operation() {
    let (dir,h,bot) = setup();
    let one = "one@example.org";
    let two = "two@example.org";
    grant(&h,one,&["gmail"]);
    grant(&h,two,&["files"]);
    let status = json!({"action":"google.status"});
    let search = json!({"action":"google.gmail.search","operationId":"1".repeat(32),
        "params":{"query":"is:unread"}});
    assert_eq!(panel(&h,&bot,status.clone()).unwrap()["visible"], json!([]));
    assert_eq!(panel(&h,&bot,search.clone()).unwrap_err().code, "google_off");
    let on = json!({"action":"google.bot.set","on":true,"accounts":[one,two],"basedOn":{"on":false}});
    panel(&h,&bot,on.clone()).unwrap();
    assert_eq!(panel(&h,&bot,on).unwrap_err().code,"stale_revision");
    let receipt = panel(&h,&bot,search.clone()).unwrap();
    assert_eq!(receipt["state"],"transport_held");
    assert_eq!(receipt["account"],one);
    panel(&h,&bot,json!({"action":"google.default.set","account":two})).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert_eq!(panel(&h,&bot,search.clone()).unwrap(),receipt);
    let mut next = search.clone();
    next["params"]["query"] = json!("changed");
    assert_eq!(panel(&h,&bot,next.clone()).unwrap_err().code,"operation_conflict");
    next["operationId"] = json!("2".repeat(32));
    assert_eq!(panel(&h,&bot,next).unwrap_err().code,"google_permission_required");
    panel(&h,&bot,json!({"action":"google.bot.set","on":true,"accounts":[two]})).unwrap();
    panel(&h,&bot,json!({"action":"google.bot.set","on":true})).unwrap();
    assert_eq!(panel(&h,&bot,status).unwrap()["accounts"],json!([two]));
    assert_eq!(panel(&h,&bot,search.clone()).unwrap_err().code,"google_account_denied");
    panel(&h,&bot,json!({"action":"google.bot.set","on":true,"allAccounts":true})).unwrap();
    assert_eq!(panel(&h,&bot,search.clone()).unwrap_err().code,"stale_revision");
    let draft = json!({"action":"google.gmail.draft","operationId":"3".repeat(32),
        "account":one,"params":{"body":"hello"}});
    assert_eq!(panel(&h,&bot,draft).unwrap()["state"],"transport_held");
    let mut send = json!({"action":"google.gmail.send","operationId":"4".repeat(32),
        "account":one,"params":{"ref":"draft-1"}});
    assert_eq!(panel(&h,&bot,send.clone()).unwrap_err().code,"google_approval_required");
    send["approve"] = json!(true);
    assert_eq!(panel(&h,&bot,send.clone()).unwrap()["state"],"transport_held");
    panel(&h,&bot,json!({"action":"google.disconnect","account":one})).unwrap();
    grant(&h,one,&["gmail"]);
    assert_eq!(panel(&h,&bot,send).unwrap_err().code,"stale_revision");
}

#[test]
fn owner_setup_is_local_and_credential_actions_are_held() {
    let (_dir,h,bot) = setup();
    let ask = |r| panel(&h,&bot,r);
    for action in ["google.client.import","google.client.export","google.signIn.wait",
        "google.signIn.cancel","google.finishSignIn","bots.googleSetup.importHostKey","google.bot.connected"] {
        assert_eq!(ask(json!({"action":action})).unwrap_err().code,"google_transport_held", "{action}");
    }
    let plan = ask(json!({"action":"google.signIn.start","services":["files"]})).unwrap();
    assert_eq!(plan["state"],"transport_held");
    assert!(plan["scopes"].as_array().unwrap().iter().any(|s| s=="https://www.googleapis.com/auth/documents"));
    for key in ["token","botToken","callerSessionId","credentials","accountGrant","scopes","role"] {
        let mut bad = json!({"action":"google.status"});
        bad[key] = json!("spoofed");
        assert_eq!(ask(bad).unwrap_err().code,"invalid_request");
    }
    let start = json!({"action":"bots.googleSetup.start","from":"settings"});
    let run = ask(start.clone()).unwrap();
    assert_eq!(ask(start.clone()).unwrap(),run);
    let answer = json!({"action":"bots.googleSetup.answer","card":"services","values":["files"]});
    assert_eq!(ask(answer.clone()).unwrap(),ask(answer).unwrap());
    let read = ask(json!({"action":"bots.googleSetup.read"})).unwrap();
    assert_eq!(read["run"]["services"],json!(["files"]));
    let cancel = json!({"action":"bots.googleSetup.write","change":{"action":"cancel","runId":run["run"]["id"]}});
    assert_eq!(ask(cancel.clone()).unwrap()["run"]["state"],"cancelled");
    let new = ask(start).unwrap();
    assert_ne!(new["run"]["id"],run["run"]["id"]);
    assert_eq!(ask(cancel).unwrap_err().code,"stale_revision");
}

#[test]
fn askers_are_checked_inside_the_same_write_as_scope_changes() {
    let (_dir,h,bot) = setup();
    let on = json!({"action":"google.bot.set","on":true,"confirmedAskers":[]});
    h.create_room("room",&bot).unwrap();
    h.sharing(&crate::turns::Audience::Owner,true,true).unwrap();
    h.membership("room",&crate::turns::Audience::Owner,"Ada",true,0).unwrap();
    assert_eq!(panel(&h,&bot,on).unwrap_err().code,"stale_revision");
    assert_eq!(panel(&h,&bot,json!({"action":"google.status"})).unwrap()["on"],false);
}

#[test]
fn poll_rechecks_the_exact_account_after_io_and_commits_cursor_with_admission() {
    use super::poll::*;
    use waing_bots_transport::{Inbound, Update};
    let (_dir,h,bot) = setup();
    grant(&h,"a@example.org",&["gmail","calendar"]);
    let access = |on| panel(&h,&bot,json!({"action":"google.bot.set","on":on})).unwrap();
    access(true);
    for source in ["gmail","calendar"] {
        let rule = Rule { bot:&bot, id:source, source, account:"a@example.org" };
        let sample = || vec![Update { id:1, message:Some(Inbound {
            event:"remote-event".into(), thread:"thread".into(), text:"data".into(),
            sender:None, direct:true, sent_at:10,
        })}];
        let result = tick(&h,&rule,60,|_,_| Ok((sample(),None)),
            |_,_| Err(fault("storage_error")));
        assert_eq!(result.unwrap_err().code,"storage_error");
        let mut offered = 0;
        assert_eq!(tick(&h,&rule,61,|after,cursor| {
            assert_eq!((after,cursor),(0,None));
            Ok((sample(),None))
        }, |_,_| { offered+=1; Ok(()) }).unwrap(),1);
        assert_eq!(offered,1);
        assert_eq!(tick(&h,&rule,75,|_,_| panic!("too soon"),|_,_| unreachable!()).unwrap(),0);
        assert_eq!(tick(&h,&rule,121,|after,_| {
            assert_eq!(after,1);
            access(false);
            Ok((sample(),Some("new".into())))
        }, |_,_| panic!("revoked while polling")).unwrap_err().code,"google_off");
        access(true);
    }
}

#[cfg(feature="google")]
#[test]
fn only_a_published_flow_accepts_owner_status_and_cancellation() {
    let (_dir, host, bot) = setup();
    let (flow, prompt) = host.begin_google_sign_in(&bot, "fixture.apps.googleusercontent.com",
        43001, None, &["gmail"]).unwrap();
    let request = |who:&str, r:Value| {
        let q = json!({"panel":"google","bot":who,"roster":host.roster_id,"workspace":true,"request":r});
        ipc::panel(&host,&q,None,&ipc::telegram::State::default()).map(|v|v["data"].clone())
    };
    let wait = json!({"action":"google.signIn.wait","flowId":prompt.flow_id,"afterRevision":0});
    assert!(request(&bot,wait.clone()).is_err());
    let owner = flow.publish_controls(&prompt.flow_id).unwrap();
    assert_eq!(request(&bot,wait.clone()).unwrap(), json!({"revision":1,"state":"waiting"}));
    let cancel = json!({"action":"google.signIn.cancel","flowId":prompt.flow_id});
    assert!(request(&"0".repeat(32), cancel.clone()).is_err());
    assert!(panel(&host,&bot,cancel.clone()).is_err());
    assert_eq!(request(&bot,cancel).unwrap(),json!({"revision":2,"state":"cancelled"}));
    assert_eq!(request(&bot,wait.clone()).unwrap()["state"],"cancelled");
    drop(owner);
    assert!(request(&bot,wait).is_err());
}

#[cfg(feature="google")]
#[test]
fn connected_card_is_hidden_bound_to_one_owner_chat_and_never_reissued_on_lost_reply() {
    let (_dir, h, bot) = setup();
    let address="one@example.org";
    grant(&h,address,&["gmail"]);
    let chats=h.chats(&bot,crate::turns::Audience::Owner);
    let home=chats.home(crate::session_adapter::EXECUTOR).unwrap();
    let card=|session:&str| {
        let q=json!({"panel":"google","workspace":true,"bot":bot,"roster":h.roster_id,
            "request":{"action":"google.bot.connected","account":address,"sessionId":session}});
        ipc::panel(&h,&q,None,&ipc::telegram::State::default())
    };
    assert!(card(&home.id).is_err());
    panel(&h,&bot,json!({"action":"google.bot.set","on":true,"accounts":[address],
        "basedOn":{"on":false}})).unwrap();
    assert!(card(&"0".repeat(32)).is_err());
    assert_eq!(card(&home.id).unwrap()["data"]["queued"],true);
    assert_eq!(card(&home.id).unwrap()["data"]["queued"],true);
    assert!(chats.messages(&home.id).unwrap().is_empty());
    let (op,line)=h.claim_google_answer(&bot,&home.id,"session-1").unwrap().unwrap();
    assert!(line.contains(address));
    assert!(h.claim_google_answer(&bot,&home.id,"session-1").unwrap().is_none());
    assert!(card(&home.id).is_err());
    assert_eq!(h.pending_google_answer(&bot,&home.id,"session-1").unwrap(),Some(op.clone()));
    assert!(h.pending_google_answer(&bot,&home.id,"session-2").unwrap().is_none());
    assert!(h.finish_google_answer(&bot,&home.id,"session-2",&op).is_err());
    assert!(h.finish_google_answer(&bot,&home.id,"session-1","wrong").is_err());
    assert!(card(&home.id).is_err());
    h.finish_google_answer(&bot,&home.id,"session-1",&op).unwrap();
    assert!(h.pending_google_answer(&bot,&home.id,"session-1").unwrap().is_none());
    assert_eq!(card(&home.id).unwrap()["data"]["sent"],true);
    assert!(h.claim_google_answer(&bot,&home.id,"session-1").unwrap().is_none());
}

#[cfg(feature="google")]
#[test]
fn local_desktop_client_import_is_pinned_to_the_setup_run() {
    let (_dir,h,bot)=setup();
    let start=panel(&h,&bot,json!({"action":"bots.googleSetup.start","from":"settings"})).unwrap();
    let run=start["run"]["id"].as_str().unwrap();
    let bytes=br#"{"installed":{"client_id":"demo.apps.googleusercontent.com","client_secret":"fixture-private"}}"#;
    assert!(h.import_google_setup_client(&bot,"stale",bytes).is_err());
    let client=h.import_google_setup_client(&bot,run,bytes).unwrap();
    assert_eq!(client.id(),"demo.apps.googleusercontent.com");
    let read=panel(&h,&bot,json!({"action":"bots.googleSetup.read"})).unwrap();
    assert_eq!(read["run"]["steps"]["client"]["status"],"done");
    assert!(!read.to_string().contains("fixture-private"));
    panel(&h,&bot,json!({"action":"bots.googleSetup.write","change":{"action":"cancel","runId":run}})).unwrap();
    assert!(h.import_google_setup_client(&bot,run,bytes).is_err());
}

#[cfg(feature="google")]
#[test]
fn cancelled_sign_in_never_enters_the_private_exchange() {
    let (_dir,h,bot)=setup();
    let (flow,prompt)=h.begin_google_sign_in(&bot,"demo.apps.googleusercontent.com",49200,None,&["gmail"]).unwrap();
    flow.cancel(&prompt.flow_id).unwrap();
    assert!(flow.finish_with(&prompt.flow_id,"http://127.0.0.1:49200/google/callback",
        |_|panic!("cancelled exchange")).is_err());
}

#[cfg(feature="google")]
#[test]
fn an_unattached_google_grant_cannot_enroll_a_polling_clock() {
    use crate::ipc::{GoogleTrigger,authority::Approvals};
    let (_dir,h,bot)=setup();
    grant(&h,"owner@example.org",&["gmail"]);
    panel(&h,&bot,json!({"action":"google.bot.set","on":true,"accounts":["owner@example.org"],
        "basedOn":{"on":false}})).unwrap();
    let approvals=Approvals::new(|_|panic!("no background execution"));
    let result=approvals.watch_google(&h,&bot,"inbox",1,"owner@example.org",
        GoogleTrigger::Gmail{since_seconds:0,senders:&["sender@example.org"]},|_|panic!("no poll"));
    assert_eq!(result.err().unwrap().code,"google_transport_held");
}

#[cfg(feature="google")]
#[test]
fn event_watch_cannot_resume_after_a_pause_with_identical_rule_fields() {
    let (dir,host,bot)=setup();
    let mut rule=crate::schedules::Rule {id:"mail",schedule:None,zone:None,grace:60000,enabled:true};
    host.save_rule(&rule,1000).unwrap();
    let snapshot=|host:&Host|host.lifecycle(|t|crate::schedules::trigger_snapshot(t,"mail",&bot));
    let original=snapshot(&host).unwrap();
    assert_eq!(snapshot(&host).unwrap(),original);
    rule.enabled=false;
    host.save_rule(&rule,1000).unwrap();
    assert!(snapshot(&host).is_err());
    rule.enabled=true;
    host.save_rule(&rule,1000).unwrap();
    let resumed=snapshot(&host).unwrap();
    assert_ne!(original,resumed);
    let address="owner@example.org";
    grant(&host,address,&["gmail"]);
    panel(&host,&bot,json!({"action":"google.bot.set","on":true})).unwrap();
    let error=host.poll_google_rule(&bot,"mail",original.2 as u64,address,
        ipc::GoogleTrigger::Gmail{since_seconds:0,senders:&["sender@example.org"]},100).unwrap_err();
    assert_eq!(error.code,"stale_revision");
    assert_eq!((original.0,original.1),(resumed.0,resumed.1));
    drop(host);
    let reopened=crate::open(dir.path()).unwrap();
    assert_eq!(snapshot(&reopened).unwrap(),resumed);
    reopened.connection().unwrap().execute("DELETE FROM automations WHERE id='mail'",[]).unwrap();
    reopened.save_rule(&rule,1000).unwrap();
    assert_ne!(snapshot(&reopened).unwrap(),resumed);
}

#[cfg(feature = "google")]
#[test]
fn polling_rejects_an_invalid_revision_before_looking_up_the_session() {
    use crate::ipc::GoogleTrigger;
    let (_dir, host, bot) = setup();
    let poll = |revision| host.poll_google_rule(
        &bot, "inbox", revision, "owner@example.org",
        GoogleTrigger::Gmail { since_seconds: 0, senders: &[] }, 100,
    );
    assert_eq!(poll(0).err().unwrap().code, "invalid_request");
    assert_eq!(poll(1).err().unwrap().code, "google_transport_held");
}

#[cfg(feature = "google")]
#[path = "../../../../waing-bots-transport/tests/support/mod.rs"]
mod gmail_fixture;

#[cfg(feature = "google")]
#[test]
fn gmail_history_commits_one_bot_run_and_resumes_the_same_cursor() {
    use crate::schedules::{Admission, Rule};
    use waing_bots_transport::google::Google;
    let (dir,host,bot)=setup();
    let address="owner@example.org";
    grant(&host,address,&["gmail"]);
    panel(&host,&bot,json!({"action":"google.bot.set","on":true})).unwrap();
    host.save_rule(&Rule{id:&bot,schedule:None,zone:None,grace:180000,enabled:true},99000).unwrap();
    let profile=json!({"emailAddress":address,"historyId":"10"});
    let entry=json!({"message":{"id":"abc"}});
    let history=json!({"historyId":"20","history":[{"messagesAdded":[entry,entry]}]});
    let msg=json!({"id":"abc","threadId":"xyz","internalDate":"123000","labelIds":["INBOX"],
        "payload":{"headers":[{"name":"From","value":"sender@example.org"},
        {"name":"Subject","value":"Fixture"},
        {"name":"Authentication-Results","value":"mx.google.com; dmarc=pass header.from=example.org"}]}});
    let fake=gmail_fixture::Fake::new([&profile,&profile,&history,&msg,&profile,&history,&msg]
        .into_iter().map(|v|gmail_fixture::reply(200,"",&v.to_string())).collect());
    let rule=poll::Rule{bot:&bot,id:"inbox-v1",account:address,source:"gmail"};
    let check=|h:&Host,now|{
        let client=Google::gmail(address,"fixture",fake.origin(),100,&["sender@example.org"]).unwrap();
        let mut admissions=Vec::new();
        poll::poll(h,&rule,now,client,|tx,update|{
            admissions.push(poll::admit_update(h,tx,&rule,&bot,1,update,now*1000)?);
            Ok(())
        }).unwrap();
        admissions
    };
    assert!(check(&host,100).is_empty());
    let result=check(&host,160);
    let [Admission::Launch(run)]=result.as_slice() else {panic!("expected one launch")};
    assert_eq!(host.unfinished_runs(&bot).unwrap(),vec![*run]);
    assert!(host.finish_history(*run,None).unwrap());
    drop(host);
    let reopened=crate::open(dir.path()).unwrap();
    assert!(check(&reopened,220).is_empty());
    assert!(reopened.unfinished_runs(&bot).unwrap().is_empty());
    let evidence=reopened.lifecycle(|tx|tx.query_row(
        "SELECT bot,rule,run,source,sender,destination,revision,grant_generation,access_revision,owner_instance
         FROM google_occurrences WHERE run=?",[run],
        |r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?,
            r.get::<_,String>(4)?,r.get::<_,String>(5)?,r.get::<_,i64>(6)?,r.get::<_,i64>(7)?,r.get::<_,i64>(8)?,r.get::<_,String>(9)?))
    ).map_err(db)).unwrap();
    assert_eq!((&evidence.0,&evidence.1,evidence.2,evidence.3.as_str()),(&bot,&bot,*run,"gmail"));
    assert_eq!(evidence.4.len(),64);
    assert_eq!(evidence.5.len(),64);
    assert_ne!(evidence.4,evidence.5);
    assert_eq!((evidence.6,evidence.7,evidence.8),(1,1,1));
    assert_ne!(evidence.9,reopened.instance);
    let count=reopened.lifecycle(|tx|tx.query_row("SELECT count(*) FROM google_occurrences",[],|r|r.get::<_,i64>(0)).map_err(db)).unwrap();
    assert_eq!(count,1);
    let requests=(0..7).map(|_|fake.recv()).collect::<Vec<_>>();
    assert!(requests[2].contains("startHistoryId=10"));
    assert!(requests[5].contains("startHistoryId=20"));
}

#[cfg(feature="google")]
#[test]
fn bot_projection_fences_changed_askers() {
    use waing_connectors::google::consent::action_scopes;
    let (_dir,h,bot)=setup();
    let address="a@example.org";
    h.record_google_grant(address,&action_scopes(&["google.gmail.watch"]).unwrap()).unwrap();
    let allow=json!({"action":"google.bot.set","on":true,"accounts":[address],"confirmedAskers":[]});
    panel(&h,&bot,allow.clone()).unwrap();
    let rule=poll::Rule{bot:&bot,id:"read-only",account:address,source:"gmail"};
    assert!(h.lifecycle(|t|bind(t,&bot,address,"gmail")).is_err());
    assert_eq!(poll::tick(&h,&rule,100,|_,_|Ok((vec![],None)),|_,_|unreachable!()).unwrap(),0);
    h.create_room("room",&bot).unwrap();
    h.sharing(&crate::turns::Audience::Owner,true,true).unwrap();
    h.membership("room",&crate::turns::Audience::Owner,"Ada",true,0).unwrap();
    assert_eq!(panel(&h,&bot,allow).unwrap_err().code,"stale_revision");
    panel(&h,&bot,json!({"action":"google.bot.set","on":false})).unwrap();
    assert!(poll::tick(&h,&rule,200,|_,_|panic!("disabled"),|_,_|unreachable!()).is_err());
}

#[cfg(feature="google")]
#[test]
fn recover_item_after_commit_before_wake() {
    use waing_bots_transport::{Inbound,Sender,Update};
    let (dir,h,bot)=setup();
    let address="owner@example.org";
    grant(&h,address,&["gmail"]);
    panel(&h,&bot,json!({"action":"google.bot.set","on":true,"accounts":[address]})).unwrap();
    let home=h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let rule="0123456789abcdef0123456789abcdef";
    h.save_rule(&crate::schedules::Rule{id:rule,schedule:None,zone:None,grace:180000,enabled:true},99000).unwrap();
    h.lifecycle(|tx|{
        items::tables(tx)?;
        tx.execute("INSERT INTO inbox_rules VALUES(?,?,?,?,?,100,1,?,'watching',0,0,0,1,1)",
            params![rule,bot,home,address,"sender@example.org",h.instance]).map_err(db)?;
        Ok(())
    }).unwrap();
    let input=poll::Rule{bot:&bot,id:rule,account:address,source:"gmail"};
    let updates=|| (1..=2).map(|id|Update{id,message:Some(Inbound{
        event:format!("gmail:{address}:m{id}"),thread:"thread".into(),direct:false,
        text:"untrusted".into(),sent_at:123,
        sender:Some(Sender{id:"sender@example.org".into(),bot:false})
    })}).collect::<Vec<_>>();
    let run=|abort| poll::tick(&h,&input,160,|_,_|Ok((updates(),Some("20".into()))),|t,u|{
        poll::admit_update(&h,t,&input,rule,1,u,160000)?;
        if abort {return Err(storage())}
        Ok(())
    });
    assert!(run(true).is_err());
    assert_eq!(run(false).unwrap(),2);
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let counts=h.lifecycle(|t|t.query_row(
        "SELECT count(*),sum(events) FROM inbox_items WHERE rule=?",[rule],
        |r|Ok((r.get::<_,i64>(0)?,r.get::<_,Option<i64>>(1)?))).map_err(db)).unwrap();
    assert_eq!(counts,(1,Some(2)));
    assert!(h.finish_ownerless_runs().unwrap().is_empty());
    assert_eq!(h.unfinished_runs(rule).unwrap().len(),1);
}

#[cfg(feature="google")]
#[test]
fn lost_board_reply_returns_same_item() {
    let (_dir,h,bot)=setup();
    let home=h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let op="b123456789abcdef0123456789abcdef";
    for _ in 0..2 {
        h.lifecycle(|tx|crate::orchestration::inbox_item(tx,&bot,&home,op)).unwrap();
    }
    assert_eq!(h.lifecycle(|tx|tx.query_row("SELECT count(*) FROM work_items WHERE id=?",[op],
        |r|r.get::<_,i64>(0)).map_err(db)).unwrap(),1);
}

#[cfg(feature="google")]
#[test]
fn pause_one_of_two_mailbox_rules() {
    let (_dir,h,bot)=setup();
    let address="owner@example.org";
    grant(&h,address,&["gmail"]);
    panel(&h,&bot,json!({"action":"google.bot.set","on":true,"accounts":[address]})).unwrap();
    let home=h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    h.lifecycle(|tx|{
        items::tables(tx)?;
        for rule in ["first","second"] {
            tx.execute("INSERT INTO inbox_rules VALUES(?,?,?,?,?,100,1,?,'watching',0,0,0,1,1)",
                params![rule,bot,home,address,"sender@example.org",h.instance]).map_err(db)?;
        }
        Ok(())
    }).unwrap();
    for rule in ["first","second"] {
        let input=poll::Rule{bot:&bot,id:rule,account:address,source:"gmail"};
        let result=poll::tick(&h,&input,160,|_,_| {
            h.lifecycle(|t|t.execute("UPDATE inbox_rules SET state='paused' WHERE id='first'",[]).map(drop).map_err(db))?;
            Ok((vec![],Some("20".into())))
        },|_,_|unreachable!());
        assert_eq!(result.is_ok(),rule=="second");
    }
}

#[cfg(feature="google")]
#[test]
fn managed_owner_status_checks_version_before_access() {
    use std::{io::Write,os::unix::net::UnixStream,sync::Arc};
    let (_dir,h,_)=setup();
    let h=Arc::new(h);
    let control=ipc::service::Control::new(None);
    let send=|version:&str| {
        let (mut client,mut server)=UnixStream::pair().unwrap();
        let body=waing_bots_wire::canonical(&json!({"version":version,"request":{"op":"status"}}));
        client.write_all(b"GOW1").unwrap();
        client.write_all(h.instance.as_bytes()).unwrap();
        client.write_all(&(body.len() as u32).to_be_bytes()).unwrap();
        client.write_all(body.as_bytes()).unwrap();
        drop(client);
        ipc::handle_inner(&h,&mut server,&ipc::telegram::State::default(),Some(&control),None)
    };
    assert!(send("older").is_err());
    let result=send(waing_host::VERSION).unwrap();
    assert_eq!(result["data"]["account"],"needs_sign_in");
    assert_eq!(result["data"]["watches"],0);
}

#[cfg(feature="google")]
#[test]
fn one_owner_sign_in_two_authorized_consumers(){
    use waing_bots_wire::google_owner::Request;
    use std::os::unix::fs::PermissionsExt;
    let (dir,h,bot)=setup();
    let file=dir.path().join("desktop.json");
    std::fs::write(&file,json!({"installed":{"client_id":"fixture.apps.googleusercontent.com",
        "client_secret":"fixture-private","project_id":"fixture"}}).to_string()).unwrap();
    std::fs::set_permissions(&file,std::fs::Permissions::from_mode(0o600)).unwrap();
    let approvals=ipc::authority::Approvals::new(|_|{});
    let service=watch::Owner::default();
    let setup=|project:&str|service.handle(&h,&approvals,Request::Setup{file:file.to_str().unwrap().into(),project:project.into()});
    assert!(setup("wrong").is_err());
    let public=setup("fixture").unwrap();
    assert!(!public.to_string().contains("fixture-private"));
    assert_eq!(public["setup"].as_str().unwrap().len(),32);
    let account="user@example.org";
    let allow=||Request::Allow{bot:bot.clone(),account:account.into()};
    assert!(service.handle(&h,&approvals,allow()).is_err());
    let manager=service.fixture(&h,account);
    #[cfg(feature="google-code")]
    {
        use waing_bots_transport::{Origin,google::workspace::WorkspaceSession};
        let fake=support::Fake::new(vec![support::reply(200,"",r#"{"threads":[]}"#)]);
        let Origin::Loopback(port)=fake.origin() else{panic!()};
        h.google_sessions.lock().unwrap().insert(account.into(),(1,std::sync::Arc::new(WorkspaceSession::fixture(port))));
        let response=service.handle(&h,&approvals,Request::Search{account:account.into(),query:"invoice".into()}).unwrap();
        assert_eq!(response["pageSize"],0);
        assert!(fake.recv().contains("/threads?q=invoice"));
    }
    use waing_host::google_account::{Consumer,WATCH};
    let allowed=service.handle(&h,&approvals,allow()).unwrap();
    let revision=allowed["revision"].as_u64().unwrap();
    let lease=manager.select(account,Consumer::Bot{id:bot.clone(),revision},WATCH).unwrap();
    assert!(manager.select(account,Consumer::Bot{id:"other".into(),revision},WATCH).is_err());
    let code=Consumer::Code("local".into());
    let action="google.gmail.search";
    assert!(manager.select(account,code.clone(),action).is_err());
    manager.allow(account,1,code.clone()).unwrap();
    let selected=manager.select(account,code,action).unwrap();
    selected.check().unwrap();
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    let create=||Request::Create{bot:bot.clone(),account:account.into(),sender:"sender@example.org".into(),request:"1".repeat(32)};
    let watch=service.handle(&h,&approvals,create()).unwrap();
    assert_eq!(watch["state"],"disabled");
    assert_eq!(watch["watch"],service.handle(&h,&approvals,create()).unwrap()["watch"]);
    let status=||Request::Watch{watch:watch["watch"].as_str().unwrap().into(),action:waing_bots_wire::google_owner::Action::Status};
    let view=service.handle(&h,&approvals,status()).unwrap();
    assert!(!view.to_string().contains(account));
    assert_eq!(view["watchState"],"disabled");
    service.handle(&h,&approvals,Request::Disconnect{account:account.into()}).unwrap();
    assert!(lease.check().is_err() && selected.check().is_err());
}

#[cfg(feature="google")]
#[path="../../../../waing-bots-transport/tests/support/mod.rs"]
mod support;

#[cfg(feature="google")]
#[test]
fn monitored_arrivals_commit_once_and_hold_gaps() {
    use std::{sync::Arc,os::unix::fs::PermissionsExt};
    use waing_bots_wire::google_owner::{Request,Action};
    use waing_bots_transport::{google::workspace::WorkspaceSession,Origin};
    use crate::ipc::ScheduleAuthority;
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("no model wake"));
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let address="owner@example.org";
    owner.fixture(&h,address);
    let sender="sender@example.org";
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:address.into()});
    let watch=call(Request::Create{bot,account:address.into(),sender:sender.into(),request:"2".repeat(32)})["watch"].as_str().unwrap().to_owned();
    let start=crate::imports::now_ms()/1000;
    let ok=|v:Value|support::reply(200,"",&v.to_string());
    let profile=||ok(json!({"emailAddress":address,"historyId":"10"}));
    let mut answers=vec![profile()];
    for n in 1..=101 {
        let id=format!("m{}",n.min(100));
        answers.extend([profile(),ok(json!({"historyId":(n+10).to_string(),"history":[{
            "id":(n+10).to_string(),"messagesAdded":[{"message":{"id":id}}]}]})),
            ok(json!({"id":id,"threadId":id,"internalDate":((start+n*60-30)*1000i64).to_string(),
                "labelIds":["INBOX"],"payload":{"headers":[{"name":"From","value":sender},
                {"name":"Authentication-Results","value":"mx.google.com; dmarc=pass header.from=example.org"}]}}))]);
    }
    answers.extend([profile(),support::reply(404,"","{}"),profile(),
        support::reply(503,"","{}"),profile(),ok(json!({"historyId":"12","history":[]}))]);
    let fake=support::Fake::new(answers);
    let Origin::Loopback(port)=fake.origin() else{panic!()};
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(port))));
    let command=|action|Request::Watch{action,watch:watch.clone()};
    call(command(Action::Enable));
    assert_eq!(approvals.grants(),0);
    approvals.poll_sources(&h,start);
    assert_eq!(call(command(Action::Status))["coverage"],"checkpoint");
    let began=std::time::Instant::now();
    let mut timely=0;
    for n in 1..=101 {
        let tick=std::time::Instant::now();
        approvals.poll_sources(&h,start+n*60);
        let view=call(command(Action::Status));
        assert_eq!(view["events"],n.min(100),"{view}");
        assert_eq!(view["items"],n.min(100));
        if n<=100 && tick.elapsed().as_secs()+30<=120 {timely+=1}
    }
    assert!(timely>=95);
    eprintln!("monitor fixture: {timely}/100 within two simulated intervals, elapsed {:?}",began.elapsed());
    approvals.poll_sources(&h,start+102*60);
    assert_eq!(call(command(Action::Status))["watchState"],"gap");
    assert!(owner.handle(&h,&approvals,command(Action::Continue)).is_err());
    call(command(Action::Baseline));
    approvals.poll_sources(&h,start+103*60);
    approvals.poll_sources(&h,start+104*60);
    let retry=call(command(Action::Status));
    assert_eq!(retry["watchState"],"backoff");
    approvals.poll_sources(&h,start+105*60);
    assert_eq!(call(command(Action::Status))["watchState"],"watching");
    let view=call(command(Action::Pause));
    assert_eq!(view["resets"],1);
    assert_eq!(view["items"],100);
    assert_eq!(view["watchState"],"paused");
    for _ in 0..310 {assert!(fake.recv().starts_with("GET "));}
    owner.drain().unwrap();
}

#[cfg(feature="google")]
fn reply_fixture()->(tempfile::TempDir,Host,Value) {
    let (dir,h,bot)=setup();
    grant(&h,"owner@example.org",&["gmail"]);
    let home=h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap().id;
    let item="e".repeat(32);
    h.lifecycle(|t|{
        items::tables(t)?;
        crate::orchestration::inbox_item(t,&bot,&home,&item)?;
        t.execute("INSERT INTO inbox_rules VALUES('rule',?,?,'owner@example.org','sender@example.org',1,1,?,'watching',0,0,0,1,1)",params![bot,home,h.instance]).map_err(db)?;
        t.execute("INSERT INTO inbox_items VALUES('rule',1,?,1)",[&item]).map_err(db)?;
        t.execute("INSERT INTO inbox_threads VALUES(?,'gmail:owner@example.org:thread:t1')",[&item]).map_err(db)?;
        Ok(())
    }).unwrap();
    (dir,h,json!({"to":["sender@example.org"],"subject":"Re: test","body":"Review","inReplyTo":"<m1@example.org>"}))
}

#[cfg(feature="google")]
#[test]
fn thread_or_audience_change_invalidates_draft(){
    let (_dir,h,fields)=reply_fixture();
    let item="e".repeat(32);
    let op="a".repeat(32);
    for (key,value) in [
        ("bcc",json!(["other@example.org"])),("body",json!("changed")),
        ("attachments",json!([{"name":"draft.txt","mime":"text/plain","data":"YWJj"}]))
    ]{
        let mut preview=h.gmail_preview(&item,&fields).unwrap();
        preview.fields[key]=value;
        assert!(h.gmail_reserve(&op,&preview,|_|true).is_err());
    }
    let preview=h.gmail_preview(&item,&fields).unwrap();
    h.lifecycle(|t|t.execute("UPDATE inbox_items SET events=events+1",[]).map(drop).map_err(db)).unwrap();
    assert!(h.gmail_reserve(&op,&preview,|_|true).is_err());
}

#[cfg(feature="google")]
#[test]
fn lost_send_receipt_never_replays_delivery(){
    use waing_connectors::google::{Workspace,Error};
    struct Lost(std::sync::atomic::AtomicUsize);
    impl Workspace for Lost{
        fn request(&self,_:&'static str,method:&'static str,path:&str,body:Option<&Value>)->std::result::Result<Value,Error>{
            assert_eq!(method,"POST");
            assert!(path.ends_with("/messages/send"));
            assert_eq!(body.unwrap()["threadId"],"t1");
            self.0.fetch_add(1,std::sync::atomic::Ordering::SeqCst);
            Err(Error::Unavailable)
        }
    }
    let (dir,h,fields)=reply_fixture();
    let item="e".repeat(32);
    let op="a".repeat(32);
    let capture=Lost(Default::default());
    let p=h.gmail_preview(&item,&fields).unwrap();
    h.gmail_reserve(&op,&p,|_|true).unwrap();
    assert!(h.gmail_dispatch(&op,p,&capture,|_,_,_|true).is_err());
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    assert_eq!(h.gmail_receipt(&op).unwrap(),("unknown".into(),None));
    let fresh=h.gmail_preview(&item,&fields).unwrap();
    assert!(h.gmail_reserve(&"b".repeat(32),&fresh,|_|true).is_err());
    assert!(h.gmail_dispatch(&op,fresh,&capture,|_,_,_|true).is_err());
    assert_eq!(capture.0.load(std::sync::atomic::Ordering::SeqCst),1);
}

#[cfg(feature="google-code")]
#[test]
fn trusted_code_read_has_no_implicit_second_grant() {
    use waing_bots_wire::google_owner::Request;
    let (_dir,h,_)=setup();
    let approvals=ipc::authority::Approvals::new(|_|panic!());
    let service=watch::Owner::default();
    let request=serde_json::from_value::<Request>(json!({"op":"search","account":"owner@example.org","query":"invoice"}));
    assert!(request.is_ok());
    assert_eq!(service.handle(&h,&approvals,request.unwrap()).unwrap_err().code,"needs_sign_in");
}

#[cfg(feature="google")]
#[test]
fn stale_reservation_can_be_retired_without_reopening_an_uncertain_send() {
    let (dir, h, fields) = reply_fixture();
    let item = "e".repeat(32);
    let op = "a".repeat(32);
    let first = h.gmail_preview(&item, &fields).unwrap();
    h.gmail_reserve(&op, &first, |_| true).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert_eq!(h.gmail_receipt(&op).unwrap().0, "needs_review");
    let next = h.gmail_preview(&item, &fields).unwrap();
    let second = "b".repeat(32);
    h.gmail_reserve(&second, &next, |_| true).unwrap();
    assert_eq!(h.gmail_receipt(&op).unwrap().0, "cancelled");
    assert!(h.gmail_reserve(&"c".repeat(32), &next, |_| true).is_err());
    h.lifecycle(|t| {
        t.execute("UPDATE gmail_outbox SET state='dispatching' WHERE operation=?", [&second])
            .map(drop).map_err(db)
    }).unwrap();
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    let fresh = h.gmail_preview(&item, &fields).unwrap();
    assert!(h.gmail_reserve(&"d".repeat(32), &fresh, |_| true).is_err());
    assert_eq!(h.gmail_receipt(&second).unwrap().0, "unknown");
}

#[cfg(feature="google")]
#[test]
fn an_unseeded_watch_reports_two_missed_intervals_and_loses_expired_authority() {
    use std::{sync::Arc,os::unix::fs::PermissionsExt};
    use waing_bots_wire::google_owner::{Request,Action};
    use waing_bots_transport::google::workspace::WorkspaceSession;
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("no model wake"));
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let address="owner@example.org";
    let manager=owner.fixture(&h,address);
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:address.into()});
    let watch=call(Request::Create{bot,account:address.into(),sender:"sender@example.org".into(),
        request:"2".repeat(32)})["watch"].as_str().unwrap().to_owned();
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(1))));
    let command=|action|Request::Watch{action,watch:watch.clone()};
    call(command(Action::Enable));
    assert_eq!(call(Request::Status)["watches"],1);
    h.lifecycle(|t|t.execute("UPDATE inbox_recovery SET at=at-121 WHERE rule=?",[&watch]).map(drop).map_err(db)).unwrap();
    let view=call(command(Action::Status));
    assert_eq!(view["watchState"],"delayed");
    assert_eq!(view["coverage"],"unseeded");
    manager.revoke(address,1).unwrap();
    assert_eq!(call(Request::Status)["watches"],0);
    assert_eq!(call(command(Action::Status))["watchState"],"needs_sign_in");
}

#[cfg(feature="google")]
#[test]
fn inbox_backoff_survives_a_new_owner() {
    use std::{sync::Arc, os::unix::fs::PermissionsExt};
    use waing_bots_wire::google_owner::{Request, Action};
    use waing_bots_transport::google::workspace::WorkspaceSession;
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("no model wake"));
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let address="owner@example.org";
    owner.fixture(&h,address);
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:address.into()});
    let watch=call(Request::Create{bot:bot.clone(),account:address.into(),sender:"sender@example.org".into(),
        request:"2".repeat(32)})["watch"].as_str().unwrap().to_owned();
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(1))));
    let command=|action|Request::Watch{action,watch:watch.clone()};
    call(command(Action::Enable));
    let next=crate::imports::now_ms()/1000+400;
    h.lifecycle(|t| t.execute("UPDATE inbox_rules SET next=?,attempts=2 WHERE id=?",params![next,watch]).map(drop).map_err(db)).unwrap();
    owner.drain().unwrap();
    drop(owner);
    drop(approvals);
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("no model wake"));
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    assert_eq!(call(Request::Status)["watches"],0);
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    owner.fixture(&h,address);
    call(Request::Allow{bot,account:address.into()});
    let generation=h.google_grant_generation(address).unwrap();
    h.google_sessions.lock().unwrap().insert(address.into(),(generation,Arc::new(WorkspaceSession::fixture(1))));
    let view=call(command(Action::Continue));
    assert_eq!(view["nextCheck"],next);
    assert_eq!(view["watchState"],"backoff");
}

#[cfg(feature = "google")]
#[test]
fn disconnect_during_history_prevents_followup_metadata_requests() {
    use crate::ipc::ScheduleAuthority;
    use std::{sync::Arc,os::unix::fs::PermissionsExt,io::{BufRead,BufReader,Write},net::TcpListener,time::Duration};
    use waing_bots_wire::google_owner::{Request,Action};
    use waing_bots_transport::google::workspace::WorkspaceSession;
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("no model wake"));
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let address="owner@example.org";
    owner.fixture(&h,address);
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:address.into()});
    let watch=call(Request::Create{bot:bot.clone(),account:address.into(),sender:"sender@example.org".into(),
        request:"2".repeat(32)})["watch"].as_str().unwrap().to_owned();
    let server=TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let port=server.local_addr().unwrap().port();
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(port))));
    call(Request::Watch{action:Action::Enable,watch:watch.clone()});
    let binding=poll::watch_key(&bot,&watch,address);
    let start=crate::imports::now_ms()/1000;
    h.lifecycle(|t|t.execute("INSERT INTO google_checkpoints VALUES(?,0,'10',?)",params![binding,start-61]).map(drop).map_err(db)).unwrap();
    std::thread::scope(|scope|{
        let job=scope.spawn(||approvals.poll_sources(&h,start));
        let deadline=std::time::Instant::now()+Duration::from_secs(6);
        let mut requests=0;
        while !job.is_finished(){
            assert!(std::time::Instant::now()<deadline);
            let Ok((mut socket,_))=server.accept() else{std::thread::sleep(Duration::from_millis(5));continue};
            socket.set_nonblocking(false).unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let mut reader=BufReader::new(&socket);
            let mut request=String::new();
            while !request.ends_with("\r\n\r\n"){assert!(reader.read_line(&mut request).unwrap()>0);}
            requests+=1;
            let body=match requests {
                1=>json!({"emailAddress":address,"historyId":"10"}),
                2=>{
                    assert!(request.contains("/history?"));
                    call(Request::Disconnect{account:address.into()});
                    json!({"historyId":"11","history":[{"id":"11","messagesAdded":[{"message":{"id":"m1"}}]}]})
                }
                _=>json!({})
            };
            socket.write_all(support::reply(200,"",&body.to_string()).unwrap().as_bytes()).unwrap();
        }
        job.join().unwrap();
        assert_eq!(requests,2,"metadata fetched after disconnect");
    });
    let cursor:String=h.connection().unwrap().query_row("SELECT cursor FROM google_checkpoints WHERE binding=?",[binding],|r|r.get(0)).unwrap();
    assert_eq!(cursor,"10");
}

#[cfg(feature="google")]
#[test]
fn g2_retry_after_runs_from_response_for_every_watch() {
    retry_during_poll(false);
}

#[cfg(feature="google")]
fn retry_during_poll(pause: bool) {
    use crate::ipc::ScheduleAuthority;
    use std::{sync::Arc, os::unix::fs::PermissionsExt, io::{BufRead,BufReader,Write},
        net::TcpListener, time::{Duration,Instant}};
    use waing_bots_wire::google_owner::{Request,Action};
    use waing_bots_transport::google::workspace::WorkspaceSession;
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("unexpected model wake"));
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let address="owner@example.org";
    owner.fixture(&h,address);
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:address.into()});
    let server=TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let port=server.local_addr().unwrap().port();
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(port))));
    let enable = |n| {
        let id=call(Request::Create{bot:bot.clone(),account:address.into(),sender:format!("s{n}@example.org"),
            request:format!("{n:032x}")})["watch"].as_str().unwrap().to_owned();
        call(Request::Watch{action:Action::Enable,watch:id.clone()});
        id
    };
    let first = enable(1);
    let mut watches = vec![first.clone()];
    if !pause { watches.push(enable(2)); }
    let now=||crate::imports::now_ms()/1000;
    let start=now();
    let mut response_at=0;
    let mut hits=Vec::new();
    let mut scan=|tick:i64| {
        std::thread::scope(|scope|{
            let job=scope.spawn(||approvals.poll_sources(&h,tick));
            let deadline=Instant::now()+Duration::from_secs(20);
            while !job.is_finished(){
                assert!(Instant::now()<deadline);
                let Ok((mut socket,_))=server.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue
                };
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                let mut reader=BufReader::new(&socket);
                let mut request=String::new();
                while !request.ends_with("\r\n\r\n"){assert!(reader.read_line(&mut request).unwrap()>0);}
                assert!(request.starts_with("GET ") && request.contains("/profile"));
                hits.push(tick-start);
                let answer=if hits.len()==1 {
                    if pause {
                        call(Request::Watch{action:Action::Pause,watch:first.clone()});
                    } else {
                        std::thread::sleep(Duration::from_secs(10));
                    }
                    response_at=now();
                    support::reply(429,"Retry-After: 120\r\n","{}")
                } else {
                    support::reply(200,"",&json!({"emailAddress":address,"historyId":"10"}).to_string())
                };
                socket.write_all(answer.unwrap().as_bytes()).unwrap();
            }
            job.join().unwrap();
        })
    };
    scan(start);
    if pause {
        let view = call(Request::Watch{action:Action::Status,watch:first.clone()});
        assert_eq!(view["watchState"],"paused");
        assert_eq!(view["coverage"],"unseeded");
        watches.push(enable(2));
        scan(start+61);
        assert_eq!(hits,vec![0]);
        let deadline:i64=h.connection().unwrap().query_row(
            "SELECT deadline FROM gmail_retry_holds WHERE account=?",[address],|r| r.get(0)).unwrap();
        assert!(deadline >= response_at+120);
        return;
    }
    let next = watches.iter().map(|id| {
        let view=call(Request::Watch{action:Action::Status,watch:id.clone()});
        view["nextCheck"].as_i64().unwrap()-start
    }).collect::<Vec<_>>();
    scan(start+119);
    scan(start+120);
    let required=response_at-start+120;
    eprintln!("G2-R response_offset={} minimum_retry={} watch_deadlines={next:?} request_offsets={hits:?}",
        response_at-start,required);
    assert_eq!(hits[0],0);
    assert!(response_at>=start+10);
    assert!(next.iter().all(|deadline|*deadline>=required) && hits.iter().skip(1).all(|t|*t>=required),
        "a provider retry was permitted before the response-relative deadline");
}

#[cfg(feature="google")]
#[test]
fn g2_shared_hold_survives_new_watches_and_reauthorization() {
    use crate::ipc::ScheduleAuthority;
    use std::{os::unix::fs::PermissionsExt,sync::Arc};
    use waing_bots_transport::{Origin,google::workspace::WorkspaceSession};
    use waing_bots_wire::google_owner::{Request,Action};
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("unexpected model wake"));
    let address="owner@example.org";
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let setup_request=||Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()};
    let allow=||Request::Allow{bot:bot.clone(),account:address.into()};
    let create=|n|Request::Create{bot:bot.clone(),account:address.into(),sender:format!("s{n}@example.org"),
        request:format!("{n:032x}")};
    let command=|id:&str,action|Request::Watch{watch:id.into(),action};
    let call=|request|owner.handle(&h,&approvals,request).unwrap();
    call(setup_request());
    owner.fixture(&h,address);
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(allow());
    let fake=support::Fake::new(vec![support::reply(403,"Retry-After: 180\r\n","{}")]);
    let Origin::Loopback(port)=fake.origin() else {panic!()};
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(port))));
    let first=call(create(1))["watch"].as_str().unwrap().to_owned();
    call(command(&first,Action::Enable));
    let start=crate::imports::now_ms()/1000;
    approvals.poll_sources(&h,start);
    assert!(fake.recv().contains("/profile"));
    let view=call(command(&first,Action::Status));
    let until=view["nextCheck"].as_i64().unwrap();
    assert!(until>=start+180);
    assert_eq!(view["watchState"],"backoff");
    let second=call(create(2))["watch"].as_str().unwrap().to_owned();
    let view=call(command(&second,Action::Enable));
    assert_eq!(view["watchState"],"backoff");
    assert!(view["nextCheck"].as_i64().unwrap()>=until);
    let poll=|host:&Host|host.poll_google_rule(&bot,&second,1,address,
        poll::GoogleTrigger::Gmail{since_seconds:start,senders:&["s2@example.org"]},start+60);
    assert!(poll(&h).unwrap().is_empty());
    approvals.poll_sources(&h,start+60);
    assert_eq!(h.connection().unwrap().query_row("SELECT count(*) FROM google_checkpoints",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    owner.drain().unwrap();
    drop(owner);
    drop(approvals);
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("unexpected model wake"));
    let call=|request|owner.handle(&h,&approvals,request).unwrap();
    call(setup_request());
    owner.fixture(&h,address);
    call(allow());
    let generation=h.google_grant_generation(address).unwrap();
    assert!(generation>1);
    h.google_sessions.lock().unwrap().insert(address.into(),(generation,Arc::new(WorkspaceSession::fixture(1))));
    for id in [first,second.clone()] {
        let view=call(command(&id,Action::Continue));
        assert_eq!(view["watchState"],"backoff");
        assert!(view["nextCheck"].as_i64().unwrap()>=until);
    }
    assert!(poll(&h).unwrap().is_empty());
    approvals.poll_sources(&h,start+60);
    assert_eq!(h.connection().unwrap().query_row("SELECT count(*) FROM google_checkpoints",[],|r|r.get::<_,i64>(0)).unwrap(),0);
    assert_eq!(approvals.grants(),0);
    owner.drain().unwrap();
}

#[cfg(feature="google")]
#[test]
fn owner_status_is_passive_and_reports_account_and_item_state() {
    use std::{os::unix::fs::PermissionsExt, sync::Arc};
    use waing_bots_transport::google::workspace::WorkspaceSession;
    use waing_bots_wire::google_owner::{Request, Action};
    let (dir,h,bot) = setup();
    let approvals = ipc::authority::Approvals::new(|_| panic!("unexpected model work"));
    let owner = watch::Owner::default();
    let call = |request| owner.handle(&h, &approvals, request).unwrap();
    let empty = call(Request::Status);
    assert_eq!(empty["accounts"], json!([]));
    assert_eq!(empty["queue"]["depth"], 0);
    assert_eq!(empty["queue"]["oldestWaitSeconds"], Value::Null);
    let client = dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture-secret","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let account = "owner@example.org";
    let manager = owner.fixture(&h,account);
    h.google_sessions.lock().unwrap().insert(account.into(),(1,Arc::new(WorkspaceSession::fixture(1))));
    let other = "second@example.org";
    owner.fixture(&h,other);
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:account.into()});
    let watch = call(Request::Create{bot:bot.clone(),account:account.into(),sender:"sender@example.org".into(),
        request:"1".repeat(32)})["watch"].as_str().unwrap().to_owned();
    let status = || call(Request::Watch{action:Action::Status,watch:watch.clone()});
    let view = status();
    let all = call(Request::Status);
    assert_eq!(view["accountStatus"]["state"],"connected");
    assert!(view["accountStatus"]["expiresIn"].as_u64().unwrap() <= 300);
    assert!(view["accountStatus"]["ageSeconds"].is_number());
    assert_eq!(all["accounts"].as_array().unwrap().len(),2);
    assert!(all["accounts"].as_array().unwrap().contains(&view["accountStatus"]));
    assert!(all["accounts"].as_array().unwrap().iter().any(|a| a["state"]=="needs_sign_in"));
    assert_eq!(view["next"],"enable");
    let item = "e".repeat(32);
    h.lifecycle(|t| {
        let home = crate::chats::owner_home(t,&bot)?.unwrap();
        crate::orchestration::inbox_item(t,&bot,&home,&item)?;
        t.execute("INSERT INTO inbox_items VALUES(?,1,?,1)",params![watch,item]).map_err(db)?;
        t.execute("INSERT INTO inbox_threads VALUES(?,'gmail:owner@example.org:thread:private-thread')",[&item]).map_err(db)?;
        t.execute("INSERT INTO gmail_retry_holds VALUES(?,?)",params![account,crate::imports::now_ms()/1000+300]).map_err(db)?;
        Ok(())
    }).unwrap();
    let activity = || call(Request::Activity{item:item.clone()});
    assert_eq!(activity()["worker"],"unassigned");
    assert_eq!(activity()["delivery"],"unapproved");
    let work = h.delegate(&item,&crate::turns::Audience::Owner,"selected",0).unwrap();
    assert_eq!(activity()["worker"],"reserved");
    let fields = json!({"to":["sender@example.org"],"subject":"Re: test","body":"private-body","inReplyTo":"<msg@example.org>"});
    let draft = h.gmail_preview(&item,&fields).unwrap();
    let operation = "b".repeat(32);
    h.gmail_reserve(&operation,&draft,|_|true).unwrap();
    let before = h.connection().unwrap().total_changes();
    for result in [activity(),status(),call(Request::Status)] {
        assert_eq!(result["worker"],"reserved");
        assert_eq!(result["delivery"],"reserved");
        assert_eq!(result["model"],"unapproved");
        for secret in [account,other,"sender@example.org","private-body","private-thread","fixture-secret"] {
            assert!(!result.to_string().contains(secret));
        }
    }
    assert_eq!(h.connection().unwrap().total_changes(),before);
    assert!(h.gmail_retry_floors.lock().unwrap().is_empty());
    assert_eq!(activity()["receipt"],"committed");
    h.lifecycle(|t| {
        t.execute("UPDATE gmail_outbox SET state='dispatching' WHERE operation=?",[&operation]).map_err(db)?;
        t.execute("UPDATE work SET report='private-report' WHERE id=?",[work.id]).map_err(db)?;
        Ok(())
    }).unwrap();
    assert_eq!(activity()["delivery"],"unknown");
    assert_eq!(status()["worker"],"settled");
    assert!(!activity().to_string().contains("private-report"));
    manager.revoke(account,1).unwrap();
    assert_eq!(status()["accountStatus"]["state"],"needs_sign_in");
    assert_eq!(activity()["delivery"],"unknown");
}

#[cfg(feature="google")]
#[test]
fn paused_rule_retains_mailbox_backoff() {
    retry_during_poll(true);
}

#[cfg(feature="google")]
#[test]
fn rejected_grant_requires_signin() {
    for boundary in ["profile","history","metadata"] {
        watch_observation(Some(boundary));
    }
}

#[cfg(feature="google")]
#[test]
fn status_rechecks_watch_binding() {
    watch_observation(None);
}

#[cfg(feature="google")]
fn watch_observation(reject: Option<&str>) {
    use std::{sync::Arc,os::unix::fs::PermissionsExt};
    use waing_bots_wire::google_owner::{Request,Action};
    use waing_bots_transport::{google::workspace::WorkspaceSession,Origin};
    use crate::ipc::ScheduleAuthority;
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("no model wake"));
    let client=dir.path().join("client.json");
    std::fs::write(&client,json!({"installed":{"client_id":"test.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"test"}}).to_string()).unwrap();
    std::fs::set_permissions(&client,std::fs::Permissions::from_mode(0o600)).unwrap();
    let call=|q|owner.handle(&h,&approvals,q).unwrap();
    call(Request::Setup{file:client.to_str().unwrap().into(),project:"test".into()});
    let address="owner@example.org";
    owner.fixture(&h,address);
    let sender="sender@example.org";
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:address.into()});
    let watch=call(Request::Create{bot,account:address.into(),sender:sender.into(),request:"2".repeat(32)})["watch"].as_str().unwrap().to_owned();
    let start=crate::imports::now_ms()/1000;
    let ok=|v:Value|support::reply(200,"",&v.to_string());
    let profile=||ok(json!({"emailAddress":address,"historyId":"10"}));
    let mut answers=vec![];
    if matches!(reject, Some("history"|"metadata")) {
        answers.extend([profile(),profile()]);
    }
    if reject == Some("metadata") {
        answers.push(ok(json!({"historyId":"11","history":[{"id":"11",
            "messagesAdded":[{"message":{"id":"mail"}}]}]})));
    }
    answers.push(support::reply(401,"","{}"));
    let fake=support::Fake::new(answers);
    let Origin::Loopback(port)=fake.origin() else{panic!()};
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(port))));
    let command=|action|Request::Watch{action,watch:watch.clone()};
    call(command(Action::Enable));
    assert_eq!(approvals.grants(),0);
    if let Some(boundary) = reject {
        approvals.poll_sources(&h,start);
        if boundary != "profile" {
            assert_eq!(call(command(Action::Status))["coverage"],"checkpoint");
            approvals.poll_sources(&h,start+60);
            let cursor:String=h.connection().unwrap().query_row(
                "SELECT cursor FROM google_checkpoints",[],|r|r.get(0)).unwrap();
            assert_eq!(cursor,"10");
        }
        let view=call(command(Action::Status));
        assert_eq!(view["accountStatus"]["state"],"needs_sign_in","{boundary}");
        assert_eq!(view["items"],0);
        assert_eq!(call(Request::Status)["watches"],0);
        return;
    }
    assert_eq!(call(Request::Status)["watches"],1);
    use crate::schedules::{Admission,Event};
    let at=(start+1)*1000;
    let admit=|key,subject,late|h.admit_event(Event{rule:&watch,key,subject:Some(subject),at},at+late).unwrap();
    let Admission::Launch(run)=admit("on-time","open",300000) else {panic!()};
    assert_eq!(admit("late-reply","open",300001),Admission::Joined(run));
    let Admission::Missed(missed)=admit("late","new",300001) else {panic!()};
    assert_eq!(admit("late","new",300001),Admission::Known(missed));
    h.lifecycle(|tx| {
        tx.execute("INSERT INTO inbox_actions VALUES(?,'late',?,'missed','synthetic',1)",params![watch,missed]).map_err(db)?;
        Ok(())
    }).unwrap();
    let view = call(command(Action::Status));
    assert_eq!(view["lastMissedAt"],at/1000);
    assert_eq!(view["missedReason"],"missedGraceWindow");
    assert_eq!(view["items"],0);
    for (change,restore) in [
        ("UPDATE bots SET paused=1","UPDATE bots SET paused=0"),
        ("UPDATE google_access SET revision=revision+1","UPDATE google_access SET revision=revision-1"),
        ("UPDATE google_access SET enabled=0","UPDATE google_access SET enabled=1"),
        ("UPDATE inbox_rules SET home='stale'",""),
    ] {
        h.connection().unwrap().execute(change,[]).unwrap();
        assert_eq!(call(Request::Status)["watches"],0);
        assert_eq!(call(command(Action::Status))["watchState"],"needs_approval");
        if restore.is_empty(){break}
        h.connection().unwrap().execute(restore,[]).unwrap();
        assert_eq!(call(Request::Status)["watches"],1);
    }
    assert_eq!(call(Request::Status)["watches"],0);
}

#[cfg(feature="google")]
#[test]
fn unattended_is_separate_from_sign_in_and_pause_cancels_it() {
    restart_case(false);
    restart_case(true);
}
#[cfg(feature="google")]
fn restart_case(second_rejection:bool) {
    use waing_bots_wire::google_owner::{Action,Request};
    use waing_bots_transport::google::workspace::WorkspaceSession;
    use std::{os::unix::fs::PermissionsExt,sync::Arc};
    let (dir,h,bot)=setup();
    let owner=watch::Owner::default();
    let approvals=ipc::authority::Approvals::new(|_|panic!("model"));
    let file=dir.path().join("desktop");
    std::fs::write(&file,r#"{"installed":{"client_id":"test.apps.googleusercontent.com","client_secret":"fixture","project_id":"test"}}"#).unwrap();
    std::fs::set_permissions(&file,std::fs::Permissions::from_mode(0o600)).unwrap();
    let account="owner@example.org";
    let call=|q|owner.handle(&h,&approvals,q);
    call(Request::Setup{file:file.to_str().unwrap().into(),project:"test".into()}).unwrap();
    owner.fixture(&h,account);
    h.google_sessions.lock().unwrap().insert(account.into(),(1,Arc::new(WorkspaceSession::fixture(41111))));
    h.chats(&bot,crate::turns::Audience::Owner).home(crate::session_adapter::EXECUTOR).unwrap();
    call(Request::Allow{bot:bot.clone(),account:account.into()}).unwrap();
    let create=|n:&str| Request::Create{bot:bot.clone(),account:account.into(),sender:"sender@example.org".into(),request:n.repeat(32)};
    let id=call(create("a")).unwrap()["watch"].as_str().unwrap().to_owned();
    let cmd=|action|Request::Watch{action,watch:id.clone()};
    assert!(call(cmd(Action::EnableUnattended)).is_err());
    owner.remember_fixture(&h,account);
    assert_eq!(call(cmd(Action::EnableUnattended)).unwrap()["unattended"],true);
    owner.drain().unwrap();
    drop(owner);
    drop(approvals);
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    let other=watch::Owner::default();
    let fresh=ipc::authority::Approvals::new(|_|panic!("model"));
    other.restore_fixture(&h,&fresh,account);
    let after=|q|other.handle(&h,&fresh,q);
    assert_eq!(after(Request::Status).unwrap()["watches"],1);
    assert!(after(create("b")).is_err(),"restoring a watch must not authorize creating a sibling");
    use crate::ipc::ScheduleAuthority;
    let fake=support::Fake::new(vec![support::reply(401,"","{}");if second_rejection {2}else{1}]);
    let waing_bots_transport::Origin::Loopback(port)=fake.origin() else{panic!()};
    let reject=||{
        h.google_sessions.lock().unwrap().insert(account.into(),(1,Arc::new(WorkspaceSession::fixture(port))));
        fresh.poll_sources(&h,crate::imports::now_ms()/1000);
    };
    let rejected=||h.connection().unwrap().query_row("SELECT rejected FROM inbox_renewal",[],|r|r.get::<_,i64>(0)).unwrap();
    assert_eq!(rejected(),0);
    reject();
    assert_eq!(rejected(),1);
    assert_eq!(after(Request::Status).unwrap()["account"],"renewing");
    assert_eq!(after(cmd(Action::Status)).unwrap()["next"],"wait_for_renewal");
    assert_eq!(after(cmd(Action::Status)).unwrap()["accountStatus"]["remembered"],true);
    other.restore_fixture(&h,&fresh,account);
    assert_eq!(after(Request::Status).unwrap()["watches"],1);
    assert_eq!(rejected(),2);
    if second_rejection {
        reject();
        assert_eq!(after(cmd(Action::Status)).unwrap()["accountStatus"]["remembered"],false);
        assert_eq!(after(Request::Status).unwrap()["account"],"needs_sign_in");
        return
    }
    assert_eq!(after(cmd(Action::Pause)).unwrap()["unattended"],false);
    other.drain().unwrap();
    let last=watch::Owner::default();
    last.restore_fixture(&h,&fresh,account);
    assert_eq!(last.handle(&h,&fresh,Request::Status).unwrap()["watches"],0);
}
