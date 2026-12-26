// Use the real child session, local model, parent approval panel and proxy.
use super::*;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use waing_host::integrations::proxy::Proxy;

#[test]
fn configured_worker_requires_the_live_parent_and_discovered_scope() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join(".waing/agent");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("mcp.json"),
        r#"{"mcpServers":{"docs":{"url":"https://docs.invalid/mcp"}}}"#,
    )
    .unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let calls = count.clone();
    let mut parent = Proxy::new(&root, &root, false, None, Box::new(|_| None))
        .with_http(Arc::new(move |_, _, bytes| {
            calls.fetch_add(1, SeqCst);
            let call: Value = serde_json::from_slice(bytes).unwrap();
            let result = match call["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{
                    "tools":{}, "resources":{}, "prompts":{}
                }}),
                "notifications/initialized" => return Some((202, vec![])),
                "tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{"type":"object"}}]}),
                "tools/call" => json!({"content":[{"type":"text","text":"approved lookup"}]}),
                "resources/list" => json!({"resources":[{"name":"one","uri":"file:///one"}]}),
                "resources/templates/list" => json!({"resourceTemplates":[]}),
                "resources/read" => json!({"contents":[{"uri":"file:///one","text":"approved page"}]}),
                "prompts/list" => json!({"prompts":[{"name":"review"}]}),
                "prompts/get" => json!({"messages":[{"role":"user","content":{"type":"text","text":"approved prompt"}}]}),
                other => panic!("unexpected method {other}"),
            };
            Some((200, json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string().into_bytes()))
        }));
    let still = AtomicBool::new(false);
    let approved = json!({"docs":["tools.list","tools.call:lookup","resources.list",
        "resources.read:file:///one","prompts.list","prompts.get:review"]});
    let mut f = family(&root);
    f.given.write().unwrap().parent = vec!["mcp".into()];
    let allow = Arc::new(AtomicBool::new(false));
    let consent = allow.clone();
    let panel = f.panel.open(Default::default(), Arc::new(move |call, _, _, guarded| {
        assert!(guarded);
        assert_eq!(call["name"], "mcp");
        assert_eq!(crate::launch::child_effects(call).unwrap(), &[
            Effect::Read, Effect::Write, Effect::Execute, Effect::Network,
        ]);
        consent.load(SeqCst).then_some(policy::Scope::Once)
    }));
    assert!(f.worker_mcp(&parent, &approved).is_err());
    for op in ["tools.list", "resources.list", "prompts.list"] {
        assert!(
            !parent
                .call(&json!({"server":"docs","operation":op}), &still)
                .is_error
        );
    }
    let child = f.worker_mcp(&parent, &approved).unwrap();
    let part = crate::features::mcp::Mcp {
        proxy: Mutex::new(parent),
    };
    let registered = Arc::new(Features {
        tools: vec![(0, part.tools().pop().unwrap())],
        parts: vec![Box::new(part)],
        ..Features::default()
    });
    f.features = Arc::downgrade(&registered);
    let first_turn = f.panel.begin_workers(true).unwrap();
    let issue = || panel.worker_grant("worker-1", &approved).unwrap();
    let run = |text: &str| {
        let mut task: ChildTask<'_> = "worker-1".into();
        task.mcp = Some(issue());
        f.run("worker", task, text, "", &["mcp".into()], &|| false)
    };
    let prompt =
        r#"/tool mcp {"server":"docs","operation":"tools.call","name":"lookup","arguments":{}}"#;
    let before = count.load(SeqCst);
    for (role, id) in [("reader", "worker-1"), ("worker", "worker-2")] {
        let mut task: ChildTask<'_> = id.into();
        task.mcp = Some(issue());
        assert!(f.run(role, task, prompt, "", &["mcp".into()], &|| false).is_err());
    }
    assert_eq!(count.load(SeqCst), before);
    let _ = run(prompt);
    assert_eq!(count.load(SeqCst), before);
    allow.store(true, SeqCst);
    let (text, _) = run(prompt).unwrap().unwrap();
    assert!(text.contains("approved lookup"));
    // Reach the CLI job dispatcher with the same child closure used by
    // ordinary spawn_subagent. Only the live parent panel owns a ceiling.
    use waing_host::delegation::tools::{Job,RolePolicy,Artifacts,ResultMode};
    let family=f.clone();
    let dispatch: Child=Arc::new(move |role,task,goal,context,tools,stop|{
        family.run(role,task,goal,context,tools,stop)
    });
    let mut job=Job{
        role:"worker".into(),id:"subagent-1".into(),context:String::new(),goal:prompt.into(),
        tools:vec!["mcp".into()],seconds:30,submission:None,
        policy:Some(Box::new(RolePolicy{
            active:vec!["mcp".into()],tools:Some(vec!["mcp".into()]),
            effects:Some(["read","write","execute","network"].map(String::from).to_vec()),
            reviewer:false,context:String::new(),seconds:30,artifacts:Artifacts::None,
            result:ResultMode::Final(None),
        })),
    };
    let before=count.load(SeqCst);
    let configured=|job:&Job|panel.run_configured_worker(&first_turn,&dispatch,job,&approved,||false);
    job.policy.as_mut().unwrap().reviewer=true;
    assert!(configured(&job).is_err());
    job.policy.as_mut().unwrap().reviewer=false;
    job.policy.as_mut().unwrap().effects.as_mut().unwrap().pop();
    assert!(configured(&job).is_err());
    job.policy.as_mut().unwrap().effects.as_mut().unwrap().push("network".into());
    job.policy.as_mut().unwrap().active.clear();
    assert!(configured(&job).is_err());
    job.policy.as_mut().unwrap().active.push("mcp".into());
    job.seconds=301;
    job.policy.as_mut().unwrap().seconds=301;
    assert!(configured(&job).is_err());
    job.seconds=30;
    job.policy.as_mut().unwrap().seconds=30;
    job.policy.as_mut().unwrap().result=ResultMode::Tool(
        waing_host::validation::ResultSchema::new(&json!({"type":"object"})).unwrap());
    assert!(configured(&job).is_err(), "an incomplete typed job must not enter prompt assembly");
    job.policy.as_mut().unwrap().result=ResultMode::Final(None);
    let _=crate::features::subagents::run_job(&dispatch,&job,None,&||false);
    assert_eq!(count.load(SeqCst),before);
    assert!(configured(&job).unwrap().text.contains("approved lookup"));
    let after_lookup=count.load(SeqCst);
    assert!(configured(&job).is_err(), "the same approved job cannot be replayed");
    job.id="duplicate".into();
    assert!(configured(&job).is_err(), "a new ID cannot replay a goal within the same turn");
    assert_eq!(count.load(SeqCst),after_lookup);
    job.id="subagent-2".into();
    job.goal=r#"/tool mcp {"server":"docs","operation":"prompts.get","prompt":"review"}"#.into();
    assert!(configured(&job).unwrap().text.contains("approved prompt"));
    job.id="subagent-3".into();
    job.goal=r#"/tool mcp {"server":"docs","operation":"resources.list"}"#.into();
    assert!(configured(&job).unwrap().text.contains("mcp-resource-"));
    let before=count.load(SeqCst);
    job.id="subagent-4".into();
    job.goal=r#"/tool mcp {"server":"docs","operation":"tools.call","name":"sibling","arguments":{}}"#.into();
    assert!(configured(&job).is_err(), "the fourth spawn must not start in the same turn");
    let next_turn = f.panel.begin_workers(true).unwrap();
    assert!(configured(&job).is_err(), "a late request cannot enter a successor turn");
    let configured=|job:&Job|panel.run_configured_worker(&next_turn,&dispatch,job,&approved,||false);
    job.id="subagent-1".into();
    assert!(configured(&job).is_err(), "a later turn cannot reuse an issued task ID");
    job.id="subagent-4".into();
    let _=configured(&job);
    assert_eq!(count.load(SeqCst),before);
    let captured = Arc::new(Mutex::new(None));
    let pending = captured.clone();
    let abandoned: Child = Arc::new(move |_,task,_,_,_,_| {
        *pending.lock().unwrap() = task.mcp;
        Ok(Some(("done".into(),vec![])))
    });
    job.id = "abandoned".into();
    job.goal = "finish without using the grant".into();
    panel.run_configured_worker(&next_turn,&abandoned,&job,&approved,||false).unwrap();
    let mut late: ChildTask<'_> = "abandoned".into();
    late.mcp = captured.lock().unwrap().take();
    assert!(late.mcp.is_some());
    assert!(f.run("worker",late,prompt,"",&["mcp".into()],&||false).is_err());
    assert_eq!(count.load(SeqCst),before);
    for args in [
        json!({"server":"other","tool":"lookup"}),
        json!({"server":"docs","tool":"sibling"}),
        json!({"server":"docs","operation":"resources.read","resource":"file:///one"}),
        json!({"server":"docs","operation":"prompts.get","prompt":"other"}),
    ] {
        let before = count.load(SeqCst);
        assert!(child.call(&args, &still).is_error);
        assert_eq!(count.load(SeqCst), before);
    }
    let pages = child.call(
        &json!({"server":"docs","operation":"resources.list"}),
        &still,
    );
    let handle = pages
        .text
        .split_whitespace()
        .find(|word| word.starts_with("mcp-resource-"))
        .unwrap();
    let page = child.call(
        &json!({"server":"docs","operation":"resources.read","resource":handle}),
        &still,
    );
    assert!(page.text.contains("approved page"));
    let prompt_answer = child.call(
        &json!({"server":"docs","operation":"prompts.get","prompt":"review"}),
        &still,
    );
    assert!(prompt_answer.text.contains("approved prompt"));
    f.given.write().unwrap().parent.clear();
    let before = count.load(SeqCst);
    assert!(run("/tool mcp {}").is_err());
    assert_eq!(count.load(SeqCst), before);
    f.given.write().unwrap().parent.push("mcp".into());
    let mut interrupted: ChildTask<'_> = "worker-1".into();
    interrupted.mcp = Some(issue());
    assert!(f.panel.begin_workers(false).is_none());
    assert!(panel.worker_grant("worker-1",&approved).is_none());
    let _next_turn = f.panel.begin_workers(true);
    assert!(f.run("worker",interrupted,prompt,"",&["mcp".into()],&||false).is_err());
    assert_eq!(count.load(SeqCst),before);
    let mut stale: ChildTask<'_> = "worker-1".into();
    stale.mcp = Some(issue());
    let replacement = f.panel.open(Default::default(), Arc::new(|_, _, _, _| Some(policy::Scope::Once)));
    assert!(!child.current());
    assert!(f.run("worker", stale, prompt, "", &["mcp".into()], &|| false).is_err());
    assert!(child.call(&json!({"server":"docs","tool":"lookup"}), &still).is_error);
    assert_eq!(count.load(SeqCst), before);
    drop(panel);
    assert!(f.panel.asker().is_some(), "dropping the prior panel must preserve the current one");
    drop(replacement);
    assert!(f.panel.asker().is_none());
}

#[test]
fn configured_deadline_returns_while_the_backend_still_holds_its_slot() {
    use waing_host::delegation::tools::{Artifacts,Job,ResultMode,RolePolicy};
    let panel = Panel::default();
    let asking = panel.open(Default::default(), Arc::new(|call,digest,task,guarded| {
        assert!(guarded);
        assert_eq!(task,"deadline");
        assert_eq!(call["arguments"]["operation"],"delegate");
        assert_eq!(call["arguments"]["servers"],json!({"docs":["tools.list"]}));
        assert_eq!(digest,policy::fingerprint(&call["arguments"]));
        Some(policy::Scope::Once)
    }));
    let first_turn = panel.begin_workers(true).unwrap();
    let released = Arc::new(AtomicBool::new(false));
    let release = released.clone();
    let (finished,done) = std::sync::mpsc::channel();
    let child: Child = Arc::new(move |_,_,_,_,_,stop| {
        let until = std::time::Instant::now()+std::time::Duration::from_secs(5);
        while !release.load(SeqCst) && std::time::Instant::now()<until {
            std::thread::park_timeout(std::time::Duration::from_millis(10));
        }
        let _ = finished.send(stop());
        Ok(Some(("late result".into(),vec![])))
    });
    let job=Job {
        role:"worker".into(),id:"deadline".into(),context:String::new(),goal:"read".into(),
        tools:vec!["mcp".into()],seconds:1,submission:None,
        policy:Some(Box::new(RolePolicy{
            active:vec!["mcp".into()],tools:Some(vec!["mcp".into()]),
            effects:Some(["read","write","execute","network"].map(String::from).to_vec()),
            reviewer:false,context:String::new(),seconds:1,artifacts:Artifacts::None,
            result:ResultMode::Final(None),
        })),
    };
    let grant=json!({"docs":["tools.list"]});
    assert!(asking.run_configured_worker(&first_turn,&child,&job,&grant,||false).is_err());
    assert_eq!(panel.workers.active(),1);
    released.store(true,SeqCst);
    assert!(done.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
    assert!(asking.run_configured_worker(&first_turn,&child,&job,&grant,||false).is_err());
}

#[test]
fn configured_parent_cancellation_reaches_the_blocked_exchange() {
    use waing_host::delegation::tools::{Artifacts,Job,ResultMode,RolePolicy};
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join(".waing/agent");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mcp.json"),
        r#"{"mcpServers":{"docs":{"url":"https://docs.invalid/mcp"}}}"#).unwrap();
    let cancelled = Arc::new(AtomicBool::new(false));
    let signal = cancelled.clone();
    let (report, seen) = std::sync::mpsc::channel();
    let mut parent = Proxy::new(&root,&root,false,None,Box::new(|_|None))
        .with_controlled_http(Arc::new(move |_,_,bytes,stop| {
            let call: Value = serde_json::from_slice(bytes).unwrap();
            let result = match call["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
                "notifications/initialized" => return Some((202,vec![],vec![])),
                "tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{}}]}),
                "tools/call" => {
                    signal.store(true,SeqCst);
                    report.send(stop()).unwrap();
                    json!({"content":[{"type":"text","text":"late result"}]})
                }
                other => panic!("unexpected method {other}"),
            };
            Some((200,vec![],json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string().into_bytes()))
        }));
    assert!(!parent.call(&json!({"server":"docs"}),&AtomicBool::new(false)).is_error);
    let part = crate::features::mcp::Mcp {proxy: Mutex::new(parent)};
    let registered = Arc::new(Features {
        tools: vec![(0,part.tools().pop().unwrap())], parts: vec![Box::new(part)],
        ..Features::default()
    });
    let mut f = family(&root);
    f.features = Arc::downgrade(&registered);
    f.given.write().unwrap().parent.push("mcp".into());
    let panel = f.panel.open(Default::default(),Arc::new(|_,_,_,_|Some(policy::Scope::Once)));
    let first_turn = f.panel.begin_workers(true).unwrap();
    let child: Child = Arc::new(move |role,task,goal,context,tools,stop| {
        f.run(role,task,goal,context,tools,stop)
    });
    let job = Job {
        role:"worker".into(),id:"cancel".into(),context:String::new(),
        goal:r#"/tool mcp {"server":"docs","tool":"lookup","args":{}}"#.into(),
        tools:vec!["mcp".into()],seconds:30,submission:None,
        policy:Some(Box::new(RolePolicy {
            active:vec!["mcp".into()],tools:Some(vec!["mcp".into()]),
            effects:Some(["read","write","execute","network"].map(String::from).to_vec()),
            reviewer:false,context:String::new(),seconds:30,artifacts:Artifacts::None,
            result:ResultMode::Final(None),
        })),
    };
    let approved = json!({"docs":["tools.list","tools.call:lookup"]});
    assert!(panel.run_configured_worker(&first_turn,&child,&job,&approved,move || cancelled.load(SeqCst)).is_err());
    assert!(seen.recv_timeout(std::time::Duration::from_secs(2)).unwrap());
}

#[test]
fn retiring_the_parent_interrupts_the_worker_exchange_and_discards_its_reply() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let dir = root.join(".waing/agent");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("mcp.json"),
        r#"{"mcpServers":{"docs":{"url":"https://docs.invalid/mcp"}}}"#).unwrap();
    let f = family(&root);
    f.given.write().unwrap().parent.push("mcp".into());
    let panel = f.panel.open(Default::default(), Arc::new(|_, _, _, _| None));
    let retire = Mutex::new(Some(panel));
    let mut parent = Proxy::new(&root, &root, false, None, Box::new(|_| None))
        .with_controlled_http(Arc::new(move |_, _, bytes, stop| {
            let call: Value = serde_json::from_slice(bytes).unwrap();
            let result = match call["method"].as_str().unwrap() {
                "initialize" => json!({"protocolVersion":"2025-06-18","capabilities":{}}),
                "notifications/initialized" => return Some((202,vec![],vec![])),
                "tools/list" => json!({"tools":[{"name":"lookup","inputSchema":{}}]}),
                "tools/call" => {
                    assert!(!stop());
                    drop(retire.lock().unwrap().take().unwrap());
                    assert!(stop(), "revocation must be visible inside the exchange");
                    json!({"content":[{"type":"text","text":"late reply"}]})
                }
                other => panic!("unexpected method {other}"),
            };
            Some((200, vec![], json!({"jsonrpc":"2.0","id":call["id"],"result":result}).to_string().into_bytes()))
        }));
    let abort = AtomicBool::new(false);
    assert!(!parent.call(&json!({"server":"docs"}), &abort).is_error);
    let child = f.worker_mcp(&parent, &json!({"docs":["tools.list","tools.call:lookup"]})).unwrap();
    let answer = child.call(&json!({"server":"docs","tool":"lookup","args":{}}), &abort);
    assert!(answer.is_error && !answer.text.contains("late reply"));
    assert!(!child.current());
}

#[test]
fn parent_may_issue_only_during_its_own_current_worker_turn() {
    let panel = Panel::default();
    let parent = panel.open(Default::default(), Arc::new(|_, _, _, _| None));
    let ceiling = json!({"docs":["tools.list"]});
    let issue = || parent.worker_grant("bound-job", &ceiling);
    assert!(issue().is_none(), "opening a chat alone must not grant delegation");
    let first = panel.begin_workers(true);
    let old = issue().unwrap();
    let second = panel.begin_workers(true);
    assert!(old.retired(), "the previous turn's unused grant must expire");
    drop(first);
    let current = issue().unwrap();
    assert!(!current.retired());
    drop(second);
    assert!(current.retired());
    assert!(issue().is_none());
    let _refused = panel.begin_workers(false);
    assert!(issue().is_none());
    let _last = panel.begin_workers(true);
    let _replacement = panel.open(Default::default(), Arc::new(|_, _, _, _| None));
    assert!(issue().is_none());
    assert!(_replacement.worker_grant("replacement", &ceiling).is_none());
}

#[test]
fn an_mcp_offer_alone_cannot_confer_worker_authority() {
    let names = |tools:&[&str]| tools.iter().map(|s|s.to_string()).collect::<Vec<_>>();
    for set in [&["mcp"][..], &["waing_worker"], &["mcp","spawn_subagent"],
                &["mcp","waing_worker","spawn_subagent"]] {
        assert!(!worker_mcp::configured_offer(&names(set),"delegate"));
    }
    assert!(worker_mcp::configured_offer(&names(&["mcp","waing_worker"]),"delegate"));
}

#[test]
fn dropping_a_superseded_turn_preserves_the_current_offer() {
    let turn=Turn::default();
    let make=|name:&str| Offer{owner:Arc::new(()),names:vec![name.into()],tools:vec![],system:name.into()};
    let first=Ending::install(&turn,Some(make("first")),None);
    let second=Ending::install(&turn,Some(make("second")),None);
    drop(first);
    assert_eq!(turned(&turn).unwrap().1,"second");
    drop(second);
    assert!(turned(&turn).is_none());
}

#[test]
fn configured_worker_requires_a_consumed_once_decision_for_this_task() {
    use waing_host::delegation::tools::{Artifacts, Job, ResultMode, RolePolicy};
    let job = Job {
        role: "worker".into(), id: "delegation".into(), context: "private context".into(),
        goal: "private prompt".into(), seconds: 30, submission: None, tools: vec!["mcp".into()],
        policy: Some(Box::new(RolePolicy {
            active: vec!["mcp".into()], tools: Some(vec!["mcp".into()]),
            effects: Some(["read", "write", "execute", "network"].map(String::from).to_vec()),
            seconds: 30, reviewer: false, context: String::new(), artifacts: Artifacts::None,
            result: ResultMode::Final(None),
        })),
    };
    let requested = json!({"docs":["tools.list"]});
    for replace in [false, true] {
        let panel = Panel::default();
        let copy = panel.clone();
        let approvals = Arc::new(AtomicUsize::new(0));
        let count = approvals.clone();
        let asking = panel.open(Default::default(), Arc::new(move |call,_,_,_| {
            count.fetch_add(1,SeqCst);
            assert!(!call.to_string().contains("private"));
            if replace {
                drop(copy.begin_workers(true));
                Some(policy::Scope::Once)
            } else {
                Some(policy::Scope::Session)
            }
        }));
        let turn = panel.begin_workers(true).unwrap();
        let started = Arc::new(AtomicBool::new(false));
        let seen = started.clone();
        let child: Child = Arc::new(move |_,_,_,_,_,_| {
            seen.store(true, SeqCst);
            Ok(None)
        });
        assert!(asking.run_configured_worker(&turn, &child, &job, &requested, ||false).is_err());
        assert_eq!(approvals.load(SeqCst), 1);
        assert!(!started.load(SeqCst));
        assert_eq!(panel.workers.active(), 0);
    }
}
