//! Opt-in coordinator surface. Both the chat and foreground owner must select
//! the same binding. Worker capabilities remain inside the native executor.
use crate::compose::{Chat, Context, Feature, Registered, Tool};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};
use waing_host::{
    r#loop::ToolResult, orchestration::Command, policy::Effect, tools::SUPERVISION_TOOLS,
};

struct Coordinator {
    root: PathBuf,
    run: String,
    names: Vec<&'static str>,
}

pub(crate) fn register(session: &Context<'_>) -> Registered {
    let options = session.settings.personal("supervision");
    let (Some(agent), Some(run), Some(allowed)) = (
        session.agent,
        options["run"].as_str(),
        &session.options.allowed,
    ) else {
        return Ok(None);
    };
    if session.confined || options["enabled"] != true || run.is_empty() {
        return Ok(None);
    }
    let names = SUPERVISION_TOOLS
        .iter()
        .map(|(name, _)| *name)
        .filter(|name| allowed.contains(name))
        .collect::<Vec<_>>();
    if names.is_empty() {
        return Ok(None);
    }
    Ok(Some(Box::new(Coordinator {
        root: agent.join("coordination"),
        run: run.to_owned(),
        names,
    })))
}
impl Feature for Coordinator {
    fn tools(&self) -> Vec<Tool> {
        SUPERVISION_TOOLS.iter().filter(|(name,_)|self.names.contains(name)).map(|(name,description)|{
            let operations:&[&str]=match *name{
                "coordination_run"=>&["show","receipt"],
                "coordination_task"=>&["list","inspect","note"],
                "coordination_message"=>&["inbox","check","send","reply","ack"],
                _=>&["list","inspect"]
            };
            Tool{
                definition:json!({"name":name,"description":description,
                "parameters":{"type":"object","properties":{
                    "operation":{"type":"string","enum":operations},"kind":{"type":"string"},
                    "id":{"type":"string"},"request":{"type":"string"},"task":{"type":"string"},
                    "revision":{"type":"integer"},"body":{"type":"string"},"attempt":{"type":"string"},
                    "question":{"type":"string"},"message":{"type":"string"},"reason":{"type":"string"},
                    "defer":{"type":"boolean"},"wait_ms":{"type":"integer","minimum":0,"maximum":60000}},
                    "required":["operation"],"additionalProperties":false}}),
                snippet:"",guidelines:&[],effects:if matches!(*name,"waing_worker"|"coordination_run"){&[Effect::Read]}else{&[Effect::Read,Effect::Write]}
            }
        }).collect()
    }
    fn check(&self, call: &Value) -> Result<(), String> {
        let family = call["name"].as_str().ok_or("missing_family")?;
        if !self.names.contains(&family) {
            return Err("unselected_family".into());
        }
        Command::for_tool(family, call["arguments"].clone())
            .map(|_| ())
            .map_err(|e| e.reason().to_owned())
    }
    fn execute(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        if abort.load(Ordering::Acquire) || self.check(call).is_err() {
            return ToolResult::Error("operation denied".into());
        }
        let Some(id) = call["id"].as_str().filter(|id| !id.is_empty()) else {
            return ToolResult::Error("missing call id".into());
        };
        let envelope = json!({"action":"tool","run":self.run,"request-id":id,"family":call["name"],"arguments":call["arguments"],"session":chat.id});
        match crate::orchestration::attach(&self.root, &envelope) {
            Ok(v) if v["ok"] == true => ToolResult::Success {
                text: v.to_string(),
                terminate: false,
            },
            Ok(v) => ToolResult::Error(v["error"].to_string()),
            Err(e) => ToolResult::Error(e.reason().to_owned()),
        }
    }
}
