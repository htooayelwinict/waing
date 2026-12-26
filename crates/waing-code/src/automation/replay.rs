//! Rebuild public event payloads from a settled trace. The trace stores event
//! kinds and the ordered transcript, so every payload is derived from those.
use super::{Reply, SessionError};
use crate::contracts::Message;
use crate::r#loop::LoopEvent;
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub(super) struct Retries {
    pub limit: usize,
    pub delay_ms: u64,
}

/// The wire shape of user text is a block list, matching assistant messages.
pub(super) fn blocks(messages: &mut [Value]) {
    for m in messages.iter_mut().filter(|m| m["role"] == "user") {
        if let Value::String(text) = &m["content"] {
            m["content"] = json!([{"type":"text","text":text}]);
        }
    }
}

/// Python's tool result messages also carry `details` and `added_tool_names`.
/// Keep supplied details, including an empty object. Only absent values
/// need the wire defaults for a success or a refusal.
pub(super) fn result_fields(messages: &mut [Value]) {
    for m in messages.iter_mut().filter(|m| m["role"] == "toolResult") {
        if let Value::Object(fields) = m {
            let details = if fields.get("is_error") == Some(&json!(true)) {
                json!({})
            } else {
                Value::Null
            };
            fields.entry("details").or_insert(details);
            fields.entry("added_tool_names").or_insert(Value::Null);
        }
    }
}

fn failed(m: Option<&Value>) -> bool {
    m.is_some_and(|m| matches!(m["stop_reason"].as_str(), Some("error" | "aborted")))
}

/// Returns whether the recorded retry was cancelled.
/// `announced` suppresses the agent start that was already delivered live.
pub(super) fn replay(
    trace: &Value,
    messages: &[Value],
    retries: Option<Retries>,
    mut announced: bool,
    event: &mut dyn FnMut(Value),
    compacted: &mut dyn FnMut(usize, usize),
) -> Reply<bool> {
    let mut index = 0; // Next transcript message.
    let mut run = 0; // First message of the current attempt.
    let mut assistant = None; // Position of the latest assistant.
    let mut attempt = 0usize;
    let mut started = 0; // Calls started since that assistant.
    let mut ended = vec![]; // Which of those calls have finished.
    let mut retry_cancelled = false;
    let kinds = trace["events"].as_array().ok_or(SessionError)?;
    let mut cuts = trace["compactions"].as_array().into_iter().flatten().peekable();
    let mut apply_cuts = |index: usize| {
        while let Some(cut) = cuts.next_if(|cut| cut["at"].as_u64() == Some(index as u64)) {
            if let (Some(context), Some(first)) = (cut["context"].as_u64(), cut["firstKept"].as_u64()) {
                compacted(context as usize, first as usize);
            }
        }
    };
    apply_cuts(0);
    for (position, kind) in kinds.iter().enumerate() {
        let last = assistant.map(|i: usize| &messages[i]);
        let call = |n: usize| {
            last.and_then(|m| m["content"].as_array())
                .into_iter()
                .flatten()
                .filter(|b| b["type"] == "toolCall")
                .nth(n)
                .ok_or(SessionError)
        };
        match kind.as_str().ok_or(SessionError)? {
            "message_start" => {
                let message = messages.get(index).ok_or(SessionError)?;
                event(json!({"type":kind,"message":message}));
            }
            "message_end" => {
                let message = messages.get(index).ok_or(SessionError)?;
                if message["role"] == "assistant" {
                    assistant = Some(index);
                    started = 0;
                    ended.clear();
                }
                index += 1;
                event(json!({"type":kind,"message":message}));
                apply_cuts(index);
            }
            // Settled traces do not contain provisional deltas.
            "message_update" => {}
            "agent_start" => {
                run = index;
                if !std::mem::take(&mut announced) {
                    event(json!({"type":kind}));
                }
            }
            "agent_end" => event(json!({"type":kind,"messages":&messages[run..index]})),
            "turn_end" => {
                let results = &messages[assistant.map_or(index, |i| i + 1)..index];
                event(json!({"type":kind,"message":last,"toolResults":results}));
            }
            "tool_execution_start" => {
                // Starts come in call order. The trace names each call.
                let n = trace["tools"][position]["call"]
                    .as_u64()
                    .map_or(started, |n| n as usize);
                let c = call(n)?;
                started += 1;
                event(
                    json!({"type":kind,"toolCallId":c["id"],"toolName":c["name"],
                    "args":c["arguments"]}),
                );
            }
            "tool_execution_end" => {
                // Parallel calls finish in any order. The trace names the call
                // by position; a trace without that is read in call order.
                let tool = &trace["tools"][position];
                let named = tool["call"].as_u64().map(|n| n as usize);
                let n = (0..started)
                    .filter(|n| !ended.contains(n))
                    .find(|&n| named.is_none_or(|m| m == n))
                    .ok_or(SessionError)?;
                ended.push(n);
                let c = call(n)?;
                // Results follow the assistant in call order, even for a reused ID.
                let result = assistant
                    .and_then(|i| messages.get(i + 1 + n))
                    .filter(|m| m["role"] == "toolResult")
                    .ok_or(SessionError)?;
                let terminate = if tool["terminate"] == true {
                    json!(true)
                } else {
                    Value::Null
                };
                event(
                    json!({"type":kind,"toolCallId":c["id"],"toolName":c["name"],
                    "args":c["arguments"],"isError":result["is_error"],
                    "reasonCode":tool["reason"],
                    "result":{"content":result["content"],"details":result["details"],
                        "terminate":terminate,"addedToolNames":result["added_tool_names"]}}),
                );
            }
            "auto_retry_start" => {
                attempt += 1;
                let mut e = json!({"type":kind,"attempt":attempt,
                    "errorMessage":last.map_or("", |m| m["error_message"].as_str().unwrap_or(""))});
                if let Some(r) = retries {
                    e["maxAttempts"] = json!(r.limit);
                    e["delayMs"] = json!(r.delay_ms.saturating_mul(1 << (attempt - 1).min(63)));
                }
                event(e);
            }
            "auto_retry_end" => {
                let failed = failed(last);
                retry_cancelled = trace["cancelled"] == true;
                let error = if retry_cancelled {
                    json!("Retry cancelled")
                } else if failed {
                    last.map_or(Value::Null, |m| m["error_message"].clone())
                } else {
                    Value::Null
                };
                event(json!({"type":kind,"success":!failed && !retry_cancelled,
                    "attempt":attempt,"finalError":error}));
            }
            _ => event(json!({"type":kind})),
        }
    }
    event(json!({"type":"agent_settled"}));
    Ok(retry_cancelled)
}

/// A message as the settled record holds it, in the wire shape.
fn wire(message: &Message) -> Value {
    let mut one = [serde_json::to_value(message).unwrap_or(Value::Null)];
    blocks(&mut one);
    result_fields(&mut one);
    let [message] = one;
    message
}

/// Public events from loop events, each made when its loop event arrives.
/// It gives what `replay` gives for the same turn, and the increments that a
/// settled record does not hold.
#[derive(Default)]
pub(super) struct Live {
    /// The agent start that the admission already announced.
    pub announced: bool,
    // A streaming model may announce the answer before supplying any message.
    pending_start: bool,
    /// An abort ended a retry: only its last failure is left.
    pub retry_cancelled: bool,
}
impl Live {
    pub fn emit(&mut self, e: &LoopEvent, event: &mut dyn FnMut(Value)) {
        if e.kind == "message_start" {
            self.pending_start = e.message.is_none();
        }
        let Some(public) = self.public(e) else {
            return;
        };
        if matches!(e.kind, "message_update" | "message_end")
            && std::mem::take(&mut self.pending_start)
        {
            event(json!({"type":"message_start","message":public["message"]}));
        }
        event(public);
    }

    /// The public event of `e`, or none when the event is not shown.
    fn public(&mut self, e: &LoopEvent) -> Option<Value> {
        let kind = e.kind;
        let message = e.message.as_ref().map(wire);
        let call = || {
            json!({"type":kind,"toolCallId":e.call_id,"toolName":e.name,
                "args":e.args.clone().unwrap_or(Value::Null)})
        };
        Some(match kind {
            "agent_start" if std::mem::take(&mut self.announced) => return None,
            "message_start" | "message_end" => json!({"type":kind,"message":message?}),
            "message_update" => {
                let partial = message?;
                let mut update = e.update.clone().filter(Value::is_object)?;
                update["partial"] = partial.clone();
                json!({"type":kind,"message":partial,"assistantMessageEvent":update})
            }
            "agent_end" => {
                json!({"type":kind,"messages":e.messages.iter().map(wire).collect::<Vec<_>>()})
            }
            "turn_end" => json!({"type":kind,"message":message,
                "toolResults":e.messages.iter().map(wire).collect::<Vec<_>>()}),
            "tool_execution_start" => call(),
            "tool_execution_update" => {
                let mut event = call();
                event["partialResult"] = e.update.clone().unwrap_or_else(|| {
                    json!({"content":[{"type":"text",
                        "text":e.partial.as_deref().unwrap_or("")}],"details":null})
                });
                event
            }
            "tool_execution_end" => {
                let result = e.result.as_ref().map(wire)?;
                let terminate = if e.terminate {
                    json!(true)
                } else {
                    Value::Null
                };
                let mut event = call();
                event["isError"] = result["is_error"].clone();
                event["reasonCode"] = json!(e.reason);
                event["result"] = json!({"content":result["content"],"details":result["details"],
                    "terminate":terminate,"addedToolNames":result["added_tool_names"]});
                event
            }
            "auto_retry_start" => {
                let retry = e.retry.as_ref()?;
                json!({"type":kind,"attempt":retry.attempt,
                    "errorMessage":retry.error.as_deref().unwrap_or(""),
                    "maxAttempts":retry.max_attempts,"delayMs":retry.delay_ms})
            }
            "auto_retry_end" => {
                let retry = e.retry.as_ref()?;
                self.retry_cancelled =
                    !retry.success && retry.error.as_deref() == Some("Retry cancelled");
                json!({"type":kind,"success":retry.success,"attempt":retry.attempt,
                    "finalError":retry.error})
            }
            // Told to observers only: no output shows it.
            "compaction" => return None,
            _ => json!({"type":kind}),
        })
    }
}

#[cfg(test)]
mod parity_interface {
    use super::*;

    fn events(trace: Value, messages: &[Value]) -> Vec<Value> {
        let mut out = vec![];
        let Ok(_) = replay(&trace, messages, None, false, &mut |e| out.push(e), &mut |_,_| {}) else {
            panic!("invalid trace")
        };
        out
    }

    #[test]
    fn a_successful_retry_uses_the_recorded_cancellation_outcome() {
        let messages = [
            json!({"role":"assistant","content":[],"stop_reason":"error","error_message":"503"}),
            json!({"role":"assistant","content":[],"stop_reason":"stop"}),
        ];
        let kinds = [
            "message_end",
            "auto_retry_start",
            "message_end",
            "auto_retry_end",
        ];
        // An abort after settlement cannot change the saved cancellation flag.
        for cancelled in [false, true] {
            let out = events(json!({"events":kinds,"cancelled":cancelled}), &messages);
            assert_eq!(
                out[3],
                json!({"type":"auto_retry_end","success":!cancelled,"attempt":1,
                    "finalError":cancelled.then_some("Retry cancelled")})
            );
        }
    }

    #[test]
    fn parallel_completions_keep_their_own_order() {
        let call = |id: &str| json!({"type":"toolCall","id":id,"name":"t","arguments":{}});
        let result = |id: &str| {
            json!({"role":"toolResult","tool_call_id":id,"is_error":id == "b",
                "content":[{"type":"text","text":id}]})
        };
        let mut messages = [
            json!({"role":"assistant","content":[call("a"), call("b")]}),
            result("a"),
            result("b"),
        ];
        messages[1]["details"] = json!({"action":"list","sessions":[]});
        result_fields(&mut messages);
        assert_eq!(messages[2]["details"], json!({}));
        let kinds = [
            "message_end",
            "tool_execution_start",
            "tool_execution_start",
            "tool_execution_end",
            "tool_execution_end",
        ];
        let ended = |trace| -> Vec<_> {
            events(trace, &messages)
                .into_iter()
                .filter(|e| e["type"] == "tool_execution_end")
                .map(|e| {
                    let text = e["result"]["content"][0]["text"].clone();
                    assert_eq!(e["toolCallId"], text);
                    assert_eq!(e["isError"], text == "b");
                    let expected = if text == "b" { json!({}) } else { json!({"action":"list","sessions":[]}) };
                    assert_eq!(e["result"]["details"], expected);
                    text
                })
                .collect()
        };
        // Traces that do not name calls can only be read in call order.
        assert_eq!(ended(json!({"events":kinds})), ["a", "b"]);
        let tools = json!([null, {"call":0}, {"call":1}, {"call":1}, {"call":0}]);
        assert_eq!(ended(json!({"events":kinds,"tools":tools})), ["b", "a"]);
    }
}
