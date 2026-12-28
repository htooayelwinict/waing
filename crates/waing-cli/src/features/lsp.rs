//! The `lsp` tool: the language servers named under `languageServers` in the
//! settings, asked for diagnostics, symbols and navigation (Python:
//! `language_services/tool.py`, `agent_session.py:375-389`). Offered when at
//! least one server is configured and `--tools` names it. Servers are
//! programs the person chose; every call needs their answer.
use crate::compose::{Chat, Context, Feature, Registered, Tool};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Mutex, atomic::AtomicBool},
};
use waing_host::{
    language::{self, Service},
    policy::Effect,
    r#loop::ToolResult,
};

struct Lsp {
    /// One call at a time, as Python runs this tool (`execution_mode`).
    service: Mutex<Service>,
    /// Entries of the setting that were left out, and why.
    refused: Vec<String>,
    /// Whether any entry was usable.
    offered: bool,
}

pub(crate) fn register(session: &Context<'_>) -> Registered {
    let home = (session.env)("HOME");
    // The person's list, and a trusted project's list over it by name. The
    // merged setting is the project's whole list when the project has one.
    let own = session.settings.personal("languageServers");
    let merged = session.settings.get("languageServers");
    let project = (merged != own).then_some(merged);
    let (configs, refused) = language::layered(own, project, home.as_deref().map(Path::new));
    if configs.is_empty() && refused.is_empty() {
        return Ok(None);
    }
    // With only refused entries there is no tool, but the person is told.
    let offered = !configs.is_empty();
    let search = (session.env)("PATH");
    Ok(Some(Box::new(Lsp {
        service: Mutex::new(Service::new(session.cwd, configs, search.as_deref())),
        refused,
        offered,
    })))
}

impl Feature for Lsp {
    fn tools(&self) -> Vec<Tool> {
        if !self.offered {
            return vec![];
        }
        let position = json!({
            "type": "object",
            "properties": {
                "line": {"type": "integer", "minimum": 0},
                "character": {"type": "integer", "minimum": 0},
            },
            "required": ["line", "character"],
            "additionalProperties": false,
        });
        vec![Tool {
            // Python language_services/tool.py:26-71,640-664.
            definition: json!({
                "name": "lsp",
                "description": "Query configured language servers with zero-based lines and UTF-16 character offsets. Language servers are user-managed and bounded by Waing.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "action": {"type": "string", "enum": [
                            "status", "diagnostics", "symbols", "hover", "definition", "references",
                            "code_actions", "rename_preview", "code_action_preview", "apply",
                        ]},
                        "path": {"type": "string"},
                        "query": {"type": "string"},
                        "line": {"type": "integer", "minimum": 0},
                        "character": {"type": "integer", "minimum": 0},
                        "start": position,
                        "end": position,
                        "newName": {"type": "string", "minLength": 1},
                        "actionToken": {"type": "string", "pattern": "^lsp-action-[0-9a-f]{32}$"},
                        "previewToken": {"type": "string", "pattern": "^lsp-preview-[0-9a-f]{32}$"},
                    },
                    "required": ["action"],
                    "additionalProperties": false,
                },
            }),
            snippet: "Use configured language intelligence for diagnostics, symbols, and navigation",
            guidelines: &["Use zero-based LSP line numbers and UTF-16 code-unit character offsets."],
            effects: &[Effect::Read, Effect::Write, Effect::Execute, Effect::Network],
        }]
    }
    fn check(&self, call: &Value) -> Result<(), String> {
        language::validate(&call["arguments"]).map(|_| ())
    }
    fn execute(&self, _: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        let mut service = self.service.lock().unwrap_or_else(|e| e.into_inner());
        match service.call(&call["arguments"], abort) {
            Ok(text) => ToolResult::Success {
                text: bounded(text),
                terminate: false,
            },
            Err(e) => ToolResult::Error(e),
        }
    }
    fn notices(&self) -> Vec<String> {
        self.refused.clone()
    }
}

/// A result the model can hold. Python spools a larger one to an artifact
/// (tool.py:540-572); here the model gets the start of it and the size. A
/// preview's token is kept beside the cut text, or the edit could never be
/// applied.
fn bounded(text: String) -> String {
    if text.len() <= language::MAX_INLINE {
        return text;
    }
    let mut end = language::MAX_INLINE;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut envelope = json!({
        "truncated": true,
        "preview": &text[..end],
        "artifactId": null,
        "totalBytes": text.len(),
    });
    let whole = serde_json::from_str::<Value>(&text).unwrap_or_default();
    if let Some(token) = whole.get("previewToken") {
        envelope["previewToken"] = token.clone();
    }
    // tool.py:561: the envelope is written with sorted keys.
    waing_bots_wire::canonical(&envelope)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cut_preview_keeps_its_token() {
        assert_eq!(bounded("{}".into()), "{}");
        let diff = "+line\n".repeat(language::MAX_INLINE / 6 + 1);
        let whole = json!({"diff": diff, "previewToken": "lsp-preview-0"}).to_string();
        let text = bounded(whole.clone());
        let cut: Value = serde_json::from_str(&text).unwrap();
        assert!(text == waing_bots_wire::canonical(&cut), "the envelope must have sorted keys");
        assert_eq!(cut["truncated"], true);
        assert_eq!(cut["totalBytes"], whole.len());
        assert_eq!(cut["preview"].as_str().unwrap().len(), language::MAX_INLINE);
        assert_eq!(cut["previewToken"], "lsp-preview-0");
        let other = json!({"symbols": diff}).to_string();
        let cut: Value = serde_json::from_str(&bounded(other)).unwrap();
        assert!(cut.get("previewToken").is_none());
    }
}
