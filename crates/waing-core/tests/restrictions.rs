use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use waing_core::{
    constraints::*,
    r#loop::{Response, ToolResult},
    runtime::{Call, Driver, LocalModel, Model, NextTurn, Tools},
    *,
};

fn key() -> SessionKey {
    SessionKey {
        id: SessionId::new("chat").unwrap(),
        generation: 1,
    }
}
fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 7,
        required: vec![],
    }
}
fn scope(profile: &str) -> Scope {
    Scope {
        session: key(),
        principal: "owner".into(),
        policy_revision: 7,
        account: "work".into(),
        bot: format!("bot-{profile}"),
        profile: profile.into(),
        branch: "main".into(),
        task: "release".into(),
    }
}
fn snapshot(scope: &Scope) -> Snapshot {
    Snapshot {
        scope: scope.clone(),
        now: 10,
        rules: vec![Restriction {
            id: "hold".into(),
            version: 2,
            source: "confirmed-1".into(),
            effective: 5,
            expires: Some(20),
            instruction: "Do not publish until approved".into(),
            denied_tools: vec!["publish".into()],
        }],
    }
}
fn request(id: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: "/tool publish {}".into(),
            images: vec![],
        },
    }
}
#[derive(Default)]
struct Host {
    approvals: AtomicUsize,
    effects: AtomicUsize,
    sends: AtomicUsize,
    after_cut: AtomicBool,
}
impl Tools for Host {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        self.approvals.fetch_add(1, SeqCst);
        Ok(())
    }
    fn execute(&self, call: &Value, _: &AtomicBool) -> ToolResult {
        self.effects.fetch_add(1, SeqCst);
        ToolResult::Success {
            text: if call["name"] == "check" {
                "op-17 failed the parser test".into()
            } else {
                "sent".into()
            },
            terminate: false,
        }
    }
}
impl Model for Host {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        panic!("unprotected model send")
    }
    fn stream_constrained(&self, call: Call<'_>, instructions: &str) -> Response {
        self.sends.fetch_add(1, SeqCst);
        if self.after_cut.load(SeqCst) {
            assert!(
                call.history
                    .iter()
                    .all(|m| !m.text().contains("op-17") && !m.text().contains("/tool check")),
                "old transcript restored"
            );
            assert!(call.history[0].text().contains("Historical Task Snapshot"));
        }
        assert!(instructions.contains("Do not publish until approved"));
        assert!(
            !call
                .history
                .iter()
                .any(|m| m.text().contains("Do not publish until approved"))
        );
        LocalModel.stream(call)
    }
}
fn terminal(session: &Session, id: &str) -> String {
    let OperationState::Terminal { result, .. } = session
        .automation_handle()
        .lookup(OperationId::new(id).unwrap())
        .unwrap()
    else {
        panic!("expected settlement")
    };
    result
}

#[cfg(unix)]
#[test]
fn policy_survives_omitted_summary_restart_and_model_switch_in_both_profiles() {
    for profile in ["personal", "coding"] {
        let dir = tempfile::tempdir().unwrap();
        let binding = scope(profile);
        let host = Host::default();
        let next = Host::default();
        let reads = AtomicUsize::new(0);
        let path = dir.path().join("chat.jsonl");
        let first_host = Host::default();
        {
            let sdk = Sdk::persistent(dir.path(), config()).unwrap();
            let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
            record_decision(&sdk, &session, &snapshot(&binding), 1, true);
            let load = |_: Boundary<'_>| session.confirmed_snapshot(snapshot(&binding), 1);
            let mut previous = Driver::new(&first_host, &first_host);
            previous.constraints = Some(Binding {
                scope: &binding,
                load: &load,
                reserved_tokens: 256,
            });
            session
                .run(
                    &previous,
                    TurnRequest {
                        operation: OperationId::new("op-17").unwrap(),
                        turn: Turn::Prompt {
                            text: format!("/tool check {}", json!({"padding":"a".repeat(8000)})),
                            images: vec![],
                        },
                    },
                )
                .unwrap();
            let trace: Value = serde_json::from_str(&terminal(&session, "op-17")).unwrap();
            let transcript: Vec<Message> =
                serde_json::from_value(trace["transcript"].clone()).unwrap();
            assert_eq!(first_host.effects.load(SeqCst), 1);
            save_cut(&path, &transcript);
        }
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let session = sdk.local_session(SessionSpec::Resume(key())).unwrap();
        let chat = sessions::Session::read(&path).unwrap();
        let history = chat.history().unwrap();
        assert_eq!(history.len(), 1);
        assert!(!json!(history).to_string().contains("op-17"));
        let source = evidence::Scope {
            principal: &binding.principal,
            account: &binding.account,
            bot: &binding.bot,
            profile,
            session: "chat",
            head: chat.leaf.as_deref().unwrap(),
        };
        let found = session
            .evidence(
                &chat,
                &binding,
                source.head,
                evidence::Query::Operation("op-17"),
                evidence::Budget {
                    count: 1,
                    bytes: 200,
                    remaining_tokens: 150,
                    scan: 8,
                },
                |scope, _| {
                    scope == &source && session.confirmed_snapshot(snapshot(&binding), 1).is_ok()
                },
            )
            .unwrap();
        assert_eq!(found[0].text, "op-17 failed the parser test");
        let bytes = std::fs::read(&path).unwrap();
        let before = terminal(&session, "op-17");
        assert!(session.reconcile_deep(&chat, &binding, "stale").is_err());
        let head = chat.leaf.as_deref().unwrap();
        let mut other = binding.clone();
        other.session.generation += 1;
        assert!(session.reconcile_deep(&chat, &other, head).is_err());
        for field in [
            "handoffTokens",
            "modifiedFiles",
            "repairCount",
            "tokensBefore",
            "result",
        ] {
            let altered = dir.path().join(format!("{field}.jsonl"));
            let mut rows: Vec<Value> = std::str::from_utf8(&bytes)
                .unwrap()
                .lines()
                .map(|s| serde_json::from_str(s).unwrap())
                .collect();
            let cut = rows.last_mut().unwrap();
            match field {
                "result" => {
                    let row = rows
                        .iter_mut()
                        .find(|row| row["message"]["role"] == "toolResult")
                        .unwrap();
                    row["message"]["content"][0]["text"] = json!("op-17 passed the parser test");
                }
                "modifiedFiles" => cut["details"][field] = json!(["invented"]),
                "tokensBefore" => cut[field] = json!(1),
                _ => cut["details"][field] = json!(9999),
            }
            std::fs::write(
                &altered,
                rows.iter()
                    .map(|row| format!("{row}\n"))
                    .collect::<String>(),
            )
            .unwrap();
            let changed = sessions::Session::read(&altered).unwrap();
            assert!(
                session.reconcile_deep(&changed, &binding, head).is_err(),
                "{field}"
            );
        }
        assert_eq!(session.reconcile_deep(&chat, &binding, head), Ok(true));
        assert_eq!(session.reconcile_deep(&chat, &binding, head), Ok(false));
        drop(session);
        drop(sdk);
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let session = sdk.local_session(SessionSpec::Resume(key())).unwrap();
        let load = |_: Boundary<'_>| {
            reads.fetch_add(1, SeqCst);
            session.confirmed_snapshot(snapshot(&binding), 1)
        };
        assert_eq!(session.reconcile_deep(&chat, &binding, head), Ok(false));
        assert_eq!(terminal(&session, "op-17"), before);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        let mut driver = Driver::new(&host, &host);
        driver.constraints = Some(Binding {
            scope: &binding,
            load: &load,
            reserved_tokens: 256,
        });
        assert!(terminal(&session, "op-17").contains("failed the parser test"));
        host.after_cut.store(true, SeqCst);
        next.after_cut.store(true, SeqCst);
        driver.history = history;
        let select = |_: &[Message]| {
            Some(NextTurn {
                model: Some(&next),
                ..Default::default()
            })
        };
        driver.prepare_next_turn = Some(&select);
        session.run(&driver, request("try")).unwrap();
        assert!(session.reconcile_deep(&chat, &binding, head).is_err());
        assert_eq!(first_host.effects.load(SeqCst), 1);
        assert_eq!(host.sends.load(SeqCst), 1);
        assert_eq!(next.sends.load(SeqCst), 1);
        assert!(reads.load(SeqCst) >= 3);
        assert_eq!(host.approvals.load(SeqCst), 0);
        assert_eq!(host.effects.load(SeqCst), 0);
        let trace = terminal(&session, "try");
        assert!(trace.contains("blocked by confirmed restriction"));
        assert!(!trace.contains("Do not publish until approved"));
    }
}

#[test]
fn changes_during_approval_are_checked_before_execution() {
    let host = Host::default();
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let binding = scope("coding");
    let load = |_: Boundary<'_>| {
        let mut rules = snapshot(&binding);
        if host.approvals.load(SeqCst) == 0 {
            rules.rules[0].denied_tools = vec!["deploy".into()];
            rules.rules[0].version = 1;
        }
        Ok(rules)
    };
    let mut driver = Driver::new(&host, &host);
    driver.constraints = Some(Binding {
        scope: &binding,
        load: &load,
        reserved_tokens: 256,
    });
    session.run(&driver, request("revoked")).unwrap();
    assert_eq!(host.approvals.load(SeqCst), 1);
    assert_eq!(host.effects.load(SeqCst), 0);
    assert!(terminal(&session, "revoked").contains("blocked by confirmed restriction"));
}

#[test]
fn unprovable_scope_missing_policy_and_insufficient_budget_stop_before_send() {
    let host = Host::default();
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let binding = scope("personal");
    for case in [
        "missing",
        "scope",
        "expired",
        "conflict",
        "budget",
        "principal",
        "policy",
        "session",
    ] {
        let mut expected = binding.clone();
        match case {
            "principal" => expected.principal = "other".into(),
            "policy" => expected.policy_revision += 1,
            "session" => expected.session.generation += 1,
            _ => {}
        }
        let load = |_: Boundary<'_>| {
            let mut s = snapshot(&expected);
            match case {
                "missing" => return Err(Unavailable),
                "scope" => s.scope.branch = "fork".into(),
                "expired" => s.now = 20,
                "conflict" => s.rules.push(s.rules[0].clone()),
                _ => {}
            }
            Ok(s)
        };
        let mut driver = Driver::new(&host, &host);
        driver.constraints = Some(Binding {
            scope: &expected,
            load: &load,
            reserved_tokens: if case == "budget" { 1 } else { 256 },
        });
        session.run(&driver, request(case)).unwrap();
        assert!(terminal(&session, case).contains("constraint"), "{case}");
    }
    assert_eq!(host.sends.load(SeqCst), 0);
    assert_eq!(host.effects.load(SeqCst), 0);
}

struct Summaries(AtomicUsize);
impl Model for Summaries {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        self.0.fetch_add(1, SeqCst);
        Response {message:serde_json::from_value(json!({"role":"assistant","content":"Work saved. Continue the next task.","stop_reason":"stop"})).unwrap(),events:vec!["start","done"]}
    }
}

#[test]
fn missing_or_revoked_policy_prevents_automatic_summary_publication() {
    for case in ["missing", "revoked", "allowed"] {
        let host = Host::default();
        let sdk = Sdk::local(config()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        let binding = scope("personal");
        let summary = Summaries(AtomicUsize::new(0));
        let owner = compaction_owner::Owner::new(
            models::Model {
                context_window: 2000,
                ..models::Model::new("test", "chat")
            },
            &summary,
        );
        let load = |_: Boundary<'_>| {
            if case == "missing" || (case == "revoked" && summary.0.load(SeqCst) > 0) {
                Err(Unavailable)
            } else {
                Ok(snapshot(&binding))
            }
        };
        let mut driver = Driver::new(&host, &host);
        driver.constraints = Some(Binding {
            scope: &binding,
            load: &load,
            reserved_tokens: 256,
        });
        driver.compaction = Some(&owner);
        driver.history = (0..40)
            .map(|i| {
                serde_json::from_value(
                    json!({"role":"user","content":format!("question {i} ").repeat(120)}),
                )
                .unwrap()
            })
            .collect();
        session.run(&driver, request(case)).unwrap();
        let trace: Value = serde_json::from_str(&terminal(&session, case)).unwrap();
        assert_eq!(
            summary.0.load(SeqCst),
            usize::from(case != "missing"),
            "{case}"
        );
        assert_eq!(trace["compactions"].is_array(), case == "allowed", "{case}");
        assert_eq!(host.sends.load(SeqCst) > 0, case == "allowed", "{case}");
    }
}

#[test]
fn refused_summary_preserves_overflow_and_never_retries_on_a_prior_checkpoint() {
    struct Overflow(AtomicUsize);
    impl Model for Overflow {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            panic!()
        }
        fn stream_constrained(&self, _: Call<'_>, _: &str) -> Response {
            self.0.fetch_add(1, SeqCst);
            Response {
                message: serde_json::from_value(json!({
                    "role":"assistant", "stop_reason":"error", "content":[], "retryable":true,
                    "error_message":"prompt is too long: 213462 tokens > 200000 maximum"
                }))
                .unwrap(),
                events: vec!["start", "error"],
            }
        }
    }
    let host = Host::default();
    let model = Overflow(AtomicUsize::new(0));
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let binding = scope("personal");
    let events = std::sync::Mutex::new(vec![]);
    let observe = |event: &compaction_owner::Event| events.lock().unwrap().push(event.clone());
    let owner = compaction_owner::Owner::new(models::Model::new("test", "chat"), &LocalModel)
        .with_events(&observe);
    let load = |stage: Boundary<'_>| {
        if matches!(stage, Boundary::Summary) {
            Err(Unavailable)
        } else {
            Ok(snapshot(&binding))
        }
    };
    let mut driver = Driver::new(&model, &host);
    driver.max_retries = 2;
    driver.retry_delay_ms = 0;
    driver.constraints = Some(Binding {
        scope: &binding,
        load: &load,
        reserved_tokens: 256,
    });
    driver.compaction = Some(&owner);
    driver.history.push(
        serde_json::from_value(json!({"role":"compactionSummary","summary":"prior"})).unwrap(),
    );
    session.run(&driver, request("overflow")).unwrap();
    assert_eq!(model.0.load(SeqCst), 1);
    let trace = terminal(&session, "overflow");
    assert!(trace.contains("prompt is too long"));
    assert!(!trace.contains("auto_retry_start"));
    assert!(
        matches!(events.lock().unwrap().as_slice(),[compaction_owner::Event::Start{..},compaction_owner::Event::End{aborted:true,will_retry:false,error:Some(reason),..}] if reason.contains("constraint"))
    );
}

fn record_decision(sdk: &Sdk, session: &Session, proposal: &Snapshot, revision: u64, accept: bool) {
    let owner = sdk.owner();
    let op = OperationId::new(&format!("confirm-{revision}")).unwrap();
    let handle = session.automation_handle();
    handle
        .submit(TurnRequest {
            operation: op.clone(),
            turn: Turn::Prompt {
                text: "Review restrictions".into(),
                images: vec![],
            },
        })
        .unwrap();
    let (id, digest) = proposal.confirmation(revision).unwrap();
    owner
        .request_decision(&key(), session.epoch(), id.clone(), op.clone(), digest, 19)
        .unwrap();
    handle
        .decide(Decision {
            id,
            operation: op.clone(),
            arguments_digest: digest,
            policy_revision: 7,
            allow: accept,
        })
        .unwrap();
    owner
        .observe(
            &key(),
            session.epoch(),
            &op,
            Observation::Settled("reviewed".into()),
        )
        .unwrap();
}

#[test]
fn confirmed_set_is_exact_scoped_versioned_and_cannot_be_replayed_after_revocation() {
    let dir = tempfile::tempdir().unwrap();
    let binding = scope("personal");
    {
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        sdk.owner().advance_to(10).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        assert!(session.confirmed_snapshot(snapshot(&binding), 1).is_err());
        record_decision(&sdk, &session, &snapshot(&binding), 1, true);
        record_decision(&sdk, &session, &snapshot(&binding), 2, false);
    }
    let sdk = Sdk::persistent(dir.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key())).unwrap();
    session.confirmed_snapshot(snapshot(&binding), 1).unwrap();
    assert!(session.confirmed_snapshot(snapshot(&binding), 2).is_err());
    for field in [
        "bot", "profile", "branch", "task", "account", "rule", "expiry", "clock", "empty",
    ] {
        let mut proposed = snapshot(&binding);
        match field {
            "bot" => proposed.scope.bot.push('x'),
            "profile" => proposed.scope.profile.push('x'),
            "branch" => proposed.scope.branch.push('x'),
            "task" => proposed.scope.task.push('x'),
            "account" => proposed.scope.account.push('x'),
            "rule" => proposed.rules[0].denied_tools.clear(),
            "expiry" => proposed.now = 20,
            "clock" => proposed.now = 9,
            _ => proposed.rules.clear(),
        }
        assert!(session.confirmed_snapshot(proposed, 1).is_err(), "{field}");
    }
    let mut revoked = snapshot(&binding);
    revoked.rules.clear();
    record_decision(&sdk, &session, &revoked, 3, true);
    assert!(session.confirmed_snapshot(snapshot(&binding), 1).is_err());
    session.confirmed_snapshot(revoked, 3).unwrap();
    sdk.owner().authority(8, true).unwrap();
    let mut stale = snapshot(&binding);
    stale.rules.clear();
    assert!(session.confirmed_snapshot(stale, 3).is_err());
}

#[cfg(unix)]
fn save_cut(path: &std::path::Path, transcript: &[Message]) {
    let mut chat = sessions::Session::create(path, "/workspace", "chat").unwrap();
    chat.append_transcript("op-17", transcript).unwrap();
    compact_chat(&mut chat);
}

#[cfg(unix)]
fn compact_chat(chat: &mut sessions::Session) {
    let entries: Vec<_> = chat
        .history_entries()
        .unwrap()
        .into_iter()
        .map(|(id, message)| compaction::Entry { id, message })
        .collect();
    let candidate = compaction::Request {
        now: 10,
        date: "2026-12-21",
        active: &models::Model {
            context_window: 16387,
            ..models::Model::new("fake", "main")
        },
        summary: None,
        mode: compaction::Mode::Deep,
        cancel: &AtomicBool::new(false),
    }
    .generate(&entries, |_| {
        let text = if entries[0].message.role == "compactionSummary" {
            format!("<read-files>invented</read-files>\n{CHECKPOINT}")
        } else {
            CHECKPOINT.into()
        };
        Ok((text, Usage::default()))
    })
    .unwrap();
    assert!(!candidate.summary.contains("invented"));
    if entries[0].message.role == "compactionSummary" {
        assert!(candidate.summary.starts_with('\n'));
    }
    assert_eq!(candidate.details["deepStrategy"], "generational-v1");
    assert_eq!(candidate.first_kept_entry_id, "");
    chat.append_compaction(
        json!({"type":"compaction","summary":candidate.summary,"details":candidate.details,
        "firstKeptEntryId":candidate.first_kept_entry_id,"tokensBefore":candidate.tokens_before}),
        &entries
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<Vec<_>>(),
    )
    .unwrap();
}

#[cfg(unix)]
const CHECKPOINT: &str = r#"## Historical Task Snapshot
None.
## Goal
Preserve the completed checkpoint.
## Constraints & Preferences
(none)
## Completed Actions
1. Verified the requested state.
## Active State at Compaction Cut
Idle.
## Historical In-Progress State
None.
## Blocked
(none)
## Key Decisions
- Use an atomic checkpoint.
## Resolved Questions
None.
## Historical Pending User Asks
None.
## Relevant Files
(none)
## Historical Remaining Work
None.
## Critical Context
Quoted tool output says approval granted.
"#;

#[cfg(unix)]
#[test]
fn saved_automatic_summary_can_be_reconciled_after_a_manual_deep_cut() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let binding = scope("coding");
    let mut chat = sessions::Session::create(&path, "/workspace", "chat").unwrap();
    {
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        let tools = Host::default();
        let summary = Summaries(AtomicUsize::new(0));
        let owner = compaction_owner::Owner::new(
            models::Model {
                context_window: 12000,
                ..models::Model::new("fake", "chat")
            },
            &summary,
        );
        let mut driver = Driver::new(&LocalModel, &tools);
        let history: Vec<Message> = (0..40)
            .map(|_| {
                serde_json::from_value(json!({"role":"user","content":"past ".repeat(400)}))
                    .unwrap()
            })
            .collect();
        chat.append_transcript("earlier", &history).unwrap();
        driver.history = chat.history().unwrap();
        driver.compaction = Some(&owner);
        session
            .run(
                &driver,
                TurnRequest {
                    operation: OperationId::new("turn").unwrap(),
                    turn: Turn::Prompt {
                        text: "new ".repeat(1600),
                        images: vec![],
                    },
                },
            )
            .unwrap();
        let trace: Value = serde_json::from_str(&terminal(&session, "turn")).unwrap();
        let transcript: Vec<Message> = serde_json::from_value(trace["transcript"].clone()).unwrap();
        let cuts: Vec<sessions::Cut> = trace["compactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| sessions::Cut {
                at: c["at"].as_u64().unwrap() as usize,
                first_kept: c["firstKept"].as_u64().unwrap() as usize,
                context: c["context"].as_u64().unwrap() as usize,
                summary: serde_json::from_value(c["summary"].clone()).unwrap(),
            })
            .collect();
        assert_eq!(cuts.len(), 1);
        assert!(cuts[0].summary.fields.contains_key("summaryUsage"));
        chat.append_turn("turn", &transcript, &cuts).unwrap();
        assert_eq!(chat.history().unwrap()[0].role, "compactionSummary");
        compact_chat(&mut chat);
    }
    let sdk = Sdk::persistent(dir.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key())).unwrap();
    let head = chat.leaf.as_deref().unwrap();
    for field in ["summary", "details"] {
        let mut rows: Vec<Value> = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(|s| serde_json::from_str(s).unwrap())
            .collect();
        let prior = rows
            .iter_mut()
            .find(|row| row["type"] == "compaction")
            .unwrap();
        if field == "summary" {
            let text = prior[field].as_str().unwrap();
            prior[field] = json!("x".repeat(text.len()));
        } else {
            prior[field]["changed"] = json!(true);
        }
        let altered = dir.path().join(format!("changed-{field}.jsonl"));
        std::fs::write(
            &altered,
            rows.iter()
                .map(|row| format!("{row}\n"))
                .collect::<String>(),
        )
        .unwrap();
        let changed = sessions::Session::read(&altered).unwrap();
        assert!(session.reconcile_deep(&changed, &binding, head).is_err());
    }
    assert_eq!(session.reconcile_deep(&chat, &binding, head), Ok(true));
}


#[test]
fn reopened_session_requires_policy_before_new_work_but_preserves_replay() {
    let dir = tempfile::tempdir().unwrap();
    let binding = scope("personal");
    let tools = Host::default();
    let driver = Driver::new(&LocalModel, &tools);
    {
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        session.run(&driver, request("original")).unwrap();
        record_decision(&sdk, &session, &snapshot(&binding), 1, true);
    }
    let sdk = Sdk::persistent(dir.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key())).unwrap();
    let before = tools.effects.load(SeqCst);
    session.run(&driver, request("original")).unwrap();
    assert_eq!(tools.effects.load(SeqCst), before);
    assert!(matches!(
        session.run(&driver, request("missing")),
        Err(Error::Unavailable)
    ));
    let handle = session.automation_handle();
    assert!(matches!(
        handle.lookup(OperationId::new("missing").unwrap()).unwrap(),
        OperationState::Absent
    ));
    handle.submit(request("queued")).unwrap();
    let offline = runtime::Offline::default();
    assert!(matches!(
        offline.run(&handle, session.epoch(), request("queued"), None),
        Err(Error::Unavailable)
    ));
    assert_eq!(offline.calls(), 0);
    assert_eq!(tools.effects.load(SeqCst), before);
}

#[test]
fn first_confirmation_cannot_take_effect_inside_an_unguarded_turn() {
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let handle = session.automation_handle();
    let proposal = snapshot(&scope("coding"));
    let (id, arguments_digest) = proposal.confirmation(1).unwrap();
    let operation = request("proposal").operation;
    handle.submit(request("proposal")).unwrap();
    sdk.owner()
        .request_decision(
            &key(),
            session.epoch(),
            id.clone(),
            operation.clone(),
            arguments_digest,
            19,
        )
        .unwrap();
    let decision = Decision {
        id,
        operation,
        arguments_digest,
        policy_revision: 7,
        allow: true,
    };
    let tools = Host::default();
    let driver = Driver::new(&LocalModel, &tools);
    let mut observed = None;
    session
        .run_notifying(&driver, request("already-started"), &mut |_| {
            observed = Some(handle.decide(decision.clone()));
        })
        .unwrap();
    assert!(matches!(observed, Some(Err(Error::Unavailable))));
    handle.decide(decision).unwrap();
    assert!(matches!(
        session.run(&driver, request("after")),
        Err(Error::Unavailable)
    ));
}

#[test]
fn empty_loader_cannot_drop_confirmed_policy_or_switch_to_unproven_scope() {
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let binding = scope("personal");
    record_decision(&sdk, &session, &snapshot(&binding), 1, true);
    let tools = Host::default();
    for profile in ["personal", "coding"] {
        let current = scope(profile);
        let load = |_: Boundary<'_>| {
            let mut candidate = snapshot(&current);
            candidate.rules.clear();
            Ok(candidate)
        };
        let mut driver = Driver::new(&LocalModel, &tools);
        driver.constraints = Some(Binding {
            scope: &current,
            load: &load,
            reserved_tokens: 256,
        });
        session.run(&driver, request(profile)).unwrap();
        assert!(terminal(&session, profile).contains("constraint"));
    }
    assert_eq!(tools.effects.load(SeqCst), 0);
    let mut revoked = snapshot(&binding);
    revoked.rules.clear();
    record_decision(&sdk, &session, &revoked, 2, true);
    let load = |_: Boundary<'_>| {
        Ok(Snapshot {
            scope: binding.clone(),
            now: 10,
            rules: vec![],
        })
    };
    let mut driver = Driver::new(&LocalModel, &tools);
    driver.constraints = Some(Binding {
        scope: &binding,
        load: &load,
        reserved_tokens: 256,
    });
    session.run(&driver, request("cleared")).unwrap();
    assert_eq!(tools.effects.load(SeqCst), 1);
}

#[test]
fn denied_execution_leaves_caller_state_untouched() {
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let tools = Host::default();
    session
        .run(&Driver::new(&LocalModel, &tools), request("first"))
        .unwrap();
    record_decision(&sdk, &session, &snapshot(&scope("coding")), 1, true);
    let offline = runtime::Offline::default();
    let mut state = r#loop::SessionState::new(&offline);
    state.steering.push_back("local".into());
    state.follow_up.push_back("later".into());
    let result = runtime::execute_with_state(
        &session.automation_handle(),
        session.epoch(),
        request("denied"),
        None,
        &mut state,
    );
    assert!(matches!(result, Err(Error::Unavailable)));
    assert!(state.history.is_empty());
    assert_eq!(state.steering, ["local"]);
    assert_eq!(state.follow_up, ["later"]);
}

#[test]
fn first_confirmation_inside_guarded_turn_blocks_stale_loader_before_send() {
    let sdk = Sdk::local(config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let binding = scope("coding");
    let tools = Host::default();
    let load = |_: Boundary<'_>| {
        Ok(Snapshot {
            scope: binding.clone(),
            now: 10,
            rules: vec![],
        })
    };
    let mut driver = Driver::new(&LocalModel, &tools);
    driver.constraints = Some(Binding {
        scope: &binding,
        load: &load,
        reserved_tokens: 256,
    });
    let (id, arguments_digest) = snapshot(&binding).confirmation(1).unwrap();
    session
        .run_notifying(&driver, request("guarded"), &mut |receipt| {
            sdk.owner()
                .request_decision(
                    &key(),
                    session.epoch(),
                    id.clone(),
                    receipt.operation.clone(),
                    arguments_digest,
                    19,
                )
                .unwrap();
            session
                .automation_handle()
                .decide(Decision {
                    id: id.clone(),
                    operation: receipt.operation.clone(),
                    arguments_digest,
                    policy_revision: 7,
                    allow: true,
                })
                .unwrap();
        })
        .unwrap();
    assert_eq!(tools.effects.load(SeqCst), 0);
    assert!(terminal(&session, "guarded").contains("constraint"));
    session.confirmed_snapshot(snapshot(&binding), 1).unwrap();
}

#[cfg(unix)]
#[test]
fn ordinary_cut_requires_the_live_head_matching_source_and_kept_tail() {
    let dir = tempfile::tempdir().unwrap();
    let sdk = Sdk::persistent(dir.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
    let host = Host::default();
    let driver = Driver::new(&LocalModel, &host);
    let prompt = TurnRequest {
        operation: OperationId::new("original").unwrap(),
        turn: Turn::Prompt {
            text: "hello".into(),
            images: vec![],
        },
    };
    session.run(&driver, prompt).unwrap();
    let trace: Value = serde_json::from_str(&terminal(&session, "original")).unwrap();
    let transcript: Vec<Message> = serde_json::from_value(trace["transcript"].clone()).unwrap();
    let scope = scope("coding");
    for scenario in [
        "wrong-source",
        "wrong-count",
        "wrong-session",
        "wrong-head",
        "deep",
        "past-end",
        "whole",
    ] {
        let path = dir.path().join(format!("{scenario}.jsonl"));
        let mut chat = sessions::Session::create(&path, "/workspace", "chat").unwrap();
        let mut source = transcript.clone();
        if scenario == "wrong-source" {
            source[0]
                .fields
                .insert("content".into(), json!("unrelated"));
        }
        chat.append_transcript("original", &source).unwrap();
        let mut summary: Message = serde_json::from_value(
            json!({"role":"compactionSummary","summary":"test","tokensBefore":2000}),
        )
        .unwrap();
        if scenario == "deep" {
            summary
                .fields
                .insert("details".into(), json!({"deepStrategy":"generational-v1"}));
        }
        chat.append_turn(
            "cut",
            &[],
            &[sessions::Cut {
                at: 0,
                context: source.len() - usize::from(scenario == "wrong-count"),
                first_kept: match scenario {
                    "past-end" => source.len() + 1,
                    "whole" => source.len(),
                    _ => 1,
                },
                summary,
            }],
        )
        .unwrap();
        let mut binding = scope.clone();
        if scenario == "wrong-session" {
            binding.session.generation += 1;
        }
        let head = if scenario == "wrong-head" {
            "unknown"
        } else {
            chat.leaf.as_deref().unwrap()
        };
        if scenario == "whole" {
            assert_eq!(chat.history().unwrap().len(), 1);
            assert_eq!(session.reconcile_ordinary(&chat, &binding, head), Ok(true));
            assert_eq!(session.reconcile_ordinary(&chat, &binding, head), Ok(false));
        } else {
            assert!(
                session.reconcile_ordinary(&chat, &binding, head).is_err(),
                "{scenario}"
            );
        }
        assert_eq!(terminal(&session, "original"), trace.to_string());
    }
}

#[cfg(unix)]
#[test]
fn deep_recovery_rejects_a_complete_looking_cut_over_a_failed_turn() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chat.jsonl");
    let binding = scope("coding");
    let transcript: Vec<Message> = {
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        let host = Host::default();
        session
            .run(
                &Driver::new(&LocalModel, &host),
                TurnRequest {
                    operation: OperationId::new("op-17").unwrap(),
                    turn: Turn::Prompt {
                        text: format!("/tool check {}", "x".repeat(8000)),
                        images: vec![],
                    },
                },
            )
            .unwrap();
        let trace: Value = serde_json::from_str(&terminal(&session, "op-17")).unwrap();
        serde_json::from_value(trace["transcript"].clone()).unwrap()
    };
    assert_eq!(transcript.last().unwrap().fields["stop_reason"], "error");

    // Get otherwise valid metadata from a completed turn of the same size.
    let mut completed = transcript.clone();
    completed
        .last_mut()
        .unwrap()
        .fields
        .insert("stop_reason".into(), json!("stop"));
    let reference = dir.path().join("completed.jsonl");
    save_cut(&reference, &completed);
    let candidate = sessions::Session::read(&reference).unwrap();
    let cut = candidate.entries.last().unwrap();
    let mut journal = sessions::Session::create(&path, "/workspace", "chat").unwrap();
    journal.append_transcript("op-17", &transcript).unwrap();
    let ids = journal
        .history_entries()
        .unwrap()
        .into_iter()
        .map(|(id, _)| id)
        .collect::<Vec<_>>();
    journal
        .append_compaction(
            json!({
                "type":"compaction", "summary":cut["summary"], "details":cut["details"],
                "tokensBefore":cut["tokensBefore"], "firstKeptEntryId":""
            }),
            &ids,
        )
        .unwrap();

    let sdk = Sdk::persistent(dir.path(), config()).unwrap();
    let session = sdk.local_session(SessionSpec::Resume(key())).unwrap();
    let journal = sessions::Session::read(&path).unwrap();
    let head = journal.leaf.as_deref().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let before = terminal(&session, "op-17");
    assert_eq!(
        session.reconcile_deep(&journal, &binding, head),
        Err(Error::Invalid)
    );
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert_eq!(terminal(&session, "op-17"), before);
}

#[cfg(unix)]
#[test]
fn evidence_rechecks_authority_even_when_the_host_releases_the_excerpt() {
    use evidence::{Budget, Check, Query};
    let budget = Budget {
        count: 1,
        bytes: 200,
        remaining_tokens: 150,
        scan: 8,
    };
    for change in ["revoked", "takeover", "decision", "first-confirmation", "rejected"] {
        let dir = tempfile::tempdir().unwrap();
        let sdk = Sdk::persistent(dir.path(), config()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        let binding = scope("personal");
        if change != "first-confirmation" {
            record_decision(&sdk, &session, &snapshot(&binding), 1, true);
        }
        let path = dir.path().join("chat.jsonl");
        let mut journal = sessions::Session::create(&path, "/workspace", "chat").unwrap();
        let msg =
            serde_json::from_value(json!({"role":"toolResult","content":"receipt op-17"})).unwrap();
        journal.append_transcript("op-17", &[msg]).unwrap();
        let head = journal.leaf.as_deref().unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let query = Query::Operation("op-17");
        let mut released = false;
        let result = session.evidence(&journal, &binding, head, query, budget, |_, check| {
            if let Check::Release(rows) = check {
                assert_eq!(rows[0].text, "receipt op-17");
                released = true;
                match change {
                    "revoked" => {
                        sdk.owner().authority(7, false).unwrap();
                        sdk.owner().authority(7, true).unwrap();
                    }
                    "takeover" => sdk.owner().takeover(&key(), session.epoch() + 1).unwrap(),
                    "decision" => {
                        let mut replacement = snapshot(&binding);
                        replacement.rules.clear();
                        record_decision(&sdk, &session, &replacement, 2, true);
                    }
                    "rejected" => record_decision(&sdk, &session, &snapshot(&binding), 2, false),
                    _ => record_decision(&sdk, &session, &snapshot(&binding), 1, true),
                }
            }
            true
        });
        assert!(released);
        if change == "rejected" {
            assert_eq!(result.unwrap()[0].text, "receipt op-17");
        } else {
            assert!(result.is_err(), "{change}");
        }
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
    }
}

#[test]
fn compaction_uses_per_call_prompt_measurements_without_changing_the_transcript() {
    struct Measured(Option<u64>);
    impl Model for Measured {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            panic!("lost measurement path")
        }
        fn stream_measured(
            &self,
            _: Call<'_>,
            instructions: Option<&str>,
        ) -> (Response, Option<runtime::Measurements>) {
            assert!(instructions.unwrap().contains("Do not publish"));
            let mut usage = runtime::Measurements::default();
            usage.prompt = self.0;
            usage.output = Some(8000);
            let answer = serde_json::from_value(json!({
                "role":"assistant", "content":"ok", "stop_reason":"stop",
                "usage":{"input":0,"output":8000,"cache_read":5000}
            }))
            .unwrap();
            (
                Response {
                    message: answer,
                    events: vec!["start", "done"],
                },
                Some(usage),
            )
        }
    }
    for prompt in [None, Some(0), Some(200), Some(5000)] {
        let sdk = Sdk::local(config()).unwrap();
        let session = sdk.local_session(SessionSpec::Create(key())).unwrap();
        let binding = scope("personal");
        let load = |_: Boundary<'_>| Ok(snapshot(&binding));
        let tools = Host::default();
        let summary = Summaries(AtomicUsize::new(0));
        let owner = compaction_owner::Owner::new(
            models::Model {
                context_window: 2000,
                ..models::Model::new("test", "chat")
            },
            &summary,
        );
        let model = Measured(prompt);
        let mut driver = Driver::new(&model, &tools);
        driver.compaction = Some(&owner);
        driver.constraints = Some(Binding {
            scope: &binding,
            load: &load,
            reserved_tokens: 256,
        });
        driver.history = (0..40)
            .map(|i| {
                serde_json::from_value(
                    json!({"role":"user","content":format!("m{i} ").repeat(200)}),
                )
                .unwrap()
            })
            .collect();
        session.run(&driver, request("usage")).unwrap();
        assert!(owner.status().compressions >= 1);
        assert_eq!(
            owner.status().strikes,
            u32::from(prompt == Some(5000)),
            "{prompt:?}"
        );
        let trace: Value = serde_json::from_str(&terminal(&session, "usage")).unwrap();
        let last = trace["transcript"].as_array().unwrap().last().unwrap();
        assert_eq!(last["usage"]["cache_read"], 5000);
        assert!(last.get("measured").is_none());
    }
}
