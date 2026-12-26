//! Decoded turns captured offline from the Python reference decoders. Stored
//! content must keep block order and signatures, or the next request loses them.
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_host::contracts::Message;
use waing_host::openai::providers::{
    Protocol, decode,
    prepare::{Target, prepare_for},
};

fn replay(case: &Value) -> Message {
    let wire: String = case["events"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| format!("data: {v}\n\n"))
        .collect();
    let mut streamed = String::new();
    let response = decode(
        Protocol::new(case["api"].as_str().unwrap()).unwrap(),
        case["provider"].as_str().unwrap(),
        case["model"].as_str().unwrap(),
        wire.as_bytes().chunks(7),
        &AtomicBool::new(false),
        &mut |s| streamed.push_str(s),
    );
    if response.message.fields["stop_reason"] != "error" {
        assert_eq!(streamed, response.message.text(), "{}", case["name"]);
    }
    for kind in ["text", "thinking", "toolcall"] {
        let count = |suffix: &str| {
            let event = format!("{kind}_{suffix}");
            response.events.iter().filter(|e| **e == event).count()
        };
        if response.message.fields["stop_reason"] != "error" {
            assert_eq!(count("start"), count("end"), "{} {kind}", case["name"]);
        }
    }
    response.message
}
/// Signatures that hold JSON are compared as JSON. Their spacing is not behavior.
fn parsed(v: &Value) -> Value {
    match v {
        Value::Array(a) => a.iter().map(parsed).collect(),
        Value::Object(o) => o
            .iter()
            .map(|(k, v)| match v.as_str() {
                Some(s) if k.ends_with("_signature") => {
                    (k.clone(), serde_json::from_str(s).unwrap_or(v.clone()))
                }
                _ => (k.clone(), parsed(v)),
            })
            .collect(),
        _ => v.clone(),
    }
}
fn cases() -> Vec<Value> {
    let mut cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/provider_streams.json")).unwrap();
    // Both Python modes use _parse_google_sse_chunks. Reuse its frozen
    // output for the Vertex decoder too, without changing the capture.
    let mut vertex = Vec::new();
    for original in cases.iter().filter(|c| c["api"] == "google-generative-ai") {
        let mut case = original.clone();
        let name = original["name"].as_str().unwrap().strip_prefix("google:").unwrap();
        case["name"] = json!(format!("vertex:{name}"));
        case["api"] = json!("google-vertex");
        vertex.push(case);
    }
    assert!(!vertex.is_empty(), "missing shared Google reference streams");
    cases.extend(vertex);
    cases
}

#[test]
fn turns_match_the_reference() {
    let mut failed = vec![];
    for case in cases() {
        let got = replay(&case).fields;
        let want = &case["expected"];
        let mut check = |what: &str, got: &Value, want: &Value| {
            if got != want {
                failed.push(format!(
                    "{} {what}\n   got {got}\n  want {want}",
                    case["name"]
                ));
            }
        };
        check("stop_reason", &got["stop_reason"], &want["stop_reason"]);
        if want["stop_reason"] == "error" {
            // A failed turn never commits the partial content it received.
            check(
                "error",
                got.get("error_message").unwrap_or(&Value::Null),
                &want["error"],
            );
            check("content", &got["content"], &json!([]));
            continue;
        }
        check(
            "content",
            &parsed(&got["content"]),
            &parsed(&want["content"]),
        );
        let mut usage = got.get("usage").cloned().unwrap_or(json!({}));
        usage.as_object_mut().unwrap().retain(|_, v| v != 0);
        check("usage", &usage, &want["usage"]);
    }
    assert!(
        failed.is_empty(),
        "{} differ\n{}",
        failed.len(),
        failed.join("\n")
    );
}

/// The consumer of those signatures: the next request to the same model.
#[test]
fn signed_turns_survive_the_next_request() {
    for (name, api, path, want) in [
        (
            "anthropic:interleaved",
            "anthropic-messages",
            "/messages/1/content/0/signature",
            "sig",
        ),
        (
            "anthropic:interleaved",
            "anthropic-messages",
            "/messages/1/content/1/data",
            "blob",
        ),
        (
            "google:signatures",
            "google-generative-ai",
            "/contents/1/parts/0/thoughtSignature",
            "c2ln",
        ),
        (
            "google:signatures",
            "google-generative-ai",
            "/contents/1/parts/2/thoughtSignature",
            "Y2Fs",
        ),
        (
            "vertex:signatures",
            "google-vertex",
            "/contents/1/parts/2/thoughtSignature",
            "Y2Fs",
        ),
        (
            "chat:details",
            "openai-completions",
            "/messages/1/reasoning_details/0/data",
            "d",
        ),
        (
            "chat:details",
            "openai-completions",
            "/messages/1/reasoning",
            "plan",
        ),
        (
            "responses:items:openai-responses",
            "openai-responses",
            "/input/1/encrypted_content",
            "enc1",
        ),
        (
            "responses:items:openai-responses",
            "openai-responses",
            "/input/2/phase",
            "commentary",
        ),
        (
            "responses:items:openai-responses",
            "openai-responses",
            "/input/3/encrypted_content",
            "enc2",
        ),
    ] {
        let case = cases().into_iter().find(|c| c["name"] == name).unwrap();
        let prompt: Message = serde_json::from_value(json!({"role":"user","content":"a"})).unwrap();
        let target = Target::new(Protocol::new(api).unwrap(), "fixture", "model");
        let body = prepare_for(&target, &[prompt, replay(&case)], &[]).unwrap();
        assert_eq!(
            body.pointer(path),
            Some(&json!(want)),
            "{name} {path}\n{body}"
        );
    }
}
#[test]
fn google_renames_a_repeated_call_id() {
    let call = json!({"functionCall":{"name":"echo","id":"call_1","args":{}}});
    let case = json!({"name":"repeat","api":"google-generative-ai","provider":"google","model":"model","events":[
        {"candidates":[{"content":{"parts":[call, {"functionCall":{"name":"echo"}}, call]},"finishReason":"STOP"}]}]});
    let message = replay(&case);
    let ids: Vec<&str> = message.fields["content"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids.len(), 3);
    assert_eq!(ids[0], "call_1");
    assert!(
        ids[1] != ids[0] && ids[2] != ids[0] && ids[1] != ids[2],
        "{ids:?}"
    );
}
#[test]
fn responses_sources_that_disagree_never_dispatch() {
    let item = |args: &str| json!({"type":"function_call","id":"fc_1","call_id":"c","name":"echo","arguments":args,"status":"completed"});
    let done = |output: Value| json!({"type":"response.completed","response":{"status":"completed","output":output}});
    for events in [
        json!([{"type":"response.output_item.done","output_index":0,"item":item("{\"a\":1}")}, done(json!([item("{\"a\":2}")]))]),
        json!([{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"a\":1}"}, done(json!([item("{\"a\":2}")]))]),
        json!([{"type":"response.function_call_arguments.delta","output_index":0,"delta":"{\"a\":1}"}, done(json!([]))]),
        json!([{"type":"response.output_text.delta","output_index":0,"delta":"x"}, done(json!([]))]),
    ] {
        let message = replay(
            &json!({"name":"disagree","api":"openai-responses","provider":"openai","model":"model","events":events}),
        );
        assert_eq!(message.fields["stop_reason"], "error", "{events}");
        assert_eq!(message.fields["content"], json!([]));
    }
}

/// The reference drops cached tokens from the total here. That total sizes the
/// context, so the native decoder keeps them.
#[test]
fn cached_tokens_stay_in_the_total_when_the_closing_event_omits_them() {
    let message = replay(
        &json!({"name":"total","api":"anthropic-messages","provider":"anthropic","model":"model","events":[
        {"type":"message_start","message":{"usage":{"input_tokens":5,"cache_read_input_tokens":2,"cache_creation_input_tokens":4}}},
        {"type":"content_block_start","index":0,"content_block":{"type":"text","text":"x"}},
        {"type":"content_block_stop","index":0},
        {"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":9}},
        {"type":"message_stop"}]}),
    );
    assert_eq!(message.fields["usage"]["total_tokens"], 20);
}
/// Gateways strip reasoning from the closing copy, which shifts its indexes.
#[test]
fn responses_accepts_a_closing_copy_without_reasoning() {
    let message = replay(
        &json!({"name":"stripped","api":"openai-responses","provider":"openai","model":"model","events":[
        {"type":"response.reasoning_summary_text.delta","output_index":0,"delta":"p"},
        {"type":"response.output_text.delta","output_index":1,"delta":"x"},
        {"type":"response.function_call_arguments.delta","output_index":2,"delta":"{}"},
        {"type":"response.completed","response":{"status":"completed","output":[
            {"type":"message","id":"m","content":[{"type":"output_text","text":"x"}]},
            {"type":"function_call","id":"fc","call_id":"c","name":"echo","arguments":"{}"}]}}]}),
    );
    assert_eq!(
        message.fields["content"],
        json!([{"type":"thinking","thinking":"p"},
            // The reference's bytes: v, then id (K2's key-order condition).
            {"type":"text","text":"x","text_signature":"{\"v\":1,\"id\":\"m\"}"},
            {"type":"toolCall","id":"c|fc","name":"echo","arguments":{}}])
    );
}
/// The tool runner refuses an ID it has already executed in this process.
#[test]
fn invented_call_ids_differ_between_responses() {
    for api in ["google-generative-ai", "google-vertex"] {
        let case = json!({"name":"rounds","api":api,"provider":"google","model":"model","events":[
            {"candidates":[{"content":{"parts":[{"functionCall":{"name":"echo"}},{"functionCall":{"name":"echo"}}]},"finishReason":"STOP"}]}]});
        let mut ids = std::collections::HashSet::new();
        for _ in 0..2 {
            for call in replay(&case).fields["content"].as_array().unwrap() {
                let id = call["id"].as_str().unwrap().to_owned();
                assert!(ids.insert(id.clone()), "{api} repeated {id}");
            }
        }
        assert_eq!(ids.len(), 4);
    }
}

/// Run synthetic events through one adapter.
fn turn(api: &str, events: Value) -> Message {
    replay(&json!({"name":api,"api":api,"provider":"fixture","model":"model","events":events}))
}
fn refused(api: &str, events: Value) -> String {
    let message = turn(api, events.clone());
    assert_eq!(message.fields["stop_reason"], "error", "{events}");
    assert_eq!(message.fields["content"], json!([]));
    message.fields["error_message"].as_str().unwrap().into()
}
fn chat(delta: Value, finish: Value) -> Value {
    json!({"choices":[{"delta":delta,"finish_reason":finish}]})
}
fn claude(blocks: &[Value], stop: Value) -> Value {
    let mut events = blocks.to_vec();
    events.push(
        json!({"type":"message_delta","delta":{"stop_reason":stop},"usage":{"output_tokens":1205}}),
    );
    events.push(json!({"type":"message_stop"}));
    json!(events)
}
const CLAUDE: &str = "anthropic-messages";
const CHAT: &str = "openai-completions";
const GEMINI: &str = "google-generative-ai";
const RESPONSES: &str = "openai-responses";

/// The stream ended a block that it never started, so content is missing.
#[test]
fn a_lost_block_is_retryable_and_never_a_success() {
    let orphan = |index: u64| json!({"type":"content_block_stop","index":index});
    let text = json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"Starting."}});
    let error = refused(CLAUDE, claude(&[orphan(0)], json!("end_turn")));
    assert!(
        error.starts_with("Provider returned error: empty turn"),
        "{error}"
    );
    let error = refused(
        CLAUDE,
        claude(&[text.clone(), orphan(0), orphan(1)], json!("end_turn")),
    );
    assert!(error.contains("lost a content block"), "{error}");
    // A second end for a block that did start is a broken stream, not a lost block.
    let error = refused(
        CLAUDE,
        claude(&[text, orphan(0), orphan(0)], json!("end_turn")),
    );
    assert_eq!(error, "Invalid provider stream");
}
#[test]
fn anthropic_ignores_content_it_does_not_store() {
    let events = claude(
        &[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"server_tool_use","id":"s","name":"web_search"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{}"}}),
            json!({"type":"content_block_stop","index":0}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"text","text":"x"}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"citations_delta","citation":{}}}),
            json!({"type":"content_block_stop","index":1}),
        ],
        Value::Null,
    );
    let message = turn(CLAUDE, events);
    assert_eq!(
        message.fields["stop_reason"], "stop",
        "{:?}",
        message.fields
    );
    assert_eq!(message.text(), "x");
}
#[test]
fn chat_accepts_a_usage_chunk_with_an_empty_choice_after_the_finish() {
    for choice in [
        json!({"delta":{"role":"assistant","content":""},"finish_reason":null}),
        json!({"delta":{},"finish_reason":"stop"}),
    ] {
        let message = turn(
            CHAT,
            json!([
                chat(json!({"content":"x"}), json!("")),
                chat(json!({}), json!("stop")),
                {"choices":[choice],"usage":{"prompt_tokens":3,"completion_tokens":1}}
            ]),
        );
        assert_eq!(message.text(), "x", "{:?}", message.fields);
        assert_eq!(message.fields["usage"]["total_tokens"], 4);
    }
}
#[test]
fn google_accepts_chunks_after_a_finish_reason() {
    let part = |text: &str| json!({"candidates":[{"content":{"parts":[{"text":text}]},"finishReason":"STOP"}]});
    let usage = json!({"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":1,"totalTokenCount":4}});
    let message = turn(GEMINI, json!([part("a"), part("b"), usage]));
    assert_eq!(message.text(), "ab", "{:?}", message.fields);
    assert_eq!(message.fields["usage"]["total_tokens"], 4);
    // A later failure still wins over an earlier STOP.
    refused(
        GEMINI,
        json!([part("a"), {"candidates":[{"finishReason":"SAFETY"}]}]),
    );
    let call =
        json!({"content":{"parts":[{"functionCall":{"name":"echo"}}]},"finishReason":"STOP"});
    refused(
        GEMINI,
        json!([{"candidates":[{"finishReason":"MAX_TOKENS"}]}, {"candidates":[call]}]),
    );
}
#[test]
fn events_after_the_end_never_add_content() {
    let call =
        json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"echo","arguments":"{}"}}]});
    let text = chat(json!({"content":"x"}), json!("stop"));
    for (delta, finish) in [
        (call, Value::Null),
        (json!({"content":"y"}), Value::Null),
        (json!({}), json!("length")),
        (json!({}), json!("content_filter")),
    ] {
        let mut late = chat(delta, finish);
        refused(CHAT, json!([text, late]));
        // Usage may follow the end, but it cannot carry anything else with it.
        late["usage"] = json!({"prompt_tokens":3});
        refused(CHAT, json!([text, late]));
    }
    let done = json!({"type":"response.completed","response":{"status":"completed","output":[
        {"type":"message","id":"m","content":[{"type":"output_text","text":"x"}]}]}});
    let mut closed = claude(
        &[
            json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":"x"}}),
            json!({"type":"content_block_stop","index":0}),
        ],
        json!("end_turn"),
    );
    closed.as_array_mut().unwrap().push(
        json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"t","name":"echo","input":{"a":1}}}),
    );
    for (api, events) in [
        (CLAUDE, closed),
        (
            RESPONSES,
            json!([done, {"type":"response.output_text.delta","output_index":1,"delta":"y"}]),
        ),
        (
            "bedrock-converse-stream",
            json!([{"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"x"}}},
            {"messageStop":{"stopReason":"end_turn"}}, {"contentBlockDelta":{"contentBlockIndex":1,"delta":{"text":"y"}}}]),
        ),
    ] {
        refused(api, events);
    }
}
#[test]
fn a_call_is_refused_when_its_turn_was_cut_short() {
    let call = json!({"tool_calls":[{"index":0,"id":"c","function":{"name":"echo","arguments":"{\"path\":\"/\"}"}}]});
    refused(
        CHAT,
        json!([
            chat(json!({"content":"x"}), Value::Null),
            chat(call, json!("length"))
        ]),
    );
}
#[test]
fn a_call_cannot_change_identity() {
    let fragment = |id: &str, name: &str| json!({"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":""}}]});
    for (id, name) in [("c", "delete"), ("d", "read")] {
        refused(
            CHAT,
            json!([
                chat(fragment("c", "read"), Value::Null),
                chat(fragment(id, name), json!("tool_calls"))
            ]),
        );
    }
}
/// What the decoder stores, the next request must be able to send.
#[test]
fn names_that_history_refuses_are_refused_when_decoded() {
    for (id, name) in [
        ("c", "echo\n"),
        ("c\u{7f}", "echo"),
        ("c", " "),
        ("\t", "echo"),
    ] {
        let call =
            json!({"tool_calls":[{"index":0,"id":id,"function":{"name":name,"arguments":"{}"}}]});
        refused(CHAT, json!([chat(call, json!("tool_calls"))]));
    }
}
#[test]
fn a_chat_call_may_gain_its_index_later() {
    let message = turn(
        CHAT,
        json!([
            chat(
                json!({"tool_calls":[{"id":"c","function":{"name":"echo","arguments":"{\"a\":"}}]}),
                Value::Null
            ),
            chat(
                json!({"tool_calls":[{"index":0,"id":"c","function":{"arguments":"1"}}]}),
                Value::Null
            ),
            chat(
                json!({"tool_calls":[{"index":0,"function":{"arguments":"}"}}]}),
                json!("tool_calls")
            )
        ]),
    );
    assert_eq!(
        message.fields["content"],
        json!([{"type":"toolCall","id":"c","name":"echo","arguments":{"a":1}}]),
        "{:?}",
        message.fields
    );
}
fn completed(output: Value) -> Value {
    json!({"type":"response.completed","response":{"status":"completed","output":output}})
}
#[test]
fn a_streamed_call_missing_from_the_final_items_is_refused() {
    let message = json!({"type":"message","id":"m","content":[{"type":"output_text","text":"x"}]});
    refused(
        RESPONSES,
        json!([
            {"type":"response.function_call_arguments.delta","output_index":1,"delta":"{}"},
            completed(json!([message]))
        ]),
    );
}
#[test]
fn encrypted_reasoning_is_matched_only_by_id() {
    let item = |index: u64, text: &str| {
        json!({"type":"response.output_item.done","output_index":index,
        "item":{"type":"reasoning","summary":[{"type":"summary_text","text":text}]}})
    };
    let closing = |text: &str, state: &str| json!({"type":"reasoning","summary":[{"type":"summary_text","text":text}],"encrypted_content":state});
    let message = turn(
        RESPONSES,
        json!([
            item(0, "a"),
            item(1, "b"),
            completed(json!([closing("a", "E1"), closing("b", "E2")]))
        ]),
    );
    let content = message.fields["content"].to_string();
    assert!(
        content.contains("\"a\"") && !content.contains("E1"),
        "{content}"
    );
}
#[test]
fn streamed_reasoning_stays_with_its_own_item() {
    let hidden = json!({"type":"reasoning","id":"r0","summary":[],"encrypted_content":"E0"});
    let shown = json!({"type":"reasoning","id":"r1","summary":[],"encrypted_content":"E1"});
    let delta = json!({"type":"response.reasoning_text.delta","output_index":1,"delta":"plan"});
    let done = |index: u64, item: &Value| json!({"type":"response.output_item.done","output_index":index,"item":item});
    for events in [
        json!([
            done(0, &hidden),
            delta,
            done(1, &shown),
            completed(json!([]))
        ]),
        json!([delta, completed(json!([hidden, shown]))]),
    ] {
        let message = turn(RESPONSES, events);
        let content = message.fields["content"].as_array().unwrap();
        for (block, (text, id)) in content.iter().zip([("", "r0"), ("plan", "r1")]) {
            assert_eq!(block["thinking"], text, "{content:?}");
            assert!(block["thinking_signature"].as_str().unwrap().contains(id));
        }
        assert_eq!(content.len(), 2);
    }
}
#[test]
fn responses_deltas_may_omit_the_output_index() {
    let message = turn(
        RESPONSES,
        json!([
            {"type":"response.reasoning_summary_text.delta","delta":"p"},
            {"type":"response.output_text.delta","delta":"x"},
            completed(json!([{"type":"message","id":"m","content":[{"type":"output_text","text":"x"}]}]))
        ]),
    );
    assert_eq!(message.text(), "x", "{:?}", message.fields);
    assert_eq!(message.fields["content"][0]["thinking"], "p");
}
/// Dropping this turn would also drop its prompt from the next request.
#[test]
fn responses_keeps_signed_reasoning_at_the_output_limit() {
    let message = turn(
        RESPONSES,
        json!([{"type":"response.incomplete","response":{"status":"incomplete",
        "incomplete_details":{"reason":"max_output_tokens"},
        "output":[{"type":"reasoning","id":"r","summary":[],"encrypted_content":"E"}]}}]),
    );
    assert_eq!(
        message.fields["stop_reason"], "length",
        "{:?}",
        message.fields
    );
    assert!(
        message.fields["content"][0]["thinking_signature"]
            .as_str()
            .unwrap()
            .contains("\"E\"")
    );
}
#[test]
fn the_done_marker_may_close_the_stream_without_a_blank_line() {
    let last = chat(json!({"content":"x"}), json!("stop"));
    let open = chat(json!({"content":"x"}), Value::Null);
    for (event, tail, stop) in [
        (&last, "data: [DONE]\n", "stop"),
        (&last, "data: [DONE]", "stop"),
        (&open, "data: [DONE]\n", "error"),
        (&last, "data: {\"choices\"", "error"),
    ] {
        let wire = format!("data: {event}\n\n{tail}");
        let response = decode(
            Protocol::new(CHAT).unwrap(),
            "fixture",
            "model",
            [wire.as_bytes()],
            &AtomicBool::new(false),
            &mut |_| (),
        );
        assert_eq!(response.message.fields["stop_reason"], stop, "{tail:?}");
    }
}

#[test]
fn bedrock_visible_deltas_match_the_literal_reply_across_boundaries() {
    // Specify the visible fragments separately from the wire and the assembled message.
    let text = |index: u64, value: &str| {
        json!({"contentBlockDelta":{"contentBlockIndex":index,"delta":{"text":value}}})
    };
    let end = |index: u64| json!({"contentBlockStop":{"contentBlockIndex":index}});
    let reasoning = json!({"contentBlockDelta":{
        "contentBlockIndex":0,"delta":{"reasoningContent":{"text":"ok"}}
    }});
    let stop = json!({"messageStop":{"stopReason":"end_turn"}});
    for (name, events, visible, expected) in [
        ("split", vec![text(0, "o"), text(0, "k"), end(0)], vec!["o", "k"], "ok"),
        ("reasoning", vec![reasoning, end(0), text(1, "no"), end(1)], vec!["no"], "no"),
        ("blocks", vec![text(0, "o"), end(0), text(1, "k"), end(1)], vec!["o", "k"], "ok"),
        ("whitespace", vec![text(0, "ok"), text(0, " \n"), end(0)], vec!["ok", " \n"], "ok \n"),
        ("case", vec![text(0, "OK"), end(0)], vec!["OK"], "OK"),
    ] {
        let records: Vec<_> = events.iter().chain([&stop]).map(|e| format!("data: {e}\n\n")).collect();
        for width in [1, 7, usize::MAX] {
            let mut streamed = Vec::new();
            let reply = decode(
                Protocol::Bedrock,
                "amazon-bedrock",
                "global.xai.grok-4.6",
                records.iter().flat_map(|record| record.as_bytes().chunks(width)),
                &AtomicBool::new(false),
                &mut |s| streamed.push(s.to_owned()),
            );
            assert_eq!(streamed, visible, "{name} at {width}");
            assert_eq!(reply.message.text(), expected, "{name} at {width}");
            assert_eq!(reply.message.fields["stop_reason"], "stop");
            let deltas = reply.events.iter().filter(|e| **e == "text_delta").count();
            assert_eq!(deltas, visible.len(), "{name} at {width}");
            assert_eq!(reply.events.last(), Some(&"done"));
        }
    }
}

#[test]
fn bedrock_preview_is_not_a_completed_reply_without_message_stop() {
    let prefix = concat!(
        "data: {\"contentBlockDelta\":{\"contentBlockIndex\":0,\"delta\":{\"text\":\"ok\"}}}\n\n",
        "data: {\"contentBlockStop\":{\"contentBlockIndex\":0}}\n\n",
    );
    for tail in ["", r#"data: {"messageStop":{"stopReason":"end_tu"#] {
        let wire = format!("{prefix}{tail}");
        for width in [1, 7, wire.len()] {
            let mut preview = String::new();
            let response = decode(
                Protocol::Bedrock,
                "amazon-bedrock",
                "global.xai.grok-4.6",
                wire.as_bytes().chunks(width),
                &AtomicBool::new(false),
                &mut |s| preview.push_str(s),
            );
            assert_eq!(preview, "ok");
            assert_eq!(response.message.fields["stop_reason"], "error");
            assert_eq!(response.message.fields["content"], json!([]));
            assert_eq!(response.events.last(), Some(&"error"));
        }
    }
}

#[test]
fn emitted_events_match_python_across_chunk_boundaries() {
    let mut differences = Vec::new();
    for case in cases() {
        let wire: String = case["events"].as_array().unwrap().iter()
            .map(|frame| format!("data: {frame}\r\n\r\n")).collect();
        let protocol = Protocol::new(case["api"].as_str().unwrap()).unwrap();
        for width in [1, 7, wire.len()] {
            let mut visible = String::new();
            let answer = decode(protocol, case["provider"].as_str().unwrap(),
                case["model"].as_str().unwrap(), wire.as_bytes().chunks(width),
                &AtomicBool::new(false), &mut |s| visible.push_str(s));
            if case["name"] == "bedrock:signatures" {
                assert_eq!(visible, "one");
                assert_eq!(answer.message.text(), "one");
            }
            let direct = waing_ai::decode(
                waing_ai::Protocol::parse(case["api"].as_str().unwrap()).unwrap(),
                case["provider"].as_str().unwrap(), case["model"].as_str().unwrap(),
                wire.as_bytes().chunks(width), &AtomicBool::new(false), &mut |_| {},
            );
            assert_eq!(direct.events, answer.events, "{} at {width}", case["name"]);
            // Anthropic has offline API preservation coverage only.
            if case["api"] != "anthropic-messages"
                && json!(answer.events) != case["expected"]["event_kinds"] {
                differences.push((case["name"].clone(), width));
            }
        }
    }
    assert!(differences.is_empty(), "{differences:?}");
}
