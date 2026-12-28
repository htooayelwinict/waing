use super::*;
use std::os::unix::fs::PermissionsExt;

#[path="../../../../tests/support/matched_runner.rs"]
mod matched_runner;
#[path="../../../../tests/support/observation.rs"]
mod observation;

thread_local! {
    pub(super) static LOST_RESPONSE: std::cell::Cell<bool> = const {std::cell::Cell::new(false)};
}

fn fixture() -> (tempfile::TempDir,Host,Value) {
    let root=tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(root.path(),std::fs::Permissions::from_mode(0o700)).unwrap();
    let h=crate::open(root.path()).unwrap();
    let made=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"make-atlas","name":"Atlas"})).unwrap();
    let bot=made["bot"]["id"].as_str().unwrap();
    let session=h.chats(bot,Audience::Owner).home(EXECUTOR).unwrap().id;
    let now=crate::imports::now_ms();
    let d=super::super::apply(&h,bot,"create",&json!({"name":"Report","prompt":"Write the report",
        "rrule":"* * * * *","clock":true}),now).unwrap();
    let rule=&d["automation"]["id"];
    let at=d["automation"]["nextRunAt"].as_i64().unwrap();
    let runs=h.reserve_due_schedules(at).unwrap();
    assert_eq!(runs.len(),1);
    assert!(h.reserve_due_schedules(at).unwrap().is_empty());
    let q=json!({"panel":"schedule-run","roster":h.roster_id,"botId":bot,"automationId":rule,
        "sessionId":session,"runId":runs[0].to_string(),"revision":d["automation"]["revision"]});
    (root,h,q)
}

#[test]
fn reservation_is_not_permission_and_cannot_be_retargeted() {
    let (_root,h,q)=fixture();
    let s=Supervisor::offline_fixture(&h).unwrap();
    let run=|q:&Value|execute(&s,q,Path::new("/missing"));
    for (field,v) in [("botId",json!("0".repeat(32))),("sessionId",json!("0".repeat(32))),
        ("revision",json!(2)),("prompt",json!("replace")),("roster",json!("0".repeat(32)))] {
        let mut changed=q.clone();
        changed[field]=v;
        assert!(run(&changed).is_err());
    }
    h.set_team_blocked(true).unwrap();
    assert_eq!(run(&q).unwrap_err().code,"bots_disabled");
    h.set_team_blocked(false).unwrap();
    let bot=q["botId"].as_str().unwrap();
    super::super::apply(&h,bot,"update",&json!({"id":q["automationId"],
        "updates":{"prompt":"Replace prompt"}}),crate::imports::now_ms()).unwrap();
    assert_eq!(run(&q).unwrap_err().code,"stale_revision");
    assert_eq!(h.connection().unwrap().query_row("SELECT count(*) FROM engine_attempts",
        [],|r|r.get::<_,i64>(0)).unwrap(),0);
}

#[test]
fn cancel_before_dispatch_never_starts_an_agent() {
    let (_root,h,q)=fixture();
    let s=Supervisor::offline_fixture(&h).unwrap();
    let bot=q["botId"].as_str().unwrap();
    let canceled=super::super::apply(&h,bot,"cancelRun",&q,crate::imports::now_ms()).unwrap();
    assert_eq!(canceled["run"]["error"],"runCancelled");
    assert_eq!(execute(&s,&q,Path::new("/missing")).unwrap_err().code,"admission_refused");
    assert!(h.chats(bot,Audience::Owner).messages(q["sessionId"].as_str().unwrap()).unwrap().is_empty());
}

#[test]
fn a_reservation_cannot_follow_a_replaced_chat_generation() {
    let (_root,h,q)=fixture();
    let s=Supervisor::offline_fixture(&h).unwrap();
    h.connection().unwrap().execute("UPDATE owner_schedule_runs
        SET snapshot=json_set(snapshot,'$.chatGeneration',2) WHERE run=?",
        [q["runId"].as_str().unwrap()]).unwrap();
    assert_eq!(execute(&s,&q,Path::new("/missing")).unwrap_err().code,"chat_replaced");
}

#[test]
fn uncertain_claim_survives_restart_without_launching_or_accepting_a_different_route() {
    let (root,h,q)=fixture();
    let s=Supervisor::offline_fixture(&h).unwrap();
    let request=Request::parse(&h,&q).unwrap();
    h.lifecycle(|t|{
        let plan=request.plan(t,&s)?;
        request.claim(t,&plan)
    }).unwrap();
    drop(s);
    drop(h);
    let h=crate::open(root.path()).unwrap();
    let retry=|s:&Supervisor|execute(s,&q,Path::new("/missing")).unwrap_err().code;
    assert_eq!(retry(&Supervisor::offline_fixture(&h).unwrap()),"recovery_required");
    assert_eq!(retry(&Supervisor::offline_scenario(&h,"deny").unwrap()),"operation_conflict");
    let count:i64=h.connection().unwrap().query_row("SELECT count(*) FROM engine_attempts",
        [],|r|r.get(0)).unwrap();
    assert_eq!(count,0);
}

#[test]
#[ignore="requires an explicit matched native runner"]
fn approved_schedule_publishes_only_the_verified_chat_settlement_once() {
    let (root,h,q)=fixture();
    let runner=matched_runner::runner();
    let s=Supervisor::offline_fixture(&h).unwrap();
    let session=q["sessionId"].as_str().unwrap();
    let (_,child)=s.launch_chat(&runner,&ipc::owner(q["botId"].as_str().unwrap()),session).unwrap();
    let _live=Runner(child);
    let first=execute(&s,&q,&runner).unwrap();
    assert_eq!(observation::fixture_observation(root.path(),session)["fixture_calls"],1);
    assert_eq!(first["run"]["status"],"completed");
    assert_eq!(first["run"]["revision"],q["revision"]);
    assert_eq!(first["run"]["id"],q["runId"]);
    let messages=h.chats(q["botId"].as_str().unwrap(),Audience::Owner).messages(session).unwrap();
    assert_eq!(messages.len(),1);
    assert_eq!(messages[0].body["sender"],"schedule");
    assert_eq!(ipc::chat::reply(messages[0].result.as_deref().unwrap()).unwrap(),"done");
    drop(s);
    drop(h);
    let h=crate::open(root.path()).unwrap();
    let s=Supervisor::offline_fixture(&h).unwrap();
    assert_eq!(execute(&s,&q,Path::new("/missing")).unwrap(),first);
    let persisted:i64=h.connection().unwrap().query_row("SELECT count(*) FROM engine_intents WHERE session=?",
        [session],|r|r.get(0)).unwrap();
    assert_eq!(persisted,1);
}

#[test]
#[ignore="requires an explicit matched native runner"]
fn cancellation_after_lost_admission_keeps_the_original_chat_reply_without_a_second_turn() {
    let (root,h,q)=fixture();
    let runner=matched_runner::runner();
    let s=Supervisor::offline_fixture(&h).unwrap();
    let session=q["sessionId"].as_str().unwrap();
    let bot=q["botId"].as_str().unwrap();
    let (_,child)=s.launch_chat(&runner,&ipc::owner(bot),session).unwrap();
    let _live=Runner(child);
    LOST_RESPONSE.set(true);
    assert_eq!(execute(&s,&q,&runner).unwrap_err().code,"recovery_required");
    let canceled=super::super::apply(&h,bot,"cancelRun",&q,crate::imports::now_ms()).unwrap();
    assert_eq!(canceled["run"]["error"],"runCancelled");
    drop(s);
    drop(h);
    let h=crate::open(root.path()).unwrap();
    let s=Supervisor::offline_fixture(&h).unwrap();
    let recovered=execute(&s,&q,Path::new("/missing")).unwrap();
    assert_eq!(recovered["run"],canceled["run"]);
    assert_eq!(observation::fixture_observation(root.path(),session)["fixture_calls"],1);
    let messages=h.chats(bot,Audience::Owner).messages(session).unwrap();
    assert_eq!(messages.len(),1);
    assert_eq!(ipc::chat::reply(messages[0].result.as_deref().unwrap()).unwrap(),"done");
}

thread_local! {
    pub(super) static BEFORE_ADMISSION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[test]
#[ignore = "requires a matched native runner"]
fn revocation_after_runner_start_prevents_admission() {
    use crate::ipc::{authority::Approvals, ScheduleAuthority};
    use crate::schedules::ScheduleConsent;
    use waing_host::openai::OpenAi;
    let (_dir,host,q) = fixture();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let client = OpenAi::loopback("gpt-5.4", listener.local_addr().unwrap().port()).unwrap();
    let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let observed = calls.clone();
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if let Ok((mut stream,_)) = listener.accept() {
                observed.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
                let _ = stream.read(&mut [0;8192]);
                let frame = json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"unexpected"}]}]}});
                let _ = write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {frame}\n\n");
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    });
    let field = |name:&str| q[name].as_str().unwrap().to_owned();
    let consent = ScheduleConsent { bot:field("botId"), rule:field("automationId"),
        session:field("sessionId"), revision:q["revision"].as_i64().unwrap(),
        provider:client.route(), model:"gpt-5.4".into() };
    let approvals = Approvals::new(|_|{});
    let grant = approvals.schedule(&host, consent, move || Ok(client.clone())).unwrap();
    let run = field("runId").parse().unwrap();
    let (consent, runtime) = approvals.approved(&host, run).unwrap();
    BEFORE_ADMISSION.set(Some(Box::new(move || drop(grant))));
    let result = host.execute_reserved_owner_schedule(run, &consent, &runtime, &matched_runner::runner());
    assert_eq!(result.unwrap_err().code, "admission_refused");
    server.join().unwrap();
    assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 0);
    let count:i64 = host.connection().unwrap().query_row("SELECT count(*) FROM engine_intents", [], |r| r.get(0)).unwrap();
    assert_eq!(count, 0);
}
