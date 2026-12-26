use serde_json::json;
use std::sync::atomic::AtomicBool;
use waing_ai::{Protocol, stream::Decoder};

#[test]
fn chat_text_is_not_a_tool() {
    let frame = json!({"id":"c","choices":[{"index":0,"delta":{"content":"x"},"finish_reason":"tool_calls"}]});
    let wire = format!("data: {frame}\r\n\r\n");
    let mut preview = String::new();
    let r: waing_host::r#loop::Response = waing_ai::decode(
        Protocol::Chat,
        "fixture",
        "model",
        wire.as_bytes().chunks(1),
        &AtomicBool::new(false),
        &mut |s| preview.push_str(s),
    );
    assert_eq!(r.message.fields["stop_reason"], "stop");
    assert_eq!(
        r.message.fields["content"],
        json!([{"type":"text","text":"x"}])
    );
    assert_eq!(preview, "x");
    assert_eq!(
        r.events,
        ["start", "text_start", "text_delta", "text_end", "done"]
    );
}

fn call() -> String {
    let start = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"id","function":{"name":"handoff","arguments":"{\"q\":"}}]}}]});
    let end = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"雪\"}"}}]},"finish_reason":"tool_calls"}]});
    format!("data: {start}\n\ndata: {end}\n\n")
}

#[test]
fn incremental_finish_rejects_late_failure() {
    for (suffix, cancel, stop) in [
        ("", false, "toolUse"),
        ("data: {", false, "error"),
        ("", true, "aborted"),
    ] {
        let mut decoder = Decoder::new(Protocol::Chat);
        for chunk in (call() + suffix).as_bytes().chunks(1) {
            decoder
                .push(chunk, &AtomicBool::new(false), &mut |_| {})
                .unwrap();
        }
        let r = decoder.finish("p", "m", &AtomicBool::new(cancel), None);
        assert_eq!(r.message.fields["stop_reason"], stop);
        if stop == "toolUse" {
            assert_eq!(r.message.fields["content"][0]["arguments"]["q"], "雪");
        } else {
            assert_eq!(r.message.fields["content"], json!([]));
            assert_eq!(r.events.last(), Some(&"error"));
            assert_eq!(r.events.iter().filter(|&&kind| kind == "error").count(), 1);
            assert!(!r.events.contains(&"done"));
        }
    }
}

#[test]
fn failed_push_cannot_publish_a_call() {
    let abort = AtomicBool::new(false);
    let mut wire = call().into_bytes();
    wire.resize(16 * 1024 * 1024, b'\n');
    for overflow in [false, true] {
        let mut decoder = Decoder::new(Protocol::Chat);
        decoder.push(&wire, &abort, &mut |_| {}).unwrap();
        if overflow {
            assert!(decoder.push(b"\n", &abort, &mut |_| panic!()).is_err());
            assert!(decoder.push(b"", &abort, &mut |_| panic!()).is_err());
        }
        let r = decoder.finish("p", "m", &abort, None);
        if overflow {
            assert_eq!(r.message.fields["content"], json!([]));
            assert_eq!(r.message.fields["error_message"], "Response too large");
            assert_eq!(r.events.last(), Some(&"error"));
            assert!(!r.events.contains(&"done"));
        } else {
            assert_eq!(r.message.fields["stop_reason"], "toolUse");
        }
    }
}

fn replay(protocol: Protocol, frames: &[serde_json::Value], width: usize) -> waing_ai::Response {
    let wire: String = frames
        .iter()
        .map(|frame| format!("data: {frame}\n\n"))
        .collect();
    waing_ai::decode(
        protocol,
        "provider",
        "model",
        wire.as_bytes().chunks(width),
        &AtomicBool::new(false),
        &mut |_| {},
    )
}

#[test]
fn closed_response_item_rejects_later_fragments() {
    let item =
        json!({"type":"function_call","id":"i","call_id":"c","name":"read","arguments":"{}"});
    for late in [
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":"}"}),
        json!({"type":"response.reasoning_summary_part.done","output_index":0}),
    ] {
        let start = if late["type"] == "response.function_call_arguments.delta" {
            "{"
        } else {
            "{}"
        };
        let frames = [
            json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":start}),
            json!({"type":"response.output_item.done","output_index":0,"item":item}),
            late,
            json!({"type":"response.completed","response":{"status":"completed","output":[item]}}),
        ];
        for width in [1, 7, usize::MAX] {
            let result = replay(Protocol::Responses, &frames, width);
            assert_eq!(result.message.fields["stop_reason"], "error");
            assert_eq!(result.message.fields["content"], json!([]));
            assert_eq!(result.events.last(), Some(&"error"));
            assert_eq!(result.events.iter().filter(|&&e| e == "error").count(), 1);
            assert!(!result.events.contains(&"done"));
        }
    }
}

#[test]
fn mistral_interleaves_tool_fragments_with_text() {
    let frames = [
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"a","function":{"name":"read","arguments":"{"}}]}}]}),
        json!({"choices":[{"delta":{"content":"a"}}]}),
        json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}}]}),
        json!({"choices":[{"delta":{"content":"b"},"finish_reason":"tool_calls"}]}),
    ];
    let r = replay(Protocol::Mistral, &frames, 1);
    assert_eq!(
        r.events,
        [
            "start",
            "toolcall_start",
            "toolcall_delta",
            "text_start",
            "text_delta",
            "toolcall_delta",
            "text_delta",
            "text_end",
            "toolcall_end",
            "done"
        ]
    );
    assert_eq!(r.message.text(), "ab");
}

#[test]
fn cancelled_push_stays_aborted_when_finish_flag_is_clear() {
    let mut decoder = Decoder::new(Protocol::Chat);
    assert_eq!(
        decoder.push(b"data:", &AtomicBool::new(true), &mut |_| {}),
        Err("Cancelled")
    );
    let response = decoder.finish("p", "m", &AtomicBool::new(false), None);
    assert_eq!(response.message.fields["stop_reason"], "aborted");
    assert_eq!(response.message.fields["content"], json!([]));
    assert_eq!(response.events, ["start", "error"]);
}

fn response_text_sequence(first_delta: bool, second: &str, closing: &str) {
    let item = |s: &str| json!({"type":"message","content":[{"type":"output_text","text":s}]});
    let done = |i: u64, s: &str| json!({"type":"response.output_item.done","output_index":i,"item":item(s)});
    let mut frames = Vec::new();
    let mut events = vec!["start", "text_start"];
    if first_delta {
        frames.push(json!({"type":"response.output_text.delta","delta":"A"}));
        events.push("text_delta");
    }
    frames.push(done(0, "A"));
    events.push("text_end");
    if !second.is_empty() {
        let mut delta = json!({"type":"response.output_text.delta","delta":"B"});
        if second == "indexed" {
            delta["output_index"] = json!(1);
        }
        frames.extend([delta, done(1, "B")]);
        events.extend(["text_start", "text_delta", "text_end"]);
    } else if closing == "AB" {
        events.extend(["text_start", "text_end"]);
    }
    events.push("done");
    let output: Vec<_> = closing.chars().map(|s| item(&s.to_string())).collect();
    frames.push(
        json!({"type":"response.completed","response":{"status":"completed","output":output}}),
    );
    let wire: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    for width in [1, 7, wire.len()] {
        for observe in [false, true] {
            let mut preview = String::new();
            let r = waing_ai::decode(
                Protocol::Responses,
                "p",
                "m",
                wire.as_bytes().chunks(width),
                &AtomicBool::new(false),
                &mut |s| {
                    if observe {
                        preview.push_str(s)
                    }
                },
            );
            if closing == "X" {
                assert_eq!(r.message.fields["stop_reason"], "error");
                assert_eq!(r.message.fields["content"], json!([]));
                assert!(!r.events.contains(&"done"));
            } else {
                assert_eq!(r.message.fields["stop_reason"], "stop");
                assert_eq!(r.message.text(), closing);
                assert_eq!(r.events, events);
                assert_eq!(preview, if observe { closing } else { "" });
            }
        }
    }
}

#[test]
fn responses_done_previews_once() {
    response_text_sequence(false, "", "A");
}
#[test]
fn responses_done_allows_fuller_terminal() {
    response_text_sequence(false, "", "AB");
}
#[test]
fn responses_done_rejects_conflicting_terminal() {
    response_text_sequence(false, "", "X");
}
#[test]
fn responses_done_then_unindexed_delta() {
    response_text_sequence(false, "unindexed", "AB");
}
#[test]
fn responses_done_then_indexed_delta() {
    response_text_sequence(false, "indexed", "AB");
}
#[test]
fn responses_separate_unindexed_items() {
    response_text_sequence(true, "unindexed", "AB");
}

#[test]
fn responses_resegmented_terminal_does_not_repeat_preview() {
    let item = |s: &str| json!({"type":"message","content":[{"type":"output_text","text":s}]});
    let frames = [
        json!({"type":"response.output_text.delta","delta":"AB"}),
        json!({"type":"response.completed","response":{"status":"completed","output":[item("A"),item("B")]}}),
    ];
    let wire: String = frames.iter().map(|f| format!("data: {f}\n\n")).collect();
    let mut preview = String::new();
    let r = waing_ai::decode(
        Protocol::Responses,
        "p",
        "m",
        wire.as_bytes().chunks(1),
        &AtomicBool::new(false),
        &mut |s| preview.push_str(s),
    );
    assert_eq!(r.message.text(), "AB");
    assert_eq!(preview, "AB");
}

mod reconciliation {
    use std::sync::atomic::AtomicBool;
    use waing_ai::{Protocol, decode};

    const THINK: &str =
        r#"{"type":"reasoning","id":"rs","summary":[{"type":"summary_text","text":"p"}]}"#;
    const A: &str = r#"{"type":"message","content":[{"type":"output_text","text":"A"}]}"#;
    const B: &str = r#"{"type":"message","content":[{"type":"output_text","text":"B"}]}"#;
    const CALL: &str =
        r#"{"type":"function_call","id":"fc","call_id":"c","name":"echo","arguments":"{}"}"#;

    fn check(delta: &str, items: &[&str], closing: &[&str], stop: &str, expected: &str) {
        let mut wire = String::new();
        if !delta.is_empty() {
            wire.push_str(&format!(
                "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{delta}\"}}\n\n"
            ));
        }
        for (index, item) in items.iter().enumerate() {
            wire.push_str(&format!("data: {{\"type\":\"response.output_item.done\",\"output_index\":{index},\"item\":{item}}}\n\n"));
        }
        wire.push_str(&format!("data: {{\"type\":\"response.completed\",\"response\":{{\"status\":\"completed\",\"output\":[{}]}}}}\n\n",closing.join(",")));
        for protocol in [Protocol::Responses, Protocol::Azure, Protocol::Codex] {
            for width in [1, 7, wire.len()] {
                let mut seen = String::new();
                let result = decode(
                    protocol,
                    "fixture",
                    "model",
                    wire.as_bytes().chunks(width),
                    &AtomicBool::new(false),
                    &mut |s| seen.push_str(s),
                );
                let silent = decode(
                    protocol,
                    "fixture",
                    "model",
                    wire.as_bytes().chunks(width),
                    &AtomicBool::new(false),
                    &mut |_| {},
                );
                assert_eq!(result.message, silent.message);
                assert_eq!(result.events, silent.events);
                let fields = &result.message.fields;
                if stop == "error" {
                    assert_eq!(fields["stop_reason"], "error");
                    assert_eq!(fields["content"].as_array().unwrap().len(), 0);
                    assert!(!result.events.contains(&"done"));
                    continue;
                }
                assert_eq!(seen, expected, "preview {protocol:?} width {width}");
                assert_eq!(
                    fields["stop_reason"], stop,
                    "terminal {protocol:?} width {width}"
                );
                assert_eq!(result.message.text(), expected);
                assert_eq!(result.events.last(), Some(&"done"));
                if stop == "toolUse" {
                    assert_eq!(fields["content"][0]["type"], "thinking");
                    let last = items.len() - 1;
                    assert_eq!(fields["content"][last - 1]["text"], "A");
                    assert_eq!(fields["content"][last]["id"], "c|fc");
                    assert_eq!(fields["content"][last]["name"], "echo");
                }
            }
        }
    }
    #[test]
    fn shifted_call() {
        check("", &[THINK, A, CALL], &[A, CALL], "toolUse", "A");
    }
    #[test]
    fn shifted_text() {
        check("", &[THINK, A, B], &[A, B], "stop", "AB");
    }
    #[test]
    fn split_done() {
        check("AB", &[A, B], &[A, B], "stop", "AB");
    }
    #[test]
    fn split_terminal() {
        check("AB", &[], &[A, B], "stop", "AB");
    }
    #[test]
    fn full_terminal() {
        check("", &[A], &[A, B], "stop", "AB");
    }
    #[test]
    fn reject_changed_text() {
        check("", &[A], &[B], "error", "");
    }
    #[test]
    fn reject_changed_call() {
        let changed = CALL.replace("echo", "other");
        check("", &[THINK, A, CALL], &[A, &changed], "error", "");
    }
    #[test]
    fn normal_call() {
        check("", &[THINK, A, CALL], &[THINK, A, CALL], "toolUse", "A");
    }

    #[test]
    fn reject_shifted_changed_message() {
        check("", &[THINK, A, CALL], &[B, CALL], "error", "");
    }
    #[test]
    fn split_unicode() {
        let snow = A.replace("A", "雪");
        check("雪B", &[&snow, B], &[&snow, B], "stop", "雪B");
    }
    #[test]
    fn repeated_equal_items() {
        check("A", &[A, A], &[A, A], "stop", "AA");
    }

    #[test]
    fn shifted_reasoning_matches_retained_id() {
        let second = THINK.replace("rs", "rs2");
        let unknown = THINK.replace("rs", "other");
        let items = [THINK, &second, A, CALL];
        check("", &items, &[&unknown, A, CALL], "error", "");
        check("", &items, &[&second, A, CALL], "toolUse", "A");
    }

    #[test]
    fn unindexed_call_completion_keeps_the_indexed_arguments() {
        let call = serde_json::from_str::<serde_json::Value>(CALL).unwrap();
        for args in ["{}", "{"] {
            let frames = [
                serde_json::json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":args}),
                serde_json::json!({"type":"response.output_item.done","item":call}),
                serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[call]}}),
            ];
            let r = super::replay(Protocol::Responses, &frames, 1);
            assert_eq!(
                r.message.fields["stop_reason"],
                if args == "{}" { "toolUse" } else { "error" }
            );
        }
    }
    #[test]
    fn terminal_successor_follows_end_of_streamed_message() {
        let items = [A, B].map(|v| serde_json::from_str::<serde_json::Value>(v).unwrap());
        let frames = [
            serde_json::json!({"type":"response.output_text.delta","delta":"A"}),
            serde_json::json!({"type":"response.completed","response":{"status":"completed","output":items}}),
        ];
        let r = super::replay(Protocol::Responses, &frames, 1);
        assert_eq!(
            r.events,
            [
                "start",
                "text_start",
                "text_delta",
                "text_end",
                "text_start",
                "text_end",
                "done"
            ]
        );
        assert_eq!(r.message.text(), "AB");
    }

    #[test]
    fn completion_preserves_announced_call() {
        let original = serde_json::from_str::<serde_json::Value>(CALL).unwrap();
        let mut changed = original.clone();
        changed["name"] = "other".into();
        let frames = [
            serde_json::json!({"type":"response.output_item.added","output_index":0,"item":original}),
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":changed}),
            serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[changed]}}),
        ];
        let r = super::replay(Protocol::Responses, &frames, 7);
        assert_eq!(r.message.fields["stop_reason"], "error");
    }

    #[test]
    fn sparse_completion_rejects_changed_identity() {
        for (item, field) in [
            (CALL, "id"),
            (CALL, "name"),
            (CALL, "call_id"),
            (A, "content"),
        ] {
            let original = serde_json::from_str::<serde_json::Value>(item).unwrap();
            let mut changed = original.clone();
            if field == "content" {
                changed["content"][0]["text"] = "other".into();
            } else {
                changed[field] = "other".into();
            }
            let frames = [
                serde_json::json!({"type":"response.output_item.done","output_index":1,"item":original}),
                serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[changed]}}),
            ];
            let r = super::replay(Protocol::Responses, &frames, 7);
            assert_eq!(r.message.fields["stop_reason"], "error", "{field}");
        }
    }
    #[test]
    fn terminal_successor_after_resegmented_preview() {
        let items = [A, B, A].map(|v| serde_json::from_str::<serde_json::Value>(v).unwrap());
        let frames = [
            serde_json::json!({"type":"response.output_text.delta","delta":"AB"}),
            serde_json::json!({"type":"response.completed","response":{"status":"completed","output":items}}),
        ];
        let r = super::replay(Protocol::Responses, &frames, 1);
        assert_eq!(
            r.events,
            [
                "start",
                "text_start",
                "text_delta",
                "text_end",
                "text_start",
                "text_end",
                "text_start",
                "text_end",
                "done"
            ]
        );
        assert_eq!(r.message.text(), "ABA");
    }

    #[test]
    fn omitted_reasoning_and_extra_messages_are_independent() {
        check("", &[THINK, A], &[A, B, A], "stop", "ABA");
    }

    #[test]
    fn terminal_can_append_distinct_reasoning() {
        let other = THINK.replace("rs", "other");
        check("", &[THINK, A], &[THINK, A, &other, B], "stop", "AB");
    }
    #[test]
    fn omitted_reasoning_cannot_be_replaced_by_an_unknown_id() {
        let other = THINK.replace("rs", "other");
        check("", &[A, THINK], &[A, &other], "error", "");
    }

    #[test]
    fn sparse_completion_matches_before_filling_a_gap() {
        for item in [A, THINK] {
            let first = serde_json::from_str::<serde_json::Value>(item).unwrap();
            let last = serde_json::from_str::<serde_json::Value>(B).unwrap();
            let frames = [
                serde_json::json!({"type":"response.output_item.done","output_index":1,"item":first}),
                serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[first,last]}}),
            ];
            let r = super::replay(Protocol::Responses, &frames, 1);
            assert_eq!(r.message.fields["stop_reason"], "stop");
            assert_eq!(r.message.fields["content"].as_array().unwrap().len(), 2);
            assert_eq!(r.message.text(), if item == A { "AB" } else { "B" });
        }
    }

    #[test]
    fn unindexed_done_finds_announcement_without_deltas() {
        let call = serde_json::from_str::<serde_json::Value>(CALL).unwrap();
        let frames = [
            serde_json::json!({"type":"response.output_item.added","output_index":1,"item":call}),
            serde_json::json!({"type":"response.output_item.done","item":call}),
            serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[call]}}),
        ];
        let r = super::replay(Protocol::Responses, &frames, 7);
        assert_eq!(r.message.fields["stop_reason"], "toolUse");
    }
    #[test]
    fn terminal_reasoning_has_ordered_boundaries() {
        let a = serde_json::from_str::<serde_json::Value>(A).unwrap();
        let b = serde_json::from_str::<serde_json::Value>(B).unwrap();
        let frames = [
            serde_json::json!({"type":"response.output_item.done","output_index":0,"item":a}),
            serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[a,{"type":"reasoning","id":"rs","summary":[]},b]}}),
        ];
        let r = super::replay(Protocol::Responses, &frames, 7);
        assert_eq!(
            r.events,
            [
                "start",
                "text_start",
                "text_end",
                "thinking_start",
                "thinking_end",
                "text_start",
                "text_end",
                "done"
            ]
        );
    }

    #[test]
    fn sparse_preview_waits_for_earlier_text() {
        let a = serde_json::from_str::<serde_json::Value>(A).unwrap();
        let b = serde_json::from_str::<serde_json::Value>(B).unwrap();
        for output in [
            serde_json::json!([a, b]),
            serde_json::json!([b]),
            serde_json::json!([]),
        ] {
            let frames = [
                serde_json::json!({"type":"response.output_item.done","output_index":1,"item":b}),
                serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output}}),
            ];
            let wire: String = frames.iter().map(|v| format!("data: {v}\n\n")).collect();
            let mut preview = String::new();
            let r = decode(
                Protocol::Responses,
                "p",
                "m",
                wire.as_bytes().chunks(1),
                &AtomicBool::new(false),
                &mut |s| preview.push_str(s),
            );
            let expected = if output.as_array().unwrap().len() == 2 {
                "AB"
            } else {
                "B"
            };
            assert_eq!(preview, expected);
            assert_eq!(r.message.text(), expected);
        }
    }
    #[test]
    fn unnumbered_announcement_keeps_identity() {
        let item = serde_json::from_str::<serde_json::Value>(CALL).unwrap();
        for name in ["echo", "changed"] {
            let mut last = item.clone();
            last["name"] = name.into();
            let frames = [
                serde_json::json!({"type":"response.output_item.added","item":item}),
                serde_json::json!({"type":"response.output_item.done","item":last}),
                serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[last]}}),
            ];
            let r = super::replay(Protocol::Responses, &frames, 7);
            assert_eq!(
                r.message.fields["stop_reason"],
                if name == "echo" { "toolUse" } else { "error" }
            );
        }
    }

    #[test]
    fn sparse_preview_consumes_deltas_across_done_items() {
        for (delta, valid) in [("BC", true), ("BX", false)] {
            let mut frames = Vec::new();
            let mut output = Vec::new();
            for (i, text) in ["A", "B", "C"].into_iter().enumerate() {
                if i == 1 {
                    frames.push(
                        serde_json::json!({"type":"response.output_text.delta","delta":delta}),
                    );
                }
                let item = serde_json::json!({"type":"message","content":[{"type":"output_text","text":text}]});
                frames.push(serde_json::json!({"type":"response.output_item.done","item":item,"output_index":i+1}));
                output.push(item);
            }
            frames.push(serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output}}));
            let wire: String = frames.iter().map(|v| format!("data: {v}\n\n")).collect();
            let mut preview = String::new();
            let r = decode(
                Protocol::Responses,
                "p",
                "m",
                wire.as_bytes().chunks(7),
                &AtomicBool::new(false),
                &mut |s| preview.push_str(s),
            );
            assert_eq!(
                r.message.fields["stop_reason"],
                if valid { "stop" } else { "error" }
            );
            if valid {
                assert_eq!(preview, "ABC");
            }
        }
    }

    #[test]
    fn sparse_preview_validates_the_complete_stream() {
        let a = serde_json::from_str::<serde_json::Value>(A).unwrap();
        let b = serde_json::from_str::<serde_json::Value>(B).unwrap();
        let done =
            serde_json::json!({"type":"response.output_item.done","output_index":1,"item":b});
        let prefix = serde_json::json!({"type":"response.output_text.delta","delta":"AB"});
        let suffix =
            serde_json::json!({"type":"response.output_text.delta","output_index":2,"delta":"X"});
        for (first, second, output, stop) in [
            (prefix, done.clone(), serde_json::json!([a, b]), "stop"),
            (done, suffix, serde_json::json!([b]), "error"),
        ] {
            let terminal = serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output}});
            let r = super::replay(Protocol::Responses, &[first, second, terminal], 1);
            assert_eq!(r.message.fields["stop_reason"], stop);
        }
    }

    #[test]
    fn deferred_delta_cannot_claim_an_earlier_gap() {
        let item = |s: &str| serde_json::json!({"type":"message","content":[{"type":"output_text","text":s}]});
        for indexed in [false, true] {
            for valid in [true, false] {
                let mut delta =
                    serde_json::json!({"type":"response.output_text.delta","delta":"C"});
                if indexed {
                    delta["output_index"] = 2.into();
                }
                let output = if valid {
                    vec![item("A"), item("B"), item("C")]
                } else {
                    vec![item("C"), item("B")]
                };
                let frames = [
                    serde_json::json!({"type":"response.output_item.done","output_index":1,"item":item("B")}),
                    delta,
                    serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output}}),
                ];
                let r = super::replay(Protocol::Responses, &frames, 1);
                assert_eq!(
                    r.message.fields["stop_reason"],
                    if valid { "stop" } else { "error" }
                );
                if valid {
                    assert_eq!(r.message.text(), "ABC");
                }
            }
        }
    }

    #[test]
    fn omission_matches_sparse_sequences_with_prefix_and_suffix() {
        let item = |s: &str| serde_json::json!({"type":"message","content":[{"type":"output_text","text":s}]});
        for gap in 0..=2 {
            for omitted in 0..=2 {
                for before in 0..=gap {
                    for after in 0..=3 {
                        let mut frames = vec![];
                        for i in 0..omitted {
                            frames.push(serde_json::json!({"type":"response.output_item.done","output_index":gap+i,"item":{"type":"reasoning","id":format!("rs{i}"),"summary":[]}}));
                        }
                        frames.push(serde_json::json!({"type":"response.output_item.done","output_index":gap+omitted,"item":item("A")}));
                        let expected = format!("{}A{}", "P".repeat(before), "S".repeat(after));
                        let output: Vec<_> =
                            expected.chars().map(|c| item(&c.to_string())).collect();
                        frames.push(serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output}}));
                        let r = super::replay(Protocol::Responses, &frames, 7);
                        assert_eq!(r.message.text(), expected, "gap {gap} omitted {omitted}");
                    }
                }
            }
        }
    }

    #[test]
    fn retained_reasoning_is_never_a_gap_filler() {
        let a = serde_json::from_str::<serde_json::Value>(A).unwrap();
        let b = serde_json::from_str::<serde_json::Value>(B).unwrap();
        for gap in 0..=2 {
            for mask in 0..8 {
                let mut frames = Vec::new();
                let mut output = Vec::new();
                for i in 0..3 {
                    let item = serde_json::json!({"type":"reasoning","id":format!("rs{i}"),"summary":[{"type":"summary_text","text":format!("plan{i}")}]});
                    frames.push(serde_json::json!({"type":"response.output_item.done","output_index":gap+i,"item":item}));
                    if mask & (1 << i) != 0 {
                        output.push(item);
                    }
                }
                frames.push(serde_json::json!({"type":"response.output_item.done","output_index":gap+3,"item":a}));
                output.extend([a.clone(), b.clone()]);
                frames.push(serde_json::json!({"type":"response.completed","response":{"status":"completed","output":output}}));
                let r = super::replay(Protocol::Responses, &frames, 7);
                let blocks = r.message.fields["content"].as_array().unwrap();
                assert_eq!(blocks.len(), 5, "gap {gap} mask {mask}");
                for (i, part) in blocks[..3].iter().enumerate() {
                    assert_eq!(part["thinking"], format!("plan{i}"));
                }
                assert_eq!(blocks[3]["text"], "A");
                assert_eq!(blocks[4]["text"], "B");
            }
        }
    }

    #[test]
    fn late_completion_cannot_claim_deferred_text() {
        let item = |s: &str| serde_json::json!({"type":"message","content":[{"type":"output_text","text":s}]});
        for indexed in [false, true] {
            let mut delta = serde_json::json!({"type":"response.output_text.delta","delta":"C"});
            if indexed {
                delta["output_index"] = 2.into();
            }
            let frames = [
                serde_json::json!({"type":"response.output_item.done","output_index":1,"item":item("B")}),
                delta,
                serde_json::json!({"type":"response.output_item.done","output_index":0,"item":item("A")}),
                serde_json::json!({"type":"response.completed","response":{"status":"completed","output":[item("A"),item("B"),item("C")]}}),
            ];
            let r = super::replay(Protocol::Responses, &frames, 1);
            assert_eq!(r.message.text(), "ABC");
        }
    }
}
