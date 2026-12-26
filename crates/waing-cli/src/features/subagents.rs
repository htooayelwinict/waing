//! The six subagent tools of a chat: `spawn_subagent`, `wait_subagent`,
//! `list_subagents`, `get_subagent_result`, `expand_subagent_result` and
//! `cancel_subagent`.
//!
//! As in the Python reference, a tool the chat was started with stays usable
//! in every turn except one whose prompt rejects delegation, and a turn whose
//! prompt asks for delegation is offered all six, also in a chat that was not
//! started with them (`session_types.py:120-164`, `596-614`;
//! `session_turns.py:265-277`). The chat puts its own list back after the
//! turn and refuses a call for a tool the turn does not offer in the
//! reference's words (`agent_loop.py`, `_unknown_tool_message`).
//!
//! A child runs through `Chat.child` on its selected model, and its approval
//! questions go to the parent's panel (`session_subagents.py:601-618`). Its
//! tools follow its role: a loaded skill of that name gives its
//! `allowed-tools`. A role definition takes precedence and can only narrow
//! the tools and effects currently available to the parent.
mod artifacts;
mod roles;
use crate::compose::{Chat, Child, ChildTask, Context, Feature, Registered, Resources, Tool};
use serde_json::Value;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use waing_host::{
    delegation::tools::{self, Backend, Entry, Finished, Job, Role},
    r#loop::ToolResult,
    policy::Effect,
};

/// The reference's terms, matched in the lowered prompt with runs of
/// whitespace as one space (`session_types.py:145-164`).
const REJECTS: [&str; 8] = [
    "without subagent",
    "without subagents",
    "no subagent",
    "no subagents",
    "do not use subagent",
    "do not use subagents",
    "don't use subagent",
    "don't use subagents",
];

/// The terms that ask for delegation (`session_types.py:120-144`).
const REQUESTS: [&str; 23] = [
    "/subagents",
    "subagent",
    "subagents",
    "child",
    "children",
    "child agent",
    "child-agent",
    "delegate",
    "delegation",
    "spawn_subagent",
    "wait_subagent",
    "reviewer agent",
    "researcher agent",
    "multiple agents",
    "multi-agent",
    "multi agent",
    "parallel agent",
    "parallel agents",
    "parallel worker",
    "parallel workers",
    "split the work",
    "independent review",
    "independent reviews",
];
/// The six, in the reference's order (`session_types.py:91-98`).
const NAMES: [&str; 6] = [
    "spawn_subagent",
    "wait_subagent",
    "list_subagents",
    "get_subagent_result",
    "expand_subagent_result",
    "cancel_subagent",
];

/// The prompt as the reference matches it: lowered, runs of whitespace as
/// one space.
fn lowered(prompt: &str) -> String {
    // Python's `\s` also matches the four separator controls.
    let space = |c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c);
    // A run of whitespace at either end is one space too, as `re.sub` leaves it.
    let mut text = String::new();
    for c in prompt.to_lowercase().chars() {
        match space(c) {
            true if text.ends_with(' ') => {}
            true => text.push(' '),
            false => text.push(c),
        }
    }
    text
}
/// Whether this prompt turns the tools off for its turn.
pub(crate) fn rejects(prompt: &str) -> bool {
    let lowered = lowered(prompt);
    REJECTS.iter().any(|term| lowered.contains(term))
}
/// Whether this prompt asks for the tools for its turn.
fn requests(prompt: &str) -> bool {
    let lowered = lowered(prompt);
    !rejects(prompt) && REQUESTS.iter().any(|term| lowered.contains(term))
}

struct Subagents {
    local: artifacts::Local,
    agent: Option<std::path::PathBuf>,
    home: Option<std::path::PathBuf>,
    tools: tools::Subagents,
    /// Whether the turn in progress may delegate.
    active: AtomicBool,
}

pub(crate) fn register(context: &Context<'_>) -> Registered {
    // A child may be given any of the reference's child tools, whatever the
    // parent chat itself offers (`subagents.py:50`); the chat's child handle
    // then decides which of them it can run.
    let parent = [
        ("read", &["read"][..]),
        ("ls", &["read"]),
        ("find", &["read"]),
        ("grep", &["read"]),
        ("write", &["write"]),
        ("edit", &["read", "write"]),
        ("bash", &["read", "write", "execute", "network"]),
    ]
    .iter()
    .map(|(name, effects)| {
        (
            (*name).to_owned(),
            effects.iter().map(|e| (*e).to_owned()).collect(),
        )
    })
    .collect();
    Ok(Some(Box::new(Subagents {
        local: Default::default(),
        agent: context.agent.map(std::path::Path::to_owned),
        home: (context.env)("HOME").filter(|v| !v.is_empty()).map(Into::into),
        tools: tools::Subagents::new(true, parent),
        active: AtomicBool::new(true),
    })))
}

/// What the chat's resources know of the role a spawn names. A role
/// definition of that name comes first, as the reference resolves it before
/// it looks at skills (`session_subagents.py:131-151`); then the skill of
/// that name with its `allowed-tools` (`session_subagents.py:79-92`).
fn role(resources: &Resources, name: &str, active: &[String], keys: &[String]) -> Role {
    if let Some(role) = resources.roles.iter().find(|role| role.name == name) {
        return roles::resolve(&role.path, &role.data, active, keys);
    }
    if resources.refused_schemas.contains(name) {
        return Role::Rejected("Unsupported result schema".into());
    }
    match resources.skills.iter().find(|skill| skill.name == name) {
        Some(skill) => Role::Skill(skill.allowed.clone()),
        None => Role::Plain,
    }
}

/// One child session, through the chat.
struct Session {
    child: Child,
    artifacts: artifacts::Owner,
}

impl Backend for Session {
    fn publish(&self, job: &Job, result: &mut tools::Publication, stop: &dyn Fn() -> bool) {
        self.artifacts.publish(result, stop);
        if job
            .policy
            .as_ref()
            .is_some_and(|p| p.artifacts == tools::Artifacts::DeclaredAndTrace)
            && !result.trace.is_empty()
            && !stop()
        {
            self.artifacts.trace(result);
        }
    }

    fn run(&self, job: &Job, stop: &(dyn Fn() -> bool + Sync + 'static)) -> Result<Finished, tools::BackendError> {
        // The general model tool never receives the parent guard or an export.
        run_job(&self.child,job,None,stop)
    }
}

/// Shared conversion of an admitted job into a child session and its trace.
/// Only the parent-held execution path may supply a single-use MCP grant.
pub(crate) fn run_job(
    child:&Child,
    job:&Job,
    mcp:Option<crate::compose::WorkerGrant>,
    stop:&crate::compose::Stop,
)->Result<Finished,tools::BackendError> {
    let task = ChildTask {
        mcp,
        id: &job.id,
        submission: job.submission.clone(),
        model_role: Some(job.model_role()),
    };
    let (text, trace) = child(&job.role, task, &job.goal, &roles::prompt(job), &job.tools, stop)?
        .ok_or(tools::BackendError::ModelUnavailable)?;
    let field = |entry: &Value, name: &str| entry[name].as_str().unwrap_or_default().to_owned();
    Ok(Finished {
        text,
        trace: trace
            .iter()
            .map(|entry| Entry {
                call_id: field(entry, "toolCallId"),
                tool: field(entry, "toolName"),
                status: field(entry, "status"),
                args: if job.submission.as_ref().is_some_and(|s| entry["toolName"] == s.name()) {
                    "[typed result omitted]".into()
                } else {
                    field(entry, "argsPreview")
                },
                result: field(entry, "resultPreview"),
            })
            .collect(),
    })
}

impl Feature for Subagents {
    fn prepare(&self, chat: &Chat<'_>, call: &mut Value) {
        if self.local.claims(chat, call) {
            call["arguments"] = waing_host::files::prepare("read", call["arguments"].take(), true);
        }
    }

    fn answer(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> Option<ToolResult> {
        if !self.local.claims(chat, call) {
            return None;
        }
        let owner = artifacts::Owner::new(self.agent.as_deref(), self.home.clone(), chat, self.local.clone());
        Some(match owner.read(&call["arguments"], &|| abort.load(Ordering::SeqCst)) {
            Ok(text) => ToolResult::Success { text, terminate: false },
            Err(reason) => ToolResult::Error(reason),
        })
    }

    fn tools(&self) -> Vec<Tool> {
        const ALL: &[Effect] = &[Effect::Read, Effect::Write, Effect::Execute, Effect::Network];
        tools::definitions()
            .into_iter()
            .map(|(definition, snippet, guidelines)| {
                // The reference's effects (`session_subagents.py:241-302`).
                let effects: &'static [Effect] = match definition["name"].as_str() {
                    Some("spawn_subagent") => ALL,
                    Some("cancel_subagent") => &[Effect::Execute],
                    _ => &[Effect::Read],
                };
                Tool {
                    definition,
                    snippet,
                    guidelines,
                    effects,
                }
            })
            .collect()
    }
    fn check(&self, call: &Value) -> Result<(), String> {
        if !self.active.load(Ordering::SeqCst) {
            let name = call["name"].as_str().unwrap_or_default();
            return Err(format!("Tool {name} not found"));
        }
        tools::Subagents::check(call)
    }
    fn execute(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        // The resources of the chat as loaded now, so a `/reload` counts
        // from the next spawn on.
        let (resources, active) = chat.delegation();
        let session: Arc<dyn Backend> = Arc::new(Session {
            child: chat.child.clone(),
            artifacts: artifacts::Owner::new(self.agent.as_deref(), self.home.clone(), chat, self.local.clone()),
        });
        self.tools.execute_as(call, &session, abort, &|name| {
            role(&resources, name, &active, &chat.keys())
        })
    }
    fn defaults(&self) -> &'static [&'static str] {
        // `session_types.py:99-119`: a chat started without `--tools` has
        // the two core ones.
        &["spawn_subagent", "wait_subagent"]
    }
    fn offered(&self, prompt: &str, names: &mut Vec<String>) {
        if rejects(prompt) {
            names.retain(|name| !NAMES.contains(&name.as_str()));
        } else if requests(prompt) {
            let missing = NAMES.iter().filter(|name| !names.iter().any(|n| n == *name));
            let missing: Vec<String> = missing.map(|name| (*name).to_owned()).collect();
            names.extend(missing);
        }
    }
    fn turn(&self, prompt: &str) {
        let active = !rejects(prompt);
        self.active.store(active, Ordering::SeqCst);
        self.tools.begin_turn(active);
    }
}

#[cfg(test)]
mod tests {
    use super::{rejects, requests};

    #[test]
    fn only_a_rejecting_prompt_turns_the_tools_off() {
        for prompt in [
            "review this without subagents",
            "Do NOT use   subagents; delegate nothing",
            "no\u{1f}subagent, but an independent review",
            "DON'T USE\n\tSUBAGENT",
        ] {
            assert!(rejects(prompt), "{prompt}");
        }
        for prompt in ["", "read the file", "Use a subagent", "nosubagents", "no sub agents"] {
            assert!(!rejects(prompt), "{prompt}");
        }
    }

    #[test]
    fn a_prompt_with_a_delegation_term_asks_for_the_tools() {
        for prompt in ["Use a subagent", "DELEGATE it", "split  the\nwork", "my children", "/subagents"] {
            assert!(requests(prompt), "{prompt}");
        }
        for prompt in ["", "read the file", "delegate, but without subagents", "sub agent"] {
            assert!(!requests(prompt), "{prompt}");
        }
    }
}
