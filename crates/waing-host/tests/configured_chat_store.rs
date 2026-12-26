//! Offline request conversion for configured Chat Completions models.
use serde_json::{Value, json};
use waing_host::{contracts::Message, models::Model};
use waing_host::openai::providers::{
    Protocol,
    prepare::{Target, prepare_for},
};

#[test]
fn configured_chat_store_flag_distinguishes_numeric_zero_from_default() {
    let messages: [Message; 1] =
        serde_json::from_value(json!([{"role": "user", "content": "hello"}])).unwrap();
    for (case, override_value, expected_store) in [
        ("omitted", None, Some(json!(false))),
        ("null", Some(Value::Null), Some(json!(false))),
        ("false", Some(json!(false)), None),
        ("zero", Some(json!(0)), None),
    ] {
        let id = format!("cfg-store-{case}");
        let mut model = Model::new("openai", &id);
        model.name = id;
        model.context_window = 128_000;
        model.max_tokens = 16_384;
        model
            .extra
            .insert("baseUrl".into(), json!("https://example.invalid/v1"));
        if let Some(value) = override_value {
            model
                .extra
                .insert("compat".into(), json!({"supportsStore": value}));
        }

        let target = Target::from_model(Protocol::Chat, &model);
        let body = prepare_for(&target, &messages, &[]).unwrap();
        assert_eq!(body["model"].as_str(), Some(model.id.as_str()), "{case}");
        assert_eq!(body.get("store"), expected_store.as_ref(), "{case}: {body}");
    }
}
