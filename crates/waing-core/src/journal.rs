//! Private SDK checkpoints. A receipt is visible only after the transaction commits.
//! SQLite holds the writer lease until the final handle releases this owner.
use super::*;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use std::{path::Path, time::Duration};

type Anchor = Box<dyn Fn(&[u8], Option<&[u8]>) -> Result<(), Error> + Send>;
pub(super) struct Journal(Connection, [u8; 32], Option<Anchor>);

impl Journal {
    fn confirm(&self) -> Result<(), Error> {
        if let Some(anchor) = &self.2 {
            anchor(&self.1, None)?;
        }
        Ok(())
    }
}
/// The only table a journal holds, as SQLite records it in `sqlite_master`.
const TABLE: &str = "CREATE TABLE checkpoint(id INTEGER PRIMARY KEY CHECK(id=1), payload BLOB NOT NULL, digest BLOB NOT NULL)";

#[derive(Serialize, Deserialize)]
struct Checkpoint<'a> {
    version: u32,
    principal: String,
    policy: u64,
    member: bool,
    now: u64,
    sessions: Vec<(SessionKey, std::borrow::Cow<'a, Timeline>)>,
}

// A v1 reader ignores unknown fields. Do not let it claim or rewrite active attempts.
// Drained sessions remain readable by the original v1 reader.
fn checkpoint_version<'a>(sessions: impl Iterator<Item = &'a Timeline>) -> Result<u32, Error> {
    let mut version = 1;
    for t in sessions {
        let native = AttemptManifest::native();
        if t.manifests
            .iter()
            .any(|(id, pin)| pin != &native || !t.operations.contains_key(id))
        {
            return Err(Error::IncompatibleVersion);
        }
        for (id, op) in &t.operations {
            if !matches!(op.state, OperationState::Terminal { .. }) {
                if !t.manifests.contains_key(id) {
                    return Err(Error::IncompatibleVersion);
                }
                version = 2;
            }
        }
    }
    Ok(version)
}

fn storage(err: rusqlite::Error) -> Error {
    match err.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            Error::Fenced
        }
        _ => Error::Unavailable,
    }
}
impl Owner {
    /// The caller supplies a private SDK directory. Never open a legacy journal here.
    pub fn open_persistent(dir: &Path, config: Config) -> Result<Self, Error> {
        Self::open_generation(dir, config, 1)
    }
    pub fn open_generation(dir: &Path, config: Config, generation: u64) -> Result<Self, Error> {
        Self::load_generation(dir, config, generation, None)
    }
    /// Open a single-session runner generation under its exclusive lease.
    /// Only the host can prove that initial startup has not completed.
    pub fn open_runner_session(
        dir: &Path,
        config: Config,
        key: SessionKey,
        mode: GenerationStart,
    ) -> Result<Handle, Error> {
        let owner = Self::load_generation(dir, config, key.generation, Some((&key, mode)))?;
        let mut handle = owner.session(SessionSpec::Resume(key))?;
        handle.runner = true;
        Ok(handle)
    }
    fn load_generation(
        dir: &Path,
        config: Config,
        generation: u64,
        runner: Option<(&SessionKey, GenerationStart)>,
    ) -> Result<Self, Error> {
        let filename = match generation {
            0 => return Err(Error::Invalid),
            1 => "sdk.sqlite3".to_string(),
            n => format!("sdk-{n}.sqlite3"),
        };
        let owner = Self::open(config)?;
        let mut flags = OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW;
        if matches!(
            runner,
            Some((_, GenerationStart::Resume | GenerationStart::Interrupted))
        ) {
            flags.remove(OpenFlags::SQLITE_OPEN_CREATE);
        }
        let conn = Connection::open_with_flags(
            dir.canonicalize()
                .map_err(|_| Error::Unavailable)?
                .join(filename),
            flags,
        )
        .map_err(storage)?;
        Self::load_connection(owner, conn, runner, None)
    }
    fn load_connection(
        owner: Self,
        conn: Connection,
        runner: Option<(&SessionKey, GenerationStart)>,
        anchor: Option<Anchor>,
    ) -> Result<Self, Error> {
        conn.busy_timeout(Duration::ZERO).map_err(storage)?;
        // Serialize only the initial SQLite lock upgrade within this process.
        // Otherwise two openers can both hold a read lock and both be fenced.
        // SQLite still owns the cross-process lease for the handle lifetime.
        static OPEN: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let opening = OPEN.lock().map_err(|_| Error::Unavailable)?;
        conn.execute_batch(&format!(
            "PRAGMA locking_mode=EXCLUSIVE;
            PRAGMA synchronous=FULL;
            BEGIN EXCLUSIVE;
            {};",
            TABLE.replacen("CREATE TABLE", "CREATE TABLE IF NOT EXISTS", 1)
        ))
        .map_err(storage)?;
        drop(opening);
        let mut db = owner.lock()?;
        let row: Option<(Vec<u8>, Vec<u8>)> = conn
            .query_row(
                "SELECT payload,digest FROM checkpoint WHERE id=1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        let fresh = row.is_none();
        let mut revision = [0; 32];
        if let Some((bytes, hash)) = row {
            if Sha256::digest(&bytes)[..] != hash {
                return Err(Error::Unavailable);
            }
            revision.copy_from_slice(&hash);
            let saved: Checkpoint =
                serde_json::from_slice(&bytes).map_err(|_| Error::Unavailable)?;
            if saved.version != checkpoint_version(saved.sessions.iter().map(|(_, t)| t.as_ref()))?
            {
                return Err(Error::IncompatibleVersion);
            }
            if saved.principal != db.principal || saved.policy > db.policy {
                return Err(Error::Revoked);
            }
            if let Some((key, mode)) = runner {
                let known = saved.sessions.len() == 1 && saved.sessions[0].0 == *key;
                let pristine = mode == GenerationStart::Interrupted
                    && saved.sessions.is_empty()
                    && saved.now == 0;
                if mode == GenerationStart::Create
                    || saved.policy != db.policy
                    || !saved.member
                    || !(known || pristine)
                {
                    return Err(Error::Unavailable);
                }
            }
            db.now = saved.now;
            db.member = saved.member;
            for (key, timeline) in saved.sessions {
                let mut t = timeline.into_owned();
                if saved.policy != db.policy {
                    t.reject_pending(None);
                }
                // Interrupted work is evidence of a possible effect, never a fresh admission.
                t.interrupt_running()?;
                if saved.member {
                    let cancelled: Vec<_> = t
                        .operations
                        .iter()
                        .filter(|(_, op)| {
                            op.cancel.is_some() && matches!(op.state, OperationState::Admitted(_))
                        })
                        .map(|(id, _)| id.clone())
                        .collect();
                    for id in cancelled {
                        t.settle_unclaimed(&id)?;
                    }
                }
                if db.sessions.insert(key, t).is_some() {
                    return Err(Error::Unavailable);
                }
            }
        }
        if let Some((key, mode)) = runner {
            if fresh && mode != GenerationStart::Create {
                return Err(Error::Unavailable);
            }
            if db.sessions.is_empty() {
                db.sessions.insert(
                    key.clone(),
                    Timeline {
                        epoch: 1,
                        ..Default::default()
                    },
                );
            }
        }
        // Schema and the first resumable session share one durable boundary.
        db.journal = Some(Journal(conn, revision, anchor));
        db.write_checkpoint(fresh)?;
        let journal = db.journal.as_ref().ok_or(Error::Unavailable)?;
        journal.0.execute_batch("COMMIT").map_err(storage)?;
        journal.confirm()?;
        drop(db);
        Ok(owner)
    }
}
impl crate::Sdk {
    /// Accept a private SQLite connection opened by a trusted host with its
    /// pinned filesystem path. The host excludes other writers. Before a
    /// write, anchor(current, Some(next)) must verify and durably record both
    /// possible heads. An empty current denotes first creation. After commit,
    /// anchor(next, None) must retain only that head. A failure fences access.
    /// The callback runs under the Core lock and must never reenter Core.
    pub fn from_private_journal(
        conn: Connection,
        config: Config,
        anchor: impl Fn(&[u8], Option<&[u8]>) -> Result<(), Error> + Send + 'static,
    ) -> Result<Self, Error> {
        Owner::load_connection(Owner::open(config)?, conn, None, Some(Box::new(anchor))).map(Self)
    }
}
impl Store {
    pub(super) fn persist(&mut self) -> Result<(), Error> {
        let result = self.write_checkpoint(false);
        if result.is_err() {
            self.revoke_tool_leases();
        }
        result
    }

    fn write_checkpoint(&mut self, fresh: bool) -> Result<(), Error> {
        let Some(Journal(conn, revision, anchor)) = &mut self.journal else {
            return Ok(());
        };
        // A failed commit may have reached disk. Fence the in-memory candidate
        // until a new owner can read the durable outcome.
        self.failed = true;
        let checkpoint = Checkpoint {
            version: checkpoint_version(self.sessions.values())?,
            principal: self.principal.clone(),
            policy: self.policy,
            member: self.member,
            now: self.now,
            sessions: self
                .sessions
                .iter()
                .map(|(k, v)| (k.clone(), std::borrow::Cow::Borrowed(v)))
                .collect(),
        };
        let bytes = serde_json::to_vec(&checkpoint).map_err(|_| Error::Unavailable)?;
        // Serialization accepts deeper JSON than the recovery decoder.
        // Never replace a readable generation with an unreadable one.
        serde_json::from_slice::<Checkpoint<'_>>(&bytes).map_err(|_| Error::Invalid)?;
        let digest = Sha256::digest(&bytes);
        if let Some(save) = anchor {
            save(if fresh { &[] } else { revision }, Some(&digest))?;
        }
        conn.execute("INSERT INTO checkpoint VALUES(1,?1,?2) ON CONFLICT(id) DO UPDATE SET payload=excluded.payload,digest=excluded.digest",(&bytes,&digest[..])).map_err(storage)?;
        *revision = digest.into();
        // The first write is inside load_connection's explicit transaction.
        if conn.is_autocommit() {
            if let Some(save) = anchor {
                save(revision, None)?;
            }
        }
        self.failed = false;
        Ok(())
    }
}

impl Handle {
    /// The external transport may bind a seal to this exact committed checkpoint.
    pub fn checkpoint_digest(&self) -> Result<String, Error> {
        let db = self.owner.lock()?;
        db.authorize()?;
        let Journal(conn, revision, _) = db.journal.as_ref().ok_or(Error::Unavailable)?;
        // A repeated ACK is a no-op. Only attest the revision persisted by this owner.
        let mut stmt = conn
            .prepare("SELECT payload,digest FROM checkpoint WHERE id=1")
            .map_err(storage)?;
        let mut rows = stmt.query([]).map_err(storage)?;
        let row = rows.next().map_err(storage)?.ok_or(Error::Unavailable)?;
        let blob = |i| {
            row.get_ref(i)
                .map_err(storage)?
                .as_blob()
                .map_err(|_| Error::Unavailable)
        };
        let observed = Sha256::digest(blob(0)?);
        if observed[..] != revision[..] || blob(1)? != revision {
            return Err(Error::Unavailable);
        }
        Ok(format!("{observed:x}"))
    }
}

#[cfg(test)]
#[test]
fn legacy_cancel_after_close() {
    let dir = tempfile::tempdir().unwrap();
    let open = || {
        Owner::open_persistent(
            dir.path(),
            Config {
                version: (1, 0),
                principal: "owner".into(),
                policy_revision: 1,
                required: vec![],
            },
        )
        .unwrap()
    };
    let key = SessionKey {
        id: SessionId::new("legacy").unwrap(),
        generation: 1,
    };
    let id = OperationId::new("queued").unwrap();
    let cancel = {
        let owner = open();
        let h = owner.session(SessionSpec::Create(key.clone())).unwrap();
        h.submit(TurnRequest {
            operation: id.clone(),
            turn: Turn::Steering("pending".into()),
        })
        .unwrap();
        assert_eq!(h.close(), Err(Error::Closing));
        let mut db = owner.lock().unwrap();
        let t = db.timeline(&key).unwrap();
        let r = t
            .append(&id, EventKind::CancelRequested, String::new())
            .unwrap();
        t.operations.get_mut(&id).unwrap().cancel = Some(r.clone());
        db.persist().unwrap();
        r
    };
    for i in 0..2 {
        let h = open().session(SessionSpec::Resume(key.clone())).unwrap();
        assert_eq!(h.cancel(id.clone()), Ok(cancel.clone()));
        let OperationState::Terminal { result, cursor } = h.lookup(id.clone()).unwrap() else {
            panic!("stranded admission")
        };
        assert_eq!(cursor, Cursor(3));
        assert_eq!(
            serde_json::from_str::<Value>(&result).unwrap()["cancelled"],
            true
        );
        assert_eq!(h.events(Cursor(0)).unwrap().count(), 3);
        if i == 1 {
            h.close().unwrap();
        }
    }
}

#[cfg(test)]
#[test]
fn repeated_ack_cannot_attest_a_different_checkpoint() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Owner::open_persistent(
        dir.path(),
        Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let h = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("revision").unwrap(),
            generation: 1,
        }))
        .unwrap();
    h.submit(TurnRequest {
        operation: OperationId::new("task").unwrap(),
        turn: Turn::Steering("one".into()),
    })
    .unwrap();
    h.acknowledge(1, Cursor(1)).unwrap();
    let original = h.checkpoint_digest().unwrap();
    {
        let db = owner.lock().unwrap();
        let conn = &db.journal.as_ref().unwrap().0;
        let mut bytes: Vec<u8> = conn
            .query_row("SELECT payload FROM checkpoint", [], |r| r.get(0))
            .unwrap();
        bytes.push(b' ');
        let digest = Sha256::digest(&bytes);
        conn.execute(
            "UPDATE checkpoint SET payload=?,digest=?",
            (&bytes, &digest[..]),
        )
        .unwrap();
    }
    h.acknowledge(1, Cursor(1)).unwrap();
    assert!(!original.is_empty());
    assert_eq!(h.checkpoint_digest(), Err(Error::Unavailable));
}

#[cfg(test)]
#[test]
fn failed_checkpoint_retires_outstanding_tool_leases() {
    let dir = tempfile::tempdir().unwrap();
    let owner = Owner::open_persistent(
        dir.path(),
        Config {
            version: (1, 0),
            principal: "owner".into(),
            policy_revision: 1,
            required: vec![],
        },
    )
    .unwrap();
    let (handle, epoch) = owner
        .session_with_epoch(SessionSpec::Create(SessionKey {
            id: SessionId::new("coding").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let lease = handle.tool_lease(epoch).unwrap();
    let mut store = owner.lock().unwrap();
    store
        .journal
        .as_ref()
        .unwrap()
        .0
        .execute_batch("PRAGMA query_only = ON")
        .unwrap();
    assert!(!lease.revoked());
    assert!(store.persist().is_err());
    assert!(lease.revoked());
}

#[cfg(test)]
#[test]
fn failed_host_confirmation_fences_the_writer_and_reopens_the_committed_receipt() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sdk.sqlite3");
    let fail = Arc::new(AtomicBool::new(false));
    let open = || {
        let fail = fail.clone();
        crate::Sdk::from_private_journal(
            Connection::open(&path).unwrap(),
            Config {
                version: (1, 0),
                principal: "owner".into(),
                policy_revision: 1,
                required: vec![],
            },
            move |_, pending| {
                if pending.is_none() && fail.swap(false, Ordering::SeqCst) {
                    return Err(Error::Unavailable);
                }
                Ok(())
            },
        )
        .unwrap()
    };
    let key = SessionKey {
        id: SessionId::new("personal").unwrap(),
        generation: 1,
    };
    let op = OperationId::new("one").unwrap();
    {
        let sdk = open();
        let session = sdk.local_session(SessionSpec::Create(key.clone())).unwrap();
        let lease = session.tool_lease().unwrap();
        fail.store(true, Ordering::SeqCst);
        let handle = session.automation_handle();
        assert!(matches!(
            handle.submit(TurnRequest {
                operation: op.clone(),
                turn: Turn::Prompt {
                    text: "hello".into(),
                    images: vec![]
                },
            }),
            Err(Error::Unavailable)
        ));
        assert!(lease.revoked());
        assert!(handle.lookup(op.clone()).is_err());
    }
    let sdk = open();
    let session = sdk.local_session(SessionSpec::Resume(key)).unwrap();
    assert!(session.automation_handle().lookup(op).is_ok());
}
