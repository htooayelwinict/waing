use serde_json::json;

#[test]
fn shared_values_keep_unknown_fields() {
    let raw = json!({
        "role": "assistant",
        "extra": 7,
        "content": [
            {"type": "text", "text": "a"},
            {"type": "future", "opaque": [4]},
            {"type": "text", "text": "b"}
        ]
    });
    let message: waing_ai::Message = serde_json::from_value(raw.clone()).unwrap();
    let sdk_message: &waing_host::Message = &message;
    let engine_message: &waing_host::contracts::Message = sdk_message;

    assert_eq!(engine_message.text(), "ab");
    assert_eq!(
        engine_message.trace(),
        json!(["assistant", null, ["a", null, "b"]])
    );
    assert_eq!(serde_json::to_value(engine_message).unwrap(), raw);
}

#[test]
fn shared_usage_preserves_totals() {
    let mut usage: waing_ai::Usage = serde_json::from_value(json!({
        "input": 7,
        "cache_read": 3,
        "cache_write": 5,
        "cache_write_1h": 2,
        "output": 4,
        "reasoning": 1,
        "future_cost": "unknown"
    }))
    .unwrap();
    let sdk_usage: &waing_host::Usage = &usage;
    assert_eq!((sdk_usage.prompt(), sdk_usage.total()), (15, 19));

    usage.total_tokens = 27;
    assert_eq!(usage.total(), 27);
    assert_eq!(
        serde_json::to_value(&usage).unwrap()["future_cost"],
        "unknown"
    );
}
