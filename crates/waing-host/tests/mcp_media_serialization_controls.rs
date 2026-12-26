use serde_json::{Value, json};
use waing_host::{contracts::Message, models::Model};
use waing_host::{
    Error,
    openai::providers::{
        Protocol,
        prepare::{Target, prepare_for},
    },
};

const GIF: &str = "R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7";
const BMP: &str =
    "Qk06AAAAAAAAADYAAAAoAAAAAQAAAAEAAAABABgAAAAAAAQAAAAAAAAAAAAAAAAAAAAAAAAAAAD/AA==";
const FRAME_LIMIT: usize = 1 << 20;
const FRAME_FALLBACK: &str = "[Tool output exceeded the frame limit]";

fn image_target(protocol: Protocol, provider: &str) -> Target {
    let mut model = Model::new(provider, "media-fixture");
    model.input = vec!["text".into(), "image".into()];
    Target::from_model(protocol, &model)
}

fn recorded_tool_result(content: Vec<Value>) -> Vec<Message> {
    serde_json::from_value(json!([
        {"role": "user", "content": "Show the result."},
        {"role": "assistant", "content": [
            {"type": "toolCall", "id": "media_call", "name": "custom", "arguments": {}}
        ]},
        {"role": "toolResult", "tool_call_id": "media_call", "tool_name": "custom",
            "content": content, "details": {"local": "local-only"}, "is_error": false},
    ]))
    .unwrap()
}

fn responses_output(body: &Value) -> &Value {
    &body["input"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["type"] == "function_call_output" && item["call_id"] == "media_call")
        .expect("the projected tool result must retain the original call identity")["output"]
}

#[test]
fn historical_mcp_media_keeps_adjacent_text_and_source() {
    let history = recorded_tool_result(vec![
        json!({"type": "text", "text": "before"}),
        json!({"type": "image", "data": format!("data:image/gif;name=two=values;base64,{GIF}")}),
        json!({"type": "text", "text": "between"}),
        json!({"type": "image", "data": format!("data:image/gif;name=red%3Dpixel.gif;name=second;base64,{GIF}")}),
        json!({"type": "text", "text": "after"}),
    ]);
    let original = serde_json::to_vec(&history).unwrap();
    let body = prepare_for(&image_target(Protocol::Responses, "openai"), &history, &[]).unwrap();

    assert_eq!(serde_json::to_vec(&history).unwrap(), original);
    assert!(!body.to_string().contains("local-only"));
    assert_eq!(
        responses_output(&body),
        &json!([
            {"type": "input_text", "text": "before\n(image omitted: invalid image data)\nbetween\nafter"},
            {"type": "input_image", "detail": "auto", "image_url": format!("data:image/gif;base64,{GIF}")},
        ])
    );
}

#[test]
fn historical_mcp_media_escaped_overflow_returns_frame_fallback() {
    // Each quote takes two bytes in JSON. The text alone fits as UTF-8 but its
    // encoded block exceeds the limit even without charging the GIF payload.
    let text = "\"".repeat(FRAME_LIMIT / 2);
    assert!(text.len() < FRAME_LIMIT);
    let escaped = json!({"type": "text", "text": text});
    assert!(serde_json::to_vec(&escaped).unwrap().len() > FRAME_LIMIT);
    let history = recorded_tool_result(vec![
        json!({"type": "text", "text": "before overflow"}),
        json!({"type": "image", "mime_type": "image/gif", "data": GIF}),
        escaped,
        json!({"type": "text", "text": "after overflow"}),
    ]);
    let original = serde_json::to_vec(&history).unwrap();
    let body = prepare_for(&image_target(Protocol::Responses, "openai"), &history, &[]).unwrap();

    assert!(
        serde_json::to_vec(&history).unwrap() == original,
        "overflow handling changed the recorded result"
    );
    assert!(
        responses_output(&body).as_str() == Some(FRAME_FALLBACK),
        "expected the entire tool result to be replaced by the exact frame fallback"
    );
}

#[test]
fn historical_mcp_media_bedrock_rejects_unsupported_format() {
    // The generic screen can admit this valid BMP. Bedrock's format check
    // still has to reject it, even when the result also contains usable text.
    let history = recorded_tool_result(vec![
        json!({"type": "text", "text": "image follows"}),
        json!({"type": "image", "mime_type": "image/bmp", "data": BMP}),
    ]);
    let result = prepare_for(
        &image_target(Protocol::Bedrock, "amazon-bedrock"),
        &history,
        &[],
    );
    assert!(matches!(&result, Err(Error::Unsupported)), "{result:?}");
}
