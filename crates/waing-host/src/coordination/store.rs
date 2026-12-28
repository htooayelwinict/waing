//! The private coordination store, `<agent>/coordination/state.sqlite3`.
//!
//! A port of the Python reference's store on the reference's own schema, so a
//! store written by either is read and continued by the other
//! (`waing/coding_agent/coordination_runtime/database.py`, `migrations.py`,
//! `schema.py`, `store.py`, `types.py`). `schema.sql` is the reference's
//! `SCHEMA` text, byte for byte.
//!
//! Transactional run, task and worker ownership. Nothing here starts a
//! process or calls a provider.
use std::{
    io::Read,
    path::{Path, PathBuf},
    time::Duration,
};

use rusqlite::{Connection, OpenFlags, TransactionBehavior, params, types::ValueRef};
use sha2::{Digest, Sha256};

use super::pyjson::{self, Json};

const SCHEMA: &str = include_str!("schema.sql");
pub(super) const SUPERVISION: &str = "-- foreground supervision";
/// Versions 3 and 4 came from earlier builds; their extra tables stay
/// untouched (`migrations.py:6-8`).
const DATABASE_VERSION: i64 = 4;

/// The reference's three failures, each with its short reason
/// (`types.py:11-16`): a bad value, a conflict with stored state, and a
/// caller or run that does not authorize the operation.
#[derive(Debug, PartialEq, Eq, Clone)]
pub enum Error {
    Value(String),
    Conflict(String),
    Denied(String),
}

impl Error {
    pub fn reason(&self) -> &str {
        match self {
            Self::Value(reason) | Self::Conflict(reason) | Self::Denied(reason) => reason,
        }
    }
}

pub(super) fn value(reason: &str) -> Error {
    Error::Value(reason.into())
}
pub(super) fn conflict(reason: &str) -> Error {
    Error::Conflict(reason.into())
}
pub(super) fn denied(reason: &str) -> Error {
    Error::Denied(reason.into())
}

/// The reference lets a database error end the caller; here it is a value
/// error with one fixed reason.
impl From<rusqlite::Error> for Error {
    fn from(_: rusqlite::Error) -> Self {
        value("coordination_store_unavailable")
    }
}
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        value("coordination_store_unavailable")
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// The bounds of one run (`types.py:59`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Envelope {
    pub max_workers: i64,
    pub max_attempts_per_task: i64,
    pub max_attempts: i64,
    pub max_parent_wakes: i64,
    pub active_timeout_seconds: i64,
}

impl Default for Envelope {
    fn default() -> Self {
        Self {
            max_workers: 2,
            max_attempts_per_task: 4,
            max_attempts: 12,
            max_parent_wakes: 24,
            active_timeout_seconds: 1800,
        }
    }
}

impl Envelope {
    pub(super) fn data(&self) -> Result<Json> {
        let fields = [
            ("max_workers", self.max_workers),
            ("max_attempts_per_task", self.max_attempts_per_task),
            ("max_attempts", self.max_attempts),
            ("max_parent_wakes", self.max_parent_wakes),
            ("active_timeout_seconds", self.active_timeout_seconds),
        ];
        if fields.iter().any(|(_, bound)| *bound <= 0) {
            return Err(value("invalid_bound"));
        }
        if self.max_workers > 3 {
            return Err(value("invalid_worker_limit"));
        }
        Ok(Json::map(fields.map(|(key, bound)| (key, Json::int(bound)))))
    }
}

/// One task as its author wrote it (`types.py:77`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TaskSpec {
    pub title: String,
    pub instructions: String,
    pub acceptance: Vec<String>,
    /// `reader` or `worker`.
    pub role: String,
    pub dependencies: Vec<String>,
}

impl TaskSpec {
    pub(super) fn data(&self) -> Result<Json> {
        require_text(&self.title, 1024)?;
        require_text(&self.instructions, 65536)?;
        if !matches!(self.role.as_str(), "reader" | "worker") || self.acceptance.is_empty() {
            return Err(value("invalid_task"));
        }
        for item in self.acceptance.iter().chain(&self.dependencies) {
            require_text(item, 65536)?;
        }
        let list = |items: &[String]| Json::List(items.iter().map(|s| Json::text(s)).collect());
        Ok(Json::map([
            ("title", Json::text(&self.title)),
            ("instructions", Json::text(&self.instructions)),
            ("acceptance", list(&self.acceptance)),
            ("role", Json::text(&self.role)),
            ("dependencies", list(&self.dependencies)),
        ]))
    }
}

/// Who is acting on a run. The capability is the secret half of what the
/// store keeps as a hash; it is never written anywhere (`types.py:98`).
#[derive(Clone, PartialEq, Eq)]
pub struct Caller {
    pub run_id: String,
    pub session_id: String,
    pub epoch: i64,
    /// `coordinator` or `worker`.
    pub role: &'static str,
    pub attempt_id: Option<String>,
    pub capability: String,
}

/// The reference's `require_text`.
pub(super) fn require_text(text: &str, max_bytes: usize) -> Result<()> {
    // Python's `str.strip` also removes the four separator controls.
    let blank = |c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c);
    if text.chars().all(blank) || text.len() > max_bytes {
        return Err(value("invalid_text"));
    }
    Ok(())
}

/// The reference's `encode`, which refuses a number JSON cannot hold
/// (`allow_nan=False`, `types.py:52`).
pub(super) fn encode(value: &Json) -> Result<String> {
    if !value.finite() {
        return Err(self::value(
            "Out of range float values are not JSON compliant",
        ));
    }
    Ok(pyjson::encode(value))
}

/// An absolute path as Python's `Path.absolute()` writes it: no trailing
/// slash and no `.` parts, so a link named last is seen as a link.
pub(super) fn absolute(path: &Path) -> Result<PathBuf> {
    Ok(std::path::absolute(path)?.components().collect())
}

fn random(bytes: &mut [u8]) -> Result<()> {
    Ok(std::fs::File::open("/dev/urandom")?.read_exact(bytes)?)
}

/// The reference's `new_id`: the kind and 24 hex digits.
pub(super) fn new_id(kind: &str) -> Result<String> {
    let mut bytes = [0u8; 12];
    random(&mut bytes)?;
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    Ok(format!("{kind}_{hex}"))
}

/// The reference's `secrets.token_urlsafe(32)`.
pub(super) fn token() -> Result<String> {
    let mut bytes = [0u8; 32];
    random(&mut bytes)?;
    Ok(pyjson::base64(&bytes).trim_end_matches('=').to_owned())
}

/// The reference's `digest`: SHA-256 in hex.
pub(super) fn digest(text: &str) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))
}

/// The table of each record kind (`database.py:18`).
fn table(kind: &str) -> Result<&'static str> {
    Ok(match kind {
        "run" => "runs",
        "task" => "tasks",
        "worker" => "workers",
        "attempt" => "attempts",
        "message" => "messages",
        "report" => "reports",
        "approval" => "approvals",
        "handoff" => "handoffs",
        _ => return Err(value("record_unavailable")),
    })
}

/// One stored row: its columns in table order, as they are stored.
pub type Row = Vec<(String, Json)>;

pub(super) fn column<'a>(row: &'a Row, name: &str) -> &'a Json {
    row.iter()
        .find(|(key, _)| key == name)
        .map_or(&Json::Null, |(_, value)| value)
}
pub(super) fn text<'a>(row: &'a Row, name: &str) -> &'a str {
    column(row, name).as_str().unwrap_or_default()
}
pub(super) fn int(row: &Row, name: &str) -> i64 {
    column(row, name).as_i64().unwrap_or_default()
}

pub(super) fn query(
    db: &Connection,
    sql: &str,
    values: &[&dyn rusqlite::ToSql],
) -> Result<Vec<Row>> {
    let mut statement = db.prepare(sql)?;
    let names: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(String::from)
        .collect();
    let mut found = statement.query(values)?;
    let mut out = Vec::new();
    while let Some(row) = found.next()? {
        let mut record = Row::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Json::Null,
                ValueRef::Integer(n) => Json::Int(n.to_string()),
                ValueRef::Real(x) => Json::Float(x),
                ValueRef::Text(bytes) => Json::Text(
                    std::str::from_utf8(bytes)
                        .map_err(|_| value("record_unavailable"))?
                        .into(),
                ),
                ValueRef::Blob(_) => return Err(value("record_unavailable")),
            };
            record.push((name.clone(), value));
        }
        out.push(record);
    }
    Ok(out)
}

/// The reference's `get_row`.
pub(super) fn get_row(db: &Connection, kind: &str, id: &str) -> Result<Row> {
    query(
        db,
        &format!("SELECT * FROM {} WHERE id=?", table(kind)?),
        &[&id],
    )?
    .pop()
    .ok_or_else(|| value("record_unavailable"))
}

/// The reference's `sequence`: the next number in the store's one order.
pub(super) fn sequence(db: &Connection) -> Result<i64> {
    db.execute("INSERT INTO sequences DEFAULT VALUES", [])?;
    Ok(db.last_insert_rowid())
}

/// The reference's `authorize` for a coordinator (`database.py:50`).
pub(super) fn authorize(db: &Connection, caller: &Caller) -> Result<Row> {
    let run = get_row(db, "run", &caller.run_id)?;
    let valid = caller.role == "coordinator"
        && caller.session_id == text(&run, "owner_session_id")
        && caller.epoch == int(&run, "epoch")
        && caller.attempt_id.is_none()
        && !caller.capability.is_empty()
        && same(&digest(&caller.capability), text(&run, "capability_hash"));
    if !valid {
        return Err(denied("caller_not_authorized"));
    }
    Ok(run)
}

/// Compare without stopping at the first difference.
/// The reference's `authorize(..., worker=True)`: the coordinator, or the
/// worker of an attempt that is still open (`database.py:50-66`).
pub(super) fn authorize_any(db: &Connection, caller: &Caller) -> Result<Row> {
    let run = get_row(db, "run", &caller.run_id)?;
    if caller.role == "coordinator" {
        return authorize(db, caller);
    }
    let attempt_id = caller.attempt_id.as_deref().unwrap_or_default();
    if caller.role != "worker" || attempt_id.is_empty() {
        return Err(denied("caller_not_authorized"));
    }
    let attempt = get_row(db, "attempt", attempt_id)?;
    let valid = text(&attempt, "run_id") == caller.run_id
        && int(&attempt, "host_epoch") == caller.epoch
        && text(&attempt, "worker_id") == caller.session_id
        && !caller.capability.is_empty()
        && same(&digest(&caller.capability), text(&attempt, "capability_hash"))
        && matches!(
            text(&attempt, "state"),
            "active" | "waiting_reply" | "waiting_approval" | "reported"
        );
    if !valid {
        return Err(denied("caller_not_authorized"));
    }
    Ok(run)
}

fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0, |sum, (x, y)| sum | (x ^ y)) == 0
}

/// The reference's `owned`.
pub(super) fn owned(db: &Connection, kind: &str, id: &str, run_id: &str) -> Result<Row> {
    let row = get_row(db, kind, id)?;
    if text(&row, "run_id") != run_id {
        return Err(denied("wrong_run"));
    }
    Ok(row)
}

/// The receipt of an earlier request with this id, if its payload is the
/// same (`database.py:85`).
pub(super) fn existing_request(
    db: &Connection,
    run_id: &str,
    request_id: &str,
    operation: &str,
    payload: &Json,
) -> Result<Option<Json>> {
    let Some(row) = query(
        db,
        "SELECT * FROM requests WHERE run_id=? AND request_id=?",
        &[&run_id, &request_id],
    )?
    .pop() else {
        return Ok(None);
    };
    if text(&row, "operation") != operation
        || text(&row, "payload_digest") != digest(&encode(payload)?)
    {
        return Err(conflict("request_payload_changed"));
    }
    pyjson::loads(text(&row, "receipt_json"))
        .map(Some)
        .ok_or_else(|| value("record_unavailable"))
}

pub(super) fn save_request(
    db: &Connection,
    run_id: &str,
    request_id: &str,
    operation: &str,
    payload: &Json,
    receipt: &Json,
) -> Result<()> {
    db.execute(
        "INSERT INTO requests VALUES (?,?,?,?,?)",
        params![
            run_id,
            request_id,
            operation,
            digest(&encode(payload)?),
            encode(receipt)?
        ],
    )?;
    Ok(())
}

/// A run that takes no more tasks or workers.
pub(super) fn closed(run: &Row) -> bool {
    matches!(text(run, "state"), "completed" | "cancelled" | "cancelling")
}

pub struct Store {
    root: PathBuf,
    path: PathBuf,
}

impl Store {
    /// Open the store for writing, creating it private to this user, and
    /// bring an older store to the current schema (`database.py:99-129`).
    #[cfg(unix)]
    pub fn open(root: &Path) -> Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
        let root = absolute(root)?;
        if root
            .ancestors()
            .any(|part| part.symlink_metadata().is_ok_and(|m| m.is_symlink()))
        {
            return Err(value("private_store_symlink"));
        }
        // Only the store folder itself is made private; folders above it
        // are made as any folder is (`mkdir(parents=True, mode=0o700)`).
        if let Some(parent) = root.parent() {
            std::fs::create_dir_all(parent)?;
        }
        match std::fs::DirBuilder::new().mode(0o700).create(&root) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => {
                return Err(error.into());
            }
            _ => {}
        }
        // SAFETY: getuid only reads the identity of this process.
        let user = unsafe { getuid() };
        let folder = std::fs::metadata(&root)?;
        if !folder.is_dir() || folder.uid() != user {
            return Err(value("private_store_owner"));
        }
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700))?;
        let path = root.join("state.sqlite3");
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&path)?;
        let info = file.metadata()?;
        if !info.is_file() || info.uid() != user || info.nlink() != 1 {
            return Err(value("private_store_file"));
        }
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        drop(file);
        let store = Self { root, path };
        let db = store.connection()?;
        let version: i64 = db.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if !(0..=DATABASE_VERSION).contains(&version) {
            return Err(value("unsupported_coordination_version"));
        }
        let mode: String = db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))?;
        if mode != "wal" {
            return Err(value("unsupported_coordination_filesystem"));
        }
        initialize(db)?;
        Ok(store)
    }

    #[cfg(not(unix))]
    pub fn open(_: &Path) -> Result<Self> {
        Err(value("private_store_owner"))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Each operation has its own connection, as in the reference.
    pub(super) fn connection(&self) -> Result<Connection> {
        let db = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("PRAGMA foreign_keys=ON; PRAGMA synchronous=FULL")?;
        Ok(db)
    }

    /// Run `work` in one immediate transaction; an error undoes all of it.
    pub(super) fn transaction<T>(&self, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut db = self.connection()?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let out = work(&tx)?;
        tx.commit()?;
        Ok(out)
    }

    /// One record as it is stored.
    pub fn read(&self, kind: &str, id: &str) -> Result<Row> {
        get_row(&self.connection()?, kind, id)
    }

    /// A new run in `planning`. The same owner and preparation give the same
    /// run back, unless the goal or the bounds changed (`store.py:18`).
    pub fn create_run(
        &self,
        owner_session_id: &str,
        goal: &str,
        envelope: &Envelope,
        preparation_id: Option<&str>,
    ) -> Result<String> {
        let bounds = encode(&envelope.data()?)?;
        require_text(owner_session_id, 4096)?;
        require_text(goal, 65536)?;
        let id = new_id("run")?;
        self.transaction(|db| {
            if let Some(preparation) = preparation_id {
                let prior = query(
                    db,
                    "SELECT * FROM runs WHERE owner_session_id=? AND preparation_id=?",
                    &[&owner_session_id, &preparation],
                )?;
                if let Some(prior) = prior.first() {
                    if text(prior, "goal") != goal || text(prior, "envelope") != bounds {
                        return Err(conflict("preparation_changed"));
                    }
                    return Ok(text(prior, "id").to_owned());
                }
            }
            db.execute(
                "INSERT INTO runs(id,owner_session_id,goal,envelope,preparation_id,created_sequence) \
                 VALUES (?,?,?,?,?,?)",
                params![id, owner_session_id, goal, bounds, preparation_id, sequence(db)?],
            )?;
            Ok(id)
        })
    }

    /// Give the owner session its capability, once (`store.py:35`).
    pub fn bind_coordinator(&self, run_id: &str, session_id: &str) -> Result<Caller> {
        self.transaction(|db| {
            let run = get_row(db, "run", run_id)?;
            if text(&run, "owner_session_id") != session_id {
                return Err(denied("wrong_owner"));
            }
            if !text(&run, "capability_hash").is_empty() {
                return Err(denied("owner_fencing_required"));
            }
            let capability = token()?;
            let epoch = int(&run, "epoch");
            db.execute(
                "UPDATE runs SET capability_hash=?,epoch=? WHERE id=?",
                params![digest(&capability), epoch, run_id],
            )?;
            Ok(coordinator(run_id, session_id, epoch, capability))
        })
    }

    /// Replace the coordinator after the old owner has stopped: a new epoch
    /// and capability, and a fresh lease (`store.py:47`).
    pub fn takeover(
        &self,
        run_id: &str,
        session_id: &str,
        prior_owner_stopped: bool,
    ) -> Result<Caller> {
        if !prior_owner_stopped {
            return Err(denied("owner_fencing_required"));
        }
        self.takeover_with(run_id,session_id,|_|Ok(()))
    }

    pub(super) fn takeover_with(&self,run_id:&str,session_id:&str,fence:impl FnOnce(&Connection)->Result<()>)->Result<Caller>{
        self.transaction(|db| {
            let run = get_row(db, "run", run_id)?;
            if text(&run, "owner_session_id") != session_id {
                return Err(denied("wrong_owner"));
            }
            let capability = token()?;
            let epoch = int(&run, "epoch")
                .checked_add(1)
                .ok_or_else(|| value("record_unavailable"))?;
            db.execute(
                "UPDATE runs SET capability_hash=?,epoch=?,lease_until=unixepoch()+60 WHERE id=?",
                params![digest(&capability), epoch, run_id],
            )?;
            fence(db)?;
            Ok(coordinator(run_id, session_id, epoch, capability))
        })
    }

    /// The user's go-ahead: the run starts running under this authority.
    /// Repeating it with the same message and authority changes nothing
    /// (`store.py:60`).
    pub fn approve_run(
        &self,
        caller: &Caller,
        source_message_id: &str,
        authority: &Json,
    ) -> Result<()> {
        require_text(source_message_id, 4096)?;
        let owned_mode = matches!(authority.get("mode").and_then(Json::as_str),Some("foreground" | "managed"));
        let authority = encode(authority)?;
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            if text(&run, "state") == "running"
                && text(&run, "source_message_id") == source_message_id
            {
                if text(&run, "authority") != authority {
                    return Err(conflict("authorization_changed"));
                }
                return Ok(());
            }
            let supervised=owned_mode && db.table_exists(None,"supervision_meta")?;
            if supervised {
                let payload=Json::map([("authority",Json::text(&authority))]);
                if text(&run,"source_message_id")==source_message_id ||
                    existing_request(db,&caller.run_id,source_message_id,"run.start",&payload)?.is_some() {
                    return Err(denied("fresh_approval_required"));
                }
                let receipt=Json::map([("state",Json::text("running")),("epoch",Json::int(caller.epoch))]);
                save_request(db,&caller.run_id,source_message_id,"run.start",&payload,&receipt)?;
                db.execute("UPDATE runs SET state='awaiting_approval' WHERE id=? AND state='paused'",[&caller.run_id])?;
            }
            let moved = db.execute(
                "UPDATE runs SET state='running' WHERE id=? AND state IN ('planning','awaiting_approval')",
                [&caller.run_id],
            )?;
            if moved != 1 {
                return Err(conflict("run_already_authorized"));
            }
            db.execute(
                "UPDATE runs SET authority=?,source_message_id=?,lease_until=unixepoch()+60 WHERE id=?",
                params![authority, source_message_id, caller.run_id],
            )?;
            Ok(())
        })
    }

    /// A new task of the run. A repeated request id gives the same task back
    /// (`store.py:73`).
    pub fn add_task(
        &self,
        caller: &Caller,
        spec: &TaskSpec,
        request_id: Option<&str>,
    ) -> Result<String> {
        let data = spec.data()?;
        let id = new_id("task")?;
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            if let Some(request) = request_id
                && let Some(prior) =
                    existing_request(db, &caller.run_id, request, "create_task", &data)?
            {
                return prior
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| value("record_unavailable"));
            }
            if closed(&run) {
                return Err(conflict("run_closed"));
            }
            for dependency in &spec.dependencies {
                owned(db, "task", dependency, &caller.run_id)?;
            }
            db.execute(
                "INSERT INTO tasks(id,run_id,spec,created_sequence) VALUES (?,?,?,?)",
                params![id, caller.run_id, encode(&data)?, sequence(db)?],
            )?;
            if let Some(request) = request_id {
                save_request(db, &caller.run_id, request, "create_task", &data, &Json::text(&id))?;
            }
            Ok(id)
        })
    }

    /// A new worker of the run, in an existing folder that is not a
    /// symbolic link (`store.py:88`).
    pub fn add_worker(
        &self,
        caller: &Caller,
        workspace: &Path,
        request_id: Option<&str>,
        request_payload: Option<&Json>,
    ) -> Result<String> {
        let workspace = absolute(workspace)?;
        let info = workspace.symlink_metadata();
        if !info.is_ok_and(|m| m.is_dir()) {
            return Err(value("invalid_workspace"));
        }
        let workspace = workspace
            .to_str()
            .ok_or_else(|| value("invalid_workspace"))?;
        let id = new_id("worker")?;
        let payload = Json::map([
            ("workspace", Json::text(workspace)),
            ("context", request_payload.cloned().unwrap_or(Json::Null)),
        ]);
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            if let Some(request) = request_id
                && let Some(prior) =
                    existing_request(db, &caller.run_id, request, "create_worker", &payload)?
            {
                return prior
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| value("record_unavailable"));
            }
            if closed(&run) {
                return Err(conflict("run_closed"));
            }
            db.execute(
                "INSERT INTO workers(id,run_id,workspace,created_sequence) VALUES (?,?,?,?)",
                params![id, caller.run_id, workspace, sequence(db)?],
            )?;
            if let Some(request) = request_id {
                save_request(
                    db,
                    &caller.run_id,
                    request,
                    "create_worker",
                    &payload,
                    &Json::text(&id),
                )?;
            }
            Ok(id)
        })
    }
}

fn coordinator(run_id: &str, session_id: &str, epoch: i64, capability: String) -> Caller {
    Caller {
        run_id: run_id.into(),
        session_id: session_id.into(),
        epoch,
        role: "coordinator",
        attempt_id: None,
        capability,
    }
}

#[cfg(unix)]
unsafe extern "C" {
    fn getuid() -> u32;
}

/// Create what is missing and record the version, in one transaction
/// (`migrations.py:11`).
fn initialize(mut db: Connection) -> Result<()> {
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let version: i64 = tx.query_row("PRAGMA user_version", [], |r| r.get(0))?;
    if !(0..=DATABASE_VERSION).contains(&version) {
        return Err(value("unsupported_coordination_version"));
    }
    if (1..=3).contains(&version) {
        upgrade_columns(&tx)?;
    }
    for statement in SCHEMA.split(SUPERVISION).next().unwrap().split(';') {
        if !statement.trim().is_empty() {
            tx.execute(statement, [])?;
        }
    }
    let unordered: Vec<String> = {
        let mut found =
            tx.prepare("SELECT id FROM handoffs WHERE created_sequence=0 ORDER BY rowid")?;
        found
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    for id in unordered {
        let order = sequence(&tx)?;
        tx.execute(
            "UPDATE handoffs SET created_sequence=? WHERE id=?",
            params![order, id],
        )?;
    }
    tx.execute_batch(&format!("PRAGMA user_version={DATABASE_VERSION}"))?;
    tx.commit()?;
    Ok(())
}

/// Add the columns an older store lacks. Their definitions come only from
/// the bundled schema (`migrations.py:32`).
fn upgrade_columns(db: &Connection) -> Result<()> {
    type Column = (String, String, bool, Option<String>, bool);
    fn columns(db: &Connection, table: &str) -> Result<Vec<Column>> {
        let mut found = db.prepare(&format!("PRAGMA table_info(\"{table}\")"))?;
        let rows = found.query_map([], |r| {
            Ok((
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, i64>(5)? != 0,
            ))
        })?;
        Ok(rows.collect::<std::result::Result<_, _>>()?)
    }
    let expected = Connection::open_in_memory()?;
    expected.execute_batch(SCHEMA)?;
    let tables: Vec<String> = {
        let mut found = expected.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name!='sqlite_sequence'",
        )?;
        found
            .query_map([], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?
    };
    for table in tables {
        let existing: Vec<String> = columns(db, &table)?.into_iter().map(|c| c.0).collect();
        if existing.is_empty() {
            continue;
        }
        for (name, kind, required, default, primary) in columns(&expected, &table)? {
            if existing.contains(&name) {
                continue;
            }
            if primary || (required && default.is_none()) {
                return Err(value("unsupported_coordination_migration"));
            }
            let mut definition = format!("\"{name}\" {kind}");
            if let Some(default) = &default {
                definition.push_str(" DEFAULT ");
                definition.push_str(default);
            }
            if required {
                definition.push_str(" NOT NULL");
            }
            db.execute(
                &format!("ALTER TABLE \"{table}\" ADD COLUMN {definition}"),
                [],
            )?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A store with one run and one open attempt, made as the reference's
    /// rows are; returns the coordinator and the attempt's worker.
    fn fixture() -> (tempfile::TempDir, Store, Caller, Caller) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let store = Store::open(&root.join("store")).unwrap();
        let run = store.create_run("parent", "Goal", &Envelope::default(), None).unwrap();
        let coordinator = store.bind_coordinator(&run, "parent").unwrap();
        let spec = TaskSpec {
            title: "T".into(),
            instructions: "Do".into(),
            acceptance: vec!["Done".into()],
            role: "reader".into(),
            dependencies: vec![],
        };
        let task = store.add_task(&coordinator, &spec, None).unwrap();
        let worker = store.add_worker(&coordinator, &root, None, None).unwrap();
        store
            .transaction(|db| {
                db.execute(
                    "INSERT INTO attempts(id,run_id,task_id,worker_id,task_revision,state,host_epoch,capability_hash,created_sequence) \
                     VALUES ('attempt_a',?,?,?,1,'active',3,?,?)",
                    params![run, task, worker, digest("worker-secret"), sequence(db)?],
                )?;
                Ok(())
            })
            .unwrap();
        let caller = Caller {
            run_id: run,
            session_id: worker,
            epoch: 3,
            role: "worker",
            attempt_id: Some("attempt_a".into()),
            capability: "worker-secret".into(),
        };
        (dir, store, coordinator, caller)
    }

    fn allowed(store: &Store, caller: &Caller) -> Result<String> {
        store.transaction(|db| Ok(text(&authorize_any(db, caller)?, "id").to_owned()))
    }

    #[test]
    fn the_worker_of_an_open_attempt_is_authorized_beside_the_coordinator() {
        let (_dir, store, coordinator, worker) = fixture();
        assert_eq!(allowed(&store, &coordinator), Ok(coordinator.run_id.clone()));
        assert_eq!(allowed(&store, &worker), Ok(worker.run_id.clone()));
        // The coordinator-only check still refuses a worker.
        assert_eq!(
            store.transaction(|db| authorize(db, &worker).map(|_| ())),
            Err(denied("caller_not_authorized"))
        );
        for state in ["waiting_reply", "waiting_approval", "reported"] {
            store
                .transaction(|db| Ok(db.execute("UPDATE attempts SET state=?", [state])?))
                .unwrap();
            assert_eq!(allowed(&store, &worker), Ok(worker.run_id.clone()), "{state}");
        }
    }

    #[test]
    fn a_worker_with_any_wrong_part_is_refused() {
        let (_dir, store, coordinator, worker) = fixture();
        let changed = |change: &dyn Fn(&mut Caller)| {
            let mut caller = worker.clone();
            change(&mut caller);
            allowed(&store, &caller)
        };
        for attempt in [
            changed(&|c| c.capability = "guess".into()),
            changed(&|c| c.capability.clear()),
            changed(&|c| c.epoch = 2),
            changed(&|c| c.session_id = "worker_other".into()),
            changed(&|c| c.attempt_id = None),
            changed(&|c| c.attempt_id = Some(String::new())),
            changed(&|c| c.role = "reader"),
            // The coordinator's capability does not make a worker.
            changed(&|c| c.capability = coordinator.capability.clone()),
        ] {
            assert_eq!(attempt, Err(denied("caller_not_authorized")));
        }
        // An attempt that does not exist is the reference's missing record.
        assert_eq!(
            changed(&|c| c.attempt_id = Some("attempt_none".into())),
            Err(value("record_unavailable"))
        );
        // The missing record wins over the missing capability, as the
        // reference reads the attempt first.
        assert_eq!(
            changed(&|c| {
                c.attempt_id = Some("attempt_none".into());
                c.capability.clear();
            }),
            Err(value("record_unavailable"))
        );
        // An attempt of another run.
        let other = store.create_run("parent", "Other", &Envelope::default(), None).unwrap();
        assert_eq!(
            changed(&|c| c.run_id = other.clone()),
            Err(denied("caller_not_authorized"))
        );
        for state in ["reserved", "completed", "failed", "cancelled"] {
            store
                .transaction(|db| Ok(db.execute("UPDATE attempts SET state=?", [state])?))
                .unwrap();
            assert_eq!(allowed(&store, &worker), Err(denied("caller_not_authorized")), "{state}");
        }
        // An attempt whose hash was never set matches nothing.
        store
            .transaction(|db| {
                Ok(db.execute("UPDATE attempts SET state='active',capability_hash=NULL", [])?)
            })
            .unwrap();
        assert_eq!(allowed(&store, &worker), Err(denied("caller_not_authorized")));
    }
}
