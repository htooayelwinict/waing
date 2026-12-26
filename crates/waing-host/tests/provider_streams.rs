use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_host::openai::providers::{Protocol, decode, recover};
fn replay(mode: &str, events: &[Value]) -> waing_host::r#loop::Response {
    let bytes = events
        .iter()
        .map(|v| format!("data: {v}\r\n\r\n"))
        .collect::<String>()
        .into_bytes();
    decode(
        Protocol::new(mode).unwrap(),
        "profile",
        "model",
        bytes.chunks(1),
        &AtomicBool::new(false),
        &mut |_| {},
    )
}
#[test]
fn known_profiles_select_their_registered_transport() {
    for p in waing_host::models::providers::providers() {
        assert_eq!(
            Protocol::new(p.mode).unwrap(),
            Protocol::new(p.api).unwrap()
        );
    }
    assert!(Protocol::new("unknown").is_err());
}
#[test]
fn chat_and_mistral_fragmented_arguments() {
    for mode in ["chat_completions", "mistral_conversations"] {
        let start = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"id","function":{"name":"handoff","arguments":"{\"q\":"}}]}}]});
        let end = json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"雪\"}"}}]},"finish_reason":"tool_calls"}]});
        let partial = replay(mode, std::slice::from_ref(&start));
        assert_eq!(partial.message.fields["stop_reason"], "error");
        assert_eq!(partial.message.fields["content"], json!([]));
        let r = replay(mode, &[start, end]);
        assert_eq!(r.message.fields["stop_reason"], "toolUse");
        assert_eq!(r.message.fields["content"][0]["arguments"]["q"], "雪");
        assert_eq!(r.events.iter().filter(|&&e| e == "toolcall_end").count(), 1);
    }
}
#[test]
fn anthropic_tool_use_and_usage() {
    let r = replay(
        "anthropic_messages",
        &[
            json!({"type":"message_start","message":{"usage":{"input_tokens":5}}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"i","name":"handoff","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"a\":2}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":3}}),
            json!({"type":"message_stop"}),
        ],
    );
    assert_eq!(r.message.fields["content"][0]["arguments"]["a"], 2);
    assert_eq!(r.message.fields["usage"]["input"], 5);
    assert_eq!(r.message.fields["usage"]["output"], 3);
}
#[test]
fn google_text_and_blocked() {
    for mode in ["google_generative_ai", "google_vertex"] {
        let r = replay(
            mode,
            &[
                json!({"candidates":[{"content":{"parts":[{"text":"雪"}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":9,"cachedContentTokenCount":4,"candidatesTokenCount":5,"thoughtsTokenCount":3}}),
            ],
        );
        assert_eq!(r.message.text(), "雪");
        assert_eq!(r.message.fields["usage"]["input"], 5);
        assert_eq!(r.message.fields["usage"]["output"], 8);
        assert_eq!(
            replay(mode, &[json!({"promptFeedback":{"blockReason":"SAFETY"}})])
                .message
                .fields["stop_reason"],
            "error"
        );
    }
}
#[test]
fn bedrock_envelope() {
    let r = replay(
        "bedrock_converse_stream",
        &[
            json!({"messageStart":{"role":"assistant"}}),
            json!({"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"雪"}}}),
            json!({"contentBlockStop":{"contentBlockIndex":0}}),
            json!({"messageStop":{"stopReason":"end_turn"}}),
            json!({"metadata":{"usage":{"inputTokens":4,"outputTokens":2}}}),
        ],
    );
    assert_eq!(r.message.text(), "雪");
    assert_eq!(r.message.fields["usage"]["output"], 2);
}
#[test]
fn responses_profiles_bind_terminal() {
    for mode in [
        "azure_openai_responses",
        "openai_responses",
        "openai_codex_responses",
    ] {
        let r = replay(
            mode,
            &[
                json!({"type":"response.output_text.delta","delta":"雪"}),
                json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"雪"}]}]}}),
            ],
        );
        assert_eq!(r.message.text(), "雪");
        assert_eq!(r.events.last(), Some(&"done"));
    }
}
#[test]
fn retry_budget_only_shrinks_and_only_once() {
    let a = Protocol::new("anthropic_messages").unwrap();
    let original = json!({"stream":true,"stream_options":{},"max_tokens":250079});
    assert_eq!(
        recover(
            a,
            &original,
            400,
            "maximum context length is 262144 requested about 262301",
            false
        )
        .unwrap()["max_tokens"],
        247874
    );
    assert_eq!(
        recover(a, &original, 400, "context_length_exceeded", false).unwrap()["max_tokens"],
        125039
    );
    assert!(recover(a, &original, 429, "rate limit", false).is_none());
    assert!(recover(a, &original, 400, "context_length_exceeded", true).is_none());
    let nonstream = recover(
        a,
        &original,
        200,
        "Provider returned error: empty turn",
        false,
    )
    .unwrap();
    assert_eq!(nonstream["stream"], false);
    assert!(nonstream.get("stream_options").is_none());
    assert_eq!(original["stream"], true);
}
#[test]
fn anthropic_rejects_post_close_tool_bytes() {
    let r = replay(
        "anthropic_messages",
        &[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"handoff","id":"t","input":{}}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
    );
    assert_eq!(r.message.fields["stop_reason"], "error");
    assert_eq!(r.message.fields["content"], json!([]));
}
#[test]
fn duplicate_responses_call_ids_never_dispatch() {
    let r = replay(
        "openai-responses",
        &[
            json!({"type":"response.completed","response":{"status":"completed","output":[
            {"type":"function_call","id":"item1","call_id":"a","name":"handoff","arguments":"{}"},
            {"type":"function_call","id":"item2","call_id":"a","name":"handoff","arguments":"{}"}
            ]}}),
        ],
    );
    assert_eq!(r.message.fields["stop_reason"], "error");
}
#[test]
fn every_profile_decodes_its_own_fixture_and_honors_cancellation() {
    for p in waing_host::models::providers::providers() {
        let protocol = Protocol::new(p.api).unwrap();
        let events = match protocol {
            Protocol::Chat | Protocol::Mistral => {
                vec![json!({"choices":[{"delta":{"content":"雪"},"finish_reason":"stop"}]})]
            }
            Protocol::Responses | Protocol::Codex | Protocol::Azure => vec![
                json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"雪"}]}]}}),
            ],
            Protocol::Bedrock => vec![
                json!({"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"雪"}}}),
                json!({"messageStop":{"stopReason":"end_turn"}}),
            ],
            Protocol::Anthropic => vec![
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"雪"}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                json!({"type":"message_stop"}),
            ],
            Protocol::Google | Protocol::Vertex => vec![
                json!({"candidates":[{"content":{"parts":[{"text":"雪"}]},"finishReason":"STOP"}]}),
            ],
        };
        let wire = events
            .iter()
            .map(|v| format!("data: {v}\n\n"))
            .collect::<String>();
        let mut text = String::new();
        let response = decode(
            protocol,
            p.id,
            "model",
            wire.as_bytes().chunks(1),
            &AtomicBool::new(false),
            &mut |s| text.push_str(s),
        );
        assert_eq!(response.message.text(), "雪", "{}", p.id);
        assert_eq!(text, "雪");
        let aborted = decode(
            protocol,
            p.id,
            "model",
            wire.as_bytes().chunks(1),
            &AtomicBool::new(true),
            &mut |_| panic!(),
        );
        assert_eq!(aborted.message.fields["stop_reason"], "aborted");
    }
}
#[test]
fn incomplete_response_item_is_not_a_call() {
    let r = replay(
        "openai-responses",
        &[
            json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"function_call","status":"incomplete","call_id":"t","name":"handoff","arguments":"{}"}]}}),
        ],
    );
    assert_eq!(r.message.fields["stop_reason"], "error");
}
#[test]
fn empty_object_fragment_cannot_reset_arguments() {
    let r = replay(
        "anthropic_messages",
        &[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","name":"handoff","id":"t","input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"message_delta","delta":{"stop_reason":"tool_use"}}),
            json!({"type":"message_stop"}),
        ],
    );
    assert_eq!(r.message.fields["stop_reason"], "error");
}
#[test]
fn bedrock_unclosed_tool_is_not_a_call() {
    let r = replay(
        "bedrock_converse_stream",
        &[
            json!({"contentBlockStart":{"contentBlockIndex":0,"start":{"toolUse":{"toolUseId":"t","name":"handoff"}}}}),
            json!({"contentBlockDelta":{"contentBlockIndex":0,"delta":{"toolUse":{"input":"{}"}}}}),
            json!({"messageStop":{"stopReason":"tool_use"}}),
        ],
    );
    assert_eq!(r.message.fields["stop_reason"], "error");
}
#[test]
fn google_no_arguments() {
    let r = replay(
        "google_vertex",
        &[
            json!({"candidates":[{"content":{"parts":[{"functionCall":{"name":"handoff"}}]},"finishReason":"STOP"}]}),
        ],
    );
    assert_eq!(r.message.fields["content"][0]["arguments"], json!({}));
}

#[test]
fn responses_done_items_preserve_order_without_synthetic_deltas() {
    let items = [
        json!({"type":"message","content":[{"type":"output_text","text":"one"}]}),
        json!({"type":"function_call","call_id":"c","name":"read","arguments":"{}"}),
        json!({"type":"reasoning","id":"rs","summary":[]}),
        json!({"type":"message","content":[{"type":"output_text","text":"two"}]}),
    ];
    let mut frames = Vec::new();
    for (index, item) in items.iter().enumerate() {
        if index == 3 {
            frames.push(
                json!({"type":"response.output_text.delta","output_index":index,"delta":"two"}),
            );
        }
        frames.push(json!({"type":"response.output_item.done","output_index":index,"item":item}));
    }
    frames.push(
        json!({"type":"response.completed","response":{"status":"completed","output":items}}),
    );
    let r = replay("openai-responses", &frames);
    assert_eq!(
        r.events,
        [
            "start",
            "text_start",
            "text_end",
            "toolcall_start",
            "toolcall_end",
            "thinking_start",
            "thinking_end",
            "text_start",
            "text_delta",
            "text_end",
            "done",
        ]
    );
    assert_eq!(r.message.text(), "onetwo");
}
