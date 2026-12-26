//! The Python evidence package's named facade. Only the installer can supply
//! the qualified endpoint and its transport. There is no generic MCP route.
use crate::compose::{Chat, Feature, Registered, Tool};
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};
use waing_host::{
    r#loop::{ToolContent, ToolExecution, ToolOutcome, ToolResult},
    policy::Effect,
    validation::ResultSchema,
};

pub(crate) const SERVER: &str = "waing-evidence";
pub(crate) const SKILL: &str = "researching-with-evidence";

// Frozen from waing_evidence_mcp/host.py. M0 compares this definition and
// every call below against independently captured Python results.
pub(crate) fn schema() -> Value {
    serde_json::from_str(include_str!("research/schema.json")).expect("bundled research schema")
}

struct Operation {
    name: &'static str,
    remote: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
}

const fn operation(
    name: &'static str,
    remote: &'static str,
    required: &'static [&'static str],
    optional: &'static [&'static str],
) -> Operation {
    Operation {
        name,
        remote,
        required,
        optional,
    }
}

#[rustfmt::skip]
const OPERATIONS: &[Operation] = &[
    operation("recent", "research_recent", &[], &["limit"]),
    operation("discover", "research_discover", &[], &["request", "scope", "limit", "discovery_id"]),
    operation("start", "research_start", &["request"], &["targets", "candidate_ids", "profile"]),
    operation("status", "research_status", &["run_id"], &["wait_seconds"]),
    operation("follow_up", "research_follow_up", &["run_id"], &[]),
    operation("attend", "research_attend", &["run_id", "action"], &["target_id"]),
    operation("resume", "research_resume", &["run_id"], &[]),
    operation("cancel", "research_cancel", &["run_id"], &[]),
    operation("query", "research_query", &["run_id", "question"], &["cursor", "limit"]),
    operation("export", "research_export", &["run_id", "format"], &[]),
];

type Authorize = dyn Fn(&str, &Value) -> bool + Send + Sync;
type Dispatch = dyn Fn(&str, &Value, &AtomicBool) -> Result<Value, ()> + Send + Sync;

struct Research {
    schema: ResultSchema,
    skill: Option<PathBuf>,
    authorize: Box<Authorize>,
    dispatch: Box<Dispatch>,
    spills: Mutex<Vec<tempfile::TempPath>>,
}

#[cfg(test)]
pub(crate) fn bind(
    server: &str,
    qualified: bool,
    authorize: impl Fn(&str, &Value) -> bool + Send + Sync + 'static,
    dispatch: impl Fn(&str, &Value, &AtomicBool) -> Result<Value, ()> + Send + Sync + 'static,
) -> Registered {
    bind_with_skill(server, qualified, None, authorize, dispatch)
}

/// The installed evidence server's _success returns one JSON text block and
/// the same public object as structuredContent. Check the receipt before the
/// facade can display, project or retain data from a different run.
pub(super) fn package_result(name: &str, args: &Value, raw: Value) -> Result<Value, ()> {
    if raw["isError"] == true {
        return Ok(raw);
    }
    let public = &raw["structuredContent"];
    let [block] = raw["content"].as_array().ok_or(())?.as_slice() else {
        return Err(());
    };
    if !public.is_object()
        || block["type"] != "text"
        || serde_json::from_str::<Value>(block["text"].as_str().ok_or(())?).ok().as_ref() != Some(public)
    {
        return Err(());
    }
    let (prefix, identifier, expected) = match name {
        "research_recent" => return Ok(raw),
        "research_discover" => ("discovery-", &public["discovery_id"], args.get("discovery_id")),
        "research_start" => ("run-", &public["run_id"], None),
        "research_status" | "research_cancel" => ("run-", &public["run"]["id"], Some(&args["run_id"])),
        "research_export" => ("run-", &public["receipt"]["run_id"], Some(&args["run_id"])),
        "research_query" | "research_resume" | "research_follow_up" | "research_attend" => {
            ("run-", &public["run_id"], Some(&args["run_id"]))
        }
        _ => return Err(()),
    };
    let suffix = identifier.as_str().and_then(|id| id.strip_prefix(prefix)).ok_or(())?;
    if suffix.len() != 32
        || !suffix.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        || expected.is_some_and(|id| identifier != id)
    {
        return Err(());
    }
    Ok(raw)
}

/// The caller verifies the installation, skill, collision policy and unattended
/// browser guard before binding. The transport returns a bounded, redacted
/// CallToolResult and must respect revocation and cancellation during I/O.
pub(super) fn bind_with_skill(
    server: &str,
    qualified: bool,
    skill: Option<PathBuf>,
    authorize: impl Fn(&str, &Value) -> bool + Send + Sync + 'static,
    dispatch: impl Fn(&str, &Value, &AtomicBool) -> Result<Value, ()> + Send + Sync + 'static,
) -> Registered {
    if server != SERVER || !qualified {
        return Err("The packaged research server is unavailable or unapproved.".into());
    }
    let schema = ResultSchema::new(&schema()).map_err(|_| "Invalid research schema")?;
    Ok(Some(Box::new(Research {
        schema,
        skill,
        authorize: Box::new(authorize),
        dispatch: Box::new(dispatch),
        spills: Mutex::default(),
    })))
}

impl Research {
    fn request(&self, params: &Value) -> Result<(&'static Operation, Value), &'static str> {
        let fields = params
            .as_object()
            .ok_or("Facade arguments must be an object.")?;
        let name = if fields.is_empty() {
            "recent"
        } else {
            params["operation"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or("An explicit facade operation is required when arguments are present.")?
        };
        let op = OPERATIONS
            .iter()
            .find(|op| op.name == name)
            .ok_or("Unknown facade operation.")?;
        if fields.keys().any(|key| {
            key != "operation"
                && !op.required.contains(&key.as_str())
                && !op.optional.contains(&key.as_str())
        }) {
            return Err("Request fields do not match the selected facade operation.");
        }
        if op.required.iter().any(|key| !fields.contains_key(*key)) {
            return Err("Required facade operation fields are missing.");
        }
        if self.schema.validate(params).is_err()
            || (op.name == "discover"
                && fields.contains_key("request")
                && fields.contains_key("discovery_id"))
        {
            return Err("Invalid research arguments.");
        }
        let mut arguments = fields.clone();
        arguments.shift_remove("operation");
        Ok((op, Value::Object(arguments)))
    }
}

impl Feature for Research {
    fn skills(&self) -> Vec<PathBuf> {
        self.skill.iter().cloned().collect()
    }

    fn tools(&self) -> Vec<Tool> {
        vec![Tool {
            definition: json!({
                "name":"research",
                "description":"Discover candidate sources, then build and query durable provenance-bearing evidence.",
                "parameters":self.schema.schema()
            }),
            snippet: "Load researching-with-evidence before using research, then discover sources and verify selected pages as durable evidence.",
            guidelines: &[
                "Load researching-with-evidence first. Without user-supplied URLs, discover once for the complete request. Discovery metadata is unverified.",
                "Start once with the same complete request and exact candidate IDs. Only URLs supplied by the user belong in targets.",
                "Poll status with the returned run ID. Query one keyword at a time and cite the evidence. Report gaps and conflicts even when an export receipt exists.",
                "Report blocked pages and pending decisions. Follow-up and attended capture are unavailable in unattended sessions.",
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
        self.request(&call["arguments"])
            .map(|_| ())
            .map_err(String::from)
    }

    fn execute(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        let outcome = self.execute_outcome(chat, call, &ToolExecution::new(abort));
        self.after_tool_outcome(outcome).into_result()
    }

    fn execute_outcome(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        execution: &ToolExecution<'_>,
    ) -> ToolOutcome {
        let abort = execution.signal;
        let cancelled = || ToolOutcome::from(ToolResult::Error("Research cancelled".into()));
        if abort.load(Ordering::SeqCst) {
            return cancelled();
        }
        let (op, args) = match self.request(&call["arguments"]) {
            Ok(request) => request,
            Err(error) => return failure("validation", error),
        };
        if call["name"] != "research"
            || holds_secret(chat, &args)
            || !(self.authorize)(op.name, &args)
        {
            return failure(op.name, "Research operation denied.");
        }
        if abort.load(Ordering::SeqCst) {
            return cancelled();
        }
        let result = (self.dispatch)(op.remote, &args, abort);
        if abort.load(Ordering::SeqCst) {
            return cancelled();
        }
        result
            .and_then(|raw| self.render(chat, op, raw))
            .unwrap_or_else(|_| failure(op.name, "Packaged MCP operation failed."))
    }

    fn after_tool_outcome(&self, mut outcome: ToolOutcome) -> ToolOutcome {
        if let Some(details) = &outcome.details
            && let Some(error) = details["waingMcp"]["isError"].as_bool()
        {
            outcome.is_error = error;
        }
        outcome
    }
}

fn holds_secret(chat: &Chat<'_>, args: &Value) -> bool {
    fn contains(value: &Value, secret: &str) -> bool {
        match value {
            Value::String(s) => s.contains(secret),
            Value::Array(a) => a.iter().any(|v| contains(v, secret)),
            Value::Object(o) => o.values().any(|v| contains(v, secret)),
            _ => false,
        }
    }
    let keys = chat.keys();
    chat.secret
        .into_iter()
        .chain(keys.iter().map(String::as_str))
        .any(|secret| !secret.is_empty() && contains(args, secret))
}

fn marked(name: &str, text: String, mut marker: Value) -> ToolOutcome {
    marker["server"] = json!(SERVER);
    marker["facade"] = json!("research");
    marker["operation"] = json!(name);
    ToolOutcome {
        content: ToolContent::Text(text),
        details: Some(json!({"waingMcp":marker})),
        is_error: false,
        terminate: false,
    }
}

fn failure(name: &str, text: &str) -> ToolOutcome {
    marked(name, text.into(), json!({"isError":true}))
}

mod output;
#[cfg(test)]
mod tests;
