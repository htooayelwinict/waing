//! Named sessions survive the chat. The workspace prefix is the same one
//! the Python tool uses, independent of session files and provider accounts.
use crate::compose::{Chat, Context, Feature, Registered, Tool};
use serde_json::Value;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
use waing_host::{
    r#loop::ToolResult,
    policy::Effect,
    processes::tmux::{Tmux, WorkspaceTool},
};

struct Sessions(WorkspaceTool);

pub(crate) fn register(session: &Context<'_>) -> Registered {
    if session.confined {
        return Ok(None);
    }
    let home = (session.env)("HOME");
    let client = (session.env)("PATH")
        .and_then(|path| Tmux::find(path.as_ref()))
        .and_then(|program| Tmux::new(&program, None).ok());
    Ok(Some(Box::new(Sessions(WorkspaceTool::new(
        session.cwd,
        home.as_deref().map(Path::new),
        client,
    )?))))
}
impl Feature for Sessions {
    fn defaults(&self) -> &'static [&'static str] {
        &["tmux"]
    }
    fn tools(&self) -> Vec<Tool> {
        vec![Tool {
            definition: serde_json::from_str(include_str!("tmux.json")).expect("tmux definition"),
            snippet: "Manage named long-lived tmux sessions",
            guidelines: &[
                "Use tmux for development servers, watchers, REPLs, test loops, long builds, and work that must survive turns.",
                "For follow-up tmux tool calls, use either the logical name or the exact resolved name returned by this tool; use the resolved name for native tmux commands.",
                "Use capture to collect evidence and stop sessions explicitly when they are no longer needed.",
                "This tool sees and stops only the sessions it started in this workspace. It cannot see, end or check a handoff or any other tmux session: for a handoff use handoff stop and handoff list.",
            ],
            effects: &[
                Effect::Read,
                Effect::Write,
                Effect::Execute,
                Effect::Network,
            ],
        }]
    }
    fn check(&self, call: &Value) -> Result<(), String> {
        self.0.check(&call["arguments"])
    }
    fn execute(&self, _: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        if abort.load(Ordering::SeqCst) {
            return ToolResult::Error("Operation aborted".into());
        }
        match self.0.execute_with_details(&call["arguments"]) {
            Ok((text, Value::Null)) => ToolResult::Success {
                text,
                terminate: false,
            },
            Ok((text, details)) => ToolResult::Detailed {
                details,
                text,
                terminate: false,
            },
            Err(reason) => ToolResult::Error(reason),
        }
    }
}

#[cfg(test)]
mod tests;
