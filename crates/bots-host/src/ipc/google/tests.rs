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
    use bots_transport::{Inbound, Update};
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
