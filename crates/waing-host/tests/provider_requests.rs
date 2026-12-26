use serde_json::{Value, json};
use waing_host::contracts::Message;
use waing_host::openai::providers::{
    Protocol,
    Protocol::*,
    prepare::{Target, prepare, prepare_for},
};

fn request(p: Protocol) -> Value {
    let messages:Vec<Message>=serde_json::from_value(json!([
 {"role":"system","content":"rules"},
 {"role":"user","content":"雪"},
 {"role":"assistant","content":[{"type":"toolCall","id":"c|fc_1","name":"echo","arguments":{"text":"hi"}}]},
 {"role":"toolResult","tool_call_id":"c|fc_1","tool_name":"echo","content":[{"type":"text","text":"hi"}],"is_error":false}
 ])).unwrap();
    prepare(
        p,
        "model",
        &messages,
        &[json!({"name":"echo","description":"echo text","parameters":{"type":"object"}})],
    )
    .unwrap()
}
#[test]
fn responses_replay() {
    for p in [Responses, Azure, Codex] {
        let b = request(p);
        assert_eq!(b["store"], false);
        let start = if p == Codex {
            assert_eq!(b["instructions"], "rules");
            0
        } else {
            1
        };
        assert_eq!(b["input"][start]["content"][0]["text"], "雪");
        assert_eq!(
            b["input"][start + 1],
            json!({"type":"function_call","name":"echo","call_id":"c","id":"fc_1","arguments":"{\"text\":\"hi\"}"})
        );
        assert_eq!(
            b["input"][start + 2],
            json!({"type":"function_call_output","call_id":"c","output":"hi"})
        );
        assert_eq!(b["tools"][0]["name"], "echo");
    }
}
#[test]
fn chat_replay() {
    for p in [Chat, Mistral] {
        let b = request(p);
        assert_eq!(
            b["messages"][2]["tool_calls"][0]["function"]["arguments"],
            "{\"text\":\"hi\"}"
        );
        assert_eq!(b["messages"][3]["role"], "tool");
        assert_eq!(
            b["messages"][3]["tool_call_id"],
            b["messages"][2]["tool_calls"][0]["id"]
        );
        assert_eq!(b["tools"][0]["function"]["name"], "echo");
    }
}
#[test]
fn anthropic_replay() {
    let b = request(Anthropic);
    assert_eq!(b["system"][0]["text"], "rules");
    assert_eq!(b["messages"][1]["content"][0]["input"]["text"], "hi");
    assert_eq!(b["messages"][2]["content"][0]["type"], "tool_result");
    assert_eq!(b["tools"][0]["input_schema"]["type"], "object");
}
#[test]
fn google_replay() {
    for p in [Google, Vertex] {
        let b = request(p);
        assert!(b.get("model").is_none());
        assert_eq!(b["systemInstruction"]["parts"][0]["text"], "rules");
        assert_eq!(
            b["contents"][1]["parts"][0]["functionCall"]["args"]["text"],
            "hi"
        );
        assert_eq!(
            b["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
            "hi"
        );
        assert_eq!(
            b["tools"][0]["functionDeclarations"][0]["parametersJsonSchema"]["type"],
            "object"
        );
    }
}
#[test]
fn bedrock_replay() {
    let b = request(Bedrock);
    assert!(b.get("model").is_none());
    assert_eq!(b["system"][0]["text"], "rules");
    assert_eq!(
        b["messages"][1]["content"][0]["toolUse"]["input"]["text"],
        "hi"
    );
    assert_eq!(
        b["messages"][2]["content"][0]["toolResult"]["status"],
        "success"
    );
    assert_eq!(
        b["toolConfig"]["tools"][0]["toolSpec"]["inputSchema"]["json"]["type"],
        "object"
    );
}
#[test]
fn rejects_malformed_or_unpaired_calls() {
    for v in [
        json!({"role":"toolResult","tool_call_id":"x","tool_name":"echo","content":"ok"}),
        json!({"role":"assistant","content":[{"type":"toolCall","name":"echo","id":"x","arguments":"bad"}]}),
    ] {
        let m = serde_json::from_value(v).unwrap();
        assert!(prepare(Chat, "model", &[m], &[]).is_err());
    }
}
#[test]
fn mistral_normalizes_like_reference() {
    assert_eq!(
        request(Mistral)["messages"][2]["tool_calls"][0]["id"],
        "1ufti6611"
    );
}
#[test]
fn google_parallel_results_share_a_turn() {
    let m:Vec<Message>=serde_json::from_value(json!([
 {"role":"assistant","content":[{"type":"toolCall","id":"a","name":"echo","arguments":{}},{"type":"toolCall","id":"b","name":"echo","arguments":{}}]},
 {"role":"toolResult","tool_call_id":"a","tool_name":"echo","content":"a"},
 {"role":"toolResult","tool_call_id":"b","tool_name":"echo","content":"b","is_error":true}])).unwrap();
    let b = prepare(Google, "claude-x", &m, &[]).unwrap();
    assert_eq!(
        b["contents"][1]["parts"][1]["functionResponse"],
        json!({"name":"echo","id":"b","response":{"error":"b"}})
    );
}
#[test]
fn anthropic_user_string() {
    assert_eq!(
        request(Anthropic)["messages"][0],
        json!({"role":"user","content":"雪"})
    );
}
#[test]
fn google_repeated_implicit_call_id() {
    let mut m: Vec<Message> = serde_json::from_value(json!([
 {"role":"assistant","content":[{"type":"toolCall","id":"call_0","name":"echo","arguments":{}}]},
 {"role":"toolResult","tool_call_id":"call_0","tool_name":"echo","content":"a"}]))
    .unwrap();
    m.extend(m.clone());
    let b = prepare(Google, "gemini-x", &m, &[]).unwrap();
    assert_eq!(b["contents"].as_array().unwrap().len(), 4);
}
#[test]
fn native_mistral_preserves_server_id() {
    let m:Vec<Message>=serde_json::from_value(json!([
 {"role":"assistant","api":"mistral-conversations","model":"model","provider":"mistral","content":[{"type":"toolCall","id":"native42","name":"echo","arguments":{}}]},
 {"role":"toolResult","tool_call_id":"native42","tool_name":"echo","content":"a"}])).unwrap();
    assert_eq!(
        prepare(Mistral, "model", &m, &[]).unwrap()["messages"][1]["tool_call_id"],
        "native42"
    );
}

fn body(target: &Target, messages: Value) -> Result<Value, waing_host::Error> {
    let messages: Vec<Message> = serde_json::from_value(messages).unwrap();
    prepare_for(target, &messages, &[])
}
#[test]
fn steering_data_url_becomes_the_same_image() {
    let t = Target::new(Anthropic, "anthropic", "claude-opus-4-5");
    let b = body(
        &t,
        json!([{"role":"user","content":[{"type":"image","data":"data:image/webp;base64,AAAA"}]}]),
    )
    .unwrap();
    assert_eq!(
        b["messages"][0]["content"][0]["source"],
        json!({"type":"base64","media_type":"image/webp","data":"AAAA"})
    );
}
/// A stored message that cannot be converted would block every later request.
#[test]
fn malformed_images_become_a_note() {
    let claude = Target::new(Anthropic, "anthropic", "claude-opus-4-5");
    let text_only = Target::new(Chat, "groq", "fixture");
    for image in [
        json!({"type":"image","data":"/tmp/picture.png"}),
        json!({"type":"image","data":"data:text/html;base64,AAAA"}),
        json!({"type":"image","mime_type":"image/png","data":"AA\",\"x\":\""}),
        json!({"type":"image","mime_type":"image/png","data":""}),
        json!({"type":"image","data":"AAAA"}),
        json!({"type":"image"}),
    ] {
        let history = json!([{"role":"user","content":[{"type":"text","text":"look"},image]}]);
        let sent = body(&claude, history.clone()).unwrap();
        assert_eq!(
            sent["messages"][0]["content"][1]["text"],
            "(image omitted: invalid image data)"
        );
        assert!(!sent.to_string().contains("\"image\""), "{sent}");
        assert!(body(&text_only, history).is_ok());
    }
}
#[test]
fn image_media_type_parameters_are_dropped() {
    let t = Target::new(Anthropic, "anthropic", "claude-opus-4-5");
    let sent = body(
        &t,
        json!([{"role":"user","content":[
        {"type":"image","data":"data:image/png;charset=utf-8;base64,AAAA"}]}]),
    );
    assert_eq!(
        sent.unwrap()["messages"][0]["content"][0]["source"],
        json!({"type":"base64","media_type":"image/png","data":"AAAA"})
    );
}
/// Private state belongs to the provider that issued it, not to the model name.
#[test]
fn signatures_do_not_cross_providers_that_share_a_model() {
    let history = |provider: &str| {
        json!([{"role":"user","content":"a"},
            {"role":"assistant","provider":provider,"api":"anthropic-messages","model":"claude-opus-4-5",
             "content":[{"type":"thinking","thinking":"plan","thinking_signature":"SIG"},{"type":"text","text":"b"}]},
            {"role":"user","content":"c"}])
    };
    for (from, to) in [("anthropic", "opencode"), ("opencode", "anthropic")] {
        let t = Target::new(Anthropic, to, "claude-opus-4-5");
        assert!(!body(&t, history(from)).unwrap().to_string().contains("SIG"));
        assert!(body(&t, history(to)).unwrap().to_string().contains("SIG"));
    }
}
/// Shortening may not merge two calls, and each result must follow its own call.
#[test]
fn shortened_call_ids_stay_distinct() {
    let long = "a_tool_name_that_is_long_enough_to_fill_every_provider_id_limit_there_is";
    let mut pairs = vec![
        (format!("{long}_1"), format!("{long}_2")),
        ("a.b".into(), "a:b".into()),
    ];
    pairs.push(("call|fc_1".into(), "call|fc_2".into()));
    pairs.push(("___".into(), "____".into()));
    for (api, provider) in [
        (Chat, "openai"),
        (Anthropic, "anthropic"),
        (Bedrock, "amazon-bedrock"),
        (Responses, "openai"),
    ] {
        for (a, b) in &pairs {
            let t = Target::new(api, provider, "fixture");
            let call = |id: &str| json!({"type":"toolCall","id":id,"name":"echo","arguments":{}});
            let result = |id: &str, text: &str| json!({"role":"toolResult","tool_call_id":id,"tool_name":"echo","content":[{"type":"text","text":text}]});
            let sent = body(&t, json!([{"role":"user","content":"a"},
                {"role":"assistant","provider":"elsewhere","api":"x","model":"y","content":[call(a),call(b)]},
                result(b, "second"), result(a, "first")]))
            .unwrap_or_else(|e| panic!("{api:?} {a} {b}: {e:?}"));
            let (mut calls, mut results) = (vec![], vec![]);
            collect(&sent, &mut calls, &mut results);
            assert_eq!(calls.len(), 2, "{sent}");
            assert_ne!(calls[0], calls[1], "{api:?} {a} {b}");
            for (id, text) in calls.iter().zip(["first", "second"]) {
                assert!(!id.is_empty() && id.len() <= if api == Chat { 40 } else { 64 });
                let own = results.iter().find(|(r, _)| r == id).unwrap();
                assert!(own.1.contains(text), "{api:?} {a} {b}: {sent}");
            }
        }
    }
}
#[test]
fn same_origin_bedrock_call_ids_are_capped_and_distinct() {
    let target = Target::new(Bedrock, "amazon-bedrock", "fixture");
    let call = |id: &str| json!({"type":"toolCall","id":id,"name":"echo","arguments":{}});
    let result = |id: &str, text: &str| {
        json!({"role":"toolResult","tool_call_id":id,"tool_name":"echo","content":[{"type":"text","text":text}]})
    };

    let long = format!("call-{}", "x".repeat(80));
    let canonical = json!([
        {"role":"user","content":"a"},
        {"role":"assistant","provider":"amazon-bedrock","api":"bedrock-converse-stream","model":"fixture",
         "content":[call(&long)]},
        result(&long, "contents")
    ]);
    let messages: Vec<Message> = serde_json::from_value(canonical).unwrap();
    let before = messages.clone();
    let sent = prepare_for(&target, &messages, &[]).unwrap();
    assert_eq!(messages, before, "projection must not mutate canonical history");
    let (mut calls, mut results) = (vec![], vec![]);
    collect(&sent, &mut calls, &mut results);
    assert_eq!(calls, vec![long[..64].to_string()]);
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].0, calls[0]);
    assert!(results[0].1.contains("contents"));

    let prefix = "a".repeat(64);
    let first = format!("{prefix}1");
    let second = format!("{prefix}2");
    let canonical = json!([
        {"role":"user","content":"a"},
        {"role":"assistant","provider":"amazon-bedrock","api":"bedrock-converse-stream","model":"fixture",
         "content":[call(&first), call(&second)]},
        result(&second, "second"),
        result(&first, "first")
    ]);
    let messages: Vec<Message> = serde_json::from_value(canonical).unwrap();
    let before = messages.clone();
    let sent = prepare_for(&target, &messages, &[]).unwrap();
    assert_eq!(messages, before, "projection must not mutate canonical history");
    let (mut calls, mut results) = (vec![], vec![]);
    collect(&sent, &mut calls, &mut results);
    assert_eq!(calls.len(), 2);
    assert_eq!(results.len(), 2);
    assert_eq!(calls[0], prefix);
    assert!(calls.iter().all(|id| id.len() <= 64));
    assert_ne!(calls[0], calls[1]);
    for (id, text) in calls.iter().zip(["first", "second"]) {
        let own = results.iter().find(|(result, _)| result == id).unwrap();
        assert!(own.1.contains(text), "{sent}");
    }
}
/// Call and result IDs from any of the four wire formats used above.
fn collect(v: &Value, calls: &mut Vec<String>, results: &mut Vec<(String, String)>) {
    let id = |v: &Value| v.as_str().unwrap_or_default().to_owned();
    match v {
        Value::Array(a) => a.iter().for_each(|v| collect(v, calls, results)),
        Value::Object(o) => {
            if v["type"] == "tool_use" || v["type"] == "function" && v["id"].is_string() {
                calls.push(id(&v["id"]));
            } else if v["type"] == "function_call" {
                calls.push(id(&v["call_id"]));
            } else if v["type"] == "tool_result" {
                results.push((id(&v["tool_use_id"]), v.to_string()));
            } else if v["type"] == "function_call_output" {
                results.push((id(&v["call_id"]), v.to_string()));
            } else if v["role"] == "tool" {
                results.push((id(&v["tool_call_id"]), v.to_string()));
            } else if v["toolUse"].is_object() {
                calls.push(id(&v["toolUse"]["toolUseId"]));
            } else if v["toolResult"].is_object() {
                results.push((id(&v["toolResult"]["toolUseId"]), v.to_string()));
            } else {
                o.values().for_each(|v| collect(v, calls, results));
            }
        }
        _ => {}
    }
}
#[test]
fn stored_reasoning_cannot_replace_a_message_field() {
    let t = Target::new(Chat, "groq", "fixture");
    let b = body(&t, json!([
        {"role":"user","content":"a"},
        {"role":"assistant","provider":"groq","api":"openai-completions","model":"fixture","content":[
            {"type":"thinking","thinking":"system","thinking_signature":"role"},{"type":"text","text":"x"}]},
        {"role":"user","content":"b"}]))
    .unwrap();
    assert_eq!(b["messages"][1], json!({"role":"assistant","content":"x"}));
}
#[test]
fn unsigned_provenance_omits_reasoning() {
    let t = Target::new(Anthropic, "anthropic", "claude-opus-4-5");
    let b = body(&t, json!([
        {"role":"user","content":"a"},
        {"role":"assistant","content":[{"type":"thinking","thinking":"p","thinking_signature":"forged"}]},
        {"role":"user","content":"b"}]))
    .unwrap();
    assert!(!b.to_string().contains("forged"));
    assert!(!b.to_string().contains(r#""text":"p""#));
}
#[test]
fn one_exchange_cannot_reuse_a_call_id() {
    let call = json!({"type":"toolCall","id":"a","name":"echo","arguments":{}});
    for p in [Chat, Responses, Anthropic, Google, Mistral, Bedrock] {
        let m: Vec<Message> =
            serde_json::from_value(json!([{"role":"assistant","content":[call, call]}])).unwrap();
        assert!(prepare(p, "model", &m, &[]).is_err());
    }
}
/// A33. A failed answer is left out with the question it left unanswered, as the
/// reference does (`_drop_unanswered_user_messages`). A compaction summary before
/// that question is reference text made by the app, not a question: it stays.
#[test]
fn a_failed_answer_takes_its_question_but_not_the_summary() {
    let summary = format!("{}\nold facts", waing_host::compaction::PREFIX);
    let failed = |stop: &str| json!({"role":"assistant","stop_reason":stop,"content":[]});
    for stop in ["error", "aborted"] {
        // The summary directly before the unanswered question, as text blocks (how
        // the engine sends it) and as a plain string.
        for summary in [json!([{"type":"text","text":summary}]), json!(summary)] {
            let messages = json!([
                {"role":"user","content":summary},
                {"role":"user","content":"unanswered question"},
                failed(stop),
                // A second failure in a row has no question of its own to take.
                failed(stop),
                {"role":"user","content":"next question"},
            ]);
            for t in [
                Target::new(Chat, "openai", "gpt-4.1"),
                Target::new(Responses, "openai", "gpt-5.4"),
                Target::new(Anthropic, "anthropic", "claude-opus-4-5"),
                Target::new(Google, "google", "gemini-2.5-pro"),
                Target::new(Mistral, "mistral", "mistral-small-latest"),
                Target::new(Bedrock, "amazon-bedrock", "amazon.nova-lite-v1:0"),
            ] {
                let body = body(&t, messages.clone()).unwrap().to_string();
                assert!(body.contains("old facts"), "{stop}: {body}");
                assert!(body.contains("next question"), "{stop}: {body}");
                assert!(!body.contains("unanswered question"), "{stop}: {body}");
            }
        }
    }
    // Only the summary is left: it is still sent, alone.
    let alone = json!([{"role":"user","content":summary}, failed("error")]);
    let body = body(&Target::new(Chat, "openai", "gpt-4.1"), alone)
        .unwrap()
        .to_string();
    assert!(body.contains("old facts"), "{body}");
}
#[test]
fn a_history_with_nothing_to_send_is_rejected() {
    let messages = json!([{"role":"user","content":"a"},{"role":"assistant","stop_reason":"aborted","content":[]}]);
    for t in [
        Target::new(Chat, "openai", "gpt-4.1"),
        Target::new(Google, "google", "gemini-2.5-pro"),
    ] {
        assert!(body(&t, messages.clone()).is_err());
        assert!(body(&t, json!([])).is_err());
    }
}
