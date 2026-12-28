//! A single admitted turn can have one outstanding local call. The model
//! supplies arguments only. The admitted operation fixes the mail target or board assignment.
use waing_bots_wire::orchestration::Request;
use serde_json::{Value, json};
use std::{
    sync::{Mutex, atomic::{AtomicBool, Ordering}, mpsc},
    time::{Duration, Instant},
};
use waing_core::{r#loop::ToolResult, runtime::Tools};

#[cfg(test)]
mod tests;

pub(super) fn definitions() -> Vec<Value> {
    vec![
        json!({"name":"bot_mail_inbox","description":"Read this Bot's inbox without acknowledging it.",
            "parameters":{"type":"object","additionalProperties":false,
                "properties":{"limit":{"type":"integer","minimum":1,"maximum":100},
                    "offset":{"type":"integer","minimum":0}}}}),
        json!({"name":"bot_mail_check","description":"Read and acknowledge other pending mail for this Bot.",
            "parameters":{"type":"object","additionalProperties":false,
                "properties":{"limit":{"type":"integer","minimum":1,"maximum":100}}}}),
        json!({"name":"bot_mail_reply","description":"Queue a local reply to the sender of this message.",
            "parameters":{"type":"object","additionalProperties":false,"required":["body"],
                "properties":{"body":{"type":"string","minLength":1,"maxLength":16384}}}}),
    ]
}

#[derive(Default)]
struct Slot {
    sequence: u64,
    pending: Option<(Value, mpsc::SyncSender<ToolResult>)>,
}

pub(super) struct TurnTools {
    pub(super) operation: String,
    item: Option<String>,
    slot: Mutex<Slot>,
}

impl TurnTools {
    pub(super) fn new(operation: String) -> Self {
        Self { operation, item: None, slot: Mutex::default() }
    }

    pub(super) fn board(operation: String, item: String) -> Self {
        Self { operation, item: Some(item), slot: Mutex::default() }
    }

    pub(super) fn is_board(&self) -> bool { self.item.is_some() }

    pub(super) fn methods(&self) -> (&'static str, &'static str) {
        if self.is_board() { ("board_poll", "board_answer") }
        else { ("mail_poll", "mail_answer") }
    }

    pub(super) fn definitions(&self) -> Vec<Value> {
        if self.item.is_none() { return definitions(); }
        [
            ("bot_item_show", "Read an assigned board item and its version."),
            ("bot_item_comment", "Post a finding on the assigned item at its current version."),
            ("bot_item_done", "Complete the assigned item with a closing note at its current version."),
        ].into_iter().map(|(name,description)| {
            let mut schema = json!({"type":"object","additionalProperties":false,
                "properties":{"itemId":{"type":"string"}},"required":["itemId"]});
            if name != "bot_item_show" {
                schema["properties"]["expectedVersion"] = json!({"type":"integer","minimum":0});
                schema["properties"]["text"] = json!({"type":"string","minLength":1,"maxLength":8000});
                schema["required"] = json!(["itemId","expectedVersion","text"]);
            }
            json!({"name":name,"description":description,"parameters":schema})
        }).collect()
    }

    fn request(&self, call: &Value) -> Result<Value, String> {
        let denied = || if self.item.is_some() { "Invalid board call" } else { "Invalid mail call" }.to_owned();
        call["id"].as_str().filter(|id| !id.trim().is_empty() && id.len() <= 128
            && !id.chars().any(char::is_control)).ok_or_else(denied)?;
        let mut q = call["arguments"].clone();
        let args = q.as_object_mut().ok_or_else(denied)?;
        if args.contains_key("action") || args.contains_key("id") { return Err(denied()); }
        let action = if let Some(item) = &self.item {
            match call["name"].as_str() {
                Some("bot_item_show") => "item.show",
                Some("bot_item_comment") if args.get("itemId").and_then(Value::as_str)==Some(item.as_str()) => "item.comment",
                Some("bot_item_done") if args.get("itemId").and_then(Value::as_str)==Some(item.as_str()) => "item.done",
                _ => return Err(denied()),
            }
        } else { match call["name"].as_str() {
            Some("bot_mail_inbox") => "inbox",
            Some("bot_mail_check") => "check",
            Some("bot_mail_reply") => {
                args.insert("id".into(),json!(self.operation.strip_prefix("mail-").ok_or_else(denied)?));
                "reply"
            }
            _ => return Err(denied()),
        }};
        args.insert("action".into(),json!(action));
        Request::parse(&q).map_err(|_| denied())?;
        Ok(q)
    }

    pub(super) fn poll(&self) -> Value {
        match self.slot.lock() {
            Ok(slot) => json!({"callback":slot.pending.as_ref().map(|(q,_)| q)}),
            Err(_) => json!({"error":"recovery_required"}),
        }
    }

    pub(super) fn answer(&self, body: &Value) -> bool {
        let Ok(mut slot) = self.slot.lock() else { return false };
        let Some((pending,_)) = &slot.pending else { return false };
        if body.as_object().is_none_or(|o| o.len()!=5) || body["method"]!=self.methods().1
            || body["operation_id"] != self.operation || body["sequence"] != pending["sequence"]
            || body["call_id"] != pending["call_id"]
            || body["result"].as_object().is_none_or(|o| o.len()!=1)
        {
            return false;
        }
        let result = &body["result"];
        let output = if result["data"].is_object() {
            ToolResult::Success { text:waing_bots_wire::canonical(&result["data"]), terminate:false }
        } else if let Some(code) = result["error"].as_str() {
            ToolResult::Error(code.to_owned())
        } else {
            return false;
        };
        slot.pending.take().is_some_and(|(_,tx)| tx.try_send(output).is_ok())
    }
}

impl Tools for TurnTools {
    fn sequential(&self, _: &Value) -> bool { true }

    fn authorize(&self, call: &Value) -> Result<(), String> {
        self.request(call).map(|_| ())
    }

    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        let unavailable = || ToolResult::Error(if self.item.is_some() { "Board callback unavailable" } else { "Mail callback unavailable" }.into());
        let Ok(request) = self.request(call) else { return unavailable() };
        let (tx,rx) = mpsc::sync_channel(1);
        let sequence = {
            let Ok(mut slot) = self.slot.lock() else { return unavailable() };
            if slot.pending.is_some() || abort.load(Ordering::Acquire) { return unavailable(); }
            let Some(sequence) = slot.sequence.checked_add(1) else { return unavailable() };
            slot.sequence = sequence;
            let pending = json!({"operation_id":self.operation,"call_id":call["id"],
                "sequence":sequence,"request":request});
            slot.pending = Some((pending,tx));
            sequence
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        while !abort.load(Ordering::Acquire) && Instant::now() < deadline {
            match rx.recv_timeout(Duration::from_millis(50)) {
                Ok(result) => return result,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        if let Ok(mut slot) = self.slot.lock() && slot.sequence == sequence {
            slot.pending = None;
        }
        unavailable()
    }
}
