//! Reconcile a committed compaction after the JSONL writer settled.
//! Never create a new entry or consume the operation or its receipt.
use super::{Error, OperationState, sessions};
use crate::{Session, constraints::Scope};

enum Checkpoint {
    Deep,
    Ordinary,
}

impl Session {
    /// The host supplies its authorized journal and expected committed head.
    /// A mismatch must stop the resume. False means it was already applied.
    pub fn reconcile_deep(
        &self,
        journal: &sessions::Session,
        scope: &Scope,
        head: &str,
    ) -> Result<bool, Error> {
        self.reconcile(journal, scope, head, Checkpoint::Deep)
    }

    /// Adopt an authorized host's committed native summary and retained tail.
    /// The caller supplies the same trusted journal used to persist the turn.
    /// A newer turn or different source prevents replacement. Repeating a
    /// settled reconciliation returns false without rewriting the session.
    pub fn reconcile_ordinary(
        &self,
        journal: &sessions::Session,
        scope: &Scope,
        head: &str,
    ) -> Result<bool, Error> {
        self.reconcile(journal, scope, head, Checkpoint::Ordinary)
    }

    fn reconcile(
        &self,
        journal: &sessions::Session,
        scope: &Scope,
        head: &str,
        kind: Checkpoint,
    ) -> Result<bool, Error> {
        let handle = &self.0;
        let lease = handle
            .constraint_lease(self.1, scope)
            .ok_or(Error::Revoked)?;
        let executor = handle.executor()?;
        let _run = executor.try_lock().map_err(|_| Error::Unavailable)?;
        let _lock = sessions::guard(journal.path()).map_err(|_| Error::Unavailable)?;
        let session = scope.session.id.as_str();
        if !journal.current_source(session, head) {
            return Err(Error::OperationConflict);
        }
        let mut disk = journal.original_source().map_err(|_| Error::Unavailable)?;
        let cut = disk.entries.last().ok_or(Error::Invalid)?;
        if cut["id"] != head || cut["type"] != "compaction" {
            return Err(Error::Invalid);
        }
        let parent = cut["parentId"].as_str().ok_or(Error::Invalid)?.to_owned();
        let restored = disk.history().map_err(|_| Error::Invalid)?;
        if restored
            .first()
            .is_none_or(|m| m.role != "compactionSummary")
        {
            return Err(Error::Invalid);
        }
        disk.leaf = Some(parent);
        let entries = disk.history_entries().map_err(|_| Error::Invalid)?;
        if let Checkpoint::Ordinary = kind {
            let native = &cut["nativeCut"];
            let first = native["firstKept"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .ok_or(Error::Invalid)?;
            // Failed runs can compact the entire history. Only an exact
            // end index names an empty tail and its empty journal ID.
            let tail = entries.get(first..).ok_or(Error::Invalid)?;
            let kept_id = tail.first().map_or("", |(id, _)| id.as_str());
            if first == 0
                || native["context"].as_u64() != Some(entries.len() as u64)
                || cut["firstKeptEntryId"] != kept_id
                || cut["nativeOperation"].as_str().is_none_or(str::is_empty)
                || !cut["details"]["deepStrategy"].is_null()
                || cut["summary"].as_str().is_none_or(|s| s.trim().is_empty())
                || tail.first().is_some_and(|(_, m)| m.role == "toolResult")
                || restored[1..].iter().ne(tail.iter().map(|(_, m)| m))
            {
                return Err(Error::Invalid);
            }
        }
        let source: Vec<_> = entries.into_iter().map(|(_, message)| message).collect();
        if let Checkpoint::Deep = kind {
            if cut["firstKeptEntryId"] != ""
                || cut["details"]["deepStrategy"] != "generational-v1"
                || restored.len() != 1
                || !crate::compaction::valid_deep_checkpoint(cut, &source)
            {
                return Err(Error::Invalid);
            }
        }
        let mut db = handle.owner.lock()?;
        db.authorize()?;
        if lease.revoked() || !journal.current_source(session, head) {
            return Err(Error::Revoked);
        }
        let timeline = db.timeline(&handle.key)?;
        timeline.active()?;
        if timeline.epoch != self.1 {
            return Err(Error::Fenced);
        }
        if timeline.requires_constraints() {
            timeline.confirmed_scope(scope)?;
        }
        if timeline
            .operations
            .values()
            .any(|op| !matches!(op.state, OperationState::Terminal { .. }))
        {
            return Err(Error::Unavailable);
        }
        let conversation = timeline.conversation.as_mut().ok_or(Error::Unavailable)?;
        let changed = conversation.reconcile_checkpoint(source, restored)?;
        if changed {
            db.persist()?
        }
        Ok(changed)
    }
}
