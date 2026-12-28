//! Project only contiguous engine events. Acknowledge after the commit.
use crate::{
    Result, fault,
    supervisor::{Attempt, Outcome, Supervisor, storage},
};
use waing_bots_wire::engine::Snapshot;
use rusqlite::params;
use serde_json::json;
#[cfg(test)]
thread_local! { static VERIFIED_ROWS:std::cell::Cell<usize>=const{std::cell::Cell::new(0)}; }
/// Last durable observation. A missing response never grants permission to retry.
/// Tool previews are derived from the signed terminal value, which remains intact.
#[derive(Debug, PartialEq, Eq)]
pub enum RecoveryState {
    Unsent,
    Uncertain,
    Refused(&'static str),
    Accepted,
    Running,
    CancelRequested,
    Cancelled,
    Settled { tools: Vec<ToolOutput> },
}

#[derive(PartialEq, Eq)]
pub struct ToolOutput {
    pub head: String,
    pub byte_length: usize,
    pub digest: String,
    pub truncated: bool,
}

impl std::fmt::Debug for ToolOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolOutput")
            .field("byte_length", &self.byte_length)
            .field("truncated", &self.truncated)
            .finish_non_exhaustive()
    }
}

impl ToolOutput {
    /// Orca's capToolOutputPayload. Count the omission marker in the byte limit.
    pub fn finished(text: &str) -> Self {
        use sha2::{Digest, Sha256};
        const LIMIT: usize = 64 * 1024;
        let byte_length = text.len();
        let truncated = byte_length > LIMIT;
        let head = if truncated {
            let marker =
                format!("\n… output truncated when saved, {byte_length} bytes in total …\n");
            let half = (LIMIT - marker.len()) / 2;
            let start = &text[..text.floor_char_boundary(half)];
            let end = &text[text.ceil_char_boundary(byte_length - half)..];
            format!("{start}{marker}{end}")
        } else {
            text.to_owned()
        };
        Self {
            head,
            byte_length,
            digest: format!("{:x}", Sha256::digest(text)),
            truncated,
        }
    }
}

impl RecoveryState {
    fn settled(result: &str) -> Self {
        // Native cancel_queued settles both the target and its control with this value.
        if result == "cancelled" {
            return Self::Cancelled;
        }
        // Legacy terminal values may be opaque. Only an SDK toolResult is a tool output.
        let mut tools = Vec::new();
        if let Ok(mut trace) = serde_json::from_str::<serde_json::Value>(result) {
            if trace["cancelled"] == true {
                return Self::Cancelled;
            }
            if let Some(messages) = trace.get_mut("transcript").and_then(|v| v.as_array_mut()) {
                for message in messages.iter_mut().filter(|m| m["role"] == "toolResult") {
                    if let Ok(m) = serde_json::from_value::<waing_core::Message>(message.take()) {
                        tools.push(ToolOutput::finished(&m.text()));
                    }
                }
            }
        }
        Self::Settled { tools }
    }
}

/// The same ordered tuple is hashed by the engine, live host, converter and seal.
#[derive(Default)]
pub(crate) struct Projection {
    pub cursor: i64,
    pub hash: String,
}

impl Projection {
    pub fn append(
        &mut self,
        number: i64,
        op: &str,
        kind: &str,
        digest: &str,
        result: Option<&str>,
    ) -> bool {
        if self.cursor.checked_add(1) != Some(number)
            || !matches!(
                (kind, result),
                ("settled", Some(_))
                    | ("cancelled", Some("cancelled"))
                    | ("accepted" | "running" | "cancel_requested", None)
            )
        {
            return false;
        }
        self.hash = crate::supervisor::extend_history(
            &self.hash,
            json!([number, op, kind, digest, result]),
        );
        self.cursor = number;
        true
    }
}

fn projection_record(
    a: &Attempt,
    cursor: i64,
    op: &str,
    kind: &str,
    receipt: &serde_json::Value,
    result: Option<&str>,
) -> Result<serde_json::Value> {
    match (kind, result) {
        ("settled", Some(_)) | ("cancelled", Some("cancelled")) => Ok(json!([
            a.session,
            a.generation,
            cursor,
            op,
            kind,
            receipt,
            result
        ])),
        ("accepted" | "running" | "cancel_requested", None) => {
            Ok(json!([a.session, a.generation, cursor, op, kind, receipt]))
        }
        _ => Err(fault("recovery_required")),
    }
}

#[derive(PartialEq)]
struct Legacy {
    number: i64,
    op: String,
    kind: String,
    receipt: serde_json::Value,
    proof: String,
}

fn invalid() -> waing_bots_wire::Fault {
    fault("recovery_required")
}

struct Entry {
    number: i64,
    op: String,
    kind: String,
    receipt: serde_json::Value,
    result: Option<String>,
}
#[derive(Default)]
struct Conversion {
    original: Vec<Legacy>,
    results: Vec<String>,
}

type Recovered<'a> = std::collections::HashMap<&'a str, &'a serde_json::Value>;
enum PrefixRead<'a> {
    Current,
    Proof(&'a ReadBudget),
    Collect(&'a mut Vec<Legacy>, &'a mut ReadBudget),
    Merged(&'a Conversion),
}

struct CandidateSnapshot {
    conversion: Conversion,
    start: i64,
    prefix: String,
    rows: Vec<Entry>,
}
struct VerifiedSnapshot {
    candidate: CandidateSnapshot,
    end: Projection,
}
struct OwnerFence<'a> {
    pid: u32,
    attempt: &'a Attempt,
    cursor: i64,
    key: [u8; 32],
}

fn verify_snapshot(snapshot: &Snapshot, candidate: CandidateSnapshot) -> Result<VerifiedSnapshot> {
    let mut end = Projection {
        cursor: candidate.start,
        hash: candidate.prefix.clone(),
    };
    for row in &candidate.rows {
        let digest = row.receipt["digest"].as_str().ok_or_else(invalid)?;
        if !end.append(
            row.number,
            &row.op,
            &row.kind,
            digest,
            row.result.as_deref(),
        ) {
            return Err(invalid());
        }
    }
    if snapshot.state["cursor"] != end.cursor || snapshot.state["projection_hash"] != end.hash {
        return Err(invalid());
    }
    Ok(VerifiedSnapshot { candidate, end })
}

pub(crate) struct ReadBudget {
    remaining: std::cell::Cell<usize>,
    // Only the ACK for this reconciliation may reuse a verified projection's
    // byte allowance. It must still read and authenticate every row.
    published_projection: std::cell::Cell<usize>,
    advanced: bool,
    retried: bool,
    pub(crate) deadline: std::time::Instant,
}
impl ReadBudget {
    fn new(remaining: usize, deadline: std::time::Instant) -> Self {
        Self {
            remaining: remaining.into(),
            published_projection: 0.into(),
            advanced: false,
            retried: false,
            deadline,
        }
    }

    // Only authenticated growth during staging permits another read. A changed
    // identity, a regressing history or a contradiction still fails closed.
    pub(crate) fn require_snapshot(
        &mut self,
        expected: &serde_json::Value,
        observed: &serde_json::Value,
    ) -> Result<()> {
        self.advanced = false;
        if expected == observed {
            return Ok(());
        }
        let cursor = expected["cursor"].as_i64().ok_or_else(invalid)?;
        let end = observed["cursor"].as_i64().ok_or_else(invalid)?;
        let revision = expected["revision"].as_i64().ok_or_else(invalid)?;
        let next = observed["revision"].as_i64().ok_or_else(invalid)?;
        if cursor >= 0 && end > cursor && revision >= 0 && next >= revision {
            let mut updated = expected.clone();
            updated["cursor"] = observed["cursor"].clone();
            updated["projection_hash"] = observed["projection_hash"].clone();
            if next > revision {
                updated["revision"] = observed["revision"].clone();
                updated["admission_hash"] = observed["admission_hash"].clone();
            }
            self.advanced = updated == *observed;
        }
        Err(invalid())
    }

    pub(crate) fn check(&self) -> Result<()> {
        if std::time::Instant::now() >= self.deadline {
            return Err(fault("recovery_timeout"));
        }
        Ok(())
    }
    pub(crate) fn charge(&self, bytes: usize) -> Result<()> {
        self.check()?;
        self.remaining.set(
            self.remaining
                .get()
                .checked_sub(bytes)
                .ok_or_else(|| fault("recovery_capacity"))?,
        );
        Ok(())
    }

    // Charge stored values before allocating strings or parsing JSON. The
    // publication transaction and final read share one recovery allowance.
    pub(crate) fn charge_row(&self, row: &rusqlite::Row<'_>) -> Result<()> {
        use rusqlite::types::ValueRef;
        for column in 0..row.as_ref().column_count() {
            self.charge(match row.get_ref(column).map_err(storage)? {
                ValueRef::Text(v) | ValueRef::Blob(v) => v.len(),
                ValueRef::Integer(_) | ValueRef::Real(_) => 8,
                ValueRef::Null => 1,
            })?;
        }
        Ok(())
    }
}
#[path = "projection_proof.rs"]
mod projection_proof;
use projection_proof::Boundary;

impl Supervisor {
    fn recovery_budget(&self) -> Result<ReadBudget> {
        let (remaining, timeout) = *self.host.recovery_limits.lock().map_err(storage)?;
        let deadline = std::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| fault("recovery_timeout"))?;
        let budget = ReadBudget::new(remaining, deadline);
        budget.check()?;
        Ok(budget)
    }

    fn stage_result(&self) -> Result<std::fs::File> {
        use std::os::unix::fs::PermissionsExt;

        // The installed host clears its environment and may have no writable
        // system temp directory. Keep unpublished bytes in the pinned profile.
        let staged =
            tempfile::tempfile_in(crate::ipc::short_path(&self.host.directory)?).map_err(storage)?;
        // Linux O_TMPFILE can inherit group and other read bits from the
        // creation mask. Restrict the descriptor before writing any results.
        staged
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(storage)?;
        Ok(staged)
    }

    fn read_result(
        &self,
        a: &Attempt,
        cursor: i64,
        snapshot: &Snapshot,
        budget: &mut ReadBudget,
        (op, position, receipt): (&str, i64, &serde_json::Value),
    ) -> Result<String> {
        use waing_bots_wire::engine::ResultChunk;
        use sha2::{Digest, Sha256};
        use std::io::{Read, Seek, Write};
        let id = snapshot.result_id(
            op,
            position,
            receipt["digest"].as_str().ok_or_else(invalid)?,
        );
        let mut staged = self.stage_result()?;
        let mut offset = 0usize;
        let mut hash = Sha256::new();
        let mut expected = None;
        loop {
            budget.check()?;
            let (body, state) = self.recovery_read(
                budget,
                a,
                cursor,
                json!({"method":"settlement","operation_id":op,
                "position":position,"snapshot":id,"offset":offset}),
            )?;
            budget.require_snapshot(&snapshot.state, &state.state)?;
            #[cfg(test)]
            let body = crate::recovery_cuts::chunk(body, offset);
            let part: ResultChunk = serde_json::from_value(body).map_err(|_| invalid())?;
            let next = offset.checked_add(part.data.len()).ok_or_else(invalid)?;
            if part.total > budget.remaining.get() {
                return Err(fault("recovery_capacity"));
            }
            if part.snapshot != id
                || part.offset != offset
                || next > part.total
                || part.data.len() > 128 * 1024
                || part.last != (next == part.total)
                || (part.data.is_empty() && part.total != 0)
                || expected.get_or_insert_with(|| (part.total, part.sha256.clone()))
                    != &(part.total, part.sha256.clone())
            {
                return Err(invalid());
            }
            staged.write_all(part.data.as_bytes()).map_err(storage)?;
            hash.update(part.data.as_bytes());
            offset = next;
            if part.last {
                if format!("{:x}", hash.finalize()) != part.sha256 {
                    return Err(invalid());
                }
                break;
            }
        }
        budget.charge(offset)?;
        staged.rewind().map_err(storage)?;
        let mut value = String::with_capacity(offset);
        if staged.read_to_string(&mut value).map_err(storage)? != offset {
            return Err(invalid());
        }
        Ok(value)
    }

    // Lookup is evidence, never permission to install an unrelated receipt.
    // A missing local record must pass the same complete publication as reconnect.
    pub(crate) fn verify_lookup(
        &self,
        a: &Attempt,
        op: &str,
        saved: &serde_json::Value,
        snapshot: &Snapshot,
    ) -> Result<()> {
        if saved["operation_id"] != op || saved["status"] != "accepted" {
            return Err(invalid());
        }
        let (key, cursor) = self.credentials(a)?;
        let present:bool=self.host.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND op=? AND receipt IS NOT NULL)",
            params![a.session,a.generation,op],|r|r.get(0)).map_err(storage)?;
        if snapshot.state["read_only"] == true {
            // An interrupted engine only answers settled lookups. Its signed
            // projection was checked at attach and must cover this receipt.
            if !present
                || saved["cursor"].as_i64().is_none_or(|n| n > cursor)
                || snapshot.state["projection_hash"] != self.check_prefix(a, cursor)?
            {
                return Err(invalid());
            }
        } else if present {
            // Check the entire signed history without publishing unrelated gaps.
            self.stage_admissions(
                a,
                &snapshot.state,
                &key,
                cursor,
                &mut self.recovery_budget()?,
            )?;
        } else {
            self.recover_snapshot(a, &mut self.recovery_budget()?)?;
        }
        if self.receipt_for_event(a, op, &key)? != *saved {
            return Err(invalid());
        }
        Ok(())
    }

    pub(crate) fn receipt_for_event(
        &self,
        a: &Attempt,
        op: &str,
        key: &[u8; 32],
    ) -> Result<serde_json::Value> {
        let (raw,tag,digest):(String,String,String)=self.host.connection()?.query_row(
            "SELECT receipt,proof,digest FROM engine_intents WHERE session=? AND generation=? AND op=?",
            params![a.session,a.generation,op],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(|_|invalid())?;
        let receipt: serde_json::Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
        if receipt["operation_id"] != op
            || receipt["digest"] != digest
            || !waing_bots_wire::engine::verify(
                key,
                "admission",
                &json!([a.session, a.generation, receipt]),
                &tag,
            )
        {
            return Err(invalid());
        }
        Ok(receipt)
    }

    fn publish(
        &self,
        page: VerifiedSnapshot,
        fence: OwnerFence<'_>,
        snapshot: &Snapshot,
        missing: Vec<serde_json::Value>,
        budget: &ReadBudget,
    ) -> Result<i64> {
        let a = fence.attempt;
        let mut db = self.host.connection()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        // Only this session participates. The transaction verifies its signed
        // prefix and complete admission chain, then fences the cursor update.
        if page.candidate.start != fence.cursor {
            return Err(invalid());
        }
        budget.check()?;
        // Install verified gaps inside the private transaction so both proof
        // checks below read exactly the receipts used while staging.
        self.install_admissions(&tx, a, &fence.key, &snapshot.state, missing)?;
        let conversion = &page.candidate.conversion;
        if !conversion.original.is_empty() {
            let merged = Self::scan_projection(
                &tx,
                a,
                &fence.key,
                fence.cursor,
                Projection::default(),
                PrefixRead::Merged(conversion),
                None,
            )?;
            if merged != page.candidate.prefix {
                return Err(invalid());
            }
        }
        if !conversion.original.is_empty() {
            Self::apply_conversion(&tx, &fence, conversion)?;
        }
        if Self::read_projection(&tx, a, &fence.key, fence.cursor, Projection::default())?
            != page.candidate.prefix
        {
            return Err(invalid());
        }
        for row in page.candidate.rows {
            let record = projection_record(
                a,
                row.number,
                &row.op,
                &row.kind,
                &row.receipt,
                row.result.as_deref(),
            )?;
            let proof = waing_bots_wire::engine::sign(&fence.key, "projection", &record);
            tx.execute(
                "INSERT INTO engine_events VALUES(?,?,?,?,?,?,?)",
                params![
                    a.session,
                    row.number,
                    row.op,
                    row.kind,
                    a.generation,
                    proof,
                    row.result
                ],
            )
            .map_err(storage)?;
        }
        if tx.execute("UPDATE engine_attempts SET cursor=? WHERE session=? AND epoch=? AND cursor=? AND generation=? AND owner=? AND secret=?",
            params![page.end.cursor,a.session,a.epoch,fence.cursor,a.generation,self.host.instance,fence.key]).map_err(storage)?!=1{return Err(fault("fenced"));}
        self.verify_publication(
            &tx,
            &fence,
            page.end.cursor,
            snapshot,
            Boundary::Commit,
            budget,
        )?;
        budget.check()?;
        #[cfg(test)]
        crate::recovery_cuts::at("before_commit");
        tx.commit().map_err(storage)?;
        #[cfg(test)]
        crate::recovery_cuts::at("after_commit");
        drop(db);
        self.clear_history(a)?;
        if self.check_prefix(a, page.end.cursor)? != page.end.hash {
            return Err(invalid());
        }
        Ok(page.end.cursor)
    }

    fn reconcile_intents(&self, a: &Attempt, budget: &ReadBudget) -> Result<()> {
        // Resolve dispatched intents before attempting any offline queue entry.
        // Each success or durable refusal removes one row from this bounded set.
        for processed in 0..=33 {
            budget.check()?;
            let row = {
                let db = self.host.connection()?;
                use rusqlite::OptionalExtension;
                db.query_row("SELECT rowid,op,digest,body FROM engine_intents WHERE session=? AND generation=? AND receipt IS NULL AND refusal IS NULL ORDER BY dispatched DESC,rowid LIMIT 1",
                params![a.session,a.generation],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?))).optional().map_err(storage)?
            };
            let Some((id, op, digest, raw)) = row else {
                return Ok(());
            };
            if processed == 33 {
                return Err(fault("recovery_required"));
            }
            let body = Self::intent_body(a, &op, &digest, &raw)?;
            if let Err(error) = self.finish_intent(a, &op, &digest, body, None, Some(budget)) {
                let refused:bool=self.host.connection()?.query_row(
                    "SELECT EXISTS(SELECT 1 FROM engine_intents WHERE rowid=? AND refusal=? AND dispatched=0)",
                    params![id,error.code],|r|r.get(0)).map_err(storage)?;
                if !refused {
                    return Err(error);
                }
            }
        }
        Err(fault("recovery_required"))
    }
    pub(crate) fn check_prefix(&self, a: &Attempt, cursor: i64) -> Result<String> {
        let (key, _) = self.credentials(a)?;
        let db = self.host.connection()?;
        // This connection only appends signed rows. Any external commit
        // invalidates cached prefixes, including edits to joined receipts.
        let version: i64 = db
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(storage)?;
        let mut prefixes = self.prefixes.lock().map_err(storage)?;
        let (seen, history) = prefixes
            .get(&a.session)
            .filter(|p| p.version == version && p.generation == a.generation)
            .map_or((0, String::new()), |p| (p.cursor, p.history.clone()));
        let history = Self::read_projection(
            &db,
            a,
            &key,
            cursor,
            Projection {
                cursor: seen,
                hash: history,
            },
        )?;
        prefixes.insert(
            a.session.clone(),
            crate::supervisor::VerifiedPrefix {
                generation: a.generation,
                version,
                cursor,
                history: history.clone(),
            },
        );
        Ok(history)
    }
    pub(crate) fn read_projection(
        db: &rusqlite::Connection,
        a: &Attempt,
        key: &[u8; 32],
        cursor: i64,
        projection: Projection,
    ) -> Result<String> {
        Self::scan_projection(db, a, key, cursor, projection, PrefixRead::Current, None)
    }

    fn scan_projection(
        db: &rusqlite::Connection,
        a: &Attempt,
        key: &[u8; 32],
        cursor: i64,
        mut projection: Projection,
        mut mode: PrefixRead<'_>,
        recovered: Option<&Recovered<'_>>,
    ) -> Result<String> {
        let mut index = 0;
        const EVENTS: &str =
            "SELECT e.cursor,e.op,e.kind,e.proof,i.receipt,i.digest,e.result,i.proof
            FROM engine_events e LEFT JOIN engine_intents i
              ON i.session=e.session AND i.generation=e.generation AND i.op=e.op
            WHERE e.session=? AND e.generation=?";
        // Only an incremental cache hit may skip rows. Even an empty complete
        // projection must inspect NULL, negative and zero cursors.
        let suffix = projection.cursor > 0 && matches!(mode, PrefixRead::Current);
        let range = if suffix { " AND e.cursor>?" } else { "" };
        let mut query = db
            .prepare(&format!("{EVENTS}{range} ORDER BY e.cursor"))
            .map_err(storage)?;
        let mut rows = if suffix {
            query.query(params![a.session, a.generation, projection.cursor])
        } else {
            query.query(params![a.session, a.generation])
        }
        .map_err(storage)?;

        while let Some(row) = rows.next().map_err(storage)? {
            #[cfg(test)]
            VERIFIED_ROWS.set(VERIFIED_ROWS.get() + 1);

            if let PrefixRead::Proof(budget) = mode {
                budget.charge_row(row)?;
            }
            let number: i64 = row.get(0).map_err(|_| invalid())?;
            if projection.cursor.checked_add(1) != Some(number) || number > cursor {
                return Err(invalid());
            }
            let op: String = row.get(1).map_err(storage)?;
            let kind: String = row.get(2).map_err(storage)?;
            let proof: String = row.get(3).map_err(storage)?;
            let result: Option<String> = row.get(6).map_err(|_| invalid())?;
            let raw: Option<String> = row.get(4).map_err(|_| invalid())?;
            let staged = recovered.and_then(|map| map.get(op.as_str()).copied());
            let receipt: serde_json::Value = match raw.as_deref() {
                Some(text) => serde_json::from_str(text).map_err(|_| invalid())?,
                None => staged.ok_or_else(invalid)?.clone(),
            };
            let digest = receipt["digest"].as_str().ok_or_else(invalid)?.to_owned();
            if receipt["operation_id"] != op
                || staged.is_some_and(|verified| verified != &receipt)
                || (raw.is_some() && row.get::<_, String>(5).map_err(storage)? != digest)
            {
                return Err(invalid());
            }
            if matches!(mode, PrefixRead::Collect(..) | PrefixRead::Merged(_)) {
                // Absent receipts came from the complete authenticated chain.
                // Existing receipts still require their own original proof.
                let tag: Option<String> = row.get(7).map_err(|_| invalid())?;
                if let Some(tag) = tag {
                    if !waing_bots_wire::engine::verify(
                        key,
                        "admission",
                        &json!([a.session, a.generation, receipt]),
                        &tag,
                    ) {
                        return Err(invalid());
                    }
                } else if raw.is_some() {
                    return Err(invalid());
                }
                if result.is_none() && matches!(kind.as_str(), "settled" | "cancelled") {
                    let old = json!([a.session, a.generation, number, op, kind, receipt]);
                    if !waing_bots_wire::engine::verify(key, "projection", &old, &proof) {
                        return Err(invalid());
                    }
                    let row = Legacy {
                        number,
                        op,
                        kind,
                        receipt,
                        proof,
                    };
                    if let PrefixRead::Merged(converted) = &mode {
                        if converted.original.get(index) != Some(&row)
                            || !projection.append(
                                number,
                                &row.op,
                                &row.kind,
                                &digest,
                                Some(converted.results.get(index).ok_or_else(invalid)?),
                            )
                        {
                            return Err(invalid());
                        }
                        index += 1;
                    } else if let PrefixRead::Collect(legacy, budget) = &mut mode {
                        budget.charge(
                            std::mem::size_of::<Legacy>()
                                + row.op.len()
                                + row.proof.len()
                                + row.kind.len()
                                + row.receipt.to_string().len(),
                        )?;
                        legacy.push(row);
                        projection.cursor = number;
                    }
                    continue;
                }
            }
            let record = projection_record(a, number, &op, &kind, &receipt, result.as_deref())?;
            if !projection.append(number, &op, &kind, &digest, result.as_deref())
                || !waing_bots_wire::engine::verify(key, "projection", &record, &proof)
            {
                return Err(invalid());
            }
        }
        if projection.cursor != cursor
            || matches!(mode,PrefixRead::Merged(c) if c.original.len()!=index)
        {
            return Err(fault("recovery_required"));
        }
        Ok(projection.hash)
    }

    // Old proofs cover the original receipt but omit the terminal value.
    // Retrieve values outside the transaction, then verify the merged history.
    fn stage_prefix(
        &self,
        fence: &OwnerFence<'_>,
        end: i64,
        snapshot: &Snapshot,
        budget: &mut ReadBudget,
        recovered: &Recovered<'_>,
    ) -> Result<(String, Conversion)> {
        let a = fence.attempt;
        let mut conversion = Conversion::default();
        let collected = {
            let db = self.host.connection()?;
            Self::scan_projection(
                &db,
                a,
                &fence.key,
                fence.cursor,
                Projection::default(),
                PrefixRead::Collect(&mut conversion.original, budget),
                Some(recovered),
            )?
        };
        if conversion.original.is_empty() {
            return Ok((collected, conversion));
        }
        for row in &conversion.original {
            conversion.results.push(self.read_result(
                a,
                end,
                snapshot,
                budget,
                (&row.op, row.number, &row.receipt),
            )?);
        }
        let db = self.host.connection()?;
        let prefix = Self::scan_projection(
            &db,
            a,
            &fence.key,
            fence.cursor,
            Projection::default(),
            PrefixRead::Merged(&conversion),
            Some(recovered),
        )?;
        Ok((prefix, conversion))
    }

    fn apply_conversion(
        tx: &rusqlite::Transaction<'_>,
        fence: &OwnerFence<'_>,
        conversion: &Conversion,
    ) -> Result<()> {
        let a = fence.attempt;
        for (row, value) in conversion.original.iter().zip(&conversion.results) {
            let record =
                projection_record(a, row.number, &row.op, &row.kind, &row.receipt, Some(value))?;
            let proof = waing_bots_wire::engine::sign(&fence.key, "projection", &record);
            if tx.execute("UPDATE engine_events SET result=?,proof=? WHERE session=? AND generation=? AND cursor=? AND proof=? AND result IS NULL",
                params![value,proof,a.session,a.generation,row.number,row.proof]).map_err(storage)?!=1{return Err(invalid())}
        }
        tx.execute(
            "INSERT INTO engine_conversions VALUES(?,?,2)",
            params![a.session, a.generation],
        )
        .map_err(|_| invalid())?;
        Ok(())
    }

    /// Read back the signed projection, including after the engine exits.
    /// Read the owner's exact operation without contacting the child or changing its queue.
    /// After receipt recovery the host may have only the signed digest, not the input body.
    pub fn recovery_state(
        &self,
        a: &Attempt,
        actor: &waing_bots_wire::Actor,
        request: &serde_json::Value,
    ) -> Result<RecoveryState> {
        use sha2::{Digest, Sha256};
        let request = waing_bots_wire::engine::normalize(request, actor)?;
        if request["generation"] != a.generation {
            return Err(fault("fenced"));
        }
        let op = request["operation_id"].as_str().ok_or_else(invalid)?;
        let scoped = json!({"actor":actor, "request":request, "session":a.session});
        let expected = format!("{:x}", Sha256::digest(waing_bots_wire::canonical(&scoped)));
        let budget = self.recovery_budget()?;
        let mut db = self.host.connection()?;
        let tx = db.transaction().map_err(storage)?;
        let (key, cursor): ([u8; 32], i64) = tx
            .query_row(
                "SELECT secret,cursor FROM engine_attempts WHERE session=? AND epoch=?
             AND owner=? AND generation=? AND implementation=?",
                params![
                    a.session,
                    a.epoch,
                    self.host.instance,
                    a.generation,
                    self.implementation()
                ],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| fault("fenced"))?;
        let mut stmt = tx
            .prepare(
                "SELECT digest,body,receipt,proof,refusal,dispatched,dispatch_nonce
             FROM engine_intents WHERE session=? AND generation=? AND op=?",
            )
            .map_err(storage)?;
        let mut rows = stmt
            .query(params![a.session, a.generation, op])
            .map_err(storage)?;
        let row = rows
            .next()
            .map_err(storage)?
            .ok_or_else(|| fault("turn_missing"))?;
        budget.charge_row(row)?;
        let digest: String = row.get(0).map_err(|_| invalid())?;
        if digest != expected {
            return Err(fault("access_denied"));
        }
        let receipt: Option<String> = row.get(2).map_err(|_| invalid())?;
        let proof: Option<String> = row.get(3).map_err(|_| invalid())?;
        let refusal: Option<String> = row.get(4).map_err(|_| invalid())?;
        let dispatched: i64 = row.get(5).map_err(|_| invalid())?;
        let nonce: Option<String> = row.get(6).map_err(|_| invalid())?;
        if !matches!(dispatched, 0 | 1)
            || (dispatched == 1 && nonce.is_none())
            || nonce
                .as_ref()
                .is_some_and(|n| n.len() != 64 || !n.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(invalid());
        }
        // Read all proofs in this same snapshot. A missing admission beneath a
        // projected event is corruption, not a new unsent request.
        Self::scan_projection(
            &tx,
            a,
            &key,
            cursor,
            Projection::default(),
            PrefixRead::Proof(&budget),
            None,
        )?;
        let Some(raw) = receipt else {
            if proof.is_some() {
                return Err(invalid());
            }
            let body: String = row.get(1).map_err(|_| invalid())?;
            Self::intent_body(a, op, &digest, &body)?;
            return match (dispatched, refusal.as_deref()) {
                (1, None) => Ok(RecoveryState::Uncertain),
                (0, None) => Ok(RecoveryState::Unsent),
                (0, Some(code)) if nonce.is_some() => {
                    // Only expose persisted refusal codes from finish_intent.
                    const REFUSED: &[&str] = &[
                        "queue_full",
                        "stale_revision",
                        "access_denied",
                        "turn_missing",
                        "turn_active",
                        "turn_cancelled",
                        "invalid_request",
                        "frame_too_large",
                        "incompatible_major",
                    ];
                    REFUSED
                        .iter()
                        .find(|&&r| r == code)
                        .copied()
                        .map(RecoveryState::Refused)
                        .ok_or_else(invalid)
                }
                _ => Err(invalid()),
            };
        };
        let receipt: serde_json::Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
        if refusal.is_some()
            || receipt["operation_id"] != op
            || receipt["digest"] != expected
            || receipt["status"] != "accepted"
            || !waing_bots_wire::engine::verify(
                &key,
                "admission",
                &json!([a.session, a.generation, receipt]),
                &proof.ok_or_else(invalid)?,
            )
        {
            return Err(invalid());
        }
        let mut events = tx.prepare(
            "SELECT cursor,kind,result FROM engine_events WHERE session=? AND generation=? AND op=? ORDER BY cursor"
        ).map_err(storage)?;
        let mut rows = events
            .query(params![a.session, a.generation, op])
            .map_err(storage)?;
        let mut state = RecoveryState::Accepted;
        let mut seen = false;
        while let Some(event) = rows.next().map_err(storage)? {
            budget.check()?;
            let number: i64 = event.get(0).map_err(storage)?;
            let kind: String = event.get(1).map_err(storage)?;
            if matches!(
                state,
                RecoveryState::Settled { .. } | RecoveryState::Cancelled
            ) {
                return Err(invalid());
            }
            state = match kind.as_str() {
                "accepted" if !seen && receipt["cursor"] == number => RecoveryState::Accepted,
                "running" if seen => RecoveryState::Running,
                "cancel_requested" if seen => RecoveryState::CancelRequested,
                "cancelled" if seen => RecoveryState::Cancelled,
                "settled" if seen => {
                    RecoveryState::settled(&event.get::<_, String>(2).map_err(storage)?)
                }
                _ => return Err(invalid()),
            };
            seen = true;
        }
        if !seen && receipt["cursor"].as_i64().is_none_or(|n| n <= cursor) {
            return Err(invalid());
        }
        budget.check()?;
        Ok(state)
    }

    pub fn settlement(&self, a: &Attempt, op: &str) -> Result<Option<String>> {
        use rusqlite::OptionalExtension;
        let (key, cursor) = self.credentials(a)?;
        self.check_prefix(a, cursor)?;
        let db = self.host.connection()?;
        type StoredSettlement = (
            String,
            String,
            Option<i64>,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let stored:Option<StoredSettlement>=db.query_row(
            "SELECT i.receipt,i.proof,e.cursor,e.kind,e.result,e.proof FROM engine_intents i
             LEFT JOIN engine_events e ON e.session=i.session AND e.generation=i.generation AND e.op=i.op
             AND e.kind IN ('settled','cancelled')
             WHERE i.session=? AND i.generation=? AND i.op=? AND i.receipt IS NOT NULL",
            params![a.session,a.generation,op],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?))
        ).optional().map_err(storage)?;
        let (raw, tag, position, kind, result, proof) =
            stored.ok_or_else(|| fault("turn_missing"))?;
        let receipt: serde_json::Value =
            serde_json::from_str(&raw).map_err(|_| fault("recovery_required"))?;
        if receipt["operation_id"] != op
            || !waing_bots_wire::engine::verify(
                &key,
                "admission",
                &json!([a.session, a.generation, receipt]),
                &tag,
            )
        {
            return Err(fault("recovery_required"));
        }
        if let Some(number) = position {
            let record = projection_record(
                a,
                number,
                op,
                kind.as_deref().unwrap_or_default(),
                &receipt,
                result.as_deref(),
            )?;
            if number > cursor
                || !waing_bots_wire::engine::verify(
                    &key,
                    "projection",
                    &record,
                    proof.as_deref().unwrap_or_default(),
                )
            {
                return Err(fault("recovery_required"));
            }
        }
        Ok(result)
    }

    // Freeze both commitments before staging. Every page and result read names
    // the same end, while the host cursor remains at the original prefix.
    fn recover_snapshot(&self, a: &Attempt, budget: &mut ReadBudget) -> Result<i64> {
        budget.advanced = false;
        let result = self.recover_once(a, budget);
        if budget.advanced && !budget.retried {
            // No publication or ACK occurred. Drop all staged rows, keep the
            // same deadline and remaining bytes, and start over at the fence.
            budget.retried = true;
            budget.advanced = false;
            return self.recover_once(a, budget);
        }
        result
    }

    fn recover_once(&self, a: &Attempt, budget: &mut ReadBudget) -> Result<i64> {
        budget.check()?;
        let (key, start) = self.credentials(a)?;
        let pid = self
            .host
            .connection()?
            .query_row(
                "SELECT pid FROM engine_attempts WHERE session=? AND generation=?",
                params![a.session, a.generation],
                |r| r.get(0),
            )
            .map_err(|_| invalid())?;
        let fence = OwnerFence {
            pid,
            attempt: a,
            cursor: start,
            key,
        };
        let probe = json!({"method":"receipt","after_revision":0});
        let (_, base) = self.recovery_read(budget, a, start, probe.clone())?;
        #[cfg(test)]
        native_verifier::after_probe(self, a);
        let end = base.state["cursor"].as_i64().ok_or_else(invalid)?;
        let (_, snapshot) = self.recovery_read(budget, a, end, probe)?;
        let mut expected = base.state.clone();
        expected["projection_hash"] = snapshot.state["projection_hash"].clone();
        budget.require_snapshot(&expected, &snapshot.state)?;
        let missing = self.stage_admissions(a, &snapshot.state, &key, end, budget)?;
        let mut recovered = std::collections::HashMap::new();
        for receipt in &missing {
            let id = receipt["operation_id"].as_str().ok_or_else(invalid)?;
            if recovered.insert(id, receipt).is_some() {
                return Err(invalid());
            }
        }
        let (prefix, conversion) = self.stage_prefix(&fence, end, &snapshot, budget, &recovered)?;
        if base.state["projection_hash"] != prefix {
            return Err(invalid());
        }
        let mut candidate = CandidateSnapshot {
            conversion,
            start,
            prefix,
            rows: Vec::new(),
        };
        let mut cursor = start;
        while cursor < end {
            budget.check()?;
            let (mut batch, mut state) =
                self.recovery_read(budget, a, end, json!({"method":"events","after":cursor}))?;
            budget.require_snapshot(&snapshot.state, &state.state)?;
            if batch["error"] == "snapshot_required" {
                (batch, state) = self.recovery_read(
                    budget,
                    a,
                    end,
                    json!({"method":"snapshot","after":cursor}),
                )?;
                let meta = &batch["state"];
                budget.require_snapshot(&snapshot.state, &state.state)?;
                if meta["session"] != a.session
                    || meta["epoch"] != a.epoch
                    || meta["generation"] != a.generation
                    || meta["cursor"] != end
                {
                    return Err(invalid());
                }
            }
            let events = batch["events"].as_array().ok_or_else(invalid)?;
            if events.len() as i64 != (end - cursor).min(64) {
                return Err(invalid());
            }
            for event in events {
                cursor += 1;
                let number = event[0].as_i64().ok_or_else(invalid)?;
                if number != cursor {
                    return Err(invalid());
                }
                let op = event[1].as_str().ok_or_else(invalid)?;
                let kind = event[2].as_str().ok_or_else(invalid)?;
                let receipt = match recovered.get(op) {
                    Some(r) => (*r).clone(),
                    None => self.receipt_for_event(a, op, &key)?,
                };
                if kind == "accepted" && receipt["cursor"] != number {
                    return Err(invalid());
                }
                budget.charge(
                    std::mem::size_of::<Entry>()
                        + op.len()
                        + kind.len()
                        + receipt.to_string().len(),
                )?;
                let result = if matches!(kind, "settled" | "cancelled") {
                    Some(self.read_result(a, end, &snapshot, budget, (op, number, &receipt))?)
                } else {
                    None
                };
                candidate.rows.push(Entry {
                    number,
                    op: op.to_owned(),
                    kind: kind.to_owned(),
                    receipt,
                    result,
                });
            }
        }
        #[cfg(test)]
        native_verifier::before_verify(&mut candidate);
        let verified = verify_snapshot(&snapshot, candidate)?;
        #[cfg(test)]
        native_verifier::after_verify();
        budget.check()?;
        if end == start && missing.is_empty() && verified.candidate.conversion.original.is_empty() {
            return Ok(end);
        }
        self.publish(verified, fence, &snapshot, missing, budget)
    }

    pub fn reconcile(&self, a: &Attempt) -> Result<Outcome> {
        self.host
            .with_recovery(&a.session, || self.reconcile_owned(a))
    }

    fn reconcile_owned(&self, a: &Attempt) -> Result<Outcome> {
        let mut budget = self.recovery_budget()?;
        let mut cursor = self.recover_snapshot(a, &mut budget)?;
        // Only genuinely outstanding requests can require a new snapshot.
        let pending:bool=self.host.connection()?.query_row("SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND receipt IS NULL AND refusal IS NULL)",params![a.session,a.generation],|r|r.get(0)).map_err(storage)?;
        if pending {
            self.reconcile_intents(a, &budget)?;
            cursor = self.recover_snapshot(a, &mut budget)?;
        }
        budget.check()?;
        self.check_prefix(a, cursor)?;
        if self
            .bounded_exchange(
                a,
                json!({"method":"ack","cursor":cursor}),
                None,
                Some(&budget),
            )?
            .0["cursor"]
            != cursor
        {
            return Err(invalid());
        }
        Ok(Outcome::Attached { cursor })
    }
}

#[test]
fn settlement_staging_does_not_need_system_temp() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::process::Command;

    // Isolate TMPDIR from other tests in this process.
    if std::env::var_os("WAING_STAGING_CHILD").is_none() {
        let root = crate::test_profile();
        let output = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "reconcile::settlement_staging_does_not_need_system_temp"])
            .env("WAING_STAGING_CHILD", "1")
            .env("TMPDIR", root.path().join("absent"))
            .current_dir(root.path())
            .output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"), "{output:?}");
        return;
    }
    assert!(tempfile::tempfile().is_err());
    let root = tempfile::tempdir_in(std::env::current_dir().unwrap()).unwrap();
    std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = crate::open(root.path()).unwrap();
    let staged = Supervisor::new(&host).unwrap().stage_result().unwrap();
    let meta = staged.metadata().unwrap();
    assert_eq!(meta.nlink(), 0);
    assert_eq!(meta.mode() & 0o077, 0);
}

#[test]
fn reuses_only_unchanged_projection_prefix() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let supervisor = Supervisor::new(&host).unwrap();
    let a = Attempt {
        session: "a".repeat(32),
        generation: 1,
        epoch: 1,
    };
    let key = [1u8; 32];
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO engine_attempts(session,epoch,owner,secret,implementation) VALUES(?,1,?,?,'rust-v1')",
            params![a.session, host.instance, key],
        )
        .unwrap();
    VERIFIED_ROWS.set(0);
    for cursor in 1..=2 {
        let op = cursor.to_string();
        let receipt = json!({"operation_id":op,"digest":"hash"});
        let proof = waing_bots_wire::engine::sign(
            &key,
            "projection",
            &json!([a.session, 1, cursor, op, "accepted", receipt]),
        );
        {
            let db = host.connection().unwrap();
            db.execute("INSERT INTO engine_intents(session,generation,op,body,digest,receipt) VALUES(?,1,?,'{}','hash',?)",params![a.session,op,receipt.to_string()]).unwrap();
            db.execute(
                "INSERT INTO engine_events VALUES(?,?,?,'accepted',1,?,NULL)",
                params![a.session, cursor, op, proof],
            )
            .unwrap();
            db.execute("UPDATE engine_attempts SET cursor=?", [cursor])
                .unwrap();
        }
        supervisor.check_prefix(&a, cursor).unwrap();
        supervisor.check_prefix(&a, cursor).unwrap();
    }
    assert_eq!(VERIFIED_ROWS.get(), 2);
    rusqlite::Connection::open(root.path().join("bots/bots.sqlite3"))
        .unwrap()
        .execute("UPDATE engine_events SET proof='bad' WHERE cursor=1", [])
        .unwrap();
    assert_eq!(
        supervisor.check_prefix(&a, 2).unwrap_err().code,
        "recovery_required"
    );
}

#[test]
fn snapshot_quota_and_deadline_are_cumulative() {
    let mut budget = ReadBudget::new(65, std::time::Instant::now() + std::time::Duration::from_secs(60));
    budget.charge(64).unwrap();
    assert_eq!(budget.charge(2).unwrap_err().code, "recovery_capacity");
    assert_eq!(budget.remaining.get(), 1);
    budget.charge(1).unwrap();
    budget.deadline = std::time::Instant::now();
    assert_eq!(budget.charge(0).unwrap_err().code, "recovery_timeout");
}

#[test]
fn unrelated_session_does_not_invalidate_publication() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let s = Supervisor::new(&host).unwrap();
    let a = Attempt {
        session: "a".repeat(32),
        generation: 1,
        epoch: 1,
    };
    let key = [1u8; 32];
    let insert = |id: String| {
        host.connection().unwrap().execute("INSERT INTO engine_attempts(session,epoch,owner,secret,implementation,pid,starting) VALUES(?,1,?,?,?,42,0)",params![id,host.instance,key,s.implementation()]).unwrap()
    };
    insert(a.session.clone());
    let fence = OwnerFence {
        pid: 42,
        attempt: &a,
        cursor: 0,
        key,
    };
    let page = VerifiedSnapshot {
        candidate: CandidateSnapshot {
            conversion: Conversion::default(),
            start: 0,
            prefix: String::new(),
            rows: vec![],
        },
        end: Projection::default(),
    };
    let snapshot = Snapshot {
        state: json!({"revision":0,"admission_hash":"","cursor":0,"projection_hash":""}),
        signature: String::new(),
    };
    insert("b".repeat(32));
    assert_eq!(
        s.publish(
            page,
            fence,
            &snapshot,
            vec![],
            &s.recovery_budget().unwrap()
        )
        .unwrap(),
        0
    );
}

#[test]
fn admission_cannot_cross_recovery_snapshot() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let s = Supervisor::new(&host).unwrap();
    let a = Attempt {
        session: "a".repeat(32),
        generation: 1,
        epoch: 1,
    };
    let actor = waing_bots_wire::Actor {
        bot: "b".repeat(32),
        grant_revision: 1,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 1,
        role: "owner".into(),
        tenant: "local".into(),
    };
    host.connection().unwrap().execute("INSERT INTO engine_attempts(session,epoch,owner,secret,implementation) VALUES(?,1,?,randomblob(32),?)",params![a.session,host.instance,s.implementation()]).unwrap();
    let request = json!({"generation":1,"method":"submit","operation_id":"op1","turn_id":"turn1","expected_revision":0,"major":1,"target":actor.bot,"payload":"test"});
    host.with_recovery(&a.session, || {
        let result = s.admit(&a, &actor, &request);
        let count: i64 = host
            .connection()?
            .query_row("SELECT count(*) FROM engine_intents", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 0, "concurrent admission reached the host store");
        assert_eq!(result.unwrap_err().code, "session_busy");
        Ok(())
    })
    .unwrap();
}

#[test]
fn ack_checks_uncached_rows_in_one_snapshot() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let s = Supervisor::new(&host).unwrap();
    let a = Attempt {
        session: "a".repeat(32),
        epoch: 1,
        generation: 1,
    };
    let key = [1u8; 32];
    let receipt =
        json!({"operation_id":"op","digest":"hash","revision":1,"status":"accepted","cursor":1});
    let admission = waing_bots_wire::engine::sign(&key, "admission", &json!([a.session, 1, receipt]));
    let projection = waing_bots_wire::engine::sign(
        &key,
        "projection",
        &json!([a.session, 1, 1, "op", "accepted", receipt]),
    );
    {
        let db = host.connection().unwrap();
        db.execute("INSERT INTO engine_attempts(session,epoch,owner,secret,implementation,pid,cursor,starting)
            VALUES(?,1,?,?,?,42,1,0)",params![a.session,host.instance,key,s.implementation()]).unwrap();
        db.execute(
            "INSERT INTO engine_intents(session,generation,op,body,digest,receipt,proof)
            VALUES(?,1,'op','{}','hash',?,?)",
            params![a.session, receipt.to_string(), admission],
        )
        .unwrap();
        db.execute(
            "INSERT INTO engine_events VALUES(?,1,'op','accepted',1,?,NULL)",
            params![a.session, projection],
        )
        .unwrap();
    }
    let snapshot = Snapshot {
        state: json!({"revision":1,"cursor":1,"projection_hash":s.check_prefix(&a,1).unwrap(),
            "admission_hash":crate::supervisor::extend_history("",json!([1,"op","hash"]))}),
        signature: String::new(),
    };
    let validate = || s.verify_ack(&a, key, 42, 1, &snapshot, &s.recovery_budget().unwrap());
    validate().unwrap();
    // A change on this same connection does not increment PRAGMA data_version.
    for mutation in [
        "UPDATE engine_intents SET proof='stale'",
        "UPDATE engine_events SET proof='stale'",
        "DELETE FROM engine_events",
        "INSERT INTO engine_events SELECT session,2,op,kind,generation,proof,result FROM engine_events",
        "UPDATE engine_attempts SET implementation='changed'",
        "UPDATE engine_attempts SET secret=randomblob(32)",
        "UPDATE engine_attempts SET cursor=2",
        "UPDATE engine_attempts SET owner='other'",
        "UPDATE engine_attempts SET epoch=2",
        "UPDATE engine_attempts SET starting=1",
        "UPDATE engine_attempts SET pid=43",
    ] {
        let db = host.connection().unwrap();
        // Keep the original row set for the next independent mutation.
        db.execute_batch("SAVEPOINT original").unwrap();
        db.execute_batch(mutation).unwrap();
        let fence = OwnerFence {
            attempt: &a,
            key,
            pid: 42,
            cursor: 1,
        };
        assert!(
            s.verify_publication(
                &db,
                &fence,
                1,
                &snapshot,
                Boundary::Commit,
                &s.recovery_budget().unwrap()
            )
            .is_err(),
            "{mutation}"
        );
        db.execute_batch("ROLLBACK TO original; RELEASE original")
            .unwrap();
    }
    host.connection()
        .unwrap()
        .execute("DELETE FROM engine_events", [])
        .unwrap();
    assert!(
        validate().is_err(),
        "a stale cached prefix cannot authorize ACK"
    );
}

#[test]
fn complete_publication_empty_ack() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let s = Supervisor::new(&host).unwrap();
    let a = Attempt {
        session: "a".repeat(32),
        generation: 1,
        epoch: 1,
    };
    let key = [1u8; 32];
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO engine_attempts(session,epoch,owner,secret,implementation,pid,starting)
        VALUES(?,1,?,?,?,42,0)",
            params![a.session, host.instance, key, s.implementation()],
        )
        .unwrap();
    let snapshot = Snapshot {
        state: json!({"revision":0,"admission_hash":"","cursor":0,"projection_hash":""}),
        signature: String::new(),
    };
    s.check_prefix(&a, 0).unwrap();
    let verify = || s.verify_ack(&a, key, 42, 0, &snapshot, &s.recovery_budget().unwrap());
    verify().unwrap();
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO engine_events VALUES(?,NULL,'extra','accepted',1,'bad',NULL)",
            [&a.session],
        )
        .unwrap();
    assert!(verify().is_err());
}

#[cfg(test)]
#[path = "../tests/support/native_verifier.rs"]
mod native_verifier;

#[test]
#[ignore = "requires a built native waing-runner beside the test profile"]
fn complete_publication_change_between_commit_and_ack() {
    use crate::supervisor::ACK_WRITES;
    let exe = std::env::current_exe().unwrap();
    let runner = exe
        .ancestors()
        .find(|dir| {
            matches!(
                dir.file_name().and_then(|n| n.to_str()),
                Some("debug" | "release")
            )
        })
        .unwrap()
        .join("waing-runner");
    let mut violations = Vec::new();
    let mut mutations: Vec<_> = ["NULL","0","-1","1.5","'bad'","x'ff'","7"].map(|cursor|
        format!("INSERT INTO engine_events SELECT session,{cursor},'extra','accepted',generation,'bad',NULL FROM engine_attempts")).into();
    mutations.extend([
        "DELETE FROM engine_events WHERE cursor=2",
        "DELETE FROM engine_intents WHERE op='op1'",
        "UPDATE engine_intents SET refusal='conflict' WHERE op='op1'",
        "INSERT INTO engine_intents(session,generation,op,digest,body) SELECT session,generation,'extra','bad','{}' FROM engine_attempts",
        "UPDATE engine_attempts SET owner='other'",
    ].map(String::from));
    for mutation in mutations {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let s = Supervisor::offline_fixture(&host).unwrap();
        let (a, mut child) = s.launch(&runner).unwrap();
        let actor = waing_bots_wire::Actor {
            bot: "b".repeat(32),
            grant_revision: 1,
            host: "local".into(),
            origin: "terminal".into(),
            person: "owner".into(),
            policy_revision: 1,
            role: "owner".into(),
            tenant: "local".into(),
        };
        let db = rusqlite::Connection::open(root.path().join("bots/bots.sqlite3")).unwrap();
        ACK_WRITES.set(0);
        let result = (|| -> Result<bool> {
            for n in 1..=2 {
                let request = json!({"generation":1,"method":"submit","operation_id":format!("op{n}"),"turn_id":format!("turn{n}"),"expected_revision":n-1,"major":1,"target":actor.bot,"payload":"test"});
                s.admit(&a, &actor, &request)?;
                if n == 1 {
                    s.reconcile(&a)?;
                    assert_eq!(ACK_WRITES.replace(0), 1);
                }
            }
            host.with_recovery(&a.session, || {
                let mut budget = s.recovery_budget()?;
                assert_eq!(s.recover_snapshot(&a, &mut budget)?, 6);
                s.check_prefix(&a, 6)?;
                // A separate writer commits at the exact boundary between the two proofs.
                db.execute_batch(&mutation).unwrap();
                Ok(
                    s.bounded_exchange(&a, json!({"method":"ack","cursor":6}), None, Some(&budget))
                        .is_err(),
                )
            })
        })();
        let _ = child.kill();
        child.wait().unwrap();
        let ack: i64 = rusqlite::Connection::open(
            root.path()
                .join("bots/engines")
                .join(&a.session)
                .join("sdk.sqlite3"),
        )
        .unwrap()
        .query_row(
            "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint",
            [],
            |r| r.get(0),
        )
        .unwrap();
        let published: i64 = db
            .query_row("SELECT cursor FROM engine_attempts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ACK_WRITES.get(), 0, "{mutation}");
        if !result.unwrap() || ack != 3 || published != 6 {
            violations.push(format!("{mutation} ack={ack} published={published}"));
        }
    }
    assert!(violations.is_empty(), "{violations:?}");
}
