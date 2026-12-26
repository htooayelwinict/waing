// Source files are protected by the reader's admission guards. SQLite opens
// only the private image, so recovery and WAL-index writes stay off-profile.
use super::{
    PackageError, Result,
    binding::BindingState,
    proof::{self, Proof},
    require,
};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{self, File, Permissions},
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{MetadataExt, PermissionsExt},
    path::Path,
};

#[derive(PartialEq, Eq)]
struct Stamp {
    dev: u64,
    ino: u64,
    len: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}
fn stamp(path: &Path) -> Result<Option<Stamp>> {
    let m = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    require(m.is_file())?;
    Ok(Some(Stamp {
        dev: m.dev(),
        ino: m.ino(),
        len: m.len(),
        modified: (m.mtime(), m.mtime_nsec()),
        changed: (m.ctime(), m.ctime_nsec()),
    }))
}
fn copy(source: &Path, dest: &Path, size: u64) -> Result<()> {
    let mut input = File::open(source)?;
    let mut output = File::create_new(dest)?;
    require(io::copy(&mut input, &mut output)? == size)
}
/// SQLite's own rollback journal, or one whose header was never completed.
/// The database is not changed before that header is.
fn rollback(journal: &Path, size: u64) -> Result<()> {
    const MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];
    if size == 0 {
        return Ok(());
    }
    let mut head = [0; 28];
    File::open(journal)?.read_exact(&mut head)?;
    require(head[..8] == MAGIC || head[..12] == [0; 12])?;
    // A journal may end with the name of another file, which SQLite would
    // then delete. Only a transaction over several databases writes that.
    let mut tail = [0; 8];
    let mut file = File::open(journal)?;
    file.seek(SeekFrom::End(-8))?;
    file.read_exact(&mut tail)?;
    require(tail != MAGIC)
}
pub(super) struct Snapshot {
    pub db: Connection,
    _scratch: tempfile::TempDir,
}
impl Snapshot {
    /// A catalog without a proof to judge it. Any journal refuses.
    pub fn capture(path: &Path) -> Result<Self> {
        Self::take(path, false)
    }
    /// An enrolled catalog. A leftover journal is admitted only under a
    /// stable proof, and only if SQLite then restores exactly that state in
    /// the private copy. After an intent the outcome stays unknown, so the
    /// journal is not consulted at all.
    pub fn enrolled(state: &BindingState) -> Result<Self> {
        let path = proof::root(state)?.join(".package-catalog.sqlite3");
        if !Self::leftover(state)? {
            return Self::take(&path, false);
        }
        let evidence = Proof::read(state)?;
        if !evidence.is_stable() {
            return Err(PackageError::Unknown);
        }
        let found = Self::take(&path, true)?;
        evidence.classify(&found.db, state)?;
        Ok(found)
    }
    /// A process died before its commit finished.
    pub fn leftover(state: &BindingState) -> Result<bool> {
        let journal = proof::root(state)?.join(".package-catalog.sqlite3-journal");
        Ok(stamp(&journal)?.is_some())
    }
    fn take(path: &Path, recover: bool) -> Result<Self> {
        let wal = path.with_file_name(".package-catalog.sqlite3-wal");
        let journal = path.with_file_name(".package-catalog.sqlite3-journal");
        let main = stamp(path)?.ok_or(PackageError::Unavailable)?;
        let log = stamp(&wal)?;
        let undo = stamp(&journal)?;
        require(recover || undo.is_none())?;
        let tmp = std::env::temp_dir().canonicalize()?;
        require(!tmp.starts_with(path.parent().ok_or(PackageError::Unavailable)?))?;
        let scratch = tempfile::Builder::new()
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(tmp)?;
        let image = scratch.path().join("inventory");
        copy(path, &image, main.len)?;
        if let Some(w) = &log {
            require(w.len == 0 || w.len >= 32)?;
            copy(&wal, &scratch.path().join("inventory-wal"), w.len)?;
        }
        if let Some(j) = &undo {
            require(log.as_ref().is_none_or(|w| w.len == 0))?;
            rollback(&journal, j.len)?;
            copy(&journal, &scratch.path().join("inventory-journal"), j.len)?;
        }
        let access = if undo.is_some() {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        if stamp(&wal)? != log || stamp(path)? != Some(main) || stamp(&journal)? != undo {
            return Err(PackageError::Busy);
        }
        let db = Connection::open_with_flags(image, access | OpenFlags::SQLITE_OPEN_NO_MUTEX)?;
        // A live log beside a rollback-mode database is an inconsistent pair.
        if log.is_some_and(|w| w.len > 0) {
            require(db.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))? == "wal")?;
        }
        Ok(Self {
            db,
            _scratch: scratch,
        })
    }
}
