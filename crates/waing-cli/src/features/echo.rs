//! The `echo` tool of a local or test session: it answers with the text it
//! is given.
//! It needs no approval because it has no effect.
use crate::compose::{Chat, Context, Feature, Registered, Tool};
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_host::r#loop::ToolResult;

struct Echo;

pub(crate) fn register(session: &Context<'_>) -> Registered {
    let local = session.provider == "local" || session.provider.ends_with("-loopback");
    Ok(local.then(|| Box::new(Echo) as Box<dyn Feature>))
}

impl Feature for Echo {
    fn tools(&self) -> Vec<Tool> {
        vec![Tool {
            definition: json!({
                "name": "echo",
                "description": "Answer with the given text.",
                "parameters": {
                    "type": "object",
                    "properties": {"text": {"type": "string"}},
                    "required": ["text"],
                },
            }),
            snippet: "",
            guidelines: &[],
            effects: &[],
        }]
    }
    fn check(&self, call: &Value) -> Result<(), String> {
        let text = call["arguments"]["text"].as_str();
        text.map(|_| ()).ok_or("Expected text".into())
    }
    fn execute(&self, _: &Chat<'_>, call: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Success {
            text: call["arguments"]["text"].as_str().unwrap_or_default().into(),
            terminate: false,
        }
    }
}
