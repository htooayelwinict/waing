//! Explicit Code SDK registration for one host-selected Workspace account.
//! The host pins its approval UI and transport to that account and revokes
//! the selection on disconnect. No credential lookup, discovery or sign-in.
use super::{CustomTool, Effect, Error, Scope, Session, ToolResult, ToolSession};
use serde_json::{Value, json};
use std::{collections::BTreeMap, path::Path, sync::Arc};
use waing_code::google::{Adapter, google::services};
pub use waing_code::google::{Revocation, Workspace, google::Result};

pub(super) struct Selection {
    actions: BTreeMap<String, services::Spec>,
    retire: Revocation,
    reply_to: Option<String>,
}

impl Selection {
    pub(super) fn validate(&self, name: &str, args: &Value) -> std::result::Result<(), String> {
        let Some(spec) = self.actions.get(name) else { return Ok(()) };
        if self.retire.revoked() { return Err("Workspace account retired".into()); }
        if let Some(reference) = &self.reply_to {
            if name != "google_gmail_draft" || args["replyTo"].as_str() != Some(reference.as_str())
                || args.as_object().map(|v| v.len()) != Some(2)
                || args["body"].as_str().is_none_or(|s| s.trim().is_empty() || s.len() > 4096)
            {
                return Err("Expected a reply body for the approved thread".into());
            }
        }
        if !spec.accepts(args) { return Err("Invalid Workspace arguments".into()); }
        Ok(())
    }

    pub(super) fn decision(&self, name: &str, decision: Option<Scope>) -> Option<Scope> {
        if !self.actions.contains_key(name) { return decision; }
        match decision {
            Some(Scope::Once) if !self.retire.revoked() => Some(Scope::Once),
            _ => Some(Scope::Deny),
        }
    }
}

impl Session {
    /// Like with_tools, only the supplied tools are exposed. Select explicit
    /// service actions such as google.gmail.search. The ordinary approval
    /// broker must grant Scope::Once for each call, including reads.
    pub fn with_google_tools<W: Workspace + Send + 'static>(
        &self, cwd: &Path, mut tools: Vec<CustomTool>, account: &str, workspace: W,
        actions: &[&str],
    ) -> std::result::Result<(ToolSession, Revocation), Error> {
        if account.trim().is_empty() || account.len() > 320 || account.chars().any(char::is_control)
            || actions.is_empty() {
            return Err(Error::Invalid);
        }
        let adapter = Arc::new(Adapter::for_session(workspace, self.as_core())?);
        let retire = adapter.revocation();
        let mut selection = Selection { actions: BTreeMap::new(), retire: retire.clone(), reply_to: None };
        for &action in actions {
            let spec = services::describe(action).ok_or(Error::Invalid)?;
            let name = action.replace('.', "_");
            let definition = json!({
                "name": name,
                "description": format!("Run {action} on the selected Google Workspace account."),
                "parameters": spec.parameters(),
            });
            let effect = if spec.write { Effect::Write } else { Effect::Read };
            if selection.actions.insert(name, spec).is_some() { return Err(Error::Invalid); }
            let adapter = adapter.clone();
            let account = account.to_owned();
            let action = action.to_owned();
            tools.push(CustomTool::new(definition, [Effect::Network, effect], move |ctx, args| {
                let result = adapter.approve(&account, &action, args.clone())
                    .and_then(|grant| adapter.run_cancellable(grant, ctx.abort));
                match result {
                    Ok(value) => ToolResult::Success { text: value.to_string(), terminate: false },
                    Err(waing_code::google::Error::Revoked) if action == "google.gmail.search" =>
                        ToolResult::Error("session_unavailable".into()),
                    Err(_) => ToolResult::Error(
                        "Workspace result unavailable. Check the account before repeating an action.".into()
                    ),
                }
            }));
        }
        let mut session = self.with_tools(cwd, tools)?;
        session.google = Some(selection);
        Ok((session, retire))
    }
}

/// A single operation family on a host-approved, isolated Workspace account.
/// The caller supplies the verified identity and scopes from the token exchange.
pub enum WorkspaceTask<'a> {
    Inbox,
    ReplyDraft(&'a str),
    Availability,
    ReadDrive,
}

impl Session {
    /// Register exactly one selection. The host must pin the transport to the
    /// verified identity and check the expected fixture before each approval.
    pub fn with_scoped_workspace<W: Workspace + Send + 'static>(
        &self, cwd: &Path, account: &str, verified: &str, granted: &[String],
        workspace: W, task: WorkspaceTask<'_>,
    ) -> std::result::Result<(ToolSession, Revocation), Error> {
        use waing_code::google::google::{consent::actions_ready, reply_draft::ReplyDraft};
        let actions: &[&str] = match task {
            WorkspaceTask::Inbox => &["google.gmail.search"],
            WorkspaceTask::ReplyDraft(_) => &["google.gmail.draft"],
            WorkspaceTask::Availability => &["google.calendar.suggestTime"],
            WorkspaceTask::ReadDrive => &["google.drive.search", "google.drive.read"],
        };
        if !account.eq_ignore_ascii_case(verified) || !actions_ready(actions, granted) {
            return Err(Error::Invalid);
        }
        if let WorkspaceTask::ReplyDraft(thread) = task {
            let guard = ReplyDraft::new(workspace, thread).map_err(|_| Error::Invalid)?;
            let (mut session, retire) = self.with_google_tools(cwd, vec![], account, guard, actions)?;
            session.google.as_mut().ok_or(Error::Invalid)?.reply_to = Some(format!("gmail:thread:{thread}"));
            Ok((session, retire))
        } else {
            self.with_google_tools(cwd, vec![], account, workspace, actions)
        }
    }
}
