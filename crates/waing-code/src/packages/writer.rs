// Internal transaction boundary for catalog-only decisions. The caller must
// authorize and reserve the operation before submitting any effect.
use super::{
    PackageError, Result,
    binding::BindingState,
    proof::{self, Proof, Token},
    require,
    snapshot::Snapshot,
};
#[cfg(test)]
use super::{Scope, Service, binding};
use rusqlite::{Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use sha2::{Digest, Sha256};
use std::{
    fs::File,
    io::{Read, Write},
    path::Path,
};

#[derive(Clone, Copy, PartialEq, Debug)]
pub(super) enum Cut {
    IntentFile,
    IntentRename,
    Armed,
    Committed,
    StableFile,
    StableRename,
    Stable,
    Ack,
    RecoveryFlush,
    #[cfg(test)]
    DuringCommit,
}

pub(super) fn uuid() -> Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    bytes[6] = (bytes[6] & 15) | 64;
    bytes[8] = (bytes[8] & 63) | 128;
    let s = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &s[..8],
        &s[8..12],
        &s[12..16],
        &s[16..20],
        &s[20..]
    ))
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(test)]
    if super::writer_tests::FAIL_DIR_SYNC.get() {
        return Err(PackageError::Unknown);
    }
    File::open(dir)?
        .sync_all()
        .map_err(|_| PackageError::Unknown)
}
fn publish(
    state: &BindingState,
    prior: &Proof,
    next: &Proof,
    observe: &impl Fn(Cut),
) -> Result<()> {
    let dir = proof::root(state)?;
    let arming = next.1 == "intent";
    let sum = format!("{:x}", Sha256::digest(serde_json::to_vec(next)?));
    let mut scratch = tempfile::NamedTempFile::new_in(&dir)?;
    scratch.write_all(&serde_json::to_vec(&(next, sum))?)?;
    scratch.as_file().sync_all()?;
    observe(if arming {
        Cut::IntentFile
    } else {
        Cut::StableFile
    });
    require(Proof::read(state)? == *prior)?;
    scratch
        .persist(dir.join(".package-revision"))
        .map_err(|_| PackageError::Unknown)?;
    observe(if arming {
        Cut::IntentRename
    } else {
        Cut::StableRename
    });
    sync_dir(&dir)?;
    observe(if arming { Cut::Armed } else { Cut::Stable });
    require(Proof::read(state)? == *next)
}

/// Open the catalog for writing. The caller holds the exclusive locks and has
/// proved its state in a private copy.
fn open_live(path: &Path) -> Result<Connection> {
    #[cfg(test)]
    super::parity_packages::limit_writes();
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    // This order matters. `synchronous` loads the schema, and that replays a
    // leftover journal, so the stronger sync must already be on.
    db.execute_batch("PRAGMA fullfsync=ON;")?;
    #[cfg(test)]
    super::parity_packages::hit("fullfsync");
    db.execute_batch("PRAGMA synchronous=FULL;")?;
    Ok(db)
}
fn current(state: &BindingState, evidence: &Proof) -> Result<Token> {
    let snapshot = Snapshot::enrolled(state)?;
    evidence.classify(&snapshot.db, state)
}

#[cfg(test)]
pub(super) fn decide(
    service: &Service,
    op: &str,
    request: &str,
    change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    observe: impl Fn(Cut),
) -> Result<i64> {
    require(!op.trim().is_empty())?;
    let state = binding::inspect_locked(&service.profile, Scope::Global, true)?;
    service.admission.verify(&state)?;
    decide_locked(&state, op, request, change, observe)
}
pub(super) fn decide_locked(
    state: &BindingState,
    op: &str,
    request: &str,
    change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    observe: impl Fn(Cut),
) -> Result<i64> {
    let path = proof::root(&state)?.join(".package-catalog.sqlite3");
    let prior = Proof::read(&state)?;
    let a = current(&state, &prior)?;
    // A prior process may have stopped between rename and directory sync.
    sync_dir(&proof::root(&state)?)?;
    require(Proof::read(&state)? == prior)?;
    let mut db = open_live(&path)?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    require(prior.classify(&tx, &state)? == a)?;
    let existing: Option<(i64, String)> = tx
        .query_row(
            "SELECT seq,request FROM decisions WHERE op=?",
            [op],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((seq, saved)) = existing {
        return if saved == request {
            Ok(seq)
        } else {
            Err(PackageError::Conflict)
        };
    }
    let seq = a.1.checked_add(1).ok_or(PackageError::Unavailable)?;
    let id = uuid()?;
    change(&tx)?;
    tx.execute(
        "INSERT INTO decisions VALUES(?,?,?,?,'ok')",
        rusqlite::params![seq, id, op, request],
    )?;
    let b = proof::token(&tx, &state)?;
    require(b.1 == seq && b.2 == id && b.0 == a.0)?;
    let intent = Proof(2, "intent".into(), a, Some(b.clone()), Some(op.into()));
    publish(&state, &prior, &intent, &observe)?;
    tx.commit().map_err(|_| PackageError::Unknown)?;
    observe(Cut::Committed);
    db.close().map_err(|_| PackageError::Pending)?;
    let stable = Proof::stable(b.clone());
    require(current(&state, &stable)? == b)?;
    publish(&state, &intent, &stable, &observe).map_err(|_| PackageError::Pending)?;
    require(current(&state, &Proof::read(&state)?)? == b)?;
    observe(Cut::Ack);
    Ok(seq)
}

// Only the exact predeclared B can finish an interrupted metadata decision.
// A surviving predecessor under intent is never evidence of rollback.
#[cfg(test)]
pub(super) fn recover(service: &Service, observe: impl Fn(Cut)) -> Result<i64> {
    let state = binding::inspect_locked(&service.profile, Scope::Global, true)?;
    service.admission.verify(&state)?;
    recover_locked(&state, observe)
}
pub(super) fn recover_locked(state: &BindingState, observe: impl Fn(Cut)) -> Result<i64> {
    let root = proof::root(&state)?;
    let path = root.join(".package-catalog.sqlite3");
    let prior = Proof::read(&state)?;
    match current(&state, &prior) {
        Ok(token) => {
            sync_dir(&root)?;
            require(Proof::read(&state)? == prior && current(&state, &prior)? == token)?;
            return Ok(token.1);
        }
        Err(PackageError::Pending) => {}
        Err(other) => return Err(other),
    }
    let target = prior.3.clone().ok_or(PackageError::Conflict)?;
    let wal = root.join(".package-catalog.sqlite3-wal");
    File::open(&path)?.sync_all()?;
    if wal.try_exists()? {
        File::open(wal)?.sync_all()?;
    }
    sync_dir(&root)?;
    observe(Cut::RecoveryFlush);
    let stable = Proof::stable(target.clone());
    require(current(&state, &stable)? == target)?;
    publish(&state, &prior, &stable, &observe).map_err(|_| PackageError::Pending)?;
    require(current(&state, &Proof::read(&state)?)? == target)?;
    Ok(target.1)
}
