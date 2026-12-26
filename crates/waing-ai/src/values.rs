use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}
impl Message {
    pub fn text(&self) -> String {
        match self.fields.get("content") {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Array(a)) => a
                .iter()
                .filter(|b| b["type"] == "text")
                .filter_map(|b| b["text"].as_str())
                .collect(),
            _ => String::new(),
        }
    }

    /// Same lossy comparison tuple as tests/parity/fixtures/capture.py. Never persist this as history.
    pub fn trace(&self) -> Value {
        let content = match self.fields.get("content") {
            Some(Value::Array(a)) => Value::Array(a.iter().map(|b| b["text"].clone()).collect()),
            other => other.cloned().unwrap_or_default(),
        };
        serde_json::json!([self.role, self.fields.get("stop_reason"), content])
    }
}

#[derive(Default, Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub cache_write_1h: u64,
    pub reasoning: u64,
    pub total_tokens: u64,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}
impl Usage {
    pub fn prompt(&self) -> u64 {
        self.input + self.cache_read + self.cache_write
    }
    pub fn total(&self) -> u64 {
        if self.total_tokens > 0 {
            self.total_tokens
        } else {
            self.prompt() + self.output
        }
    }
}

/// One event of a model's answer, as the reference's AssistantMessageEvent
/// (waing/ai/types.py:206-291). `From<&str>` makes one of a bare kind.
pub struct StreamEvent<'a> {
    /// start, text_start, text_delta, text_end, thinking_start,
    /// thinking_delta, thinking_end, toolcall_start, toolcall_delta,
    /// toolcall_end, done or error.
    pub kind: &'static str,
    /// The reference's fields of the event without `type` and `partial`, in
    /// the in-memory names: content_index, delta, content, tool_call.
    pub fields: Option<Value>,
    /// The answer so far. Lent: the model keeps one message and changes it
    /// in place, and the loop keeps one snapshot in case the stream stops.
    pub partial: Option<&'a Message>,
}
impl From<&'static str> for StreamEvent<'_> {
    fn from(kind: &'static str) -> Self {
        Self {
            kind,
            fields: None,
            partial: None,
        }
    }
}
