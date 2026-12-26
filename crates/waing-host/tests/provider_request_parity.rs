//! Request bodies captured offline from the Python reference converters. The
//! fixture omits generation options, which have their own request stage.
use serde_json::{Value, json};
use waing_host::contracts::Message;
use waing_host::openai::providers::{
    Protocol,
    prepare::{Target, prepare_for},
};

/// First path at which the bodies disagree. Argument strings are compared as
/// JSON documents, so spacing and escapes inside them are not behavior.
fn difference(path: &str, got: &Value, want: &Value) -> Option<String> {
    match (got, want) {
        (Value::Object(a), Value::Object(b)) => {
            a.keys()
                .chain(b.keys())
                .find_map(|k| match (a.get(k), b.get(k)) {
                    (Some(Value::String(a)), Some(Value::String(b))) if k == "arguments" => {
                        let parse = |s| serde_json::from_str::<Value>(s).expect("argument JSON");
                        difference(&format!("{path}.{k}"), &parse(a), &parse(b))
                    }
                    (Some(a), Some(b)) => difference(&format!("{path}.{k}"), a, b),
                    (a, b) => Some(format!("{path}.{k}: got {a:?}, want {b:?}")),
                })
        }
        (Value::Array(a), Value::Array(b)) if a.len() == b.len() => a
            .iter()
            .zip(b)
            .enumerate()
            .find_map(|(i, (a, b))| difference(&format!("{path}[{i}]"), a, b)),
        _ => (got != want).then(|| format!("{path}: got {got}, want {want}")),
    }
}

#[test]
fn bodies_match_the_reference() {
    let cases: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/provider_requests.json")).unwrap();
    let mut failed = vec![];
    for case in &cases {
        let text = |k: &str| case[k].as_str().unwrap();
        let messages: Vec<Message> = serde_json::from_value(case["messages"].clone()).unwrap();
        let protocol = Protocol::new(text("api")).unwrap();
        let target = match case.get("custom") {
            Some(m) => Target::from_model(protocol, &serde_json::from_value(m.clone()).unwrap()),
            None => Target::new(protocol, text("provider"), text("model")),
        };
        let outcome = match prepare_for(&target, &messages, case["tools"].as_array().unwrap()) {
            Ok(mut body) => {
                // The fixture leaves generation options out. The limit has its
                // own tests (`anthropic_output_limit.rs`); here only that it is
                // the one the target computes.
                if protocol == Protocol::Anthropic {
                    let limit = body.as_object_mut().unwrap().remove("max_tokens");
                    let tools = case["tools"].as_array().unwrap();
                    assert_eq!(limit, Some(json!(target.output_limit(&messages, tools))));
                }
                difference(
                    "",
                    &body,
                    case.get("projected").unwrap_or(&case["expected"]),
                )
            }
            Err(e) => Some(format!("{e:?}")),
        };
        failed.extend(outcome.map(|d| format!("{} {d}", text("name"))));
    }
    assert!(
        failed.is_empty(),
        "{} of {} bodies differ\n{}",
        failed.len(),
        cases.len(),
        failed.join("\n")
    );
}
