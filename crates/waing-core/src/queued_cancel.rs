//! Durable queued-turn controls for the private Bots adapter.
use super::*;

#[derive(Debug, PartialEq, Eq)]
pub enum CancelRefusal {
    Missing,
    Active,
    Denied,
    Conflict,
    Unavailable,
}

impl Handle {
    /// The control is its own admission. Resolve targets and settle the
    /// entire turn at one checkpoint, without claiming an executor.
    pub fn cancel_queued(
        &self,
        epoch: u64,
        id: OperationId,
        context: Value,
    ) -> Result<Receipt, CancelRefusal> {
        use CancelRefusal::*;
        let mut db = self.owner.lock().map_err(|_| Unavailable)?;
        db.authorize().map_err(|_| Denied)?;
        let req = &context["request"];
        let turn = req["turn_id"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or(Denied)?;
        if context["session"] != self.key.id.as_str()
            || !context["actor"].is_object()
            || req["generation"] != self.key.generation
            || req["method"] != "cancel"
            || req["operation_id"] != id.as_str()
            || req["target"] != context["actor"]["bot"]
        {
            return Err(Denied);
        }
        let policy = db.policy;
        let digest: [u8; 32] = Sha256::digest(
            encoded(&(&db.principal, policy, &self.key, &sorted(&context))).map_err(|_| Denied)?,
        )
        .into();
        let t = db.timeline(&self.key).map_err(|_| Unavailable)?;
        if t.epoch != epoch {
            return Err(Unavailable);
        }
        if let Some(previous) = t.operations.get(&id) {
            return if previous.digest == digest {
                Ok(previous.receipt.clone())
            } else {
                Err(Conflict)
            };
        }
        t.active().map_err(|_| Unavailable)?;
        let mut targets = Vec::new();
        for (other, op) in &t.operations {
            if matches!(op.state, OperationState::Terminal { .. }) {
                continue;
            }
            let Some(binding) = &op.context else { continue };
            if binding["request"]["turn_id"] != turn {
                continue;
            }
            if binding["actor"] != context["actor"]
                || binding["session"] != context["session"]
                || op.admitted_policy != Some(policy)
            {
                return Err(Denied);
            }
            if !matches!(&op.state,OperationState::Admitted(r) if r==&op.receipt && &r.operation==other)
                || op.cancel.is_some()
            {
                return Err(Active);
            }
            targets.push((op.receipt.cursor, other.clone()));
        }
        if targets.is_empty() {
            return Err(Missing);
        }
        targets.sort();
        let mut candidate = t.clone();
        let receipt = candidate
            .append(&id, EventKind::Accepted, String::new())
            .map_err(|_| Unavailable)?;
        candidate.operations.insert(
            id.clone(),
            Operation {
                abort: None,
                context: Some(context),
                admitted_policy: Some(policy),
                digest,
                receipt: receipt.clone(),
                state: OperationState::Admitted(receipt.clone()),
                cancel: None,
            },
        );
        for target in targets
            .into_iter()
            .map(|(_, id)| id)
            .chain(std::iter::once(id))
        {
            let result = "cancelled".to_owned();
            let cursor = candidate
                .append(&target, EventKind::Settled, result.clone())
                .map_err(|_| Unavailable)?
                .cursor;
            candidate.reject_pending(Some(&target));
            candidate
                .operations
                .get_mut(&target)
                .ok_or(Unavailable)?
                .state = OperationState::Terminal { result, cursor };
        }
        *t = candidate;
        db.persist().map_err(|_| Unavailable)?;
        Ok(receipt)
    }
}
