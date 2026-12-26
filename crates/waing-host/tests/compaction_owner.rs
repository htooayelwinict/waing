//! The compaction owner decides every trigger (K1). Each test names the
//! Python test it mirrors in `tests/test_compaction_timing.py`.
use serde_json::{Value, json};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
};
use waing_host::{
    compaction,
    compaction_owner::{Clock, Event, Owner, Recovered, Trigger},
    context,
    contracts::Message,
    r#loop::Response,
    models::Model,
    runtime,
};

fn msg(v: Value) -> Message {
    serde_json::from_value(v).unwrap()
}
fn user(text: impl Into<String>) -> Message {
    msg(json!({"role":"user","content":text.into(),"timestamp":1}))
}
/// An answer whose provider reported `input` prompt tokens.
fn answer(input: Option<u64>) -> Message {
    let mut m = msg(
        json!({"role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"stop"}),
    );
    if let Some(n) = input {
        m.fields.insert("usage".into(), json!({"input":n}));
    }
    m
}
/// Python's `_big_messages`: a goal, `n` long turns and the latest message.
fn big(n: usize, size: usize) -> Vec<Message> {
    let mut all = vec![user("goal")];
    all.extend((0..n).map(|i| user(format!("m{i} ").repeat(size))));
    all.push(user("latest"));
    all
}
fn rough(history: &[Message]) -> u64 {
    compaction::provider_history(history)
        .iter()
        .map(context::estimate)
        .sum::<usize>() as u64
}
/// Python's test manager: a 2,000 token window, so the trigger is 1,700.
fn model() -> Model {
    Model {
        context_window: 2000,
        ..Model::new("test", "main")
    }
}
/// Answers every summary request with `reply` and keeps the prompts.
struct Summarizer {
    reply: &'static str,
    prompts: Mutex<Vec<String>>,
    /// While set, every request ends in this provider error.
    error: Mutex<Option<String>>,
}
impl Summarizer {
    fn new(reply: &'static str) -> Self {
        Self {
            reply,
            prompts: Mutex::default(),
            error: Mutex::default(),
        }
    }
    fn failing(error: &str) -> Self {
        let s = Self::new(SUMMARY);
        s.fail(Some(error));
        s
    }
    fn fail(&self, error: Option<&str>) {
        *self.error.lock().unwrap() = error.map(str::to_owned);
    }
    fn calls(&self) -> usize {
        self.prompts.lock().unwrap().len()
    }
}
impl runtime::Model for Summarizer {
    fn respond(&self, history: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        self.prompts.lock().unwrap().push(history[0].text());
        if let Some(error) = self.error.lock().unwrap().clone() {
            return Response {
                message: msg(
                    json!({"role":"assistant","content":[],"stop_reason":"error","error_message":error}),
                ),
                events: vec!["start", "error"],
            };
        }
        Response {
            message: msg(
                json!({"role":"assistant","content":[{"type":"text","text":self.reply}],"stop_reason":"stop"}),
            ),
            events: vec!["start", "text_delta", "done"],
        }
    }
}
const SUMMARY: &str = "## Goal\nshort";
/// Both clocks, moved by the test: monotonic seconds, and the wall clock
/// 1,800,000,000 s ahead of them.
fn clock(now: &Arc<Mutex<f64>>) -> Clock {
    let (monotonic, wall) = (now.clone(), now.clone());
    Clock {
        monotonic: Box::new(move || *monotonic.lock().unwrap()),
        wall: Box::new(move || 1_800_000_000.0 + *wall.lock().unwrap()),
        date: Some(Box::new(|| "2026-12-18".into())),
    }
}
fn idle() -> AtomicBool {
    AtomicBool::new(false)
}

/// `test_preflight_compresses_over_threshold_then_defers` (:30) and
/// `test_preflight_compacts_once_and_preserves_latest_turn_for_next_call` (:79).
#[test]
fn preflight_compacts_once_over_the_trigger_then_waits_for_real_usage() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    let before = history.clone();

    let done = owner.preflight(&mut history, &idle());

    let kept = done
        .expect("a transcript over the trigger compacts")
        .first_kept;
    assert!(history.len() < before.len());
    assert_eq!(history[0].role, "compactionSummary");
    assert!(
        history[0].fields["summary"]
            .as_str()
            .unwrap()
            .contains("short")
    );
    assert_eq!(
        history[1..],
        before[kept..],
        "the kept tail is the raw suffix"
    );
    assert_eq!(history.last().unwrap().text(), "latest");
    let status = owner.status();
    assert!(status.awaiting);
    assert_eq!(status.compressions, 1);

    let compacted = history.clone();
    assert!(owner.preflight(&mut history, &idle()).is_none());
    assert_eq!(history, compacted);
    assert_eq!(summarizer.calls(), 1);
    assert_eq!(owner.status().compressions, 1);
}

/// `test_preflight_records_compression_ledger_entry` (:57).
#[test]
fn preflight_records_a_ledger_entry() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    let before = rough(&history);

    let done = owner.preflight(&mut history, &idle()).unwrap();

    let ledger = owner.ledger();
    let entry = ledger.last().unwrap();
    assert_eq!(entry.trigger, Trigger::Preflight);
    assert_eq!(entry.tokens_before, before);
    assert_eq!(entry.tokens_after, rough(&history));
    assert!(entry.compressed);
    assert!(entry.estimated_after);
    assert!(!entry.summary_fallback);
    assert_eq!(entry.summary_model_requested.as_deref(), Some("test/main"));
    assert_eq!(entry.summary_model_used.as_deref(), Some("test/main"));
    assert!(!entry.summary_model_fallback);
    assert_eq!(entry.summary_model_error, None);
    assert_eq!(entry.stop_reason, None);
    assert_eq!(entry.first_kept_message_index, Some(done.first_kept));
    assert_eq!(entry.error, None);
}

/// `test_preflight_below_threshold_does_not_call_summarizer` (:100).
#[test]
fn preflight_below_the_trigger_does_nothing() {
    let summarizer = Summarizer::new("## Goal\nshould not run");
    let owner = Owner::new(model(), &summarizer);
    let mut history = vec![user("goal"), user("latest")];
    let before = history.clone();

    assert!(owner.preflight(&mut history, &idle()).is_none());

    assert_eq!(history, before);
    assert_eq!(summarizer.calls(), 0);
    assert_eq!(owner.status().compressions, 0);
    assert!(owner.ledger().is_empty());
}

/// `test_post_response_sentinel_minus_one_treated_as_zero` (:116): an answer
/// without reported usage counts as zero prompt tokens.
#[test]
fn post_response_without_usage_does_not_compact() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    history.push(answer(None));
    let before = history.clone();

    assert!(owner.post_response(&mut history, &idle()).is_none());

    assert_eq!(history, before);
    assert!(!owner.status().awaiting);
    assert_eq!(summarizer.calls(), 0);
}

/// `test_post_response_real_tokens_compresses` (:124) and
/// `test_post_response_compaction_noops_on_immediate_recheck_after_summary` (:131).
#[test]
fn post_response_compacts_on_real_usage_and_not_again_with_nothing_new() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    history.push(answer(Some(5000)));
    let before = history.len();

    let first = owner.post_response(&mut history, &idle());

    assert!(first.is_some());
    assert!(history.len() < before);
    assert_eq!(history.last().unwrap().role, "assistant");
    let entry = owner.ledger().pop().unwrap();
    assert_eq!(entry.trigger, Trigger::PostResponse);
    assert_eq!(
        entry.tokens_before,
        rough(&big(40, 200)) + rough(&[answer(Some(5000))])
    );

    let compacted = history.clone();
    assert!(owner.post_response(&mut history, &idle()).is_none());
    assert_eq!(history, compacted);
    assert_eq!(summarizer.calls(), 1);
    assert_eq!(owner.status().compressions, 1);
    let entry = owner.ledger().pop().unwrap();
    assert!(!entry.compressed);
    assert_eq!(
        entry.stop_reason.as_deref(),
        Some("protected_recent_context")
    );
}

/// Python skips post-response after an `error` or `aborted` answer
/// (`waing/app.py:851-856`).
#[test]
fn post_response_ignores_a_failed_answer() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    for reason in ["error", "aborted"] {
        let mut history = big(40, 200);
        let mut failed = answer(Some(5000));
        failed.fields.insert("stop_reason".into(), json!(reason));
        history.push(failed);
        assert!(
            owner.post_response(&mut history, &idle()).is_none(),
            "{reason}"
        );
    }
    assert_eq!(summarizer.calls(), 0);
    assert!(owner.ledger().is_empty());
}

/// `waing/coding_agent/compaction_coordinator.py:307-373`, `:720-752`: begin
/// and end are reported only for an attempt, with reason `threshold`.
#[test]
fn an_attempt_reports_its_begin_and_end() {
    let summarizer = Summarizer::new(SUMMARY);
    let seen = Mutex::new(vec![]);
    let observer = |e: &Event| seen.lock().unwrap().push(e.clone());
    let owner = Owner::new(model(), &summarizer).with_events(&observer);

    let mut small = vec![user("goal"), user("latest")];
    owner.preflight(&mut small, &idle());
    assert!(seen.lock().unwrap().is_empty());

    let mut history = big(40, 200);
    owner.preflight(&mut history, &idle());
    assert_eq!(
        *seen.lock().unwrap(),
        [
            Event::Start {
                reason: "threshold"
            },
            Event::End {
                reason: "threshold",
                compacted: true,
                aborted: false,
                will_retry: false,
                error: None,
            },
        ]
    );
}

/// Acceptance 3 (`compressor.py:1829-1851`, `:2016-2031`, `timing.py:359-368`,
/// `:402-411`): a summary call that fails for a reason other than access
/// writes the static fallback summary, and no summary is asked for again for
/// 600 s.
#[test]
fn a_summary_that_fails_writes_the_fallback_summary_and_none_is_asked_for_600_seconds() {
    for (summarizer, reason) in [
        (
            Summarizer::new(""),
            "Context compression LLM returned empty content",
        ),
        (
            Summarizer::failing("HTTP 500: upstream exploded"),
            "HTTP 500: upstream exploded",
        ),
    ] {
        let now = Arc::new(Mutex::new(100.0));
        let seen = Mutex::new(vec![]);
        let observer = |e: &Event| seen.lock().unwrap().push(e.clone());
        let owner = Owner::new(model(), &summarizer)
            .with_clock(clock(&now))
            .with_events(&observer);
        let mut history = big(40, 200);
        let before = history.clone();

        let done = owner.preflight(&mut history, &idle()).expect(reason);

        assert_eq!(summarizer.calls(), 1);
        assert_eq!(history[0].role, "compactionSummary");
        assert_eq!(history[1..], before[done.first_kept..]);
        let summary = history[0].fields["summary"].as_str().unwrap();
        assert!(summary.starts_with("## Historical Task Snapshot\n"), "{summary}");
        assert!(
            summary.contains(&format!(
                "this is a best-effort deterministic fallback for {} compacted message(s). Summary failure reason: {reason}.",
                done.first_kept
            )),
            "{summary}"
        );
        let details = &history[0].fields["details"];
        assert_eq!(details["summaryFallback"], true);
        assert_eq!(details["lastSummaryError"], reason);
        assert_eq!(details["summaryCooldownUntil"], 1_800_000_700.0);
        let entry = owner.ledger().pop().unwrap();
        assert!(entry.compressed && entry.summary_fallback);
        assert_eq!((entry.stop_reason, entry.error), (None, None));
        // A fallback is a compaction: its end carries no failure text.
        assert_eq!(
            seen.lock().unwrap().last(),
            Some(&Event::End {
                reason: "threshold",
                compacted: true,
                aborted: false,
                will_retry: false,
                error: None,
            })
        );

        // The chat grows over the trigger again while the cooldown runs.
        history.extend(big(40, 200));
        history.push(answer(Some(1800)));
        *now.lock().unwrap() = 699.0;
        assert!(owner.post_response(&mut history, &idle()).is_none());
        assert!(owner.preflight(&mut history, &idle()).is_none());
        assert_eq!(summarizer.calls(), 1, "still cooling down");
        let ledger = owner.ledger();
        let skipped: Vec<_> = ledger[1..].iter().map(|e| e.stop_reason.as_deref()).collect();
        assert_eq!(skipped, [Some("cooldown"), Some("cooldown")]);
        assert!(ledger[1..].iter().all(|e| e.tokens_before == e.tokens_after));

        *now.lock().unwrap() = 700.0;
        owner.post_response(&mut history, &idle());
        assert_eq!(summarizer.calls(), 2, "the cooldown has passed");
    }
}

/// Acceptance 3, the other class (`compressor.py:128-166`, `:2016-2024`;
/// `test_network_failed_auto_compaction_preserves_session_and_emits_aborted_end`,
/// `tests/test_compaction_integration.py:474`): a summary model that refuses
/// the key or cannot be reached leaves the chat as it is. The attempt ends
/// aborted and the cooldown starts.
#[test]
fn a_refused_or_unreachable_summary_model_keeps_the_chat_and_ends_aborted() {
    for error in [
        "provider timed out",
        "HTTP 401: invalid api key",
        "HTTP 403: Forbidden",
        "Connection refused (os error 61)",
    ] {
        let summarizer = Summarizer::failing(error);
        let now = Arc::new(Mutex::new(100.0));
        let seen = Mutex::new(vec![]);
        let observer = |e: &Event| seen.lock().unwrap().push(e.clone());
        let owner = Owner::new(model(), &summarizer)
            .with_clock(clock(&now))
            .with_events(&observer);
        let mut history = big(40, 200);
        let before = history.clone();

        assert!(owner.preflight(&mut history, &idle()).is_none(), "{error}");

        assert_eq!(history, before, "{error}");
        assert_eq!(owner.status().compressions, 0);
        let entry = owner.ledger().pop().unwrap();
        assert_eq!(entry.stop_reason.as_deref(), Some("aborted"), "{error}");
        assert_eq!(entry.summary_model_error.as_deref(), Some(error));
        assert_eq!(entry.error, None);
        assert_eq!(
            *seen.lock().unwrap(),
            [
                Event::Start {
                    reason: "threshold"
                },
                Event::End {
                    reason: "threshold",
                    compacted: false,
                    aborted: true,
                    will_retry: false,
                    error: None,
                },
            ],
            "{error}"
        );
        *now.lock().unwrap() = 699.0;
        assert!(owner.preflight(&mut history, &idle()).is_none());
        assert_eq!(summarizer.calls(), 1, "still cooling down");
        assert_eq!(
            owner.ledger().pop().unwrap().stop_reason.as_deref(),
            Some("cooldown")
        );
        // The user fixes the key: after the cooldown the chat compacts.
        summarizer.fail(None);
        *now.lock().unwrap() = 700.0;
        assert!(owner.preflight(&mut history, &idle()).is_some());
    }
}

/// K1-S2-5 (`compressor.py:844-856`, `session_persistence.py:135-141`): the
/// cooldown is written with the fallback summary as a wall-clock time, and a
/// chat that is opened again honours what is left of it.
#[test]
fn a_reopened_chat_honours_what_is_left_of_the_cooldown() {
    let summarizer = Summarizer::failing("HTTP 500: upstream exploded");
    let now = Arc::new(Mutex::new(100.0));
    let first = Owner::new(model(), &summarizer).with_clock(clock(&now));
    let mut history = big(40, 200);
    first.preflight(&mut history, &idle()).expect("a fallback");
    history.extend(big(40, 200));
    history.push(answer(Some(1800)));
    summarizer.fail(None);

    // The app starts again 300 s later: a new owner, the saved chat.
    *now.lock().unwrap() = 400.0;
    let reopened = Owner::new(model(), &summarizer).with_clock(clock(&now));
    assert!(reopened.post_response(&mut history, &idle()).is_none());
    assert!(reopened.preflight(&mut history, &idle()).is_none());
    assert_eq!(summarizer.calls(), 1, "300 s of the cooldown are left");
    let reasons: Vec<_> = reopened.ledger().into_iter().map(|e| e.stop_reason).collect();
    assert_eq!(reasons, [Some("cooldown".to_owned()), Some("cooldown".to_owned())]);

    *now.lock().unwrap() = 700.0;
    assert!(reopened.preflight(&mut history, &idle()).is_some());
    assert_eq!(summarizer.calls(), 2);

    // A cooldown that ran out before the chat was opened is not started again.
    let mut old = big(40, 200);
    summarizer.fail(Some("HTTP 500: upstream exploded"));
    *now.lock().unwrap() = 1000.0;
    Owner::new(model(), &summarizer)
        .with_clock(clock(&now))
        .preflight(&mut old, &idle())
        .expect("a fallback");
    old.extend(big(40, 200));
    summarizer.fail(None);
    *now.lock().unwrap() = 1600.0;
    let later = Owner::new(model(), &summarizer).with_clock(clock(&now));
    assert!(later.preflight(&mut old, &idle()).is_some());
}

/// Option B of the ruling on slice 4: three summaries in a row fail. Each
/// fallback summary holds one "## Previous Summary" section of at most 2,000
/// characters, newest first, and the first summary's fact is still in the
/// third.
#[test]
fn three_fallbacks_in_a_row_carry_one_bounded_previous_summary() {
    let summarizer = Summarizer::new("## Goal\nKeep PRIOR-FACT-17 in mind.");
    let now = Arc::new(Mutex::new(100.0));
    let owner = Owner::new(model(), &summarizer).with_clock(clock(&now));
    let mut history = big(40, 200);
    owner.preflight(&mut history, &idle()).expect("a summary");
    summarizer.fail(Some("HTTP 500: upstream exploded"));
    let mut sizes = vec![];
    for round in 0..5 {
        *now.lock().unwrap() += 1000.0;
        // Real usage that fits: the compaction before this one was enough.
        history.push(answer(Some(10)));
        assert!(owner.post_response(&mut history, &idle()).is_none());
        history.extend((0..40).map(|i| user(format!("round{round} turn{i} ").repeat(60))));
        history.push(answer(Some(1800)));
        owner.post_response(&mut history, &idle()).expect("a fallback");
        let summary = history[0].fields["summary"].as_str().unwrap().to_owned();
        assert_eq!(history[0].fields["details"]["summaryFallback"], true);
        let (python, carried) = summary
            .split_once("\n\n## Previous Summary\n")
            .unwrap_or_else(|| panic!("round {round} carries nothing:\n{summary}"));
        assert!(python.contains("## Critical Context\n"));
        assert!(!carried.contains("## Previous Summary"), "nested in round {round}");
        assert!(!carried.contains("## Critical Context"), "nested in round {round}");
        assert!(carried.chars().count() <= 2000, "round {round}");
        // The first summary's fact outlives three fallbacks. After that the
        // section fills up and the oldest text falls off its end.
        if round < 3 {
            assert!(carried.contains("PRIOR-FACT-17"), "round {round}:\n{carried}");
        }
        if round > 0 {
            // Newest first: the turns the fallback before this one dropped
            // stand in front of everything older.
            let newest = format!("round{} turn", round - 1);
            let at = carried.find(&newest).unwrap_or_else(|| panic!("{carried}"));
            for older in (0..round - 1).map(|r| format!("round{r} turn")).chain(["PRIOR-FACT-17".into()]) {
                assert!(carried.find(&older).is_none_or(|old| at < old), "round {round}: {older}");
            }
        }
        sizes.push(carried.chars().count());
    }
    assert!(sizes.iter().all(|n| *n <= 2000), "{sizes:?}");
    assert!(sizes[4] > 1500, "five rounds fill the section: {sizes:?}");
}

/// A cancelled turn never starts a summary and never changes the chat.
#[test]
fn a_cancelled_turn_does_not_compact() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    let before = history.clone();
    let cancel = AtomicBool::new(true);

    assert!(owner.preflight(&mut history, &cancel).is_none());

    assert_eq!(history, before);
    assert_eq!(summarizer.calls(), 0);
    assert!(owner.ledger().is_empty());
}

/// `waing/app.py:65`, `:1047-1051`: a model that reports no context window is
/// measured against 32,000 tokens (trigger 27,200).
#[test]
fn a_model_without_a_window_compacts_against_32000() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(Model::new("test", "unknown"), &summarizer);
    assert_eq!(owner.status().trigger, 27_200);
}

/// The summary prompt anchors on today's date (`compressor.py` temporal
/// anchoring): the clock's date, or the UTC date of its wall time.
#[test]
fn the_summary_prompt_carries_the_date() {
    for (date, expected) in [
        (Some("2026-12-18"), "The current date is 2026-12-18."),
        (None, "The current date is 2027-01-15."),
    ] {
        let summarizer = Summarizer::new(SUMMARY);
        let owner = Owner::new(model(), &summarizer).with_clock(Clock {
            monotonic: Box::new(|| 0.0),
            wall: Box::new(|| 1_800_000_000.0),
            date: date
                .map(|d| Box::new(move || d.to_owned()) as Box<dyn Fn() -> String + Send + Sync>),
        });
        owner.preflight(&mut big(40, 200), &idle());
        let prompts = summarizer.prompts.lock().unwrap();
        assert!(prompts[0].contains(expected), "{expected}");
    }
}

/// `test_compaction_integration.py:1157`: a dedicated summary model is asked
/// first and recorded; when it fails, the chat's model writes the summary.
#[test]
fn a_dedicated_summary_model_is_tried_first_and_the_chat_model_is_the_fallback() {
    let aux = Model {
        context_window: 100_000,
        ..Model::new("test", "aux")
    };
    let (main, good) = (Summarizer::new(SUMMARY), Summarizer::new(SUMMARY));
    let owner = Owner::new(model(), &main).with_auxiliary(aux.clone(), &good);
    owner.preflight(&mut big(40, 200), &idle()).unwrap();
    assert_eq!((good.calls(), main.calls()), (1, 0));
    let entry = owner.ledger().pop().unwrap();
    assert_eq!(entry.summary_model_requested.as_deref(), Some("test/aux"));
    assert_eq!(entry.summary_model_used.as_deref(), Some("test/aux"));
    assert!(!entry.summary_model_fallback);

    let (main, broken) = (Summarizer::new(SUMMARY), Summarizer::new(""));
    let owner = Owner::new(model(), &main).with_auxiliary(aux, &broken);
    owner.preflight(&mut big(40, 200), &idle()).unwrap();
    assert_eq!((broken.calls(), main.calls()), (1, 1));
    let entry = owner.ledger().pop().unwrap();
    assert_eq!(entry.summary_model_requested.as_deref(), Some("test/aux"));
    assert_eq!(entry.summary_model_used.as_deref(), Some("test/main"));
    assert!(entry.summary_model_fallback);
}

/// `waing/app.py:888-892`: a provider error after a compaction is not proof
/// that the compacted request fit, so the next preflight may compact again.
/// An aborted answer changes nothing.
#[test]
fn an_error_answer_after_a_compaction_reopens_preflight() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    assert!(owner.preflight(&mut history, &idle()).is_some());
    assert!(owner.status().awaiting);

    // The chat grows over the trigger again.
    history.extend(big(40, 200));
    let mut stopped = answer(None);
    stopped
        .fields
        .insert("stop_reason".into(), json!("aborted"));
    history.push(stopped);
    assert!(owner.post_response(&mut history, &idle()).is_none());
    assert!(owner.status().awaiting, "an aborted answer keeps the wait");
    assert!(owner.preflight(&mut history, &idle()).is_none());

    let mut failed = answer(None);
    failed.fields.insert("stop_reason".into(), json!("error"));
    history.push(failed);
    assert!(owner.post_response(&mut history, &idle()).is_none());
    assert!(!owner.status().awaiting);
    assert!(owner.preflight(&mut history, &idle()).is_some());
    assert_eq!(summarizer.calls(), 2);
}

/// R2-B of the independent review of gate 25.04: the same chat, window and
/// earlier state give the decision Python gives, and the decision is made
/// before a summary is requested. `tests/reference/trigger.py` records
/// `CompactionManager` on a compressor built as the app builds it; each
/// scenario replays its steps on one chat here. Slice 4 adds what each step
/// wrote to the ledger (acceptance 6), the count of ineffective compactions
/// (acceptance 4, and the strike for a summary with nothing after it,
/// `compressor.py:1823-1827`), failing summary calls and the 600 s cooldown.
#[test]
fn reference_trigger_decisions() {
    let record: Value = serde_json::from_str(include_str!("reference/trigger.json")).unwrap();
    let scenarios = record.as_array().unwrap();
    assert!(scenarios.len() >= 11, "the record is incomplete");
    let mut diffs = vec![];
    for s in scenarios {
        let summarizer = Summarizer::new(SUMMARY);
        let (starts, asked_at_start) = (AtomicUsize::new(0), AtomicUsize::new(0));
        let observer = |e: &Event| {
            if matches!(e, Event::Start { .. }) {
                starts.fetch_add(1, SeqCst);
                asked_at_start.store(summarizer.calls(), SeqCst);
            }
        };
        let active = Model {
            context_window: s["window"].as_u64().unwrap() as _,
            ..Model::new("test", "main")
        };
        let now = Arc::new(Mutex::new(100.0));
        let owner = Owner::new(active, &summarizer)
            .with_events(&observer)
            .with_clock(clock(&now));
        let mut history = vec![];
        let mut got = vec![];
        let mut early = false;
        for step in s["steps"].as_array().unwrap() {
            let number = |i: usize| step[i].as_u64().unwrap();
            match step[0].as_str().unwrap() {
                "add" => {
                    (0..number(1)).for_each(|_| history.push(user("x".repeat(number(2) as usize))))
                }
                "answer" => history.push(msg(json!({"role":"assistant",
                    "content":[{"type":"text","text":"x"}],"stop_reason":"stop",
                    "usage":{"input":number(1)}}))),
                "usage" => {
                    let last = history.iter_mut().rev().find(|m| m.role == "assistant");
                    last.unwrap()
                        .fields
                        .insert("usage".into(), json!({"input":number(1)}));
                }
                "fail" => summarizer.fail(step[1].as_str()),
                "ok" => summarizer.fail(None),
                "clock" => *now.lock().unwrap() += number(1) as f64,
                kind => {
                    let (before, asked) = (starts.load(SeqCst), summarizer.calls());
                    let written = owner.ledger().len();
                    let done = match kind {
                        "preflight" => owner.preflight(&mut history, &idle()),
                        "response" => owner.post_response(&mut history, &idle()),
                        other => panic!("unknown step {other}"),
                    };
                    let decided = starts.load(SeqCst) > before;
                    early |= decided && asked_at_start.load(SeqCst) != asked;
                    let reasons: Vec<_> = owner.ledger()[written..]
                        .iter()
                        .map(|e| e.stop_reason.clone())
                        .collect();
                    got.push(json!([decided, done.is_some(), reasons, owner.status().strikes]));
                }
            }
        }
        let trigger = owner.status().trigger;
        if json!(trigger) != s["trigger"] || json!(got) != s["results"] || early {
            diffs.push(format!(
                "{}: trigger {trigger} want {}, decisions {} want {}, summary asked before the decision: {early}",
                s["name"],
                s["trigger"],
                json!(got),
                s["results"]
            ));
        }
    }
    assert!(diffs.is_empty(), "{}", diffs.join("\n"));
}

// Slice 3: what follows a provider error (`waing/app.py:731-751`, `:866-930`).

/// The provider refused the request with this text.
fn refused(error: &str) -> Message {
    msg(json!({"role":"assistant","content":[],"stop_reason":"error","error_message":error}))
}
const OVERFLOW: &str = "prompt is too long: 213462 tokens > 200000 maximum";
const OUTPUT_CAP: &str =
    "max_tokens: 8192 > context_window: 2000 - input_tokens: 1900 = available_tokens: 100";
/// A client that sends no output limit.
fn no_limit(_: u64) -> bool {
    false
}
fn has_error(history: &[Message]) -> bool {
    history
        .iter()
        .any(|m| m.fields.get("stop_reason") == Some(&json!("error")))
}

/// `test_overflow_recovery_force_and_bounded` (:246),
/// `test_overflow_recovery_arms_post_compaction_real_usage_verification` (:262)
/// and `test_overflow_recovery_retries_once_with_already_compacted_transcript_and_stops`
/// (:283): the refusal leaves the chat, a compaction is forced, and a chat
/// that already holds a summary is asked again as it is. Three times at most,
/// until an answer arrives.
#[test]
fn an_overflow_forces_a_compaction_at_most_three_times_until_an_answer_arrives() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    history.push(refused(OVERFLOW));

    let first = owner
        .recover(&mut history, &idle(), &no_limit)
        .expect("an overflow is recovered");

    assert!(first.again);
    assert_eq!(first.context, 42, "the chat without the refusal");
    let kept = first.first_kept.expect("compacted");
    assert_eq!(history[0].role, "compactionSummary");
    assert_eq!(history[1..], big(40, 200)[kept..]);
    assert!(!has_error(&history));
    assert!(owner.status().awaiting, "the repeat waits for real usage");
    let entry = owner.ledger().pop().unwrap();
    assert_eq!(entry.trigger, Trigger::Overflow);
    assert!(entry.compressed);
    assert!(!entry.estimated_after, "`timing.py:475-481`");

    let compacted = history.clone();
    for _ in 0..2 {
        history.push(refused(OVERFLOW));
        let again = owner.recover(&mut history, &idle(), &no_limit).unwrap();
        assert_eq!(
            again,
            Recovered {
                again: true,
                context: compacted.len(),
                first_kept: None
            }
        );
        assert_eq!(history, compacted, "asked again as it is");
    }
    history.push(refused(OVERFLOW));
    let spent = owner.recover(&mut history, &idle(), &no_limit).unwrap();
    assert!(!spent.again, "three recoveries are spent");
    assert_eq!(history, compacted, "the refusal still leaves the chat");
    assert_eq!(summarizer.calls(), 1);
    assert_eq!(owner.ledger().len(), 3, "the fourth is not an attempt");

    // `compaction_coordinator.py:443-444`: an answer starts the count again.
    history.push(answer(Some(100)));
    assert!(owner.post_response(&mut history, &idle()).is_none());
    history.extend([user("next"), refused(OVERFLOW)]);
    assert!(
        owner
            .recover(&mut history, &idle(), &no_limit)
            .unwrap()
            .again
    );
}

/// `compaction_coordinator.py:505-512`, `:720-752`: the end of an overflow
/// recovery says the model is asked again.
#[test]
fn an_overflow_recovery_reports_that_it_will_retry() {
    let summarizer = Summarizer::new(SUMMARY);
    let seen = Mutex::new(vec![]);
    let observer = |e: &Event| seen.lock().unwrap().push(e.clone());
    let owner = Owner::new(model(), &summarizer).with_events(&observer);
    let mut history = big(40, 200);
    history.push(refused(OVERFLOW));

    owner.recover(&mut history, &idle(), &no_limit).unwrap();

    assert_eq!(
        *seen.lock().unwrap(),
        [
            Event::Start { reason: "overflow" },
            Event::End {
                reason: "overflow",
                compacted: true,
                aborted: false,
                will_retry: true,
                error: None,
            },
        ]
    );
}

/// `compressor.py:1699-1700`: a forced compaction does not wait out a
/// cooldown. Here the summary fails again, so nothing is recovered: the
/// refusal leaves the chat and the run ends.
#[test]
fn an_overflow_recovery_does_not_wait_out_a_cooldown() {
    let summarizer = Summarizer::failing("provider timed out");
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    assert!(owner.preflight(&mut history, &idle()).is_none());
    assert_eq!(summarizer.calls(), 1, "this failure starts a cooldown");
    history.push(refused(OVERFLOW));

    let done = owner.recover(&mut history, &idle(), &no_limit).unwrap();

    assert_eq!(summarizer.calls(), 2, "asked in spite of the cooldown");
    assert_eq!(
        done,
        Recovered {
            again: false,
            context: 42,
            first_kept: None
        }
    );
    assert_eq!(history, big(40, 200));
    let entry = owner.ledger().pop().unwrap();
    assert_eq!(entry.trigger, Trigger::Overflow);
    assert_eq!(entry.stop_reason.as_deref(), Some("aborted"));
}

/// `compaction_coordinator.py:516-517`: a cancelled recovery leaves the chat
/// as it was, refusal included.
#[test]
fn a_cancelled_overflow_recovery_leaves_the_chat_as_it_was() {
    struct Cancelling<'a>(&'a AtomicBool);
    impl runtime::Model for Cancelling<'_> {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            Response {
                message: msg(
                    json!({"role":"assistant","content":[{"type":"text","text":SUMMARY}],"stop_reason":"stop"}),
                ),
                events: vec!["start", "text_delta", "done"],
            }
        }
    }
    let cancel = idle();
    let summarizer = Cancelling(&cancel);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    history.push(refused(OVERFLOW));
    let before = history.clone();

    assert!(owner.recover(&mut history, &cancel, &no_limit).is_none());

    assert_eq!(history, before);
    assert_eq!(
        owner.ledger().pop().unwrap().stop_reason.as_deref(),
        Some("aborted")
    );
}

/// `test_coding_app_recovers_output_cap_error_by_lowering_max_tokens_without_compaction`
/// (`tests/test_app_integration.py:1252`): the limit is lowered to what the
/// provider says is free, and nothing compacts. The same refusal a second
/// time offers nothing lower, so it stays an error (`app.py:919-920`).
#[test]
fn an_output_cap_lowers_the_limit_once_and_never_compacts() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(
        Model {
            max_tokens: 8192,
            ..model()
        },
        &summarizer,
    );
    let limits = Mutex::new(vec![]);
    let limit = |tokens: u64| {
        limits.lock().unwrap().push(tokens);
        true
    };
    let mut history = big(40, 200);
    history.push(refused(OUTPUT_CAP));

    let done = owner.recover(&mut history, &idle(), &limit);

    assert_eq!(
        done,
        Some(Recovered {
            again: true,
            context: 42,
            first_kept: None
        })
    );
    assert_eq!(*limits.lock().unwrap(), [100]);
    assert_eq!(history, big(40, 200), "only the refusal left");
    assert_eq!(summarizer.calls(), 0);
    assert!(owner.ledger().is_empty());

    history.push(refused(OUTPUT_CAP));
    let unchanged = history.clone();
    assert!(owner.recover(&mut history, &idle(), &limit).is_none());
    assert_eq!(history, unchanged);
    assert_eq!(*limits.lock().unwrap(), [100]);
}

/// A client that sends no output limit has nothing to lower. Asking again
/// would be refused again, so the error stays.
#[test]
fn an_output_cap_the_client_cannot_lower_stays_an_error() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = vec![user("go"), refused(OUTPUT_CAP)];
    let before = history.clone();

    assert!(owner.recover(&mut history, &idle(), &no_limit).is_none());

    assert_eq!(history, before);
}

/// `app.py:925-926`: with no open question there is nothing to ask again.
/// Other errors are not recovered at all.
#[test]
fn only_an_open_question_is_asked_again_and_other_errors_are_left() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let limit = |_: u64| true;
    let mut history = vec![user("go"), answer(Some(10)), refused(OUTPUT_CAP)];

    let done = owner.recover(&mut history, &idle(), &limit).unwrap();

    assert!(!done.again);
    assert_eq!(history, [user("go"), answer(Some(10))]);

    for error in ["invalid api key", "503 service unavailable", ""] {
        let mut history = vec![user("go"), refused(error)];
        assert!(owner.recover(&mut history, &idle(), &limit).is_none());
        assert_eq!(history.len(), 2, "{error:?}");
    }
    let mut answered = vec![user("go"), answer(Some(10))];
    assert!(owner.recover(&mut answered, &idle(), &limit).is_none());
}

/// `app.py:884-906`, `timing.py:428-460`, `compressor.py:1746-1748`: a run
/// that ends on a provider error, in a chat over the trigger, is summarised
/// whole. No tail is kept.
#[test]
fn a_failed_run_over_the_trigger_is_summarised_whole() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    history.push(refused("invalid api key"));

    let done = owner
        .after_run(&mut history, &idle(), 0, None)
        .expect("over the trigger");

    assert_eq!(done.first_kept, 43, "nothing is kept");
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].role, "compactionSummary");
    let entry = owner.ledger().pop().unwrap();
    assert_eq!(entry.trigger, Trigger::ErrorContext);
    assert!(entry.compressed && entry.estimated_after);
    assert!(owner.status().awaiting);

    // Under the trigger nothing happens.
    let quiet = Owner::new(model(), &summarizer);
    let mut small = vec![user("go"), refused("invalid api key")];
    assert!(quiet.after_run(&mut small, &idle(), 0, None).is_none());
    assert_eq!(small.len(), 2);
    assert!(quiet.ledger().is_empty());
}

/// `app.py:749-751`: a run that already compacted is not summarised again
/// when it fails, but the provider error still reopens preflight.
#[test]
fn a_failed_run_that_already_compacted_is_left_alone() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    let started = owner.status().compressions;
    owner.preflight(&mut history, &idle()).expect("compacted");
    history.extend(big(40, 200));
    history.push(refused("invalid api key"));
    let before = history.clone();

    assert!(
        owner
            .after_run(&mut history, &idle(), started, None)
            .is_none()
    );

    assert_eq!(history, before);
    assert_eq!(summarizer.calls(), 1);
    assert!(!owner.status().awaiting, "the next preflight may compact");
}

/// `app.py:745-748`, `:880-881`: after a recovery only an answer that arrived
/// is examined. A second failure changes nothing, and a recovery that could
/// not ask again examines nothing.
#[test]
fn after_a_recovery_only_an_answer_is_examined() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    history.push(refused(OVERFLOW));
    let recovered = owner.recover(&mut history, &idle(), &no_limit);
    assert!(recovered.unwrap().again);

    // The repeat fails too.
    history.extend(big(40, 200));
    history.push(refused(OVERFLOW));
    let before = history.clone();
    assert!(
        owner
            .after_run(&mut history, &idle(), 0, recovered)
            .is_none()
    );
    assert_eq!(history, before);
    assert!(owner.status().awaiting, "the wait is not cleared");
    assert_eq!(summarizer.calls(), 1);

    // A recovery that ends the run: an older answer's usage is not read again.
    let spent = Recovered {
        again: false,
        context: 3,
        first_kept: None,
    };
    let mut stale = big(40, 200);
    stale.push(answer(Some(5000)));
    stale.push(user("next"));
    let unchanged = stale.clone();
    assert!(
        owner
            .after_run(&mut stale, &idle(), 0, Some(spent))
            .is_none()
    );
    assert_eq!(stale, unchanged);
    assert_eq!(summarizer.calls(), 1);

    // The repeat answers: its real usage is examined as after any run.
    let mut answered = before[..before.len() - 1].to_vec();
    answered.push(answer(Some(5000)));
    assert!(
        owner
            .after_run(&mut answered, &idle(), 0, recovered)
            .is_some()
    );
    assert_eq!(summarizer.calls(), 2);
}

// Review of slice 3 (round 1).

/// `app.py:895-898`: during a cooldown `should_compress` is false, so a
/// failed run is left alone and the ledger gains nothing (finding 4).
#[test]
fn a_failed_run_during_a_cooldown_writes_no_ledger_entry() {
    let summarizer = Summarizer::failing("provider timed out");
    let owner = Owner::new(model(), &summarizer);
    let mut history = big(40, 200);
    assert!(owner.preflight(&mut history, &idle()).is_none());
    assert_eq!(owner.ledger().len(), 1, "the failed summary");
    history.push(refused("invalid api key"));

    assert!(owner.failed_run(&mut history, &idle(), false).is_none());

    assert_eq!(summarizer.calls(), 1);
    assert_eq!(owner.ledger().len(), 1);
}

/// `compaction_coordinator.py:454-520`, `:720-752`: every overflow recovery
/// is a transaction with a begin and an end. One that finds the three
/// attempts spent ends without a retry; one on a chat that already holds a
/// summary, with nothing new to compact, says the model is asked again
/// (finding 5).
#[test]
fn an_overflow_recovery_always_reports_its_begin_and_end() {
    let summarizer = Summarizer::new(SUMMARY);
    let seen = Mutex::new(vec![]);
    let observer = |e: &Event| seen.lock().unwrap().push(e.clone());
    let owner = Owner::new(model(), &summarizer).with_events(&observer);
    let mut history = big(40, 200);
    let end = |compacted, will_retry| Event::End {
        reason: "overflow",
        compacted,
        aborted: false,
        will_retry,
        error: None,
    };
    let start = Event::Start { reason: "overflow" };
    let mut expected = vec![];
    for (compacted, will_retry, again) in [
        (true, true, true),
        (false, true, true),
        (false, true, true),
        (false, false, false),
    ] {
        history.push(refused(OVERFLOW));
        let done = owner.recover(&mut history, &idle(), &no_limit).unwrap();
        assert_eq!(done.again, again);
        expected.extend([start.clone(), end(compacted, will_retry)]);
        assert_eq!(*seen.lock().unwrap(), expected);
    }
    assert_eq!(summarizer.calls(), 1);
}

/// The client is asked to lower its output limit while the owner is free to
/// answer it (finding 6): a client that reads the owner's status in
/// `limit_output` does not wait for ever.
#[test]
fn the_client_may_read_the_owner_while_it_lowers_the_output_limit() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let mut history = vec![user("go"), refused(OUTPUT_CAP)];
            let asked = |_: u64| owner.status().compressions == 0;
            let recovered = owner.recover(&mut history, &idle(), &asked);
            done.send(recovered.is_some()).unwrap();
        });
        let answer = finished.recv_timeout(std::time::Duration::from_secs(5));
        if answer.is_err() {
            // The thread holds the owner's lock and cannot end.
            eprintln!("limit_output was called under the owner's lock");
            std::process::abort();
        }
        assert_eq!(answer, Ok(true));
    });
}

// Independent review of gate 25.04, R2-C: the session's head and tail policy.

/// Twelve alternating messages of 800 characters (`compressor.py:623-624`,
/// `:1068-1076`, `:1750-1758`, `:2042-2099`). A saved chat protects no head
/// and keeps eight messages; one that is not saved keeps its first three in
/// front of the summary, and the last six.
#[test]
fn a_saved_chat_keeps_no_head_and_an_unsaved_one_keeps_its_first_three() {
    let twelve = || -> Vec<Message> {
        (0..12)
            .map(|i| {
                if i % 2 == 0 {
                    user(format!("{i:02}").repeat(400))
                } else {
                    msg(json!({"role":"assistant","content":[{"type":"text","text":format!("{i:02}").repeat(400)}],"stop_reason":"stop"}))
                }
            })
            .collect()
    };
    let roles = |history: &[Message]| -> Vec<String> {
        history
            .iter()
            .map(|m| match m.role.as_str() {
                "compactionSummary" => "summary".to_owned(),
                _ => m.text()[..2].to_owned(),
            })
            .collect()
    };
    let summarizer = Summarizer::new(SUMMARY);

    let saved = Owner::new(model(), &summarizer);
    let mut history = twelve();
    let done = saved.preflight(&mut history, &idle()).expect("over the trigger");
    assert_eq!(done.first_kept, 4);
    assert_eq!(
        roles(&history),
        ["summary", "04", "05", "06", "07", "08", "09", "10", "11"]
    );

    let unsaved = Owner::new(model(), &summarizer).in_memory();
    let mut history = twelve();
    let done = unsaved.preflight(&mut history, &idle()).expect("over the trigger");
    assert_eq!(done.first_kept, 6);
    assert_eq!(
        roles(&history),
        ["00", "01", "02", "summary", "06", "07", "08", "09", "10", "11"]
    );
    // The summary was written from the three messages between.
    let prompt = summarizer.prompts.lock().unwrap().last().unwrap().clone();
    assert!(prompt.contains(&"03".repeat(40)) && prompt.contains(&"05".repeat(40)));
    assert!(!prompt.contains(&"02".repeat(40)) && !prompt.contains(&"06".repeat(40)));
}

/// `compressor.py:2101-2124`: an unsaved chat of three messages or fewer is
/// all protected head. Over the trigger, everything after its first user
/// message is summarised and no tail is kept.
#[test]
fn an_unsaved_chat_that_is_all_head_is_summarised_after_its_first_question() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer).in_memory();
    let mut history = vec![
        user("q ".repeat(2000)),
        msg(json!({"role":"assistant","content":[{"type":"text","text":"a ".repeat(2000)}],"stop_reason":"stop"})),
        user("r ".repeat(2000)),
    ];
    let first = history[0].clone();
    let done = owner.preflight(&mut history, &idle()).expect("over the trigger");
    assert_eq!(done.first_kept, 3, "no tail");
    assert_eq!(history.len(), 2);
    assert_eq!(history[0], first);
    assert_eq!(history[1].role, "compactionSummary");
}

/// Acceptance 9 of K1: after a compaction of a chat that is not saved, the
/// images in front of the newest question that holds one are one line of
/// text (`compressor.py:1091-1112`, `:1945`). A saved chat is read again
/// from its file and keeps them (`compaction_adapter.py:164-192`).
#[test]
fn an_unsaved_chat_loses_its_older_images_at_a_compaction_and_a_saved_one_keeps_them() {
    const STRIPPED: &str = "[Attached image - stripped after compression]";
    let twelve = || -> Vec<Message> {
        (0..12)
            .map(|i| {
                let text = format!("{i:02}").repeat(400);
                if [0, 8, 10].contains(&i) {
                    msg(json!({"role":"user","timestamp":1,"content":[
                        {"type":"text","text":text},{"type":"image","data":"aGk=","mime_type":"image/png"}]}))
                } else if i % 2 == 0 {
                    user(text)
                } else {
                    msg(json!({"role":"assistant","content":[{"type":"text","text":text}],"stop_reason":"stop"}))
                }
            })
            .collect()
    };
    let blocks = |history: &[Message], wanted: &dyn Fn(&Value) -> bool| -> Vec<String> {
        history
            .iter()
            .filter(|m| m.fields.get("content").and_then(Value::as_array).is_some_and(|b| b.iter().any(wanted)))
            .map(|m| m.text()[..2].to_owned())
            .collect()
    };
    let image = |b: &Value| b["type"] == "image";
    let line = |b: &Value| b["text"] == STRIPPED;
    let summarizer = Summarizer::new(SUMMARY);

    let unsaved = Owner::new(model(), &summarizer).in_memory();
    let mut history = twelve();
    unsaved.preflight(&mut history, &idle()).expect("over the trigger");
    assert_eq!(blocks(&history, &image), ["10"], "only the newest pictured question keeps its image");
    assert_eq!(blocks(&history, &line), ["00", "08"]);

    let saved = Owner::new(model(), &summarizer);
    let mut history = twelve();
    saved.preflight(&mut history, &idle()).expect("over the trigger");
    assert_eq!(blocks(&history, &image), ["08", "10"]);
    assert!(blocks(&history, &line).is_empty());
    // What the ledger and the next trigger count is the chat without its
    // old images, as Python measures it (`timing.py:306`, `:384`).
    let mut measured = history.clone();
    compaction::strip_images(&mut measured);
    let after = owner_after(&saved);
    assert_eq!(after, rough(&measured));
    assert!(after < rough(&history));
}
fn owner_after(owner: &Owner) -> u64 {
    owner.ledger().last().unwrap().tokens_after
}

fn branch_replay_history(excluded: bool) -> Vec<Message> {
    let mut history = vec![
        user("a".repeat(800)),
        msg(json!({"role":"assistant","content":[{"type":"text","text":"b".repeat(800)}],"stop_reason":"stop"})),
        msg(json!({"role":"branchSummary","summary":"c".repeat(800),"timestamp":1})),
    ];
    for i in 0..9 {
        history.push(if i % 2 == 0 {
            user("x")
        } else {
            msg(json!({"role":"assistant","content":[{"type":"text","text":"y"}],"stop_reason":"stop"}))
        });
    }
    if excluded {
        history.insert(1, msg(json!({
            "role":"bashExecution", "command":"ignored", "output":"z".repeat(800),
            "exit_code":0, "cancelled":false, "truncated":false,
            "timestamp":1, "exclude_from_context":true
        })));
    }
    history
}

/// A branch summary contributes its wrapped text without starting a user turn.
/// Python to_compressor_context followed by _compression_boundaries, budget 170.
#[test]
fn replay_branch_summary_prices_the_wrapped_text_before_selecting_the_tail() {
    let record: Value = serde_json::from_str(include_str!("reference/replay_view.json")).unwrap();
    for case in record["branch"].as_array().unwrap() {
        let rows = branch_replay_history(case["excluded"].as_bool().unwrap());
        let first = case["first"].as_u64().unwrap() as usize;
        assert_eq!(
            compaction::boundaries(&rows, 170, true, false, false, None),
            Some((0, first)),
            "{case}"
        );
    }
}

/// The persisted process section alone takes the replay to the trigger.
/// Use a fresh owner at each point so a prior decision cannot defer the next.
#[test]
fn replay_managed_processes_count_at_the_preflight_boundary() {
    let record: Value = serde_json::from_str(include_str!("reference/replay_view.json")).unwrap();
    let cases = record["pressure"].as_array().unwrap();
    assert_eq!(cases.len(), 3);
    for case in cases {
        let summarizer = Summarizer::new(SUMMARY);
        let owner = Owner::new(model(), &summarizer);
        let mut history = vec![
            msg(json!({"role":"compactionSummary", "summary":"prior", "tokens_before":100,
                       "timestamp":1, "details":case["details"]})),
            user("x".repeat(case["size"].as_u64().unwrap() as usize)),
        ];
        assert_eq!(owner.status().trigger, case["trigger"].as_u64().unwrap());
        owner.preflight(&mut history, &idle());
        let ledger = owner.ledger();
        assert_eq!(!ledger.is_empty(), case["attempted"].as_bool().unwrap(), "{case}");
        if let Some(entry) = ledger.first() {
            assert_eq!(entry.tokens_before, case["tokens"].as_u64().unwrap());
        }
    }
}

/// Exercise the actual durable owner, not just the standalone boundary calculator.
/// A 1000-token model has trigger 850 and tail budget 170. The provider refusal
/// forces a summary even though these rows are below the normal trigger.
#[test]
fn replay_owner_recovers_overflow_with_the_original_source_cut() {
    let record: Value = serde_json::from_str(include_str!("reference/replay_view.json")).unwrap();
    let mut observed = Vec::new();
    let mut expected = Vec::new();
    for case in record["branch"].as_array().unwrap() {
        let mut history = branch_replay_history(case["excluded"].as_bool().unwrap());
        let original = history.clone();
        history.push(refused(OVERFLOW));
        let summarizer = Summarizer::new(SUMMARY);
        let owner = Owner::new(Model { context_window: 1000, ..model() }, &summarizer);
        assert_eq!(owner.status().trigger, 850);
        let result = owner.recover(&mut history, &idle(), &no_limit).unwrap();
        let first = case["first"].as_u64().unwrap() as usize;
        observed.push((
            result.first_kept,
            result.again,
            history[0].role == "compactionSummary",
            history[1..] == original[first..],
        ));
        expected.push((Some(first), true, true, true));
    }
    assert_eq!(observed, expected);
}

#[test]
fn replay_process_envelope_validates_the_first_sixteen_and_never_duplicates_a_section() {
    let id = format!("proc_{}", "a".repeat(32));
    let valid = json!({"sessionId":id, "status":"exited", "cursor":3, "outputSize":19,
                       "exitCode":-1, "durableOutput":true, "command":"not part of context"});
    let mut records = vec![Value::Null; 17];
    records[0] = valid.clone();
    records[0]["cursor"] = true.into();
    records[1] = valid.clone();
    records[1]["status"] = "invalid".into();
    records[2] = valid.clone();
    records[2]["sessionId"] = "proc_bad".into();
    records[15] = valid.clone();
    records[16] = valid;
    let section = format!(
        "<managed-processes>\n{id} status=exited cursor=3 outputSize=19 exitCode=-1 durableOutput=true\n</managed-processes>"
    );
    for summary in ["prior".to_owned(), format!("prior\n\n{section}")] {
        let row = msg(json!({"role":"compactionSummary", "summary":summary,
                             "details":{"managedProcesses":records}}));
        let rendered = compaction::provider_history(&[row]);
        assert_eq!(
            rendered[0].text(),
            format!("{}\nprior\n\n{section}\n\n{}\n\n", compaction::PREFIX, compaction::END)
        );
    }
}

#[test]
fn replay_unsaved_overflow_keeps_adapted_branch_and_omits_excluded_shell() {
    let fixture: Value = serde_json::from_str(include_str!("reference/replay_retained.json")).unwrap();
    let case = &fixture["unsaved"];
    let mut history = branch_replay_history(false);
    history.extend([
        msg(json!({"role":"bashExecution","command":"ignored","output":"hidden","exit_code":0,
                   "cancelled":false,"truncated":false,"timestamp":1,"exclude_from_context":true})),
        msg(json!({"role":"branchSummary","summary":"retained topic","from_id":"b","timestamp":1})),
        user("latest"),
        refused(OVERFLOW),
    ]);
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(Model { context_window: 1000, ..model() }, &summarizer).in_memory();
    let result = owner.recover(&mut history, &idle(), &no_limit).unwrap();
    assert!(result.again);
    let tail: Vec<_> = history[history.len() - 2..].iter().map(|m| {
        json!([m.role, m.text(), m.fields.get("_non_turn_user") == Some(&Value::Bool(true))])
    }).collect();
    assert_eq!(json!(tail), case["tail"]);
    assert!(history.iter().all(|m| !matches!(m.role.as_str(), "bashExecution" | "branchSummary")));
    assert_eq!(json!(result.first_kept), case["first"]);
    assert_eq!(owner.ledger()[0].tokens_before, case["tokens"]);
}

#[test]
fn replay_file_details_preserve_literal_paths_at_the_pressure_boundary() {
    let fixture: Value = serde_json::from_str(include_str!("reference/replay_retained.json")).unwrap();
    let case = &fixture["files"];
    let mut history = vec![
        msg(json!({"role":"compactionSummary","summary":"prior","tokens_before":100,
                   "timestamp":1,"details":case["details"]})),
        user("x".repeat(case["size"].as_u64().unwrap() as usize)),
    ];
    let rendered = compaction::provider_history(&history)[0].text();
    // A literal angle bracket is harmless, but a sensitive assignment must
    // still be withheld even if it looks like another path.
    let mut sensitive = history[0].clone();
    for key in ["readFiles", "modifiedFiles"] {
        sensitive.fields["details"][key].as_array_mut().unwrap()
            .push(json!("a<b/PASSWORD=synthetic"));
    }
    assert_eq!(compaction::provider_history(&[sensitive])[0].text(), rendered);
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(model(), &summarizer);
    owner.preflight(&mut history, &idle());
    assert_eq!(
        json!([rendered, owner.ledger().first().map(|entry| entry.tokens_before)]),
        json!([case["text"], case["tokens"]])
    );
}

fn check_replay_sections(name: &str) {
    let fixture: Value =
        serde_json::from_str(include_str!("reference/replay_sections.json")).unwrap();
    let case = &fixture[name];
    let summary = msg(json!({"role":"compactionSummary","summary":case["summary"],
                             "tokens_before":100,"timestamp":1,"details":case["details"]}));
    let mut actual = Vec::new();
    let mut expected = Vec::new();
    for point in case["points"].as_array().unwrap() {
        let mut history = vec![
            summary.clone(),
            user("x".repeat(point[0].as_u64().unwrap() as usize)),
        ];
        let text = compaction::provider_history(&history)[0].text();
        let summarizer = Summarizer::new(SUMMARY);
        let owner = Owner::new(model(), &summarizer);
        owner.preflight(&mut history, &idle());
        let recorded = owner.ledger().first().map(|entry| entry.tokens_before);
        actual.push(json!([text, recorded]));
        let attempted = point[2].as_bool().unwrap();
        expected.push(json!([case["text"], attempted.then_some(&point[1])]));
    }
    assert_eq!(actual.len(), 3);
    assert_eq!(actual, expected, "{name}");
}

#[test]
fn replay_sections_read_path_contains_modified_tag() {
    check_replay_sections("read_modified");
}
#[test]
fn replay_sections_read_path_contains_managed_tag() {
    check_replay_sections("read_managed");
}
#[test]
fn replay_sections_modified_path_contains_managed_tag() {
    check_replay_sections("modified_managed");
}
#[test]
fn replay_sections_existing_summary_tags_suppress_only_their_own_section() {
    for tag in ["read-files", "modified-files", "managed-processes"] {
        check_replay_sections(tag);
    }
}

#[test]
fn saved_preflight_merges_only_bounded_process_metadata_before_restore() {
    let summarizer = Summarizer::new(SUMMARY);
    let mut history = big(40, 200);
    let original = history.clone();
    let resolve = |source: &[Message]| {
        assert_eq!(source, original);
        let mut rows =
            vec![json!({"sessionId":"bad","status":"running","cursor":0,"outputSize":0})];
        rows.extend((0..18).map(|i| {
            json!({
                "sessionId":format!("proc_{i:032x}"),"status":"running","cursor":1,
                "outputSize":2,"command":"do not copy","exitCode":"do not copy"
            })
        }));
        rows
    };
    let owner = Owner::new(model(), &summarizer).with_process_context(&resolve);
    owner.preflight(&mut history, &idle()).unwrap();
    let records = history[0].fields["details"]["managedProcesses"]
        .as_array()
        .unwrap();
    assert_eq!(records.len(), 16);
    assert!(!json!(records).to_string().contains("do not copy"));
    assert!(
        json!(compaction::provider_history(&history))
            .to_string()
            .contains("status=running cursor=1")
    );
}

#[test]
fn process_context_is_skipped_in_memory_and_cancellation_prevents_publication() {
    let summarizer = Summarizer::new(SUMMARY);
    let cancel = idle();
    let resolve = |_: &[Message]| {
        cancel.store(true, SeqCst);
        vec![]
    };
    let seen = Mutex::new(vec![]);
    let observer = |e: &Event| seen.lock().unwrap().push(e.clone());
    let mut history = big(40, 200);
    Owner::new(model(), &summarizer)
        .in_memory()
        .with_process_context(&resolve)
        .preflight(&mut history, &cancel)
        .unwrap();
    assert!(!cancel.load(SeqCst));
    let mut history = big(40, 200);
    let original = history.clone();
    let owner = Owner::new(model(), &summarizer)
        .with_process_context(&resolve)
        .with_events(&observer);
    assert!(owner.preflight(&mut history, &cancel).is_none());
    assert_eq!(history, original);
    assert!(matches!(
        seen.lock().unwrap().as_slice(),
        [
            Event::Start { .. },
            Event::End {
                compacted: false,
                aborted: true,
                ..
            }
        ]
    ));
}

/// A queued selection has no effect until the host makes it current. Once
/// effective, an outstanding summary cannot replace history for the new route.
#[test]
fn switching_during_summary_publishes_only_for_the_effective_model() {
    use std::sync::mpsc::{Receiver, Sender, channel};
    use std::time::Duration;
    struct Paused {
        entered: Sender<()>,
        resume: Mutex<Receiver<()>>,
        original: Summarizer,
    }
    impl runtime::Model for Paused {
        fn respond(
            &self,
            history: &[Message],
            abort: &AtomicBool,
            emit: &mut dyn FnMut(&str),
        ) -> Response {
            if self.original.calls() == 0 {
                self.entered.send(()).unwrap();
                self.resume
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
            }
            runtime::Model::respond(&self.original, history, abort, emit)
        }
    }
    for effective in [false, true] {
        let (entered, ready) = channel();
        let (resume, wait) = channel();
        let first = Paused {
            entered,
            resume: Mutex::new(wait),
            original: Summarizer::new(SUMMARY),
        };
        let next = Arc::new(Summarizer::new("## Goal\nselected-model summary"));
        let owner = Owner::new(model(), &first);
        let mut history = big(40, 200);
        let original = history.clone();
        let mut selected = model();
        selected.id = "selected".into();
        selected.context_window = 3000;
        std::thread::scope(|scope| {
            let job = scope.spawn(|| owner.preflight(&mut history, &idle()));
            ready.recv_timeout(Duration::from_secs(10)).unwrap();
            owner.queue_model(selected, next.clone());
            assert_eq!(owner.status().trigger, 1700);
            if effective {
                assert!(owner.apply_pending_model());
            }
            resume.send(()).unwrap();
            assert_eq!(job.join().unwrap().is_some(), !effective);
        });
        assert_eq!(next.calls(), 0);
        if effective {
            assert_eq!(history, original);
            assert_eq!(owner.status().compressions, 0);
            assert!(!owner.status().awaiting);
            assert!(owner.preflight(&mut history, &idle()).is_some());
            assert!(
                history[0].fields["summary"]
                    .as_str()
                    .unwrap()
                    .contains("selected-model summary")
            );
        } else {
            assert!(
                history[0].fields["summary"]
                    .as_str()
                    .unwrap()
                    .contains("short")
            );
            assert!(owner.status().awaiting);
            assert!(owner.apply_pending_model());
            assert!(!owner.status().awaiting);
        }
        assert!(!owner.apply_pending_model());
        assert_eq!(owner.status().trigger, 2550);
        assert_eq!(owner.status().compressions, 1);
        assert_eq!(
            owner
                .ledger()
                .last()
                .unwrap()
                .summary_model_requested
                .as_deref(),
            Some(if effective {
                "test/selected"
            } else {
                "test/main"
            })
        );
    }
}

#[test]
fn model_switch_preserves_overflow_attempts_but_resets_fit_calibration() {
    let mut timing = context::Timing::new(1700, 3);
    assert!(timing.try_overflow());
    assert!(timing.try_overflow());
    timing.compressed(1600);
    timing.strike();
    timing.recalibrate(1200);
    assert!(timing.preflight(1300, false));
    assert_eq!(timing.strikes(), 0);
    assert!(timing.try_overflow());
    assert!(!timing.try_overflow());
}

#[test]
fn switch_during_output_limit_negotiation_preserves_the_failed_answer() {
    let original = Summarizer::new(SUMMARY);
    let owner = Owner::new(
        Model {
            max_tokens: 8192,
            ..model()
        },
        &original,
    );
    owner.queue_model(model(), Arc::new(Summarizer::new(SUMMARY)));
    let mut history = vec![user("hello"), refused(OUTPUT_CAP)];
    let before = history.clone();
    let limit = |_: u64| owner.apply_pending_model();
    assert!(owner.recover(&mut history, &idle(), &limit).is_none());
    assert_eq!(history, before);
}

#[test]
fn effective_switch_at_start_invalidates_the_trigger_before_generation() {
    let first = Summarizer::new(SUMMARY);
    let next = Arc::new(Summarizer::new(SUMMARY));
    let live = std::sync::OnceLock::<&Owner<'_>>::new();
    let observer = |event: &Event| {
        if matches!(event, Event::Start { .. }) {
            assert!(live.get().unwrap().apply_pending_model());
        }
    };
    let owner = Owner::new(model(), &first).with_events(&observer);
    assert!(live.set(&owner).is_ok());
    owner.queue_model(
        Model {
            context_window: 1_000_000,
            ..model()
        },
        next.clone(),
    );
    let mut history = big(40, 200);
    let original = history.clone();
    assert!(owner.preflight(&mut history, &idle()).is_none());
    assert_eq!(first.calls() + next.calls(), 0);
    assert_eq!(history, original);
    assert_eq!(owner.status().trigger, 500_000);
    assert_eq!(owner.status().compressions, 0);
}

#[test]
fn effective_switch_during_forced_recovery_restores_error_even_with_an_old_checkpoint() {
    let first = Summarizer::new(SUMMARY);
    let live = std::sync::OnceLock::<&Owner<'_>>::new();
    let resolve = |_: &[Message]| {
        assert!(live.get().unwrap().apply_pending_model());
        vec![]
    };
    let owner = Owner::new(model(), &first).with_process_context(&resolve);
    assert!(live.set(&owner).is_ok());
    owner.queue_model(model(), Arc::new(Summarizer::new(SUMMARY)));
    let mut history = big(40, 200);
    history.insert(
        0,
        msg(json!({"role":"compactionSummary","summary":"previous checkpoint"})),
    );
    history.push(refused(OVERFLOW));
    let original = history.clone();
    let result = owner.recover(&mut history, &idle(), &no_limit);
    assert!(!result.is_some_and(|r| r.again));
    assert_eq!(history, original);
    assert_eq!(owner.status().compressions, 0);
}

#[test]
fn interrupted_forced_recovery_cancel_preserves_the_reopened_cooldown() {
    check_interrupted_cooldown(false);
}

#[test]
fn interrupted_forced_recovery_switch_preserves_the_reopened_cooldown() {
    check_interrupted_cooldown(true);
}

#[test]
fn interrupted_output_cap_negotiation_preserves_the_failed_answer() {
    let summarizer = Summarizer::new(SUMMARY);
    let owner = Owner::new(
        Model {
            max_tokens: 8192,
            ..model()
        },
        &summarizer,
    );
    let mut history = vec![user("hello"), refused(OUTPUT_CAP)];
    let before = history.clone();
    let cancel = idle();
    let limit = |_: u64| {
        cancel.store(true, SeqCst);
        true
    };
    assert!(owner.recover(&mut history, &cancel, &limit).is_none());
    assert_eq!(history, before);
    assert!(
        owner
            .recover(&mut history, &idle(), &|n| n == 100)
            .unwrap()
            .again
    );
}

fn check_interrupted_cooldown(switch: bool) {
    let summarizer = Summarizer::new(SUMMARY);
    let now = Arc::new(Mutex::new(400.0));
    let live = std::sync::OnceLock::<&Owner<'_>>::new();
    let cancel = idle();
    let interrupt = AtomicBool::new(true);
    let resolve = |_: &[Message]| {
        if interrupt.swap(false, SeqCst) {
            if switch {
                assert!(live.get().unwrap().apply_pending_model());
            } else {
                cancel.store(true, SeqCst);
            }
        }
        vec![]
    };
    let ends = Mutex::new(vec![]);
    let observe = |event: &Event| {
        if let Event::End {
            aborted,
            compacted,
            will_retry,
            ..
        } = event
        {
            ends.lock()
                .unwrap()
                .push((*aborted, *compacted, *will_retry));
        }
    };
    let owner = Owner::new(model(), &summarizer)
        .with_clock(clock(&now))
        .with_events(&observe)
        .with_process_context(&resolve);
    assert!(live.set(&owner).is_ok());
    if switch {
        owner.queue_model(model(), Arc::new(Summarizer::new(SUMMARY)));
    }
    let mut history = big(40, 200);
    history.insert(
        0,
        msg(json!({
            "role":"compactionSummary","summary":"previous checkpoint",
            "details":{"summaryCooldownUntil":1800000700.0}
        })),
    );
    history.push(refused(OVERFLOW));
    let saved = history.clone();
    let recovered = owner.recover(&mut history, &cancel, &no_limit);
    assert!(!recovered.is_some_and(|r| r.again));
    assert_eq!(history, saved);
    assert_eq!(*ends.lock().unwrap(), [(true, false, false)]);
    *now.lock().unwrap() = 699.0;
    assert!(
        owner.preflight(&mut history, &idle()).is_none(),
        "switch={switch}"
    );
    assert_eq!(
        owner.ledger().last().unwrap().stop_reason.as_deref(),
        Some("cooldown")
    );
    assert_eq!(history, saved);
    *now.lock().unwrap() = 700.0;
    assert!(owner.preflight(&mut history, &idle()).is_some());
}

#[test]
fn interrupted_partial_summary_cannot_retry_against_a_reopened_checkpoint() {
    struct Interrupted;
    impl runtime::Model for Interrupted {
        fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
            Response {
                message: msg(json!({
                    "role":"assistant","stop_reason":"aborted",
                    "content":[{"type":"text","text":"partial summary"}]
                })),
                events: vec!["start", "text_delta", "aborted"],
            }
        }
    }
    let now = Arc::new(Mutex::new(400.0));
    let owner = Owner::new(model(), &Interrupted).with_clock(clock(&now));
    let mut history = big(40, 200);
    history.insert(
        0,
        msg(json!({
            "role":"compactionSummary","summary":"previous checkpoint",
            "details":{"summaryCooldownUntil":1800000700.0}
        })),
    );
    history.push(refused(OVERFLOW));
    let original = history.clone();
    let outcome = owner.recover(&mut history, &idle(), &no_limit);
    assert_eq!(
        owner.ledger().last().unwrap().stop_reason.as_deref(),
        Some("aborted")
    );
    assert!(outcome.is_some_and(|r| !r.again), "{outcome:?}");
    assert_eq!(history, original);
    assert!(owner.preflight(&mut history, &idle()).is_none());
    assert_eq!(
        owner.ledger().last().unwrap().stop_reason.as_deref(),
        Some("cooldown")
    );
}
