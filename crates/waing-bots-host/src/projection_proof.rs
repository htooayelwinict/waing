//! Complete proof at the last publication write and the ACK send decision.
use super::*;

pub(super) enum Boundary {
    Commit,
    Ack,
}

impl Supervisor {
    // Publication and ACK use exactly the same complete, uncached evidence.
    // The ACK snapshot is released before writing any bytes to the socket.
    pub(super) fn verify_publication(
        &self,
        db: &rusqlite::Connection,
        fence: &OwnerFence<'_>,
        end: i64,
        snapshot: &Snapshot,
        boundary: Boundary,
        budget: &ReadBudget,
    ) -> Result<()> {
        budget.check()?;
        let a = fence.attempt;
        let current:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=? AND generation=? AND epoch=?
            AND owner=? AND secret=? AND cursor=? AND implementation=? AND pid=? AND starting=0)",
            params![a.session,a.generation,a.epoch,self.host.instance,fence.key,end,self.implementation(),fence.pid],|r|r.get(0)).map_err(storage)?;
        if !current {
            return Err(fault("fenced"));
        }
        let state = &snapshot.state;
        if state["cursor"] != end {
            return Err(invalid());
        }
        // Re-read the database even on the same connection. Only the projection
        // may spend its prior charge, never admissions, staging or other work.
        let credit = if matches!(boundary, Boundary::Ack) {
            budget.published_projection.take()
        } else {
            0
        };
        let limit = budget.remaining.get().checked_add(credit).ok_or_else(invalid)?;
        let scan = ReadBudget::new(limit, budget.deadline);
        let projection = Self::scan_projection(
            db, a, &fence.key, end, Projection::default(), PrefixRead::Proof(&scan), None,
        )?;
        let bytes = limit - scan.remaining.get();
        budget.charge(bytes.saturating_sub(credit))?;
        if state["projection_hash"] != projection {
            return Err(invalid());
        }
        let revision = state["revision"].as_i64().ok_or_else(invalid)?;
        let (last, history) = Self::scan_admissions(
            db,
            a,
            &fence.key,
            revision,
            (0, 0, String::new()),
            Some(budget),
        )?;
        if last > end || state["admission_hash"] != history {
            return Err(invalid());
        }
        let publishing = matches!(boundary, Boundary::Commit);
        Self::verify_unadmitted(db, a, boundary, budget)?;
        if publishing {
            budget.published_projection.set(bytes);
        }
        budget.check()
    }

    pub(crate) fn verify_ack(
        &self,
        a: &Attempt,
        key: [u8; 32],
        pid: u32,
        cursor: i64,
        snapshot: &Snapshot,
        budget: &ReadBudget,
    ) -> Result<()> {
        let mut db = self.host.connection()?;
        let tx = db.transaction().map_err(storage)?;
        let fence = OwnerFence {
            attempt: a,
            key,
            pid,
            cursor,
        };
        self.verify_publication(&tx, &fence, cursor, snapshot, Boundary::Ack, budget)?;
        tx.commit().map_err(storage)
    }

    // Receipt-less rows are not part of the runner's admission hash. Refusals
    // may survive ACK, but queued work must first pass reconcile_intents.
    fn verify_unadmitted(
        db: &rusqlite::Connection,
        a: &Attempt,
        boundary: Boundary,
        budget: &ReadBudget,
    ) -> Result<()> {
        let mut query = db
            .prepare(
                "SELECT op,digest,body,proof,refusal,dispatched,dispatch_nonce FROM engine_intents
             WHERE session=? AND generation=? AND receipt IS NULL",
            )
            .map_err(storage)?;
        let mut rows = query
            .query(params![a.session, a.generation])
            .map_err(storage)?;
        let mut pending = 0;
        while let Some(row) = rows.next().map_err(storage)? {
            budget.charge_row(row)?;
            let op: String = row.get(0).map_err(|_| invalid())?;
            let digest: String = row.get(1).map_err(|_| invalid())?;
            let raw: String = row.get(2).map_err(|_| invalid())?;
            let proof: Option<String> = row.get(3).map_err(|_| invalid())?;
            let refusal: Option<String> = row.get(4).map_err(|_| invalid())?;
            let dispatched: i64 = row.get(5).map_err(|_| invalid())?;
            let nonce: Option<String> = row.get(6).map_err(|_| invalid())?;
            if proof.is_some()
                || !matches!(dispatched, 0 | 1)
                || (dispatched == 1 && nonce.is_none())
            {
                return Err(invalid());
            }
            if let Some(reason) = refusal {
                if dispatched != 0 || reason.is_empty() || nonce.is_none() {
                    return Err(invalid());
                }
            } else {
                pending += 1;
                if matches!(boundary, Boundary::Ack) || pending > 33 {
                    return Err(invalid());
                }
            }
            Self::intent_body(a, &op, &digest, &raw)?;
        }
        Ok(())
    }

    pub(crate) fn intent_body(
        a: &Attempt,
        op: &str,
        digest: &str,
        raw: &str,
    ) -> Result<serde_json::Value> {
        use sha2::{Digest, Sha256};
        let body: serde_json::Value = serde_json::from_str(raw).map_err(|_| invalid())?;
        let record = json!({"session":a.session,"actor":body["actor"],"request":body["request"]});
        if body["method"] != "admit"
            || body["request"]["operation_id"] != op
            || format!("{:x}", Sha256::digest(waing_bots_wire::canonical(&record))) != digest
        {
            return Err(invalid());
        }
        Ok(body)
    }
}
