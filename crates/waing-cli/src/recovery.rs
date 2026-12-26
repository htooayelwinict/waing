//! Private SDK journal for one CLI process. The session JSONL stays authoritative.
//!
//! The journal lives in a recovery folder beside the chat. A folder is this
//! program's own only when the owner record inside it says so. The record is
//! written first, when the folder is created, and its lock is held for the
//! owner's life. The folder's name finds candidates and decides nothing.
//! Anything else at such a name is never opened, changed or deleted.
//!
//! A folder is deleted in one place, `Journal::retire`, by the process that
//! holds its lock, after everything it settled is in the chat file.
use serde_json::{Value, json};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::SystemTime,
};
use waing_host::{
    contracts::{
        EventKind, Message,
        sessions::{self, Cut, Session},
    },
    r#loop::LoopEvent,
    policy,
};
use waing_host::{
    Config, Cursor, Error, Handle, Observation, OperationId, OperationState, Sdk, SessionId,
    SessionKey, SessionSpec,
};

pub fn config() -> Config {
    Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    }
}
pub fn key(id: &str) -> Result<SessionKey, Error> {
    Ok(SessionKey {
        id: SessionId::new(id)?,
        generation: 1,
    })
}
const DATABASE: &str = "sdk.sqlite3";
/// The owner record: the first file in a recovery folder and the last one
/// removed from it.
const OWNER: &str = "owner.json";
/// The owner record's name until it is complete.
const UNNAMED: &str = "owner.json.new";
/// Added to a folder's name before anything in it is removed.
const RETIRED: &str = ".retired";
const PROGRAM: &str = "waing";
/// An owner record is a few hundred bytes. Nothing longer is read.
const LIMIT: u64 = 4096;

pub struct Journal {
    dir: PathBuf,
    /// The chat this folder belongs to. Its lock orders every change of name.
    chat: PathBuf,
    /// The folder itself. A name can come to lead elsewhere; this cannot.
    folder: File,
    /// The owner record, locked for the life of the owner. The kernel releases
    /// the lock on any exit.
    owner: File,
    /// The build that wrote the folder, for notices.
    version: String,
    /// When the owner record was written, to recover older folders first.
    written: SystemTime,
    /// Renamed for removal by an owner that died before finishing.
    retired: bool,
}
impl Drop for Journal {
    /// Closing alone is not enough. A child another thread is starting still
    /// holds a copy of this file, which would keep the lock for a moment.
    fn drop(&mut self) {
        let _ = self.owner.unlock();
    }
}
/// Whether `path` still leads to the open `folder`.
fn same(folder: &File, path: &Path) -> io::Result<bool> {
    let (held, named) = (folder.metadata()?, fs::symlink_metadata(path)?);
    Ok(named.is_dir() && (held.dev(), held.ino()) == (named.dev(), named.ino()))
}
/// Open exactly the named file: never through a link, never waiting on a pipe.
fn exactly() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}
/// The names in a recovery folder other than its owner record. This program
/// never makes a folder inside one, so finding one stops a removal.
fn contents(dir: &Path) -> io::Result<Vec<OsString>> {
    let mut names = vec![];
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        if entry.file_name() != OWNER {
            names.push(entry.file_name());
        }
    }
    Ok(names)
}
fn unlink(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}
impl Journal {
    pub fn path(&self) -> &Path {
        &self.dir
    }
    /// Delete the folder. Call only after every turn it admitted is in the
    /// chat file. The folder is this program's own, so whatever is in it goes
    /// with it. A folder inside it stops the removal before anything changes.
    pub fn retire(mut self) -> io::Result<()> {
        self.remove()
    }
    /// The removal. When it fails, `dir` is where the folder is now.
    fn remove(&mut self) -> io::Result<()> {
        // The name may now lead to a folder that replaced the one locked here.
        if !same(&self.folder, &self.dir)? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        contents(&self.dir)?;
        if !self.retired {
            let mut renamed = self.dir.clone().into_os_string();
            renamed.push(RETIRED);
            let renamed = PathBuf::from(renamed);
            {
                // Another process sorts this chat's folders under the same lock.
                let _guard = sessions::guard(&self.chat)?;
                // Never onto something that is already there.
                if !same(&self.folder, &self.dir)? || fs::symlink_metadata(&renamed).is_ok() {
                    return Err(io::ErrorKind::AlreadyExists.into());
                }
                fs::rename(&self.dir, &renamed)?;
                self.dir = renamed;
                self.retired = true;
                if let Some(parent) = self.dir.parent() {
                    File::open(parent)?.sync_all()?;
                }
            }
            #[cfg(test)]
            tests::cut("renamed");
            if !same(&self.folder, &self.dir)? {
                return Err(io::ErrorKind::AlreadyExists.into());
            }
        }
        for name in contents(&self.dir)? {
            unlink(&self.dir.join(name))?;
            #[cfg(test)]
            tests::cut("emptying");
        }
        // The owner record goes last, and only from a folder that holds nothing
        // else, so an interrupted removal leaves a folder still known as ours.
        // Under the chat's lock, so that another opening of the chat sees the
        // folder with its record or not at all.
        let _guard = sessions::guard(&self.chat)?;
        if !contents(&self.dir)?.is_empty() {
            return Err(io::ErrorKind::DirectoryNotEmpty.into());
        }
        unlink(&self.dir.join(OWNER))?;
        #[cfg(test)]
        tests::cut("ownerless");
        fs::remove_dir(&self.dir)
    }
}
/// The compactions a settled run recorded: `"compactions"` in its record,
/// each `{"at","firstKept","context","summary"}`. If one cannot be read or
/// does not fit the turn, none is used: the turn is saved without compaction
/// rows, which loses nothing, and the chat compacts again when it is next
/// over the trigger. A bad entry must never keep a turn out of the file.
fn cuts(trace: &Value, messages: usize) -> Vec<Cut> {
    let read = |c: &Value| {
        let index = |key: &str| c[key].as_u64().and_then(|n| usize::try_from(n).ok());
        Some(Cut {
            at: index("at")?,
            first_kept: index("firstKept")?,
            context: index("context")?,
            summary: serde_json::from_value(c["summary"].clone()).ok()?,
        })
    };
    let entries = trace["compactions"].as_array().into_iter().flatten();
    let cuts: Vec<Cut> = entries.map(read).collect::<Option<_>>().unwrap_or_default();
    let fits = cuts.last().is_none_or(|c| c.at <= messages)
        && cuts.windows(2).all(|pair| pair[0].at <= pair[1].at)
        && cuts.iter().all(|c| c.summary.role == "compactionSummary");
    if fits { cuts } else { vec![] }
}
/// The one writer of a turn's rows, used as the turn goes, when it settles
/// and when a dead owner's turns are recovered. Safe to repeat: rows the chat
/// already holds for the turn must be the start of it, compared under the
/// chat's lock; they are kept and only the rest is written. Rows that are
/// not the start of the turn are an error, and nothing is written.
///
/// The compaction rows need the chat as it opens now. Only when its rows
/// cannot be read as a history (`sessions::unplaceable`) is the turn saved
/// without them. That loses nothing, and the chat compacts again when it is
/// next over the trigger. Any other failure is returned and the journal is
/// kept: a busy lock, a folder that cannot be written, or a replay whose
/// compaction differs from the one saved under its name.
///
/// A compaction is a position in the context the run had. It is placed only
/// when every row the chat opens with now is a row that run knew (K1-S2-3):
/// `known` says where that knowledge is. Another program's row on the chain
/// makes the position stale; the turn's rows are saved and the compaction is
/// left out.
fn publish(
    session: &mut Session,
    name: &str,
    messages: &[Message],
    cuts: &[Cut],
    known: Known,
) -> std::io::Result<()> {
    let mut save = |cuts: &[Cut]| match known {
        Known::Own => session.append_turn(name, messages, cuts),
        // With no list only the turn's own rows are known, so a compaction
        // the chat does not hold yet is never placed from a bare position.
        Known::Stored(dir) => session.append_turn_from(
            name,
            messages,
            cuts,
            &remembered(dir, name).unwrap_or_default(),
        ),
    };
    // Only a chat that cannot be read as a history loses its compactions.
    // A replay that differs from what is saved under its name is refused
    // with nothing written, and so is kept for the next save.
    match save(cuts) {
        Err(e) if !cuts.is_empty() && sessions::unplaceable(&e) => save(&[]),
        done => done,
    }
}
/// Whose knowledge of the chat a turn's compactions are checked against.
#[derive(Clone, Copy)]
enum Known<'a> {
    /// The session that ran the turn: what it read when it opened the chat
    /// and every row it wrote since.
    Own,
    /// The list that session left in this recovery folder when the turn
    /// began. The session is gone, and one opened now knows the whole file.
    Stored(&'a Path),
}
/// The rows each turn's run knew when it began, one line a turn.
const KNOWN: &str = "known.jsonl";
/// Keep the rows the run of `operation` knows, before its first row is
/// saved. Durable when this returns.
fn remember(dir: &Path, operation: &str, rows: &[String]) -> io::Result<()> {
    let mut file = exactly()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(dir.join(KNOWN))?;
    let mut line = json!({"operation":operation,"rows":rows}).to_string();
    line.push('\n');
    file.write_all(line.as_bytes())?;
    file.sync_all()
}
/// The rows kept for `operation`, or none when no whole line names it.
fn remembered(dir: &Path, operation: &str) -> Option<Vec<String>> {
    let mut text = String::new();
    let mut file = exactly().read(true).open(dir.join(KNOWN)).ok()?;
    file.metadata().ok().filter(|m| m.is_file())?;
    file.read_to_string(&mut text).ok()?;
    text.lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|line| line["operation"] == operation)
        .find_map(|line| serde_json::from_value(line["rows"].clone()).ok())
}
/// What the running turn has said so far. Each message is saved to the chat
/// when it ends and each compaction when it has run, as the released app does
/// (`session_store.py:921-940`, `compaction_adapter.py:185-191`), so a turn
/// that is cut off is in the chat as far as it got.
#[derive(Default)]
pub struct Progress {
    operation: String,
    messages: Vec<Message>,
    cuts: Vec<Cut>,
    /// The recovery folder, where each turn leaves the rows its run knew.
    folder: Option<PathBuf>,
    /// This turn has left them.
    kept: bool,
}
impl Progress {
    /// For a run whose journal is the folder `journal`.
    pub fn beside(journal: &Path) -> Self {
        Self {
            folder: Some(journal.to_owned()),
            ..Self::default()
        }
    }
    /// Start over for the turn `operation`.
    pub fn begin(&mut self, operation: &OperationId) {
        *self = Self {
            operation: operation.as_str().to_owned(),
            folder: self.folder.take(),
            ..Self::default()
        };
    }
    /// Leave the rows this session knows in the journal, once a turn and
    /// before the turn's first row: a recovery after this process is gone
    /// checks the turn's compactions against them. If it cannot be written,
    /// such a recovery places no compaction the chat does not hold yet.
    fn keep(&mut self, session: &Session) {
        if let (false, Some(folder)) = (self.kept, &self.folder) {
            self.kept = remember(folder, &self.operation, &session.known()).is_ok();
        }
    }
    /// Take in one event of the running turn and write what the chat does not
    /// hold yet. A write that fails does not end the turn: the next one, or
    /// the save when the turn settles, writes what is missing.
    pub fn observe(&mut self, session: &mut Session, event: &LoopEvent) {
        // Only the end of a message carries the finished one; a start, an
        // update and the end of a turn carry a message too.
        if event.kind == "message_end"
            && let Some(message) = &event.message
        {
            self.messages.push(message.clone());
        } else if let Some(c) = &event.compaction {
            self.cuts.push(Cut {
                at: c.at,
                first_kept: c.first_kept,
                context: c.context,
                summary: c.summary.clone(),
            });
        } else {
            return;
        }
        self.keep(session);
        let _ = publish(
            session,
            &self.operation,
            &self.messages,
            &self.cuts,
            Known::Own,
        );
    }
}
/// What recording one operation in the chat found.
#[derive(PartialEq)]
enum Left {
    /// Its outcome is in the chat, or it was never admitted.
    Nothing,
    /// Admitted and never started. Nothing was sent and no tool ran.
    Unstarted,
    /// It was running when its owner stopped. A request or a tool may have
    /// had an effect, and only a person can say.
    Unresolved,
}
const INTERRUPTED: &str = "native_interrupted_turn";
const RESOLVED: &str = "native_interrupted_turn_resolved";
/// Record one operation's outcome. Safe to repeat. A settled turn is saved
/// whole, after whatever part of it the chat already holds. A turn that was
/// admitted but never settled is marked once and never run again: the marker
/// holds no prompt, because what the turn said before it stopped is in the
/// chat as ordinary messages.
fn record(
    session: &mut Session,
    handle: &Handle,
    operation: &OperationId,
    known: Known,
) -> Result<Left, Error> {
    let name = operation.as_str();
    let state = handle.lookup(operation.clone())?;
    let marker = |e: &Value| e["customType"] == INTERRUPTED && e["data"]["operation"] == name;
    match state {
        // Rejected before admission.
        OperationState::Absent => Ok(Left::Nothing),
        OperationState::Terminal { result, .. } => {
            // The record is the turn, exactly as it was said.
            let trace = serde_json::from_str::<Value>(&result).map_err(|_| Error::Unavailable)?;
            let messages = serde_json::from_value::<Vec<Message>>(trace["transcript"].clone())
                .map_err(|_| Error::Unavailable)?;
            // Where the run compacted, so the file repeats it in place.
            let cuts = cuts(&trace, messages.len());
            // Always through the writer, which compares what the chat holds
            // with the record: the journal goes only when the chat has the
            // turn, and a count of rows does not show that.
            publish(session, name, &messages, &cuts, known).map_err(|_| Error::Unavailable)?;
            Ok(Left::Nothing)
        }
        state => {
            let (left, reason) = match state {
                OperationState::Admitted(_) => (Left::Unstarted, "unstarted"),
                _ => (Left::Unresolved, "interrupted"),
            };
            if !session.entries.iter().any(marker) {
                session
                    .append_entry(json!({"type":"custom","customType":INTERRUPTED,
                        "nativeOperation":name,"data":{"operation":name,"reason":reason}}))
                    .map_err(|_| Error::Unavailable)?;
            }
            Ok(left)
        }
    }
}
/// Move finished operations into the session in the order they ran. A failure
/// keeps the rest queued, so a later turn can never be saved before them.
pub fn flush(
    session: &mut Session,
    handle: &Handle,
    finished: &mut Vec<OperationId>,
) -> Result<(), Error> {
    while let Some(operation) = finished.first() {
        // The session that ran these turns.
        record(session, handle, operation, Known::Own)?;
        finished.remove(0);
    }
    Ok(())
}
/// What a dead owner's folder still holds after its outcomes were copied.
#[derive(Default)]
struct Waiting {
    /// Turns that were admitted and never started.
    unstarted: usize,
    /// Turns that were running when the owner stopped, still not resolved.
    unresolved: usize,
    /// Such turns that this call resolved.
    resolved: usize,
}
/// Copy a dead owner's outcomes into the session. Turns that never settled are
/// recorded and never run again. With `note`, a person's word that they
/// looked at the turns that were cut off, those turns are resolved.
fn recover(
    session: &mut Session,
    id: &str,
    dead: &Journal,
    note: Option<&str>,
) -> Result<Waiting, Error> {
    let dir = &dead.dir;
    // The name may now lead to a folder that replaced the one claimed.
    if !same(&dead.folder, dir).map_err(|_| Error::Unavailable)? {
        return Err(Error::Unavailable);
    }
    let mut waiting = Waiting::default();
    match fs::symlink_metadata(dir.join(DATABASE)) {
        // The owner died before it opened a database, so it admitted nothing.
        // Opening one here would create it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(waiting),
        // A link would lead out of the folder.
        Ok(file) if file.is_file() => {}
        _ => return Err(Error::Unavailable),
    }
    // Opening marks any turn that was still running as uncertain.
    let sdk = Sdk::persistent(dir, config())?;
    let key = key(id)?;
    let owned = match sdk.local_session(SessionSpec::Resume(key.clone())) {
        // The owner died before creating its session, so it admitted nothing.
        Err(Error::UnknownSession) => return Ok(waiting),
        other => other?,
    };
    let handle = owned.automation_handle();
    let (mut after, mut operations) = (Cursor(0), vec![]);
    loop {
        let start = after;
        for event in handle.events(after)? {
            let event = event?;
            after = event.cursor;
            if event.kind == EventKind::Accepted {
                operations.push(event.operation);
            }
        }
        if after == start {
            break;
        }
    }
    for operation in operations {
        match record(session, handle, &operation, Known::Stored(dir))? {
            Left::Nothing => {}
            Left::Unstarted => waiting.unstarted += 1,
            Left::Unresolved => match note {
                None => waiting.unresolved += 1,
                Some(note) => {
                    let name = operation.as_str();
                    // The chat first. If this stops before the journal has it,
                    // the turn is still unresolved and the call can be repeated.
                    let said = session
                        .entries
                        .iter()
                        .any(|e| e["customType"] == RESOLVED && e["data"]["operation"] == name);
                    if !said {
                        session
                            .append_entry(json!({"type":"custom","customType":RESOLVED,
                                "data":{"operation":name,"note":note}}))
                            .map_err(|_| Error::Unavailable)?;
                        #[cfg(test)]
                        tests::cut("resolution-written");
                    }
                    // A record with no messages: nothing more is saved for it.
                    let outcome = json!({"transcript":[],"resolved":{"by":"user","note":note}});
                    sdk.owner().observe(
                        &key,
                        owned.epoch(),
                        &operation,
                        Observation::Settled(outcome.to_string()),
                    )?;
                    waiting.resolved += 1;
                }
            },
        }
    }
    Ok(waiting)
}

/// Where a chat's generated names are looked for, and how each kind starts.
struct Names {
    id: String,
    parent: PathBuf,
    /// A recovery folder: `<chat file>.native-<conversation>-<token>`.
    folder: OsString,
    /// A copy made while saving, when no recovery folder was there to hold it.
    staged: OsString,
}
fn names(session: &Session) -> io::Result<Names> {
    let path = session.path();
    let id = session.header["id"].as_str().unwrap_or_default().to_owned();
    // Bind the name to the conversation. Another conversation's folders at the
    // same file name are not looked at.
    let conversation = policy::fingerprint(&json!(id));
    let file = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let named = |suffix: &str| {
        let mut name = file.to_owned();
        name.push(suffix);
        name
    };
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    Ok(Names {
        parent: parent.to_owned(),
        folder: named(&format!(".native-{}-", &conversation[..12])),
        staged: named(".staged-"),
        id,
    })
}
fn starts(name: &OsStr, prefix: &OsStr) -> bool {
    name.as_encoded_bytes()
        .starts_with(prefix.as_encoded_bytes())
}
enum Claim {
    /// Its owner is running.
    Live,
    /// Its owner removed it after it was listed.
    Gone,
    /// This chat's own, and now locked by this process.
    Ours(Journal),
    Foreign,
}
/// Decide whose folder `dir` is from its owner record alone. Reads nothing
/// else in it and changes nothing.
fn claim(chat: &Path, dir: &Path, id: &str, token: &str, retired: bool) -> Claim {
    let read = || -> io::Result<Claim> {
        // A folder and nothing else: not a link, and never waiting on a pipe.
        let mut options = OpenOptions::new();
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_DIRECTORY);
        let folder = options.read(true).open(dir)?;
        if !same(&folder, dir)? {
            return Ok(Claim::Foreign);
        }
        let owner = exactly().read(true).open(dir.join(OWNER))?;
        let file = owner.metadata()?;
        if !file.is_file() || file.len() > LIMIT {
            return Ok(Claim::Foreign);
        }
        let mut text = vec![];
        (&owner).take(LIMIT).read_to_end(&mut text)?;
        let record: Value = serde_json::from_slice(&text)?;
        if record["format"] != 1
            || record["program"] != PROGRAM
            || record["session"] != id
            || record["token"] != token
        {
            return Ok(Claim::Foreign);
        }
        match owner.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(Claim::Live),
            Err(TryLockError::Error(e)) => return Err(e),
        }
        Ok(Claim::Ours(Journal {
            dir: dir.to_owned(),
            chat: chat.to_owned(),
            folder,
            owner,
            version: record["version"].as_str().unwrap_or("?").to_owned(),
            written: file.modified()?,
            retired,
        }))
    };
    match read() {
        Ok(claim) => claim,
        Err(_) if matches!(fs::symlink_metadata(dir), Err(e) if e.kind() == io::ErrorKind::NotFound) => {
            Claim::Gone
        }
        // Whose it is cannot be known. Leave it and say so.
        Err(_) => Claim::Foreign,
    }
}
/// Create this process's folder with its owner record, and lock it.
fn create(chat: &Path, dir: PathBuf, id: &str, token: &str) -> io::Result<Journal> {
    let created = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let version = env!("CARGO_PKG_VERSION");
    let record = serde_json::to_vec(&json!({"format":1,"program":PROGRAM,"version":version,
        "session":id,"token":token,"pid":std::process::id(),"created":created}))?;
    fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let write = || -> io::Result<(File, File)> {
        let folder = File::open(&dir)?;
        let mut owner = exactly()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.join(UNNAMED))?;
        owner.write_all(&record)?;
        owner.sync_all()?;
        owner
            .try_lock()
            .map_err(|_| io::Error::from(io::ErrorKind::WouldBlock))?;
        #[cfg(test)]
        tests::cut("unnamed");
        // The record appears whole and locked, or not at all.
        fs::rename(dir.join(UNNAMED), dir.join(OWNER))?;
        folder.sync_all()?;
        Ok((folder, owner))
    };
    match write() {
        Ok((folder, owner)) => Ok(Journal {
            dir,
            chat: chat.to_owned(),
            folder,
            owner,
            version: version.into(),
            written: SystemTime::now(),
            retired: false,
        }),
        Err(e) => {
            // This call made the folder a moment ago, and only these are in it.
            let _ = fs::remove_file(dir.join(UNNAMED));
            let _ = fs::remove_file(dir.join(OWNER));
            let _ = fs::remove_dir(&dir);
            Err(e)
        }
    }
}
/// What stands beside a chat under one of the names this program generates.
#[derive(Default)]
struct Beside {
    /// The folder this process created, when it asked for one.
    own: Option<Journal>,
    /// This chat's own folders whose owners are gone, oldest first.
    orphans: Vec<Journal>,
    /// Things at a recovery name that are not known to be this chat's own.
    foreign: Vec<PathBuf>,
    /// Things at the name of a copy made while saving.
    staged: Vec<PathBuf>,
    /// This chat's own folders that a running owner holds.
    live: usize,
}
/// Sort out everything beside the chat that carries one of its generated
/// names, and create this process's folder when `token` is given. The chat's
/// lock is held throughout, so this is one step for every other process.
fn beside(session: &Session, token: Option<&str>) -> io::Result<Beside> {
    let names = names(session)?;
    let chat = session.path();
    let mut found = Beside::default();
    let _guard = sessions::guard(chat)?;
    for entry in fs::read_dir(&names.parent)? {
        let entry = entry?;
        let name = entry.file_name();
        if starts(&name, &names.staged) {
            found.staged.push(entry.path());
            continue;
        }
        if !starts(&name, &names.folder) {
            continue;
        }
        let dir = entry.path();
        let rest = &name.as_encoded_bytes()[names.folder.len()..];
        let Ok(rest) = std::str::from_utf8(rest) else {
            found.foreign.push(dir);
            continue;
        };
        let (token, retired) = match rest.strip_suffix(RETIRED) {
            Some(token) => (token, true),
            None => (rest, false),
        };
        match claim(chat, &dir, &names.id, token, retired) {
            Claim::Live => found.live += 1,
            Claim::Gone => {}
            Claim::Ours(journal) => found.orphans.push(journal),
            Claim::Foreign => found.foreign.push(dir),
        }
    }
    found
        .orphans
        .sort_by(|a, b| (a.written, &a.dir).cmp(&(b.written, &b.dir)));
    found.foreign.sort();
    found.staged.sort();
    if let Some(token) = token {
        let mut name = names.folder;
        name.push(token);
        found.own = Some(create(chat, names.parent.join(name), &names.id, token)?);
    }
    Ok(found)
}
fn foreign(path: &Path) -> String {
    format!(
        "{path:?} has the name of a recovery folder for this chat, but no valid owner record, \
         so it was not opened or changed. If an earlier Waing build left it, that build \
         can recover its turns."
    )
}
fn staged(path: &Path) -> String {
    format!("{path:?} looks like an unfinished save of this chat. It was left as it is.")
}
fn kept(journal: &Journal) -> String {
    format!(
        "A recovery folder written by Waing {} could not be recovered and was kept at {:?}.",
        journal.version, journal.dir
    )
}
fn unremoved(journal: &Journal) -> String {
    format!(
        "A recovery folder could not be removed and was kept at {:?}. What it held is in the chat.",
        journal.dir
    )
}
/// The command that resolves the turns cut off in `chat`, written so that a
/// shell takes the path as it is.
pub fn command(chat: &Path) -> String {
    let path = chat.to_string_lossy().replace('\'', r"'\''");
    format!("waing --resolve-interrupted '{path}'")
}
fn unresolved(chat: &Path, journal: &Journal) -> String {
    format!(
        "A previous turn was interrupted and was not run again. Check for effects of any \
         tools it used, then run: {}. Until then its record is kept at {:?}.",
        command(chat),
        journal.dir
    )
}
/// What sorting out a chat's folders did.
struct Reclaimed {
    notices: Vec<String>,
    /// Every folder of this chat's own could be read.
    complete: bool,
    /// Turns resolved by the person's word given to this call.
    resolved: usize,
}
/// Save what dead owners left, oldest first, and delete their folders. A
/// folder that holds a turn only a person can resolve is kept, unless `note`
/// carries that person's word. The chat's lock is not held here: saving a
/// turn takes it.
fn reclaim(session: &mut Session, found: Beside, note: Option<&str>) -> Reclaimed {
    let id = session.header["id"].as_str().unwrap_or_default().to_owned();
    let mut notices: Vec<String> = found.foreign.iter().map(|p| foreign(p)).collect();
    notices.extend(found.staged.iter().map(|p| staged(p)));
    let (mut complete, mut resolved) = (true, 0);
    for mut dead in found.orphans {
        // A folder already renamed for removal has nothing left to save.
        if !dead.retired {
            // A copy made while saving belongs inside a folder that is ours.
            session.stage_in(Some(&dead.dir));
            let recovered = recover(session, &id, &dead, note);
            session.stage_in(None);
            // Dropping a folder that stays frees its lock, so a later opening
            // looks at it again.
            let waiting = match recovered {
                Ok(waiting) => waiting,
                Err(_) => {
                    notices.push(kept(&dead));
                    complete = false;
                    continue;
                }
            };
            resolved += waiting.resolved;
            if waiting.unstarted > 0 {
                notices.push(
                    "A previous turn was interrupted. It was not run again. \
                     Check for effects of any tools it used."
                        .into(),
                );
            }
            if waiting.unresolved > 0 {
                notices.push(unresolved(session.path(), &dead));
                continue;
            }
        }
        if dead.remove().is_err() {
            notices.push(unremoved(&dead));
        }
    }
    Reclaimed {
        notices,
        complete,
        resolved,
    }
}
/// Recover turns from owners that died, then start this process's journal.
/// The notices are safe to print.
pub fn begin(session: &mut Session, nonce: &str) -> io::Result<(Journal, Vec<String>)> {
    let mut found = beside(session, Some(nonce))?;
    let journal = found.own.take().ok_or(io::ErrorKind::NotFound)?;
    let notices = reclaim(session, found, None).notices;
    session.stage_in(Some(&journal.dir));
    Ok((journal, notices))
}

/// Record a person's word that the turns cut off in this chat were looked
/// at. Each such turn is settled in its journal with `note` and the chat says
/// so; then its folder holds nothing unresolved and is removed. Returns how
/// many turns were resolved. Nothing else resolves such a turn. A chat with
/// no recovery folder beside it has nothing waiting and is only read.
pub fn resolve(path: &Path, note: &str) -> io::Result<Resolution> {
    if let Ok(session) = Session::read(path)
        && candidates(&session).is_ok_and(|found| found.is_empty())
    {
        return Ok(Resolution::default());
    }
    let mut session = Session::open(path)?;
    let found = beside(&session, None)?;
    let live = found.live;
    let done = reclaim(&mut session, found, Some(note));
    Ok(Resolution {
        resolved: done.resolved,
        notices: done.notices,
        waiting: live > 0 || !done.complete,
    })
}
/// What `resolve` did.
#[derive(Debug, Default, PartialEq)]
pub struct Resolution {
    /// Turns resolved by this call.
    pub resolved: usize,
    /// Safe to print.
    pub notices: Vec<String>,
    /// A folder of this chat is held by a running owner, or could not be
    /// read and was kept: a turn may still be waiting in it (R1A-13).
    pub waiting: bool,
}
/// Whether every turn this journal admitted has settled. A folder with a turn
/// that has not is left for the next opening, which records it.
pub fn settled(handle: &Handle) -> Result<bool, Error> {
    let mut after = Cursor(0);
    loop {
        let start = after;
        for event in handle.events(after)? {
            let event = event?;
            after = event.cursor;
            if event.kind == EventKind::Accepted
                && !matches!(
                    handle.lookup(event.operation)?,
                    OperationState::Terminal { .. } | OperationState::Absent
                )
            {
                return Ok(false);
            }
        }
        if after == start {
            return Ok(true);
        }
    }
}

/// The recovery folder candidates beside a chat, by name alone.
fn candidates(session: &Session) -> io::Result<Vec<PathBuf>> {
    let names = names(session)?;
    let mut folders = vec![];
    for entry in fs::read_dir(&names.parent)? {
        let entry = entry?;
        if starts(&entry.file_name(), &names.folder) {
            folders.push(entry.path());
        }
    }
    folders.sort();
    Ok(folders)
}
/// The session as an export should see it. A chat with no recovery folder
/// beside it is only read: nothing is created, locked or changed, and nothing
/// is said. Otherwise turns a dead owner settled are saved to the file first,
/// exactly as opening the chat would, without starting a journal. When that is
/// not possible, for example in a read-only folder, the file is read as it is
/// and a notice says so. The notices are safe to print.
pub fn recovered(path: &Path) -> io::Result<(Session, Vec<String>)> {
    const SKIPPED: &str = "so this export may be missing some turns.";
    let unchecked = || {
        format!(
            "Turns left by an interrupted run could not be checked before this export, {SKIPPED}"
        )
    };
    let opened = || -> io::Result<(Session, Vec<String>)> {
        let mut session = Session::open(path)?;
        let found = beside(&session, None)?;
        let Reclaimed {
            mut notices,
            complete,
            ..
        } = reclaim(&mut session, found, None);
        if !complete {
            notices.push(format!("A recovery folder was kept, {SKIPPED}"));
        }
        Ok((session, notices))
    };
    // Only opening the chat mends a last line that a writer left torn.
    let Ok(session) = Session::read(path) else {
        return opened();
    };
    let folders = match candidates(&session) {
        Ok(folders) if folders.is_empty() => return Ok((session, vec![])),
        Ok(folders) => folders,
        // A folder that cannot be listed is not written to either.
        Err(_) => return Ok((session, vec![unchecked()])),
    };
    opened().or_else(|_| {
        let mut notice = unchecked();
        for folder in &folders {
            notice.push_str(&format!(" Left as it is: {folder:?}."));
        }
        Ok((session, vec![notice]))
    })
}
#[cfg(test)]
mod tests {
    mod resolve_cut;

    use super::*;
    use std::process::Command;
    use waing_host::runtime::{Driver, LocalModel};
    use waing_host::{Turn, TurnRequest};

    const CUT: &str = "WAING_TEST_JOURNAL_CUT";
    /// Names the recovery step at which the child process exits.
    const FOLDER_CUT: &str = "WAING_TEST_FOLDER_CUT";
    pub(super) fn cut(step: &str) {
        if std::env::var(FOLDER_CUT).is_ok_and(|at| at == step) {
            std::process::exit(72);
        }
    }
    /// A compaction entry that cannot be read or placed is left out with the
    /// rest of them, so the turn is still saved.
    #[test]
    fn an_unusable_compaction_entry_is_dropped_not_fatal() {
        let summary = json!({"role":"compactionSummary","summary":"s","tokensBefore":9});
        let good = json!({"at":1,"firstKept":3,"context":5,"summary":summary});
        let read = |entries: Value| cuts(&json!({"compactions":entries}), 2);
        let one = read(json!([good]));
        assert_eq!(one.len(), 1);
        assert_eq!((one[0].at, one[0].first_kept, one[0].context), (1, 3, 5));
        assert!(cuts(&json!({"transcript":[]}), 2).is_empty());
        // No index, no summary, a summary of another kind.
        assert!(read(json!([good, {"at":1,"summary":summary}])).is_empty());
        assert!(read(json!([{"at":1,"firstKept":3,"context":5}])).is_empty());
        let wrong =
            json!({"at":1,"firstKept":3,"context":5,"summary":{"role":"user","content":"x"}});
        assert!(read(json!([wrong])).is_empty());
        // Past the turn's messages, or out of order.
        let late = json!({"at":3,"firstKept":3,"context":5,"summary":summary});
        assert!(read(json!([late])).is_empty());
        let early = json!({"at":0,"firstKept":0,"context":1,"summary":summary});
        assert!(read(json!([good, early])).is_empty());
    }
    /// The compaction rows need the chat as it opens now. A chat that cannot
    /// be read that way still gets the turn, without them.
    #[test]
    fn a_turn_is_saved_without_compaction_rows_when_the_chat_cannot_be_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        // A row another program wrote: its message has no role.
        let header = json!({"type":"session","id":"history","version":3,"cwd":"/work",
            "timestamp":"2024-01-01T00:00:00Z"});
        let odd = json!({"type":"message","id":"e0","parentId":null,"message":{"content":"x"}});
        fs::write(&path, format!("{header}\n{odd}")).unwrap();
        let mut session = Session::open(&path).unwrap();
        assert!(session.history().is_err(), "the premise: unreadable");
        let said: Message =
            serde_json::from_value(json!({"role":"user","content":"hello","timestamp":1})).unwrap();
        let cut = || Cut {
            at: 1,
            first_kept: 0,
            context: 2,
            summary: serde_json::from_value(
                json!({"role":"compactionSummary","summary":"s","tokensBefore":9}),
            )
            .unwrap(),
        };
        let direct = session.append_turn("probe", std::slice::from_ref(&said), &[cut()]);
        assert!(
            direct.is_err(),
            "with its compaction row the turn is refused"
        );

        publish(&mut session, "op", &[said], &[cut()], Known::Own).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(r#""nativeOperation":"op""#), "{text}");
        assert!(!text.contains(r#""type":"compaction""#), "{text}");
        assert!(!text.contains("probe"), "the refused save wrote nothing");
    }
    fn answer(text: &str) -> Message {
        serde_json::from_value(
            json!({"role":"assistant","content":[{"type":"text","text":text}],
            "stop_reason":"stop","timestamp":1}),
        )
        .unwrap()
    }

    fn replay_first_answer(keep_list: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        Session::create(&path, "/work", "chat").unwrap();
        let failed = |question: &str| {
            [
                serde_json::from_value(json!({"role":"user","content":question,"timestamp":1}))
                    .unwrap(),
                serde_json::from_value(json!({"role":"assistant","content":[],
                    "stop_reason":"error","error_message":"busy","timestamp":1}))
                .unwrap(),
            ]
        };
        let mut a = Session::open(&path).unwrap();
        a.append_turn("a1", &failed("qa"), &[]).unwrap();
        if keep_list {
            remember(dir.path(), "a2", &a.known()).unwrap();
        }
        drop(a);
        Session::open(&path)
            .unwrap()
            .append_turn("b", &failed("qb"), &[])
            .unwrap();

        // No prefix of a2 reached disk. The handle opened for recovery
        // has seen B's error, but the run that made the answer never did.
        let mut later = Session::open(&path).unwrap();
        publish(
            &mut later,
            "a2",
            &[answer("answer a")],
            &[],
            Known::Stored(dir.path()),
        )
        .unwrap();
        let text = fs::read_to_string(&path).unwrap();
        let mut rows = text
            .lines()
            .rev()
            .map(|line| serde_json::from_str::<Value>(line).unwrap());
        let reply = rows.next().unwrap();
        let error = rows.next().unwrap();
        assert_eq!(error["nativeOperation"], "b");
        assert_eq!(reply["nativeOperation"], "a2");
        assert_eq!(reply["parentId"], error["id"]);
    }
    #[test]
    fn replay_first_answer_keeps_another_writers_error() {
        replay_first_answer(true);
    }
    #[test]
    fn replay_first_answer_without_a_list_keeps_another_writers_error() {
        replay_first_answer(false);
    }

    fn replay_conflict(moved: bool) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let (mut messages, mut cuts) = six(&path);
        messages.push(answer("answer a"));
        let mut a = Session::open(&path).unwrap();
        remember(dir.path(), "a", &a.known()).unwrap();
        publish(&mut a, "a", &messages, &cuts, Known::Own).unwrap();
        assert_eq!(compactions(&path, "a").len(), 1);
        let before = fs::read(&path).unwrap();
        if moved {
            cuts[0].at = 2;
        } else {
            cuts[0]
                .summary
                .fields
                .insert("summary".into(), json!("changed"));
        }
        let mut later = Session::open(&path).unwrap();
        let result = publish(&mut later, "a", &messages, &cuts, Known::Stored(dir.path()));
        assert!(
            result.is_err(),
            "a conflicting replay must keep its journal"
        );
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    #[test]
    fn replay_refuses_a_changed_summary() {
        replay_conflict(false);
    }
    #[test]
    fn replay_refuses_a_moved_cut() {
        replay_conflict(true);
    }

    /// A chat of six rows e0 to e5, and what a run that keeps from e4 on
    /// saves: one message `qa` and its compaction (index 4 of 7).
    fn six(path: &Path) -> (Vec<Message>, Vec<Cut>) {
        let said = |text: &str| -> Message {
            serde_json::from_value(json!({"role":"user","content":text,"timestamp":1})).unwrap()
        };
        Session::create(path, "/work", "chat").unwrap();
        let rows: Vec<Message> = (0..6).map(|n| said(&format!("e{n}"))).collect();
        Session::open(path)
            .unwrap()
            .append_turn("seed", &rows, &[])
            .unwrap();
        let cut = Cut {
            at: 1,
            first_kept: 4,
            context: 7,
            summary: serde_json::from_value(
                json!({"role":"compactionSummary","summary":"of A","tokensBefore":9}),
            )
            .unwrap(),
        };
        (vec![said("qa")], vec![cut])
    }
    /// Another program compacts the chat to its summary, e4, e5 and adds b1,
    /// b2, b3: as many rows as it took out of the view.
    fn other_writer(path: &Path) {
        let said = |text: &str| -> Message {
            serde_json::from_value(json!({"role":"user","content":text,"timestamp":1})).unwrap()
        };
        let cut = Cut {
            at: 0,
            first_kept: 4,
            context: 6,
            summary: serde_json::from_value(
                json!({"role":"compactionSummary","summary":"of B","tokensBefore":9}),
            )
            .unwrap(),
        };
        Session::open(path)
            .unwrap()
            .append_turn("b", &[said("b1"), said("b2"), said("b3")], &[cut])
            .unwrap();
    }
    /// The compaction rows of `operation` in the file.
    fn compactions(path: &Path, operation: &str) -> Vec<Value> {
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str::<Value>(line).unwrap())
            .filter(|row| row["type"] == "compaction" && row["nativeOperation"] == operation)
            .collect()
    }
    /// K1-S2-3, the reviewer's schedule (ruling 2f0891f9). A's run keeps from
    /// index 4 of e0 to e5. Another program compacts and adds three rows, so
    /// the lengths agree and index 4 now names b2. A's compaction is left
    /// out: its row is saved and the chat reopens with e4, e5 and b1, which a
    /// boundary at b2 would have dropped.
    #[test]
    fn a_compaction_is_left_out_when_another_program_changed_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("chat.jsonl");
        let (messages, cuts) = six(&path);
        let mut a = Session::open(&path).unwrap();
        other_writer(&path);

        publish(&mut a, "a", &messages, &cuts, Known::Own).unwrap();

        assert!(compactions(&path, "a").is_empty());
        let opened = texts(&path);
        assert_eq!(
            opened[1..],
            ["e4", "e5", "b1", "b2", "b3", "qa"],
            "{opened:?}"
        );
        // The same rows again change nothing.
        let before = fs::read_to_string(&path).unwrap();
        publish(&mut a, "a", &messages, &cuts, Known::Own).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), before);
    }
    /// The same schedule when A's process is gone and its turn is saved from
    /// the journal. A session opened now has read every row of the file, the
    /// other program's too, so the position is checked against the rows A's
    /// run left in its recovery folder when the turn began.
    #[test]
    fn a_replayed_compaction_is_checked_against_the_rows_its_run_knew() {
        let dir = tempfile::tempdir().unwrap();
        let (path, folder) = (dir.path().join("chat.jsonl"), dir.path().join("journal"));
        fs::create_dir(&folder).unwrap();
        let (messages, cuts) = six(&path);
        let mut progress = Progress::beside(&folder);
        progress.begin(&OperationId::new("a").unwrap());
        progress.keep(&Session::open(&path).unwrap());
        other_writer(&path);

        let mut later = Session::open(&path).unwrap();
        publish(&mut later, "a", &messages, &cuts, Known::Stored(&folder)).unwrap();

        assert!(compactions(&path, "a").is_empty());
        let opened = texts(&path);
        assert_eq!(
            opened[1..],
            ["e4", "e5", "b1", "b2", "b3", "qa"],
            "{opened:?}"
        );
    }
    /// The control: with no other program the replayed compaction is placed
    /// where the run made it, and saving again changes nothing. With no list
    /// in the folder a position is never trusted: the row is saved alone.
    #[test]
    fn a_replayed_compaction_is_placed_when_only_its_run_wrote() {
        let dir = tempfile::tempdir().unwrap();
        let (path, folder) = (dir.path().join("chat.jsonl"), dir.path().join("journal"));
        fs::create_dir(&folder).unwrap();
        let (messages, cuts) = six(&path);
        let mut progress = Progress::beside(&folder);
        progress.begin(&OperationId::new("a").unwrap());
        progress.keep(&Session::open(&path).unwrap());
        // A second turn of the same run does not replace the first one's list.
        progress.begin(&OperationId::new("later").unwrap());
        progress.keep(&Session::open(&path).unwrap());

        for _ in 0..2 {
            let mut later = Session::open(&path).unwrap();
            publish(&mut later, "a", &messages, &cuts, Known::Stored(&folder)).unwrap();
            assert_eq!(compactions(&path, "a").len(), 1);
            assert_eq!(texts(&path)[1..], ["e4", "e5", "qa"]);
        }

        let bare = dir.path().join("bare.jsonl");
        let (messages, cuts) = six(&bare);
        let mut later = Session::open(&bare).unwrap();
        publish(&mut later, "a", &messages, &cuts, Known::Stored(dir.path())).unwrap();
        assert!(compactions(&bare, "a").is_empty());
        assert_eq!(texts(&bare).len(), 7);
    }
    /// A fixed name in the format that `bots::nonce` generates.
    fn nonce(label: &str) -> String {
        let digits: String = label.bytes().map(|b| format!("{b:02x}")).collect();
        format!("{digits:0>32}")
    }
    /// Every path below `dir` with its type and content.
    fn tree(dir: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
        let mut found = vec![];
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let kind = fs::symlink_metadata(&path).unwrap().file_type();
            found.push((
                path.clone(),
                (kind.is_file() || kind.is_symlink())
                    .then(|| fs::read(&path).ok())
                    .flatten(),
            ));
            if kind.is_dir() {
                found.extend(tree(&path));
            }
        }
        found.sort();
        found
    }
    /// Settle one real turn in the journal.
    fn settle(id: &str, journal: &Journal) -> (waing_host::Session, OperationId) {
        settle_in(id, journal.path())
    }
    fn settle_in(id: &str, dir: &Path) -> (waing_host::Session, OperationId) {
        let sdk = Sdk::persistent(dir, config()).unwrap();
        let handle = sdk
            .local_session(SessionSpec::Create(key(id).unwrap()))
            .unwrap();
        let tools =
            policy::LocalTools::new(dir, policy::Policy::new(policy::Mode::Enforce, [])).unwrap();
        let receipt = handle
            .run(
                &Driver::new(&LocalModel, &tools),
                TurnRequest {
                    operation: OperationId::new("op").unwrap(),
                    turn: Turn::Prompt {
                        text: "hello".into(),
                        images: vec![],
                    },
                },
            )
            .unwrap();
        (handle, receipt.operation)
    }
    fn texts(path: &Path) -> Vec<String> {
        let session = Session::read(path).unwrap();
        session
            .history()
            .unwrap()
            .iter()
            .map(Message::text)
            .collect()
    }
    fn journals(path: &Path) -> usize {
        fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
            .count()
    }
    /// How many of the notices name this path.
    fn naming(notices: &[String], path: &Path) -> usize {
        let name = format!("{path:?}");
        notices.iter().filter(|n| n.contains(&name)).count()
    }
    #[test]
    fn settled_turn_survives_process_death_exactly_once() {
        if let Some(value) = std::env::var_os(CUT) {
            let value = value.into_string().unwrap();
            let (cut, path) = value.split_once('=').unwrap();
            let mut session = Session::open(Path::new(path)).unwrap();
            let (journal, _) = begin(&mut session, &nonce("dead")).unwrap();
            let (sdk, op) = settle("chat", &journal);
            if cut == "published" {
                flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
            }
            std::process::exit(71);
        }
        for cut in ["settled", "published"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("chat.jsonl");
            Session::create(&path, "/work", "chat").unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "recovery::tests::settled_turn_survives_process_death_exactly_once",
                ])
                .env_clear()
                .env(CUT, format!("{cut}={}", path.display()))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(71));
            for label in ["one", "two"] {
                let mut session = Session::open(&path).unwrap();
                let (journal, notices) = begin(&mut session, &nonce(label)).unwrap();
                assert_eq!(texts(&path), ["hello", "hello"], "{cut}");
                assert!(notices.is_empty());
                journal.retire().unwrap();
            }
            assert_eq!(journals(&path), 0);
        }
    }
    /// A journal is the only exact record of its turns until the chat holds
    /// them. If the rows the chat holds for a settled turn are not that turn,
    /// the folder is kept and named, and nothing in the chat is changed. The
    /// number of rows alone decides nothing.
    #[test]
    fn a_saved_turn_that_differs_from_its_record_keeps_the_journal() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        Session::create(&path, "/work", "chat").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "recovery::tests::settled_turn_survives_process_death_exactly_once",
            ])
            .env_clear()
            .env(CUT, format!("published={}", path.display()))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(71));
        let dead = named(root.path(), &nonce("dead"));
        assert!(dead.is_dir());
        // The answer in the file is changed. Both rows still name the turn.
        let text = fs::read_to_string(&path).unwrap();
        let (kept, answer) = text.trim_end().rsplit_once('\n').unwrap();
        assert!(
            answer.contains("\"assistant\"") && answer.contains("hello"),
            "{answer}"
        );
        let changed = format!("{kept}\n{}\n", answer.replace("hello", "changed"));
        fs::write(&path, &changed).unwrap();
        for label in ["one", "two"] {
            let mut session = Session::open(&path).unwrap();
            let (journal, notices) = begin(&mut session, &nonce(label)).unwrap();
            assert_eq!(naming(&notices, &dead), 1, "{label}: {notices:?}");
            journal.retire().unwrap();
            assert!(dead.is_dir(), "{label}: the record is kept");
            assert_eq!(fs::read_to_string(&path).unwrap(), changed, "{label}");
        }
    }
    fn prompt(op: &str) -> TurnRequest {
        TurnRequest {
            operation: OperationId::new(op).unwrap(),
            turn: Turn::Prompt {
                text: "hello".into(),
                images: vec![],
            },
        }
    }
    /// A provider call that never returns: the process dies inside it.
    struct DiesInCall;
    impl waing_host::runtime::Model for DiesInCall {
        fn respond(
            &self,
            _: &[Message],
            _: &std::sync::atomic::AtomicBool,
            _: &mut dyn FnMut(&str),
        ) -> waing_host::r#loop::Response {
            std::process::exit(73)
        }
    }
    const UNSTARTED: &str = "A previous turn was interrupted. It was not run again. Check for effects of any tools it used.";
    /// Copy a journal folder byte for byte, so it can be inspected or put back
    /// without opening the original.
    fn copy_journal(from: &Path, to: &Path) {
        fs::create_dir(to).unwrap();
        for entry in fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
        }
    }
    /// The checkpointed state of operation `op` in a journal copy.
    fn checkpointed_state(journal: &Path) -> Value {
        let db = rusqlite::Connection::open(journal.join(DATABASE)).unwrap();
        let bytes: Vec<u8> = db
            .query_row("SELECT payload FROM checkpoint", [], |row| row.get(0))
            .unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        value["sessions"][0][1]["operations"]["op"]["state"].clone()
    }
    /// 26.01, restart after intent and after dispatch through the app's own
    /// recovery. The child process dies once the turn's intent is durable, or
    /// inside the dispatched provider call before any acknowledgement. The
    /// journal it leaves holds the turn as admitted or as running, and opening
    /// it makes a running turn uncertain. The app's recovery runs no model and
    /// records the turn as interrupted once, even when it meets the same dead
    /// journal a second time (a removal that failed after recording).
    #[test]
    fn turn_cut_at_intent_or_dispatch_is_never_run_again() {
        if let Some(value) = std::env::var_os(CUT) {
            let value = value.into_string().unwrap();
            let (cut, path) = value.split_once('=').unwrap();
            let mut session = Session::open(Path::new(path)).unwrap();
            let (journal, _) = begin(&mut session, &nonce("dead")).unwrap();
            let sdk = Sdk::persistent(journal.path(), config()).unwrap();
            let handle = sdk
                .local_session(SessionSpec::Create(key("chat").unwrap()))
                .unwrap();
            if cut == "intent" {
                handle.automation_handle().submit(prompt("op")).unwrap();
                std::process::exit(71);
            }
            let tools = policy::LocalTools::new(
                journal.path(),
                policy::Policy::new(policy::Mode::Enforce, []),
            )
            .unwrap();
            let _ = handle.run(&Driver::new(&DiesInCall, &tools), prompt("op"));
            std::process::exit(72);
        }
        // Exit 71: died after admission. Exit 73: died inside the provider call.
        for (cut, died) in [("intent", 71), ("dispatch", 73)] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("chat.jsonl");
            Session::create(&path, "/work", "chat").unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "recovery::tests::turn_cut_at_intent_or_dispatch_is_never_run_again",
                ])
                .env_clear()
                .env(CUT, format!("{cut}={}", path.display()))
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(died), "{cut}");
            let dead: Vec<PathBuf> = fs::read_dir(root.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.is_dir())
                .collect();
            let [dead] = &dead[..] else {
                panic!("{cut}: one dead journal expected, got {dead:?}")
            };
            let copies = tempfile::tempdir().unwrap();
            let (pristine, inspected, opened) = (
                copies.path().join("pristine"),
                copies.path().join("inspected"),
                copies.path().join("opened"),
            );
            for copy in [&pristine, &inspected, &opened] {
                copy_journal(dead, copy);
            }
            // What the dead process left, read from a copy.
            let state = checkpointed_state(&inspected);
            match cut {
                "intent" => assert!(state.get("Admitted").is_some(), "{cut}: {state}"),
                _ => assert_eq!(state, "Running", "{cut}"),
            }
            // Opening the journal, as recovery does, turns a running turn uncertain.
            let sdk = Sdk::persistent(&opened, config()).unwrap();
            let handle = sdk
                .local_session(SessionSpec::Resume(key("chat").unwrap()))
                .unwrap();
            let looked = handle
                .automation_handle()
                .lookup(OperationId::new("op").unwrap());
            match cut {
                "intent" => assert!(
                    matches!(looked, Ok(OperationState::Admitted(_))),
                    "{cut}: {looked:?}"
                ),
                _ => assert_eq!(looked, Ok(OperationState::Uncertain), "{cut}"),
            }
            drop(handle);
            drop(sdk);
            let mut seen = vec![];
            for label in ["one", "two", "three"] {
                let mut session = Session::open(&path).unwrap();
                let (journal, notices) = begin(&mut session, &nonce(label)).unwrap();
                seen.push(notices);
                journal.retire().unwrap();
                if label == "one" {
                    // A turn that was dispatched may have had an effect, so its
                    // record stays. One that never started leaves nothing to keep.
                    assert_eq!(dead.exists(), cut == "dispatch", "{cut}");
                    // The same dead journal again, as the dead owner left it.
                    let _ = fs::remove_dir_all(dead);
                    copy_journal(&pristine, dead);
                }
            }
            if cut == "dispatch" {
                // Named at every opening until a person resolves it.
                for notices in &seen {
                    assert_eq!(notices.len(), 1, "{cut}: {seen:?}");
                    assert_eq!(naming(notices, dead), 1, "{cut}: {seen:?}");
                    assert!(notices[0].contains("was interrupted"), "{cut}: {seen:?}");
                }
            } else {
                let once = vec![UNSTARTED.to_owned()];
                assert_eq!(seen, [once.clone(), once, vec![]], "{cut}");
            }
            let session = Session::read(&path).unwrap();
            let marks: Vec<&Value> = session
                .entries
                .iter()
                .filter(|e| e["customType"] == "native_interrupted_turn")
                .collect();
            assert_eq!(marks.len(), 1, "{cut}");
            assert_eq!(marks[0]["data"]["operation"], "op", "{cut}");
            assert!(texts(&path).is_empty(), "{cut}: no transcript is invented");
            assert_eq!(journals(&path), usize::from(cut == "dispatch"), "{cut}");
        }
    }
    /// 26.01, reject incompatible writes before opening state, through the
    /// app's own recovery. A dead journal whose admitted turn is pinned to
    /// another engine is refused and kept byte for byte, and the chat is not
    /// changed. The control with the native pin recovers the same journal.
    #[test]
    fn journal_pinned_to_another_engine_is_refused_and_kept_unchanged() {
        use sha2::Digest;
        for engine in ["waing-engine", "future"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("chat.jsonl");
            let mut session = Session::create(&path, "/work", "chat").unwrap();
            let (journal, _) = begin(&mut session, &nonce("dead")).unwrap();
            let dead = journal.path().to_owned();
            {
                let sdk = Sdk::persistent(&dead, config()).unwrap();
                let handle = sdk
                    .local_session(SessionSpec::Create(key("chat").unwrap()))
                    .unwrap();
                handle.automation_handle().submit(prompt("op")).unwrap();
            }
            drop(journal);
            let db = rusqlite::Connection::open(dead.join(DATABASE)).unwrap();
            let bytes: Vec<u8> = db
                .query_row("SELECT payload FROM checkpoint", [], |row| row.get(0))
                .unwrap();
            let mut value: Value = serde_json::from_slice(&bytes).unwrap();
            let pin = &mut value["sessions"][0][1]["manifests"]["op"];
            assert_eq!(
                pin["engine"], "waing-engine",
                "admission pins the native engine"
            );
            pin["engine"] = json!(engine);
            let payload = serde_json::to_vec(&value).unwrap();
            db.execute(
                "UPDATE checkpoint SET payload=?1,digest=?2",
                (&payload, &sha2::Sha256::digest(&payload)[..]),
            )
            .unwrap();
            drop(db);
            let (dead_before, chat_before) = (tree(&dead), fs::read(&path).unwrap());
            let mut session = Session::open(&path).unwrap();
            let (journal, notices) = begin(&mut session, &nonce("next")).unwrap();
            journal.retire().unwrap();
            if engine == "future" {
                assert_eq!(
                    notices,
                    [format!(
                        "A recovery folder written by Waing {} could not be recovered and was kept at {dead:?}.",
                        env!("CARGO_PKG_VERSION")
                    )]
                );
                assert_eq!(tree(&dead), dead_before, "the refused journal is unchanged");
                assert_eq!(
                    fs::read(&path).unwrap(),
                    chat_before,
                    "the chat is unchanged"
                );
            } else {
                assert_eq!(notices, [UNSTARTED]);
                assert!(
                    !dead.exists(),
                    "the control journal is recovered and removed"
                );
            }
        }
    }
    #[test]
    fn live_owner_is_left_alone() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (live, _) = begin(&mut session, &nonce("live")).unwrap();
        let (sdk, op) = settle("chat", &live);
        let mut other = Session::open(&path).unwrap();
        let (second, _) = begin(&mut other, &nonce("second")).unwrap();
        assert!(live.path().join("sdk.sqlite3").exists());
        assert!(texts(&path).is_empty());
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        live.retire().unwrap();
        second.retire().unwrap();
        assert_eq!(texts(&path), ["hello", "hello"]);
    }
    #[test]
    fn finished_owner_frees_its_journal_despite_a_child_copy() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (done, _) = begin(&mut session, &nonce("done")).unwrap();
        let record = done.path().join(OWNER);
        // A child being started holds copies of every open file until it execs.
        let copy = done.owner.try_clone().unwrap();
        drop(done);
        File::open(&record).unwrap().try_lock().unwrap();
        drop(copy);
    }
    #[test]
    fn unreadable_journal_is_kept_and_does_not_block() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
        let file = dead.path().join("sdk.sqlite3");
        fs::write(&file, "not a database").unwrap();
        drop(dead);
        let (next, notices) = begin(&mut session, &nonce("next")).unwrap();
        assert_eq!(notices.len(), 1);
        assert_eq!(fs::read(&file).unwrap(), b"not a database");
        next.retire().unwrap();
    }
    #[test]
    fn empty_journal_and_other_sessions_are_not_confused() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        // Died before opening the database.
        drop(begin(&mut session, &nonce("empty")).unwrap());
        let (dead, notices) = begin(&mut session, &nonce("dead")).unwrap();
        assert!(notices.is_empty());
        assert_eq!(journals(&path), 1);
        settle("chat", &dead);
        drop(dead);
        // Another conversation now occupies the same filename.
        fs::remove_file(&path).unwrap();
        let mut replaced = Session::create(&path, "/work", "other").unwrap();
        let (next, notices) = begin(&mut replaced, &nonce("next")).unwrap();
        assert!(notices.is_empty() && texts(&path).is_empty());
        next.retire().unwrap();
        assert_eq!(journals(&path), 1);
    }
    #[test]
    fn inaccessible_journal_is_reported_and_does_not_block() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
        let dir = dead.path().to_owned();
        drop(dead);
        let mode = |m| fs::set_permissions(&dir, fs::Permissions::from_mode(m)).unwrap();
        mode(0o000);
        let result = begin(&mut session, &nonce("next"));
        mode(0o700);
        let (next, notices) = result.unwrap();
        assert_eq!(notices.len(), 1);
        next.retire().unwrap();
    }
    #[test]
    fn copies_beside_the_chat_are_named_and_never_removed() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let id = nonce("copy");
        let at = |name: String| root.path().join(name);
        let copies = [
            at(format!("chat.jsonl.staged-{id}")),
            at(format!("chat.jsonl.staged-{}", nonce("folder"))),
            at(format!("chat.jsonl.staged-{}", nonce("link"))),
            at("chat.jsonl.staged-backup".into()),
        ];
        fs::write(&copies[0], "abandoned").unwrap();
        fs::create_dir(&copies[1]).unwrap();
        std::os::unix::fs::symlink("chat.jsonl", &copies[2]).unwrap();
        fs::write(&copies[3], "mine").unwrap();
        // Another chat's copy is not this chat's to report.
        fs::write(at(format!("other.jsonl.staged-{id}")), "theirs").unwrap();
        let before = tree(root.path());
        for label in ["one", "two"] {
            let (journal, notices) = begin(&mut session, &nonce(label)).unwrap();
            journal.retire().unwrap();
            assert_eq!(notices.len(), copies.len(), "{notices:?}");
            for copy in &copies {
                assert_eq!(naming(&notices, copy), 1, "{copy:?}: {notices:?}");
            }
        }
        assert_eq!(tree(root.path()), before);
    }
    /// A journal folder name this program could have generated for "chat".
    fn named(root: &Path, suffix: &str) -> PathBuf {
        let owner = policy::fingerprint(&json!("chat"));
        root.join(format!("chat.jsonl.native-{}-{suffix}", &owner[..12]))
    }
    #[test]
    fn anything_else_at_a_recovery_name_is_named_and_never_touched() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let id = nonce("x");
        let mut placed = vec![];
        for suffix in [
            "my-notes".into(),
            id[1..].to_owned(),
            format!("{id}0"),
            id.replace('0', "F"),
            format!("{id}.retired"),
        ] {
            let dir = named(root.path(), &suffix);
            fs::create_dir(&dir).unwrap();
            fs::write(dir.join("notes.txt"), "mine").unwrap();
            let empty = named(root.path(), &format!("{suffix}-empty"));
            fs::create_dir(&empty).unwrap();
            placed.extend([dir, empty]);
        }
        let file = named(root.path(), &nonce("file"));
        fs::write(&file, "mine").unwrap();
        let link = named(root.path(), &nonce("link"));
        std::os::unix::fs::symlink(&placed[0], &link).unwrap();
        placed.extend([file, link]);
        let before = tree(root.path());
        for label in ["one", "two"] {
            let (journal, notices) = begin(&mut session, &nonce(label)).unwrap();
            journal.retire().unwrap();
            assert_eq!(notices.len(), placed.len(), "{notices:?}");
            for path in &placed {
                assert_eq!(naming(&notices, path), 1, "{path:?}: {notices:?}");
            }
        }
        assert_eq!(tree(root.path()), before);
    }
    /// A folder at this chat's recovery name that holds a real, unsaved turn
    /// of this very chat. Only its owner record decides whether it is opened.
    #[test]
    fn a_folder_is_this_chats_own_only_by_its_owner_record() {
        let write = |dir: &Path, record: &Value| {
            fs::write(dir.join(OWNER), serde_json::to_vec(record).unwrap()).unwrap()
        };
        let with = |key: &'static str, value: Value| {
            move |dir: &Path, record: &Value| {
                let mut record = record.clone();
                record[key] = value.clone();
                write(dir, &record)
            }
        };
        type Fill<'a> = &'a dyn Fn(&Path, &Value);
        let cases: [(&str, Fill); 12] = [
            // What every earlier build left.
            ("no record", &|_, _| {}),
            ("another chat", &with("session", json!("other"))),
            ("another token", &with("token", json!(nonce("else")))),
            ("another program", &with("program", json!("notes"))),
            ("another format", &with("format", json!(2))),
            ("not a record", &|d, _| {
                fs::write(d.join(OWNER), "mine").unwrap()
            }),
            ("an empty file", &|d, _| {
                fs::write(d.join(OWNER), "").unwrap()
            }),
            ("a record in a list", &|d, r| write(d, &json!([r]))),
            ("a long record", &|d, r| {
                let mut text = serde_json::to_vec(r).unwrap();
                text.resize(LIMIT as usize + 1, b' ');
                fs::write(d.join(OWNER), text).unwrap()
            }),
            ("a link to a record", &|d, r| {
                let aside = d.with_file_name("aside.json");
                fs::write(&aside, serde_json::to_vec(r).unwrap()).unwrap();
                std::os::unix::fs::symlink(aside, d.join(OWNER)).unwrap();
            }),
            ("a folder at the record's name", &|d, _| {
                fs::create_dir(d.join(OWNER)).unwrap()
            }),
            ("a pipe at the record's name", &|d, _| {
                let name = d.join(OWNER).into_os_string().into_encoded_bytes();
                let name = std::ffi::CString::new(name).unwrap();
                // SAFETY: the name is a valid C string for the whole call.
                assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
            }),
        ];
        let prepared = |fill: Fill| {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("chat.jsonl");
            let session = Session::create(&path, "/work", "chat").unwrap();
            let token = nonce("other");
            let dir = named(root.path(), &token);
            fs::create_dir(&dir).unwrap();
            drop(settle_in("chat", &dir));
            let record = json!({"format":1,"program":"waing","version":"0.0.0",
                "session":"chat","token":token,"pid":1,"created":0});
            fill(&dir, &record);
            (root, path, session, dir)
        };
        for (label, fill) in cases {
            let (root, path, mut session, dir) = prepared(fill);
            let before = tree(root.path());
            for next in ["one", "two"] {
                let (journal, notices) = begin(&mut session, &nonce(next)).unwrap();
                journal.retire().unwrap();
                assert_eq!(notices.len(), 1, "{label}: {notices:?}");
                assert_eq!(naming(&notices, &dir), 1, "{label}: {notices:?}");
            }
            assert_eq!(tree(root.path()), before, "{label}");
            assert!(texts(&path).is_empty(), "{label}");
        }
        // The same folder with the record this chat would have written.
        let (_root, path, mut session, dir) = prepared(&write);
        let (journal, notices) = begin(&mut session, &nonce("one")).unwrap();
        journal.retire().unwrap();
        assert!(notices.is_empty(), "{notices:?}");
        assert_eq!(texts(&path), ["hello", "hello"]);
        assert!(!dir.exists());
    }
    /// A chat whose owner died inside the provider call of operation "op",
    /// and the folder it left.
    fn cut_in_dispatch() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        Session::create(&path, "/work", "chat").unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "recovery::tests::turn_cut_at_intent_or_dispatch_is_never_run_again",
            ])
            .env_clear()
            .env(CUT, format!("dispatch={}", path.display()))
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(73));
        let dead = named(root.path(), &nonce("dead"));
        assert!(dead.is_dir());
        (root, path, dead)
    }
    /// The checkpoint a journal folder holds, read from a copy of the folder.
    fn checkpoint(journal: &Path) -> Value {
        let aside = tempfile::tempdir().unwrap();
        let copy = aside.path().join("copy");
        copy_journal(journal, &copy);
        let db = rusqlite::Connection::open(copy.join(DATABASE)).unwrap();
        let bytes: Vec<u8> = db
            .query_row("SELECT payload FROM checkpoint", [], |row| row.get(0))
            .unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }
    fn rows(path: &Path, kind: &str) -> Vec<Value> {
        let session = Session::read(path).unwrap();
        let of_kind = session.entries.iter().filter(|e| e["customType"] == kind);
        of_kind.cloned().collect()
    }
    /// 26.01, ambiguity requires reconciliation. A turn that was dispatched
    /// when its owner died may have had an effect. Its record (the attempt,
    /// its digest, its pin and its receipt) stays where it can be looked up,
    /// through any number of restarts, and the engine never runs it again.
    #[test]
    fn an_unresolved_turn_keeps_its_pin_and_refuses_replay_across_restarts() {
        let (_root, path, dead) = cut_in_dispatch();
        let op = OperationId::new("op").unwrap();
        for restart in ["one", "two"] {
            let mut session = Session::open(&path).unwrap();
            let (journal, notices) = begin(&mut session, &nonce(restart)).unwrap();
            journal.retire().unwrap();
            assert_eq!(naming(&notices, &dead), 1, "{restart}: {notices:?}");
            // An export of the chat does not resolve it either.
            let out = dead.with_file_name(format!("{restart}.jsonl"));
            let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
            assert_eq!(exit.code, 0, "{restart}: {}", exit.stderr);
            assert!(
                exit.stderr.contains(&format!("{dead:?}")),
                "{restart}: {}",
                exit.stderr
            );
            let saved = checkpoint(&dead);
            let timeline = &saved["sessions"][0][1];
            assert_eq!(saved["version"], 2, "{restart}: unresolved work is pinned");
            assert_eq!(
                timeline["manifests"]["op"]["engine"], "waing-engine",
                "{restart}"
            );
            let attempt = &timeline["operations"]["op"];
            assert_eq!(attempt["state"], "Uncertain", "{restart}");
            assert_eq!(attempt["receipt"]["operation"], "op", "{restart}");
            assert_eq!(
                attempt["digest"].as_array().map(Vec::len),
                Some(32),
                "{restart}"
            );
            // Claimed as an opening claims it, the engine refuses to run the
            // turn again and asks no model.
            let found = beside(&session, None).unwrap();
            let [held] = &found.orphans[..] else {
                panic!("{restart}: not this chat's own: {:?}", found.foreign)
            };
            let sdk = Sdk::persistent(held.path(), config()).unwrap();
            let handle = sdk
                .local_session(SessionSpec::Resume(key("chat").unwrap()))
                .unwrap();
            let model = Recording::default();
            let tools = policy::LocalTools::new(
                held.path(),
                policy::Policy::new(policy::Mode::Enforce, []),
            )
            .unwrap();
            let again = handle.run(&Driver::new(&model, &tools), prompt("op"));
            assert!(again.is_err(), "{restart}");
            assert!(model.0.lock().unwrap().is_empty(), "{restart}");
            let looked = handle.automation_handle().lookup(op.clone());
            assert_eq!(looked, Ok(OperationState::Uncertain), "{restart}");
        }
        assert_eq!(rows(&path, "native_interrupted_turn").len(), 1);
        assert!(texts(&path).is_empty());
    }
    /// 26.01, explicit resolution and drain. Only a person's word resolves a
    /// turn that may have had an effect. It is recorded in the journal and in
    /// the chat, and only then does the folder go.
    #[test]
    fn resolving_an_interrupted_turn_records_it_and_drains_the_folder() {
        const NOTE: &str = "checked, nothing was sent";
        let (_root, path, dead) = cut_in_dispatch();
        // Something at the name the removal needs keeps the folder for a look.
        let mut taken = dead.clone().into_os_string();
        taken.push(RETIRED);
        fs::create_dir(&taken).unwrap();
        let Resolution {
            resolved,
            notices,
            waiting,
        } = resolve(&path, NOTE).unwrap();
        assert_eq!(resolved, 1, "{notices:?}");
        assert!(!waiting);
        assert_eq!(naming(&notices, &dead), 1, "{notices:?}");
        let saved = checkpoint(&dead);
        assert_eq!(saved["version"], 1, "nothing is pinned any more");
        let state = saved["sessions"][0][1]["operations"]["op"]["state"].to_string();
        assert!(
            state.contains("Terminal") && state.contains(NOTE),
            "{state}"
        );
        // The chat says once that the turn was cut off and once that it was resolved.
        assert_eq!(rows(&path, "native_interrupted_turn").len(), 1);
        let said = rows(&path, "native_interrupted_turn_resolved");
        assert_eq!(said.len(), 1, "{said:?}");
        assert_eq!(said[0]["data"]["operation"], "op");
        assert_eq!(said[0]["data"]["note"], NOTE);
        // With the way clear, the next opening removes the folder and has
        // nothing to say.
        fs::remove_dir(&taken).unwrap();
        let mut session = Session::open(&path).unwrap();
        let (journal, notices) = begin(&mut session, &nonce("next")).unwrap();
        journal.retire().unwrap();
        assert!(notices.is_empty(), "{notices:?}");
        assert_eq!(journals(&path), 0);
        // Nothing is left to resolve, and asking changes nothing.
        let before = tree(path.parent().unwrap());
        assert_eq!(resolve(&path, "again").unwrap(), Resolution::default());
        assert_eq!(tree(path.parent().unwrap()), before);
        assert_eq!(rows(&path, "native_interrupted_turn_resolved").len(), 1);
        assert!(texts(&path).is_empty());
    }
    /// R1A-13. A folder that a running owner holds, or one that cannot be
    /// read, may hold a turn that waits. The call resolves nothing there and
    /// says so; when the folder is free again the same call resolves the turn.
    #[test]
    fn a_folder_in_use_or_unreadable_is_reported_as_still_waiting() {
        let (_root, path, dead) = cut_in_dispatch();
        let owner = File::open(dead.join(OWNER)).unwrap();
        owner.lock().unwrap();
        let held = resolve(&path, "look").unwrap();
        assert_eq!((held.resolved, held.waiting), (0, true), "{held:?}");
        drop(owner);
        // Something that is not a file where the journal's database is.
        let aside = dead.join("aside");
        fs::rename(dead.join(DATABASE), &aside).unwrap();
        fs::create_dir(dead.join(DATABASE)).unwrap();
        let unread = resolve(&path, "look").unwrap();
        assert_eq!((unread.resolved, unread.waiting), (0, true), "{unread:?}");
        fs::remove_dir(dead.join(DATABASE)).unwrap();
        fs::rename(&aside, dead.join(DATABASE)).unwrap();
        let done = resolve(&path, "look").unwrap();
        assert_eq!((done.resolved, done.waiting), (1, false), "{done:?}");
    }
    /// The rule at the end of a run: its folder goes only when every turn it
    /// admitted has settled.
    /// The notice gives a command to paste. Whatever is in the chat's path,
    /// a shell must take it as that path and nothing else.
    #[test]
    fn the_printed_command_is_taken_literally_by_a_shell() {
        let chat = Path::new("/tmp/it's $(exit 9) `x` \"q\" \\/chat.jsonl");
        let line = command(chat);
        let words = line.strip_prefix("waing ").unwrap();
        let out = Command::new("/bin/sh")
            .arg("-c")
            .arg(format!("printf '%s\\n' {words}"))
            .output()
            .unwrap();
        assert!(out.status.success(), "{line}: {out:?}");
        assert_eq!(
            String::from_utf8(out.stdout).unwrap(),
            format!("--resolve-interrupted\n{}\n", chat.display()),
            "{line}"
        );
    }
    #[test]
    fn a_run_is_settled_only_when_every_turn_it_admitted_is() {
        let root = tempfile::tempdir().unwrap();
        let (handle, _) = settle_in("chat", root.path());
        assert_eq!(settled(handle.automation_handle()), Ok(true));
        let (_root, _path, dead) = cut_in_dispatch();
        let sdk = Sdk::persistent(&dead, config()).unwrap();
        let handle = sdk
            .local_session(SessionSpec::Resume(key("chat").unwrap()))
            .unwrap();
        assert_eq!(settled(handle.automation_handle()), Ok(false));
    }
    /// J1. Things at a recovery name with no owner record: a database with
    /// unsaved work in its write-ahead log, and a database that holds only
    /// settings in its header. Neither is opened: every byte beside the chat,
    /// side files included, and the chat itself are as they were.
    #[test]
    fn ownerless_metadata_and_hot_databases_are_preserved_byte_for_byte() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let hot = named(root.path(), &nonce("hot"));
        fs::create_dir(&hot).unwrap();
        let aside = tempfile::tempdir().unwrap();
        let source = aside.path().join("x.sqlite3");
        let db = rusqlite::Connection::open(&source).unwrap();
        let mode: String = db
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        db.execute_batch(
            "PRAGMA wal_autocheckpoint=0; CREATE TABLE notes(body TEXT); \
             INSERT INTO notes VALUES('mine');",
        )
        .unwrap();
        // Copied while open, so the log holds the only copy of the row.
        for suffix in ["", "-wal", "-shm"] {
            let mut from = source.clone().into_os_string();
            from.push(suffix);
            fs::copy(from, hot.join(format!("{DATABASE}{suffix}"))).unwrap();
        }
        drop(db);
        assert!(fs::metadata(hot.join("sdk.sqlite3-wal")).unwrap().len() > 0);
        let bare = named(root.path(), &nonce("bare"));
        fs::create_dir(&bare).unwrap();
        let db = rusqlite::Connection::open(bare.join(DATABASE)).unwrap();
        db.execute_batch("PRAGMA application_id=7; PRAGMA user_version=3;")
            .unwrap();
        drop(db);
        let before = tree(root.path());
        for label in ["one", "two"] {
            let (journal, notices) = begin(&mut session, &nonce(label)).unwrap();
            journal.retire().unwrap();
            assert_eq!(notices.len(), 2, "{notices:?}");
            for folder in [&hot, &bare] {
                assert_eq!(naming(&notices, folder), 1, "{notices:?}");
            }
            assert_eq!(tree(root.path()), before, "{label}");
        }
        let out = aside.path().join("copy.jsonl");
        let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
        assert_eq!(exit.code, 0, "{}", exit.stderr);
        assert_eq!(tree(root.path()), before, "export");
    }
    #[test]
    fn everything_in_the_apps_own_folder_goes_with_it() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("own")).unwrap();
        settle("chat", &journal);
        let dir = journal.path().to_owned();
        // A file a desktop leaves behind, and a link to something elsewhere.
        fs::write(dir.join(".DS_Store"), "desktop").unwrap();
        let outside = root.path().join("outside.txt");
        fs::write(&outside, "mine").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
        journal.retire().unwrap();
        assert_eq!(journals(&path), 0);
        assert_eq!(fs::read(&outside).unwrap(), b"mine");
    }
    #[test]
    fn a_folder_inside_stops_the_removal_before_anything_changes() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("own")).unwrap();
        settle("chat", &journal);
        let dir = journal.path().to_owned();
        fs::create_dir(dir.join("more")).unwrap();
        fs::write(dir.join("more/notes.txt"), "mine").unwrap();
        let before = tree(root.path());
        assert!(journal.retire().is_err());
        assert_eq!(tree(root.path()), before);
        // The next opening saves the turn once, and keeps and names the folder.
        for label in ["one", "two"] {
            let (next, notices) = begin(&mut session, &nonce(label)).unwrap();
            next.retire().unwrap();
            assert_eq!(notices.len(), 1, "{notices:?}");
            assert_eq!(naming(&notices, &dir), 1, "{notices:?}");
            assert!(notices[0].contains("could not be removed"), "{notices:?}");
            assert_eq!(texts(&path), ["hello", "hello"]);
            assert_eq!(fs::read(dir.join("more/notes.txt")).unwrap(), b"mine");
        }
    }
    /// Another opening of the chat sorts its folders under the chat's lock.
    /// It never sees a removal half done: the last step waits for that lock.
    #[test]
    fn the_end_of_a_removal_is_one_step_for_another_opening() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        Session::create(&path, "/work", "chat").unwrap();
        assert_eq!(cut_short(&path, "renamed").code(), Some(72));
        let session = Session::open(&path).unwrap();
        let mut found = beside(&session, None).unwrap();
        let dead = found.orphans.pop().unwrap();
        assert!(dead.retired && found.orphans.is_empty() && found.foreign.is_empty());
        // While this process holds it, another opening leaves it alone.
        let other = beside(&session, None).unwrap();
        assert!(other.orphans.is_empty() && other.foreign.is_empty());
        let record = dead.path().join(OWNER);
        let guard = sessions::guard(&path).unwrap();
        std::thread::scope(|scope| {
            let removal = scope.spawn(move || dead.retire());
            std::thread::sleep(std::time::Duration::from_millis(300));
            let waited = record.exists();
            drop(guard);
            removal.join().unwrap().unwrap();
            assert!(waited, "the owner record went while the chat was locked");
        });
        assert_eq!(journals(&path), 0);
    }
    #[test]
    fn removal_never_renames_onto_something_that_is_there() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("own")).unwrap();
        settle("chat", &journal);
        let mut taken = journal.path().to_owned().into_os_string();
        taken.push(RETIRED);
        fs::create_dir(&taken).unwrap();
        let before = tree(root.path());
        assert!(journal.retire().is_err());
        assert_eq!(tree(root.path()), before);
    }
    #[test]
    fn a_folder_swapped_after_it_was_claimed_is_never_opened() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
        let dir = dead.path().to_owned();
        drop(dead);
        let found = beside(&session, None).unwrap();
        assert_eq!(found.orphans.len(), 1);
        // Someone moves the claimed folder away and puts another at its name,
        // holding a turn that was never this chat's.
        fs::rename(&dir, root.path().join("moved")).unwrap();
        fs::create_dir(&dir).unwrap();
        drop(settle_in("chat", &dir));
        let before = tree(root.path());
        let Reclaimed {
            notices, complete, ..
        } = reclaim(&mut session, found, None);
        assert!(!complete);
        assert_eq!(naming(&notices, &dir), 1, "{notices:?}");
        assert_eq!(tree(root.path()), before);
        assert!(texts(&path).is_empty());
    }
    /// A save that dies while it writes its copy of the chat leaves that copy
    /// inside the recovery folder, where it goes with the folder. Nothing is
    /// left beside the chat.
    #[test]
    fn a_save_cut_short_leaves_its_copy_inside_the_folder() {
        use std::os::unix::process::{CommandExt, ExitStatusExt};
        // No file may grow past this in the dying process. The chat is longer,
        // so the process is killed while it copies the chat. A journal is far
        // shorter.
        const GROWTH: usize = 128 * 1024;
        const NAME: &str = "recovery::tests::a_save_cut_short_leaves_its_copy_inside_the_folder";
        // The kernel sends the limit's signal to a thread that does not block
        // it, and gives the thread that wrote an error. On another thread the
        // kill would come after the writer had removed its copy. So the child
        // starts with the signal blocked in every thread, and only the thread
        // that saves takes it: it dies inside its write.
        fn only_here(how: libc::c_int) -> libc::c_int {
            // SAFETY: the calls only read and fill the set on this stack.
            unsafe {
                let mut set: libc::sigset_t = std::mem::zeroed();
                libc::sigemptyset(&mut set);
                libc::sigaddset(&mut set, libc::SIGXFSZ);
                libc::pthread_sigmask(how, &set, std::ptr::null_mut())
            }
        }
        if let Some(value) = std::env::var_os(CUT) {
            let value = value.into_string().unwrap();
            let (when, path) = value.split_once('=').unwrap();
            let limit = || {
                let limit = libc::rlimit {
                    rlim_cur: GROWTH as libc::rlim_t,
                    rlim_max: GROWTH as libc::rlim_t,
                };
                // SAFETY: the call only reads the value it is given.
                assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
                assert_eq!(only_here(libc::SIG_UNBLOCK), 0);
            };
            let mut session = Session::open(Path::new(path)).unwrap();
            match when {
                // Settle a turn and die before saving it.
                "settle" => {
                    let (journal, _) = begin(&mut session, &nonce("dead")).unwrap();
                    settle("chat", &journal);
                    std::process::exit(71);
                }
                // Settle a turn and die while saving it.
                "flush" => {
                    let (journal, _) = begin(&mut session, &nonce("dead")).unwrap();
                    let (sdk, op) = settle("chat", &journal);
                    limit();
                    let _ = flush(&mut session, sdk.automation_handle(), &mut vec![op]);
                }
                // Die while saving the turn a dead owner settled.
                _ => {
                    limit();
                    let _ = begin(&mut session, &nonce("next"));
                }
            }
            std::process::exit(70);
        }
        let child = |when: &str, path: &Path| {
            let mut child = Command::new(std::env::current_exe().unwrap());
            child
                .args(["--exact", NAME])
                .env_clear()
                .env(CUT, format!("{when}={}", path.display()))
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            // SAFETY: the closure makes one system call and allocates nothing.
            unsafe {
                child.pre_exec(move || match only_here(libc::SIG_BLOCK) {
                    0 => Ok(()),
                    error => Err(io::Error::from_raw_os_error(error)),
                });
            }
            child.status().unwrap()
        };
        let sizes = |dir: &Path| -> Vec<(String, u64)> {
            fs::read_dir(dir)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    let name = e.file_name().to_string_lossy().into_owned();
                    (name, e.metadata().unwrap().len())
                })
                .collect()
        };
        let copies = |dir: &Path| {
            sizes(dir)
                .iter()
                .filter(|(name, _)| name.starts_with("chat.jsonl.staged-"))
                .count()
        };
        for recovering in [false, true] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("chat.jsonl");
            let mut session = Session::create(&path, "/work", "chat").unwrap();
            let long: Message = serde_json::from_value(json!({"role":"user",
                "content":[{"type":"text","text":"x".repeat(2 * GROWTH)}]}))
            .unwrap();
            session.append(&long).unwrap();
            drop(session);
            let dead = named(root.path(), &nonce("dead"));
            let died = if recovering {
                assert_eq!(child("settle", &path).code(), Some(71));
                child("recover", &path)
            } else {
                child("flush", &path)
            };
            assert_eq!(died.signal(), Some(libc::SIGXFSZ), "{recovering}: {died:?}");
            assert_eq!(
                (copies(root.path()), copies(&dead)),
                (0, 1),
                "{recovering}: {:?}",
                sizes(&dead)
            );
            let mut session = Session::open(&path).unwrap();
            let (journal, notices) = begin(&mut session, &nonce("last")).unwrap();
            journal.retire().unwrap();
            assert!(notices.is_empty(), "{recovering}: {notices:?}");
            assert_eq!(texts(&path)[1..], ["hello", "hello"], "{recovering}");
            assert_eq!(journals(&path), 0, "{recovering}");
            assert_eq!(copies(root.path()), 0, "{recovering}");
        }
    }
    /// Run the owner in `a_creation_or_removal_cut_short_never_loses_or_repeats_a_turn`
    /// and let it die at `step`.
    fn cut_short(path: &Path, step: &str) -> std::process::ExitStatus {
        Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "recovery::tests::a_creation_or_removal_cut_short_never_loses_or_repeats_a_turn",
            ])
            .env_clear()
            .env(CUT, path)
            .env(FOLDER_CUT, step)
            .status()
            .unwrap()
    }
    /// Death at each step of making or removing a recovery folder. The next
    /// opening finishes the removal, or names a folder that has no owner
    /// record and keeps it. A saved turn is in the chat exactly once.
    #[test]
    fn a_creation_or_removal_cut_short_never_loses_or_repeats_a_turn() {
        if let Some(path) = std::env::var_os(CUT) {
            let mut session = Session::open(Path::new(&path)).unwrap();
            let (journal, _) = begin(&mut session, &nonce("dead")).unwrap();
            let (sdk, op) = settle("chat", &journal);
            flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
            drop(sdk);
            let _ = journal.retire();
            std::process::exit(70);
        }
        for step in ["unnamed", "renamed", "emptying", "ownerless"] {
            let root = tempfile::tempdir().unwrap();
            let path = root.path().join("chat.jsonl");
            Session::create(&path, "/work", "chat").unwrap();
            assert_eq!(cut_short(&path, step).code(), Some(72), "{step}");
            let left: Vec<PathBuf> = fs::read_dir(root.path())
                .unwrap()
                .map(|e| e.unwrap().path())
                .filter(|p| p.is_dir())
                .collect();
            let [left] = &left[..] else {
                panic!("{step}: one folder expected, got {left:?}")
            };
            let retired = left.to_string_lossy().ends_with(RETIRED);
            assert_eq!(retired, step != "unnamed", "{step}: {left:?}");
            let before = tree(left);
            let mut session = Session::open(&path).unwrap();
            let (journal, notices) = begin(&mut session, &nonce("next")).unwrap();
            journal.retire().unwrap();
            match step {
                // Between two system calls the folder has no owner record.
                "unnamed" | "ownerless" => {
                    assert_eq!(notices.len(), 1, "{step}: {notices:?}");
                    assert_eq!(naming(&notices, left), 1, "{step}: {notices:?}");
                    assert_eq!(tree(left), before, "{step}");
                }
                _ => {
                    assert!(notices.is_empty(), "{step}: {notices:?}");
                    assert_eq!(journals(&path), 0, "{step}");
                }
            }
            let saved: &[&str] = if step == "unnamed" {
                &[]
            } else {
                &["hello", "hello"]
            };
            assert_eq!(texts(&path), saved, "{step}");
        }
    }
    #[test]
    fn finishing_never_removes_a_folder_that_replaced_the_locked_one() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("own")).unwrap();
        settle("chat", &journal);
        // Someone moves the locked folder away and puts a lookalike at its name.
        fs::rename(journal.path(), root.path().join("moved")).unwrap();
        fs::create_dir(journal.path()).unwrap();
        let sdk = Sdk::persistent(journal.path(), config()).unwrap();
        sdk.local_session(SessionSpec::Create(key("chat").unwrap()))
            .unwrap();
        drop(sdk);
        let before = tree(root.path());
        assert!(journal.retire().is_err());
        assert_eq!(tree(root.path()), before);
    }
    /// Prose and code that the public trace projection masks.
    const SPOKEN: &str = "def login(password: str):\n    token = abc\n\n```python\nclass Model:\n    def __init__(self, max_tokens):\n        self.max_tokens = max_tokens\n```\n";
    /// Answers with a fixed reply and keeps every history it was given.
    #[derive(Default)]
    struct Recording(std::sync::Mutex<Vec<Vec<Message>>>);
    impl waing_host::runtime::Model for Recording {
        fn respond(
            &self,
            history: &[Message],
            _: &std::sync::atomic::AtomicBool,
            _: &mut dyn FnMut(&str),
        ) -> waing_host::r#loop::Response {
            self.0.lock().unwrap().push(history.to_vec());
            waing_host::r#loop::Response {
                message: serde_json::from_value(
                    json!({"role":"assistant","content":[{"type":"text","text":"ok"}],"stop_reason":"stop"}),
                )
                .unwrap(),
                events: vec!["start", "text_start", "text_delta", "text_end", "done"],
            }
        }
    }
    /// Run each prompt through `model` in one owner of the journal.
    fn run_all(
        journal: &Journal,
        model: &dyn waing_host::runtime::Model,
        history: Vec<Message>,
        turns: &[(&str, &str)],
    ) -> (waing_host::Session, Vec<OperationId>) {
        let sdk = Sdk::persistent(journal.path(), config()).unwrap();
        let handle = sdk
            .local_session(SessionSpec::Create(key("chat").unwrap()))
            .unwrap();
        let tools = policy::LocalTools::new(
            journal.path(),
            policy::Policy::new(policy::Mode::Enforce, []),
        )
        .unwrap();
        let mut driver = Driver::new(model, &tools);
        driver.history = history;
        let mut done = vec![];
        for (text, op) in turns {
            let receipt = handle
                .run(
                    &driver,
                    TurnRequest {
                        operation: OperationId::new(op).unwrap(),
                        turn: Turn::Prompt {
                            text: (*text).into(),
                            images: vec![],
                        },
                    },
                )
                .unwrap();
            done.push(receipt.operation);
        }
        (handle, done)
    }
    fn run(
        journal: &Journal,
        model: &dyn waing_host::runtime::Model,
        history: Vec<Message>,
        text: &str,
        op: &str,
    ) -> (waing_host::Session, OperationId) {
        let (handle, mut done) = run_all(journal, model, history, &[(text, op)]);
        (handle, done.remove(0))
    }
    /// The saved chat, and what the model is sent when the chat continues.
    fn continued(path: &Path) -> Vec<Message> {
        let mut session = Session::open(path).unwrap();
        let (journal, _) = begin(&mut session, &nonce("continue")).unwrap();
        let model = Recording::default();
        let history = session.history().unwrap();
        let (sdk, op) = run(&journal, &model, history, "next", "next");
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        let sent = model.0.lock().unwrap();
        assert_eq!(sent.len(), 1);
        sent[0].clone()
    }
    fn assert_spoken(path: &Path) {
        assert_eq!(texts(path), [SPOKEN, SPOKEN]);
        let raw = fs::read_to_string(path).unwrap();
        let encoded = serde_json::to_string(SPOKEN).unwrap();
        assert_eq!(raw.matches(&encoded[1..encoded.len() - 1]).count(), 2);
        assert!(!raw.contains("[REDACTED]"));
        let sent: Vec<String> = continued(path).iter().map(Message::text).collect();
        assert_eq!(sent, [SPOKEN, SPOKEN, "next"]);
    }
    #[test]
    fn finished_turn_is_saved_and_sent_again_byte_for_byte() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("own")).unwrap();
        let (sdk, op) = run(&journal, &LocalModel, vec![], SPOKEN, "op");
        // The record and its event hold what was said, exactly (WP-R1).
        let OperationState::Terminal { result, .. } =
            sdk.automation_handle().lookup(op.clone()).unwrap()
        else {
            panic!("not settled")
        };
        assert!(!result.contains("[REDACTED]"), "{result}");
        let trace: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(trace["transcript"][0]["content"], SPOKEN);
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        drop(session);
        assert_spoken(&path);
    }
    #[test]
    fn recovered_turn_is_saved_byte_for_byte() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
        // The owner settles a turn and dies before saving it.
        drop(run(&dead, &LocalModel, vec![], SPOKEN, "op"));
        drop(dead);
        let (next, notices) = begin(&mut session, &nonce("next")).unwrap();
        assert!(notices.is_empty(), "{notices:?}");
        next.retire().unwrap();
        drop(session);
        assert_spoken(&path);
    }
    #[test]
    fn export_includes_turns_waiting_in_recovery_in_order_once() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("first")).unwrap();
        let (sdk, op) = run(&journal, &LocalModel, vec![], "alpha", "one");
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        // The next owner settles two turns and dies before saving them.
        let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
        let history = session.history().unwrap();
        let turns = [("bravo", "two"), ("charlie", "three")];
        drop(run_all(&dead, &LocalModel, history, &turns));
        drop(dead);
        drop(session);
        let all = ["alpha", "alpha", "bravo", "bravo", "charlie", "charlie"];
        for copy in ["first.jsonl", "second.jsonl"] {
            let out = root.path().join(copy);
            let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
            assert_eq!(exit.code, 0, "{}", exit.stderr);
            assert_eq!(texts(&out), all, "{copy}");
        }
        assert_eq!(texts(&path), all);
        assert_eq!(journals(&path), 0);
    }
    #[test]
    fn export_of_a_chat_with_nothing_to_recover_only_reads() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("archive");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("first")).unwrap();
        let (sdk, op) = run(&journal, &LocalModel, vec![], "alpha", "one");
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        drop(session);
        // A reader makes no lock file.
        fs::remove_file(folder.join("chat.jsonl.lock")).unwrap();
        // A copy an interrupted save left is not an export's business.
        fs::write(folder.join("chat.jsonl.staged-backup"), "mine").unwrap();
        let before = tree(&folder);
        for mode in [0o700, 0o500] {
            fs::set_permissions(&folder, fs::Permissions::from_mode(mode)).unwrap();
            let out = root.path().join(format!("copy-{mode:o}.jsonl"));
            let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!((exit.code, exit.stderr.as_str()), (0, ""), "{mode:o}");
            assert_eq!(texts(&out), ["alpha", "alpha"], "{mode:o}");
            assert_eq!(tree(&folder), before, "{mode:o}");
        }
    }
    #[test]
    fn export_of_a_chat_with_a_torn_last_line_mends_it_as_opening_does() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("first")).unwrap();
        let (sdk, op) = run(&journal, &LocalModel, vec![], "alpha", "one");
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        drop(session);
        // A writer died in the middle of a line.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(b"{\"type\":\"mess").unwrap();
        drop(file);
        let out = root.path().join("copy.jsonl");
        let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
        assert_eq!(exit.code, 0, "{}", exit.stderr);
        assert_eq!(texts(&out), ["alpha", "alpha"]);
    }
    #[test]
    fn export_from_a_folder_that_cannot_be_listed_only_reads_and_says_so() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads this process's user ID.
        if unsafe { libc::geteuid() } == 0 {
            return; // Folder modes do not restrict root.
        }
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("archive");
        fs::create_dir(&folder).unwrap();
        let path = folder.join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("first")).unwrap();
        let (sdk, op) = run(&journal, &LocalModel, vec![], "alpha", "one");
        flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        drop(session);
        fs::remove_file(folder.join("chat.jsonl.lock")).unwrap();
        let before = tree(&folder);
        // Files in it can be opened and created, but it cannot be listed.
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o300)).unwrap();
        let out = root.path().join("copy.jsonl");
        let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(exit.code, 0, "{}", exit.stderr);
        assert!(
            exit.stderr.contains("could not be checked"),
            "{}",
            exit.stderr
        );
        assert_eq!(texts(&out), ["alpha", "alpha"]);
        assert_eq!(tree(&folder), before);
    }
    #[test]
    fn export_that_cannot_save_waiting_turns_says_so_and_keeps_them() {
        use std::os::unix::fs::PermissionsExt;
        // SAFETY: geteuid only reads this process's user ID.
        if unsafe { libc::geteuid() } == 0 {
            return; // Folder modes do not restrict root.
        }
        // With its lock file the chat can be opened, but not replaced. Without
        // it the chat cannot even be opened for writing.
        for lock in [true, false] {
            let root = tempfile::tempdir().unwrap();
            let folder = root.path().join("archive");
            fs::create_dir(&folder).unwrap();
            let path = folder.join("chat.jsonl");
            let mut session = Session::create(&path, "/work", "chat").unwrap();
            let (journal, _) = begin(&mut session, &nonce("first")).unwrap();
            let (sdk, op) = run(&journal, &LocalModel, vec![], "alpha", "one");
            flush(&mut session, sdk.automation_handle(), &mut vec![op]).unwrap();
            drop(sdk);
            journal.retire().unwrap();
            // The next owner settles a turn and dies before saving it.
            let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
            let history = session.history().unwrap();
            drop(run(&dead, &LocalModel, history, "bravo", "two"));
            let dir = dead.path().to_owned();
            drop(dead);
            drop(session);
            if !lock {
                fs::remove_file(folder.join("chat.jsonl.lock")).unwrap();
            }
            let before = tree(&folder);
            let chat = fs::read(&path).unwrap();
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o500)).unwrap();
            let out = root.path().join("copy.jsonl");
            let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
            fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
            assert_eq!(exit.code, 0, "{lock}: {}", exit.stderr);
            assert!(
                exit.stderr.contains("may be missing"),
                "{lock}: {}",
                exit.stderr
            );
            assert!(
                exit.stderr.contains(&format!("{dir:?}")),
                "{lock}: {}",
                exit.stderr
            );
            assert_eq!(texts(&out), ["alpha", "alpha"], "{lock}");
            assert_eq!(fs::read(&path).unwrap(), chat, "{lock}");
            if !lock {
                assert!(
                    exit.stderr.contains("could not be checked"),
                    "{}",
                    exit.stderr
                );
                assert_eq!(tree(&folder), before, "nothing was opened");
            }
            // Once the folder can be written, the waiting turn is exported.
            let later = root.path().join("later.jsonl");
            let exit = crate::launch::export(path.to_str().unwrap(), later.to_str());
            assert_eq!((exit.code, exit.stderr.as_str()), (0, ""), "{lock}");
            assert_eq!(
                texts(&later),
                ["alpha", "alpha", "bravo", "bravo"],
                "{lock}"
            );
            assert_eq!(journals(&path), 0, "{lock}");
        }
    }
    #[test]
    fn failed_export_still_warns_about_an_interrupted_turn() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (dead, _) = begin(&mut session, &nonce("dead")).unwrap();
        // Admitted and never settled: a tool may have had effects.
        let sdk = Sdk::persistent(dead.path(), config()).unwrap();
        let handle = sdk
            .local_session(SessionSpec::Create(key("chat").unwrap()))
            .unwrap();
        handle
            .automation_handle()
            .submit(TurnRequest {
                operation: OperationId::new("op").unwrap(),
                turn: Turn::Prompt {
                    text: "hello".into(),
                    images: vec![],
                },
            })
            .unwrap();
        drop(handle);
        drop(sdk);
        drop(dead);
        drop(session);
        // Exports never replace a file, so this one fails after recovery.
        let out = root.path().join("taken.jsonl");
        fs::write(&out, "mine").unwrap();
        let exit = crate::launch::export(path.to_str().unwrap(), out.to_str());
        assert_ne!(exit.code, 0);
        assert!(exit.stderr.contains("was interrupted"), "{}", exit.stderr);
        assert_eq!(fs::read(&out).unwrap(), b"mine");
    }
    #[test]
    fn a_turn_is_saved_as_it_was_said_from_its_one_record() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("chat.jsonl");
        let mut session = Session::create(&path, "/work", "chat").unwrap();
        let (journal, _) = begin(&mut session, &nonce("own")).unwrap();
        // Words that look sensitive but are not followed by a value stay as they are.
        let plain = "see the token docs; password rules apply";
        let turns = [(plain, "plain"), (SPOKEN, "masked")];
        let (sdk, mut ops) = run_all(&journal, &LocalModel, vec![], &turns);
        let handle = sdk.automation_handle();
        let OperationState::Terminal { result, .. } = handle.lookup(ops[1].clone()).unwrap() else {
            panic!("not settled")
        };
        assert!(!result.contains("[REDACTED]"), "{result}");
        flush(&mut session, handle, &mut ops).unwrap();
        drop(sdk);
        journal.retire().unwrap();
        assert_eq!(texts(&path), [plain, plain, SPOKEN, SPOKEN]);
    }
}
