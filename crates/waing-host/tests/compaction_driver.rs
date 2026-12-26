//! Compaction through the real `runtime::Driver` with scripted models (K1,
//! acceptance points 1, 2 and 5). The owner is asked before every model call
//! (`waing/agent/agent_loop.py:292`), once after a run
//! (`waing/app.py:758-760`), and when a provider error ends a call
//! (`waing/app.py:731-751`).
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    sync::{Mutex, atomic::AtomicBool},
};
use waing_host::{
    compaction::{self, PREFIX},
    compaction_owner::Owner,
    contracts::*,
    r#loop::{Response, ToolResult},
    models::Model,
    runtime::{self, Driver, Tools},
};

fn msg(v: Value) -> Message {
    serde_json::from_value(v).unwrap()
}
fn user(text: impl Into<String>) -> Message {
    msg(json!({"role":"user","content":text.into(),"timestamp":1}))
}
fn said(text: &str) -> Message {
    msg(json!({"role":"assistant","content":[{"type":"text","text":text}],"stop_reason":"stop"}))
}
/// A goal, `n` long turns and the latest message: far over a 1,700 token trigger.
fn big(n: usize) -> Vec<Message> {
    let mut all = vec![user("goal")];
    all.extend((0..n).map(|i| user(format!("m{i} ").repeat(200))));
    all.push(user("latest"));
    all
}
/// Three short exchanges of about 100 tokens a message: under the trigger.
fn short() -> Vec<Message> {
    (0..3)
        .flat_map(|i| {
            [
                user(format!("ask{i} ").repeat(80)),
                said(&format!("reply{i} ").repeat(60)),
            ]
        })
        .collect()
}
/// A 2,000 token window, so the trigger is 1,700 tokens.
fn window() -> Model {
    Model {
        context_window: 2000,
        ..Model::new("test", "main")
    }
}
/// The chat model: plays its replies in order and keeps what it was sent.
struct Chat {
    replies: Mutex<VecDeque<Value>>,
    seen: Mutex<Vec<Vec<Message>>>,
    /// Every output limit the driver asked for.
    limits: Mutex<Vec<u64>>,
}
impl Chat {
    fn new(replies: Vec<Value>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::default(),
            limits: Mutex::default(),
        }
    }
    fn limits(&self) -> Vec<u64> {
        self.limits.lock().unwrap().clone()
    }
    fn seen(&self) -> Vec<Vec<Message>> {
        self.seen.lock().unwrap().clone()
    }
}
fn answer(input: u64) -> Value {
    json!({"role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"stop","usage":{"input":input,"output":1}})
}
/// The provider refused the request with this text.
fn refused(error: &str) -> Value {
    json!({"role":"assistant","content":[],"stop_reason":"error","error_message":error})
}
const OVERFLOW: &str = "prompt is too long: 213462 tokens > 200000 maximum";
const OUTPUT_CAP: &str =
    "max_tokens: 8192 > context_window: 2000 - input_tokens: 1900 = available_tokens: 100";
fn call(id: &str, input: u64) -> Value {
    json!({"role":"assistant","content":[{"type":"toolCall","id":id,"name":"echo","arguments":{}}],"stop_reason":"toolUse","usage":{"input":input,"output":1}})
}
impl runtime::Model for Chat {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        self.seen.lock().unwrap().push(history.to_vec());
        let reply = self
            .replies
            .lock()
            .unwrap()
            .pop_front()
            .expect("a scripted reply");
        let events = if reply["stop_reason"] == "toolUse" {
            vec!["start", "toolcall_start", "toolcall_end", "done"]
        } else if reply["stop_reason"] == "error" {
            vec!["start", "error"]
        } else {
            vec!["start", "text_delta", "done"]
        };
        Response {
            message: msg(reply),
            events,
        }
    }
    fn limit_output(&self, tokens: u64) -> bool {
        self.limits.lock().unwrap().push(tokens);
        true
    }
}
/// The summary model: one fixed summary, and a count of requests.
#[derive(Default)]
struct Summarizer(Mutex<Vec<String>>);
impl Summarizer {
    fn calls(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}
impl runtime::Model for Summarizer {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        self.0.lock().unwrap().push(history[0].text());
        Response {
            message: said("## Goal\ncheckpoint"),
            events: vec!["start", "text_delta", "done"],
        }
    }
}
/// A tool whose output alone is about 3,000 tokens.
struct Echo;
impl Tools for Echo {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Ok(())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Success {
            text: "x".repeat(12_000),
            terminate: false,
        }
    }
}
fn session(dir: &std::path::Path, resume: bool) -> Handle {
    let owner = Owner_::open_persistent(
        dir,
        Config {
            version: (1, 0),
            principal: "local".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("session").unwrap(),
        generation: 1,
    };
    owner
        .session(if resume {
            SessionSpec::Resume(key)
        } else {
            SessionSpec::Create(key)
        })
        .unwrap()
}
use waing_host::contracts::Owner as Owner_;
fn prompt(id: &str, text: &str) -> TurnRequest {
    TurnRequest {
        operation: OperationId::new(id).unwrap(),
        turn: Turn::Prompt {
            text: text.into(),
            images: vec![],
        },
    }
}
/// The settled record of one turn.
fn trace(h: &Handle, id: &str) -> Value {
    match h.lookup(OperationId::new(id).unwrap()).unwrap() {
        OperationState::Terminal { result, .. } => serde_json::from_str(&result).unwrap(),
        state => panic!("{state:?}"),
    }
}
fn is_summary(m: &Message) -> bool {
    m.role == "user" && m.text().starts_with(PREFIX)
}

/// Acceptance 1, the next prompt: a chat already over the trigger compacts
/// before its next prompt reaches the model.
#[test]
fn a_long_chat_compacts_before_the_next_prompt_reaches_the_model() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let (chat, summarizer) = (Chat::new(vec![answer(100)]), Summarizer::default());
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = big(40);
    driver.compaction = Some(&owner);

    driver
        .run(&h, 1, prompt("next", "new question"), None)
        .unwrap();

    assert_eq!(summarizer.calls(), 1);
    let seen = chat.seen();
    assert_eq!(seen.len(), 1);
    assert!(is_summary(&seen[0][0]), "{:?}", seen[0][0]);
    assert!(seen[0][0].text().contains("checkpoint"));
    assert_eq!(seen[0].last().unwrap().text(), "new question");
    assert!(seen[0].len() < 10, "{} messages", seen[0].len());
    // The turn's record says where the compaction happened and what it kept,
    // for the caller that saves the chat.
    let record = trace(&h, "next");
    let compactions = record["compactions"].as_array().expect("recorded");
    assert_eq!(compactions.len(), 1);
    assert_eq!(
        compactions[0]["at"], 1,
        "after the prompt, before the answer"
    );
    let kept = compactions[0]["firstKept"].as_u64().unwrap() as usize;
    // 42 earlier messages and the prompt: the kept tail is their raw suffix.
    assert_eq!(seen[0].len() - 1, 43 - kept);
    assert_eq!(compactions[0]["summary"]["role"], "compactionSummary");
    assert!(
        compactions[0]["summary"]["summary"]
            .as_str()
            .unwrap()
            .contains("checkpoint")
    );
}

/// Acceptance 1, inside one prompt's tool loop, and acceptance 5: tool output
/// that crosses the trigger compacts before the next model call, and the call
/// after that waits for real usage, however large the estimate still is.
#[test]
fn a_tool_loop_compacts_before_its_next_model_call_then_waits_for_real_usage() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new(vec![call("c1", 100), call("c2", 100), answer(100)]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = short();
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("loop", "go"), None).unwrap();

    let seen = chat.seen();
    assert_eq!(seen.len(), 3);
    assert!(
        !seen[0].iter().any(is_summary),
        "under the trigger at first"
    );
    assert!(is_summary(&seen[1][0]), "compacted before the second call");
    assert_eq!(seen[1].last().unwrap().role, "toolResult");
    assert!(is_summary(&seen[2][0]));
    assert_eq!(
        seen[2].len(),
        seen[1].len() + 2,
        "the third call adds one call and one result to the same compacted chat"
    );
    assert_eq!(summarizer.calls(), 1, "one compaction in the whole run");
    assert!(owner.status().compressions == 1);
    let record = trace(&h, "loop");
    assert_eq!(record["compactions"].as_array().unwrap().len(), 1);
    // The prompt, the first call and its result came before the compaction.
    assert_eq!(record["compactions"][0]["at"], 3);
}

/// Post-response runs once per run, on the provider's real prompt tokens, and
/// the compacted chat is what the next start restores.
#[test]
fn real_usage_over_the_trigger_compacts_once_after_the_run_and_is_durable() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    // Two model calls, each reporting 5,000 prompt tokens. The estimate of
    // this chat stays under the trigger, so only real usage can compact it.
    struct Small;
    impl Tools for Small {
        fn authorize(&self, _: &Value) -> Result<(), String> {
            Ok(())
        }
        fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
            ToolResult::Success {
                text: "done".into(),
                terminate: false,
            }
        }
    }
    let chat = Chat::new(vec![call("c1", 5000), answer(5000)]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Small);
    driver.history = short();
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("first", "go"), None).unwrap();

    let seen = chat.seen();
    assert_eq!(seen.len(), 2);
    assert!(!seen.iter().flatten().any(is_summary), "not before a call");
    assert_eq!(summarizer.calls(), 1, "once, after the run");
    let record = trace(&h, "first");
    let compactions = record["compactions"].as_array().unwrap();
    assert_eq!(compactions.len(), 1);
    assert_eq!(
        compactions[0]["at"],
        record["transcript"].as_array().unwrap().len()
    );
    assert_eq!(
        record["result"], "ok",
        "the answer is still the turn's result"
    );

    // A new process: the journal restores the compacted chat.
    drop(h);
    let h = session(dir.path(), true);
    let next = Chat::new(vec![answer(100)]);
    Driver::new(&next, &Small)
        .run(&h, 1, prompt("second", "and then"), None)
        .unwrap();
    let seen = next.seen();
    assert!(is_summary(&seen[0][0]));
    assert!(seen[0][0].text().contains(compaction::END));
    assert_eq!(seen[0].last().unwrap().text(), "and then");
}

/// Steering only queues text. It is not a run, so nothing compacts.
#[test]
fn queued_steering_does_not_compact() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let (chat, summarizer) = (Chat::new(vec![]), Summarizer::default());
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    let mut history = big(40);
    let mut over = said("ok");
    over.fields.insert("usage".into(), json!({"input":5000}));
    history.push(over);
    driver.history = history;
    driver.compaction = Some(&owner);

    driver
        .run(
            &h,
            1,
            TurnRequest {
                operation: OperationId::new("steer").unwrap(),
                turn: Turn::Steering("later".into()),
            },
            None,
        )
        .unwrap();

    assert_eq!(summarizer.calls(), 0);
    assert!(trace(&h, "steer").get("compactions").is_none());
}

/// A driver without an owner never compacts (tests and the offline fixture).
#[test]
fn a_driver_without_an_owner_does_not_compact() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new(vec![answer(5000)]);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = big(40);

    driver.run(&h, 1, prompt("plain", "new"), None).unwrap();

    assert_eq!(chat.seen()[0].len(), 43);
    assert!(trace(&h, "plain").get("compactions").is_none());
}

/// A dedicated summary model writes the summary, the chat model is asked only
/// for the answer, and the next start restores the compacted chat.
#[test]
fn an_automatic_summary_uses_the_dedicated_model_and_is_durable() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let (chat, unused, dedicated) = (
        Chat::new(vec![answer(12), answer(12)]),
        Summarizer::default(),
        Summarizer::default(),
    );
    let active = Model {
        context_window: 1000,
        ..Model::new("test", "main")
    };
    let owner = Owner::new(active, &unused).with_auxiliary(Model::new("test", "aux"), &dedicated);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = (0..8)
        .map(|i| user(format!("{i}{}", "x".repeat(700))))
        .collect();
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("first", "new"), None).unwrap();

    assert_eq!((dedicated.calls(), unused.calls()), (1, 0));
    assert_eq!(chat.seen().len(), 1);
    drop(h);
    let h = session(dir.path(), true);
    Driver::new(&chat, &Echo)
        .run(&h, 1, prompt("next", "more"), None)
        .unwrap();
    let seen = chat.seen();
    assert!(seen[1][0].text().contains("checkpoint"));
    assert!(seen[1][0].text().contains(compaction::END));
    assert!(seen[1].len() < 10);
}

/// The summary in the settled record is the summary the context holds, so
/// what the chat file gets is what the model continues from. That also holds
/// when the summary text had something the output masking hides: the text is
/// cleaned once, when the summary is made.
#[test]
fn the_recorded_summary_is_the_one_the_context_holds() {
    struct Leaky;
    impl runtime::Model for Leaky {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            Response {
                message: said("## Goal\ncheckpoint\npassword=hunter2-secret-value"),
                events: vec!["start", "text_delta", "done"],
            }
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new(vec![answer(100)]);
    let owner = Owner::new(window(), &Leaky);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = big(40);
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("exact", "next"), None).unwrap();

    let record = trace(&h, "exact");
    let saved = record["compactions"][0]["summary"]["summary"]
        .as_str()
        .expect("recorded");
    let seen = chat.seen();
    let held = seen[0][0].text();
    assert!(saved.contains("checkpoint"), "{saved}");
    assert!(held.contains(saved), "{held}\n---\n{saved}");
    assert!(!held.contains("hunter2-secret-value"), "{held}");
}

fn has_error(messages: &[Message]) -> bool {
    messages
        .iter()
        .any(|m| m.fields.get("stop_reason") == Some(&json!("error")))
}

/// Acceptance 2: the provider refuses a request as too long. The refusal
/// leaves the context, a compaction is forced, and the call is repeated in
/// the same run (`tests/test_app_integration.py:1075`).
#[test]
fn an_overflow_error_is_removed_and_the_call_repeated_on_a_compacted_chat() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new(vec![refused(OVERFLOW), answer(100)]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    // Under the trigger by the estimate, so only the refusal can compact.
    driver.history = short();
    driver.compaction = Some(&owner);

    driver
        .run(&h, 1, prompt("over", "continue after overflow"), None)
        .unwrap();

    let seen = chat.seen();
    assert_eq!(seen.len(), 2, "the refused call and one repeat");
    assert!(!seen[0].iter().any(is_summary), "nothing compacted before");
    assert_eq!(summarizer.calls(), 1, "forced by the refusal");
    assert!(is_summary(&seen[1][0]), "{:?}", seen[1][0]);
    assert!(!has_error(&seen[1]), "the refusal is not sent back");
    assert_eq!(seen[1].last().unwrap().text(), "continue after overflow");
    let record = trace(&h, "over");
    assert_eq!(record["result"], "ok");
    // The file keeps the refusal; the compaction comes after it.
    let transcript = record["transcript"].as_array().unwrap();
    assert_eq!(transcript.len(), 3, "prompt, refusal, answer");
    assert_eq!(transcript[1]["stop_reason"], "error");
    let compactions = record["compactions"].as_array().expect("recorded");
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0]["at"], 2);
    assert_eq!(
        compactions[0]["context"], 7,
        "six earlier messages and the prompt, without the refusal"
    );
    let kept = compactions[0]["firstKept"].as_u64().unwrap() as usize;
    assert!(kept > 0 && kept < 7, "{kept}");
    assert_eq!(seen[1].len() - 1, 7 - kept, "the summary and the kept tail");
    let ledger = owner.ledger();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].trigger.as_str(), "overflow");
    assert!(ledger[0].compressed);

    // A new process: the chat continues without the refusal.
    drop(h);
    let h = session(dir.path(), true);
    let next = Chat::new(vec![answer(100)]);
    Driver::new(&next, &Echo)
        .run(&h, 1, prompt("after", "and then"), None)
        .unwrap();
    let seen = next.seen();
    assert!(is_summary(&seen[0][0]));
    assert!(!has_error(&seen[0]));
}

/// Acceptance 2, the bound: a provider that keeps refusing is asked again at
/// most three times, one recovery a run (`waing/app.py:731-748`), until an
/// answer arrives. A chat that already holds a summary is repeated unchanged.
#[test]
fn a_provider_that_keeps_refusing_is_asked_again_at_most_three_times() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new((0..4).map(|_| refused(OVERFLOW)).collect());
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = short();
    driver.compaction = Some(&owner);

    // Run 1: refused, compacted, repeated, refused again. No second recovery.
    driver.run(&h, 1, prompt("r1", "first"), None).unwrap();
    assert_eq!(chat.seen().len(), 2);
    assert_eq!(summarizer.calls(), 1);
    // Runs 2 and 3: the chat ends in a refusal, so each recovers before its
    // prompt and repeats the failed question; the new prompt is not sent
    // (`tests/test_app_integration.py:1252` pins this for an output cap).
    let mut later = Driver::new(&chat, &Echo);
    later.compaction = Some(&owner);
    later.run(&h, 1, prompt("r2", "second"), None).unwrap();
    later.run(&h, 1, prompt("r3", "third"), None).unwrap();
    let seen = chat.seen();
    assert_eq!(seen.len(), 4, "one call and three repeats");
    for request in &seen[1..] {
        assert!(is_summary(&request[0]));
        assert!(!has_error(request));
        assert_eq!(request.last().unwrap().text(), "first");
    }
    assert_eq!(
        seen[2], seen[1],
        "repeated unchanged: nothing new to compact"
    );
    assert_eq!(summarizer.calls(), 1);
    // Run 4: three recoveries are spent. The refusal leaves the context and
    // the model is not asked.
    later.run(&h, 1, prompt("r4", "fourth"), None).unwrap();
    assert_eq!(chat.seen().len(), 4);
    assert!(trace(&h, "r4")["transcript"].as_array().unwrap().is_empty());
    let triggers: Vec<_> = owner
        .ledger()
        .iter()
        .map(|e| (e.trigger.as_str(), e.compressed, e.stop_reason.clone()))
        .collect();
    assert_eq!(
        triggers,
        [
            ("overflow", true, None),
            ("overflow", false, Some("protected_recent_context".into())),
            ("overflow", false, Some("protected_recent_context".into())),
        ]
    );
}

/// Acceptance 2, the output cap: the provider says how many output tokens
/// are free. The limit is lowered, the call repeated, and nothing compacts
/// (`tests/test_app_integration.py:1252`).
#[test]
fn an_output_cap_error_lowers_the_limit_and_continues_without_compacting() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new(vec![refused(OUTPUT_CAP), answer(100)]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(
        Model {
            max_tokens: 8192,
            ..window()
        },
        &summarizer,
    );
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = short();
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("cap", "go"), None).unwrap();

    assert_eq!(chat.limits(), [100]);
    let seen = chat.seen();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[1], seen[0], "the same request, without the refusal");
    assert_eq!(summarizer.calls(), 0);
    assert_eq!(owner.status().compressions, 0);
    let record = trace(&h, "cap");
    assert_eq!(record["result"], "ok");
    assert!(record.get("compactions").is_none());
}

/// The reference's own case (`tests/test_app_integration.py:1252-1300`): a
/// chat that ends in an output-cap refusal is recovered before the next
/// prompt, and that run answers the question that failed. One model call.
#[test]
fn a_chat_that_ends_in_an_output_cap_error_is_recovered_before_the_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let chat = Chat::new(vec![answer(100)]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(
        Model {
            max_tokens: 8192,
            ..window()
        },
        &summarizer,
    );
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = vec![user("finish the scan"), msg(refused(OUTPUT_CAP))];
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("hi", "hi"), None).unwrap();

    assert_eq!(chat.limits(), [100]);
    let seen = chat.seen();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], [user("finish the scan")]);
    assert_eq!(summarizer.calls(), 0);
    let record = trace(&h, "hi");
    assert_eq!(record["transcript"].as_array().unwrap().len(), 1);
    assert_eq!(record["result"], "ok");
}

/// A run that ends on another provider error, in a chat over the trigger, is
/// summarised whole: no tail is kept (`waing/app.py:884-906`). The next
/// prompt starts from the summary alone.
#[test]
fn a_run_that_fails_over_the_trigger_is_summarised_whole() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    // The stream wrote 3,000 tokens and then broke, for a reason that is
    // neither an overflow nor retried. Only the failed answer puts the chat
    // over the trigger, so no preflight saw it.
    let mut broken = refused("invalid api key");
    broken["content"] = json!([{"type":"text","text":"x".repeat(12_000)}]);
    let chat = Chat::new(vec![broken]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = short();
    driver.compaction = Some(&owner);

    driver.run(&h, 1, prompt("fail", "go"), None).unwrap();

    assert_eq!(chat.seen().len(), 1);
    assert_eq!(summarizer.calls(), 1);
    let record = trace(&h, "fail");
    let compactions = record["compactions"].as_array().expect("recorded");
    assert_eq!(compactions.len(), 1);
    assert_eq!(compactions[0]["at"], 2, "after the prompt and the failure");
    assert_eq!(compactions[0]["context"], 8);
    assert_eq!(compactions[0]["firstKept"], 8, "nothing is kept");
    let ledger = owner.ledger();
    assert_eq!(ledger.len(), 1);
    assert_eq!(ledger[0].trigger.as_str(), "error_context");
    assert!(ledger[0].compressed);
    assert_eq!(owner.status().compressions, 1);

    drop(h);
    let h = session(dir.path(), true);
    let next = Chat::new(vec![answer(100)]);
    Driver::new(&next, &Echo)
        .run(&h, 1, prompt("after", "and then"), None)
        .unwrap();
    let seen = next.seen();
    assert_eq!(seen[0].len(), 2, "the summary and the new prompt");
    assert!(is_summary(&seen[0][0]));
    assert_eq!(seen[0][1].text(), "and then");
}

/// `waing/app.py:735`: the third step before a prompt. A chat that ends in
/// a failed answer and is over the trigger is summarised whole before the
/// prompt is added, also when the run that failed had compacted and so left
/// it alone (`app.py:749-751`). Review of slice 3, finding 1.
#[test]
fn a_chat_that_ends_in_a_failure_is_summarised_whole_before_the_next_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let mut broken = refused("invalid api key");
    broken["content"] = json!([{"type":"text","text":"x".repeat(12_000)}]);
    let chat = Chat::new(vec![broken, answer(100)]);
    let summarizer = Summarizer::default();
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = big(12);
    driver.compaction = Some(&owner);

    // Run 1 compacts before its call; the call fails; nothing more happens.
    driver.run(&h, 1, prompt("r1", "first"), None).unwrap();
    assert_eq!(summarizer.calls(), 1);
    assert_eq!(owner.ledger().len(), 1);
    assert!(!owner.status().awaiting, "the provider error reopens preflight");

    // Run 2: summarised whole before the prompt, so the model is sent the
    // summary and the prompt.
    let mut later = Driver::new(&chat, &Echo);
    later.compaction = Some(&owner);
    later.run(&h, 1, prompt("r2", "second"), None).unwrap();
    assert_eq!(summarizer.calls(), 2);
    let seen = chat.seen();
    assert_eq!(seen[1].len(), 2, "{:?}", seen[1]);
    assert!(is_summary(&seen[1][0]));
    assert_eq!(seen[1][1].text(), "second");
    let ledger = owner.ledger();
    assert_eq!(ledger[1].trigger.as_str(), "error_context");
    assert!(ledger[1].compressed);
    let record = trace(&h, "r2");
    let compactions = record["compactions"].as_array().expect("recorded");
    assert_eq!(compactions[0]["at"], 0, "before the prompt");
    assert_eq!(compactions[0]["firstKept"], compactions[0]["context"]);

    // A new process opens the chat as the run left it.
    drop(h);
    let h = session(dir.path(), true);
    let next = Chat::new(vec![answer(100)]);
    Driver::new(&next, &Echo)
        .run(&h, 1, prompt("r3", "third"), None)
        .unwrap();
    let texts: Vec<_> = next.seen()[0].iter().map(Message::text).collect();
    assert!(is_summary(&next.seen()[0][0]));
    assert_eq!(texts[1..], ["second", "ok", "third"]);
}

// Slice 4: a summary call that fails (`compressor.py:1829-1851`, `:2016-2031`).

/// A summary model whose every request ends in this provider error.
struct Failing(&'static str);
impl runtime::Model for Failing {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        Response {
            message: msg(
                json!({"role":"assistant","content":[],"stop_reason":"error","error_message":self.0}),
            ),
            events: vec!["start", "error"],
        }
    }
}

/// Acceptance 3: the summary model fails with a server error. The chat is
/// compacted with the static fallback summary, the prompt is answered on the
/// compacted chat, and the turn's record holds the fallback for the caller
/// that saves the chat.
#[test]
fn a_failed_summary_compacts_with_the_fallback_summary_and_the_prompt_is_answered() {
    let dir = tempfile::tempdir().unwrap();
    let h = session(dir.path(), false);
    let (chat, summarizer) = (Chat::new(vec![answer(100)]), Failing("HTTP 500: upstream exploded"));
    let owner = Owner::new(window(), &summarizer);
    let mut driver = Driver::new(&chat, &Echo);
    driver.history = big(40);
    driver.compaction = Some(&owner);

    driver
        .run(&h, 1, prompt("next", "new question"), None)
        .unwrap();

    let seen = chat.seen();
    assert_eq!(seen.len(), 1, "the prompt reached the model once");
    assert!(is_summary(&seen[0][0]), "{:?}", seen[0][0]);
    let text = seen[0][0].text();
    assert!(text.contains("## Historical Task Snapshot"), "{text}");
    assert!(text.contains("Summary failure reason: HTTP 500: upstream exploded."), "{text}");
    assert_eq!(seen[0].last().unwrap().text(), "new question");
    assert!(seen[0].len() < 10, "{} messages", seen[0].len());
    let record = trace(&h, "next");
    let compactions = record["compactions"].as_array().expect("recorded");
    assert_eq!(compactions.len(), 1);
    let details = &compactions[0]["summary"]["details"];
    assert_eq!(details["summaryFallback"], true);
    assert_eq!(details["lastSummaryError"], "HTTP 500: upstream exploded");
    assert!(details["summaryCooldownUntil"].as_f64().unwrap() > 0.0);
    let ledger = owner.ledger();
    assert!(ledger[0].compressed && ledger[0].summary_fallback);
}

/// Acceptance 3, the other class, and the rollback of acceptance 6
/// (`tests/test_compaction_integration.py:474`): a summary model that cannot
/// be reached changes nothing. The prompt is answered on the whole chat, the
/// turn records no compaction, and the ledger says the attempt was aborted.
#[test]
fn a_summary_model_that_cannot_be_reached_leaves_the_chat_and_the_turn_as_they_were() {
    for error in ["provider timed out", "HTTP 401: invalid api key"] {
        let dir = tempfile::tempdir().unwrap();
        let h = session(dir.path(), false);
        // The answer reports usage over the trigger, so only the cooldown
        // stops a second attempt after the run.
        let (chat, summarizer) = (Chat::new(vec![answer(1800)]), Failing(error));
        let owner = Owner::new(window(), &summarizer);
        let mut driver = Driver::new(&chat, &Echo);
        driver.history = big(40);
        let before = driver.history.clone();
        driver.compaction = Some(&owner);

        driver
            .run(&h, 1, prompt("next", "new question"), None)
            .unwrap();

        let seen = chat.seen();
        assert_eq!(seen.len(), 1, "{error}: the prompt is still answered");
        assert_eq!(seen[0][..before.len()], before[..], "{error}: nothing was dropped");
        assert!(!seen[0].iter().any(is_summary), "{error}");
        let record = trace(&h, "next");
        assert!(
            record["compactions"].as_array().is_none_or(|c| c.is_empty()),
            "{error}: {}",
            record["compactions"]
        );
        let ledger = owner.ledger();
        let reasons: Vec<_> = ledger.iter().map(|e| e.stop_reason.as_deref()).collect();
        assert_eq!(reasons, [Some("aborted"), Some("cooldown")], "{error}");
        assert_eq!(owner.status().compressions, 0);
    }
}
