//! Closed local requests. No actor, host, policy or sender is accepted on
//! the wire. The transport supplies the trusted operation separately.
use crate::{Fault, MAX_BODY};
use serde_json::Value;

pub struct Request(Value);

impl Request {
    pub fn value(&self) -> &Value {
        &self.0
    }

    pub fn parse(input: &Value) -> Result<Self, Fault> {
        let invalid = || Fault::new("invalid_request");
        let map = input.as_object().ok_or_else(invalid)?;
        let action = input["action"].as_str().ok_or_else(invalid)?;
        let (required, optional): (&[&str], &[&str]) = match action {
            "item.list" | "inbox" => (&[], &["offset","limit"]),
            "check" => (&[], &["limit"]),
            "item.show" => (&["itemId"], &[]),
            "item.add" => (&["text"], &[]),
            "item.comment" => (&["itemId","expectedVersion","text"], &[]),
            "item.set" => (&["itemId","expectedVersion","status"], &["text"]),
            "item.done" | "item.cancel" => (&["itemId","expectedVersion","text"], &[]),
            "item.reassign" => (&["itemId","expectedVersion","to"], &[]),
            "reply" => (&["id","body"], &[]),
            "send" => match input["type"].as_str() {
                Some("status") if !map.contains_key("itemId") && !map.contains_key("expectedVersion") =>
                    (&["type","to","subject","body"], &[]),
                Some("status") => (&["type","to","subject","itemId","expectedVersion"], &["body"]),
                Some("question" | "handoff") => (&["type","to","subject"], &["body","itemId"]),
                _ => return Err(invalid()),
            },
            _ => return Err(invalid()),
        };
        if required.iter().any(|key| !map.contains_key(*key)) || input.to_string().len() > MAX_BODY {
            return Err(invalid());
        }
        for (key, value) in map {
            let key = key.as_str();
            if key != "action" && !required.contains(&key) && !optional.contains(&key) {
                return Err(invalid());
            }
            let valid = match key {
                "offset" | "expectedVersion" => value.as_i64().is_some_and(|v| v >= 0),
                "limit" => value.as_u64().is_some_and(|v| (1..=100).contains(&v)),
                "to" => (action == "item.reassign" && value == "human")
                    || value.as_str().and_then(|v| v.strip_prefix("bot:"))
                        .is_some_and(|v| !v.trim().is_empty() && v.len() <= 256 && !v.chars().any(char::is_control)),
                "status" => matches!(value.as_str(), Some("planned" | "working" | "waiting" | "needs_you")),
                "body" | "text" => value.as_str().is_some_and(|s| !s.trim().is_empty()
                    && s.len() <= 16_384 && !s.chars().any(|c| c.is_control() && !matches!(c,'\n'|'\t'|'\r'))),
                _ => value.as_str().is_some_and(|s| !s.trim().is_empty() && s.len() <= 512
                    && !s.chars().any(char::is_control)),
            };
            if !valid {
                return Err(invalid());
            }
        }
        Ok(Self(input.clone()))
    }
}

/// A signed owner admission must name the same item as the host's explicit
/// tool selection. Text in a regular prompt never selects a tool set.
pub fn board_assignment(actor: &Value, request: &Value, item: &str) -> bool {
    let id = |s: &str| s.len() == 32 && s.bytes().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase());
    let Some(payload) = request["payload"].as_str()
        .and_then(|s| serde_json::from_str::<Value>(s).ok()) else { return false };
    id(item) && request["operation_id"].as_str().is_some_and(id)
        && request["method"] == "submit" && request["turn_id"] == request["operation_id"]
        && request["target"] == actor["bot"] && actor["bot"].as_str().is_some_and(id)
        && actor["role"] == "owner" && actor["person"] == "owner" && actor["origin"] == "terminal"
        && actor["tenant"] == "local" && actor["host"] == "local"
        && payload.as_object().is_some_and(|m| m.len() == 2)
        && payload["board_item"] == item
        && payload["task"].as_str().is_some_and(|s| !s.trim().is_empty())
}
