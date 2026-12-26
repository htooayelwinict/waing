use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_ai::{
    Protocol,
    stream::{Decoder, Outcome},
};

fn replay(p: Protocol, records: Vec<Value>) -> Outcome {
    let mut d = Decoder::new(p);
    let abort = AtomicBool::new(false);
    for record in records {
        let wire = format!("data: {record}\n\n");
        for chunk in wire.as_bytes().chunks(3) {
            d.push(chunk, &abort, &mut |_| {}).unwrap();
        }
    }
    d.finish_outcome("test", "model", &abort, None)
}

fn records(p: Protocol, usages: Vec<Value>) -> Vec<Value> {
    use Protocol::*;
    let mut v = Vec::new();
    match p {
        Chat | Mistral => {
            v.push(json!({"choices":[{"delta":{"content":"a"},"finish_reason":"stop"}]}));
            for u in usages {
                v.push(json!({"choices":[],"usage":u}));
            }
        }
        Google | Vertex => {
            v.push(
                json!({"candidates":[{"content":{"parts":[{"text":"a"}]},"finishReason":"STOP"}]}),
            );
            for u in usages {
                v.push(json!({"usageMetadata":u}));
            }
        }
        Bedrock => {
            v.extend([
                json!({"contentBlockDelta":{"contentBlockIndex":0,"delta":{"text":"a"}}}),
                json!({"contentBlockStop":{"contentBlockIndex":0}}),
                json!({"messageStop":{"stopReason":"end_turn"}}),
            ]);
            for u in usages {
                v.push(json!({"metadata":{"usage":u}}));
            }
        }
        Responses | Azure | Codex => {
            let mut response = json!({"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"a"}]}]});
            if let Some((last, early)) = usages.split_last() {
                for u in early {
                    v.push(json!({"type":"response.in_progress","response":{"usage":u}}));
                }
                response["usage"] = last.clone();
            }
            v.push(json!({"type":"response.completed","response":response}));
        }
        Anthropic => unreachable!(),
    }
    v
}
#[test]
fn usage_presence_survives_normalization() {
    use Protocol::*;
    for (p, input, output) in [
        (Chat, "prompt_tokens", "completion_tokens"),
        (Mistral, "promptTokens", "completionTokens"),
        (Bedrock, "inputTokens", "outputTokens"),
        (Google, "promptTokenCount", "candidatesTokenCount"),
        (Vertex, "promptTokenCount", "candidatesTokenCount"),
        (Responses, "input_tokens", "output_tokens"),
        (Azure, "input_tokens", "output_tokens"),
        (Codex, "input_tokens", "output_tokens"),
    ] {
        for (usages, prompt, generated) in [
            (vec![], None, None),
            (vec![json!({(input):0})], Some(0), None),
            (vec![json!({(output):5})], None, Some(5)),
            (
                vec![json!({(input):17}), json!({(input):0})],
                Some(17),
                None,
            ),
            (vec![json!({(input):null,(output):0})], None, Some(0)),
        ] {
            let o = replay(p, records(p, usages));
            assert_eq!(o.response.message.text(), "a", "{p:?}");
            assert_eq!(o.measured.prompt, prompt, "{p:?}");
            assert_eq!(o.measured.output, generated, "{p:?}");
            assert!(!o.response.message.fields.contains_key("measured"));
        }
    }
}
#[test]
fn failure_invalidates_measurements() {
    let o = replay(
        Protocol::Chat,
        vec![json!({"choices":[{"delta":{"content":"a"}}],"usage":{"prompt_tokens":12}})],
    );
    assert_eq!(o.response.events.last(), Some(&"error"));
    assert_eq!(o.measured.prompt, None);
}
#[test]
fn cached_input_and_known_free_price() {
    use waing_ai::catalog::{Model, Price};
    let free = Model {
        cost: Some(Price::default()),
        ..Model::default()
    };
    let measured = |u| replay(Protocol::Responses, records(Protocol::Responses, vec![u])).measured;
    let m = measured(
        json!({"input_tokens":12,"input_tokens_details":{"cached_tokens":4,"cache_write_tokens":2},"output_tokens":0}),
    );
    assert_eq!(
        (m.prompt, m.cache_read, m.cache_write),
        (Some(12), Some(4), Some(2))
    );
    assert_eq!(m.cost(&free), Some(0.0));
    assert_eq!(m.cost(&Model::default()), None);
    assert_eq!(measured(json!({"output_tokens":0})).cost(&free), None);
    assert_eq!(measured(json!({"input_tokens":0})).cost(&free), None);
}

#[test]
fn only_consistent_responses_items_can_settle() {
    let call = |id: &str| json!({"type":"function_call","id":"item","call_id":id,"name":"read","arguments":"{}"});
    let text = |s: &str| json!({"type":"message","id":"msg","role":"assistant","content":[{"type":"output_text","text":s}]});
    for p in [Protocol::Responses, Protocol::Azure, Protocol::Codex] {
        for (event, item, terminal, allowed) in [
            ("response.output_item.added", call("a"), call("b"), false),
            ("response.output_item.added", call("a"), call("a"), true),
            (
                "response.output_item.done",
                text("before"),
                text("after"),
                false,
            ),
            (
                "response.output_item.done",
                text("same"),
                text("same"),
                true,
            ),
        ] {
            let abort = AtomicBool::new(false);
            let mut d = Decoder::new(p);
            let first = json!({"type":event,"output_index":0,"item":item});
            let done = json!({"type":"response.completed","response":{"status":"completed","output":[terminal]}});
            let _ = d.push(
                format!("data: {first}\n\ndata: {done}\n\n").as_bytes(),
                &abort,
                &mut |_| {},
            );
            let o = d.finish_outcome("test", "model", &abort, None);
            assert_eq!(
                o.response.events.last() == Some(&"done"),
                allowed,
                "{p:?} {event}"
            );
            if !allowed {
                assert_eq!(o.response.message.fields["content"], json!([]));
            }
        }
    }
}

#[test]
fn bedrock_distinguishes_cached_input_from_separately_reported_input() {
    use Protocol::Bedrock;
    use waing_ai::catalog::{Model, Price};
    let model = Model {
        cost: Some(Price::default()),
        ..Model::default()
    };
    for (native, total, prompt, uncached) in [
        (
            json!({"inputTokens":9,"cacheReadInputTokens":27}),
            963u64,
            Some(36),
            9u64,
        ),
        (
            json!({"inputTokens":36,"cacheReadInputTokens":27}),
            963,
            Some(36),
            9,
        ),
        (
            json!({"inputTokens":0,"cacheReadInputTokens":27,"cacheWriteInputTokens":9}),
            963,
            Some(36),
            0,
        ),
        (
            json!({"inputTokens":9,"cacheReadInputTokens":4,"cacheWriteInputTokens":2}),
            942,
            Some(15),
            9,
        ),
        (json!({"cacheReadInputTokens":27}), 963, None, 0),
        (
            json!({"inputTokens":36,"cacheReadInputTokens":27}),
            999,
            Some(36),
            9,
        ),
        (
            json!({"inputTokens":u64::MAX,"cacheReadInputTokens":2}),
            928,
            Some(u64::MAX),
            u64::MAX - 2,
        ),
    ] {
        let mut usage = native;
        usage["outputTokens"] = json!(927);
        usage["totalTokens"] = json!(total);
        let o = replay(Bedrock, records(Bedrock, vec![usage]));
        assert_eq!(o.measured.prompt, prompt);
        assert_eq!(o.measured.total, Some(total));
        assert_eq!(o.measured.cost(&model), prompt.map(|_| 0.0));
        let fields = &o.response.message.fields["usage"];
        assert_eq!(fields["input"], uncached);
        assert_eq!(fields["output"], 927);
        assert_eq!(fields["total_tokens"], total);
    }
}
