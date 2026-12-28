//! Only a local owner can change definitions. Timestamps, occurrence claims,
//! dispatch proofs and connector identities never come from panel input.
use crate::{Host, Result, fault, schedules::owner, session_adapter::EXECUTOR};
use serde_json::{Value, json};
use std::{sync::{Arc, atomic::{AtomicU64, Ordering}}, thread::JoinHandle};

// A change only invalidates a cached wake time. Each listener still reads
// its own profile and every reservation rechecks the committed opt-in.
static CHANGES: AtomicU64 = AtomicU64::new(0);

pub(super) struct Clock {
    seen: u64,
    #[cfg(test)]
    runner: Option<std::path::PathBuf>,
    next: Option<i64>,
    worker: Option<JoinHandle<Result<Option<i64>>>>,
    authority: Option<Arc<dyn super::ScheduleAuthority>>,
    next_memory: std::time::Instant,
    memory_worker: Option<JoinHandle<()>>,
    #[cfg(feature="google")]
    source_worker:Option<JoinHandle<()>>,
    #[cfg(feature="google")]
    next_source:std::time::Instant,
}

impl Clock {
    pub(super) fn new(host: &Host) -> Self {
        let seen = CHANGES.load(Ordering::Acquire);
        let next = host.owner_schedule_wake().unwrap_or_else(|_| Some(crate::imports::now_ms() + 15_000));
        Self { seen, next, #[cfg(test)] runner:None, worker: None, authority:None, next_memory:std::time::Instant::now(),memory_worker:None,
            #[cfg(feature="google")] source_worker:None,
            #[cfg(feature="google")] next_source:std::time::Instant::now() }
    }

    #[cfg(all(test, feature="google"))]
    pub(super) fn advance_poll_interval(&mut self) {
        self.next_source=std::time::Instant::now();
    }

    pub(super) fn install(&mut self, authority:Arc<dyn super::ScheduleAuthority>) {
        self.authority=Some(authority);
    }

    pub(super) fn poll(&mut self, host: &Arc<Host>) {
        #[cfg(feature="google")]
        if let Some(owner)=self.authority.clone() {
            let due=std::time::Instant::now()>=self.next_source;
            let tick=due.then(||crate::imports::now_ms()/1000);
            if owner.schedule_sources(host,tick) {
                if due { self.next_source=std::time::Instant::now()+std::time::Duration::from_secs(60); }
            } else if let Some(now)=tick && self.source_worker.as_ref().is_none_or(|w|w.is_finished()) {
                if let Some(old)=self.source_worker.take(){let _=old.join();}
                self.next_source=std::time::Instant::now()+std::time::Duration::from_secs(60);
                let host=Arc::clone(host);
                self.source_worker=std::thread::Builder::new().spawn(move ||owner.poll_sources(&host,now)).ok();
            }
        }
        if self.memory_worker.as_ref().is_some_and(|job| job.is_finished()) {
            if let Some(job)=self.memory_worker.take() { let _=job.join(); }
        }
        if self.memory_worker.is_none() && std::time::Instant::now()>=self.next_memory &&
            let Some(authority)=self.authority.clone() {
            self.next_memory=std::time::Instant::now()+std::time::Duration::from_secs(60);
            let host=Arc::clone(host);
            self.memory_worker=std::thread::Builder::new().spawn(move || {
                let now=crate::imports::now_ms();
                if let Some((consent,runtime))=authority.approved_memory(&host,now) {
                    let result=host.execute_background_memory(&consent,&runtime);
                    authority.memory_settled(&consent.operation,result);
                }

            }).ok();
        }
        if let Some(worker) = self.worker.take() {
            if !worker.is_finished() {
                self.worker = Some(worker);
                return;
            }
            self.next = worker.join().ok().and_then(Result::ok)
                .unwrap_or_else(|| Some(crate::imports::now_ms() + 15_000));
        }
        let seen = CHANGES.load(Ordering::Acquire);
        if seen == self.seen && self.next.is_none_or(|at| at > crate::imports::now_ms()) {
            return;
        }
        self.seen = seen;
        // The listener must remain responsive to Stop, pause and other
        // connections even during a large catch-up. At most one pass runs.
        let host = Arc::clone(host);
        let authority=self.authority.clone();
        #[cfg(test)]
        let runner = self.runner.clone();
        self.worker = std::thread::Builder::new().spawn(move || {
            let now = crate::imports::now_ms();
            let next = host.owner_schedule_wake()?;
            if next.is_none_or(|at| at > now) {
                return Ok(next);
            }
            let runs=host.reserve_due_schedules(now)?;
            if let Some(authority)=authority {
                for run in runs {
                    let Some((consent,runtime))=authority.approved(&host,run) else { continue };
                    #[cfg(test)]
                    let path = runner.clone().map_or_else(super::chat::runner, Ok);
                    #[cfg(not(test))]
                    let path = super::chat::runner();
                    let result = path.and_then(|runner|
                        host.execute_reserved_owner_schedule(run,&consent,&runtime,&runner));
                    authority.settled(run,result);
                }
            }
            // Jitter, an unavailable target or a pause can leave a slot due.
            Ok(host.owner_schedule_wake()?.map(|at| if at <= now { now + 15_000 } else { at }))
        }).ok();
        if self.worker.is_none() {
            self.next = Some(crate::imports::now_ms() + 15_000);
        }
    }
}

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_request")
}

fn key(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| s.len() == 32 && s.bytes().all(|b|
        b.is_ascii_digit() || (b'a'..=b'f').contains(&b))).ok_or_else(invalid)
}

/// Only the provider-bound exchange can enter this route. Saving a rule or
/// reserving a run never creates a client or carries an approval forward.
pub(super) fn execute(host:&Host,q:&Value,client:waing_host::openai::OpenAi)->Result<Value> {
    let supervisor=crate::supervisor::Supervisor::openai(host,client.with_max_retries(0))?;
    let data=owner::execution::execute(&supervisor,q,&super::chat::runner()?)?;
    Ok(json!({"panel":"schedule-run","data":data}))
}

pub(super) fn handle(host: &Host, panel: &Value) -> Result<Value> {
    let bot = key(&panel["bot"])?;
    let q = &panel["request"];
    let action = q["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "list" => &["selector", "limit", "cursor"],
        "show" => &["id", "expectedOwner"],
        "create" => &["creationKey", "name", "prompt", "agentId", "bot", "enabled",
            "rrule", "timezone", "dtstart", "missedRunGraceMinutes", "once", "destination", "clock"],
        "update" => &["id", "revision", "updates", "expectedOwner", "destination"],
        "delete" => &["id", "revision", "expectedOwner"],
        "runNow" => &["id", "operationId", "expectedOwner"],
        "runs" => &["automationId", "runId", "limit", "cursor", "expectedOwner"],
        "cancelRun" => &["automationId", "runId", "expectedOwner"],
        _ => return Err(invalid()),
    };
    if q.as_object().ok_or_else(invalid)?.keys().any(|k| k != "action" && !fields.contains(&k.as_str()))
        || q.get("selector").is_some_and(|v| v != &json!({"kind":"self"}))
        || ["expectedOwner", "destination"].iter().any(|k|
            q.get(*k).is_some_and(|v| v != &json!({"selector":{"kind":"self"}})))
        || q.get("revision").is_some_and(|v| !v.as_i64().is_some_and(|n| n > 0))
        || q.get("runId").is_some() && (q.get("automationId").is_none()
            || q.get("limit").is_some() || q.get("cursor").is_some())
    {
        return Err(invalid());
    }
    for k in ["id", "automationId"] {
        if let Some(value) = q.get(k) {
            key(value)?;
        }
    }
    let data = host.with_recovery(&format!("owner-schedules:{bot}"), || {
        let status = host.bot_status(&super::owner(bot))?;
        if !status.enabled && action == "list" {
            return Ok(json!({"automations":[]}));
        }
        if action == "runNow" {
            host.check_bot_start(bot)?;
            if host.configured_bot_launch(bot)?.is_some_and(|l| l.agent != EXECUTOR) {
                return Err(fault("unsupported_agent"));
            }
        }
        owner::apply(host, bot, action, q, crate::imports::now_ms())
    }).map_err(|e| match e.code {
        "invalid_schedule" | "unknown_time_zone" | "invalid_rule" => invalid(),
        _ => e,
    })?;
    if matches!(action, "create" | "update") && data["automation"]["clock"] == true {
        CHANGES.fetch_add(1, Ordering::Release);
    }
    Ok(json!({"panel":"schedules","data":data}))
}

#[cfg(test)]
#[path = "../../tests/support/matched_runner.rs"]
mod matched_runner;

#[cfg(test)]
mod tests {
    use crate::{Host, Result, ipc, session_adapter::EXECUTOR, turns::Audience};
    use serde_json::{Value, json};

    fn bot(h: &Host, name: &str) -> String {
        h.roster_change("local", json!({"action":"bots.create","target":"local",
            "operation_id":format!("create-{name}"),"name":name})).unwrap()
            ["bot"]["id"].as_str().unwrap().into()
    }

    fn call(h: &Host, bot: &str, request: Value) -> Result<Value> {
        let q = json!({"panel":"schedules","roster":h.roster_id,"bot":bot,"request":request});
        ipc::panel(h, &q, None, &ipc::telegram::State::default()).map(|v| v["data"].clone())
    }

    fn daily() -> Value {
        json!({"action":"create","name":"Digest","prompt":"Summarize the day.",
            "creationKey":"digest","timezone":"America/New_York",
            "rrule":"FREQ=DAILY;BYHOUR=2;BYMINUTE=30"})
    }

    #[test]
    fn invalid_memory_routes_cannot_starve_the_next_approved_action() {
        use crate::ipc::{authority::Approvals, ScheduleAuthority};
        use crate::memory::background::Consent;
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let approvals = Approvals::new(|_| panic!("no execution"));
        let mut consent = Consent {
            bot: bot(&host, "Atlas"), rule: "weekly".into(), action: "tidyUp.now".into(),
            operation: "a".repeat(32), revision: 0, provider: " ".into(), model: "demo".into(),
        };
        let invalid = approvals.memory_once(&host, consent.clone(), 10, || panic!("no client"));
        assert!(invalid.is_err());
        consent.provider = "fixture".into();
        let grant = approvals.memory_once(&host, consent.clone(), 11, || panic!("no client")).unwrap();
        assert!(approvals.approved_memory(&host, 10).is_none());
        assert_eq!(approvals.approved_memory(&host, 11).unwrap().0.operation, consent.operation);
        assert!(approvals.approved_memory(&host, 12).is_none());
        drop(grant);
        consent.operation = "b".repeat(32);
        drop(approvals.memory_once(&host, consent, 15, || panic!("revoked")).unwrap());
        assert!(approvals.approved_memory(&host, 16).is_none());
    }

    #[test]
    fn execution_never_inherits_authority_from_the_owner_panel() {
        let root=crate::test_profile();
        let h=crate::open(root.path()).unwrap();
        let a=bot(&h,"Atlas");
        let q=json!({"panel":"schedule-run","roster":h.roster_id,"botId":a});
        let denied=ipc::panel(&h,&q,None,&ipc::telegram::State::default()).unwrap_err();
        assert_eq!(denied.code,"provider_required");
        assert!(call(&h,&a,json!({"action":"execute","approve":true})).is_err());
    }

    #[test]
    fn edit_preserves_due_and_manual_retry_survives_reopen_without_claiming_a_launch() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        let b = bot(&h, "Iris");
        let home = h.chats(&a, Audience::Owner).home(EXECUTOR).unwrap().id;
        let first = call(&h, &a, daily()).unwrap();
        let id = &first["automation"]["id"];
        assert_eq!(call(&h, &a, daily()).unwrap(), first);
        let mut changed = daily();
        changed["prompt"] = json!("Different intent");
        assert_eq!(call(&h, &a, changed).unwrap_err().code, "operation_conflict");
        let show = json!({"action":"show","id":id});
        assert!(call(&h, &b, show.clone()).is_err());
        assert_eq!(call(&h, &b, json!({"action":"list"})).unwrap()["automations"], json!([]));
        let edit = json!({"action":"update","id":id,"revision":1,"updates":{"name":"News"}});
        let renamed = call(&h, &a, edit.clone()).unwrap();
        assert_eq!(renamed["automation"]["nextRunAt"], first["automation"]["nextRunAt"]);
        assert_eq!(call(&h, &a, edit).unwrap_err().code, "stale_revision");
        assert_eq!(call(&h, &a, show.clone()).unwrap()["automation"]["name"], "News");
        let manual = json!({"action":"runNow","id":id,"operationId":"run-1"});
        let run = call(&h, &a, manual.clone()).unwrap();
        assert_eq!(run["run"]["status"], "pending");
        assert_eq!(run["run"]["sessionId"], home);
        drop(h);
        let h = crate::open(dir.path()).unwrap();
        assert!(h.finish_ownerless_runs().unwrap().is_empty());
        assert_eq!(call(&h, &a, manual).unwrap(), run);
        let cancel = json!({"action":"cancelRun","automationId":id,"runId":run["run"]["id"]});
        assert!(call(&h, &b, cancel.clone()).is_err());
        let canceled = call(&h, &a, cancel).unwrap();
        assert_eq!(canceled["run"]["status"], "dispatch_failed");
        assert_eq!(canceled["run"]["error"], "runCancelled");
        let history = json!({"action":"runs","automationId":id});
        assert_eq!(call(&h, &a, history.clone()).unwrap()["runs"], json!([canceled["run"]]));
        assert_eq!(call(&h, &a, json!({"action":"delete","id":id})).unwrap()["deleted"], true);
        assert!(call(&h, &a, show).is_err());
        assert_eq!(call(&h, &a, history).unwrap()["runs"], json!([]));
        assert!(h.next_run(id.as_str().unwrap()).unwrap().is_none());
    }

    #[test]
    fn reject_unsupported_targets_and_never_redirect_an_explicit_chat() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        let chats = h.chats(&a, Audience::Owner);
        let home = chats.home(EXECUTOR).unwrap().id;
        let other = h.chats(&a, Audience::Teammate("alice".into())).home(EXECUTOR).unwrap().id;
        for (field, value) in [
            ("timezone", json!("Not/AZone")), ("rrule", json!("FREQ=YEARLY")),
            ("callerSessionId", json!(home)), ("precheck", json!({"command":"anything"})),
            ("bot", json!({"botId":a,"runsIn":"chat","chat":{"sessionId":other},"resultsTo":"chat"})),
            ("bot", json!({"botId":a,"runsIn":"new","resultsTo":"thread"})),
            ("expectedOwner",json!({"selector":{"kind":"orphan"}})),
        ] {
            let mut request = daily();
            request[field] = value;
            assert!(call(&h, &a, request).is_err(), "{field}");
        }
        let mut request = daily();
        request["bot"] = json!({"botId":a,"runsIn":"chat","chat":{"sessionId":home},"resultsTo":"chat"});
        let saved = call(&h, &a, request).unwrap();
        let id = &saved["automation"]["id"];
        chats.reset(&home, EXECUTOR, None, false).unwrap();
        assert!(call(&h, &a, json!({"action":"runNow","id":id,"operationId":"test"})).is_err());
        assert_eq!(call(&h, &a, json!({"action":"runs"})).unwrap()["runs"], json!([]));
    }

    #[test]
    fn webhook_reservations_fold_only_within_their_owner_and_rule() {
        use crate::schedules::owner::webhook_trigger;
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        let b = bot(&h, "Iris");
        h.chats(&a,Audience::Owner).home(EXECUTOR).unwrap();
        let saved = call(&h,&a,daily()).unwrap();
        let id = saved["automation"]["id"].as_str().unwrap();
        let now = crate::imports::now_ms();
        let trigger = |bot: &str, key: &str, at| h.lifecycle(|t|
            webhook_trigger(t,bot,id,key,Some("subject"),at));
        assert!(trigger(&b,"first",now).is_err());
        let n = trigger(&a,"first",now).unwrap();
        assert_eq!(trigger(&a,"second",now+1).unwrap(),n);
        assert_eq!(trigger(&a,"first",now+2).unwrap(),n);
        assert_eq!(h.history(n).unwrap().0,2);
        call(&h,&a,json!({"action":"update","id":id,"updates":{"enabled":false}})).unwrap();
        assert!(trigger(&a,"third",now+3).is_err());
    }

    #[test]
    fn connector_rules_cannot_replace_or_deliver_an_owner_reservation() {
        use crate::schedules::{Event, Rule, can_owe_reply};
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        h.chats(&a, Audience::Owner).home(EXECUTOR).unwrap();
        let mut request = daily();
        request["clock"] = json!(true);
        let first = call(&h, &a, request).unwrap();
        let id = first["automation"]["id"].as_str().unwrap();
        let at = first["automation"]["nextRunAt"].as_i64().unwrap() + 180_000;
        let rule = Rule { id, schedule:Some("* * * * *"), zone:None, grace:0, enabled:true };
        assert!(h.reload_rules([rule].into_iter(),at).is_err());
        assert!(h.run_due(id,at).is_err());
        assert!(h.run_now(id,"connector",at).is_err());
        assert!(h.admit_event(Event { rule:id, key:"external", subject:None, at },at).is_err());
        let runs = h.reserve_due_schedules(at).unwrap();
        assert_eq!(runs.len(),1);
        assert!(!h.lifecycle(|t| can_owe_reply(t,runs[0])).unwrap());
        assert!(h.finish_history(runs[0],None).is_err());
        assert_eq!(h.dispatch_result(runs[0]).unwrap().0,"running");
    }


    #[test]
    #[ignore = "requires the matched native runner and a private loopback fixture"]
    fn approved_clock_runs_once_without_manual_dispatch() {
        use crate::ipc::{authority::{Approvals, Completion}, ScheduleAuthority};
        use crate::schedules::ScheduleConsent;
        use std::{io::{BufRead, BufReader, Read, Write}, net::TcpListener, sync::{Arc, mpsc},
            time::{Duration, Instant}};
        use waing_host::openai::OpenAi;
        let dir = crate::test_profile();
        let host = Arc::new(crate::open(dir.path()).unwrap());
        let bot = bot(&host, "Atlas");
        let home = host.chats(&bot, Audience::Owner).home(EXECUTOR).unwrap();
        let rule = call(&host, &bot, json!({"action":"create","name":"Once","prompt":"Check totals",
            "clock":true,"once":{"by":crate::imports::now_ms()+250}})).unwrap()["automation"].clone();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let client = OpenAi::loopback("gpt-5.4",port).unwrap();
        let (tx, rx) = mpsc::channel();
        let approvals = Arc::new(Approvals::new(move |completion| {
            if let Completion::Schedule(_, result) = completion { let _ = tx.send(result); }
        }));
        let grant = approvals.schedule(&host, ScheduleConsent {
            bot:bot.clone(), rule:rule["id"].as_str().unwrap().to_owned(),
            revision:rule["revision"].as_i64().unwrap(), session:home.id.clone(),
            provider:client.route(), model:"gpt-5.4".into(),
        }, move || Ok(client.clone())).unwrap();
        let mut clock = super::Clock::new(&host);
        clock.runner = Some(super::matched_runner::runner());
        clock.install(approvals.clone());
        assert_eq!(approvals.grants(), 1);
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let mut calls = 0;
        loop {
            clock.poll(&host);
            if let Ok((mut socket,_)) = listener.accept() {
                socket.set_nonblocking(false).unwrap();
                socket.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                let mut input = BufReader::new(&socket);
                let length = input.by_ref().lines().map(|line| line.unwrap()).take_while(|line| !line.is_empty())
                    .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length: ")?.parse::<usize>().ok()).unwrap();
                let mut bytes = vec![0;length];
                input.read_exact(&mut bytes).unwrap();
                assert!(String::from_utf8(bytes).unwrap().contains("Check totals"));
                let frame = json!({"type":"response.completed","response":{"status":"completed",
                    "output":[{"type":"message","content":[{"type":"output_text","text":"checked"}]}]}});
                write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {frame}\n\n").unwrap();
                calls += 1;
            }
            if let Ok(result) = rx.try_recv() {
                assert_eq!(result.unwrap()["run"]["status"], "completed");
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(calls, 1);
        drop(grant);
        assert_eq!(approvals.grants(), 0);
        assert_eq!(host.chats(&bot,Audience::Owner).messages(&home.id).unwrap().len(),1);
        assert!(host.reserve_due_schedules(crate::imports::now_ms()+60_000).unwrap().is_empty());
    }

    #[test]
    fn the_owner_clock_requires_explicit_opt_in_and_pause_survives_restart() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        h.chats(&a, Audience::Owner).home(EXECUTOR).unwrap();
        assert_eq!(h.owner_schedule_wake().unwrap(), None);
        let saved = call(&h, &a, daily()).unwrap();
        let id = &saved["automation"]["id"];
        let at = saved["automation"]["nextRunAt"].as_i64().unwrap();
        assert_eq!(h.owner_schedule_wake().unwrap(), None);
        assert!(h.reserve_due_schedules(at + 180_000).unwrap().is_empty());
        let update = |changes: Value| json!({"action":"update","id":id,"updates":changes});
        call(&h, &a, update(json!({"clock":true}))).unwrap();
        assert_eq!(h.owner_schedule_wake().unwrap(), Some(at));
        call(&h, &a, update(json!({"enabled":false}))).unwrap();
        drop(h);
        let h = crate::open(dir.path()).unwrap();
        assert_eq!(h.owner_schedule_wake().unwrap(), None);
        assert!(h.reserve_due_schedules(at + 180_000).unwrap().is_empty());
        let resumed = call(&h, &a, update(json!({"enabled":true}))).unwrap();
        let next = resumed["automation"]["nextRunAt"].as_i64().unwrap();
        assert_eq!(h.reserve_due_schedules(next + 180_000).unwrap().len(), 1);
        call(&h, &a, update(json!({"clock":false}))).unwrap();
        assert_eq!(h.owner_schedule_wake().unwrap(), None);
    }

    #[test]
    fn pending_slots_deduplicate_after_sleep_and_once_deadlines_are_not_spent_by_manual_runs() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let a = bot(&h, "Atlas");
        h.chats(&a, Audience::Owner).home(EXECUTOR).unwrap();
        let mut request = daily();
        request["rrule"] = json!("* * * * *");
        request["clock"] = json!(true);
        let first = call(&h, &a, request).unwrap();
        let id = &first["automation"]["id"];
        let at = first["automation"]["nextRunAt"].as_i64().unwrap() + 10 * 60_000;
        let wait = call(&h, &a, json!({"action":"create","name":"Once","prompt":"Remind me",
            "once":{"by":at},"clock":true})).unwrap();
        let once = &wait["automation"]["id"];
        call(&h, &a, json!({"action":"runNow","id":once,"operationId":"preview"})).unwrap();
        assert_eq!(h.reserve_due_schedules(at).unwrap().len(), 2);
        assert!(h.reserve_due_schedules(at).unwrap().is_empty());
        let page = call(&h, &a, json!({"action":"runs","automationId":id})).unwrap();
        assert_eq!(page["runs"].as_array().unwrap().len(), 1);
        assert_eq!(page["runs"][0]["scheduledFor"], at);
        let page = call(&h, &a, json!({"action":"runs","automationId":once,"limit":1})).unwrap();
        assert_eq!(page["runs"][0]["trigger"], "scheduled");
        let more = call(&h, &a, json!({"action":"runs","automationId":once,
            "cursor":page["nextCursor"]})).unwrap();
        assert_eq!(more["runs"][0]["trigger"], "manual");
        assert_eq!(call(&h, &a, json!({"action":"list"})).unwrap()["automations"].as_array().unwrap().len(), 1);
    }
}
