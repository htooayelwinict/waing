//! Per-child output boundary. Final answers and explicit tool submissions
//! have different envelope rules (subagent_results.py:69-108, 180-277).
use super::tools::{Artifacts, Job, ResultMode, RolePolicy};
use crate::{contracts::sorted, validation::ResultSchema};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::sync::Mutex;

const MAX_BYTES: usize = 256 * 1024;
const INVALID: &str = "invalid typed result";
const SIZE: &str = "typed result envelope exceeds 256 KiB";

pub(super) struct Envelope {
    pub summary: String,
    pub output: Value,
    pub artifacts: Vec<String>,
    pub response: String,
}

fn envelope(
    value: &Value,
    response: String,
    schema: &ResultSchema,
    artifacts: Artifacts,
    tool: bool,
) -> Result<Envelope, &'static str> {
    if response.len() > MAX_BYTES {
        return Err(SIZE);
    }
    let fields = value
        .as_object()
        .ok_or("typed result envelope must be an object")?;
    if fields
        .keys()
        .any(|k| !matches!(k.as_str(), "summary" | "output" | "artifacts"))
    {
        return Err("typed result has unknown envelope keys");
    }
    let summary = value["summary"]
        .as_str()
        .ok_or("typed result summary must be a string")?;
    if tool && (summary.trim().is_empty() || summary.chars().count() > 4096) {
        return Err("typed result summary must be non-empty and at most 4096 characters");
    }
    let output = fields
        .get("output")
        .ok_or("typed result output is required")?;
    let paths = match fields.get("artifacts") {
        None if !tool => &[][..],
        Some(Value::Array(paths)) => paths.as_slice(),
        _ => return Err("typed result artifacts must be a list of strings"),
    };
    if tool && (paths.len() > 256 || (artifacts == Artifacts::None && !paths.is_empty())) {
        return Err("typed result artifacts exceed policy");
    }
    let mut kept = Vec::new();
    for path in paths {
        let path = path
            .as_str()
            .ok_or("typed result artifacts must be a list of strings")?;
        if !tool && (artifacts == Artifacts::None || kept.len() == 256) {
            continue;
        }
        let duplicate = kept.iter().any(|p| p == path);
        if tool && (path.is_empty() || duplicate) {
            return Err("typed result artifacts must be unique non-empty strings");
        }
        if !duplicate {
            kept.push(path.to_owned());
        }
    }
    schema
        .validate(output)
        .map_err(|_| "invalid typed result: schema mismatch")?;
    Ok(Envelope {
        summary: summary.chars().take(4096).collect(),
        output: output.clone(),
        artifacts: kept,
        response,
    })
}

/// A single assignment owned by one job. A normal message cannot fill it.
/// Confirmation requires the accepted call to be the sole terminal call.
pub struct Submission {
    task_id: String,
    name: String,
    schema: ResultSchema,
    artifacts: Artifacts,
    accepted: Mutex<Option<(String, Envelope, bool)>>,
}

impl Submission {
    pub(super) fn new(id: &str, role: &RolePolicy) -> Option<Self> {
        let ResultMode::Tool(schema) = &role.result else {
            return None;
        };
        let digest = format!("{:x}", Sha256::digest(id.as_bytes()));
        Some(Self {
            task_id: id.to_owned(),
            name: format!("submit_typed_result_{}", &digest[..16]),
            schema: schema.clone(),
            artifacts: role.artifacts,
            accepted: Mutex::new(None),
        })
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn definition(&self) -> Value {
        // The provider embeds output inside the tool schema. Keep the
        // dialect declaration only on the standalone runtime contract.
        let mut output = self.schema.schema().clone();
        if let Some(fields) = output.as_object_mut() {
            fields.remove("$schema");
        }
        json!({
            "name":self.name,
            "description":"Submit the completed typed result envelope exactly once and terminate this internal child.",
            "parameters":{"type":"object","additionalProperties":false,
                "required":["summary","output","artifacts"],
                "properties":{
                    "summary":{"type":"string","minLength":1,"maxLength":4096},
                    "output":output,
                    "artifacts":{"type":"array","items":{"type":"string","minLength":1},
                        "maxItems":if self.artifacts == Artifacts::None {0} else {256},"uniqueItems":true}
                }
            }
        })
    }
    pub fn submit(
        &self,
        id: &str,
        args: &Value,
        stopped: &dyn Fn() -> bool,
    ) -> Result<Value, &'static str> {
        if stopped() || id.is_empty() {
            return Err("Typed result submission aborted");
        }
        let text = serde_json::to_string(&sorted(args)).map_err(|_| INVALID)?;
        let value = envelope(args, text, &self.schema, self.artifacts, true)?;
        let mut accepted = self.accepted.lock().map_err(|_| INVALID)?;
        if stopped() {
            return Err("Typed result submission aborted");
        }
        if accepted.is_some() {
            return Err("duplicate typed result submission");
        }
        // Report the bytes actually retained, including multibyte UTF-8.
        let bytes = value.response.len();
        *accepted = Some((id.to_owned(), value, false));
        Ok(json!({"taskId": self.task_id, "accepted": true, "bytes": bytes}))
    }

    pub fn confirm(&self, messages: &[Value]) -> Result<(), &'static str> {
        let mut guard = self.accepted.lock().map_err(|_| INVALID)?;
        let (id, _, confirmed) = guard.as_mut().ok_or("typed result submission missing")?;
        *confirmed = false;
        let mut found = false;
        for message in messages.iter().filter(|m| m["role"] == "assistant") {
            let mut calls = message["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|block| block["type"] == "toolCall")
                .peekable();
            if found && calls.peek().is_some() {
                return Err("tool call occurred after accepted typed result submission");
            }
            for (i, call) in calls.enumerate() {
                if found {
                    return Err("typed result tool must be the only call");
                }
                if call["id"].as_str() == Some(id.as_str()) {
                    if i != 0 || call["name"] != self.name {
                        return Err(
                            "typed result tool must be the only call with the expected name",
                        );
                    }
                    found = true;
                }
            }
        }
        if !found {
            return Err("accepted typed result call is missing from child messages");
        }
        *confirmed = true;
        Ok(())
    }
}

/// Invalid typed output is a completed backend response with a failed
/// contract, not a transport error (subagent_results.py:244-269).
pub(super) struct Rejection {
    pub reason: &'static str,
    pub summary: String,
}

pub(super) fn settle(job: &Job, text: &str) -> Result<Option<Envelope>, Rejection> {
    checked(job, text).map_err(|reason| {
        let mut summary = String::new();
        if job.submission.is_none() {
            let parsed = (text.len() <= MAX_BYTES)
                .then(|| serde_json::from_str::<Value>(text).ok())
                .flatten();
            let raw = parsed
                .as_ref()
                .and_then(|v| v["summary"].as_str())
                .unwrap_or(text);
            summary = raw.chars().take(4096).collect();
        }
        if summary.is_empty() {
            summary = "Typed subagent result validation failed.".into();
        }
        Rejection { reason, summary }
    })
}

fn checked(job: &Job, text: &str) -> Result<Option<Envelope>, &'static str> {
    let Some(policy) = &job.policy else {
        return Ok(None);
    };
    match &policy.result {
        ResultMode::Final(None) => Ok(None),
        ResultMode::Final(Some(schema)) => {
            if text.len() > MAX_BYTES {
                return Err(SIZE);
            }
            let value = serde_json::from_str(text)
                .map_err(|_| "typed result envelope must be valid JSON")?;
            envelope(&value, text.to_owned(), schema, policy.artifacts, false).map(Some)
        }
        ResultMode::Tool(_) => {
            let capture = job.submission.as_ref().ok_or(INVALID)?;
            let (_, value, confirmed) = capture
                .accepted
                .lock()
                .map_err(|_| INVALID)?
                .take()
                .ok_or("typed result submission missing")?;
            if !confirmed {
                return Err("typed result terminal call was not confirmed");
            }
            Ok(Some(value))
        }
    }
}

/// Python json.dumps(..., ensure_ascii=False, sort_keys=True) uses spaces.
pub(super) fn render(value: &Value) -> String {
    fn encode(value: &Value) -> String {
        match value {
            Value::Object(map) => format!(
                "{{{}}}",
                map.iter()
                    .map(|(k, v)| format!("{}: {}", serde_json::to_string(k).unwrap(), encode(v)))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            Value::Array(a) => format!("[{}]", a.iter().map(encode).collect::<Vec<_>>().join(", ")),
            _ => serde_json::to_string(value).unwrap(),
        }
    }
    encode(&sorted(value))
}
