//! Python's model summarizer receives an empty aborted response without a
//! caller abort. Automatic compaction writes the empty-output fallback.
use serde_json::{Value, json};
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering::SeqCst},
};
use waing_host::{
    compaction::Call,
    compaction_owner::{Clock, Owner, Trigger},
    contracts::Message,
    r#loop::Response,
    models::Model,
    runtime,
};

fn message(value: Value) -> Message {
    serde_json::from_value(value).unwrap()
}

#[derive(Default)]
struct InterruptedSummary {
    prompts: Mutex<Vec<String>>,
}

impl runtime::Model for InterruptedSummary {
    fn respond(&self, _: &[Message], _: &AtomicBool, _: &mut dyn FnMut(&str)) -> Response {
        unreachable!("automatic compaction uses the summary entry point")
    }

    fn summarize(&self, call: &Call<'_>) -> Response {
        assert!(!call.cancel.load(SeqCst), "only the provider aborted");
        assert_eq!(call.model.id, "main");
        self.prompts.lock().unwrap().push(call.prompt.to_owned());
        Response {
            message: message(json!({
                "role": "assistant",
                "stop_reason": "aborted",
                "timestamp": 1,
                "content": [],
                "usage": {"input": 0},
            })),
            events: vec!["start", "error"],
        }
    }
}

#[test]
fn empty_provider_abort_writes_fallback_and_defers_the_next_automatic_summary() {
    // On the identical Python input, the request contains rows 0–32 and
    // the fallback keeps rows 33–39 and the final question byte for byte.
    const FIRST_KEPT: usize = 33;
    const EMPTY_SUMMARY: &str = "Context compression LLM returned empty content";
    let texts: Vec<_> = (0..40)
        .map(|i| format!("Archive row {i:02}: {}", "x".repeat(400)))
        .chain(std::iter::once("Retained question.".to_owned()))
        .collect();
    let original: Vec<_> = texts
        .iter()
        .map(|text| message(json!({"role": "user", "content": text, "timestamp": 1})))
        .collect();
    let mut history = original.clone();
    let cancel = AtomicBool::new(false);
    let provider = InterruptedSummary::default();
    let model = Model {
        context_window: 2000,
        ..Model::new("test", "main")
    };
    let owner = Owner::new(model, &provider).with_clock(Clock {
        monotonic: Box::new(|| 100.0),
        wall: Box::new(|| 1_800_000_100.0),
        date: Some(Box::new(|| "2026-12-20".to_owned())),
    });

    let checkpoint = owner.preflight(&mut history, &cancel);
    {
        let prompts = provider.prompts.lock().unwrap();
        let [prompt] = prompts.as_slice() else {
            panic!(
                "expected one summary request before settling, got {}",
                prompts.len()
            );
        };
        let source = prompt
            .split_once("TURNS TO SUMMARIZE:\n")
            .and_then(|(_, turns)| turns.split_once("\n\nUse this exact structure:"))
            .map(|(turns, _)| turns)
            .expect("ordinary automatic summary request");
        let expected: Vec<_> = texts[..FIRST_KEPT]
            .iter()
            .map(|text| format!("[USER]: {text}"))
            .collect();
        assert!(
            source.split("\n\n").eq(expected.iter().map(String::as_str)),
            "the initial summary request must contain the Python source rows"
        );
    }

    let checkpoint = checkpoint.expect("Python writes a fallback after an empty provider abort");
    assert_eq!(checkpoint.first_kept, FIRST_KEPT);
    assert_eq!(history[0].role, "compactionSummary");
    assert!(
        history[0].fields["summary"]
            .as_str()
            .unwrap()
            .starts_with("## Historical Task Snapshot")
    );
    let details = &history[0].fields["details"];
    assert_eq!(details["summaryFallback"], true);
    assert_eq!(details["lastSummaryError"], EMPTY_SUMMARY);
    assert_eq!(
        details["summaryCooldownUntil"].as_f64(),
        Some(1_800_000_700.0)
    );
    assert_eq!(history[1..], original[FIRST_KEPT..]);

    // Another completed model call reports usage above the threshold inside
    // the cooldown. It must keep the checkpoint and the retained suffix.
    history.push(message(json!({
        "role": "assistant",
        "stop_reason": "stop",
        "content": [{"type": "text", "text": "Still here."}],
        "timestamp": 1,
        "usage": {"input": 1800},
    })));
    let retained = history.clone();
    assert!(owner.post_response(&mut history, &cancel).is_none());
    assert_eq!(history, retained);
    assert_eq!(provider.prompts.lock().unwrap().len(), 1);
    let ledger = owner.ledger();
    let decisions: Vec<_> = ledger
        .iter()
        .map(|entry| {
            (
                entry.trigger,
                entry.compressed,
                entry.stop_reason.as_deref(),
            )
        })
        .collect();
    assert_eq!(
        decisions,
        [
            (Trigger::Preflight, true, None),
            (Trigger::PostResponse, false, Some("cooldown")),
        ]
    );
}
