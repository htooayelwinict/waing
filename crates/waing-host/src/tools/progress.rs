//! Per-invocation snapshots. Progress does not select tools or end a turn.
use super::{ToolSession, redact_tool_details};
use crate::media::{TOOL_OUTPUT_FRAME_FALLBACK, value_fits_frame};
use crate::r#loop::{LoopEvent, bound_tool_details};
use serde_json::{Value, json};

/// A replacement snapshot, corresponding to Python's AgentToolResult.
/// Only the executor's return value can affect the course of the turn.
#[derive(Default)]
pub struct ToolProgress {
    pub content: Vec<Value>,
    pub details: Value,
    pub terminate: Option<bool>,
    pub added_tool_names: Option<Vec<String>>,
}

/// A live observation on the coordinator thread. Its lifetime ends with
/// the callback. Cursor replay contains only the durable operation events.
pub struct ProgressEvent<'a> {
    pub call_id: &'a str,
    pub name: &'a str,
    pub args: &'a Value,
    pub partial_result: &'a Value,
}

pub type ProgressObserver<'a> = dyn Fn(ProgressEvent<'_>) + Sync + 'a;

impl ToolProgress {
    pub fn text(text: impl Into<String>) -> Self {
        let text = text.into();
        Self {
            content: vec![json!({"type":"text","text":text})],
            ..Self::default()
        }
    }

    fn into_value(self) -> Value {
        // Move untrusted values into the frame. Do not recursively clone them
        // before checking the depth and byte limits.
        let mut snapshot = json!({
            "terminate":self.terminate,
            "addedToolNames":self.added_tool_names,
        });
        snapshot["content"] = Value::Array(self.content);
        snapshot["details"] = self.details;
        bound_tool_details(&mut snapshot);
        if snapshot.is_null() {
            return fallback();
        }
        for block in snapshot["content"].as_array_mut().unwrap() {
            match block["type"].as_str() {
                Some("text") if block["text"].is_string() => {}
                Some("image") => {
                    if crate::media::Image::parse(block, crate::media::FRAME).is_none() {
                        *block = crate::media::omitted_tool_image();
                    }
                }
                _ => return fallback(),
            }
        }
        snapshot
    }

    pub(super) fn prepare(self, keys: &[String]) -> Value {
        let mut snapshot = self.into_value();
        if !keys.is_empty() {
            // Use the same protection for encoded media and metadata as for
            // final results. A protected field name withholds the entire value.
            redact_tool_details(&mut snapshot, keys);
            if !snapshot.is_object() {
                return json!({"content":[{"type":"text","text":"[redacted]"}],"details":null});
            }
            mask_partial_keys(&mut snapshot, keys);
        }
        if value_fits_frame(&snapshot) { snapshot } else { fallback() }
    }
}

fn fallback() -> Value {
    json!({"content":[{"type":"text","text":TOOL_OUTPUT_FRAME_FALLBACK}],"details":null})
}

// A snapshot cannot be retracted. Mask any suffix which could start a
// protected key before the first fragment is published. This also covers
// adjacent text blocks, repeated snapshots, and an interrupted final update.
fn mask_partial_keys(value: &mut Value, keys: &[String]) {
    match value {
        Value::String(text) => {
            let matched = keys.iter().filter_map(|key| {
                let limit = text.len().min(key.len().saturating_sub(1));
                (1..=limit).rev().find(|&n| text.as_bytes().ends_with(&key.as_bytes()[..n]))
            }).max();
            if let Some(n) = matched {
                text.truncate(text.len() - n);
                text.push_str("[redacted]");
            }
        }
        Value::Array(items) => {
            for item in items {
                mask_partial_keys(item, keys);
            }
        }
        Value::Object(fields) => {
            let image = fields.get("type").and_then(Value::as_str) == Some("image");
            for (name, item) in fields {
                if !(image && name == "data") && !(name == "type" && matches!(item.as_str(), Some("image" | "text"))) {
                    mask_partial_keys(item, keys);
                }
            }
        }
        _ => {}
    }
}

impl ToolSession {
    pub(super) fn notify_progress(&self, event: &LoopEvent, observer: &ProgressObserver<'_>) {
        if event.kind != "tool_execution_update" || self.lease.revoked() {
            return;
        }
        let (Some(call_id), Some(name), Some(args), Some(partial_result)) = (
            event.call_id.as_deref(), event.name.as_deref(), event.args.as_ref(), event.update.as_ref(),
        ) else {
            return;
        };
        let mut args = if value_fits_frame(args) { args.clone() } else { Value::Null };
        {
            let keys = self.keys.read().unwrap_or_else(std::sync::PoisonError::into_inner);
            redact_tool_details(&mut args, &keys);
        }
        observer(ProgressEvent { call_id, name, args: &args, partial_result });
    }
}
