//! One model turn per approved Workspace action, followed by a final answer.
use serde_json::{Value, json};
use std::sync::atomic::AtomicBool;
use waing_connectors::google::services;
use waing_host::{Message, openai::OpenAi};

pub fn run(
    key: &str,
    actions: &[&str],
    prompt: &str,
    mut dispatch: impl FnMut(&str, &Value) -> Result<Value, String>,
) -> Result<String, String> {
    let tools = actions
        .iter()
        .map(|action| {
            let spec = services::describe(action).ok_or("Unknown service")?;
            Ok::<_, &str>(json!({"name":action.replace('.',"_"),
            "description":format!("Run {action} on the selected Google Workspace account."),
            "parameters":spec.parameters()}))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let model=OpenAi::new("gpt-6-luna",key).map_err(|_|"Invalid Luna configuration")?
        .with_max_retries(0)
        .with_generation_params(json!({"max_tokens":2048})).map_err(|_|"Invalid token cap")?
        .with_tools(tools).map_err(|_| "Invalid tool")?
        .with_instructions("Use each supplied test Workspace tool once, one call at a time. Answer only from the returned results. Never send a message.");
    let mut history: Vec<Message> =
        serde_json::from_value(json!([{"role":"user","content":prompt}]))
            .map_err(|_| "Invalid prompt")?;
    let abort = AtomicBool::new(false);
    let mut ids = std::collections::BTreeSet::new();
    for &action in actions {
        let name = action.replace('.', "_");
        let first = model.respond(&history, &abort, &mut |_| {}).message;
        let row = json!(first);
        if row["stop_reason"] != "toolUse" {
            return Err(format!("Expected {name} request"));
        }
        let calls: Vec<_> = row["content"]
            .as_array()
            .ok_or("Missing content")?
            .iter()
            .filter(|c| c["type"] == "toolCall")
            .collect();
        let [call] = calls.as_slice() else {
            return Err("Expected one tool call".into());
        };
        let cid = call["id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Missing call ID")?;
        if !ids.insert(cid.to_owned()) || call["name"] != name {
            return Err(format!("Repeated ID or unexpected tool for {action}"));
        }
        let args = &call["arguments"];
        let output = dispatch(action, args)?;
        history.push(first);
        history.push(serde_json::from_value(json!({"role":"toolResult","tool_call_id":cid,"tool_name":name,"is_error":false,"content":[{"type":"text","text":output.to_string()}]})).map_err(|_|"Invalid tool result")?);
    }
    let last = model.respond(&history, &abort, &mut |_| {}).message;
    if json!(last)["stop_reason"] != "stop" {
        return Err("Expected final answer".into());
    }
    let answer = last.text().to_string();
    Ok(answer)
}
