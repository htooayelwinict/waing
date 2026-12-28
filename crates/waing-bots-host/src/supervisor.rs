//! Owner of private engine launch and reconnect. The host directory lock
//! guards epoch changes. Each message uses a new pair of challenges.
use crate::{Host, Result, fault, ipc};
use waing_bots_wire::{
    Actor,
    engine::{read_message, sign, verify, write_message},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{
    fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    net::UnixStream,
    process::CommandExt,
};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

#[cfg(test)]
thread_local! { pub(crate) static ACK_WRITES:std::cell::Cell<usize>=const{std::cell::Cell::new(0)}; }

#[cfg(test)]
thread_local! { static BEFORE_INTENT:std::cell::RefCell<Option<Box<dyn FnOnce()>>>=const{std::cell::RefCell::new(None)}; }

#[cfg(all(test, target_os = "macos"))]
thread_local! { static BEFORE_PAIR:std::cell::RefCell<Option<Box<dyn FnOnce()>>>=const{std::cell::RefCell::new(None)}; }

#[derive(Debug, PartialEq)]
pub enum Outcome {
    Attached { cursor: i64 },
}

pub use waing_bots_wire::engine::Attempt;
use waing_bots_wire::engine::{Cursor, Hello, Snapshot};

pub(crate) fn extend_history(previous: &str, entry: Value) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(json!([previous, entry]).to_string()))
}

pub(crate) struct VerifiedPrefix {
    pub generation: i64,
    pub version: i64,
    pub cursor: i64,
    pub history: String,
}

struct AdmissionPrefix {
    generation: i64,
    version: i64,
    revision: i64,
    cursor: i64,
    history: String,
}
pub struct Supervisor {
    provider: Option<waing_host::openai::client::Client>,
    mail_tool_operation: Option<String>,
    pub(crate) board: Option<crate::orchestration::board_turn::Binding>,
    offline_fixture: Option<&'static str>,
    admissions: std::sync::Mutex<std::collections::HashMap<String, AdmissionPrefix>>,
    pub(crate) host: Host,
    root: File,
    pub(crate) prefixes: std::sync::Mutex<std::collections::HashMap<String, VerifiedPrefix>>,
}

pub(crate) fn storage<T>(_: T) -> waing_bots_wire::Fault {
    fault("storage_error")
}
fn transport<T>(_: T) -> waing_bots_wire::Fault {
    fault("engine_unavailable")
}

fn native_filename(generation: i64) -> String {
    if generation == 1 {
        "sdk.sqlite3".into()
    } else {
        format!("sdk-{generation}.sqlite3")
    }
}

fn directory(path: &Path) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(path)
        .map_err(storage)?;
    let m = file.metadata().map_err(storage)?;
    if m.uid() != nix::unistd::geteuid().as_raw() || m.mode() & 0o077 != 0 {
        return Err(fault("access_denied"));
    }
    Ok(file)
}

fn endpoint_name(generation: i64) -> String {
    if generation == 1 {
        "engine.sock".to_owned()
    } else {
        format!("engine-{generation}.sock")
    }
}

/// A killed runner cannot unlink its listener. During managed shutdown the
/// host still owns the profile. Require the runner's directory lease too,
/// and consider only recorded sessions and generations.
pub(crate) fn clear_stopped_endpoints(host: &Host) -> Result<()> {
    let db = host.connection()?;
    let present: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='engine_attempts')",
        [], |row| row.get(0),
    ).map_err(storage)?;
    if !present { return Ok(()); }
    let mut query = db.prepare(
        "SELECT session,generation FROM engine_attempts
         UNION SELECT session,generation FROM engine_events",
    ).map_err(storage)?;
    let rows = query.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?)))
        .map_err(storage)?;
    let engines = directory(&ipc::short_path(&host.directory)?.join("engines"))?;
    for row in rows {
        let (session, generation) = row.map_err(storage)?;
        if generation < 1 || session.len() != 32 || !session.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(fault("recovery_required"));
        }
        let dir = directory(&ipc::short_path(&engines)?.join(session))?;
        dir.try_lock().map_err(|_| fault("recovery_required"))?;
        let path = ipc::short_path(&dir)?.join(endpoint_name(generation));
        let meta = match path.symlink_metadata() {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            result => result.map_err(storage)?,
        };
        if !meta.file_type().is_socket() || meta.mode() & 0o077 != 0
            || meta.uid() != nix::unistd::geteuid().as_raw() || meta.nlink() != 1 {
            return Err(fault("access_denied"));
        }
        fs::remove_file(&path).map_err(storage)?;
        dir.sync_all().map_err(storage)?;
    }
    Ok(())
}

fn supports_recovery(capabilities: &Value) -> bool {
    capabilities.as_array().is_some_and(|provided| {
        ["admit", "ack", "events", "receipt", "snapshot"]
            .iter()
            .all(|name| provided.iter().any(|entry| entry.as_str() == Some(*name)))
    })
}

// Darwin lacks SOCK_CLOEXEC. Exclude detached launches until the new
// descriptor is marked close-on-exec, before connecting it to any peer.
#[cfg(target_os = "macos")]
static ENGINE_EXEC: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn connect_engine(path: &Path) -> Result<UnixStream> {
    use nix::sys::socket::{AddressFamily, SockFlag, SockType, UnixAddr, connect, socket};
    use std::os::fd::AsRawFd;
    let addr = UnixAddr::new(path).map_err(transport)?;
    #[cfg(target_os = "linux")]
    let flags = SockFlag::SOCK_CLOEXEC;
    #[cfg(target_os = "macos")]
    let (guard, flags) = (ENGINE_EXEC.lock().map_err(transport)?, SockFlag::empty());
    let fd = socket(AddressFamily::Unix, SockType::Stream, flags, None).map_err(transport)?;
    #[cfg(target_os = "macos")]
    {
        use nix::fcntl::{FcntlArg, FdFlag, fcntl};
        fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC)).map_err(transport)?;
        drop(guard);
    }
    let stream = UnixStream::from(fd);
    stream.set_nonblocking(true).map_err(transport)?;
    // Unix-domain connects complete locally. Treat a saturated listener as
    // unavailable before any request bytes have been transmitted.
    connect(stream.as_raw_fd(), &addr).map_err(transport)?;
    stream.set_nonblocking(false).map_err(transport)?;
    Ok(stream)
}

// Keep invalid receipt text representable for recovery, but fence it above
// every valid engine cursor. SQLite uses the matching expression index.
const RECEIPT_CURSOR:&str="SELECT COALESCE(MAX(CASE WHEN json_valid(receipt) THEN CASE WHEN json_type(receipt,'$.cursor')='integer' AND json_extract(receipt,'$.cursor')>0 THEN json_extract(receipt,'$.cursor') ELSE 9223372036854775807 END ELSE 9223372036854775807 END),0)
    FROM engine_intents WHERE session=? AND generation=? AND receipt IS NOT NULL";

// The field order matches Journal._outcome, including null dispatch
// positions for queued turns settled by cancellation.
fn verified_outcomes(
    journal: &rusqlite::Connection,
    attempt: &Attempt,
    key: &[u8; 32],
) -> rusqlite::Result<bool> {
    let mut query = journal.prepare(
        "SELECT id,digest,cursor,executor,started,finished,result,outcome FROM operations",
    )?;
    let mut rows = query.query([])?;
    while let Some(row) = rows.next()? {
        let fields = json!([
            attempt.session,
            attempt.generation,
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, Option<i64>>(3)?,
            row.get::<_, Option<i64>>(4)?,
            row.get::<_, i64>(5)?,
            row.get::<_, String>(6)?
        ]);
        if !verify(
            key,
            "journal-settlement",
            &fields,
            &row.get::<_, String>(7)?,
        ) {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Supervisor {
    pub fn new(host: &Host) -> Result<Self> {
        let path = ipc::short_path(&host.directory)?.join("engines");
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(storage(e)),
            _ => (),
        }
        let root = directory(&path)?;
        host.directory.sync_all().map_err(storage)?;
        host.connection()?.execute_batch("
            CREATE TABLE IF NOT EXISTS engine_attempts(
                session TEXT PRIMARY KEY, secret BLOB NOT NULL, epoch INTEGER NOT NULL,
                owner TEXT NOT NULL,generation INTEGER NOT NULL DEFAULT 1,cursor INTEGER NOT NULL DEFAULT 0,pid INTEGER,
                starting INTEGER NOT NULL DEFAULT 1);
            CREATE TABLE IF NOT EXISTS engine_intents(session TEXT,op TEXT,digest TEXT NOT NULL,receipt TEXT,proof TEXT,body TEXT NOT NULL,refusal TEXT,generation INTEGER NOT NULL,dispatched INTEGER NOT NULL DEFAULT 0,dispatch_nonce TEXT,PRIMARY KEY(session,generation,op));
            CREATE INDEX IF NOT EXISTS pending_intents ON engine_intents(session,generation,dispatched) WHERE receipt IS NULL AND refusal IS NULL;
            CREATE INDEX IF NOT EXISTS engine_receipt_cursor ON engine_intents(session,generation,
                CASE WHEN json_valid(receipt) THEN CASE WHEN json_type(receipt,'$.cursor')='integer' AND json_extract(receipt,'$.cursor')>0 THEN json_extract(receipt,'$.cursor') ELSE 9223372036854775807 END ELSE 9223372036854775807 END) WHERE receipt IS NOT NULL;
            CREATE TABLE IF NOT EXISTS engine_events(session TEXT,cursor INTEGER,op TEXT NOT NULL,kind TEXT NOT NULL,generation INTEGER NOT NULL,proof TEXT NOT NULL,result TEXT,PRIMARY KEY(session,generation,cursor));
            CREATE INDEX IF NOT EXISTS engine_terminal ON engine_events(session,generation,op) WHERE kind IN ('settled','cancelled');
        ").map_err(storage)?;
        // Adding nullable storage never certifies a prefix. An interrupted
        // conversion is still identifiable by its signed legacy terminal rows.
        {
            let mut db = host.connection()?;
            let tx = db
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(storage)?;
            let bound:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('engine_attempts') WHERE name='implementation')",[],|row|row.get(0)).map_err(storage)?;
            if !bound {
                // Every pre-native attempt belongs to the reference interpreter.
                tx.execute_batch("ALTER TABLE engine_attempts ADD COLUMN implementation TEXT NOT NULL DEFAULT 'python-v1'").map_err(storage)?;
            }
            let has_result:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('engine_events') WHERE name='result')",[],|r|r.get(0)).map_err(storage)?;
            if !has_result {
                tx.execute_batch("ALTER TABLE engine_events ADD COLUMN result TEXT")
                    .map_err(storage)?;
            }
            tx.execute_batch("CREATE TABLE IF NOT EXISTS engine_conversions(session TEXT,generation INTEGER,version INTEGER NOT NULL,PRIMARY KEY(session,generation))").map_err(storage)?;
            tx.commit().map_err(storage)?;
        }
        Ok(Self {
            offline_fixture: None,
            provider: None,
            mail_tool_operation: None,
            board: None,
            host: host.clone(),
            prefixes: Default::default(),
            admissions: Default::default(),
            root,
        })
    }

    pub fn openai(host: &Host, client: waing_host::openai::OpenAi) -> Result<Self> {
        Self::provider(host, client.into())
    }
    pub(crate) fn openai_mail(host: &Host, client: waing_host::openai::OpenAi, id: &str) -> Result<Self> {
        if id.len() != 32 || !id.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) {
            return Err(fault("invalid_request"));
        }
        let mut s = Self::openai(host,client)?;
        s.mail_tool_operation = Some(format!("mail-{id}"));
        Ok(s)
    }

    pub(crate) fn can_bind_board(&self) -> bool {
        use waing_host::openai::client::Client;
        self.mail_tool_operation.is_none() && matches!(&self.provider,
            Some(Client::OpenAi(_) | Client::Bedrock(_)))
    }

    pub fn bedrock(host: &Host, client: waing_host::openai::Bedrock) -> Result<Self> {
        Self::provider(host, client.into())
    }

    pub(crate) fn mail_tools(&self, op: &str) -> bool {
        self.mail_tool_operation.as_deref() == Some(op)
    }
    pub fn anthropic(
        host: &Host,
        client: waing_host::openai::anthropic::Anthropic,
    ) -> Result<Self> {
        Self::provider(host, client.into())
    }
    fn provider(host: &Host, client: waing_host::openai::client::Client) -> Result<Self> {
        let mut supervisor = Self::native(host)?;
        supervisor.provider = Some(client);
        Ok(supervisor)
    }

    pub fn native(host: &Host) -> Result<Self> {
        Self::new(host)
    }

    /// Only used by qualification with isolated synthetic sessions.
    pub fn offline_fixture(host: &Host) -> Result<Self> {
        Self::offline_scenario(host, "allow")
    }
    pub fn offline_scenario(host: &Host, case: &str) -> Result<Self> {
        let mut s = Self::native(host)?;
        s.offline_fixture = Some(match case {
            "allow" => "--offline-fixture=allow",
            "deny" => "--offline-fixture=deny",
            "cancel" => "--offline-fixture=cancel",
            "mid_cancel" => "--offline-fixture=mid_cancel",
            _ => return Err(fault("invalid_request")),
        });
        Ok(s)
    }
    fn runner_identity(&self) -> String {
        self.provider
            .as_ref()
            .map(|p| p.route())
            .unwrap_or_else(|| "rust-v1".into())
    }
    pub(crate) fn implementation(&self) -> String {
        self.offline_fixture
            .map(str::to_owned)
            .unwrap_or_else(|| self.runner_identity())
    }
    pub fn launch(&self, runner: &Path) -> Result<(Attempt, Child)> {
        self.launch_bound(runner, None)
    }

    /// Use the durable chat ID as the runner ID. Recovery can attach to it
    /// directly, with no second mapping to repair after a process exit.
    pub fn launch_chat(
        &self,
        runner: &Path,
        actor: &Actor,
        session: &str,
    ) -> Result<(Attempt, Child)> {
        if session.len() != 32
            || !session.bytes().all(|b| b.is_ascii_hexdigit())
            || actor.host != "local"
            || actor.tenant != "local"
            || actor.person.trim().is_empty()
        {
            return Err(fault("access_denied"));
        }
        self.host.check_bot_start(&actor.bot)?;
        let viewer = match actor.role.as_str() {
            "owner" if actor.person == "owner" => "owner".to_owned(),
            "member" => format!("account:{}", actor.person),
            _ => return Err(fault("access_denied")),
        };
        self.launch_bound(runner, Some((actor, session, &viewer)))
    }

    pub(crate) fn launch_group(&self, runner:&Path, bot:&str, session:&str) -> Result<(Attempt,Child)> {
        if session.len()!=32 || !session.bytes().all(|b|b.is_ascii_hexdigit()) {
            return Err(fault("access_denied"));
        }
        self.host.check_bot_start(bot)?;
        self.launch_bound(runner,Some((&ipc::owner(bot),session,"group")))
    }

    fn launch_bound(
        &self,
        runner: &Path,
        chat: Option<(&Actor, &str, &str)>,
    ) -> Result<(Attempt, Child)> {
        let _start = self.host.starts.read().map_err(storage)?;
        crate::store::require_switch(&*self.host.connection()?)?;
        let (session, key): (String, [u8; 32]) = self
            .host
            .connection()?
            .query_row(
                "SELECT lower(hex(randomblob(16))), randomblob(32)",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(storage)?;
        let session = if let Some((actor, id, viewer)) = chat {
            let db = self.host.connection()?;
            let authorized:bool=db.query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_chats WHERE id=? AND bot=? AND viewer=? AND retired=0)",
                params![id,actor.bot,viewer],|r|r.get(0)).map_err(storage)?;
            if !authorized {
                return Err(fault("access_denied"));
            }
            id.to_owned()
        } else {
            session
        };
        let path = ipc::short_path(&self.root)?.join(&session);
        let dir = if chat.is_some() {
            // A preexisting path has no trustworthy association with this chat.
            match path.symlink_metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                _ => return Err(fault("recovery_required")),
            }
        } else {
            fs::DirBuilder::new()
                .mode(0o700)
                .create(&path)
                .map_err(storage)?;
            let dir = directory(&path)?;
            self.root.sync_all().map_err(storage)?;
            Some(dir)
        };
        {
            let mut db = self.host.connection()?;
            let tx = db.transaction().map_err(storage)?;
            if let Some((actor, id, viewer)) = chat {
                crate::store::require_enabled(&tx, &actor.bot)?;
                tx.execute_batch(crate::identity::TABLES).map_err(storage)?;
                let bound=tx.execute(
                    "INSERT INTO engine_principals(session,bot,principal,chat,preparing)
                     SELECT id,bot,?,1,1 FROM bot_chats WHERE id=? AND bot=? AND viewer=? AND retired=0",
                    params![Self::principal(&json!(actor)),id,actor.bot,viewer]).map_err(storage)?;
                if bound != 1 {
                    return Err(fault("access_denied"));
                }
            }
            tx.execute(
                "INSERT INTO engine_attempts(session,secret,epoch,owner,implementation) VALUES(?,?,1,?,?)",
                params![session,key,self.host.instance,self.implementation()]).map_err(storage)?;
            tx.commit().map_err(storage)?;
        }
        let a = Attempt {
            session,
            epoch: 1,
            generation: 1,
        };
        let dir = match dir {
            Some(dir) => dir,
            None => self.prepare_chat_dir(&a, false)?,
        };
        let child = self.spawn(runner, &dir, &a, key, false, None)?;
        Ok((a, child))
    }

    // Only a committed, pre-spawn attempt can own an unfinished directory.
    // Once preparation completes, recovery may never recreate a lost journal.
    fn prepare_chat_dir(&self, a: &Attempt, recovering: bool) -> Result<File> {
        let path = ipc::short_path(&self.root)?.join(&a.session);
        match fs::DirBuilder::new().mode(0o700).create(&path) {
            Ok(()) => (),
            Err(e) if recovering && e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(storage(e)),
        }
        let dir = directory(&path)?;
        if fs::read_dir(ipc::short_path(&dir)?)
            .map_err(storage)?
            .next()
            .is_some()
        {
            return Err(fault("recovery_required"));
        }
        self.root.sync_all().map_err(storage)?;
        #[cfg(test)]
        crate::recovery_cuts::at("chat_directory");
        let changed=self.host.connection()?.execute(
            "UPDATE engine_principals SET preparing=0 WHERE session=?1 AND preparing=1 AND chat=1
             AND EXISTS(SELECT 1 FROM engine_attempts WHERE session=?1 AND starting=1
                AND pid IS NULL AND owner=?2 AND epoch=?3 AND generation=?4)",
            params![a.session,self.host.instance,a.epoch,a.generation]).map_err(storage)?;
        if changed != 1 {
            return Err(fault("fenced"));
        }
        Ok(dir)
    }

    pub fn recover_detached(&self, a: &Attempt, runner: &Path) -> Result<Child> {
        let (key, _) = self.credentials(a)?;
        let (pid, starting) = self.require_exit(a)?;
        let preparing:bool=starting && pid.is_none() && self.host.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM engine_principals WHERE session=? AND chat=1 AND preparing=1)",
            [&a.session],|r|r.get(0)).map_err(storage)?;
        let dir = if preparing {
            self.prepare_chat_dir(a, true)?
        } else {
            directory(&ipc::short_path(&self.root)?.join(&a.session))?
        };
        let journal = native_filename(a.generation);
        let resume = !starting
            || ipc::short_path(&dir)?
                .join(journal)
                .try_exists()
                .map_err(storage)?;
        self.spawn(runner, &dir, a, key, resume, pid)
            .map_err(|_| fault("recovery_required"))
    }

    fn require_exit(&self, a: &Attempt) -> Result<(Option<u32>, bool)> {
        let (pid,starting): (Option<u32>,bool) = self
            .host
            .connection()?
            .query_row(
                "SELECT pid,starting FROM engine_attempts WHERE session=? AND generation=? AND epoch=?",
                params![a.session, a.generation, a.epoch],
                |row| Ok((row.get(0)?,row.get(1)?)),
            )
            .map_err(storage)?;
        if starting && pid.is_none() {
            return Ok((None, true));
        }
        let pid = pid
            .and_then(|p| i32::try_from(p).ok())
            .filter(|p| *p > 0)
            .ok_or_else(|| fault("recovery_required"))?;
        // Signal zero only checks existence. A reused PID or inaccessible
        // process must block recovery. The child must also obtain the exclusive
        // session lock before inspecting the old journal.
        // SAFETY: positive persisted process ID, no pointer arguments.
        if unsafe { nix::libc::kill(pid, 0) } == 0
            || std::io::Error::last_os_error().raw_os_error() != Some(nix::libc::ESRCH)
        {
            return Err(fault("session_busy"));
        }
        Ok((Some(pid as u32), starting))
    }

    pub fn next_attempt(&self, previous: &Attempt, runner: &Path) -> Result<(Attempt, Child)> {
        let (previous_key, cursor) = self.credentials(previous)?;
        self.check_prefix(previous, cursor)?;
        let (pid, starting) = self.require_exit(previous)?;
        if starting {
            return Err(fault("recovery_required"));
        }
        let dir = directory(&ipc::short_path(&self.root)?.join(&previous.session))?;
        dir.try_lock().map_err(|_| fault("session_busy"))?;
        let name = native_filename(previous.generation);
        let parent = ipc::short_path(&dir)?;
        let path = parent.join(&name);
        for suffix in ["", "-journal", "-wal", "-shm"] {
            let meta = match parent.join(format!("{name}{suffix}")).symlink_metadata() {
                Ok(meta) => meta,
                Err(e) if !suffix.is_empty() && e.kind() == std::io::ErrorKind::NotFound => {
                    continue;
                }
                Err(_) => return Err(fault("recovery_required")),
            };
            if !meta.is_file()
                || meta.nlink() != 1
                || meta.uid() != nix::unistd::geteuid().as_raw()
                || meta.mode() & 0o077 != 0
            {
                return Err(fault("recovery_required"));
            }
        }
        let mut db = self.host.connection()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        let host_hash =
            Self::read_projection(&tx, previous, &previous_key, cursor, Default::default())?;
        {
            let journal = crate::local_db::open(
                &path,
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
                    | rusqlite::OpenFlags::SQLITE_OPEN_NOFOLLOW,
            )
            .map_err(|_| fault("recovery_required"))?;
            journal.execute_batch("BEGIN").map_err(storage)?;
            {
                let invalid = || fault("recovery_required");
                use sha2::{Digest, Sha256};
                let mut file = OpenOptions::new()
                    .read(true)
                    .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
                    .open(parent.join(format!("seal-{}", previous.generation)))
                    .map_err(|_| invalid())?;
                let meta = file.metadata().map_err(|_| invalid())?;
                if !meta.is_file()
                    || meta.len() > 4096
                    || meta.mode() & 0o077 != 0
                    || meta.nlink() != 1
                    || meta.uid() != nix::unistd::geteuid().as_raw()
                {
                    return Err(invalid());
                }
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).map_err(|_| invalid())?;
                let seal: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
                let fields = &seal["fields"];
                let revision = fields[4].as_i64().filter(|n| *n >= 0).ok_or_else(invalid)?;
                let (_, history) = Self::read_admissions(
                    &tx,
                    previous,
                    &previous_key,
                    revision,
                    (0, 0, String::new()),
                )?;
                let payload: Vec<u8> = journal
                    .query_row("SELECT payload FROM checkpoint WHERE id=1", [], |row| {
                        row.get(0)
                    })
                    .map_err(|_| invalid())?;
                let digest = format!("{:x}", Sha256::digest(&payload));
                let epoch = fields[0]["epoch"]
                    .as_i64()
                    .filter(|e| *e > 0 && *e <= previous.epoch)
                    .ok_or_else(invalid)?;
                let scope = json!({"session":previous.session,"generation":previous.generation,"epoch":epoch});
                if fields != &json!([scope, cursor, host_hash, history, revision, digest])
                    || !verify(
                        &previous_key,
                        "native-seal",
                        fields,
                        seal["signature"].as_str().ok_or_else(invalid)?,
                    )
                {
                    return Err(invalid());
                }
            }
        }
        let generation = previous
            .generation
            .checked_add(1)
            .ok_or_else(|| fault("fenced"))?;
        let scope = Attempt {
            session: previous.session.clone(),
            epoch: previous.epoch,
            generation,
        };
        // Only settled, projected operations permit a generation change.
        let key=tx.query_row(
            "UPDATE engine_attempts SET generation=?1,secret=randomblob(32),cursor=0,pid=NULL,starting=1
             WHERE session=?2 AND generation=?3 AND epoch=?4 AND owner=?5 AND pid=?6 AND cursor=?7 AND secret=?8
             AND NOT EXISTS (SELECT 1 FROM engine_intents i WHERE i.session=?2 AND i.generation=?3
                 AND i.refusal IS NULL AND (i.receipt IS NULL OR NOT EXISTS(
                    SELECT 1 FROM engine_events e WHERE e.session=?2 AND e.generation=?3 AND e.op=i.op
                    AND kind IN ('settled','cancelled'))))
             RETURNING secret",
            params![generation,scope.session,previous.generation,scope.epoch,self.host.instance,pid,cursor,previous_key],|r|r.get(0))
            .map_err(|_|fault("recovery_required"))?;
        tx.commit().map_err(storage)?;
        drop(db);
        dir.unlock().map_err(storage)?;
        let child = self.spawn(runner, &dir, &scope, key, false, None)?;
        Ok((scope, child))
    }

    fn spawn(
        &self,
        runner: &Path,
        dir: &File,
        a: &Attempt,
        key: [u8; 32],
        resume: bool,
        previous_pid: Option<u32>,
    ) -> Result<Child> {
        #[cfg(target_os = "macos")]
        let guard = ENGINE_EXEC.lock().map_err(transport)?;
        #[cfg(all(test, target_os = "macos"))]
        if let Some(f) = BEFORE_PAIR.take() {
            f();
        }
        let (mut boot, child_socket) = UnixStream::pair().map_err(transport)?;
        #[cfg(target_os = "macos")]
        drop(guard);
        boot.set_read_timeout(Some(Duration::from_secs(90)))
            .map_err(transport)?;
        let mut command = Command::new(runner);
        let pristine_start = self.host.connection()?.query_row(
            "SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=?1 AND generation=?2 AND epoch=?3 AND owner=?4 AND secret=?5 AND starting=1 AND cursor=0
                AND NOT EXISTS(SELECT 1 FROM engine_intents WHERE session=?1 AND generation=?2)
                AND NOT EXISTS(SELECT 1 FROM engine_events WHERE session=?1 AND generation=?2))",
            params![a.session,a.generation,a.epoch,self.host.instance,key],|r|r.get::<_,bool>(0)).map_err(storage)?;
        let mode = match (resume, pristine_start) {
            (true, true) => Some("interrupted"),
            (true, false) => Some("resume"),
            (false, false) => return Err(fault("recovery_required")),
            (false, true) => None,
        };
        command
            .arg(&a.session)
            .arg(a.generation.to_string())
            .arg(a.epoch.to_string())
            .args(mode)
            .args(self.offline_fixture)
            .args(self.provider.as_ref().map(|p| p.flag()))
            .current_dir(ipc::short_path(dir)?)
            .env_clear()
            .stdin(Stdio::from(OwnedFd::from(child_socket)))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: setsid is async-signal-safe. No allocation or locks after fork.
        unsafe {
            command.pre_exec(|| {
                if nix::libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = {
            #[cfg(target_os = "macos")]
            let _guard = ENGINE_EXEC.lock().map_err(transport)?;
            command.spawn().map_err(transport)?
        };
        drop(command);
        let save = self.host.connection().and_then(|db| {
            db.execute(
                "UPDATE engine_attempts SET pid=? WHERE session=? AND epoch=? AND owner=? AND generation=? AND pid IS ?",
                params![child.id(), a.session, a.epoch, self.host.instance,a.generation,previous_pid],
            )
            .map_err(storage)
        });
        if !matches!(save, Ok(1)) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(fault("storage_error"));
        }
        let mut ready = [0];
        if boot
            .write_all(&key)
            .and_then(|_| match &self.provider {
                Some(client) => client.bootstrap(&mut boot),
                None => Ok(()),
            })
            .and_then(|_| boot.read_exact(&mut ready))
            .is_err()
            || ready != *b"1"
            || {
                let mut tag = [0; 64];
                boot.read_exact(&mut tag).is_err()
                    || !verify(
                        &key,
                        "native-ready",
                        &json!([a, child.id(), self.runner_identity()]),
                        std::str::from_utf8(&tag).unwrap_or_default(),
                    )
            }
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(fault("engine_unavailable"));
        }
        if !matches!(self.confirm_ready(a, &key, child.id()), Ok(())) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(fault("recovery_required"));
        }
        Ok(child)
    }

    // The host can die after the runner starts serving but before recording
    // readiness. Only the authenticated launch or a verified live peer can
    // complete that transition. Repeated exchanges do not write readiness.
    fn confirm_ready(&self, a: &Attempt, key: &[u8; 32], pid: u32) -> Result<()> {
        let mut db = self.host.connection()?;
        let starting: bool = db
            .query_row(
                "SELECT starting FROM engine_attempts WHERE session=? AND generation=? AND epoch=?
                AND owner=? AND secret=? AND implementation=? AND pid=?",
                params![
                    a.session,
                    a.generation,
                    a.epoch,
                    self.host.instance,
                    key,
                    self.implementation(),
                    pid
                ],
                |r| r.get(0),
            )
            .map_err(|_| fault("fenced"))?;
        if !starting {
            return Ok(());
        }
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        tx.execute(
            "UPDATE engine_attempts SET starting=0 WHERE session=? AND generation=? AND epoch=?
            AND owner=? AND secret=? AND implementation=? AND pid=? AND starting=1",
            params![
                a.session,
                a.generation,
                a.epoch,
                self.host.instance,
                key,
                self.implementation(),
                pid
            ],
        )
        .map_err(storage)?;
        let ready:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=? AND generation=? AND epoch=?
            AND owner=? AND secret=? AND implementation=? AND pid=? AND starting=0)",
            params![a.session,a.generation,a.epoch,self.host.instance,key,self.implementation(),pid], |r|r.get(0)).map_err(storage)?;
        if !ready {
            return Err(fault("fenced"));
        }
        tx.commit().map_err(storage)
    }

    pub fn attach(&self, session: &str) -> Result<Attempt> {
        let (epoch, generation) = self
            .host
            .connection()?
            .query_row(
                "UPDATE engine_attempts SET epoch=epoch+(owner!=?1), owner=?1 WHERE session=?2 AND implementation=?3
             AND typeof(epoch)='integer' AND epoch>=1 AND (owner=?1 OR epoch<9223372036854775807)
             RETURNING epoch,generation",
                params![self.host.instance, session,self.implementation()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => fault("recovery_required"),
                other => storage(other),
            })?;
        Ok(Attempt {
            session: session.into(),
            epoch,
            generation,
        })
    }

    pub(crate) fn credentials(&self, a: &Attempt) -> Result<([u8; 32], i64)> {
        if a.session.len() != 32 || !a.session.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(fault("invalid_session"));
        }
        self.host
            .connection()?
            .query_row(
                "SELECT secret,cursor FROM engine_attempts WHERE session=? AND epoch=? AND owner=? AND generation=? AND implementation=?",
                params![a.session, a.epoch, self.host.instance,a.generation,self.implementation()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| fault("fenced"))
    }

    pub(crate) fn clear_history(&self, a: &Attempt) -> Result<()> {
        self.prefixes.lock().map_err(storage)?.remove(&a.session);
        self.admissions.lock().map_err(storage)?.remove(&a.session);
        Ok(())
    }

    /// Only signed read requests may name a cursor not yet published locally.
    pub(crate) fn recovery_read(
        &self,
        budget: &crate::reconcile::ReadBudget,
        a: &Attempt,
        cursor: i64,
        body: Value,
    ) -> Result<(Value, Snapshot)> {
        if !matches!(
            body["method"].as_str(),
            Some("settlement" | "receipt" | "events" | "snapshot")
        ) {
            return Err(fault("invalid_request"));
        }
        self.bounded_exchange(a, body, Some(cursor), Some(budget))
            .map(|(reply, _, snapshot)| (reply, snapshot))
    }

    fn authenticated_exchange(
        &self,
        a: &Attempt,
        body: Value,
        read_at: Option<i64>,
    ) -> Result<(Value, String, Snapshot)> {
        self.bounded_exchange(a, body, read_at, None)
    }

    pub(crate) fn bounded_exchange(
        &self,
        a: &Attempt,
        body: Value,
        read_at: Option<i64>,
        budget: Option<&crate::reconcile::ReadBudget>,
    ) -> Result<(Value, String, Snapshot)> {
        if let Some(b) = budget {
            b.check()?;
        }
        let reply = self.exchange_inner(a, body, read_at, budget);
        if let Some(b) = budget {
            b.check()?;
        }
        reply
    }

    fn exchange_inner(
        &self,
        a: &Attempt,
        body: Value,
        read_at: Option<i64>,
        budget: Option<&crate::reconcile::ReadBudget>,
    ) -> Result<(Value, String, Snapshot)> {
        let (root_key, cursor) = self.credentials(a)?;
        let key = waing_bots_wire::engine::epoch_key(&root_key, &a.session, a.generation, a.epoch);
        let dir = directory(&ipc::short_path(&self.root)?.join(&a.session))?;
        let path = ipc::short_path(&dir)?.join(endpoint_name(a.generation));
        let m = path.symlink_metadata().map_err(transport)?;
        if !m.file_type().is_socket()
            || m.mode() & 0o077 != 0
            || m.uid() != nix::unistd::geteuid().as_raw()
            || m.nlink() != 1
        {
            return Err(fault("access_denied"));
        }
        let mut stream = connect_engine(&path)?;
        ipc::verify(&stream)?;
        let peer_pid = ipc::engine_pid(&stream)?;
        let mut stream = ipc::DeadlineStream::exchange(&mut stream);
        if let Some(b) = budget {
            stream.limit(b.deadline);
        }
        let challenge = read_message(&mut stream)?;
        let nonce: String = self
            .host
            .connection()?
            .query_row("SELECT lower(hex(randomblob(32)))", [], |r| r.get(0))
            .map_err(storage)?;
        let hello = Hello {
            major: 1,
            session: a.session.clone(),
            generation: a.generation,
            epoch: a.epoch,
            cursor: Cursor(read_at.unwrap_or(cursor).try_into().map_err(storage)?),
            challenge: challenge["challenge"]
                .as_str()
                .ok_or_else(|| fault("authentication_failed"))?
                .into(),
            nonce: nonce.clone(),
            signature: String::new(),
        };
        let mut fields = json!(hello);
        fields.as_object_mut().unwrap().shift_remove("signature");
        let mut hello = fields.clone();
        hello["signature"] = sign(&key, "host", &fields).into();
        write_message(&mut stream, &hello)?;
        let attached: Snapshot = serde_json::from_value(read_message(&mut stream)?)
            .map_err(|_| fault("authentication_failed"))?;
        let state = &attached.state;
        if !verify(
            &key,
            "engine",
            &json!({"hello":fields,"state":state}),
            &attached.signature,
        ) || state["epoch"] != a.epoch
            || state["session"] != a.session
            || state["generation"] != a.generation
            || state["implementation"] != self.runner_identity()
        {
            return Err(fault("authentication_failed"));
        }
        let read_only = state["read_only"] == true;
        if (state["recovery_required"] == true || read_only)
            && !(read_only
                && body["method"] == "receipt"
                && body["operation_id"].is_string()
                && read_at.is_none())
        {
            return Err(fault("recovery_required"));
        }
        if !supports_recovery(&state["capabilities"]) {
            return Err(fault("incompatible_engine"));
        }
        let board_callback = matches!(body["method"].as_str(), Some("board_poll" | "board_answer"));
        let board_item = match &self.board {
            Some(binding) => binding.selection(a, &body)?,
            None if board_callback => return Err(fault("access_denied")),
            None => None,
        };
        if (board_callback || board_item.is_some()) && !state["capabilities"].as_array()
            .is_some_and(|caps| caps.iter().any(|c| c == "board_tools_v1")) {
            return Err(fault("incompatible_engine"));
        }
        let mail_admit = body["method"] == "admit" && body["request"]["method"] == "submit"
            && body["request"]["operation_id"].as_str().is_some_and(|op| self.mail_tools(op));
        if body["method"]=="owner_steer" && (read_only || read_at.is_some() ||
            !state["capabilities"].as_array().is_some_and(|caps|caps.iter().any(|c|c=="owner_steer_v1"))) {
            return Err(fault("incompatible_engine"));
        }
        let callback = matches!(body["method"].as_str(),Some("mail_poll" | "mail_answer"));
        if callback && !body["operation_id"].as_str().is_some_and(|op| self.mail_tools(op)) {
            return Err(fault("access_denied"));
        }
        if (mail_admit || callback) && !state["capabilities"].as_array()
            .is_some_and(|caps| caps.iter().any(|c| c == "mail_tools_v1")) {
            return Err(fault("incompatible_engine"));
        }
        let ack = body["method"] == "ack";
        if !ack && !read_only {
            self.confirm_ready(a, &root_key, peer_pid)?;
        }
        if !ack && read_at.is_none() && state["projection_hash"] != self.check_prefix(a, cursor)? {
            return Err(fault("recovery_required"));
        }
        let known: i64 = self
            .host
            .connection()?
            .query_row(RECEIPT_CURSOR, params![a.session, a.generation], |row| {
                row.get(0)
            })
            .map_err(storage)?;
        if state["cursor"]
            .as_i64()
            .is_none_or(|end| end < known.max(cursor).max(read_at.unwrap_or(cursor)))
        {
            return Err(fault("recovery_required"));
        }
        if read_at.is_none()
            && needs_admission_history(body["method"].as_str().unwrap_or_default())
        {
            // Every engine revision, including the tail not yet projected, must
            // have its original durable admission before another may dispatch.
            let revision = state["revision"]
                .as_i64()
                .ok_or_else(|| fault("recovery_required"))?;
            let (_, history) = self.check_admissions(a, &root_key, revision)?;
            check_admission_history(&state["admission_hash"], &history)?;
        }
        if ack {
            if read_at.is_some() || body["cursor"] != cursor {
                return Err(fault("recovery_required"));
            }
            self.verify_ack(
                a,
                root_key,
                peer_pid,
                cursor,
                &attached,
                budget.ok_or_else(|| fault("recovery_required"))?,
            )?;
        }
        // The persisted request payload binds the tool policy into the
        // admission digest. Only this explicit supervisor can also authorize
        // that operation on the private, epoch-signed request.
        let mut message = json!({"body":body});
        if let Some(item) = board_item { message["body"]["board_item"] = json!(item); }
        if mail_admit { message["body"]["mail_tools"] = json!(true); }
        let tag = sign(&key, "request", &json!({"hello":fields,"body":message["body"]}));
        message["signature"] = json!(tag);
        if let Some(b) = budget {
            b.check()?;
        }
        if body["method"] == "admit" {
            let op = body["request"]["operation_id"]
                .as_str()
                .ok_or_else(|| fault("invalid_request"))?;
            let _start = self.host.starts.read().map_err(storage)?;
            // Beyond this point, absence of a receipt could mean rollback.
            // Never send a second time unless the first refusal was authenticated.
            self.intent_transition(a,&root_key,|tx| {
                if body["request"]["method"] != "cancel" {
                    let bot = body["actor"]["bot"].as_str().ok_or_else(|| fault("recovery_required"))?;
                    self.check_dispatch(tx,a,bot,&body["request"])?;
                    let digest: String = tx.query_row("SELECT digest FROM engine_intents WHERE session=? AND generation=? AND op=?",
                        params![a.session,a.generation,op], |r|r.get(0)).map_err(storage)?;
                    Self::bind_principal(tx,a,&body,&digest)?;
                }
                if tx.execute(
                "UPDATE engine_intents SET dispatched=1,dispatch_nonce=?4 WHERE session=?1 AND generation=?2 AND op=?3
                 AND receipt IS NULL AND refusal IS NULL AND dispatched=0
                 AND NOT EXISTS(SELECT 1 FROM engine_intents WHERE session=?1 AND generation=?2
                    AND receipt IS NULL AND refusal IS NULL AND (dispatched=1 OR rowid <
                       (SELECT rowid FROM engine_intents WHERE session=?1 AND generation=?2 AND op=?3)))",
                params![a.session,a.generation,op,nonce]).map_err(storage)?!=1 {
                    return Err(fault("recovery_required"));
                }
                let claimed:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND op=? AND dispatched=1 AND dispatch_nonce=? AND receipt IS NULL AND refusal IS NULL AND body=?)",
                    params![a.session,a.generation,op,nonce,waing_bots_wire::canonical(&body)],|r|r.get(0)).map_err(storage)?;
                if !claimed {return Err(fault("fenced"));}
                Ok(())
            })?;
            #[cfg(test)]
            crate::recovery_cuts::at("claim");
            self.write_intent(a, &root_key, op, &nonce, &mut stream, &message)?;
        } else {
            #[cfg(test)]
            if ack {
                ACK_WRITES.set(ACK_WRITES.get() + 1);
            }
            write_message(&mut stream, &message)?;
        }
        let reply = read_message(&mut stream)?;
        if !verify(
            &key,
            "reply",
            &json!({"hello":fields,"body":reply["body"]}),
            reply["signature"].as_str().unwrap_or_default(),
        ) {
            return Err(fault("authentication_failed"));
        }
        #[cfg(test)]
        if ack {
            crate::recovery_cuts::at("ack")
        } else if body["method"] == "admit" {
            crate::recovery_cuts::at("reply")
        }
        if read_at.is_some() {
            return Ok((reply["body"].clone(), nonce, attached));
        }
        if body["method"] == "events" && reply["body"]["error"].is_null() {
            let end = state["cursor"]
                .as_i64()
                .ok_or_else(|| fault("recovery_required"))?;
            let after = body["after"]
                .as_i64()
                .ok_or_else(|| fault("invalid_cursor"))?;
            if reply["body"]["events"]
                .as_array()
                .map(|rows| rows.len() as i64)
                != Some((end - after).min(64))
            {
                return Err(fault("recovery_required"));
            }
        }
        Ok((reply["body"].clone(), nonce, attached))
    }

    pub(crate) fn stage_admissions(
        &self,
        a: &Attempt,
        state: &Value,
        key: &[u8; 32],
        cursor: i64,
        budget: &mut crate::reconcile::ReadBudget,
    ) -> Result<Vec<Value>> {
        let invalid = || fault("recovery_required");
        let end = state["revision"].as_i64().ok_or_else(invalid)?;
        let expected = state["admission_hash"].as_str().ok_or_else(invalid)?;
        match self.check_admissions(a, key, end) {
            Ok((_, actual)) if actual == expected => return Ok(Vec::new()),
            Ok(_) => return Err(invalid()),
            Err(e) if e.code == "recovery_required" => (),
            Err(e) => return Err(e),
        }
        let mut missing = Vec::new();
        let mut history = String::new();
        let mut seen = 0;
        while seen < end {
            budget.check()?;
            let (page, snapshot) = self.recovery_read(
                budget,
                a,
                cursor,
                json!({"method":"receipt","after_revision":seen}),
            )?;
            let receipts = page["receipts"].as_array().ok_or_else(invalid)?;
            budget.require_snapshot(state, &snapshot.state)?;
            if receipts.len() as i64 != (end - seen).min(64) {
                return Err(invalid());
            }
            for receipt in receipts {
                seen += 1;
                if receipt["revision"] != seen {
                    return Err(invalid());
                }
                let op = receipt["operation_id"].as_str().ok_or_else(invalid)?;
                let next = receipt["cursor"].as_i64().ok_or_else(invalid)?;
                let digest = receipt["digest"].as_str().ok_or_else(invalid)?;
                history = extend_history(&history, json!([next, op, digest]));
                let exists: bool = self.host.connection()?.query_row(
                    "SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND op=? AND receipt IS NOT NULL)",
                    params![a.session,a.generation,op],|r|r.get(0)).map_err(storage)?;
                if exists {
                    if self.receipt_for_event(a, op, key)? != *receipt {
                        return Err(invalid());
                    }
                } else {
                    budget.charge(std::mem::size_of::<Value>() + receipt.to_string().len())?;
                    missing.push(receipt.clone());
                }
            }
        }
        let known: i64 = self.host.connection()?.query_row(
            "SELECT COUNT(*) FROM engine_intents WHERE session=? AND generation=? AND receipt IS NOT NULL",
            params![a.session, a.generation], |r|r.get(0)).map_err(storage)?;
        if history != expected || known + missing.len() as i64 != end {
            return Err(invalid());
        }
        Ok(missing)
    }

    pub(crate) fn install_admissions(
        &self,
        tx: &rusqlite::Connection,
        a: &Attempt,
        key: &[u8; 32],
        state: &Value,
        missing: Vec<Value>,
    ) -> Result<()> {
        let invalid = || fault("recovery_required");
        let end = state["revision"].as_i64().ok_or_else(invalid)?;
        let expected = state["admission_hash"].as_str().ok_or_else(invalid)?;
        for receipt in missing {
            let op = receipt["operation_id"].as_str().ok_or_else(invalid)?;
            let digest = receipt["digest"].as_str().ok_or_else(invalid)?;
            let proof = sign(key, "admission", &json!([a.session, a.generation, receipt]));
            // A recovered receipt can fill a gap, but it cannot replace a local request.
            let installed = tx.execute(
                "INSERT INTO engine_intents(session,generation,op,digest,body,receipt,proof)
                 SELECT ?1,?2,?3,?4,'{}',?5,?6 WHERE EXISTS(SELECT 1 FROM engine_attempts
                 WHERE session=?1 AND generation=?2 AND epoch=?7 AND owner=?8)
                 ON CONFLICT(session,generation,op) DO UPDATE SET
                 receipt=excluded.receipt,proof=excluded.proof,refusal=NULL
                 WHERE receipt IS NULL AND digest=excluded.digest",
                params![a.session, a.generation, op, digest, receipt.to_string(), proof,
                        a.epoch, self.host.instance],
            ).map_err(storage)?;
            if installed == 0 {
                // Distinguish a conflicting intent from a lost owner fence or a
                // receipt published since staging. Verify the latter below.
                let recorded: Option<String> = tx.query_row(
                    "SELECT i.digest FROM engine_attempts a LEFT JOIN engine_intents i
                     ON i.session=a.session AND i.generation=a.generation AND i.op=?3
                     WHERE a.session=?1 AND a.generation=?2 AND a.epoch=?4 AND a.owner=?5",
                    params![a.session, a.generation, op, a.epoch, self.host.instance],
                    |row| row.get(0),
                ).optional().map_err(storage)?.ok_or_else(|| fault("fenced"))?;
                if recorded.ok_or_else(invalid)? != digest {
                    return Err(fault("operation_conflict"));
                }
            }
        }
        let (_, actual) = Self::read_admissions(tx, a, key, end, (0, 0, String::new()))?;
        if actual != expected {
            return Err(invalid());
        }
        Ok(())
    }

    // Only verified engine replies acquire an admission proof. Read new
    // receipts in cursor order, restarting after any other connection writes.
    fn check_admissions(
        &self,
        a: &Attempt,
        key: &[u8; 32],
        revision: i64,
    ) -> Result<(i64, String)> {
        let db = self.host.connection()?;
        let version: i64 = db
            .query_row("PRAGMA data_version", [], |r| r.get(0))
            .map_err(storage)?;
        let mut cache = self.admissions.lock().map_err(storage)?;
        let (first, cursor, history) = cache
            .get(&a.session)
            .filter(|p| p.version == version && p.generation == a.generation)
            .map_or((0, 0, String::new()), |p| {
                (p.revision, p.cursor, p.history.clone())
            });
        let (cursor, history) =
            Self::read_admissions(&db, a, key, revision, (first, cursor, history))?;
        cache.insert(
            a.session.clone(),
            AdmissionPrefix {
                history: history.clone(),
                generation: a.generation,
                version,
                cursor,
                revision,
            },
        );
        Ok((revision - first, history))
    }

    pub(crate) fn read_admissions(
        db: &rusqlite::Connection,
        a: &Attempt,
        key: &[u8; 32],
        revision: i64,
        prefix: (i64, i64, String),
    ) -> Result<(i64, String)> {
        Self::scan_admissions(db, a, key, revision, prefix, None)
    }

    pub(crate) fn scan_admissions(
        db: &rusqlite::Connection,
        a: &Attempt,
        key: &[u8; 32],
        revision: i64,
        (first, mut cursor, mut history): (i64, i64, String),
        proof_budget: Option<&crate::reconcile::ReadBudget>,
    ) -> Result<(i64, String)> {
        let mut seen = first;
        const POSITION: &str = "CASE WHEN json_valid(receipt) THEN CASE WHEN json_type(receipt,'$.cursor')='integer' AND json_extract(receipt,'$.cursor')>0 THEN json_extract(receipt,'$.cursor') ELSE 9223372036854775807 END ELSE 9223372036854775807 END";
        let suffix = proof_budget.is_none() && first > 0;
        let range = if suffix {
            format!(" AND {POSITION}>?")
        } else {
            String::new()
        };
        let mut query = db
            .prepare(&format!(
                "SELECT op,digest,receipt,proof,refusal,dispatched,dispatch_nonce
            FROM engine_intents INDEXED BY engine_receipt_cursor
            WHERE session=? AND generation=? AND receipt IS NOT NULL{range}
            ORDER BY {POSITION}"
            ))
            .map_err(storage)?;
        let mut rows = if suffix {
            query.query(params![a.session, a.generation, cursor])
        } else {
            query.query(params![a.session, a.generation])
        }
        .map_err(storage)?;
        let invalid = || fault("recovery_required");
        while let Some(row) = rows.next().map_err(storage)? {
            if let Some(budget) = proof_budget {
                budget.charge_row(row)?;
                let dispatched: i64 = row.get(5).map_err(|_| invalid())?;
                let nonce: Option<&str> = row
                    .get_ref(6)
                    .map_err(storage)?
                    .as_str_or_null()
                    .map_err(|_| invalid())?;
                if !matches!(
                    row.get_ref(4).map_err(storage)?,
                    rusqlite::types::ValueRef::Null
                ) || !matches!(dispatched, 0 | 1)
                    // Restoring a previously refused operation can retain its old nonce.
                    || (dispatched == 1 && nonce.is_none())
                {
                    return Err(invalid());
                }
            }
            let op: String = row.get(0).map_err(|_| invalid())?;
            let digest: String = row.get(1).map_err(|_| invalid())?;
            let raw: String = row.get(2).map_err(|_| invalid())?;
            let proof: String = row.get(3).map_err(|_| invalid())?;
            let receipt: Value = serde_json::from_str(&raw).map_err(|_| invalid())?;
            seen += 1;
            let next = receipt["cursor"].as_i64().ok_or_else(invalid)?;
            if next <= cursor
                || receipt["revision"] != seen
                || receipt["operation_id"] != op
                || receipt["digest"] != digest
                || receipt["status"] != "accepted"
                || !verify(
                    key,
                    "admission",
                    &json!([a.session, a.generation, receipt]),
                    &proof,
                )
            {
                return Err(invalid());
            }
            history = extend_history(&history, json!([next, op, digest]));
            cursor = next;
        }
        if seen != revision {
            return Err(invalid());
        }
        Ok((cursor, history))
    }

    // One linearization point for each durable transition. The pinned host
    // excludes another owner during I/O. Never retain a database lock on the wire.
    fn intent_transition(
        &self,
        a: &Attempt,
        key: &[u8; 32],
        change: impl FnOnce(&rusqlite::Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut db = self.host.connection()?;
        let tx = db
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .map_err(storage)?;
        let check = || -> Result<()> {
            let current:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=? AND generation=? AND epoch=? AND owner=? AND secret=? AND implementation=?)",
            params![a.session,a.generation,a.epoch,self.host.instance,key,self.implementation()],|r|r.get(0)).map_err(storage)?;
            if current {
                Ok(())
            } else {
                Err(fault("fenced"))
            }
        };
        check()?;
        change(&tx)?;
        check()?;
        tx.commit().map_err(storage)
    }

    fn write_intent(
        &self,
        a: &Attempt,
        key: &[u8; 32],
        op: &str,
        nonce: &str,
        stream: &mut impl Write,
        message: &Value,
    ) -> Result<()> {
        // A crash or partial frame stays ambiguous. Only a synchronous
        // failure with no bytes written is safe to return to the queue.
        struct Progress<'a, W>(&'a mut W, bool);
        impl<W: Write> Write for Progress<'_, W> {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let n = self.0.write(buf)?;
                self.1 |= n > 0;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                self.0.flush()
            }
        }
        let mut writer = Progress(stream, false);
        let result = write_message(&mut writer, message);
        if result.is_err() && !writer.1 {
            self.intent_transition(a,key,|tx|{
                tx.execute("UPDATE engine_intents SET dispatched=0 WHERE session=? AND generation=? AND op=?
                 AND receipt IS NULL AND refusal IS NULL AND dispatched=1 AND dispatch_nonce=?",
                params![a.session,a.generation,op,nonce]).map_err(storage)?;
                Ok(())
            })?;
        }
        result
    }

    fn principal(actor: &Value) -> String {
        json!([
            actor["host"],
            actor["tenant"],
            actor["bot"],
            actor["person"],
            actor["origin"],
            actor["role"]
        ])
        .to_string()
    }

    fn managed_chat(db: &rusqlite::Connection, a: &Attempt) -> Result<bool> {
        db.query_row(
            "SELECT EXISTS(SELECT 1 FROM engine_principals WHERE session=? AND chat=1)",
            [&a.session],
            |r| r.get(0),
        )
        .map_err(storage)
    }

    fn check_dispatch(
        &self,
        db: &rusqlite::Connection,
        a: &Attempt,
        bot: &str,
        request: &Value,
    ) -> Result<()> {
        crate::store::require_dispatch(db, bot)?;
        if Self::managed_chat(db, a)? {
            let active: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_chats WHERE id=? AND bot=? AND retired=0)",
                    params![a.session, bot],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if !active {
                return Err(fault("chat_replaced"));
            }
            // The reservation is also the reset fence. A managed session
            // cannot dispatch a new operation directly around its queue.
            let op = request["operation_id"]
                .as_str()
                .ok_or_else(|| fault("invalid_request"))?;
            let text = request["payload"]
                .as_str()
                .ok_or_else(|| fault("invalid_request"))?;
            let group:bool=db.query_row(
                "SELECT viewer='group' FROM bot_chats WHERE id=? AND bot=? AND retired=0",
                params![a.session,bot],|r|r.get(0)).map_err(storage)?;
            if group {
                if request["method"]!="submit" || request["turn_id"]!=op {
                    return Err(fault("access_denied"));
                }
                let Some(waing_host::openai::client::Client::OpenAi(client))=&self.provider else {
                    return Err(fault("access_denied"));
                };
                return ipc::rooms::runner::check(db,&a.session,a.generation,bot,op,text,client.binding().0);
            }
            let claimed: bool = db
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_chat_messages
                    WHERE session=?1 AND bot=?2 AND id=?3 AND state='claimed'
                    AND json_extract(body,'$.text')=?4)
                 OR EXISTS(SELECT 1 FROM bot_first_run
                    WHERE home=?1 AND bot=?2 AND operation=?3 AND state='pending' AND message=?4)",
                    params![a.session, bot, op, text],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            if !claimed {
                return Err(fault("access_denied"));
            }
        }
        Ok(())
    }

    /// Bind before the first admission. Receipt recovery can discard request
    /// bodies, so neither ownership nor the deletion guard may depend on them.
    /// Stop is a control request: the engine checks the addressed turn and its
    /// original actor. A refused Stop must not acquire a conversation.
    fn bind_principal(
        db: &rusqlite::Connection,
        a: &Attempt,
        body: &Value,
        digest: &str,
    ) -> Result<()> {
        if body["request"]["method"] == "cancel" {
            return Ok(());
        }
        let scope = Self::principal(&body["actor"]);
        let bot = body["actor"]["bot"]
            .as_str()
            .ok_or_else(|| fault("invalid_request"))?;
        let stored: Option<(String, String)> = db
            .query_row(
                "SELECT bot,principal FROM engine_principals WHERE session=?",
                [&a.session],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(storage)?;
        if let Some((id, saved)) = stored {
            return if id == bot && saved == scope {
                Ok(())
            } else {
                Err(fault("access_denied"))
            };
        }
        // Upgrade an existing session only from its verifiable intent or
        // an exact replay of a compacted receipt. No unscoped new admission.
        let mut rows = db
            .prepare(
                "SELECT op,digest,body FROM engine_intents WHERE session=? AND refusal IS NULL",
            )
            .map_err(storage)?;
        let mut prior = rows.query([&a.session]).map_err(storage)?;
        let mut existing = false;
        let mut proven = false;
        while let Some(row) = prior.next().map_err(storage)? {
            let raw: String = row.get(2).map_err(storage)?;
            let saved: String = row.get(1).map_err(storage)?;
            if raw == "{}" {
                existing = true;
                proven |= saved == digest;
                continue;
            }
            let op: String = row.get(0).map_err(storage)?;
            let earlier = Self::intent_body(a, &op, &saved, &raw)?;
            if earlier["request"]["method"] == "cancel" {
                continue;
            }
            if Self::principal(&earlier["actor"]) != scope {
                return Err(fault("access_denied"));
            }
            proven = true;
        }
        if existing && !proven {
            return Err(fault("recovery_required"));
        }
        db.execute(
            "INSERT INTO engine_principals(session,bot,principal) VALUES(?,?,?)",
            params![a.session, bot, scope],
        )
        .map_err(storage)?;
        Ok(())
    }

    pub fn admit(&self, a: &Attempt, actor: &Actor, request: &Value) -> Result<Value> {
        self.host
            .with_recovery(&a.session, || self.admit_owned(a, actor, request))
    }

    fn admit_owned(&self, a: &Attempt, actor: &Actor, request: &Value) -> Result<Value> {
        use sha2::{Digest, Sha256};
        let (_, cursor) = self.credentials(a)?;
        self.check_prefix(a, cursor)?;
        let request = waing_bots_wire::engine::normalize(request, actor)?;
        if request["generation"] != a.generation {
            return Err(fault("fenced"));
        }
        let op = request["operation_id"]
            .as_str()
            .ok_or_else(|| fault("invalid_request"))?;
        let digest = format!(
            "{:x}",
            Sha256::digest(
                waing_bots_wire::canonical(&json!({"actor":actor,"request":request,"session":a.session}))
            )
        );
        let body = json!({"method":"admit","actor":actor,"request":request});
        let selected = self.board.as_ref().map(|b| b.selection(a, &body)).transpose()?.flatten();
        // A SHA-256 tag always uses 64 hex digits, independent of the nonce.
        let mut envelope = json!({"body":body,"signature":"0".repeat(64)});
        if let Some(item) = selected { envelope["body"]["board_item"] = json!(item); }
        write_message(&mut std::io::sink(), &envelope)?;
        #[cfg(test)]
        if let Some(f) = BEFORE_INTENT.take() {
            f();
        }
        let mut connection = self.host.connection()?;
        let db = connection.transaction().map_err(storage)?;
        Self::bind_principal(&db, a, &body, &digest)?;
        // Resolve earlier dispatches and let Stop through even during Skip.
        // A new or previously refused operation requires current permission.
        if request["method"] != "cancel" {
            let lookup: bool = db.query_row(
                "SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND op=?
                 AND (receipt IS NOT NULL OR dispatched=1))",params![a.session,a.generation,op],
                |r| r.get(0)).map_err(storage)?;
            if !lookup && let Err(e) = self.check_dispatch(&db, a, &actor.bot, &request) {
                // Only this instance can prove it never wrote this reservation.
                // An older or dispatched intent still needs reconciliation.
                if matches!(e.code, "bots_disabled" | "bot_paused") && Self::managed_chat(&db, a)? {
                    db.execute(
                        "UPDATE bot_chat_messages SET state='queued',
                            body=json_set(body,'$.hold','send_failed','$.steer',json('false'))
                         WHERE session=?1 AND bot=?2 AND id=?3 AND instance=?4 AND state='claimed'
                            AND json_extract(body,'$.text')=?5
                            AND NOT EXISTS (SELECT 1 FROM engine_intents WHERE session=?1 AND op=?3)",
                        params![a.session,actor.bot,op,self.host.instance,request["payload"].as_str()]
                    ).map_err(storage)?;
                    db.commit().map_err(storage)?;
                }
                return Err(e);
            }
        }
        let inserted: Result<(String, Option<String>)> = db.query_row(
                "INSERT INTO engine_intents(session,op,digest,body,generation)
             SELECT ?1,?2,?3,?4,?5 WHERE EXISTS(
                SELECT 1 FROM engine_attempts WHERE session=?1 AND generation=?5 AND epoch=?7 AND owner=?8
             ) AND (
             (SELECT count(*) FROM engine_intents WHERE session=?1 AND generation=?5 AND receipt IS NULL AND refusal IS NULL)<CASE WHEN ?6 THEN 33 ELSE 32 END
             OR EXISTS(SELECT 1 FROM engine_intents WHERE session=?1 AND generation=?5 AND op=?2
                AND (refusal IS NULL OR digest!=?3)))
             ON CONFLICT(session,generation,op) DO UPDATE SET
               rowid=CASE WHEN digest=excluded.digest AND refusal IS NOT NULL AND receipt IS NULL
                     THEN excluded.rowid ELSE engine_intents.rowid END,
               refusal=CASE
               WHEN digest=excluded.digest AND receipt IS NULL THEN NULL ELSE refusal END RETURNING digest,receipt",
                params![a.session, op, digest, waing_bots_wire::canonical(&body),a.generation,request["method"]=="cancel",a.epoch,self.host.instance],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|e| match e { rusqlite::Error::QueryReturnedNoRows=>fault("queue_full"),_=>storage(e) });
        if inserted.is_ok() {
            db.commit().map_err(storage)?;
        } else {
            drop(db);
        }
        drop(connection);
        let (recorded, receipt) = match inserted {
            Err(e) if e.code == "queue_full" => {
                return self.recover_existing(a, op, &digest, e);
            }
            other => other?,
        };
        if recorded != digest {
            let conflict = fault("operation_conflict");
            if receipt.is_some() {
                return Err(conflict);
            }
            return self.recover_existing(a, op, &digest, conflict);
        }
        #[cfg(test)]
        crate::recovery_cuts::at("intent");
        #[cfg(test)]
        if crate::recovery_cuts::HOLD_INTENT.replace(false) {
            return Err(fault("recovery_required"));
        }
        self.finish_intent(a, op, &digest, body, receipt, None)
    }

    fn recover_existing(
        &self,
        a: &Attempt,
        op: &str,
        digest: &str,
        e: waing_bots_wire::Fault,
    ) -> Result<Value> {
        // A recovered receipt consumes no pending slot. Never send
        // a new admission when the offline queue is full.
        let (response, _, snapshot) = match self.authenticated_exchange(
            a,
            json!({"method":"receipt","operation_id":op}),
            None,
        ) {
            Err(err) if err.code == "engine_unavailable" => return Err(e),
            other => other?,
        };
        let saved = &response["receipt"];
        if saved.is_null() {
            return Err(e);
        }
        let accepted = saved["digest"]
            .as_str()
            .ok_or_else(|| fault("recovery_required"))?;
        if saved["status"] != "accepted" || saved["operation_id"] != op {
            return Err(fault("recovery_required"));
        }
        self.verify_lookup(a, op, saved, &snapshot)?;
        if accepted == digest {
            Ok(saved.clone())
        } else {
            Err(fault("operation_conflict"))
        }
    }

    fn record_refusal(
        &self,
        a: &Attempt,
        key: &[u8; 32],
        op: &str,
        nonce: &str,
        reason: &str,
    ) -> Result<()> {
        self.intent_transition(a,key,|tx|{
        let updated=tx.execute(
            "UPDATE engine_intents SET refusal=?,dispatched=0 WHERE session=? AND op=? AND generation=?
             AND receipt IS NULL AND dispatched=1 AND dispatch_nonce=?",
            params![reason,a.session,op,a.generation,nonce]).map_err(storage)?;
        if updated != 1 {
            return Err(fault("fenced"));
        }
        if Self::managed_chat(tx,a)? {
            tx.execute(
                "UPDATE bot_chat_messages SET state='refused',result=?1
                 WHERE session=?2 AND id=?3 AND state='claimed'
                    AND EXISTS(SELECT 1 FROM engine_intents WHERE session=?2 AND op=?3 AND generation=?4
                      AND json_extract(body,'$.request.method')!='cancel'
                      AND json_extract(body,'$.request.payload')=json_extract(bot_chat_messages.body,'$.text'))",
                params![reason,a.session,op,a.generation]).map_err(storage)?;
        }
        Ok(())
        })
    }

    pub(crate) fn finish_intent(
        &self,
        a: &Attempt,
        op: &str,
        digest: &str,
        body: Value,
        recorded: Option<String>,
        budget: Option<&crate::reconcile::ReadBudget>,
    ) -> Result<Value> {
        let (key, _) = self.credentials(a)?;
        let recorded = recorded
            .as_deref()
            .map(serde_json::from_str::<Value>)
            .transpose()
            .map_err(|_| fault("recovery_required"))?;
        if let Some(saved) = &recorded
            && (saved["digest"] != digest
                || saved["operation_id"] != op
                || saved["status"] != "accepted")
        {
            return Err(fault("recovery_required"));
        }
        let mut dispatch:Option<String>=self.host.connection()?.query_row(
            "SELECT CASE WHEN dispatched=1 AND receipt IS NULL THEN dispatch_nonce END FROM engine_intents WHERE session=? AND generation=? AND op=?",
            params![a.session,a.generation,op],|row|row.get(0)).map_err(storage)?;
        let mut query = json!({"method":"receipt","operation_id":op});
        if let Some(nonce) = &dispatch {
            query["dispatch"] = nonce.as_str().into();
            query["digest"] = digest.into();
        }
        let (mut reply, _, snapshot) = self.bounded_exchange(a, query, None, budget)?;
        if let Some(saved) = recorded {
            if reply["receipt"] != saved {
                return Err(fault("recovery_required"));
            }
            self.verify_lookup(a, op, &saved, &snapshot)?;
            return Ok(saved);
        }
        if let Some(saved) = reply.get("receipt").filter(|value| !value.is_null()) {
            self.verify_lookup(a, op, saved, &snapshot)?;
            if saved["digest"] != digest {
                return Err(fault("operation_conflict"));
            }
            return Ok(saved.clone());
        }
        if reply.get("receipt") == Some(&Value::Null) {
            let (response, nonce, _) = self.bounded_exchange(a, body, None, budget)?;
            dispatch = Some(nonce);
            reply = response;
        }
        if let Some(code) = reply["error"].as_str() {
            const REFUSALS: &[&str] = &[
                "queue_full",
                "stale_revision",
                "operation_conflict",
                "fenced",
                "recovery_required",
                "access_denied",
                "turn_missing",
                "turn_active",
                "turn_cancelled",
                "invalid_request",
                "frame_too_large",
                "incompatible_major",
            ];
            let reason = REFUSALS
                .iter()
                .copied()
                .find(|&c| c == code)
                .ok_or_else(|| fault("recovery_required"))?;
            if !matches!(
                reason,
                "recovery_required" | "operation_conflict" | "fenced"
            ) {
                self.record_refusal(
                    a,
                    &key,
                    op,
                    dispatch
                        .as_deref()
                        .ok_or_else(|| fault("recovery_required"))?,
                    reason,
                )?;
            }
            return Err(fault(reason));
        }
        let receipt = &reply["receipt"];
        if receipt["operation_id"] != op || receipt["status"] != "accepted" {
            return Err(fault("admission_refused"));
        }
        let accepted = receipt["digest"]
            .as_str()
            .ok_or_else(|| fault("admission_refused"))?;
        let proof = sign(
            &key,
            "admission",
            &json!([a.session, a.generation, receipt]),
        );
        if accepted != digest {
            return Err(fault("operation_conflict"));
        }
        let nonce = dispatch.ok_or_else(|| fault("recovery_required"))?;
        self.intent_transition(a,&key,|tx|{
            let saved=receipt.to_string();
            let changed=tx.execute("UPDATE engine_intents SET receipt=?,proof=? WHERE session=? AND op=? AND generation=? AND digest=? AND dispatched=1 AND dispatch_nonce=? AND refusal IS NULL AND receipt IS NULL",
                params![saved,proof,a.session,op,a.generation,digest,nonce]).map_err(storage)?;
            let valid:bool=tx.query_row("SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND op=? AND digest=? AND receipt=? AND proof=? AND refusal IS NULL AND dispatch_nonce=?)",
                params![a.session,a.generation,op,digest,saved,proof,nonce],|r|r.get(0)).map_err(storage)?;
            if changed!=1 || !valid {return Err(fault("fenced"));}
            Ok(())
        })?;
        #[cfg(test)]
        crate::recovery_cuts::at("receipt");
        Ok(receipt.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[cfg(target_os = "macos")]
    fn bootstrap_excludes_concurrent_spawn() {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        BEFORE_PAIR.set(Some(Box::new(|| {
            assert!(
                std::thread::spawn(|| ENGINE_EXEC.try_lock().is_err())
                    .join()
                    .unwrap()
            );
        })));
        assert!(supervisor.launch(Path::new("/missing-runner")).is_err());
        assert!(BEFORE_PAIR.take().is_none());
    }

    #[test]
    fn engine_socket_closes_on_exec() {
        use std::io::Read;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("sock");
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let stream = connect_engine(&path).unwrap();
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut child = Command::new("/bin/sleep").arg("10").spawn().unwrap();
        drop(stream);
        let eof = peer.read(&mut [0]);
        child.kill().unwrap();
        child.wait().unwrap();
        assert_eq!(eof.unwrap(), 0);
    }

    fn rejected_takeover(value: &str) {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        let session = "a".repeat(32);
        host.connection().unwrap().execute(
            "INSERT INTO engine_attempts(session,secret,epoch,owner,implementation) VALUES(?,randomblob(32),?,'first','rust-v1')",
            params![session,value]).unwrap();
        let result = supervisor.attach(&session);
        let state: (String, String) = host
            .connection()
            .unwrap()
            .query_row(
                "SELECT owner,CAST(epoch AS TEXT) FROM engine_attempts WHERE session=?",
                [&session],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            state,
            ("first".into(), value.into()),
            "unexpected takeover {result:?}"
        );
        assert_eq!(result.unwrap_err().code, "recovery_required");
    }
    #[test]
    fn invalid_stored_epoch_zero() {
        rejected_takeover("0")
    }
    #[test]
    fn invalid_stored_epoch_negative() {
        rejected_takeover("-1")
    }
    #[test]
    fn invalid_stored_epoch_overflow() {
        rejected_takeover("9223372036854775807")
    }
    #[test]
    fn invalid_stored_epoch_text() {
        rejected_takeover("invalid")
    }
    #[test]
    fn invalid_stored_epoch_fraction() {
        rejected_takeover("1.5")
    }

    #[test]
    fn late_refusal_preserves_retry() {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        let a = Attempt {
            session: "a".repeat(32),
            epoch: 1,
            generation: 1,
        };
        host.connection().unwrap().execute("INSERT INTO engine_attempts(session,secret,epoch,owner,implementation) VALUES(?,zeroblob(32),1,?,?)",params![a.session,host.instance,supervisor.implementation()]).unwrap();

        host.connection().unwrap().execute("INSERT INTO engine_intents(session,generation,op,digest,body,dispatched,dispatch_nonce) VALUES(?,1,'op','digest','{}',1,'new')",[&a.session]).unwrap();
        assert_eq!(
            supervisor
                .record_refusal(&a, &[0; 32], "op", "old", "queue_full")
                .unwrap_err()
                .code,
            "fenced"
        );
        assert_eq!(
            host.connection()
                .unwrap()
                .query_row(
                    "SELECT dispatched FROM engine_intents WHERE refusal IS NULL",
                    [],
                    |r| r.get::<_, i64>(0)
                )
                .unwrap(),
            1
        );
        host.connection()
            .unwrap()
            .execute("UPDATE engine_attempts SET epoch=2", [])
            .unwrap();
        assert!(
            supervisor
                .record_refusal(&a, &[0; 32], "op", "new", "queue_full")
                .is_err(),
            "stale refusal accepted"
        );
        host.connection()
            .unwrap()
            .execute("UPDATE engine_attempts SET epoch=1", [])
            .unwrap();
        supervisor
            .record_refusal(&a, &[0; 32], "op", "new", "queue_full")
            .unwrap();
    }
    #[test]
    fn rollover_before_insert() {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        let a = Attempt {
            session: "a".repeat(32),
            epoch: 1,
            generation: 1,
        };
        host.connection().unwrap().execute("INSERT INTO engine_attempts(session,secret,epoch,owner,implementation) VALUES(?,randomblob(32),1,?,'rust-v1')",params![a.session,host.instance]).unwrap();
        let writer = host.clone();
        BEFORE_INTENT.set(Some(Box::new(move || {
            writer
                .connection()
                .unwrap()
                .execute("UPDATE engine_attempts SET generation=2", [])
                .unwrap();
        })));
        let actor = Actor {
            bot: "b".repeat(32),
            grant_revision: 1,
            host: "local".into(),
            origin: "terminal".into(),
            person: "owner".into(),
            policy_revision: 1,
            role: "owner".into(),
            tenant: "local".into(),
        };
        let req = json!({"generation":1,"method":"submit","operation_id":"op","turn_id":"turn","expected_revision":0,"major":1,"target":actor.bot,"payload":"hello"});
        assert_eq!(
            supervisor.admit(&a, &actor, &req).unwrap_err().code,
            "fenced"
        );
        assert_eq!(
            host.connection()
                .unwrap()
                .query_row("SELECT count(*) FROM engine_intents", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            0
        );
    }
    #[test]
    fn write_failure_before_and_after_progress() {
        struct Limited(usize);
        impl Write for Limited {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                if self.0 == 0 {
                    return Err(std::io::ErrorKind::TimedOut.into());
                }
                let n = self.0.min(b.len());
                self.0 -= n;
                Ok(n)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            root.path(),
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )
        .unwrap();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        let a = Attempt {
            session: "a".repeat(32),
            epoch: 1,
            generation: 1,
        };
        host.connection().unwrap().execute("INSERT INTO engine_attempts(session,secret,epoch,owner,implementation) VALUES(?,zeroblob(32),1,?,?)",params![a.session,host.instance,supervisor.implementation()]).unwrap();

        for (n, nonce) in [(0, "current"), (1, "current"), (0, "later")] {
            host.connection().unwrap().execute("INSERT OR REPLACE INTO engine_intents(session,generation,op,digest,body,dispatched,dispatch_nonce) VALUES(?,1,'op','hash','{}',1,?)",params![a.session,nonce]).unwrap();
            assert!(
                supervisor
                    .write_intent(
                        &a,
                        &[0; 32],
                        "op",
                        "current",
                        &mut Limited(n),
                        &json!({"body":{}})
                    )
                    .is_err()
            );
            let marked: bool = host
                .connection()
                .unwrap()
                .query_row("SELECT dispatched FROM engine_intents", [], |r| r.get(0))
                .unwrap();
            assert_eq!(marked, n > 0 || nonce == "later");
        }
    }
    #[test]
    fn rollback_with_nonpositive_cursor() {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        let a = Attempt {
            session: "a".repeat(32),
            epoch: 1,
            generation: 1,
        };
        for cursor in [0, -1] {
            let receipt = json!({"revision":1,"cursor":cursor,"operation_id":"op","digest":"d","status":"accepted"});
            host.connection().unwrap().execute("INSERT OR REPLACE INTO engine_intents(session,generation,op,digest,body,receipt,proof) VALUES(?,1,'op','d','{}',?,'bad')",params![a.session,receipt.to_string()]).unwrap();
            assert_eq!(
                supervisor
                    .check_admissions(&a, &[1; 32], 0)
                    .unwrap_err()
                    .code,
                "recovery_required"
            );
        }
    }
    #[test]
    fn admission_prefix_is_incremental() {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let supervisor = Supervisor::new(&host).unwrap();
        let a = Attempt {
            session: "a".repeat(32),
            generation: 1,
            epoch: 1,
        };
        let key = [1u8; 32];
        for n in 1..=3 {
            let op = n.to_string();
            let receipt =
                json!({"revision":n,"cursor":n,"operation_id":op,"digest":"d","status":"accepted"});
            let proof = sign(&key, "admission", &json!([a.session, 1, receipt]));
            host.connection().unwrap().execute("INSERT INTO engine_intents(session,generation,op,digest,body,receipt,proof) VALUES(?,1,?,'d','{}',?,?)",params![a.session,op,receipt.to_string(),proof]).unwrap();
            assert_eq!(supervisor.check_admissions(&a, &key, n).unwrap().0, 1);
            assert_eq!(supervisor.check_admissions(&a, &key, n).unwrap().0, 0);
        }
        rusqlite::Connection::open(root.path().join("bots/bots.sqlite3"))
            .unwrap()
            .execute("UPDATE engine_intents SET proof='bad' WHERE op='1'", [])
            .unwrap();
        assert_eq!(
            supervisor.check_admissions(&a, &key, 3).unwrap_err().code,
            "recovery_required"
        );
    }
    #[test]
    fn verify_terminal_evidence() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE operations(digest TEXT,executor INTEGER,started INTEGER,finished INTEGER,result TEXT,outcome TEXT,id TEXT,cursor INTEGER);
           INSERT INTO operations VALUES('abc',1,2,3,'done','b1a300d7651708c75e614b5a29721d518ff2e1ef903aa82c09c7648194465b9f','op',1);").unwrap();
        let a = Attempt {
            session: "session".into(),
            generation: 1,
            epoch: 2,
        };
        assert!(
            !verified_outcomes(&db, &a, &[0; 32]).unwrap(),
            "plain checksum allowed rollover"
        );
        // Independent waing-engine-v1 journal-settlement vector for the row above.
        db.execute(
            "UPDATE operations SET outcome=?",
            ["ce0fb5a26372847e4bc914fa951cae4d720d161a9e763261cfa3995c9fabe55b"],
        )
        .unwrap();
        assert!(verified_outcomes(&db, &a, &[0; 32]).unwrap());
        db.execute("UPDATE operations SET result='changed'", [])
            .unwrap();
        assert!(!verified_outcomes(&db, &a, &[0; 32]).unwrap());
    }
    #[test]
    fn indexed_receipt_cursor() {
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(
            root.path(),
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o700),
        )
        .unwrap();
        let host = crate::open(root.path()).unwrap();
        let _supervisor = Supervisor::new(&host).unwrap();
        let plan: String = host
            .connection()
            .unwrap()
            .query_row(
                &format!("EXPLAIN QUERY PLAN {RECEIPT_CURSOR}"),
                params!["s", 1],
                |r| r.get(3),
            )
            .unwrap();
        assert!(plan.contains("engine_receipt_cursor"), "{plan}");
        let terminal:String=host.connection().unwrap().query_row(
            "EXPLAIN QUERY PLAN SELECT 1 FROM engine_events e WHERE e.session=? AND e.generation=? AND e.op=? AND kind IN ('settled','cancelled')",
            params!["s",1,"op"],|r|r.get(3)).unwrap();
        assert!(terminal.contains("op=?"), "{terminal}");
    }
    #[test]
    fn missing_replay_capability_blocks_admission() {
        for omitted in ["admit", "ack", "events", "receipt", "snapshot"] {
            let mut capabilities = vec!["admit", "ack", "events", "receipt", "snapshot"];
            assert!(supports_recovery(&json!(capabilities)));
            capabilities.retain(|name| *name != omitted);
            assert!(!supports_recovery(&json!(capabilities)));
        }
    }
    #[cfg(target_os = "linux")]
    #[test]
    fn full_backlog_does_not_block_recovery() {
        use std::os::fd::AsRawFd;
        use std::os::unix::net::UnixListener;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("full.sock");
        let listener = UnixListener::bind(&path).unwrap();
        // SAFETY: only resize the queue of this test-owned live listener.
        assert_eq!(unsafe { nix::libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _first = UnixStream::connect(&path).unwrap();
        std::thread::scope(|s| {
            let (tx, rx) = std::sync::mpsc::channel();
            s.spawn(move || {
                let _ = tx.send(connect_engine(&path).is_err());
            });
            let result = rx.recv_timeout(Duration::from_secs(4));
            drop(listener);
            assert_eq!(result, Ok(true));
        });
    }
}

#[test]
fn board_exchange_checks_admission_prefix_before_poll_and_answer() {
    for method in ["board_poll","board_answer"] {
        assert!(needs_admission_history(method));
        assert_eq!(check_admission_history(&json!("other"),"known").unwrap_err().code,"recovery_required");
        assert!(check_admission_history(&json!("known"),"known").is_ok());
    }
}

fn needs_admission_history(method: &str) -> bool {
    matches!(method, "admit" | "events" | "snapshot" | "settlement" | "mail_poll" | "mail_answer"
        | "board_poll" | "board_answer" | "owner_steer")
}

fn check_admission_history(actual: &Value, expected: &str) -> Result<()> {
    if actual != expected { return Err(fault("recovery_required")); }
    Ok(())
}
