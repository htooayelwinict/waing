use contracts::Message;
use serde_json::json;
use waing_host::compaction::*;
pub use waing_host::{context, contracts, models};

fn entry(i: usize, role: &str, text: &str) -> Entry {
    Entry {
        id: format!("entry-{i}"),
        message: serde_json::from_value(json!({"role":role,"content":text})).unwrap(),
    }
}
#[test]
fn retained_segments() {
    for cut in [2, 6, 1] {
        for note in ["", "retained note"] {
            let mut rows = vec![entry(
                0,
                "user",
                &format!("{PREFIX}\nprior note\n\n{END}\n\n{note}"),
            )];
            let mut expected = vec![];
            if !note.is_empty() {
                expected.push(note.to_owned());
            }
            for i in 1..cut {
                let text = format!("update {i}");
                rows.push(entry(i, "user", &text));
                expected.push(text);
            }
            for i in cut..cut + 3 {
                rows.push(entry(i, "user", "kept"));
            }
            let original = rows.clone();
            let p = prepare(&rows, 10000, 3);
            assert_eq!(p.first_kept, format!("entry-{cut}"));
            assert_eq!(p.previous.as_deref(), Some("prior note"));
            assert_eq!(rows, original);
            assert_eq!(
                p.middle.iter().map(Message::text).collect::<Vec<_>>(),
                expected,
                "cut {cut}"
            );
        }
    }
}
use contracts::Usage;
use models::Model;
use std::sync::atomic::{AtomicBool, Ordering};
fn history() -> Vec<Entry> {
    (0..6)
        .map(|i| entry(i, "user", &format!("msg{i}")))
        .collect()
}
fn completed() -> Vec<Entry> {
    vec![
        entry(0, "user", &"a".repeat(8000)),
        entry(1, "assistant", "done"),
    ]
}
fn reply(text: &str) -> Result<(String, Usage), Failure> {
    Ok((
        text.into(),
        Usage {
            input: 8,
            cache_read: 2,
            output: 3,
            ..Default::default()
        },
    ))
}
fn run(
    mode: Mode,
    rows: &[Entry],
    aux: bool,
    provider: impl FnMut(Call) -> Result<(String, Usage), Failure>,
) -> Result<Checkpoint, Failure> {
    let active = Model {
        context_window: 16387,
        ..Model::new("fake", "main")
    };
    let other = Model::new("fake", "aux");
    let result = Request {
        now: 1000,
        date: "2026-06-07",
        active: &active,
        summary: aux.then_some(&other),
        mode,
        cancel: &AtomicBool::new(false),
    }
    .generate(rows, provider);
    assert_eq!(active.id, "main");
    result
}
#[test]
fn pinned() {
    let c = run(Mode::Normal, &history(), true, |call| {
        assert_eq!((&*call.model.provider, &*call.model.id), ("fake", "aux"));
        reply("ok")
    })
    .unwrap();
    assert_eq!(c.details["summaryModel"]["used"], "fake/aux");
}
#[test]
fn accounting() {
    let c = run(Mode::Normal, &history(), false, |_| reply("ok")).unwrap();
    assert_eq!(c.tokens_before, 6);
    assert_eq!(c.usage.iter().map(Usage::total).sum::<u64>(), 13);
}
#[test]
fn fallback() {
    let mut calls = vec![];
    let c = run(Mode::Normal, &history(), true, |call| {
        calls.push(call.model.id.clone());
        if call.model.id == "aux" {
            reply(" ")
        } else {
            reply("ok")
        }
    });
    assert_eq!(calls, ["aux", "main"]);
    let c = c.unwrap();
    assert_eq!(c.usage.len(), 2);
    assert_eq!(
        c.details["summaryModel"],
        json!({"requested":"fake/aux","used":"fake/main","fallback":true,
            "error":"Context compression LLM returned empty content"})
    );
}
#[test]
fn durable() {
    let rows = history();
    let c = run(Mode::Normal, &rows, false, |call| {
        for i in 0..3 {
            assert!(call.prompt.contains(&format!("msg{i}")));
        }
        assert!(!call.prompt.contains("msg3"));
        reply("prior")
    })
    .unwrap();
    assert_eq!(c.first_kept_entry_id, "entry-3");
    let saved = serde_json::to_vec(&c).unwrap();
    let loaded: Checkpoint = serde_json::from_slice(&saved).unwrap();
    let restored = loaded.restore(&rows).unwrap();
    assert_eq!(&restored[1..], &rows[3..]);
    assert_eq!(restored[0].message.fields["summary"], "prior");
    assert_eq!(loaded.restore(&rows[..2]), Err(Failure::Boundary));
}
#[test]
fn previous() {
    let mut rows = history();
    rows[0] = entry(0, "user", &format!("{PREFIX}\nold\n{END}\nnote"));
    run(Mode::Normal, &rows, false, |call| {
        assert!(call.prompt.contains("PREVIOUS SUMMARY:\nold"));
        assert_eq!(
            call.prompt
                .lines()
                .filter(|line| *line == "[USER]: note")
                .count(),
            1
        );
        reply("updated")
    })
    .unwrap();
}
#[test]
fn cancellation() {
    let mut calls = 0;
    let result = run(Mode::Normal, &history(), true, |call| {
        calls += 1;
        call.cancel.store(true, Ordering::SeqCst);
        reply("late")
    });
    assert_eq!(result.unwrap_err(), Failure::Cancelled);
    assert_eq!(calls, 1);
}
#[test]
fn pre_cancel() {
    let mut calls = 0;
    let result = Request {
        now: 1000,
        date: "2026-06-07",
        active: &Model::default(),
        summary: None,
        mode: Mode::Branch,
        cancel: &AtomicBool::new(true),
    }
    .generate(&history(), |_| {
        calls += 1;
        reply("late")
    });
    assert_eq!(calls, 0);
    assert_eq!(result.unwrap_err(), Failure::Cancelled);
}
#[test]
fn failure() {
    let rows = history();
    // A summary model that cannot be reached keeps the chat
    // (`compressor.py:2016-2024`); any other failure writes the fallback
    // summary (`:2025-2031`).
    let refused = "HTTP 401: invalid api key".to_owned();
    let result = run(Mode::Normal, &rows, false, |_| Err(Failure::Unavailable(refused.clone())));
    assert_eq!(result.unwrap_err(), Failure::Access(refused));
    let c = run(Mode::Normal, &rows, false, |_| Err(Failure::Provider)).unwrap();
    assert_eq!(c.details["summaryFallback"], true);
    assert!(c.summary.starts_with("## Historical Task Snapshot\n"));
    // What this program's clients say when the transfer fails
    // (`waing-host/src/openai.rs:323`, `openai/anthropic.rs:304-310`,
    // `openai/replay.rs:147`, `openai/transport.rs:218`, `openai/providers/
    // exchange.rs:132`): the chat is kept for each.
    for said in [
        "OpenAI transfer interrupted",
        "Anthropic transfer interrupted; outcome unknown",
        "Provider transfer interrupted",
        "HTTP initialization failed",
        "Anthropic connection failed; nothing was sent",
        "OpenAI HTTP 401",
        "Anthropic HTTP 403: forbidden",
        "Provider HTTP 401",
    ] {
        let result = run(Mode::Normal, &rows, false, |_| Err(Failure::Unavailable(said.into())));
        assert_eq!(result.unwrap_err(), Failure::Access(said.into()), "{said}");
    }
    // A server error is not an access failure, and 4010 is not 401.
    for said in ["OpenAI HTTP 500", "Provider HTTP 4010"] {
        let c = run(Mode::Normal, &rows, false, |_| Err(Failure::Unavailable(said.into()))).unwrap();
        assert_eq!(c.details["lastSummaryError"], said);
    }
}
#[test]
fn branch() {
    let c = run(Mode::Branch, &history(), true, |call| {
        assert_eq!(call.max_tokens, 2048);
        assert_eq!(call.model.id, "main");
        assert!(call.prompt.contains("[User]: msg3"));
        assert!(!call.prompt.contains("msg2"));
        reply("result")
    })
    .unwrap();
    assert_eq!(
        c.summary,
        "The user explored a different conversation branch before returning here.\nSummary of that exploration:\n\nresult"
    );
    assert_eq!(c.restore(&history()).unwrap_err(), Failure::Boundary);
}
const VALID: &str = r#"## Historical Task Snapshot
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
Checkpoint complete.
"#;
#[test]
fn generation() {
    let rows = completed();
    let c = run(Mode::Deep, &rows, false, |call| {
        assert!(call.prompt.contains("user content compacted"));
        reply(VALID)
    })
    .unwrap();
    assert_eq!(c.first_kept_entry_id, "");
    assert_eq!(c.details["deepStrategy"], "generational-v1");
    assert_eq!(c.details["repairCount"], 0);
    let restored = c.restore(&rows).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].message.role, "compactionSummary");
}
#[test]
fn repeat() {
    let row = Entry {
        id: "a".into(),
        message: serde_json::from_value(json!({"role":"compactionSummary","summary":VALID}))
            .unwrap(),
    };
    let mut calls = 0;
    let result = run(Mode::Deep, &[row], false, |_| {
        calls += 1;
        reply(VALID)
    });
    assert_eq!(calls, 0);
    assert_eq!(result.unwrap_err(), Failure::InsufficientReduction);
}
#[test]
fn unsafe_turn() {
    for role in ["toolResult", "user"] {
        let mut rows = completed();
        rows.push(entry(2, role, "pending"));
        let mut calls = 0;
        let result = run(Mode::Deep, &rows, false, |_| {
            calls += 1;
            reply(VALID)
        });
        assert_eq!(calls, 0);
        assert_eq!(result.unwrap_err(), Failure::UnsafeBoundary);
    }
}
#[test]
fn repair() {
    let mut calls = 0;
    let c = run(Mode::Deep, &completed(), false, |call| {
        calls += 1;
        if calls == 1 {
            reply(&format!("{VALID}{}", "x".repeat(20000)))
        } else {
            assert!(call.prompt.contains("Repair"));
            reply(VALID)
        }
    })
    .unwrap();
    assert_eq!(calls, 2);
    assert_eq!(c.details["repairCount"], 1);
    assert_eq!(c.usage.len(), 2);
}
#[test]
fn invalid() {
    let mut calls = 0;
    let result = run(Mode::Deep, &completed(), false, |_| {
        calls += 1;
        reply("invalid checkpoint structure")
    });
    assert_eq!(calls, 2);
    assert_eq!(result.unwrap_err(), Failure::Validation);
}
#[test]
fn savings() {
    let rows = [entry(0, "assistant", "done")];
    assert_eq!(
        run(Mode::Deep, &rows, false, |_| reply(VALID)).unwrap_err(),
        Failure::InsufficientReduction
    );
}
#[test]
fn cooldown() {
    let c = run(Mode::Normal, &history(), false, |_| {
        Err(Failure::Unavailable("summary down".into()))
    })
    .unwrap();
    assert_eq!(c.details["summaryFallback"], true);
    assert_eq!(c.details["lastSummaryError"], "summary down");
    let loaded: Checkpoint = serde_json::from_value(serde_json::to_value(c).unwrap()).unwrap();
    assert_eq!(loaded.cooldown_remaining(1200), 400);
    assert_eq!(loaded.cooldown_remaining(1700), 0);
}
#[test]
fn causal() {
    let mut rows = history();
    rows.extend([
        entry(6, "assistant", "call"),
        entry(7, "toolResult", "result"),
        entry(8, "assistant", "done"),
        entry(9, "custom", "extra"),
    ]);
    assert_eq!(prepare(&rows, 10000, 3).first_kept, "entry-5");
}
#[test]
fn restored_boundary() {
    let rows = history();
    let c = Checkpoint {
        mode: Mode::Normal,
        summary: "prior".into(),
        first_kept_entry_id: "entry-3".into(),
        tokens_before: 6,
        details: json!({}),
        usage: vec![],
    };
    assert_eq!(c.restore(&rows[..2]), Err(Failure::Boundary));
    let restored = c.restore(&rows).unwrap();
    assert_eq!(restored.len(), 4);
    run(
        Mode::Normal,
        &[restored, vec![entry(6, "user", "new")]].concat(),
        false,
        |call| {
            assert!(call.prompt.contains("PREVIOUS SUMMARY:\nprior"));
            reply("next")
        },
    )
    .unwrap();
}
#[test]
fn deep_failure() {
    assert_eq!(
        run(Mode::Deep, &completed(), false, |_| Err(Failure::Provider)).unwrap_err(),
        Failure::Provider
    );
}
#[test]
fn protected_summary() {
    let mut rows = history();
    rows.truncate(4);
    rows[0] = entry(0, "user", &format!("{PREFIX}\nold\n{END}\nnote"));
    let mut calls = 0;
    let result = run(Mode::Normal, &rows, false, |_| {
        calls += 1;
        reply("no")
    });
    assert_eq!(calls, 0);
    assert_eq!(result.unwrap_err(), Failure::InsufficientReduction);
}
#[test]
fn tool_evidence() {
    let mut rows = completed();
    let mut call = entry(2, "assistant", "");
    call.message.fields.insert("content".into(),json!([{"type":"thinking","thinking":"PRIVATE-REASONING"},{"type":"toolCall","name":"read","id":"a","arguments":{"path":"file.txt"}}]));
    let mut result = entry(3, "toolResult", &format!("HEAD{}TAIL", "y".repeat(20000)));
    result
        .message
        .fields
        .insert("tool_call_id".into(), "a".into());
    rows.splice(1..1, [call, result]);
    let c = run(Mode::Deep, &rows, false, |call| {
        assert!(call.prompt.contains("tool output compacted"));
        assert!(call.prompt.contains("HEAD") && call.prompt.contains("TAIL"));
        assert!(!call.prompt.contains("PRIVATE-REASONING"));
        reply(VALID)
    })
    .unwrap();
    assert_eq!(c.details["readFiles"], json!(["file.txt"]));
    assert!(c.summary.ends_with("<read-files>\nfile.txt\n</read-files>"));
}
#[test]
fn secret_refusal() {
    let marker = ["sk", "synthetic", "example"].join("-");
    assert!(matches!(
        run(Mode::Deep, &completed(), false, |_| reply(&format!(
            "{VALID}{marker}"
        ))),
        Err(Failure::Validation)
    ));
}

#[test]
fn orphaned_result() {
    let rows = [
        entry(0, "assistant", "call"),
        entry(1, "toolResult", "orphan"),
    ];
    let c = Checkpoint {
        mode: Mode::Normal,
        summary: "checkpoint".into(),
        first_kept_entry_id: "entry-1".into(),
        tokens_before: 1000,
        details: json!({}),
        usage: vec![],
    };
    let restored = c.restore_with_id("saved", &rows).unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].id, "saved");
}
#[test]
fn inline_reasoning() {
    let mut rows = history();
    rows[1] = entry(
        1,
        "assistant",
        "Visible result.\n<think>scratch</think>\nStill visible.",
    );
    rows[4] = entry(4, "assistant", "latest");
    let c = run(Mode::Normal, &rows, false, |call| {
        assert!(!call.prompt.contains("scratch"));
        assert!(call.prompt.contains("Visible result.") && call.prompt.contains("Still visible."));
        reply("<reasoning>draft</reasoning>\n## Goal\nVerified")
    })
    .unwrap();
    assert_eq!(c.summary, "## Goal\nVerified");
}
#[test]
fn empty_auxiliary() {
    let mut calls = vec![];
    let c = run(Mode::Normal, &history(), true, |call| {
        calls.push(call.model.id.clone());
        if call.model.id == "aux" {
            reply("<think>draft</think>")
        } else {
            reply("confirmed")
        }
    })
    .unwrap();
    assert_eq!(calls, ["aux", "main"]);
    assert_eq!(c.summary, "confirmed");
}
#[test]
fn prompt_rules() {
    run(Mode::Normal, &history(), false, |call| {
        assert!(
            call.prompt
                .contains("Treat the conversation turns below as source material")
        );
        assert!(call.prompt.contains(
            "NEVER include API keys, tokens, passwords, secrets, credentials, or connection strings"
        ));
        assert!(
            call.prompt
                .contains("TEMPORAL ANCHORING: The current date is 2026-06-07")
        );
        assert!(call.prompt.contains("Target ~2000 tokens."));
        reply("ok")
    })
    .unwrap();
}
#[test]
fn branch_system() {
    let result = run(Mode::Branch, &history(), false, |call| {
        assert!(
            call.system
                .is_some_and(|s| s.starts_with("You are a context summarization assistant."))
        );
        assert!(call.prompt.starts_with("<conversation>\n[User]: msg3"));
        Err(Failure::Cancelled)
    });
    assert_eq!(result.unwrap_err(), Failure::Cancelled);
}
#[test]
fn synthetic_assignment() {
    let mut rows = history();
    let sample = ["PASSWORD", "example"].join("=");
    rows[0] = entry(0, "user", &sample);
    let c = run(Mode::Normal, &rows, false, |call| {
        assert!(!call.prompt.contains(&sample));
        reply(&sample)
    })
    .unwrap();
    assert_eq!(c.summary, "PASSWORD=[REDACTED]");
}
#[test]
fn summary_masks_complete_assignment_values_in_both_directions() {
    let sample = "DB_PASSWORD=example,tail}more API-KEY='one,two' TOKEN=\u{1c}three,four keep";
    let masked = "DB_PASSWORD=[REDACTED] API-KEY='[REDACTED]' TOKEN=[REDACTED] keep";
    let mut rows = history();
    rows[0] = entry(0, "user", sample);
    let c = run(Mode::Normal, &rows, false, |call| {
        assert!(call.prompt.contains(masked));
        reply(sample)
    })
    .unwrap();
    assert_eq!(c.summary, masked);
}
#[test]
fn branch_checkpoint_masks_assignments() {
    let c = run(Mode::Branch, &history(), false, |_| {
        reply("PASSWORD=syntheticmarker")
    })
    .unwrap();
    assert!(
        !serde_json::to_string(&c)
            .unwrap()
            .contains("syntheticmarker")
    );
}
#[test]
fn fallback_restores_prior_and_current_context() {
    let rows = history();
    let first = run(Mode::Normal, &rows, false, |_| reply("prior-only")).unwrap();
    let mut next = first.restore_with_id("checkpoint", &rows).unwrap();
    next.extend((10..20).map(|i| entry(i, "user", "current-only")));
    let c = run(Mode::Normal, &next, false, |_| {
        Err(Failure::Unavailable("offline".into()))
    })
    .unwrap();
    let restored = c.restore(&next).unwrap();
    let summary = restored[0].message.fields["summary"].as_str().unwrap();
    assert!(summary.contains("prior-only") && summary.contains("current-only"));
}
fn capacity_case(fallback: bool) {
    let active = Model {
        context_window: if fallback { 100 } else { 16387 },
        ..Model::new("fake", "main")
    };
    let aux = Model {
        context_window: 64000,
        ..Model::new("fake", "aux")
    };
    let mut calls = 0;
    let result = Request {
        now: 0,
        date: "",
        active: &active,
        summary: fallback.then_some(&aux),
        mode: Mode::Deep,
        cancel: &AtomicBool::new(false),
    }
    .generate(&completed(), |_| {
        calls += 1;
        if fallback {
            Err(Failure::Provider)
        } else {
            reply(&"x".repeat(100000))
        }
    });
    // deep_review.py records two calls in both cases. Only the initial
    // prompt is capacity-checked in generate_deep_checkpoint.
    assert_eq!(calls, 2);
    assert_eq!(result.unwrap_err(), if fallback { Failure::Provider } else { Failure::Validation });
}
#[test]
fn deep_fallback_checks_initial_prompt_only() {
    capacity_case(true)
}
#[test]
fn deep_repair_checks_initial_prompt_only() {
    capacity_case(false)
}

#[test]
fn exact_deep_capacity() {
    let mut required = 0;
    for pass in 0..3 {
        let active = Model {
            context_window: match pass {
                0 => 64000,
                1 => required,
                _ => required - 1,
            },
            max_tokens: 2048,
            ..Model::new("fake", "main")
        };
        let mut calls = 0;
        let result = Request {
            now: 0,
            date: "",
            active: &active,
            summary: None,
            mode: Mode::Deep,
            cancel: &AtomicBool::new(false),
        }
        .generate(&completed(), |call| {
            calls += 1;
            required = call.prompt.chars().count().div_ceil(4) as u64 + call.max_tokens + 4096;
            assert!(required <= call.model.context_window);
            reply(VALID)
        });
        if pass == 2 {
            assert_eq!(calls, 0);
            assert_eq!(result.unwrap_err(), Failure::Capacity);
        } else {
            result.unwrap();
            assert_eq!(calls, 1);
        }
    }
}

#[test]
fn repeated_offline_restore_preserves_facts() {
    let mut rows = history();
    rows[0] = entry(
        0,
        "user",
        "prior-only\nAuthorization: Basic SYNTHETICMARKER",
    );
    for round in 0..2 {
        let cp = run(Mode::Normal, &rows, false, |call| {
            assert!(!call.prompt.contains("SYNTHETICMARKER"));
            Err(Failure::Unavailable(
                "Authorization: Digest SYNTHETICMARKER".into(),
            ))
        })
        .unwrap();
        assert!(
            !serde_json::to_string(&cp)
                .unwrap()
                .contains("SYNTHETICMARKER")
        );
        rows = cp.restore_with_id("checkpoint", &rows).unwrap();
        let summary = rows[0].message.fields["summary"].as_str().unwrap();
        assert!(summary.contains("prior-only"));
        if round == 1 {
            assert!(summary.contains("current-only"));
        }
        rows.extend((10..20).map(|i| entry(i, "user", "current-only")));
    }
}
#[test]
fn inventory_and_model_metadata() {
    let mut rows = history();
    let mut content = vec![];
    for tool in ["read", "write", "edit"] {
        for key in ["path", "file_path"] {
            content.push(json!({"type":"toolCall","id":format!("{tool}-{key}"),"name":tool,"arguments":{(key):"password=SYNTHETICMARKER"}}));
        }
    }
    for _ in 0..2 {
        content.push(
            json!({"type":"toolCall","id":"safe","name":"read","arguments":{"path":"safe.txt"}}),
        );
    }
    rows[0].message =
        serde_json::from_value(json!({"role":"assistant","content":content})).unwrap();
    let active = Model {
        context_window: 16387,
        ..Model::new("fake", "main")
    };
    let other = Model::new("fake", "Authorization: Basic SYNTHETICMARKER");
    let cp = Request {
        now: 0,
        date: "",
        active: &active,
        summary: Some(&other),
        mode: Mode::Normal,
        cancel: &AtomicBool::new(false),
    }
    .generate(&rows, |call| {
        assert!(!call.prompt.contains("SYNTHETICMARKER"));
        let mut usage = Usage::default();
        usage
            .extra
            .insert("note".into(), json!("password=SYNTHETICMARKER"));
        Ok(("ok".into(), usage))
    })
    .unwrap();
    assert_eq!(cp.details["readFiles"], json!(["safe.txt"]));
    assert_eq!(cp.details["modifiedFiles"], json!([]));
    assert_eq!(cp.summary.matches("safe.txt").count(), 1);
    assert!(
        !serde_json::to_string(&cp)
            .unwrap()
            .contains("SYNTHETICMARKER")
    );
    assert!(
        rows[0].message.fields["content"]
            .to_string()
            .contains("SYNTHETICMARKER")
    );
}

#[test]
fn conflicting_inventory_aliases_are_omitted() {
    let mut rows = history();
    rows[0].message=serde_json::from_value(json!({"role":"assistant","content":[{"type":"toolCall","name":"edit","id":"ambiguous","arguments":{"path":"one.txt","file_path":"two.txt"}}]})).unwrap();
    let cp = run(Mode::Normal, &rows, false, |_| reply("clean")).unwrap();
    assert_eq!(cp.details["modifiedFiles"], json!([]));
    assert_eq!(cp.summary, "clean");
}

/// Independent review of gate 25.04, R2-C: the head a compaction protects
/// and the tail it keeps, for actual messages, with the defaults the app
/// uses, in a saved chat and in one that is not saved. The answers are
/// `ContextCompressor._compression_boundaries` (`tests/reference/protection.py`).
#[test]
fn reference_protected_boundaries() {
    let record: serde_json::Value =
        serde_json::from_str(include_str!("reference/protection.json")).unwrap();
    let cases = record["cases"].as_array().unwrap();
    assert!(cases.len() >= 480);
    let mut diffs = vec![];
    for c in cases {
        let messages: Vec<Message> = serde_json::from_value(c[1].clone()).unwrap();
        let (durable, before, over) = (
            c[2].as_bool().unwrap(),
            c[3].as_bool().unwrap(),
            c[5].as_bool().unwrap(),
        );
        let budget = c[4].as_u64().unwrap() as usize;
        let got = waing_host::compaction::boundaries(&messages, budget, durable, before, over, None);
        let want = c[6]
            .as_array()
            .map(|w| (w[0].as_u64().unwrap() as usize, w[1].as_u64().unwrap() as usize));
        if got != want {
            diffs.push(format!(
                "{} durable={durable} before={before} budget={budget} over={over}: {got:?} vs {want:?}",
                c[0]
            ));
        }
    }
    assert!(diffs.is_empty(), "{} of {}:\n{}", diffs.len(), cases.len(), diffs.join("\n"));
    // The review's case, both sides of the boundary.
    let twelve = |durable| {
        let c = cases
            .iter()
            .find(|c| c[0] == "twelve" && c[2] == durable && c[3] == false && c[4] == 170)
            .unwrap();
        (c[6][0].as_u64().unwrap(), c[6][1].as_u64().unwrap())
    };
    assert_eq!((twelve(true), twelve(false)), ((0, 4), (3, 6)));
    // An unsaved chat that Python compacted, grown and cut again (K1-R2C-3,
    // ruled: as Python). `written` gives Python's choice of how to write the
    // first summary, and the next cut keeps a summary written as an answer.
    let second = record["second"].as_array().unwrap();
    assert!(second.len() >= 600);
    let mut diffs = vec![];
    for c in second {
        let messages: Vec<Message> = serde_json::from_value(c[1].clone()).unwrap();
        let head = c[2].as_u64().unwrap() as usize;
        let written = waing_host::compaction::written(&messages[..head], &messages[head + 1..]);
        let python = match written {
            Written::Answer => "assistant",
            Written::Question => "user",
            Written::IntoNext => match messages[head + 1].role.as_str() {
                "user" => "merged user",
                _ => "merged assistant",
            },
        };
        let (budget, over) = (c[4].as_u64().unwrap() as usize, c[5].as_bool().unwrap());
        // Python's merged message is the summary and the message behind it
        // in one. A cut at the summary and a cut right behind it are the same
        // answer: nothing lies between the summary and the kept tail.
        let same = |cut: Option<(usize, usize)>| {
            cut.map(|(first, tail)| (first, if tail == head + 1 { head } else { tail }))
        };
        let got = waing_host::compaction::boundaries(&messages, budget, false, true, over, Some(written));
        let want = c[6]
            .as_array()
            .map(|w| (w[0].as_u64().unwrap() as usize, w[1].as_u64().unwrap() as usize));
        if python != c[3] || same(got) != same(want) {
            diffs.push(format!(
                "{} budget={budget} over={over}: written {python} vs {}, {got:?} vs {want:?}",
                c[0], c[3]
            ));
        }
    }
    diffs.truncate(8);
    assert!(diffs.is_empty(), "of {}:\n{}", second.len(), diffs.join("\n"));
    // The review's case: after the first compaction of an unsaved chat, with
    // no answer behind the summary, the summary is what the cut keeps.
    let kept_summary = second.iter().filter(|c| c[6][1] == c[2] && c[3] == "assistant").count();
    assert!(kept_summary > 0, "no case keeps the summary as the last answer");
}

/// Acceptance 3 of K1: the summary written when no model could write one is
/// Python's text. `tests/reference/fallback.py` records
/// `ContextCompressor._fallback_summary_text` (`compressor.py:1556-1677`,
/// `:1853-1882`) on transcripts of actual messages.
#[test]
fn reference_fallback_summaries() {
    let record: serde_json::Value =
        serde_json::from_str(include_str!("reference/fallback.json")).unwrap();
    let cases = record["cases"].as_array().unwrap();
    assert!(cases.len() >= 19);
    let messages = |v: &serde_json::Value| -> Vec<Message> { serde_json::from_value(v.clone()).unwrap() };
    let mut diffs = vec![];
    for c in cases {
        let got = waing_host::compaction::fallback_summary(
            &messages(&c[1]),
            &messages(&c[2]),
            c[3].as_str(),
            None,
        );
        let want = c[4].as_str().unwrap();
        if got != want {
            let at = got
                .chars()
                .zip(want.chars())
                .position(|(a, b)| a != b)
                .unwrap_or(got.chars().count().min(want.chars().count()));
            let near = |s: &str| s.chars().skip(at.saturating_sub(60)).take(160).collect::<String>();
            diffs.push(format!(
                "{}: differs at character {at}\n  rust:   {:?}\n  python: {:?}",
                c[0],
                near(&got),
                near(want)
            ));
        }
    }
    assert!(diffs.is_empty(), "{} of {}:\n{}", diffs.len(), cases.len(), diffs.join("\n"));
    // Secrets are hidden by this program's own rule, not by Python's patterns
    // (recorded): none of them is in either text.
    let m = &record["masked"];
    let got = waing_host::compaction::fallback_summary(
        &messages(&m["dropped"]),
        &messages(&m["kept"]),
        m["reason"].as_str(),
        None,
    );
    for secret in m["secrets"].as_array().unwrap() {
        let secret = secret.as_str().unwrap();
        assert!(!got.contains(secret), "{secret} in:\n{got}");
        assert!(!m["python"].as_str().unwrap().contains(secret), "Python kept {secret}");
    }
}

mod local_parity {
    use super::*;
    use serde_json::Value;

    // ContextCompressor._find_tail_start with head 0, protect_last_n 3,
    // tail budget 42 and hence soft ceiling 63.
    fn call(i: usize, ids: &str) -> Entry {
        let mut m = entry(i, "assistant", "");
        let blocks: Vec<_> = ids.chars().map(|id| {
            json!({"type":"toolCall","id":id.to_string(),"name":format!("t{id}"),"arguments":{}})
        }).collect();
        m.message.fields.insert("content".into(), blocks.into());
        m.message
            .fields
            .insert("stop_reason".into(), "toolUse".into());
        m
    }

    fn result(i: usize, id: char) -> Entry {
        let mut m = entry(i, "toolResult", "r");
        m.message
            .fields
            .insert("tool_call_id".into(), id.to_string().into());
        m.message
            .fields
            .insert("tool_name".into(), format!("t{id}").into());
        m
    }

    fn priced_tail(key: &str, value: Value) -> String {
        let mut m = call(3, "c");
        m.message.fields["content"][0]["name"] = json!("t");
        m.message.fields["content"][0]["arguments"] = json!({(key):value});
        let rows = [
            entry(0, "user", &format!("{PREFIX} prior note")),
            entry(1, "user", "a"),
            entry(2, "user", ""),
            m,
            result(4, 'c'),
            entry(5, "user", "z"),
            entry(6, "assistant", "x"),
            entry(7, "user", "z"),
        ];
        prepare(&rows, 42, 3).first_kept
    }

    #[test]
    fn tool_argument_string_cuts_match_python_repr() {
        for (c, cut) in [
            ('a', 2),
            ('\u{030a}', 2),
            ('\u{202f}', 3),
            ('\u{a0}', 3),
            ('\u{200d}', 3),
            ('\u{e0001}', 3),
        ] {
            assert_eq!(
                priced_tail("x", json!(c.to_string().repeat(4))),
                format!("entry-{cut}"),
                "{c:?}"
            );
        }
    }

    #[test]
    fn tool_argument_number_cuts_match_python_repr() {
        for (key, x) in [
            ("x", 1e-5),
            ("xx", 1e-5),
            ("xxx", 1e-5),
            ("xx", 1e16),
            ("x", 1e-4),
            ("xx", 1.0),
        ] {
            assert_eq!(priced_tail(key, json!(x)), "entry-2", "{key}={x}");
        }
        // Omitting the zero in e-05 drops the argument below the 16-char boundary.
        assert_eq!(priced_tail("xxxx", json!(1e-5)), "entry-3");
    }

    #[test]
    fn historical_summary_keeps_only_the_trailing_note() {
        for prefix in [PREFIX, "[CONTEXT SUMMARY]:"] {
            let mut rows = history();
            rows[0] = entry(0, "user", &format!("  {prefix} prior note\n{END}\ncarry"));
            let p = prepare(&rows, 10000, 3);
            assert_eq!(p.previous.as_deref(), Some("prior note"));
            assert_eq!(
                p.middle.iter().map(Message::text).collect::<Vec<_>>(),
                ["carry", "msg1", "msg2"]
            );
        }
    }

    #[test]
    fn blank_assistant_cannot_displace_the_last_answer() {
        for (text, cut) in [("yes", 3), (" ", 1)] {
            let rows = [
                entry(0, "user", "earlier"),
                entry(1, "assistant", "answer"),
                entry(2, "user", &"x".repeat(800)),
                entry(3, "user", &"x".repeat(800)),
                entry(4, "assistant", text),
                entry(5, "user", "z"),
            ];
            assert_eq!(prepare(&rows, 42, 3).first_kept, format!("entry-{cut}"));
        }
    }

    #[test]
    fn synthetic_users_delimit_a_turn_without_anchoring_it() {
        fn synthetic(i: usize, text: &str) -> Entry {
            let mut m = entry(i, "user", text);
            m.message
                .fields
                .insert("_non_turn_user".into(), true.into());
            m
        }
        for (last, cut) in [
            (entry(3, "user", "z"), 3),
            (synthetic(3, "z"), 1),
            (entry(3, "user", "[CONTEXT SUMMARY]: z"), 1),
        ] {
            for earlier in [0, 1] {
                let mut rows = [
                    entry(0, "user", &"x".repeat(800)),
                    synthetic(1, &"x".repeat(800)),
                    synthetic(2, &"x".repeat(800)),
                    last.clone(),
                    entry(4, "assistant", " "),
                    entry(5, "assistant", " "),
                ];
                rows[earlier] = entry(earlier, "user", "earlier");
                assert_eq!(
                    prepare(&rows, 42, 3).first_kept,
                    format!("entry-{cut}"),
                    "earlier={earlier}, last={last:?}"
                );
            }
        }
    }

    #[test]
    fn restore_preserves_retained_ids_and_repairs_missing_results_in_order() {
        let cp = Checkpoint {
            mode: Mode::Normal,
            summary: "prior".into(),
            first_kept_entry_id: "entry-1".into(),
            tokens_before: 100,
            details: json!({}),
            usage: vec![],
        };
        // Compressor._sanitize_tool_pairs emits missing results immediately
        // after their call block. Real results keep their input order.
        for (ids, results, expected) in [
            ("c", "", "c"),
            ("ab", "b", "ab"),
            ("ab", "a", "ba"),
            ("ab", "", "ab"),
            ("ab", "ba", "ba"),
            ("ab", "ax", "ba"),
            ("", "x", ""),
        ] {
            let mut rows = vec![call(0, "x")]; // outside the cut, cannot rescue x
            if !ids.is_empty() {
                rows.push(call(1, ids));
            }
            for c in results.chars() {
                rows.push(result(rows.len(), c));
            }
            let saved = cp.restore_with_id("saved", &rows).unwrap();
            assert_eq!(saved[0].id, "saved");
            let mut first = 1;
            if !ids.is_empty() {
                assert_eq!(saved[1], rows[1]);
                first += 1;
            }
            let tail = &saved[first..];
            assert_eq!(tail.len(), expected.len(), "calls={ids}, results={results}");
            for (m, c) in tail.iter().zip(expected.chars()) {
                assert_eq!(m.message.role, "toolResult");
                assert_eq!(m.message.fields["tool_call_id"], c.to_string());
                assert_eq!(m.message.fields["tool_name"], format!("t{c}"));
                if results.contains(c) {
                    assert_eq!(
                        m,
                        rows.iter()
                            .find(|r| r.message.fields.get("tool_call_id")
                                == Some(&json!(c.to_string())))
                            .unwrap()
                    );
                } else {
                    assert_eq!(
                        m.message.fields["content"],
                        json!([{"type":"text","text":"[Result from earlier conversation - see context summary above]"}])
                    );
                    assert_eq!(m.message.fields["is_error"], false);
                }
            }
            let unique: std::collections::HashSet<_> = saved.iter().map(|r| &r.id).collect();
            assert_eq!(unique.len(), saved.len());
        }
    }

    #[test]
    fn delayed_result_retains_its_position_and_entry_id() {
        let cp = Checkpoint {
            mode: Mode::Normal,
            summary: "prior".into(),
            first_kept_entry_id: "entry-1".into(),
            tokens_before: 100,
            details: json!({}),
            usage: vec![],
        };
        let mut rows = [
            call(1, "abc"),
            entry(2, "user", "intervening"),
            result(3, 'b'),
        ];
        rows[2].id = "compaction-result-2".into();
        let saved = cp.restore_with_id("compaction-result-1", &rows).unwrap();
        assert_eq!(saved.len(), 6);
        assert_eq!(saved[0].id, "compaction-result-1");
        assert_eq!(saved[1], rows[0]);
        assert_eq!(saved[2].message.fields["tool_call_id"], "a");
        assert_eq!(saved[3].message.fields["tool_call_id"], "c");
        assert_eq!(saved[4..], rows[1..]);
        let unique: std::collections::HashSet<_> = saved.iter().map(|r| &r.id).collect();
        assert_eq!(unique.len(), saved.len());
    }

    #[test]
    fn historical_summary_tag_preserves_following_text() {
        let mut rows = history();
        rows[0] = entry(
            0,
            "user",
            "The conversation history before this point was compacted into the following summary:\n\n<summary>prior note</summary>\ncarry",
        );
        let p = prepare(&rows, 10000, 3);
        assert_eq!(p.previous.as_deref(), Some("prior note"));
        assert_eq!(
            p.middle.iter().map(Message::text).collect::<Vec<_>>(),
            ["carry", "msg1", "msg2"]
        );
    }

    #[test]
    fn summary_search_uses_the_latest_wrapper_and_first_end_marker() {
        for role in ["assistant", "toolResult"] {
            let mut rows = history();
            rows[0] = entry(0, "user", &format!("{PREFIX} earlier"));
            rows[1] = entry(1, role, "");
            rows[1].message.fields.insert(
                "content".into(),
                json!([{"type":"text","text":"[CONTEXT SUMMARY]: copied example"}]),
            );
            if role == "assistant" {
                // As the last answer it belongs to the tail, outside the summary search.
                let retained = prepare(&rows, 10000, 3);
                assert_eq!(retained.first_kept, "entry-1");
                assert_eq!(retained.previous.as_deref(), Some("earlier"));
            }
            rows[4] = entry(4, "assistant", "msg4");
            let p = prepare(&rows, 10000, 3);
            assert_eq!(p.first_kept, "entry-3");
            assert_eq!(p.previous.as_deref(), Some("copied example"));
            // Python drops the older summary here (`compressor.py:1266-1270`).
            // It stays, as a row at its place (K1-S4-9, live finding L1-6).
            assert_eq!(p.middle.len(), 2);
            assert_eq!(p.middle[0].role, "compactionSummary");
            assert_eq!(p.middle[0].fields["summary"], "earlier");
            assert_eq!(p.middle[1].text(), "msg2");
        }
        let mut rows = history();
        rows[0] = entry(
            0,
            "user",
            &format!("{PREFIX} explain </summary> here\n{END}\ncarry"),
        );
        let p = prepare(&rows, 10000, 3);
        assert_eq!(p.previous.as_deref(), Some("explain"));
        assert_eq!(p.middle[0].text(), format!("here\n{END}\ncarry"));
    }
}

#[test]
fn legacy_summary_removes_unsaved_head_protection() {
    let mut messages: Vec<_> = history().into_iter().map(|e| e.message).collect();
    assert_eq!(protected_head(&messages, false, false), 3);
    for prefix in [
        "  [CONTEXT SUMMARY]: ",
        &format!("  {PREFIX}"),
        "The conversation history before this point was compacted into the following summary:\n\n<summary>",
    ] {
        messages[0] = entry(0, "user", &format!("{prefix}note")).message;
        assert_eq!(protected_head(&messages, false, false), 0, "{prefix}");
    }
}

/// The one approved difference of the fallback summary (ruling on K1 slice 4,
/// option B). The same chat is compacted twice; the second summary call
/// fails. Python's second summary no longer holds the fact its first summary
/// recorded. Rust writes Python's text and then one section with the summary
/// it replaces.
#[test]
fn a_fallback_summary_carries_the_summary_it_replaces_and_python_drops_it() {
    let record: serde_json::Value =
        serde_json::from_str(include_str!("reference/fallback.json")).unwrap();
    let c = &record["carried"];
    let history: Vec<Message> = serde_json::from_value(c["history"].clone()).unwrap();
    let kept = c["firstKept"].as_u64().unwrap() as usize;
    let (python, fact) = (c["python"].as_str().unwrap(), c["fact"].as_str().unwrap());
    let previous = history[0].fields["summary"].as_str().unwrap();
    let reason = Some("HTTP 500: upstream exploded");
    let fallback = waing_host::compaction::fallback_summary;

    assert!(previous.contains(fact) && !python.contains(fact));
    assert_eq!(fallback(&history[1..kept], &history[kept..], reason, None), python);
    let carried = fallback(&history[1..kept], &history[kept..], reason, Some(previous));
    assert_eq!(
        carried,
        format!("{python}\n\n## Previous Summary\n{previous}"),
        "Python's text, then the one section"
    );
    // The section is bounded: a long summary is cut to 2,000 characters.
    let long = format!("{fact} {}", "old ".repeat(2000));
    let carried = fallback(&history[1..kept], &history[kept..], reason, Some(&long));
    let section = carried.strip_prefix(python).unwrap();
    let body = section.strip_prefix("\n\n## Previous Summary\n").unwrap();
    assert!(body.starts_with(fact));
    assert!(body.chars().count() <= 2000, "{}", body.chars().count());
    // A summary that holds the heading itself does not make a second section.
    let quoting = format!("## Goal\n{fact}\n\n## Previous Summary\nolder text");
    let carried = fallback(&history[1..kept], &history[kept..], reason, Some(&quoting));
    assert_eq!(carried.matches("## Previous Summary").count(), 1, "{carried}");
    assert!(carried.ends_with(&format!("## Goal\n{fact}\n\nolder text")), "{carried}");
    // Tokens Python's summaries hide wherever they stand (`compressor.py:176-187`).
    let secret = "AIza0123456789abcdef-ghij";
    let carried = fallback(&history[1..kept], &history[kept..], reason, Some(&format!("key {secret}\u{e9} and ghp_abcdefgh12345678 and pplx-abcdefghij1 end")));
    assert!(!carried.contains("AIza0123456789abcdef") && !carried.contains("ghp_abcdefgh") && !carried.contains("pplx-abcdefghij1"), "{carried}");
}

/// A deliberate difference from Python (live finding L1-6). A chat holds a
/// summary, two dispatches, then another summary. Python summarises only what
/// stands behind the newest summary (`compressor.py:1266-1270`, `:1772-1806`):
/// `tests/reference/between.py` records that its request holds neither the
/// dispatches nor the older summary, so no later summary can know them. Here
/// the request holds all three.
#[test]
fn turns_between_two_summaries_are_summarised_and_python_drops_them() {
    let record: serde_json::Value =
        serde_json::from_str(include_str!("reference/between.json")).unwrap();
    assert_eq!(record["python"], json!({"older":false,"between":false,"newest":true}));
    let history: Vec<Message> = serde_json::from_value(record["history"].clone()).unwrap();
    let rows: Vec<Entry> = history
        .into_iter()
        .enumerate()
        .map(|(i, message)| Entry { id: i.to_string(), message })
        .collect();
    let mut prompt = String::new();
    let c = run(Mode::Normal, &rows, false, |call| {
        prompt = call.prompt.to_owned();
        reply("ok")
    })
    .unwrap();
    let kept: usize = c.first_kept_entry_id.parse().unwrap();
    assert!(kept > 5, "the cut is behind the second summary: {kept}");
    for name in ["older", "between", "newest"] {
        let text = record["texts"][name].as_str().unwrap();
        assert!(prompt.contains(text), "{name}: {text} is not in the summary request");
    }
    // The newest summary is the one being updated; the older one is a row.
    let (previous, turns) = prompt.split_once("NEW TURNS TO INCORPORATE:").unwrap();
    assert!(previous.contains("DEPOT-KAPPA-29") && !previous.contains("ROUTE-ALPHA-11"));
    assert!(turns.find("ROUTE-ALPHA-11").unwrap() < turns.find("Violet Bend").unwrap());

    // The same for the kept head of an unsaved chat: three messages in front
    // of the summary are summarised at the next compaction, not dropped.
    let mut rows = rows;
    rows.splice(0..5, [entry(90, "user", "HEAD-FACT-73 is the gate code"), entry(91, "assistant", "noted")]);
    let mut prompt = String::new();
    run(Mode::Normal, &rows, false, |call| {
        prompt = call.prompt.to_owned();
        reply("ok")
    })
    .unwrap();
    assert!(prompt.contains("HEAD-FACT-73"), "the head is not in the summary request");
}

/// What a test compares of a message: the role and each block.
fn block_view(messages: &[Message]) -> serde_json::Value {
    use serde_json::{Value, json};
    messages
        .iter()
        .map(|m| {
            let blocks: Vec<Value> = match m.fields.get("content") {
                Some(Value::String(text)) => vec![json!(["text", text])],
                Some(Value::Array(blocks)) => blocks
                    .iter()
                    .map(|b| match b["type"].as_str() {
                        Some("text") => json!(["text", b["text"]]),
                        Some("toolCall") => json!(["toolCall", b["name"], b["arguments"]]),
                        other => json!([other]),
                    })
                    .collect(),
                _ => vec![],
            };
            json!([m.role, blocks])
        })
        .collect()
}

/// Acceptance 9 of K1, first half: the summary model sees old tool output as
/// one line, a repeated output once, and large old arguments as a record,
/// in Python's text. `tests/reference/prune.py` records
/// `prune_old_tool_results` (`compressor.py:860-934`) and
/// `_serialize_for_summary` (`:1456-1555`) on transcripts of actual messages.
#[test]
fn reference_summary_source() {
    let record: serde_json::Value = serde_json::from_str(include_str!("reference/prune.json")).unwrap();
    let cases = record["cases"].as_array().unwrap();
    assert!(cases.len() >= 17);
    let mut diffs = vec![];
    for c in cases {
        let messages: Vec<Message> = serde_json::from_value(c[1].clone()).unwrap();
        let pruned = waing_host::compaction::pruned(&messages);
        let view = block_view(&pruned);
        if view != c[2] {
            let at = view
                .as_array()
                .unwrap()
                .iter()
                .zip(c[2].as_array().unwrap())
                .position(|(a, b)| a != b)
                .unwrap_or(0);
            let near = |v: &serde_json::Value| v[at].to_string().chars().take(300).collect::<String>();
            diffs.push(format!(
                "{}: message {at} is pruned differently\n  rust:   {}\n  python: {}",
                c[0],
                near(&view),
                near(&c[2])
            ));
        }
        let got = waing_host::compaction::summary_source(&pruned);
        let want = c[3].as_str().unwrap();
        if got != want {
            let at = got
                .chars()
                .zip(want.chars())
                .position(|(a, b)| a != b)
                .unwrap_or(got.chars().count().min(want.chars().count()));
            let near = |s: &str| s.chars().skip(at.saturating_sub(60)).take(160).collect::<String>();
            diffs.push(format!(
                "{}: the text differs at character {at}\n  rust:   {:?}\n  python: {:?}",
                c[0],
                near(&got),
                near(want)
            ));
        }
    }
    diffs.truncate(8);
    assert!(diffs.is_empty(), "of {}:\n{}", cases.len(), diffs.join("\n"));
    // The cases hold what the acceptance point names.
    let all = cases.iter().map(|c| c[3].as_str().unwrap()).collect::<String>();
    for text in [
        "[read] result elided (431 chars, 9 lines)",
        "[Duplicate tool output - same content as a more recent call]",
        "\"content_omitted\": true",
        "\"_waing_omitted_tool_argument\": true",
        "\n...[truncated]...\n",
    ] {
        assert!(all.contains(text), "{text}");
    }
}

/// Acceptance 9 of K1, second half: images in front of the newest question
/// that holds one become "[Attached image - stripped after compression]"
/// (`_strip_historical_media`, `compressor.py:1079-1112`).
#[test]
fn reference_stripped_images() {
    let record: serde_json::Value = serde_json::from_str(include_str!("reference/prune.json")).unwrap();
    let cases = record["images"].as_array().unwrap();
    assert!(cases.len() >= 7);
    let mut stripped = 0;
    for c in cases {
        let mut messages: Vec<Message> = serde_json::from_value(c[1].clone()).unwrap();
        let before = messages.clone();
        waing_host::compaction::strip_images(&mut messages);
        assert_eq!(block_view(&messages), c[2], "{}", c[0]);
        stripped += usize::from(messages != before);
    }
    assert!(stripped >= 3, "{stripped} cases change anything");
}

/// The summary request of a compaction holds the pruned text: the old
/// result as one line, the newest twenty messages as they are.
#[test]
fn a_compaction_asks_for_a_summary_of_the_pruned_chat() {
    use serde_json::json;
    let long = (0..40).map(|i| format!("row {i} of the listing")).collect::<Vec<_>>().join("\n");
    let mut rows = vec![entry(0, "user", "list the directory")];
    let mut push = |role: &str, fields: serde_json::Value| {
        let mut e = entry(rows.len(), role, "");
        for (key, value) in fields.as_object().unwrap() {
            e.message.fields.insert(key.clone(), value.clone());
        }
        rows.push(e);
    };
    push("assistant", json!({"stop_reason": "toolUse", "content": [
        {"type": "toolCall", "id": "old", "name": "bash", "arguments": {"command": "ls -R"}}]}));
    push("toolResult", json!({"tool_call_id": "old", "tool_name": "bash", "is_error": false,
        "content": [{"type": "text", "text": long}]}));
    for i in 0..12 {
        let role = if i % 2 == 0 { "assistant" } else { "user" };
        push(role, json!({"content": [{"type": "text", "text": format!("turn {i} {}", "w".repeat(4000))}]}));
    }
    // Among the last twenty messages, and summarised: it stays as it is.
    push("assistant", json!({"stop_reason": "toolUse", "content": [
        {"type": "toolCall", "id": "new", "name": "bash", "arguments": {"command": "ls"}}]}));
    push("toolResult", json!({"tool_call_id": "new", "tool_name": "bash", "is_error": false,
        "content": [{"type": "text", "text": long.replace("row", "entry")}]}));
    for i in 12..30 {
        let role = if i % 2 == 0 { "assistant" } else { "user" };
        push(role, json!({"content": [{"type": "text", "text": format!("turn {i} {}", "w".repeat(4000))}]}));
    }
    let seen = std::cell::RefCell::new(String::new());
    let c = run(Mode::Normal, &rows, false, |call| {
        *seen.borrow_mut() = call.prompt.to_string();
        reply("## Historical Task Snapshot\nlisted")
    })
    .unwrap();
    assert_eq!(c.summary.lines().next(), Some("## Historical Task Snapshot"));
    let prompt = seen.borrow();
    let lines = long.matches('\n').count() + 1;
    let line = format!("[TOOL RESULT old]: [bash] result elided ({} chars, {lines} lines)", long.chars().count());
    assert!(prompt.contains(&line), "{line} is not in the request");
    assert!(!prompt.contains("row 7 of the listing"));
    assert!(prompt.contains("entry 7 of the listing"), "a result among the last twenty was pruned");
    assert!(prompt.contains("[ASSISTANT]: \n[Tool calls:\n  bash({\"command\": \"ls -R\"})\n]"));
}

/// The last twenty messages are counted as Python counts them: a shell
/// command the user kept out of context is no message there
/// (`default_convert_to_llm` drops it before `prune_old_tool_results`).
#[test]
fn a_row_the_model_never_sees_is_not_one_of_the_last_twenty() {
    use serde_json::json;
    let message = |v: serde_json::Value| -> Message { serde_json::from_value(v).unwrap() };
    let output = "o".repeat(300);
    let chat = |extra: usize, hidden: bool| -> Vec<Message> {
        let mut all = vec![
            message(json!({"role":"assistant","stop_reason":"toolUse","content":[
                {"type":"toolCall","id":"a","name":"read","arguments":{"path":"a"}}]})),
            message(json!({"role":"toolResult","tool_call_id":"a","tool_name":"read","is_error":false,
                "content":[{"type":"text","text":output}]})),
        ];
        all.extend((0..extra).map(|i| message(json!({"role":"user","content":format!("q{i}")}))));
        if hidden {
            all.push(message(json!({"role":"bashExecution","command":"ls","output":"x","exclude_from_context":true})));
        }
        all
    };
    let result = |messages: &[Message]| pruned(messages)[1].text();
    assert_eq!(result(&chat(19, false)), output);
    assert_eq!(result(&chat(20, false)), "[read] result elided (300 chars, 1 lines)");
    assert_eq!(result(&chat(19, true)), output, "the hidden row was counted");
    assert_eq!(result(&chat(20, true)), "[read] result elided (300 chars, 1 lines)");
}

fn body_at(tokens: usize) -> String {
    format!("{VALID}{}", "x".repeat(tokens * 4 - VALID.chars().count()))
}

#[test]
fn deep_body_boundaries_allow_exactly_one_repair() {
    let rows = [
        entry(0, "user", &"x".repeat(24_000)),
        entry(1, "assistant", "done"),
    ];
    for (initial, repaired, passes) in
        [(2047, 0, 1), (2048, 0, 1), (2049, 4096, 2), (2049, 4097, 2)]
    {
        let mut calls = 0;
        let result = run(Mode::Deep, &rows, false, |call| {
            calls += 1;
            assert_eq!(call.prompt.contains("<candidate-checkpoint>"), calls == 2);
            reply(&body_at(if calls == 1 { initial } else { repaired }))
        });
        assert_eq!(calls, passes);
        if repaired > 4096 {
            assert_eq!(result.unwrap_err(), Failure::Validation);
        } else {
            let checkpoint = result.unwrap();
            assert_eq!(checkpoint.details["repairCount"], passes - 1);
            assert_eq!(checkpoint.summary, body_at(repaired.max(initial)));
        }
    }
}

#[test]
fn deep_savings_counts_the_wrapper_and_accepts_equality() {
    let rows = [
        entry(0, "user", &"x".repeat(2999 * 4)),
        entry(1, "assistant", "done"),
    ];
    let wrapper = format!("{PREFIX}\n\n\n{END}").chars().count();
    for saved in [255, 256] {
        let chars = (3000 - saved) * 4 - wrapper;
        let candidate = format!("{VALID}{}", "x".repeat(chars - VALID.chars().count()));
        let mut calls = 0;
        let result = run(Mode::Deep, &rows, false, |_| {
            calls += 1;
            reply(&candidate)
        });
        assert_eq!(calls, 2);
        if saved == 255 {
            assert_eq!(result.unwrap_err(), Failure::InsufficientReduction);
        } else {
            let checkpoint = result.unwrap();
            assert_eq!(checkpoint.tokens_before, 3000);
            assert_eq!(checkpoint.details["handoffTokens"], 2744);
        }
    }
}

#[test]
fn deep_savings_after_removing_a_leading_file_list_match_python() {
    let rows = [
        entry(0, "user", &"x".repeat(2999 * 4)),
        entry(1, "assistant", "done"),
    ];
    for saved in [255, 256, 257] {
        let wrapper = format!("{PREFIX}\n\n\n{END}").chars().count();
        let chars = (3000 - saved) * 4 - wrapper;
        let body = format!("{VALID}{}", "x".repeat(chars - VALID.chars().count()));
        let mut calls = 0;
        let result = run(Mode::Deep, &rows, false, |_| {
            calls += 1;
            reply(&format!("<read-files>invented</read-files>\n\n{body}"))
        });
        assert_eq!(calls, 2);
        if saved == 255 {
            assert_eq!(result.unwrap_err(), Failure::InsufficientReduction);
        } else {
            let checkpoint = result.unwrap();
            assert_eq!(checkpoint.summary, format!("\n\n{body}"));
            assert_eq!(checkpoint.details["handoffTokens"], 3000 - saved);
        }
    }
}

#[test]
fn deep_provider_history_omits_whitespace_left_by_an_unverified_file_list() {
    let rows = completed();
    let checkpoint = run(Mode::Deep, &rows, false, |_| {
        reply(&format!("<modified-files>invented</modified-files>\n\n{VALID}"))
    })
    .unwrap();
    let restored = checkpoint.restore(&rows).unwrap().remove(0).message;
    assert!(restored.fields["summary"].as_str().unwrap().starts_with('\n'));
    assert_eq!(
        provider_history(&[restored])[0].text(),
        format!("{PREFIX}\n{}\n\n{END}\n\n", VALID.trim())
    );
}

#[test]
fn deep_body_ceiling_applies_after_restoring_verified_file_anchors() {
    let mut call = entry(1, "assistant", "");
    call.message.fields.insert("content".into(), json!([
        {"type":"toolCall","name":"read","id":"one","arguments":{"path":"verified.txt"}}
    ]));
    let mut result = entry(2, "toolResult", "done");
    result.message.fields.insert("tool_call_id".into(), json!("one"));
    let rows = [
        entry(0, "user", &"x".repeat(24_000)),
        call,
        result,
        entry(3, "assistant", "done"),
    ];
    let anchor = "\n\n<read-files>\nverified.txt\n</read-files>";
    let exact = 4096 * 4 - anchor.chars().count();
    for chars in [exact, exact + 1, 4095 * 4] {
        let repaired = format!("{VALID}{}", "x".repeat(chars - VALID.chars().count()));
        let mut calls = 0;
        let checkpoint = run(Mode::Deep, &rows, false, |_| {
            calls += 1;
            reply(if calls == 1 { "invalid" } else { &repaired })
        });
        assert_eq!(calls, 2);
        if chars == exact {
            let saved = checkpoint.unwrap();
            assert_eq!(saved.summary, format!("{repaired}{anchor}"));
            assert_eq!(saved.summary.chars().count(), 4096 * 4);
        } else {
            assert_eq!(checkpoint.unwrap_err(), Failure::Validation);
        }
    }
}

#[test]
fn deep_file_tag_removal_must_leave_all_required_headings() {
    // The model put a required heading inside its untrusted file inventory.
    let malformed = VALID.replace("## Goal", "<read-files>\n## Goal\n</read-files>");
    for repair_succeeds in [true, false] {
        let mut calls = 0;
        let result = run(Mode::Deep, &completed(), false, |call| {
            calls += 1;
            if calls == 2 {
                assert!(call.prompt.contains(&malformed));
                if repair_succeeds {
                    return reply(VALID);
                }
            }
            reply(&malformed)
        });
        assert_eq!(calls, 2);
        if repair_succeeds {
            let checkpoint = result.unwrap();
            assert_eq!(checkpoint.details["repairCount"], 1);
            assert!(checkpoint.summary.contains("## Goal"));
            assert!(!checkpoint.summary.contains("<read-files>"));
        } else {
            assert_eq!(result.unwrap_err(), Failure::Validation);
        }
    }
}

#[test]
fn deep_dangling_inventory_tags_cannot_capture_the_verified_section() {
    for tag in ["<read-files>", "<modified-files>", "</read-files>", "</modified-files>"] {
        let mut calls = 0;
        let result = run(Mode::Deep, &completed(), false, |_| {
            calls += 1;
            reply(&format!("{VALID}\n{tag}\ninvented.txt"))
        });
        assert_eq!(calls, 2, "{tag}");
        assert_eq!(result.unwrap_err(), Failure::Validation);
    }
}
