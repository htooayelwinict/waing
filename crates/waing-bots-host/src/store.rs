use crate::{Result, fault, ipc};
use waing_bots_wire::{Action, Command, Outcome, Receipt, Request};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde_json::{Value, json};
use std::fs::{File, TryLockError};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

#[cfg(feature = "google")]
pub(crate) struct PollFailure {
    pub(crate) count: u8,
    pub(crate) transient_until: Option<i64>,
    pub(crate) observed: std::time::Instant,
}

#[cfg(feature = "google")]
pub(crate) struct GoogleDownload {
    pub(crate) started: std::time::Instant,
    pub(crate) bot: String,
    pub(crate) account: String,
    pub(crate) generation: i64,
    pub(crate) revision: i64,
    pub(crate) operation: String,
    pub(crate) service: &'static str,
    pub(crate) session: Arc<waing_bots_transport::google::workspace::WorkspaceSession>,
    pub(crate) data: String,
}

mod sidebar;

/// Keep one gate per active key. Dead entries are swept on the next call.
#[derive(Default)]
struct Gates(Mutex<HashMap<String, Weak<Mutex<()>>>>);
impl Gates {
    fn active(&self, key: &str) -> Result<bool> {
        let map = self.0.lock().map_err(|_| fault("storage_error"))?;
        Ok(map.get(key).is_some_and(|entry| entry.strong_count() != 0))
    }

    fn get(&self, key: &str) -> Result<Arc<Mutex<()>>> {
        let mut map = self.0.lock().map_err(|_| fault("storage_error"))?;
        map.retain(|_, v| v.strong_count() != 0);
        if let Some(gate) = map.get(key).and_then(Weak::upgrade) {
            return Ok(gate);
        }
        let gate = Arc::new(Mutex::new(()));
        map.insert(key.to_owned(), Arc::downgrade(&gate));
        Ok(gate)
    }
}

// IPC workers must remain available when a home is being repaired or removed.
fn try_gate(gate: &Mutex<()>) -> Result<MutexGuard<'_, ()>> {
    gate.try_lock().map_err(|e| match e {
        std::sync::TryLockError::WouldBlock => fault("host_busy"),
        std::sync::TryLockError::Poisoned(_) => fault("storage_error"),
    })
}

#[derive(Clone)]
pub struct Host {
    pub(crate) state: PathBuf,
    #[cfg(feature = "google")]
    pub(crate) google_controls: Arc<Mutex<HashMap<String,Weak<ipc::GoogleSignIn>>>>,
    #[cfg(feature = "google")]
    pub(crate) google_poll_delays: Arc<Mutex<HashMap<String, PollFailure>>>,
    #[cfg(feature = "google")]
    pub(crate) gmail_retry_floors: Arc<Mutex<HashMap<String, std::time::Instant>>>,
    #[cfg(feature = "google")]
    pub(crate) google_sheet_writer: Arc<Mutex<()>>,
    #[cfg(feature = "google")]
    pub(crate) google_sessions: Arc<Mutex<std::collections::HashMap<String,
        (i64, Arc<waing_bots_transport::google::workspace::WorkspaceSession>)>>>,
    pub(crate) steering: Arc<Mutex<ipc::steering::Routes>>,
    pub(crate) dispatch: Arc<waing_host::orchestration::scheduling::Dispatch>,
    pub(crate) work_permits: Arc<Mutex<ipc::coding_runtime::Pending>>,
    pub(crate) team_session: Arc<Mutex<Option<Arc<crate::sharing::account::Binding>>>>,
    pub(crate) connector_sdk: Arc<Mutex<Weak<waing_core::Sdk>>>,
    pub(crate) db: Arc<Mutex<Connection>>,
    database_file: Arc<File>,
    pub(crate) roster_id: String,
    pending_sync: Arc<AtomicBool>,
    verified_version: Arc<AtomicI64>,
    recoveries: Arc<Gates>,
    pub(crate) archive_upload: Arc<Mutex<Option<crate::ipc::sharing::transfer::Upload>>>,
    pub(crate) avatar_uploads: Arc<Mutex<std::collections::HashMap<String,crate::ipc::identity::transfer::Upload>>>,
    pub(crate) skill_projects: Arc<Mutex<crate::ipc::identity::projects::Registry>>,
    #[cfg(feature = "google")]
    pub(crate) google_uploads: Arc<Mutex<HashMap<String,crate::ipc::GoogleUpload>>>,
    #[cfg(feature = "google")]
    pub(crate) google_downloads: Arc<Mutex<std::collections::HashMap<String,GoogleDownload>>>,
    pub(crate) recovery_limits: Arc<Mutex<(usize, std::time::Duration)>>,
    pub(crate) starts: Arc<std::sync::RwLock<()>>,
    operations: Arc<Gates>,
    homes: Arc<Gates>,
    pub(crate) instance: String,
    pub(crate) lock: Arc<Mutex<File>>,
    pub(crate) directory: Arc<File>,
}

// During commit the record contains the accepted head followed by the
// proposed head. Recovery must match one of these exact journal histories.
#[cfg(test)]
thread_local! {
    static OPENED_CHECKPOINT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const {std::cell::RefCell::new(None)};
}

fn read_checkpoint(state: &Path) -> Result<Option<(Vec<u8>, File)>> {
    for _ in 0..4 {
        let mut file = match std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(state.join("roster.id"))
        {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other.map_err(|_| fault("access_denied"))?,
        };
        #[cfg(test)]
        if let Some(f) = OPENED_CHECKPOINT.take() {
            f();
        }
        let meta = file.metadata().map_err(|_| fault("storage_error"))?;
        if meta.nlink() == 0 {
            continue;
        }
        if !meta.is_file()
            || meta.uid() != nix::unistd::geteuid().as_raw()
            || meta.nlink() != 1
            || meta.mode() & 0o077 != 0
        {
            return Err(fault("access_denied"));
        }
        if !matches!(meta.len(), 104 | 208) {
            return Err(fault("storage_error"));
        }
        let mut bytes = vec![0; meta.len() as usize];
        if file.read_exact(&mut bytes).is_err() {
            return Err(fault("storage_error"));
        }
        return Ok(Some((bytes, file)));
    }
    Err(fault("storage_error"))
}

fn operation_history(previous: &[u8], operation_id: &str, digest: &str, result: &str) -> String {
    use sha2::{Digest, Sha256};
    // The previous history and request digest are fixed-width. The result
    // includes any generated bot ID and must distinguish independent forks.
    let mut hash = Sha256::new();
    hash.update(previous);
    hash.update((operation_id.len() as u64).to_be_bytes());
    hash.update(operation_id.as_bytes());
    hash.update(digest.as_bytes());
    hash.update(result.as_bytes());
    format!("{:x}", hash.finalize())
}

#[cfg(test)]
thread_local! {static CHECKPOINT_COUNT:std::cell::Cell<usize>=const {std::cell::Cell::new(0)};}

fn checkpoint(db: &Connection, id: &str, revision: i64) -> Result<[u8; 104]> {
    #[cfg(test)]
    CHECKPOINT_COUNT.set(CHECKPOINT_COUNT.get() + 1);
    let mut record = [0; 104];
    record[..32].copy_from_slice(id.as_bytes());
    record[32..40].copy_from_slice(&revision.to_be_bytes());
    if revision != 0 {
        let (digest, result, history, previous,operation_id): (String, String, String, Option<String>,String) = db
            .query_row(
                "SELECT op.digest,op.result,op.history,prev.history,op.operation_id FROM operations op
                 LEFT JOIN operations prev ON prev.revision=op.revision-1 WHERE op.revision=?1",
                [revision],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?,r.get(4)?)),
            )
            .map_err(storage)?;
        let previous = match previous.as_deref() {
            None if revision == 1 => &[0u8; 64][..],
            Some(value) if value.len() == 64 => value.as_bytes(),
            _ => return Err(fault("storage_error")),
        };
        if history != operation_history(previous, &operation_id, &digest, &result) {
            return Err(fault("storage_error"));
        }
        record[40..].copy_from_slice(history.as_bytes());
    }
    Ok(record)
}

#[cfg(test)]
thread_local! {static FAIL_CHECKPOINT_SYNC:std::cell::Cell<bool> = const { std::cell::Cell::new(false) };}

fn sync_checkpoint(directory: &File) -> Result<()> {
    #[cfg(test)]
    if FAIL_CHECKPOINT_SYNC.get() {
        return Err(fault("storage_error"));
    }
    directory.sync_all().map_err(|_| fault("storage_error"))
}

fn verify_roster(
    state: &Path,
    directory: &File,
    db: &Connection,
    pinned: Option<&str>,
    prior: bool,
    pending_sync: &AtomicBool,
    read_only: bool,
) -> Result<String> {
    let (id, revision): (String, i64) = db
        .query_row(
            "SELECT roster_id, revision FROM settings WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(storage)?;
    if id.len() != 32
        || !id.bytes().all(|v| v.is_ascii_hexdigit())
        || pinned.is_some_and(|expected| expected != id)
        || revision < 0
    {
        return Err(fault("storage_error"));
    }
    let current = checkpoint(db, &id, revision)?;
    let old = match read_checkpoint(state)? {
        Some((saved, _)) if saved == current => {
            if pending_sync.load(Ordering::Relaxed) {
                if read_only { return Err(fault("storage_error")); }
                sync_checkpoint(directory)?;
                pending_sync.store(false, Ordering::Relaxed);
            }
            return Ok(id);
        }
        Some((saved, file))
            if saved.len() == 208
                && (saved[..104] == current
                    || (revision > 0
                        && saved[104..] == current
                        && saved[..104] == checkpoint(db, &id, revision - 1)?)) =>
        {
            Some(file)
        }
        None if !prior && revision == 0 => None,
        _ => return Err(fault("storage_error")),
    };
    if read_only { return Err(fault("storage_error")); }
    publish_checkpoint(state, directory, old, &current)?;
    pending_sync.store(true, Ordering::Relaxed);
    sync_checkpoint(directory)?;
    pending_sync.store(false, Ordering::Relaxed);
    Ok(id)
}

fn publish_checkpoint(
    state: &Path,
    directory: &File,
    old: Option<File>,
    current: &[u8],
) -> Result<()> {
    let io_error = |_| fault("storage_error");
    let mut tmp = tempfile::NamedTempFile::new_in(ipc::short_path(directory)?).map_err(io_error)?;
    tmp.write_all(current).map_err(io_error)?;
    tmp.as_file().sync_all().map_err(io_error)?;
    let path = state.join("roster.id");
    if let Some(old) = old {
        let saved = old.metadata().map_err(io_error)?;
        let live = path.symlink_metadata().map_err(io_error)?;
        if (saved.dev(), saved.ino()) != (live.dev(), live.ino()) || live.nlink() != 1 {
            return Err(fault("storage_error"));
        }
        tmp.persist(&path).map_err(|_| fault("storage_error"))?;
    } else {
        tmp.persist_noclobber(&path)
            .map_err(|_| fault("storage_error"))?;
    }
    Ok(())
}

pub(crate) fn profile_id(state: &Path) -> Result<[u8; 32]> {
    let (saved, _) = read_checkpoint(state)?.ok_or_else(|| fault("storage_error"))?;
    saved[..32].try_into().map_err(|_| fault("storage_error"))
}

pub(crate) fn check_roster(state: &Path, expected: &str) -> Result<()> {
    match read_checkpoint(state)? {
        Some((saved, _)) if &saved[..32] == expected.as_bytes() => Ok(()),
        _ => Err(fault("stale_revision")),
    }
}

pub fn open(root: &Path, dedicated: bool) -> Result<Host> {
    let (state, directory) = ipc::pin_state(root, dedicated)?;
    // The record file can be removed while the host is live. The pinned
    // directory remains exclusive even after a rename or record replacement.
    directory.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => fault("host_running"),
        TryLockError::Error(_) => fault("access_denied"),
    })?;
    let lock = ipc::private_file(&state.join("host.lock"))?;
    ipc::check_endpoint(&state)?;
    let db_path = state.join("bots.sqlite3");
    // An existing endpoint record or homes directory belongs to a prior
    // roster. Never create a fresh operation journal beside that state.
    let prior = !matches!(state.join("roster.id").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        || lock.metadata().map_err(|_| fault("storage_error"))?.len() != 0
        || !matches!(state.join("homes").symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound);
    if prior && !db_path.symlink_metadata().is_ok_and(|meta| meta.len() != 0) {
        return Err(fault("storage_error"));
    }
    let database_file = Arc::new(ipc::private_file(&db_path)?);
    ipc::check_database(&state, &database_file)?;
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let mut db = crate::local_db::open(&db_path, flags).map_err(storage)?;
    ipc::check_database(&state, &database_file)?;
    db.execute_batch("PRAGMA synchronous=EXTRA;")
        .map_err(storage)?;
    if prior
        && db
            .query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
            .map_err(storage)?
            == 0
    {
        return Err(fault("storage_error"));
    }
    migrate(&mut db).map_err(|_| fault("migration_failed"))?;
    // Reestablish durability after a previous process lost the directory sync.
    let pending_sync = Arc::new(AtomicBool::new(true));
    let roster_id = verify_roster(&state, &directory, &db, None, prior, &pending_sync, false)?;
    // Journal mode persists across opens. Leave incompatible databases alone.
    let mode: String = db
        .query_row("PRAGMA journal_mode=DELETE", [], |r| r.get(0))
        .map_err(storage)?;
    if mode != "delete" {
        return Err(fault("storage_error"));
    }
    let instance = db
        .query_row("SELECT lower(hex(randomblob(16)))", [], |row| row.get(0))
        .map_err(|_| fault("storage_error"))?;
    let host = Host {
        state,
        #[cfg(feature = "google")]
        google_controls: Arc::default(),
        #[cfg(feature = "google")]
        google_poll_delays: Arc::default(),
        #[cfg(feature = "google")]
        gmail_retry_floors: Arc::default(),
        #[cfg(feature = "google")]
        google_sheet_writer: Arc::default(),
        #[cfg(feature = "google")]
        google_sessions: Arc::default(),
        steering: Arc::default(),
        dispatch: Arc::new(waing_host::orchestration::scheduling::Dispatch::new(8)),
        work_permits: Arc::default(),
        team_session: Arc::default(),
        connector_sdk: Arc::default(),
        db: Arc::new(Mutex::new(db)),
        database_file,
        roster_id,
        pending_sync,
        verified_version: Arc::new(AtomicI64::new(-1)),
        recoveries: Arc::default(),
        archive_upload: Arc::default(),
        avatar_uploads: Arc::default(),
        skill_projects: Arc::default(),
        #[cfg(feature = "google")]
        google_uploads: Arc::default(),
        #[cfg(feature = "google")]
        google_downloads: Arc::default(),
        recovery_limits: Arc::new(Mutex::new((
            64 * 1024 * 1024,
            std::time::Duration::from_secs(60),
        ))),
        starts: Arc::default(),
        operations: Arc::default(),
        homes: Arc::default(),
        instance,
        lock: Arc::new(Mutex::new(lock)),
        directory: Arc::new(directory),
    };
    // The exclusive roster lock is held and no worker can yet start a memory turn.
    host.abandon_runs(crate::imports::now_ms())?;
    host.resume_pending()?;
    Ok(host)
}

fn migrate(db: &mut Connection) -> rusqlite::Result<()> {
    let transaction = db.transaction()?;
    match transaction.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))? {
        0 => transaction.execute_batch(include_str!("migrations/001.sql"))?,
        1 => (),
        _ => return Err(rusqlite::Error::InvalidQuery),
    }
    transaction.prepare("SELECT enabled, revision, roster_id FROM settings WHERE id=1")?;
    transaction
        .prepare("SELECT id, name, paused, revision, active_work, home_identity FROM bots")?;
    transaction
        .prepare("SELECT operation_id, digest, revision, result, history FROM operations")?;
    transaction.prepare(
        "SELECT id, change, home_identity, operation_id,parent_inode,emptied FROM home_changes",
    )?;
    transaction.execute_batch(
        "CREATE TABLE IF NOT EXISTS bots_team_block(id INTEGER PRIMARY KEY CHECK(id=1));
         CREATE TABLE IF NOT EXISTS engine_principals(
             session TEXT PRIMARY KEY NOT NULL,bot TEXT NOT NULL,principal TEXT NOT NULL,
             chat INTEGER NOT NULL DEFAULT 0,preparing INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS removed_bots(id TEXT PRIMARY KEY NOT NULL);
         CREATE TABLE IF NOT EXISTS bot_setup_origins(bot TEXT PRIMARY KEY NOT NULL, home TEXT);
         CREATE TRIGGER IF NOT EXISTS remove_setup_origin AFTER DELETE ON bots BEGIN
             DELETE FROM bot_setup_origins WHERE bot=OLD.id;
         END;",
    )?;
    transaction.commit()
}

fn storage(_: rusqlite::Error) -> waing_bots_wire::Fault {
    fault("storage_error")
}

/// Owner-only facts read from one durable host snapshot. Outstanding work
/// includes an ambiguous dispatch until a refusal or a terminal is recorded.
#[derive(Debug)]
pub struct BotStatus {
    pub enabled: bool,
    pub paused: bool,
    pub unfinished: i64,
    pub revision: i64,
}

fn local_owner(actor: &waing_bots_wire::Actor) -> bool {
    actor.role == "owner"
        && actor.person == "owner"
        && actor.tenant == "local"
        && actor.origin == "terminal"
        && actor.host == "local"
}

pub(crate) fn settings(db: &Connection) -> Result<(bool, i64)> {
    db.query_row(
        "SELECT enabled AND NOT EXISTS(SELECT 1 FROM bots_team_block),revision FROM settings WHERE id=1",
        [], |r| Ok((r.get(0)?,r.get(1)?)),
    ).map_err(storage)
}

pub(crate) fn require_switch(db: &Connection) -> Result<()> {
    if !settings(db)?.0 {
        return Err(fault("bots_disabled"));
    }
    Ok(())
}

pub(crate) fn require_enabled(db: &Connection, bot: &str) -> Result<()> {
    require_switch(db)?;
    match db
        .query_row("SELECT paused FROM bots WHERE id=?", [bot], |r| {
            r.get::<_, bool>(0)
        })
        .optional()
        .map_err(storage)?
    {
        Some(false) => Ok(()),
        Some(true) => Err(fault("bot_paused")),
        None => Err(fault("bot_missing")),
    }
}

// Structured SDK sessions can run without a roster. A removed roster bot
// must never fall back to that path, including when it was the final bot.
pub(crate) fn require_dispatch(db: &Connection, bot: &str) -> Result<()> {
    match require_enabled(db, bot) {
        Err(e) if e.code == "bot_missing" => {
            let retired: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM removed_bots WHERE id=?)",
                    [bot],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if retired { Err(e) } else { Ok(()) }
        }
        other => other,
    }
}

// Optional subsystems install their schemas lazily. A failed query is never idle.
pub(crate) fn has_table(db: &Connection, table: &str) -> Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?)",
        [table],
        |r| r.get(0),
    )
    .map_err(storage)
}

pub(crate) fn unfinished(db: &Connection, bot: &str) -> Result<i64> {
    let installed = |table: &str| has_table(db, table);
    let mut work = 0_i64;
    if installed("engine_intents")? {
        // A chat/first-job reservation and its engine intent refer to the
        // same operation. Keep counting the outer claim until it settles.
        let mut sql = String::from("SELECT count(*) FROM engine_intents i
             LEFT JOIN engine_principals p ON p.session=i.session
             WHERE i.refusal IS NULL AND coalesce(p.bot,json_extract(i.body,'$.actor.bot'))=?
             AND json_extract(i.body,'$.request.method') IS NOT 'cancel'
             AND NOT EXISTS(SELECT 1 FROM engine_events e WHERE e.session=i.session
                 AND e.generation=i.generation AND e.op=i.op AND e.kind IN ('settled','cancelled'))");
        if installed("bot_chat_messages")? {
            sql.push_str(
                " AND NOT EXISTS(SELECT 1 FROM bot_chat_messages m
                WHERE m.session=i.session AND m.id=i.op AND m.state='claimed')",
            );
        }
        if installed("bot_first_run")? {
            sql.push_str(
                " AND NOT EXISTS(SELECT 1 FROM bot_first_run j
                WHERE j.home=i.session AND j.operation=i.op AND j.state IN ('pending','accepted'))",
            );
        }
        work = db.query_row(&sql, [bot], |r| r.get(0)).map_err(storage)?;
    }
    if installed("bot_chat_messages")? {
        work += db
            .query_row(
                "SELECT count(*) FROM bot_chat_messages WHERE bot=? AND state='claimed'",
                [bot],
                |r| r.get::<_, i64>(0),
            )
            .map_err(storage)?;
    }
    if installed("thread_cards")? {
        work += db
            .query_row(
                "SELECT count(*) FROM thread_cards c JOIN thread_members m USING(thread,session)
                 WHERE m.bot=? AND c.state IN ('admitted','stopping','uncertain')",
                [bot],
                |r| r.get::<_, i64>(0),
            )
            .map_err(storage)?;
    }
    Ok(work)
}

impl Host {
    /// Supplied by the trusted policy service, never by a bot request.
    /// Removing the team restriction restores the saved personal choice.
    pub fn set_team_blocked(&self, blocked: bool) -> Result<()> {
        let _stop = self.starts.try_write().map_err(|_| fault("host_busy"))?;
        self.connection()?
            .execute(
                if blocked {
                    "INSERT OR IGNORE INTO bots_team_block VALUES(1)"
                } else {
                    "DELETE FROM bots_team_block"
                },
                [],
            )
            .map_err(storage)?;
        Ok(())
    }

    pub fn bot_status(&self, actor: &waing_bots_wire::Actor) -> Result<BotStatus> {
        if !local_owner(actor) {
            return Err(fault("access_denied"));
        }
        let mut db = self.connection()?;
        let tx = db.transaction().map_err(storage)?;
        let (enabled, revision) = settings(&tx)?;
        let (paused, active): (bool, i64) = tx
            .query_row(
                "SELECT paused,active_work FROM bots WHERE id=?",
                [&actor.bot],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage)?
            .ok_or_else(|| fault("bot_missing"))?;
        let unfinished = active
            .checked_add(unfinished(&tx, &actor.bot)?)
            .ok_or_else(|| fault("storage_error"))?;
        Ok(BotStatus {
            enabled,
            paused,
            unfinished,
            revision,
        })
    }

    /// Scheduled callers check again at delivery. Never create or repair a
    /// missing directory while checking whether a background run may start.
    pub fn check_bot_start(&self, bot: &str) -> Result<()> {
        let identity = {
            let db = self.connection()?;
            require_enabled(&db, bot)?;
            db.query_row("SELECT home_identity FROM bots WHERE id=?", [bot], |r| {
                r.get::<_, Option<String>>(0)
            })
            .map_err(storage)?
            .ok_or_else(|| fault("home_conflict"))?
        };
        let parent = crate::homes::home_parent(&self.state, false)?;
        let dir = crate::homes::validate_update(&self.state, &parent, bot)?;
        if crate::homes::home_key(&parent, &dir)? != identity {
            return Err(fault("home_conflict"));
        }
        require_enabled(&*self.connection()?, bot)
    }
}

fn bot(row: &rusqlite::Row<'_>) -> rusqlite::Result<Value> {
    Ok(
        json!({"id":row.get::<_,String>(0)?,"name":row.get::<_,String>(1)?,
        "paused":row.get::<_,bool>(2)?,"revision":row.get::<_,i64>(3)?}),
    )
}

fn lookup(db: &Connection, id: &str) -> Result<Option<Value>> {
    db.query_row(
        "SELECT id,name,paused,revision FROM bots WHERE id=?1",
        [id],
        bot,
    )
    .optional()
    .map_err(storage)
}

fn name(value: &str) -> Result<&str> {
    let value = value.trim();
    if value.chars().any(char::is_control) || value.encode_utf16().count() > 64 {
        return Err(fault("invalid_name"));
    }
    Ok(value)
}

// Match Orca src/main/bots/bot-free-name.ts and src/shared/bot-types.ts:
// both use toLowerCase(), which keeps final sigma distinct from sigma.
fn free_name(db: &Connection, requested: &str, except: Option<&str>) -> Result<String> {
    let value = name(requested)?;
    let mut query = db
        .prepare("SELECT name FROM bots WHERE id IS NOT ?1")
        .map_err(storage)?;
    let used = query
        .query_map([except], |r| Ok(r.get::<_, String>(0)?.to_lowercase()))
        .map_err(storage)?
        .collect::<rusqlite::Result<std::collections::HashSet<_>>>()
        .map_err(storage)?;
    if !value.is_empty() {
        if used.contains(&value.to_lowercase()) {
            return Err(fault("bot_name_taken"));
        }
        return Ok(value.into());
    }
    if except.is_some() {
        return Err(fault("invalid_name"));
    }
    let mut next = "New bot".to_owned();
    let mut n = 2;
    while used.contains(&next.to_lowercase()) {
        next = format!("New bot {n}");
        n += 1;
    }
    Ok(next)
}

fn change(
    db: &Connection,
    req: &Request,
    enabled: bool,
    revision: i64,
    target: &str,
    home_identity: Option<&str>,
) -> Result<Value> {
    let id = req.target();
    let (id, kind) = match req.action() {
        Action::Create => {
            if !enabled {
                return Err(fault("bots_disabled"));
            }
            let value = free_name(db, req.name().ok_or_else(|| fault("invalid_name"))?, None)?;
            db.execute(
                "INSERT INTO bots(id,name,revision) VALUES(?1,?2,?3)",
                params![target, value, revision],
            )
            .map_err(storage)?;
            let id = target.to_owned();
            (id, "create")
        }
        Action::Update => {
            if lookup(db, id)?.is_none() {
                return Err(fault("bot_missing"));
            }

            let value = req.name().map(|n| free_name(db, n, Some(id))).transpose()?;
            let updated = db
                .execute(
                    "UPDATE bots SET name=coalesce(?1,name), paused=coalesce(?2,paused),
                 revision=?3 WHERE id=?4",
                    params![value, req.paused(), revision, id],
                )
                .map_err(storage)?;
            if updated == 0 {
                return Err(fault("bot_missing"));
            }
            (id.to_owned(), "update")
        }
        Action::Delete => {
            if unfinished(db, id)? != 0 {
                return Err(fault("work_active"));
            }
            let changed = db
                .execute("DELETE FROM bots WHERE id=?1 AND active_work=0", [id])
                .map_err(storage)?;
            if changed == 0 {
                return Err(fault(if lookup(db, id)?.is_some() {
                    "work_active"
                } else {
                    "bot_missing"
                }));
            }
            db.execute("INSERT INTO removed_bots VALUES(?)", [id])
                .map_err(storage)?;
            if req.delete_folder() == Some(true) {
                let identity = home_identity.ok_or_else(|| fault("home_conflict"))?;
                db.execute(
                    "INSERT INTO home_changes(id,change,home_identity,operation_id) VALUES(?1,'delete',?2,?3)",
                    params![id, identity,req.operation_id()],
                )
                .map_err(storage)?;
            }
            return Ok(json!({"deleted":true}));
        }
        Action::Settings => {
            db.execute("UPDATE settings SET enabled=?1 WHERE id=1", [req.enabled()])
                .map_err(storage)?;
            return Ok(json!({"enabled":req.enabled()}));
        }
        Action::List => return Err(fault("invalid_request")),
    };
    db.execute(
        "INSERT INTO home_changes(id,change,operation_id,home_identity) VALUES(?1,?2,?3,?4)",
        params![id, kind, req.operation_id(), home_identity],
    )
    .map_err(storage)?;
    Ok(json!({"bot":lookup(db,&id)?}))
}

impl Host {
    /// Each new recovery snapshots these per-session limits, including on existing clones.
    pub fn set_recovery_limits(&self, bytes: usize, timeout: std::time::Duration) -> Result<()> {
        *self
            .recovery_limits
            .lock()
            .map_err(|_| fault("storage_error"))? = (bytes, timeout);
        Ok(())
    }

    pub(crate) fn with_recovery<T>(
        &self,
        session: &str,
        work: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        let gate = self.recoveries.get(session)?;
        let _guard = gate.try_lock().map_err(|e| match e {
            std::sync::TryLockError::WouldBlock => fault("session_busy"),
            std::sync::TryLockError::Poisoned(_) => fault("storage_error"),
        })?;
        work()
    }

    fn verify_journal(&self, db: &Connection) -> Result<()> {
        self.check_journal(db, false)
    }

    fn check_journal(&self, db: &Connection, read_only: bool) -> Result<()> {
        // SQLite changes data_version for commits made by other connections.
        // Authenticate the whole index on open and whenever it changes externally.
        let version: i64 = db
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(storage)?;
        if self.verified_version.load(Ordering::Relaxed) != version {
            let head: i64 = db
                .query_row("SELECT revision FROM settings WHERE id=1", [], |r| r.get(0))
                .map_err(storage)?;
            let mut query = db.prepare("SELECT revision,operation_id,digest,result,history FROM operations ORDER BY revision").map_err(storage)?;
            let mut rows = query.query([]).map_err(storage)?;
            let mut previous = vec![0; 64];
            let mut count = 0;
            while let Some(row) = rows.next().map_err(storage)? {
                count += 1;
                let history = operation_history(
                    &previous,
                    &row.get::<_, String>(1).map_err(storage)?,
                    &row.get::<_, String>(2).map_err(storage)?,
                    &row.get::<_, String>(3).map_err(storage)?,
                );
                if row.get::<_, i64>(0).map_err(storage)? != count
                    || row.get::<_, String>(4).map_err(storage)? != history
                {
                    return Err(fault("storage_error"));
                }
                previous = history.into_bytes();
            }
            if count != head {
                return Err(fault("storage_error"));
            }
            self.verified_version.store(version, Ordering::Relaxed);
        }
        verify_roster(
            &self.state,
            &self.directory,
            db,
            Some(&self.roster_id),
            true,
            &self.pending_sync,
            read_only,
        )
        .map(drop)
    }

    pub(crate) fn connection(&self) -> Result<MutexGuard<'_, Connection>> {
        let db = self.db.lock().map_err(|_| fault("storage_error"))?;
        ipc::check_database(&self.state, &self.database_file)?;
        self.verify_journal(&db)?;
        Ok(db)
    }

    /// Status must never complete an interrupted roster publication.
    #[cfg(feature = "google")]
    pub(crate) fn status_connection(&self) -> Result<MutexGuard<'_, Connection>> {
        let db = self.db.lock().map_err(|_| fault("storage_error"))?;
        ipc::check_database(&self.state, &self.database_file)?;
        self.check_journal(&db, true)?;
        Ok(db)
    }

    fn prior_operation(&self, id: &str) -> Result<Option<(String, i64, String)>> {
        let mut db = self.connection()?;
        let tx = db.transaction().map_err(storage)?;
        let row: Option<(String, i64, String)> = tx
            .query_row(
                "SELECT digest,revision,result FROM operations WHERE operation_id=?1",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(storage)?;
        if let Some((_, revision, _)) = &row {
            // Authenticate the requested result through to the external head
            // in the same SQLite snapshot as the replay lookup.
            self.verify_journal(&tx)?;
            let head: i64 = tx
                .query_row("SELECT revision FROM settings WHERE id=1", [], |r| r.get(0))
                .map_err(storage)?;
            if *revision < 1 || *revision > head {
                return Err(fault("storage_error"));
            }
            // The full index is already authenticated at this data_version.
            checkpoint(&tx, &self.roster_id, *revision)?;
        }
        Ok(row)
    }

    // No database or global host lock may be held while inspecting a home.
    fn prepare(&self, req: &Request) -> Result<(Option<File>, Option<File>)> {
        if matches!(req.action(), Action::List | Action::Settings) {
            return Ok((None, None));
        }
        let id = req.target();
        let db = self.connection()?;
        let (enabled, revision) = settings(&db)?;
        if revision as u64 != req.expected_revision() {
            return Err(fault("stale_revision"));
        }
        if req.action() == &Action::Create {
            drop(db);
            if !enabled {
                return Err(fault("bots_disabled"));
            }
            return Ok((Some(crate::homes::prepare_creation(&self.state)?), None));
        }
        let active: Option<i64> = db
            .query_row("SELECT active_work FROM bots WHERE id=?1", [id], |r| {
                r.get(0)
            })
            .optional()
            .map_err(storage)?;
        drop(db);
        self.reconcile(Some(id), None)?;
        let active = active.ok_or_else(|| fault("bot_missing"))?;
        if req.action() == &Action::Update {
            let parent = crate::homes::home_parent(&self.state, false)?;
            let child = crate::homes::validate_update(&self.state, &parent, id)?;
            return Ok((Some(parent), Some(child)));
        } else if active != 0 {
            return Err(fault("work_active"));
        } else if req.delete_folder() == Some(true) {
            let parent = crate::homes::home_parent(&self.state, false)?;
            let child = crate::homes::preflight(&self.state, &parent, id)?;
            return Ok((Some(parent), Some(child)));
        }
        Ok((None, None))
    }

    pub fn apply(&self, cmd: Command) -> Outcome {
        self.execute(cmd).map(|(receipt, _)| receipt)
    }

    pub(crate) fn execute(&self, cmd: Command) -> Result<(Receipt, Value)> {
        self.execute_from(cmd, false)
    }

    pub(crate) fn execute_owner_command(&self, cmd: Command) -> Result<(Receipt, Value)> {
        self.execute_from(cmd, true)
    }

    fn execute_from(&self, cmd: Command, owner_command: bool) -> Result<(Receipt, Value)> {
        let mut committed = false;
        self.execute_inner(cmd, &mut committed, owner_command)
            .map_err(|mut error| {
                error.committed = committed;
                error
            })
    }

    fn execute_inner(&self, cmd: Command, committed: &mut bool, owner_command: bool) -> Result<(Receipt, Value)> {
        let req = &cmd.request;
        if !local_owner(&cmd.actor) || cmd.actor.bot != req.target() {
            return Err(fault("access_denied"));
        }
        // Fixed lock order: one operation, one home, then short database sections.
        let operation = self.operations.get(req.operation_id())?;
        let _operation = try_gate(&operation)?;
        let prior = self.prior_operation(req.operation_id())?;
        let digest = cmd.digest();
        let replay = if let Some((previous, revision, result)) = prior {
            if previous != digest {
                return Err(fault("operation_conflict"));
            }
            let mut view: Value =
                serde_json::from_str(&result).map_err(|_| fault("storage_error"))?;
            if let Some(object) = view.as_object_mut() {
                object.shift_remove("authorized_home");
            }
            Some((revision as u64, view))
        } else {
            None
        };
        let target: String = if req.action() == &Action::Create {
            match &replay {
                Some((_, view)) => view["bot"]["id"]
                    .as_str()
                    .ok_or_else(|| fault("storage_error"))?
                    .to_owned(),
                None => self
                    .connection()?
                    .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
                    .map_err(storage)?,
            }
        } else {
            req.target().to_owned()
        };
        let gate = if matches!(req.action(), Action::List | Action::Settings) {
            None
        } else {
            Some(self.homes.get(&target)?)
        };
        let _home = gate.as_ref().map(|g| try_gate(g)).transpose()?;
        if let Some((revision, view)) = replay {
            *committed = true;
            self.reconcile(None, Some(req.operation_id()))?;
            return Ok((cmd.receipt("accepted", revision, revision)?, view));
        }
        let (parent, child) = self.prepare(req)?;
        let home_identity = parent
            .as_ref()
            .zip(child.as_ref())
            .map(|(p, c)| crate::homes::home_key(p, c))
            .transpose()?;
        #[cfg(test)]
        if let Some(f) = crate::homes::AFTER_PREPARATION.take() {
            f();
        }
        let verify = || {
            if let (Some(p), Some(c)) = (&parent, &child) {
                crate::homes::verify_home(&self.state, p, &target, c)?;
            }
            parent
                .as_ref()
                .map(|p| crate::homes::verify_parent(&self.state, p))
                .transpose()
        };
        if let Some(key) = &home_identity {
            let saved: Option<String> = self
                .connection()?
                .query_row(
                    "SELECT home_identity FROM bots WHERE id=?1",
                    [&target],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if saved.as_ref() != Some(key) {
                return Err(fault("home_conflict"));
            }
        }
        let parent_inode = verify()?;
        // Linearize a switch or pause with the short, authenticated dispatch
        // write. No database lock is held while the runner reads the frame.
        let stop = if req.action() == &Action::Settings || req.paused().is_some() {
            Some(self.starts.try_write().map_err(|_| fault("host_busy"))?)
        } else {
            None
        };
        let mut db = self.connection()?;
        let tx = db.transaction().map_err(storage)?;
        self.verify_journal(&tx)?;
        let (enabled, current) = settings(&tx)?;
        let current = current as u64;
        if req.action() == &Action::List {
            if req.after().is_some() && req.expected_revision() != current {
                return Err(fault("stale_revision"));
            }
            const PAGE: usize = 256;
            let mut query = tx
                .prepare("SELECT id,name,paused,revision,rowid FROM bots WHERE rowid>?1 ORDER BY rowid LIMIT ?2")
                .map_err(storage)?;
            let mut rows = query
                .query(params![req.after().unwrap_or(0) as i64, PAGE as i64 + 1])
                .map_err(storage)?;
            let mut bots = Vec::new();
            let mut last = 0_i64;
            let mut more = false;
            while let Some(row) = rows.next().map_err(storage)? {
                if bots.len() == PAGE {
                    more = true;
                    break;
                }
                bots.push(bot(row).map_err(storage)?);
                last = row.get(4).map_err(storage)?;
            }
            let mut view = json!({"bots":bots,"enabled":enabled,"host":{"instance":self.instance},"roster_id":self.roster_id});
            if more {
                view["next"] = last.into();
            }
            return Ok((cmd.receipt("accepted", current, current)?, view));
        }
        if req.expected_revision() != current {
            return Err(fault("stale_revision"));
        }
        let revision = i64::try_from(current + 1).map_err(|_| fault("storage_error"))?;
        let result = change(
            &tx,
            req,
            enabled,
            revision,
            &target,
            home_identity.as_deref(),
        )?;
        // Imports and proposals use the same roster mutation internally.
        // Only direct owner creation can invite the local setup greeting.
        if owner_command && req.action() == &Action::Create {
            tx.execute("INSERT INTO bot_setup_origins(bot) VALUES(?)", [&target]).map_err(storage)?;
        }
        tx.execute("UPDATE settings SET revision=?1 WHERE id=1", [revision])
            .map_err(storage)?;
        let previous = checkpoint(&tx, &self.roster_id, revision - 1)?;
        let mut journal_result = result.clone();
        if req.action() == &Action::Delete && req.delete_folder() == Some(true) {
            journal_result["authorized_home"] = json!([target, home_identity]);
        }
        let serialized = waing_bots_wire::canonical(&journal_result);
        let history = operation_history(&previous[40..], req.operation_id(), &digest, &serialized);
        tx.execute(
            "INSERT INTO operations VALUES(?1,?2,?3,?4,?5)",
            params![req.operation_id(), digest, revision, serialized, history],
        )
        .map_err(storage)?;
        if let Some(inode) = parent_inode {
            tx.execute(
                "UPDATE home_changes SET parent_inode=?1 WHERE operation_id=?2",
                params![inode, req.operation_id()],
            )
            .map_err(storage)?;
            verify()?;
        }
        ipc::check_database(&self.state, &self.database_file)?;
        let next = checkpoint(&tx, &self.roster_id, revision)?;
        let (saved, file) = read_checkpoint(&self.state)?.ok_or_else(|| fault("storage_error"))?;
        if saved != previous {
            return Err(fault("storage_error"));
        }
        publish_checkpoint(
            &self.state,
            &self.directory,
            Some(file),
            &[previous, next].concat(),
        )?;
        self.directory
            .sync_all()
            .map_err(|_| fault("storage_error"))?;
        tx.commit().map_err(storage)?;
        *committed = true;
        drop(stop);
        self.verify_journal(&db)?;
        drop(db);
        #[cfg(test)]
        if let Some(f) = AFTER_COMMIT.take() {
            f();
        }
        self.reconcile(None, Some(req.operation_id()))?;
        Ok((
            cmd.receipt("accepted", revision as u64, revision as u64)?,
            result,
        ))
    }

    // One recovery worker uses the same per-home gates as live requests. Read
    // each intent anew under the gate in case a retry has already settled it.
    fn resume_pending(&self) -> Result<()> {
        let ids = {
            let db = self.connection()?;
            let mut query = db.prepare("SELECT id FROM home_changes").map_err(storage)?;
            query
                .query_map([], |r| r.get::<_, String>(0))
                .map_err(storage)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(storage)?
        };
        if ids.is_empty() {
            return Ok(());
        }
        let worker = self.clone();
        #[cfg(test)]
        let hook = STARTUP.take();
        let (done, ready) = std::sync::mpsc::channel();
        std::thread::Builder::new()
            .name("home-recovery".into())
            .spawn(move || {
                #[cfg(test)]
                if let Some(f) = &hook {
                    f();
                }
                for id in ids {
                    let Ok(gate) = worker.homes.get(&id) else {
                        break;
                    };
                    let Ok(_hold) = gate.lock() else { continue };
                    // Failures retain their intent for the next matching request.
                    let _ = worker.reconcile(Some(&id), None);
                }
                drop(worker);
                let _ = done.send(());
            })
            .map_err(|_| fault("storage_error"))?;
        // Fast recoveries settle before the first listing. A slow one cannot
        // consume the election deadline.
        let _ = ready.recv_timeout(std::time::Duration::from_millis(100));
        Ok(())
    }

    fn reconcile(&self, target: Option<&str>, operation_id: Option<&str>) -> Result<()> {
        let db = self.connection()?;
        let mut query = db
            .prepare(
                "SELECT h.id,h.change,coalesce(h.home_identity,b.home_identity),h.parent_inode,
                    b.home_identity, op.result, h.emptied FROM home_changes h LEFT JOIN bots b ON b.id=h.id
                    LEFT JOIN operations op ON op.operation_id=h.operation_id
                WHERE h.id=?1 OR h.operation_id=?2",
            )
            .map_err(storage)?;
        let changes = query
            .query_map(params![target, operation_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, Option<String>>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, bool>(6)?,
                ))
            })
            .map_err(storage)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(storage)?;
        drop(query);
        drop(db);
        for (id, kind, identity, parent, established, record, emptied) in changes {
            if kind == "delete" {
                let authorized = record
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Value>(s).ok());
                if identity.is_none()
                    || authorized != Some(json!({"deleted":true,"authorized_home":[id,identity]}))
                {
                    return Err(fault("home_conflict"));
                }
            }
            if kind != "delete" && established.is_some() && established != identity {
                return Err(fault("home_conflict"));
            }
            let bot = lookup(&*self.connection()?, &id)?;
            crate::homes::project_at(
                &self.state,
                &id,
                if emptied && kind == "delete" {
                    "emptied"
                } else {
                    &kind
                },
                bot,
                identity.as_deref(),
                parent.as_deref(),
                |key| {
                    let mut db = self.connection()?;
                    if kind == "delete" {
                        let count=db.execute("UPDATE home_changes SET emptied=1 WHERE id=?1 AND change='delete' AND home_identity=?2",params![id,key]).map_err(storage)?;
                        return if count == 1 {
                            Ok(())
                        } else {
                            Err(fault("home_conflict"))
                        };
                    }
                    let tx = db.transaction().map_err(storage)?;
                    let claimed = tx.execute(
                        "UPDATE bots SET home_identity=?1 WHERE id=?2 AND (home_identity IS NULL OR home_identity=?1)",
                        params![key,id]).map_err(storage)?;
                    if claimed != 1 {
                        return Err(fault("home_conflict"));
                    }
                    let written = tx.execute(
                        "UPDATE home_changes SET home_identity=?1 WHERE id=?2 AND change='create' AND home_identity IS NULL",
                        params![key,id],
                    ).map_err(storage)?;
                    if written != 1 {
                        return Err(fault("home_conflict"));
                    }
                    tx.commit().map_err(storage)
                },
            )?;
            self.connection()?
                .execute("DELETE FROM home_changes WHERE id=?1", [&id])
                .map_err(storage)?;
        }
        Ok(())
    }
}

#[test]
fn intent_commit_syncs_rollback_journal_removal() {
    let dir = crate::test_profile();
    let host = crate::open(dir.path()).unwrap();
    let db = host.connection().unwrap();
    let mode: String = db
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap();
    let level: i64 = db
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .unwrap();
    assert_eq!((mode.as_str(), level), ("delete", 3));
}

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_COMMIT:std::cell::RefCell<Option<Box<dyn FnOnce()>>>=const { std::cell::RefCell::new(None) };
    static STARTUP:std::cell::RefCell<Option<Box<dyn Fn()+Send>>>=const { std::cell::RefCell::new(None) };
}

#[test]
fn fresh_host_isolates_runtime_state_and_shares_it_with_clones() {
    let root = crate::test_profile();
    let other_root = crate::test_profile();
    let first = crate::open(root.path()).unwrap();
    let clone = first.clone();
    let other = crate::open(other_root.path()).unwrap();
    assert!(first.steering.lock().unwrap().is_empty());
    assert!(first.work_permits.lock().unwrap().is_empty());
    assert!(first.team_session.lock().unwrap().is_none());
    assert!(Arc::ptr_eq(&first.steering, &clone.steering));
    assert!(Arc::ptr_eq(&first.work_permits, &clone.work_permits));
    assert!(Arc::ptr_eq(&first.team_session, &clone.team_session));
    assert!(!Arc::ptr_eq(&first.steering, &other.steering));
    assert!(!Arc::ptr_eq(&first.work_permits, &other.work_permits));
    assert!(!Arc::ptr_eq(&first.team_session, &other.team_session));
}

#[test]
fn sqlite_revisions_and_page_sizes_use_checked_unsigned_conversions() {
    let db = Connection::open_in_memory().unwrap();
    let revision = i64::MAX as u64;
    let pair: (u64, usize) = db
        .query_row("SELECT ?1, ?2", rusqlite::params![revision, 1001usize], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .unwrap();
    assert_eq!(pair, (revision, 1001));
    assert!(db.query_row("SELECT ?1", [revision + 1], |r| r.get::<_, i64>(0)).is_err());
    assert!(db.query_row("SELECT -1", [], |r| r.get::<_, u64>(0)).is_err());
    assert!(db.query_row("SELECT -1", [], |r| r.get::<_, usize>(0)).is_err());
}

#[test]
fn slow_startup_repair_does_not_hold_up_unrelated_requests() {
    use std::{sync::mpsc, time::Duration};
    let root = crate::test_profile();
    let id = "f".repeat(32);
    let host = crate::open(root.path()).unwrap();
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO bots(id,name,revision) VALUES(?1,'Pending',0)",
            [&id],
        )
        .unwrap();
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO home_changes(id,change) VALUES(?1,'create')",
            [&id],
        )
        .unwrap();
    drop(host);
    let (entered, waiting) = mpsc::channel();
    let (release, park) = mpsc::channel();
    let (result, ready) = mpsc::channel();
    std::thread::scope(|s| {
        s.spawn(|| {
            STARTUP.set(Some(Box::new(move||{
                entered.send(()).unwrap();
                park.recv_timeout(Duration::from_secs(8)).unwrap();
            })));
            let host=crate::open(root.path()).unwrap();
            let data=br#"{"action":"bots.create","name":"Other","operation_id":"new","major":1,"expected_revision":0,"target":"local"}"#;
            let frame=[&(data.len() as u32).to_be_bytes()[..],data].concat();
            let actor = waing_bots_wire::Actor {
                bot: "local".into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            };
            let request=waing_bots_wire::read_frame(&mut &frame[..]).unwrap();
            result.send(host.apply(Command{actor,request})).unwrap();
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        let outcome = ready.recv_timeout(Duration::from_secs(2));
        release.send(()).unwrap();
        outcome
            .expect("startup blocked behind unrelated repair")
            .unwrap();
        // The worker holds the hook's sender until the pending repair finishes.
        assert_eq!(
            waiting.recv_timeout(Duration::from_secs(3)),
            Err(mpsc::RecvTimeoutError::Disconnected)
        );
        assert!(
            root.path()
                .join("bots/homes")
                .join(&id)
                .join("bot.json")
                .is_file()
        );
    });
}

#[test]
fn failed_checkpoint_sync_blocks_ack_until_retry_succeeds() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let data = br#"{"action":"settings.update","enabled":false,"expected_revision":0,"operation_id":"switch","target":"local","major":1}"#;
    let frame = [&(data.len() as u32).to_be_bytes()[..], data].concat();
    let apply = || {
        host.apply(Command {
            actor: waing_bots_wire::Actor {
                bot: "local".into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            },
            request: waing_bots_wire::read_frame(&mut &frame[..]).unwrap(),
        })
    };
    FAIL_CHECKPOINT_SYNC.set(true);
    let first = apply();
    let retry = apply();
    FAIL_CHECKPOINT_SYNC.set(false);
    assert_eq!(first.unwrap_err().code, "storage_error");
    assert_eq!(
        host.db
            .lock()
            .unwrap()
            .query_row("SELECT revision FROM settings", [], |r| r.get::<_, i64>(0))
            .unwrap(),
        1
    );
    assert_eq!(retry.unwrap_err().code, "storage_error");
    apply().unwrap();
}

#[test]
fn checkpoint_reader_reopens_replaced_inode_but_refuses_extra_links() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let path = host.state.join("roster.id");
    let replacement = host.state.join("new");
    std::fs::copy(&path, &replacement).unwrap();
    let dest = path.clone();
    OPENED_CHECKPOINT.set(Some(Box::new(move || {
        std::fs::rename(replacement, dest).unwrap()
    })));
    check_roster(&host.state, &host.roster_id).unwrap();
    std::fs::hard_link(path, host.state.join("link")).unwrap();
    assert_eq!(
        check_roster(&host.state, &host.roster_id).unwrap_err().code,
        "access_denied"
    );
}

#[test]
fn early_replay_reuses_verified_history() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let apply = |n: u32| {
        let data=json!({"action":"settings.update","enabled":true,"operation_id":n.to_string(),"expected_revision":n,"target":"local","major":1}).to_string();
        let frame = [&(data.len() as u32).to_be_bytes()[..], data.as_bytes()].concat();
        host.apply(Command {
            actor: waing_bots_wire::Actor {
                bot: "local".into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            },
            request: waing_bots_wire::read_frame(&mut &frame[..]).unwrap(),
        })
        .unwrap();
    };
    for n in 0..12 {
        apply(n);
    }
    CHECKPOINT_COUNT.set(0);
    apply(11);
    let baseline = CHECKPOINT_COUNT.get();
    CHECKPOINT_COUNT.set(0);
    apply(0);
    assert_eq!(CHECKPOINT_COUNT.get(), baseline);
}

/// Home and side-chat records on the host's single writer. The adapter supplies
/// an authorized viewer for each request, never a viewer taken from a message.
pub mod chats {
    use super::{Host, Result, fault, require_enabled, storage};
    use crate::{
        runs::Restoration,
        session_adapter::{FollowUp, follow_up, known_choice},
        turns::{Audience, Card},
    };
    use rusqlite::{Connection, OptionalExtension, Row, params};
    use serde_json::{Value, json};
    use sha2::{Digest, Sha256};

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Chat {
        pub id: String,
        pub agent: String,
        pub title: String,
        pub home: bool,
        pub visible: bool,
        pub unread: bool,
        pub retired: bool,
        pub background: bool,
        pub linked: bool,
    }

    #[derive(Debug)]
    pub struct Message {
        pub id: String,
        pub body: Value,
        pub state: String,
        pub restart_held: bool,
        pub result: Option<String>,
    }

    impl Message {
        fn plain_owner(&self) -> bool {
            self.body["sender"] == "owner" && self.body["text"].is_string()
                && self.body["images"].as_array().is_some_and(Vec::is_empty)
                && ["editing", "claim", "connector", "returned", "mail", "steer"].iter()
                    .all(|key| self.body[*key] == false)
                && ["mode", "model", "effort"].iter()
                    .all(|key| self.body[*key].is_null())
                && (self.body["hold"].is_null()
                    || self.state == "queued" && self.body["hold"] == "send_failed")
        }

        pub(crate) fn owner_follow_up(&self) -> bool {
            self.body["queuedFrom"].is_string() && self.plain_owner()
        }
    }

    pub struct Chats<'a> {
        host: &'a Host,
        bot: &'a str,
        viewer: String,
    }

    impl Host {
        // Only the observing handler owns this gate, after a confirmed admission.
        // A claimed card on disk can outlive that handler and even the host.
        pub(crate) fn with_owner_turn<T>(
            &self, session: &str, op: &str, work: impl FnOnce() -> Result<T>,
        ) -> Result<T> {
            let _live = self.recoveries.get(&format!("owner-turn:{session}:{op}"))?;
            work()
        }

        pub fn chats<'a>(&'a self, bot: &'a str, who: Audience) -> Chats<'a> {
            let viewer = match who {
                Audience::Owner => "owner".to_owned(),
                Audience::Teammate(id) if !id.trim().is_empty() => format!("account:{id}"),
                _ => String::new(),
            };
            Chats {
                host: self,
                bot,
                viewer,
            }
        }
    }

    fn schema(db: &Connection) -> Result<()> {
        db.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS bot_chats(
                id TEXT PRIMARY KEY,bot TEXT NOT NULL,viewer TEXT NOT NULL,agent TEXT NOT NULL,
                title TEXT NOT NULL DEFAULT '',home INTEGER NOT NULL DEFAULT 0,
                visible INTEGER NOT NULL, unread INTEGER NOT NULL DEFAULT 0,
                retired INTEGER NOT NULL DEFAULT 0,background INTEGER NOT NULL,linked INTEGER NOT NULL DEFAULT 0);
            CREATE UNIQUE INDEX IF NOT EXISTS bot_one_home ON bot_chats(bot,viewer) WHERE home=1;
            CREATE TRIGGER IF NOT EXISTS pin_setup_home AFTER INSERT ON bot_chats
            WHEN NEW.viewer='owner' AND NEW.home=1 AND NEW.background=0 BEGIN
                UPDATE bot_setup_origins SET home=NEW.id WHERE bot=NEW.bot AND home IS NULL;
            END;
            CREATE INDEX IF NOT EXISTS bot_view ON bot_chats(bot,viewer);
            CREATE TABLE IF NOT EXISTS bot_chat_messages(
                bot TEXT NOT NULL,viewer TEXT NOT NULL,session TEXT NOT NULL,id TEXT NOT NULL,
                position INTEGER NOT NULL,body TEXT NOT NULL,fingerprint BLOB NOT NULL,
                state TEXT NOT NULL DEFAULT 'queued',instance TEXT NOT NULL,result TEXT,
                PRIMARY KEY(bot,viewer,id),UNIQUE(session,position));
            CREATE INDEX IF NOT EXISTS bot_chat_claimed ON bot_chat_messages(bot) WHERE state='claimed';
            CREATE TRIGGER IF NOT EXISTS drop_bot_chats AFTER DELETE ON bots BEGIN
                DELETE FROM bot_chat_messages WHERE bot=OLD.id;
                DELETE FROM bot_chats WHERE bot=OLD.id;
            END;
        ",
        )
        .map_err(storage)
    }

    pub(crate) fn owner_home(db: &Connection, bot: &str) -> Result<Option<String>> {
        schema(db)?;
        db.query_row(
            "SELECT id FROM bot_chats WHERE bot=? AND viewer='owner' AND home=1",
            [bot],
            |r| r.get(0),
        )
        .optional()
        .map_err(storage)
    }

    fn chat(r: &Row<'_>) -> rusqlite::Result<Chat> {
        Ok(Chat {
            id: r.get("id")?,
            agent: r.get("agent")?,
            title: r.get("title")?,
            home: r.get("home")?,
            visible: r.get("visible")?,
            unread: r.get("unread")?,
            retired: r.get("retired")?,
            background: r.get("background")?,
            linked: r.get("linked")?,
        })
    }

    fn message(r: &Row<'_>, instance: &str) -> rusqlite::Result<Message> {
        Ok(Message {
            id: r.get("id")?,
            state: r.get("state")?,
            restart_held: r.get::<_, String>("state")? == "queued"
                && r.get::<_, String>("instance")? != instance,
            result: r.get("result")?,
            body: serde_json::from_str(&r.get::<_, String>("body")?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
        })
    }

    // Home replacement moves chat envelopes only. Retiring or hiding the
    // room while it owns work would also remove the owner's path to Stop.
    fn require_idle_room(db: &Connection, id: &str) -> Result<()> {
        if super::has_table(db, "thread_cards")?
            && db.query_row(
                "SELECT EXISTS(SELECT 1 FROM group_threads g JOIN thread_cards c ON c.thread=g.id
                 WHERE g.room=? AND c.state IN ('waiting','admitted','stopping','uncertain'))",
                [id],
                |r| r.get::<_, bool>(0),
            ).map_err(storage)?
        {
            return Err(fault("work_active"));
        }
        Ok(())
    }

    fn group_room(db: &Connection, id: &str) -> Result<bool> {
        if !super::has_table(db, "rooms")? {
            return Ok(false);
        }
        db.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=?)", [id], |r| r.get(0))
            .map_err(storage)
    }

    impl Chats<'_> {
        fn transaction<T>(
            &self,
            start: bool,
            work: impl FnOnce(&Connection) -> Result<T>,
        ) -> Result<T> {
            if self.viewer.is_empty() {
                return Err(fault("access_denied"));
            }
            if start {
                self.host.check_bot_start(self.bot)?;
            }
            let mut conn = self.host.connection()?;
            let tx = conn.transaction().map_err(storage)?;
            if start {
                require_enabled(&tx, self.bot)?;
            } else if super::lookup(&tx, self.bot)?.is_none() {
                return Err(fault("bot_missing"));
            }
            schema(&tx)?;
            let result = work(&tx)?;
            tx.commit().map_err(storage)?;
            Ok(result)
        }

        fn get(&self, db: &Connection, id: &str) -> Result<Chat> {
            db.query_row(
                "SELECT * FROM bot_chats WHERE bot=? AND viewer=? AND id=?",
                params![self.bot, self.viewer, id],
                chat,
            )
            .optional()
            .map_err(storage)?
            .ok_or_else(|| fault("chat_missing"))
        }

        fn create(
            &self,
            db: &Connection,
            agent: &str,
            home: bool,
            background: bool,
        ) -> Result<Chat> {
            if !known_choice(agent) {
                return Err(fault("invalid_agent"));
            }
            db.query_row(
                "INSERT INTO bot_chats(id,bot,viewer,agent,title,home,visible,background)
                VALUES(lower(hex(randomblob(16))),?,?,?,?,?,?,?) RETURNING *",
                params![
                    self.bot,
                    self.viewer,
                    agent,
                    if home { "Home" } else { "" },
                    home,
                    !background && (!home || self.viewer == "owner"),
                    background
                ],
                chat,
            )
            .map_err(storage)
        }

        // Only fall back to the adapter default before the bot has saved
        // launch settings. Resolve again inside the same transaction as a reset.
        fn default_agent(&self, db: &Connection, initial: &str) -> Result<String> {
            db.execute_batch(crate::identity::TABLES).map_err(storage)?;
            Ok(db
                .query_row(
                    "SELECT agent FROM bot_launch WHERE bot=?",
                    [self.bot],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(storage)?
                .unwrap_or_else(|| initial.to_owned()))
        }

        /// Existing conversations retain their agent across changes to Settings.
        pub fn home(&self, default: &str) -> Result<Chat> {
            self.transaction(true, |db| {
                let current = db
                    .query_row(
                        "SELECT * FROM bot_chats WHERE bot=? AND viewer=? AND home=1",
                        params![self.bot, self.viewer],
                        chat,
                    )
                    .optional()
                    .map_err(storage)?;
                let Some(mut current) = current else {
                    return self.create(db, &self.default_agent(db, default)?, true, false);
                };
                if !current.visible && self.viewer == "owner" {
                    db.execute("UPDATE bot_chats SET visible=1 WHERE id=?", [&current.id])
                        .map_err(storage)?;
                    current.visible = true;
                }
                Ok(current)
            })
        }

        /// The adapter resolves the current bot default and offered agent list
        /// from host settings, independently of the requested chat agent.
        pub fn side(
            &self,
            default: &str,
            agent: &str,
            offered: &[&str],
            background: bool,
        ) -> Result<Chat> {
            self.transaction(true, |db| {
                if self.viewer != "owner" && agent != self.default_agent(db, default)? && !offered.contains(&agent) {
                    return Err(fault("agent_not_offered"));
                }
                // A room may contain threads even when its chat transcript is empty.
                let exclude_rooms = if super::has_table(db, "rooms")? {
                    "AND NOT EXISTS(SELECT 1 FROM rooms WHERE id=c.id)"
                } else {
                    ""
                };
                if !background
                    && self.viewer == "owner"
                    && let Some(empty) = db
                        .query_row(
                            &format!("SELECT * FROM bot_chats c WHERE bot=? AND viewer=? AND agent=? AND visible=1
                     AND home=0 AND retired=0 AND linked=0 AND background=0 AND title=''
                     AND NOT EXISTS(SELECT 1 FROM bot_chat_messages WHERE session=c.id)
                     {exclude_rooms} ORDER BY rowid DESC LIMIT 1"),
                            params![self.bot, self.viewer, agent],
                            chat,
                        )
                        .optional()
                        .map_err(storage)?
                {
                    return Ok(empty);
                }
                self.create(db, agent, false, background)
            })
        }

        pub fn visible(&self, id: &str, visible: bool) -> Result<()> {
            self.transaction(visible, |db| {
                let c = self.get(db, id)?;
                if visible && (c.background || (c.home && self.viewer != "owner")) {
                    return Err(fault("access_denied"));
                }
                if !visible {
                    require_idle_room(db, id)?;
                }
                db.execute(
                    "UPDATE bot_chats SET visible=? WHERE id=?",
                    params![visible, id],
                )
                .map(drop)
                .map_err(storage)
            })
        }

        pub fn seen(&self, id: &str) -> Result<()> {
            self.transaction(false, |db| {
                self.get(db, id)?;
                db.execute("UPDATE bot_chats SET unread=0 WHERE id=?", [id])
                    .map(drop)
                    .map_err(storage)
            })
        }

        pub fn rename(&self, id: &str, title: &str) -> Result<()> {
            let title = super::name(title)?;
            self.transaction(false, |db| {
                self.get(db, id)?;
                db.execute("UPDATE bot_chats SET title=? WHERE id=?", [title, id])
                    .map(drop)
                    .map_err(storage)
            })
        }

        pub fn link_thread(&self, id: &str) -> Result<()> {
            self.transaction(true, |db| {
                let c = self.get(db, id)?;
                if c.home || c.retired {
                    return Err(fault("invalid_chat"));
                }
                db.execute("UPDATE bot_chats SET linked=1 WHERE id=?", [id])
                    .map(drop)
                    .map_err(storage)
            })
        }

        pub fn list(&self, all: bool) -> Result<Vec<Chat>> {
            self.transaction(false, |db| {
                let mut stmt = db
                    .prepare(
                        "SELECT * FROM bot_chats WHERE bot=? AND viewer=? AND (? OR visible OR home)
                    ORDER BY home DESC,rowid DESC",
                    )
                    .map_err(storage)?;
                stmt.query_map(params![self.bot, self.viewer, all], chat)
                    .map_err(storage)?
                    .collect::<rusqlite::Result<_>>()
                    .map_err(storage)
            })
        }

        /// Include closed conversations. Count each matching root only once.
        pub fn search(&self, query: &str, limit: usize) -> Result<(Vec<Chat>, usize)> {
            let q = query.trim().to_lowercase();
            if q.is_empty() {
                return Ok((vec![], 0));
            }
            self.transaction(false, |db| {
                let mut stmt = db
                    .prepare(
                        "SELECT c.*,json_extract(m.body,'$.text') AS prompt,m.result,json_extract(m.body,'$.sender') AS sender
                    FROM bot_chats c LEFT JOIN bot_chat_messages m ON m.session=c.id
                    WHERE c.bot=? AND c.viewer=? ORDER BY c.home DESC,c.rowid DESC",
                    )
                    .map_err(storage)?;
                let mut rows = stmt.query(params![self.bot, self.viewer]).map_err(storage)?;
                let (mut hits, mut more, mut previous) = (Vec::new(), 0, String::new());
                while let Some(row) = rows.next().map_err(storage)? {
                    let c = chat(row).map_err(storage)?;
                    if c.id == previous {
                        continue;
                    }
                    let mut hit = c.title.to_lowercase().contains(&q);
                    for i in ["prompt", "result", "sender"] {
                        hit |= row.get::<_, Option<String>>(i).map_err(storage)?.is_some_and(|s| s.to_lowercase().contains(&q));
                    }
                    if hit {
                        previous = c.id.clone();
                        if hits.len() < limit { hits.push(c) } else { more += 1 }
                    }
                }
                Ok((hits, more))
            })
        }

        pub fn messages(&self, id: &str) -> Result<Vec<Message>> {
            self.transaction(false, |db| {
                self.get(db, id)?;
                let mut stmt = db
                    .prepare("SELECT * FROM bot_chat_messages WHERE session=? ORDER BY position")
                    .map_err(storage)?;
                stmt.query_map([id], |r| message(r, &self.host.instance))
                    .map_err(storage)?
                    .collect::<rusqlite::Result<_>>()
                    .map_err(storage)
            })
        }

        pub fn enqueue(
            &self,
            id: &str,
            card: &Card<'_>,
            queue: bool,
            can_steer: bool,
        ) -> Result<bool> {
            self.insert(
                id,
                card,
                follow_up(queue, can_steer) == FollowUp::Steer,
                false,
                false,
                None,
            )
        }

        /// A connector claim stays in its original chat, distinct from an
        /// incoming connector delivery that must be withdrawn on replacement.
        pub fn enqueue_claim(&self, id: &str, card: &Card<'_>) -> Result<bool> {
            self.insert(id, card, false, true, false, None)
        }

        pub(crate) fn queue_owner(&self, id: &str, op: &str, text: &str) -> Result<bool> {
            if self.viewer != "owner" {
                return Err(fault("access_denied"));
            }
            let card = Card { id: op, text, sender: "owner", ..Default::default() };
            self.insert(id, &card, false, false, true, None)
        }

        pub(crate) fn queue_for_turn(&self,id:&str,op:&str,text:&str,turn:&str)->Result<bool> {
            if self.viewer!="owner" {return Err(fault("access_denied"));}
            let card=Card {id:op,text,sender:"owner",..Default::default()};
            self.insert(id,&card,false,false,true,Some(turn))
        }

        fn require_foreground(&self, db: &Connection, chat: &Chat) -> Result<()> {
            if chat.background || chat.linked {
                return Err(fault("chat_missing"));
            }
            // Item boards also register owner chats in rooms. Use the board's
            // ownership and membership rules, including inactive members.
            if group_room(db, &chat.id)? {
                let personal = self.viewer == "owner"
                    && super::has_table(db, "members")?
                    && db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM rooms WHERE id=?1 AND bot=?2)
                         AND NOT EXISTS(SELECT 1 FROM members WHERE room=?1)",
                        params![chat.id, self.bot], |r| r.get::<_, bool>(0),
                    ).map_err(storage)?;
                if !personal || (super::has_table(db, "owner_group_rooms")?
                    && db.query_row(
                        "SELECT EXISTS(SELECT 1 FROM owner_group_rooms WHERE id=?)",
                        [&chat.id], |r| r.get::<_, bool>(0),
                    ).map_err(storage)?)
                {
                    return Err(fault("chat_missing"));
                }
            }
            if chat.retired || !chat.visible {
                return Err(fault("chat_replaced"));
            }
            if chat.agent != crate::session_adapter::EXECUTOR {
                return Err(fault("unsupported_agent"));
            }
            Ok(())
        }

        // A carried queue item keeps its original fingerprint. Replaying a
        // normal insert would instead name the replacement Home as its origin.
        pub(crate) fn verify_follow_up(&self, id: &str, row: &Message) -> Result<()> {
            if self.viewer != "owner" || !row.owner_follow_up() {
                return Err(fault("operation_conflict"));
            }
            // The supervisor can return a provably unsent reservation to the
            // queue with a send_failed hold. Its original fingerprint stays put.
            let mut original = row.body.clone();
            original["hold"] = Value::Null;
            let digest = Sha256::digest(waing_bots_wire::canonical(&original)).to_vec();
            self.transaction(true, |db| {
                self.require_foreground(db, &self.get(db, id)?)?;
                let origin = row.body["queuedFrom"].as_str().ok_or_else(|| fault("operation_conflict"))?;
                if origin != id && !self.get(db, origin)?.retired {
                    return Err(fault("chat_replaced"));
                }
                let same: bool = db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_chat_messages
                      WHERE bot=? AND viewer='owner' AND session=? AND id=? AND state=? AND fingerprint=?)",
                    params![self.bot,id,row.id,row.state,digest], |r| r.get(0),
                ).map_err(storage)?;
                if !same {
                    return Err(fault("operation_conflict"));
                }
                Ok(())
            })
        }

        fn require_live_turn(&self, db: &Connection, id: &str, op: &str, expected:Option<&str>) -> Result<()> {
            let mut stmt = db.prepare(
                "SELECT * FROM bot_chat_messages WHERE session=? AND id<>?
                 AND state IN ('queued','claimed') ORDER BY position"
            ).map_err(storage)?;
            let mut pending = stmt.query_map(params![id, op], |row| message(row, &self.host.instance))
                .map_err(storage)?;
            let first = pending.next().transpose().map_err(storage)?
                .filter(|m| m.state == "claimed" && m.plain_owner() && expected.is_none_or(|v|v==m.id))
                .ok_or_else(|| fault("stale_revision"))?;
            for row in pending {
                let m = row.map_err(storage)?;
                if m.state != "queued" || !m.owner_follow_up() {
                    return Err(fault("session_busy"));
                }
            }
            if !self.host.recoveries.active(&format!("owner-turn:{id}:{}", first.id))? {
                return Err(fault("stale_revision"));
            }
            Ok(())
        }

        fn insert(
            &self,
            id: &str,
            c: &Card<'_>,
            steer: bool,
            connector_claim: bool,
            queued_owner: bool,
            expected_turn: Option<&str>,
        ) -> Result<bool> {
            self.transaction(true, |db| self.insert_in(db, id, c, steer, connector_claim, queued_owner, expected_turn))
        }

        fn insert_in(
            &self,
            db: &Connection,
            id: &str,
            c: &Card<'_>,
            steer: bool,
            connector_claim: bool,
            queued_owner: bool,
            expected_turn: Option<&str>,
        ) -> Result<bool> {
            if c.id.is_empty() || c.id.len() > 128 || c.id.contains('\0') {
                return Err(fault("invalid_request"));
            }
            let mut body = json!({"sender":c.sender,"text":c.text,"images":c.images,"editing":c.editing,
                "mail":c.mail,"connector":c.connector,"claim":connector_claim,"returned":c.returned,
                "hold":c.hold,"mode":c.mode,"model":c.model,"effort":c.effort,"steer":steer});
            if queued_owner {
                body["queuedFrom"] = json!(id);
            }
            let body = waing_bots_wire::canonical(&body);
            if body.len() > waing_bots_wire::MAX_BODY {
                return Err(fault("frame_too_large"));
            }
            let fingerprint = Sha256::digest(body.as_bytes()).to_vec();
            let chat = self.get(db, id)?;
            if queued_owner {
                self.require_foreground(db, &chat)?;
                crate::ipc::steering::allow_queue(db,self.bot,id,c.id,c.text,expected_turn)?;
            } else if chat.retired {
                return Err(fault("chat_replaced"));
            }
            let changed = db
                .execute(
                    "INSERT INTO bot_chat_messages(bot,viewer,session,id,position,body,fingerprint,instance)
                VALUES(?1,?2,?3,?4,(SELECT coalesce(max(position),0)+1 FROM bot_chat_messages WHERE session=?3),?5,?6,?7)
                ON CONFLICT(bot,viewer,id) DO NOTHING",
                    params![self.bot, self.viewer, id, c.id, body, fingerprint, self.host.instance],
                )
                .map_err(storage)?;
            if changed == 0
                && !db
                    .query_row("SELECT EXISTS(SELECT 1 FROM bot_chat_messages WHERE session=? AND id=? AND fingerprint=?)", params![id, c.id, fingerprint], |r| r.get::<_, bool>(0))
                    .map_err(storage)?
            {
                return Err(fault("operation_conflict"));
            }
            // Check only a new insertion. Retries of an acknowledged queue
            // operation must remain idempotent after the opener settles.
            if changed == 1 && queued_owner {
                self.require_live_turn(db, id, c.id, expected_turn)?;
            }
            Ok(changed == 1)
        }

        /// Resume one personal card without carrying a previous turn's steer.
        /// Unknown holds, drafts, connector reservations and mail stay put.
        pub fn resume_card(&self, id: &str, op: &str) -> Result<bool> {
            self.transaction(true, |db| {
                if self.get(db, id)?.retired {
                    return Err(fault("chat_replaced"));
                }
                db.execute(
                    "UPDATE bot_chat_messages SET instance=?3,
                     body=json_set(body,'$.hold',NULL,'$.returned',json('false'),'$.steer',json('false'))
                     WHERE session=?1 AND id=?2 AND state='queued'
                       AND NOT json_extract(body,'$.editing') AND NOT json_extract(body,'$.mail')
                       AND NOT json_extract(body,'$.claim') AND NOT json_extract(body,'$.connector')
                       AND (json_extract(body,'$.hold')='send_failed'
                           OR (json_extract(body,'$.hold') IS NULL
                               AND (instance!=?3 OR json_extract(body,'$.returned'))))",
                    params![id, op, self.host.instance],
                )
                .map(|n| n == 1)
                .map_err(storage)
            })
        }

        /// The caller may dispatch only on Some, with this message ID as its
        /// operation ID. An ambiguous claim remains claimed until reconciled.
        pub fn claim(&self, id: &str, op: &str) -> Result<Option<Message>> {
            self.transaction(true, |db| self.claim_in(db, id, op))
        }

        fn claim_in(&self, db: &Connection, id: &str, op: &str) -> Result<Option<Message>> {
            if self.get(db, id)?.retired {
                return Err(fault("chat_replaced"));
            }
            db.query_row(
                "UPDATE bot_chat_messages SET state='claimed'
                 WHERE session=?1 AND id=?2 AND state='queued'
                   AND NOT EXISTS(SELECT 1 FROM bot_chat_messages WHERE session=?1 AND state='claimed')
                   AND position=(
                     SELECT position FROM bot_chat_messages WHERE session=?1 AND state='queued'
                       AND instance=?3
                       AND NOT json_extract(body,'$.editing') AND NOT json_extract(body,'$.returned')
                       AND json_extract(body,'$.hold') IS NULL AND NOT json_extract(body,'$.claim')
                     ORDER BY position LIMIT 1)
                 RETURNING *",
                params![id, op, self.host.instance],
                |r| message(r, &self.host.instance),
            )
            .optional()
            .map_err(storage)
        }

        /// The mail ledger and the recipient's chat must commit together.
        /// An expired assignment must leave no queued or claimed message.
        pub(crate) fn claim_mail_in(&self, db: &Connection, id: &str, card: &Card<'_>) -> Result<()> {
            if self.viewer != "owner" || !card.mail {
                return Err(fault("access_denied"));
            }
            require_enabled(db, self.bot)?;
            schema(db)?;
            self.insert_in(db, id, card, false, false, false, None)?;
            let claimed: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_chat_messages
                 WHERE bot=? AND session=? AND viewer='owner' AND id=? AND state='claimed')",
                params![self.bot, id, card.id], |r| r.get(0),
            ).map_err(storage)?;
            if !claimed && self.claim_in(db, id, card.id)?.is_none() {
                return Err(fault("session_busy"));
            }
            Ok(())
        }

        /// The structured session owner supplies the observed terminal result.
        pub fn finish(&self, id: &str, op: &str, result: &str) -> Result<bool> {
            self.transaction(false, |db| {
                self.get(db, id)?;
                let ended = db
                    .execute(
                        "UPDATE bot_chat_messages SET state='terminal',result=?
                     WHERE session=? AND id=? AND state='claimed'",
                        [result, id, op],
                    )
                    .map_err(storage)?;
                if ended == 0 {
                    let same = db
                        .query_row(
                            "SELECT EXISTS(SELECT 1 FROM bot_chat_messages
                             WHERE session=? AND id=? AND state='terminal' AND result=?)",
                            [id, op, result],
                            |r| r.get::<_, bool>(0),
                        )
                        .map_err(storage)?;
                    return if same {
                        Ok(false)
                    } else {
                        Err(fault("operation_conflict"))
                    };
                }
                db.execute("UPDATE bot_chats SET unread=1 WHERE id=?", [id])
                    .map_err(storage)?;
                Ok(true)
            })
        }

        /// Called after the close sweep. Only lift restart holds after the
        /// restoration owner positively identifies an idle bot conversation.
        pub fn restored_mail(&self, id: &str, state: Restoration) -> Result<Vec<String>> {
            self.transaction(false, |db| {
                let c = self.get(db, id)?;
                if !state.wake(true, false, !c.retired && !c.background && !c.linked) {
                    return Ok(vec![]);
                }
                match require_enabled(db, self.bot) {
                    Err(e) if matches!(e.code, "bot_paused" | "bots_disabled") => return Ok(vec![]),
                    status => status?,
                }
                db.execute("UPDATE bot_chat_messages SET instance=? WHERE session=? AND state='queued' AND json_extract(body,'$.mail')", [self.host.instance.as_str(), id]).map_err(storage)?;
                let mut stmt = db
                    .prepare(
                        "SELECT id FROM bot_chat_messages WHERE session=? AND state='queued'
                    AND json_extract(body,'$.mail') ORDER BY position",
                    )
                    .map_err(storage)?;
                stmt.query_map([id], |r| r.get(0)).map_err(storage)?.collect::<rusqlite::Result<_>>().map_err(storage)
            })
        }

        /// Chat ids here are roots. The structured adapter canonicalizes a
        /// /clear descendant before forwarding a reset from its own agent.
        pub fn reset(
            &self,
            old: &str,
            default: &str,
            requesting_root: Option<&str>,
            accepts_mode: bool,
        ) -> Result<Chat> {
            if requesting_root.is_some_and(|root| root != old) {
                return Err(fault("access_denied"));
            }
            self.replace(old, None, default, accepts_mode)
        }

        pub fn adopt(
            &self,
            old: &str,
            next: &str,
            default: &str,
            accepts_mode: bool,
        ) -> Result<Chat> {
            self.replace(old, Some(next), default, accepts_mode)
        }

        fn replace(
            &self,
            old: &str,
            target: Option<&str>,
            default: &str,
            accepts_mode: bool,
        ) -> Result<Chat> {
            self.transaction(true, |db| {
                let from = self.get(db, old)?;
                if !from.home {
                    return Err(fault("chat_replaced"));
                }
                require_idle_room(db, old)?;
                let running = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM bot_chat_messages WHERE session=? AND state='claimed')
                    OR EXISTS(SELECT 1 FROM bots WHERE id=? AND active_work>0 AND ?='owner')",
                        params![old, self.bot, self.viewer],
                        |r| r.get::<_, bool>(0),
                    )
                    .map_err(storage)?;
                if running {
                    return Err(fault("work_active"));
                }
                let default = self.default_agent(db, default)?;
                let next = if let Some(target) = target {
                    let chat = self.get(db, target)?;
                    if chat.home
                        || chat.retired
                        || !chat.visible
                        || chat.background
                        || chat.linked
                        || group_room(db, target)?
                        || (self.viewer != "owner" && chat.agent != default)
                    {
                        return Err(fault("invalid_continuation"));
                    }
                    // An owner adopting another agent also changes new chats.
                    // Agent-specific launch details cannot follow that change.
                    if self.viewer == "owner" && chat.agent != default {
                        db.execute(
                            "INSERT INTO bot_launch(bot,agent,skills,projects) VALUES(?,?,'[]','[]')
                             ON CONFLICT(bot) DO UPDATE SET agent=excluded.agent,model=NULL,effort=NULL",
                             params![self.bot, chat.agent],
                        ).map_err(storage)?;
                    }
                    chat
                } else {
                    self.create(db, &default, false, false)?
                };

                // Changing the pointer, hiding the previous tab and moving all
                // eligible rows share one commit. A failure rolls all of it back.
                db.execute(
                    "UPDATE bot_chats SET home=0,retired=1,visible=0,unread=0,
                    title=CASE WHEN title='Home' THEN '' ELSE title END WHERE id=?",
                    [old],
                )
                .map_err(storage)?;
                db.execute(
                    "UPDATE bot_chats SET home=1,title='Home',visible=? WHERE id=?",
                    params![self.viewer == "owner", next.id],
                ).map_err(storage)?;
                db.execute(
                    "UPDATE bot_chat_messages SET state=CASE WHEN json_extract(body,'$.mail') THEN 'dropped' ELSE 'withdrawn' END
                    WHERE session=? AND state='queued' AND NOT json_extract(body,'$.claim')
                    AND (json_extract(body,'$.mail') OR (json_extract(body,'$.connector') AND NOT json_extract(body,'$.editing')))",
                    [old],
                )
                .map_err(storage)?;
                let base = db.query_row(
                    "SELECT coalesce(max(position),0) FROM bot_chat_messages WHERE session=?",
                    [&next.id],
                    |r| r.get::<_, i64>(0),
                ).map_err(storage)?;
                // Keep stable card ids and fingerprints. Append after any cards
                // already at the destination, without copying a second queue.
                db.execute(
                    "UPDATE bot_chat_messages SET session=?1,position=position+?2,
                    body=json_set(body,'$.steer',json('false'),'$.returned',json('false'),
                        '$.hold',CASE WHEN json_extract(body,'$.returned') THEN 'send_failed' ELSE json_extract(body,'$.hold') END,
                        '$.model',CASE WHEN ?3 THEN json_extract(body,'$.model') END,
                        '$.effort',CASE WHEN ?3 THEN json_extract(body,'$.effort') END,
                        '$.mode',CASE WHEN ?3 OR ?4 THEN json_extract(body,'$.mode') END)
                    WHERE session=?5 AND state='queued' AND NOT json_extract(body,'$.editing') AND NOT json_extract(body,'$.claim')",
                    params![next.id, base, next.agent == from.agent, accepts_mode, old],
                )
                .map_err(storage)?;
                self.get(db, &next.id)
            })
        }
    }
}
