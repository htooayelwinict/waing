//! Trusted local owner API. A turn uses one already launched native runner.
//! Keep the runner alive until settlement. On an uncertain outcome reconcile
//! the existing operation instead of submitting a replacement.
use super::{
    BoardObservation, Host, Request, Result, Supervisor, Value, denied, fault, invalid, json,
};
use crate::{
    ipc,
    supervisor::Attempt,
    turns::{Audience, Card},
};
use std::{collections::HashSet, path::PathBuf};

#[derive(Clone, PartialEq)]
pub struct BoardAssignment {
    state: PathBuf,
    bot: String,
    session: String,
    item: String,
    receipt: Value,
}

impl BoardAssignment {
    pub fn receipt(&self) -> &Value {
        &self.receipt
    }

    fn show(&self, host: &Host) -> Result<Value> {
        if self.state != host.state {
            return Err(denied());
        }
        let request = Request::parse(&json!({"action":"item.show","itemId":self.item}))?;
        let view = host.owner_orchestration(&self.bot, &self.session, &self.item, &request)?;
        if view["botId"] != self.bot
            || view["itemId"] != self.item
            || view["title"] != self.receipt["title"]
            || view["assignee"] != "bot"
        {
            return Err(denied());
        }
        Ok(view)
    }
}

pub struct BoardTurn {
    pub(super) supervisor: Supervisor,
    assignment: Option<BoardAssignment>,
    request: Value,
    calls: Vec<BoardObservation>,
}

pub struct BoardCompletion {
    settlement_sha256: String,
    assignment: BoardAssignment,
    admission: Value,
    calls: Vec<BoardObservation>,
}

impl BoardCompletion {
    pub fn settlement_sha256(&self) -> &str {
        &self.settlement_sha256
    }
    pub fn assignment(&self) -> &BoardAssignment {
        &self.assignment
    }
    pub fn admission(&self) -> &Value {
        &self.admission
    }
    pub fn observations(&self) -> &[BoardObservation] {
        &self.calls
    }
}

impl Host {
    /// The item ID doubles as the durable creation operation. Retain the
    /// ordered receipts before starting any of the corresponding turns.
    pub fn assign_board_item(
        &self,
        bot: &str,
        session: &str,
        item: &str,
        title: &str,
    ) -> Result<BoardAssignment> {
        let request = Request::parse(&json!({"action":"item.add","text":title}))?;
        let receipt = self.owner_orchestration(bot, session, item, &request)?;
        if receipt["changed"] != true
            || receipt["botId"] != bot
            || receipt["itemId"] != item
            || receipt["version"] != 0
            || receipt["assignee"] != "bot"
        {
            return Err(fault("recovery_required"));
        }
        Ok(BoardAssignment {
            state: self.state.clone(),
            bot: bot.into(),
            session: session.into(),
            item: item.into(),
            receipt,
        })
    }

    /// Render in assignment order, using only the independently read board
    /// histories. Never treat a model's final text as proof of completion.
    pub fn collect_board_findings(
        &self,
        tickets: &[BoardAssignment; 2],
        results: [&BoardCompletion; 2],
    ) -> Result<String> {
        let mut bots = HashSet::new();
        let mut sessions = HashSet::new();
        let mut items = HashSet::new();
        let mut operations = HashSet::new();
        let mut lines = Vec::new();
        for (i, result) in results.iter().enumerate() {
            if result.assignment != tickets[i]
                || !result
                    .calls
                    .iter()
                    .filter(|c| c.error.is_some())
                    .map(|c| c.item_id.as_str())
                    .eq([tickets[1 - i].item.as_str()])
            {
                return Err(invalid());
            }
            let a = &result.assignment;
            if !bots.insert(&a.bot)
                || !sessions.insert(&a.session)
                || !items.insert(&a.item)
                || !operations.insert(
                    result.admission["operation_id"]
                        .as_str()
                        .ok_or_else(invalid)?,
                )
            {
                return Err(invalid());
            }
            let view = a.show(self)?;
            let events = &view["history"];
            if view["status"] != "done"
                || view["version"] != 2
                || events.as_array().is_none_or(|e| e.len() != 2)
                || events[0]["kind"] != "commented"
                || events[1]["kind"] != "status"
                || events[0]["version"] != 1
                || events[1]["version"] != 2
                || events[0]["owner"] != false
                || events[1]["owner"] != false
            {
                return Err(fault("item_changed"));
            }
            let finding = events[0]["text"]
                .as_str()
                .filter(|s| !s.trim().is_empty())
                .ok_or_else(invalid)?;
            let title = view["title"].as_str().ok_or_else(invalid)?;
            lines.push(format!("{title}: {finding}"));
        }
        Ok(lines.join("\n"))
    }
}

impl Supervisor {
    /// Start one new investigation in an idle owner chat. The caller provides
    /// the task, not the authority, tool schema or signed request.
    pub fn submit_board_assignment(
        self,
        a: &Attempt,
        ticket: &BoardAssignment,
        operation: &str,
        task: &str,
    ) -> Result<BoardTurn> {
        self.submit_with(a, ticket, operation, task, |s, request| {
            s.admit(a, &ipc::owner(&ticket.bot), request)
        })
    }
    pub(in crate::orchestration) fn submit_with(
        self,
        a: &Attempt,
        ticket: &BoardAssignment,
        operation: &str,
        task: &str,
        admit: impl FnOnce(&Supervisor, &Value) -> Result<Value>,
    ) -> Result<BoardTurn> {
        if ticket.session != a.session || task.trim().is_empty() || super::secret_like(task) {
            return Err(invalid());
        }
        let s = self.with_board_item(a, &ticket.bot, operation, &ticket.item)?;
        let request = s.host.with_recovery(&format!("panel:{}", a.session), || {
            if ticket.show(&s.host)?["version"] != 0 {
                return Err(fault("item_changed"));
            }
            let actor = ipc::owner(&ticket.bot);
            let text = json!({"board_item":ticket.item,"task":task}).to_string();
            let request = ipc::chat::request(&s.host, a, &actor, operation, &text)?;
            match s.recovery_state(a, &actor, &request) {
                Err(e) if e.code == "turn_missing" => (),
                Err(e) => return Err(e),
                Ok(_) => return Err(fault("operation_conflict")),
            }
            let chats = s.host.chats(&ticket.bot, Audience::Owner);
            if chats
                .messages(&a.session)?
                .iter()
                .any(|m| m.id == operation || m.state != "terminal")
            {
                return Err(fault("session_busy"));
            }
            let card = Card {
                id: operation,
                text: &text,
                sender: "owner",
                ..Default::default()
            };
            if !chats.enqueue(&a.session, &card, false, false)?
                || chats.claim(&a.session, operation)?.is_none()
            {
                return Err(fault("session_busy"));
            }
            if let Err(error) = admit(&s, &request) {
                // Preserve the original operation whenever admission is uncertain.
                let refused = match s.recovery_state(a, &actor, &request) {
                    Ok(crate::RecoveryState::Refused(_)) => true,
                    Err(reason) => reason.code == "turn_missing",
                    _ => false,
                };
                if refused {
                    chats.finish(&a.session, operation, r#"{"panel_reply":null}"#)?;
                    return Err(error);
                }
            }
            Ok(request)
        })?;
        Ok(BoardTurn {
            supervisor: s,
            assignment: Some(ticket.clone()),
            request,
            calls: vec![],
        })
    }
}

impl BoardTurn {
    /// Only resume a durable intent that never reached dispatch. A missing
    /// acknowledgment must go through observation instead.
    pub fn resume_unsent(&mut self, a: &Attempt) -> Result<()> {
        let ticket = self.assignment.as_ref().ok_or_else(denied)?;
        let s = &self.supervisor;
        if !s.board.as_ref().is_some_and(|binding| binding.matches(a)) {
            return Err(denied());
        }
        s.host.with_recovery(&format!("panel:{}", a.session), || {
            let actor = ipc::owner(&ticket.bot);
            if !matches!(s.recovery_state(a, &actor, &self.request)?, crate::RecoveryState::Unsent)
                || ticket.show(&s.host)?["version"] != 0
            {
                return Err(fault("recovery_required"));
            }
            s.admit(a, &actor, &self.request)?;
            Ok(())
        })
    }

    /// Poll one callback at a time under the host's normal panel fence.
    /// Callers bound the overall deadline and can interleave separate bots.
    pub fn advance(&mut self, a: &Attempt) -> Result<Option<BoardCompletion>> {
        let ticket = self.assignment.as_ref().ok_or_else(denied)?;
        let s = &self.supervisor;
        if !s.board.as_ref().is_some_and(|binding| binding.matches(a)) {
            return Err(denied());
        }
        let op = self.request["operation_id"].as_str().ok_or_else(invalid)?;
        let finished = s.host.with_recovery(&format!("panel:{}", a.session), || {
            if let crate::RecoveryState::Refused(reason) =
                s.recovery_state(a, &ipc::owner(&ticket.bot), &self.request)?
            {
                s.host.chats(&ticket.bot, Audience::Owner).finish(
                    &a.session,
                    op,
                    r#"{"panel_reply":null}"#,
                )?;
                return Err(fault(reason));
            }
            let Some(raw) = ipc::chat::observe(&s.host, s, a, op)? else {
                if let Some(call) = s.poll_board(a)? {
                    self.calls.push(call);
                }
                return Ok(None);
            };
            let (key, _) = s.credentials(a)?;
            let admission = s.receipt_for_event(a, op, &key)?;
            if admission["status"] != "accepted" {
                return Err(fault("recovery_required"));
            }
            let reply =
                validate_calls(&ticket.item, &self.calls).and_then(|_| ipc::chat::reply(&raw));
            s.host.chats(&ticket.bot, Audience::Owner).finish(
                &a.session,
                op,
                &json!({"panel_reply":reply.as_ref().ok()}).to_string(),
            )?;
            reply?;
            Ok(Some((admission, super::sha256(raw.as_bytes()))))
        })?;
        let Some((admission, settlement_sha256)) = finished else {
            return Ok(None);
        };
        Ok(Some(BoardCompletion {
            assignment: self.assignment.take().ok_or_else(denied)?,
            admission,
            settlement_sha256,
            calls: std::mem::take(&mut self.calls),
        }))
    }
}

fn validate_calls(item: &str, calls: &[BoardObservation]) -> Result<()> {
    let mut ids = HashSet::new();
    let mut actions = ["item.show", "item.comment", "item.done"].into_iter();
    let mut denied_peer = false;
    for (index, c) in calls.iter().enumerate() {
        if c.sequence != index as u64 + 1 || c.call_id.is_empty() || !ids.insert(&c.call_id) {
            return Err(fault("recovery_required"));
        }
        if c.item_id == item {
            if c.error.is_some() || actions.next() != Some(c.action.as_str()) {
                return Err(fault("recovery_required"));
            }
        } else if !denied_peer && c.action == "item.show" && c.error == Some("item_missing") {
            denied_peer = true;
        } else {
            return Err(fault("recovery_required"));
        }
    }
    if actions.next().is_some() {
        return Err(fault("recovery_required"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn failed_callbacks_cannot_be_hidden_by_later_success() {
        let mut calls = Vec::new();
        for (i, action) in ["item.show", "item.comment", "item.done"]
            .iter()
            .enumerate()
        {
            calls.push(BoardObservation {
                call_id: i.to_string(),
                sequence: i as u64 + 1,
                item_id: "mine".into(),
                action: action.to_string(),
                error: None,
            });
        }
        assert!(validate_calls("mine", &calls).is_ok());
        calls[1].error = Some("item_missing");
        assert!(validate_calls("mine", &calls).is_err());
        calls[1].error = None;
        calls[1].call_id = "0".into();
        assert!(validate_calls("mine", &calls).is_err());
        calls[1].call_id = "1".into();
        calls[2].sequence = 4;
        assert!(validate_calls("mine", &calls).is_err());
    }
}
