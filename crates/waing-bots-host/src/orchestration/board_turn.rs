//! One explicit owner assignment on an authenticated native turn.
//! The model supplies neither the principal nor the operation identity.
use super::{CardCall, Request, Result, Supervisor, Value, denied, fault, json};
use crate::{ipc, supervisor::Attempt};

#[cfg(test)]
thread_local! { pub(crate) static DROP_COMMENT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) }; }

pub(crate) struct Binding {
    session: String,
    generation: i64,
    epoch: i64,
    bot: String,
    operation: String,
    item: String,
}

impl Binding {
    pub(super) fn matches(&self, a: &Attempt) -> bool {
        a.session == self.session && a.generation == self.generation && a.epoch == self.epoch
    }

    pub(crate) fn verify(
        &self,
        t: &rusqlite::Transaction<'_>,
        call: &CardCall<'_>,
        admitted: &Value,
    ) -> Result<()> {
        if !self.matches(call.attempt)
            || call.actor.bot != self.bot
            || call.operation != self.operation
            || !waing_bots_wire::orchestration::board_assignment(&json!(call.actor), admitted, &self.item)
        {
            return Err(denied());
        }
        let actor = super::Actor {
            bot: self.bot.clone(),
            session: self.session.clone(),
            owner: false,
        };
        super::board::require_assignment(t, &actor, &self.item)
    }

    pub(crate) fn permits(&self, request: &Value) -> bool {
        request["itemId"] == self.item
            && matches!(
                request["action"].as_str(),
                Some("item.show" | "item.comment" | "item.done")
            )
    }

    pub(crate) fn selection(&self, a: &Attempt, body: &Value) -> Result<Option<&str>> {
        match body["method"].as_str() {
            Some("admit") if body["request"]["method"] != "cancel" => {
                let req = &body["request"];
                if !self.matches(a)
                    || req["operation_id"] != self.operation
                    || req["target"] != self.bot
                    || req["generation"] != self.generation
                    || !waing_bots_wire::orchestration::board_assignment(&body["actor"], req, &self.item)
                {
                    return Err(denied());
                }
                Ok(Some(&self.item))
            }
            Some("board_poll" | "board_answer")
                if !self.matches(a) || body["operation_id"] != self.operation =>
            {
                Err(denied())
            }
            _ => Ok(None),
        }
    }
}

/// Acknowledged callback metadata for a trusted host application.
#[derive(Debug)]
pub struct BoardObservation {
    pub call_id: String,
    pub action: String,
    pub item_id: String,
    pub sequence: u64,
    pub error: Option<&'static str>,
}

impl Supervisor {
    /// Opt in after launching or attaching an owner chat, before submitting
    /// the claimed card. Its text must be JSON with exactly `board_item` and
    /// `task`. The same text is used as the signed submit payload.
    pub fn with_board_item(
        mut self,
        a: &Attempt,
        bot: &str,
        operation: &str,
        item: &str,
    ) -> Result<Self> {
        if self.board.is_some()
            || !self.can_bind_board()
            || [bot, operation, item].iter().any(|id| {
                id.len() != 32
                    || !id
                        .bytes()
                        .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            })
        {
            return Err(denied());
        }
        self.credentials(a)?;
        self.host.check_bot_start(bot)?;
        let actor = super::Actor {
            bot: bot.into(),
            session: a.session.clone(),
            owner: false,
        };
        self.host
            .lifecycle(|t| super::board::require_assignment(t, &actor, item))?;
        self.board = Some(Binding {
            session: a.session.clone(),
            generation: a.generation,
            epoch: a.epoch,
            bot: bot.into(),
            operation: operation.into(),
            item: item.into(),
        });
        Ok(self)
    }

    /// Service at most one pending call between reconciliation and settlement.
    /// While the runner still awaits an answer, the same provider call ID
    /// reuses its write receipt. After a timeout or missing acknowledgement,
    /// reconcile the signed turn and item history before further action.
    pub fn poll_board(&self, a: &Attempt) -> Result<Option<BoardObservation>> {
        let binding = self
            .board
            .as_ref()
            .filter(|b| b.matches(a))
            .ok_or_else(denied)?;
        let op = &binding.operation;
        let (reply, _, _) = self.bounded_exchange(
            a,
            json!({"method":"board_poll","operation_id":op}),
            None,
            None,
        )?;
        let malformed = || fault("recovery_required");
        let pending = reply.get("callback").ok_or_else(malformed)?;
        if reply.as_object().is_none_or(|m| m.len() != 1) {
            return Err(malformed());
        }
        if pending.is_null() {
            return Ok(None);
        }
        if pending.as_object().is_none_or(|m| m.len() != 4) || pending["operation_id"] != *op {
            return Err(malformed());
        }
        let sequence = pending["sequence"]
            .as_u64()
            .filter(|v| *v > 0)
            .ok_or_else(malformed)?;
        let actor = ipc::owner(&binding.bot);
        let call_id = pending["call_id"].as_str().ok_or_else(malformed)?;
        let call = CardCall {
            actor: &actor,
            attempt: a,
            operation: op,
            call_id,
        };
        let request = Request::parse(&pending["request"])?;
        let input = request.value();
        let action = input["action"].as_str().ok_or_else(malformed)?;
        let item = input["itemId"].as_str().ok_or_else(malformed)?;
        if !matches!(action, "item.show" | "item.comment" | "item.done") {
            return Err(denied());
        }
        let outcome = if item != binding.item {
            // Even another item on this bot's own board is outside the grant.
            if action != "item.show" {
                return Err(denied());
            }
            self.with_card_turn(&call, |_| Err(fault("item_missing")))
        } else {
            self.orchestration(&call, &request)
        };
        let (result, error) = match outcome {
            Ok(data) => (json!({"data":data}), None),
            Err(e)
                if matches!(
                    e.code,
                    "item_missing"
                        | "item_changed"
                        | "item_closed"
                        | "invalid_request"
                        | "item_has_open_work"
                        | "frame_too_large"
                        | "operation_conflict"
                ) =>
            {
                (json!({"error":e.code}), Some(e.code))
            }
            Err(e) => return Err(e),
        };
        #[cfg(test)]
        if action == "item.comment" && DROP_COMMENT.replace(false) {
            return Ok(None);
        }
        self.with_card_turn(&call, |_| Ok(()))?;
        let answer = json!({"method":"board_answer","operation_id":op,"sequence":sequence,
            "call_id":call_id,"result":result});
        let (ack, _, _) = self.bounded_exchange(a, answer, None, None)?;
        if ack != json!({"accepted":true}) {
            return Err(malformed());
        }
        Ok(Some(BoardObservation {
            call_id: call_id.into(),
            action: action.into(),
            item_id: item.into(),
            sequence,
            error,
        }))
    }
}
