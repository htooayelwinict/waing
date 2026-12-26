//! Upgrade of a profile written by a released Python version, and rollback.
//!
//! The native engine reads and writes the released formats in place (session
//! JSONL versions 1 to 3, artifact logs, `settings.json`), so an upgrade
//! converts nothing. It admits the profile to the native app: it checks that
//! this build understands every session, keeps a verified copy of the files a
//! chat changes (every session file and artifact log below `sessions/`, and
//! `settings.json`) and then records the upgrade. The original files are never
//! written by an upgrade. Rollback returns the profile to the previous reader:
//! it keeps what was written since the upgrade, after checking, row by row as
//! the readers read them, that every earlier row is still there unchanged and
//! only whole records were added. Nothing here replaces a person's file. A
//! rollback that puts the copy back byte for byte is not offered (K11-9: the
//! released app takes no lock for some of its writes, so a replacement beside
//! it can lose them); `plan` still shows what such a restore would drop.
//!
//! Not covered: the session catalog index (the released reader rebuilds it from
//! the files), operation and policy databases, artifact objects, the package
//! store, credential files (`auth.json`, `models.json`, never read or copied)
//! and sessions in a folder set by `WAING_CODING_AGENT_SESSION_DIR`.
//!
//! Inside the agent folder:
//!
//! ```text
//! .native-upgrade/      locked by every operation here; shared by a running app
//!   state.json          {"format":1,"tool":TOOL,"state":...,"id":...,"files":{path:{sha256,mode}}}
//!   staging/            the copy while it is written
//!   backup/             the verified copy, at the same relative paths
//! .native-upgrade-kept-<id>/    a completed Keep, never reused by upgrades
//!   state.json          receipt with the upgrade inventory, choice and report
//!   backup/             the verified copy for that upgrade
//! ```
//!
//! Every step is durable before the next: a kill leaves either the untouched
//! original (no state, or `staging`), a complete upgrade, or a rollback that
//! the next call finishes. A resumed rollback plans again from the files as
//! they are then, because the released app ignores the marker and may have
//! written in between. The rename commits the receipt: a rolling-back mark
//! in the active folder is pending; in a kept folder it is final. Busy while
//! reading groups can leave empty lock files, but no new rollback mark.
//!
//! One owner: an upgrade or rollback holds the upgrade folder for its whole
//! run, which keeps out every other one and every running native app. The
//! released app's files are read one group at a time under the locks that app
//! takes to write them: the lock beside a session file, then the lock beside
//! its artifact log. So the number of open files does not grow with the
//! profile (K11-8). `settings.json` has no lock in the released app.
use super::sessions::{self, Session};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ffi::{OsStr, OsString},
    fmt,
    fs::{self, File},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    time::{Duration, Instant},
};

const MARK: &str = ".native-upgrade";
const STATE: &str = "state.json";
const SETTINGS: &str = "settings.json";
const TOOL: &str = "waing-native-upgrade";
const FORMAT: u64 = 1;
/// The newest session format this build reads and writes.
const SESSION_FORMAT: u64 = 3;
/// How long to wait for another writer or another starting app.
const WAIT: Duration = Duration::from_secs(2);
/// How long one listing of the session files may take.
const LISTING: Duration = Duration::from_secs(30);

/// Why nothing was changed. The text is safe to show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// There is no profile folder.
    Missing,
    /// Written by a newer Waing than this build.
    Newer(String),
    /// A symbolic link, a name that is not text, or not a file of this layout.
    Foreign(String),
    /// Another tool, or a damaged marker, has started on this profile.
    PartlyUpgraded(String),
    /// The profile or one of its files belongs to another user.
    NotOwned(String),
    /// A file or the upgrade copy cannot be read as written.
    Damaged(String),
    /// Another Waing is using the profile.
    Busy,
    /// A native session journal still holds work (relative paths).
    ActiveWork(Vec<String>),
    /// The profile was never upgraded.
    NotUpgraded,
    /// A rollback was interrupted; run it again to finish it.
    RollbackUnfinished,
    /// The previous reader cannot be given these files as they are (relative
    /// paths). Restore the backup for files that existed before the upgrade;
    /// move new ones aside.
    CannotKeep(Vec<String>),
    /// A rollback that puts the saved copy back in place of the files is not
    /// offered: beside a running previous version it can lose what that
    /// version writes (K11-9). The copy is kept where it is.
    RestoreUnavailable,
    Io(String),
}
impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing => write!(f, "There is no Waing profile here."),
            Self::Newer(what) => write!(
                f,
                "{what} was written by a newer Waing. Use that version; nothing was changed."
            ),
            Self::Foreign(what) => write!(
                f,
                "{what} is a link, not named in text, or not part of a Waing profile; \
                 nothing was changed."
            ),
            Self::PartlyUpgraded(what) => write!(
                f,
                "This profile was partly changed by another tool ({what}); nothing was changed."
            ),
            Self::NotOwned(what) => {
                write!(f, "{what} belongs to another user; nothing was changed.")
            }
            Self::Damaged(what) => write!(f, "{what} cannot be read; nothing was changed."),
            Self::Busy => write!(
                f,
                "Another Waing is using this profile. Close it and try again."
            ),
            Self::ActiveWork(paths) => write!(
                f,
                "Unfinished native work is waiting in {}. Open each chat once with this \
                 version, then try again; nothing was changed.",
                paths.join(", ")
            ),
            Self::NotUpgraded => write!(f, "This profile was never upgraded; nothing to undo."),
            Self::RollbackUnfinished => write!(
                f,
                "A rollback of this profile was interrupted. Run the rollback again to finish it."
            ),
            Self::CannotKeep(paths) => write!(
                f,
                "The previous version cannot open {} as it is now. Restore the backup for files \
                 that existed before the upgrade, and move new ones aside; nothing was changed.",
                paths.join(", ")
            ),
            Self::RestoreUnavailable => write!(
                f,
                "This version does not put the saved copy back by itself. Roll back keeping \
                 what was written since; the copy from before the upgrade stays in the \
                 profile's {MARK} folder. Nothing was changed."
            ),
            Self::Io(error) => write!(f, "The profile could not be changed: {error}"),
        }
    }
}
impl std::error::Error for Refusal {}
fn io(e: impl fmt::Display) -> Refusal {
    Refusal::Io(e.to_string())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Never upgraded, or rolled back.
    Original,
    /// An upgrade was interrupted. The original is untouched; the next upgrade
    /// starts over.
    Staging,
    Upgraded,
    /// A rollback was interrupted. The next rollback finishes it.
    RollingBack,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Choice {
    /// Keep what was written since the upgrade, if the previous reader can open it.
    Keep,
    /// Refused. Only the plan can show what replacing files would drop.
    Restore,
}
/// A durable step, reported to an observer while the profile is held.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// The profile is held. Nothing is written yet.
    Locked,
    /// The locks of one group are held, and its files are about to be read.
    Group,
    /// Upgrade: the start is recorded.
    Staged,
    /// Upgrade: one more file is copied and checked.
    Copied,
    /// Upgrade: the complete copy is in place.
    Published,
    /// Upgrade: the upgrade is recorded. It is complete.
    Committed,
    /// Rollback: the plan is recorded.
    RollingBack,
    /// Rollback: the pre-upgrade bytes of the next file are written in the
    /// upgrade folder, not yet in place.
    Restoring,
    /// Rollback: one more file has its pre-upgrade bytes.
    Restored,
    /// Keep published the verified copy and receipt together.
    Retired,
    /// Rollback: the profile is back to the previous version.
    Finished,
}

/// One session as a reader lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionView {
    /// Relative to the agent folder.
    pub path: String,
    pub id: String,
    pub cwd: String,
    pub header: Value,
    pub entries: Vec<String>,
    pub leaf: Option<String>,
    /// The roles of the messages a resumed chat sends, in order.
    pub roles: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Package {
    pub path: String,
    pub scope: String,
    pub source: String,
    pub version: Option<String>,
}
/// What a profile holds: sessions, global settings and installed packages.
#[derive(Debug, Clone, PartialEq)]
pub struct Inventory {
    pub sessions: Vec<SessionView>,
    /// Paths relative to the agent directory, in the same order as the scan.
    pub unreadable_sessions: Vec<String>,
    pub settings: Value,
    pub packages: Vec<Package>,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upgraded {
    pub id: String,
    /// True when the profile was already upgraded and nothing was done.
    pub already: bool,
}
/// A file and the record ids involved. Settings files list no records.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub records: Vec<String>,
}
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Report {
    /// Relative to the agent folder. A Keep plan names the destination;
    /// a successful Keep leaves the verified copy there.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backup: Option<String>,
    /// Files changed since the upgrade that the rollback keeps, with the records added.
    pub kept: Vec<Change>,
    /// Files returned to their pre-upgrade bytes, with the records this drops.
    pub dropped: Vec<Change>,
    /// Files created since the upgrade. They are always kept.
    pub new: Vec<String>,
    /// Files deleted since the upgrade that stay deleted.
    pub removed: Vec<String>,
}
fn archive(mark: &Mark) -> String {
    // read_mark requires an id of exactly 32 lowercase hexadecimal digits.
    format!("{MARK}-kept-{}", mark.id)
}
/// Both ways back, before either is taken. An `Err` lists the files that way
/// cannot give the previous reader as they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Plan {
    pub keep: Result<Report, Vec<String>>,
    pub restore: Result<Report, Vec<String>>,
}
/// Held by a running native app. Upgrade and rollback refuse while one exists.
#[derive(Debug)]
pub struct Admission {
    _hold: File,
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    sha256: String,
    mode: u32,
}
#[derive(Serialize, Deserialize)]
struct Mark {
    format: u64,
    tool: String,
    state: String,
    id: String,
    #[serde(default)]
    files: BTreeMap<String, Saved>,
    #[serde(default)]
    choice: Option<Choice>,
    #[serde(default)]
    report: Option<Report>,
}

unsafe extern "C" {
    fn geteuid() -> u32;
}
fn me() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { geteuid() }
}
/// The path below the agent folder. Only called for paths this module found
/// below it with text names.
fn rel(agent: &Path, path: &Path) -> String {
    path.strip_prefix(agent)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}
fn sha(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn random() -> Result<String, Refusal> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(io)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
fn sync_dir(dir: &Path) -> Result<(), Refusal> {
    File::open(dir).and_then(|d| d.sync_all()).map_err(io)
}
/// One name in a folder, and what kind of thing it is.
struct Entry {
    name: OsString,
    path: PathBuf,
    kind: fs::FileType,
}
/// Everything in `dir`, read to the end and closed before any of it is used,
/// so that a walk has one folder open at a time however deep it goes
/// (WP9-19). A `DirEntry` would keep its folder open for as long as it lives.
///
/// Stops with `TimedOut` when `until` passes while the folder is read.
fn entries(dir: &Path, until: Instant) -> io::Result<Vec<Entry>> {
    fs::read_dir(dir)?
        .map(|entry| {
            if Instant::now() > until {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let entry = entry?;
            Ok(Entry {
                name: entry.file_name(),
                path: entry.path(),
                kind: entry.file_type()?,
            })
        })
        .collect()
}
fn missing(e: &io::Error) -> bool {
    e.kind() == io::ErrorKind::NotFound
}

/// What a protected file is, by its relative path.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Session,
    /// An artifact log: artifact rows, each with an id. The native store
    /// rewrites it whole when it adds one.
    Log,
    Settings,
}
fn kind(path: &str) -> Kind {
    if path == SETTINGS {
        Kind::Settings
    } else if path.ends_with(".artifacts.jsonl") {
        Kind::Log
    } else {
        Kind::Session
    }
}
/// A relative path this module may write: a JSONL file below `sessions/` or
/// the settings file, with no `..`, root or other special part.
fn valid_key(path: &str) -> bool {
    let p = Path::new(path);
    p.components().all(|c| matches!(c, Component::Normal(_)))
        && (path == SETTINGS || (path.starts_with("sessions/") && path.ends_with(".jsonl")))
}

/// The agent folder must be a real folder owned by this user.
fn check_agent(agent: &Path) -> Result<(), Refusal> {
    let shown = agent.display().to_string();
    let meta = match fs::symlink_metadata(agent) {
        Err(e) if missing(&e) => return Err(Refusal::Missing),
        other => other.map_err(io)?,
    };
    if meta.uid() != me() {
        return Err(Refusal::NotOwned(shown));
    }
    if !meta.is_dir() {
        return Err(Refusal::Foreign(shown));
    }
    Ok(())
}
/// A file this module copies or reads must be the user's own regular file.
fn own_file(agent: &Path, path: &Path) -> Result<Option<fs::Metadata>, Refusal> {
    match fs::symlink_metadata(path) {
        Err(e) if missing(&e) => Ok(None),
        Err(e) => Err(io(e)),
        Ok(m) if !m.is_file() => Err(Refusal::Foreign(rel(agent, path))),
        Ok(m) if m.uid() != me() => Err(Refusal::NotOwned(rel(agent, path))),
        Ok(m) => Ok(Some(m)),
    }
}
fn is_journal(name: &[u8]) -> bool {
    name.windows(JOURNAL.len()).any(|w| w == JOURNAL)
}
const JOURNAL: &[u8] = b".jsonl.native-";
/// What the walk below `sessions` does with one entry, from its name and type.
#[derive(Debug, PartialEq, Eq)]
enum Listed {
    Skip,
    Descend,
    Jsonl,
    Refuse,
}
fn listed(name: &OsStr, is_dir: bool) -> Listed {
    let bytes = name.as_encoded_bytes();
    match (is_dir, bytes.ends_with(b".jsonl")) {
        (true, _) if is_journal(bytes) => Listed::Skip,
        (true, _) => Listed::Descend,
        // Its path becomes a key in `state.json`, which must be text.
        (false, true) if name.to_str().is_none() => Listed::Refuse,
        (false, true) => Listed::Jsonl,
        (false, false) => Listed::Skip,
    }
}

/// Session files and artifact logs below `sessions`, as the released app
/// finds them. Native journal folders are skipped.
///
/// One walk, bounded in time: a listing that is still going after `LISTING`
/// is `Busy`. Nothing waits for the list to stand still; a file made after
/// the walk is a new file to the caller.
fn jsonl_files(agent: &Path) -> Result<Vec<PathBuf>, Refusal> {
    fn walk(
        agent: &Path,
        dir: &Path,
        until: Instant,
        out: &mut Vec<PathBuf>,
    ) -> Result<(), Refusal> {
        let entries = match entries(dir, until) {
            Err(e) if missing(&e) => return Ok(()),
            Err(e) if e.kind() == io::ErrorKind::TimedOut => return Err(Refusal::Busy),
            other => other.map_err(io)?,
        };
        for Entry { name, path, kind } in entries {
            if Instant::now() > until {
                return Err(Refusal::Busy);
            }
            match listed(&name, kind.is_dir()) {
                Listed::Skip => {}
                Listed::Descend => walk(agent, &path, until, out)?,
                Listed::Refuse => return Err(Refusal::Foreign(path.display().to_string())),
                Listed::Jsonl => {
                    // A folder on the way may have a name that is not text.
                    if path
                        .strip_prefix(agent)
                        .ok()
                        .and_then(Path::to_str)
                        .is_none()
                    {
                        return Err(Refusal::Foreign(path.display().to_string()));
                    }
                    if !kind.is_file() {
                        return Err(Refusal::Foreign(rel(agent, &path)));
                    }
                    own_file(agent, &path)?;
                    out.push(path);
                }
            }
        }
        Ok(())
    }
    let mut out = vec![];
    let root = agent.join("sessions");
    match fs::symlink_metadata(&root) {
        Err(e) if missing(&e) => return Ok(out),
        Ok(m) if !m.is_dir() => return Err(Refusal::Foreign("sessions".into())),
        Ok(m) if m.uid() != me() => return Err(Refusal::NotOwned("sessions".into())),
        Err(e) => return Err(io(e)),
        Ok(_) => {}
    }
    walk(agent, &root, Instant::now() + LISTING, &mut out)?;
    out.sort();
    Ok(out)
}
fn session_paths(agent: &Path) -> Result<Vec<PathBuf>, Refusal> {
    Ok(jsonl_files(agent)?
        .into_iter()
        .filter(|p| kind(&rel(agent, p)) == Kind::Session)
        .collect())
}
/// Refuse a session written in a newer format than this build understands.
fn check_format(agent: &Path, path: &Path, bytes: &[u8]) -> Result<(), Refusal> {
    let header = bytes
        .split(|b| *b == b'\n')
        .find(|l| !l.iter().all(u8::is_ascii_whitespace))
        .and_then(|l| serde_json::from_slice::<Value>(l).ok());
    if let Some(h) = header
        && h["type"] == "session"
        && h["version"].as_u64().is_some_and(|v| v > SESSION_FORMAT)
    {
        return Err(Refusal::Newer(rel(agent, path)));
    }
    Ok(())
}
/// A settings file is copied only when it is whole: empty, or one JSON object.
/// The released app rewrites it in place without a lock.
fn whole_settings(bytes: &[u8]) -> bool {
    settings_object(bytes).is_some()
}
fn settings_object(bytes: &[u8]) -> Option<Value> {
    if bytes.iter().all(u8::is_ascii_whitespace) {
        return Some(Value::Object(Default::default()));
    }
    serde_json::from_slice::<Value>(bytes)
        .ok()
        .filter(Value::is_object)
}
/// Check every file an upgrade would copy, without changing anything.
fn check_files(agent: &Path, files: &[PathBuf]) -> Result<(), Refusal> {
    for file in files {
        let bytes = fs::read(file).map_err(io)?;
        match kind(&rel(agent, file)) {
            Kind::Session => check_format(agent, file, &bytes)?,
            Kind::Settings if !whole_settings(&bytes) => {
                return Err(Refusal::Damaged(SETTINGS.into()));
            }
            _ => {}
        }
    }
    Ok(())
}
fn settings_file(agent: &Path) -> Result<Option<PathBuf>, Refusal> {
    let path = agent.join(SETTINGS);
    Ok(own_file(agent, &path)?.map(|_| path))
}
/// Every file a chat may change.
fn protected(agent: &Path) -> Result<Vec<PathBuf>, Refusal> {
    let mut files = jsonl_files(agent)?;
    files.extend(settings_file(agent)?);
    files.sort();
    Ok(files)
}
/// Native journal folders beside session files (relative paths).
fn journals(agent: &Path) -> Result<Vec<String>, Refusal> {
    let mut out = vec![];
    fn walk(agent: &Path, dir: &Path, out: &mut Vec<String>) -> Result<(), Refusal> {
        let entries = match entries(dir, Instant::now() + LISTING) {
            Err(e) if missing(&e) => return Ok(()),
            other => other.map_err(io)?,
        };
        for entry in entries {
            if !entry.kind.is_dir() {
                continue;
            }
            if is_journal(entry.name.as_encoded_bytes()) {
                out.push(rel(agent, &entry.path));
            } else {
                walk(agent, &entry.path, out)?;
            }
        }
        Ok(())
    }
    walk(agent, &agent.join("sessions"), &mut out)?;
    out.sort();
    Ok(out)
}

/// Read the marker without changing anything.
fn read_mark(agent: &Path) -> Result<Option<Mark>, Refusal> {
    let dir = agent.join(MARK);
    match fs::symlink_metadata(&dir) {
        Err(e) if missing(&e) => return Ok(None),
        Err(e) => return Err(io(e)),
        Ok(m) if !m.is_dir() => return Err(Refusal::Foreign(MARK.into())),
        Ok(m) if m.uid() != me() => return Err(Refusal::NotOwned(MARK.into())),
        Ok(_) => {}
    }
    let mut ours = false;
    for entry in fs::read_dir(&dir).map_err(io)? {
        let name = entry
            .map_err(io)?
            .file_name()
            .to_string_lossy()
            .into_owned();
        match name.as_str() {
            STATE => {}
            "staging" | "backup" | "discard" => ours = true,
            // An atomic write that was interrupted.
            n if n.starts_with(".tmp") => {}
            other => return Err(Refusal::PartlyUpgraded(format!("{MARK}/{other}"))),
        }
    }
    let state = dir.join(STATE);
    let bytes = match own_file(agent, &state)? {
        None if ours => return Err(Refusal::PartlyUpgraded(format!("{MARK} without {STATE}"))),
        None => return Ok(None),
        Some(_) => fs::read(&state).map_err(io)?,
    };
    let damaged = || Refusal::PartlyUpgraded(format!("{MARK}/{STATE}"));
    let value: Value = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    if value["format"].as_u64().is_some_and(|f| f > FORMAT) {
        return Err(Refusal::Newer(format!("{MARK}/{STATE}")));
    }
    if value["tool"] != TOOL {
        return Err(damaged());
    }
    let mark: Mark = serde_json::from_value(value).map_err(|_| damaged())?;
    // Every changed file a report names is one the upgrade saved; only new
    // files lie outside the copy.
    let mut saved_paths = mark.report.iter().flat_map(|r| {
        r.kept
            .iter()
            .chain(&r.dropped)
            .map(|c| &c.path)
            .chain(&r.removed)
    });
    let new_paths = mark.report.iter().flat_map(|r| &r.new);
    if mark.format != FORMAT
        || !sessions::is_unique(&mark.id)
        || !["staging", "upgraded", "rolling-back"].contains(&mark.state.as_str())
        || !mark.files.keys().chain(new_paths).all(|k| valid_key(k))
        || !saved_paths.all(|k| mark.files.contains_key(k))
    {
        return Err(damaged());
    }
    Ok(Some(mark))
}
fn state_of(mark: &Option<Mark>) -> State {
    match mark.as_ref().map(|m| m.state.as_str()) {
        None => State::Original,
        Some("staging") => State::Staging,
        Some("upgraded") => State::Upgraded,
        _ => State::RollingBack,
    }
}
fn write_mark(agent: &Path, mark: &Mark) -> Result<(), Refusal> {
    let dir = agent.join(MARK);
    let mut tmp = tempfile::NamedTempFile::new_in(&dir).map_err(io)?;
    tmp.write_all(&serde_json::to_vec_pretty(mark).map_err(io)?)
        .map_err(io)?;
    tmp.as_file().sync_all().map_err(io)?;
    tmp.persist(dir.join(STATE)).map_err(|e| io(e.error))?;
    sync_dir(&dir)
}
fn remove_tmp(agent: &Path) -> Result<(), Refusal> {
    let dir = agent.join(MARK);
    for entry in fs::read_dir(&dir).map_err(io)? {
        let entry = entry.map_err(io)?;
        if entry.file_name().to_string_lossy().starts_with(".tmp") {
            fs::remove_file(entry.path()).map_err(io)?;
        }
    }
    Ok(())
}
/// Remove one of the upgrade's own folders with everything in it. One folder
/// is open at a time (WP9-19): the standard removal keeps one open per level,
/// which a deep profile does not leave room for beside its locks. A link is
/// removed, never followed; the folders are the upgrade's own, inside its
/// marker folder, which only this user can write.
fn remove_tree(path: &Path) -> Result<(), Refusal> {
    fn walk(dir: &Path) -> io::Result<()> {
        for entry in entries(dir, Instant::now() + LISTING)? {
            if entry.kind.is_dir() {
                walk(&entry.path)?;
            } else {
                fs::remove_file(&entry.path)?;
            }
        }
        fs::remove_dir(dir)
    }
    match fs::symlink_metadata(path) {
        Err(e) if missing(&e) => Ok(()),
        Err(e) => Err(io(e)),
        Ok(meta) if meta.is_dir() => walk(path).map_err(io),
        Ok(_) => fs::remove_file(path).map_err(io),
    }
}
/// Create every folder from `root` down to `dir`, each durable in its parent.
fn make_dirs(root: &Path, dir: &Path) -> Result<(), Refusal> {
    let mut current = root.to_owned();
    for part in dir.strip_prefix(root).map_err(io)?.components() {
        let next = current.join(part);
        match fs::DirBuilder::new().mode(0o700).create(&next) {
            Ok(()) => sync_dir(&current)?,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(io(e)),
        }
        current = next;
    }
    Ok(())
}

/// Exclusive hold of the profile for one upgrade or rollback: the upgrade
/// folder. It keeps out every other upgrade, rollback and running native app.
/// The released app does not know it; what that app may write is read under
/// the locks of each file's group, one group at a time (`lock_group`).
struct Held {
    _profile: File,
    created: bool,
}
impl Held {
    /// Undo the creation of the upgrade folder when nothing was recorded.
    fn abandon(self, agent: &Path) {
        if self.created {
            let _ = fs::remove_dir(agent.join(MARK));
        }
    }
}
fn open_mark(agent: &Path) -> Result<(File, bool), Refusal> {
    let dir = agent.join(MARK);
    let created = match fs::DirBuilder::new().mode(0o700).create(&dir) {
        Ok(()) => true,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => false,
        Err(e) => return Err(io(e)),
    };
    let meta = fs::symlink_metadata(&dir).map_err(io)?;
    if !meta.is_dir() {
        return Err(Refusal::Foreign(MARK.into()));
    }
    let file = File::open(&dir).map_err(io)?;
    if created {
        sync_dir(agent)?;
    }
    Ok((file, created))
}
/// True when `file` is still the folder at `path`.
fn same(file: &File, path: &Path) -> bool {
    match (file.metadata(), fs::symlink_metadata(path)) {
        (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
        _ => false,
    }
}
fn lock_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}
/// Open the lock beside `file` as the released app does, but never through a
/// link, a pipe or anything else that is not a regular file.
fn open_lock(agent: &Path, file: &Path) -> Result<File, Refusal> {
    let path = lock_path(file);
    own_file(agent, &path)?;
    let foreign = || Refusal::Foreign(rel(agent, &path));
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(&path)
        .map_err(|e| match e.raw_os_error() {
            Some(code) if code == rustix::io::Errno::LOOP.raw_os_error() => foreign(),
            _ => io(e),
        })?;
    let metadata = lock.metadata().map_err(io)?;
    if !metadata.is_file() {
        return Err(foreign());
    }
    if metadata.uid() != me() {
        return Err(Refusal::NotOwned(rel(agent, &path)));
    }
    Ok(lock)
}
/// Take the profile for one upgrade or rollback. Refuses with `Busy` while
/// another one, or a running native app, has it.
fn hold(agent: &Path) -> Result<Held, Refusal> {
    let (profile, created) = open_mark(agent)?;
    match profile.try_lock() {
        Ok(()) => {}
        Err(fs::TryLockError::WouldBlock) => return Err(Refusal::Busy),
        Err(fs::TryLockError::Error(e)) => return Err(io(e)),
    }
    // A finished rollback removed the folder after it was opened here.
    if !same(&profile, &agent.join(MARK)) {
        return Err(Refusal::Busy);
    }
    Ok(Held {
        _profile: profile,
        created,
    })
}
const LOG: &str = ".artifacts.jsonl";
/// The session file a session file or artifact log belongs to.
fn session_of(file: &Path) -> PathBuf {
    match file.to_str().and_then(|path| path.strip_suffix(LOG)) {
        Some(session) if session.ends_with(".jsonl") => PathBuf::from(session),
        _ => file.to_owned(),
    }
}
/// The artifact log of a session file.
fn log_of(session: &Path) -> PathBuf {
    let mut name = session.as_os_str().to_owned();
    name.push(LOG);
    PathBuf::from(name)
}
/// The locks of one group, held while its files are read: the lock beside
/// the session file, then the lock beside its artifact log, the locks and
/// the order the released app uses for its own writes. Two open files, so a
/// profile of any size is read with the same few (WP9-19, K11-8).
struct Group {
    _locks: Vec<File>,
}
/// Lock the group that `file` (a session file or an artifact log) belongs
/// to. Each lock is waited for a short while, then the call is `Busy`. A
/// group whose folder is gone has no file and needs no lock.
fn lock_group(agent: &Path, file: &Path) -> Result<Group, Refusal> {
    let session = session_of(file);
    let mut locks = vec![];
    if session.parent().is_some_and(Path::is_dir) {
        for file in [session.clone(), log_of(&session)] {
            let deadline = Instant::now() + WAIT;
            let lock = open_lock(agent, &file)?;
            loop {
                match lock.try_lock() {
                    Ok(()) => break,
                    Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    Err(fs::TryLockError::WouldBlock) => return Err(Refusal::Busy),
                    Err(fs::TryLockError::Error(e)) => return Err(io(e)),
                }
            }
            locks.push(lock);
        }
    }
    Ok(Group { _locks: locks })
}
/// Check all lock paths before creating even the first missing lock.
/// Even an absent log needs its lock. open_lock checks again at acquisition.
fn check_group_locks(
    agent: &Path,
    groups: &std::collections::BTreeSet<PathBuf>,
) -> Result<(), Refusal> {
    for session in groups {
        own_file(agent, &lock_path(session))?;
        own_file(agent, &lock_path(&log_of(session)))?;
    }
    Ok(())
}

/// Where the profile stands. Changes nothing.
pub fn state(agent: &Path) -> Result<State, Refusal> {
    check_agent(agent)?;
    Ok(state_of(&read_mark(agent)?))
}

/// List a profile without writing or locking it. Skip unreadable sessions as
/// the released catalog does, but require settings that native backup accepts.
pub fn inspect(agent: &Path) -> Result<Inventory, Refusal> {
    check_agent(agent)?;
    let mut list = vec![];
    let mut unreadable_sessions = vec![];
    for path in session_paths(agent)? {
        let Ok(bytes) = fs::read(&path) else {
            unreadable_sessions.push(rel(agent, &path));
            continue;
        };
        check_format(agent, &path, &bytes)?;
        let Ok(s) = Session::read(&path) else {
            unreadable_sessions.push(rel(agent, &path));
            continue;
        };
        let Ok(history) = s.history() else {
            unreadable_sessions.push(rel(agent, &path));
            continue;
        };
        let roles = history
            .iter()
            .map(|m| {
                serde_json::to_value(m).map(|v| v["role"].as_str().unwrap_or_default().to_owned())
            })
            .collect::<Result<Vec<_>, _>>()
            .map_err(io)?;
        list.push(SessionView {
            path: rel(agent, &path),
            id: s.header["id"].as_str().unwrap_or_default().into(),
            cwd: s.header["cwd"].as_str().unwrap_or_default().into(),
            header: s.header.clone(),
            entries: s
                .entries
                .iter()
                .filter_map(|e| e["id"].as_str().map(str::to_owned))
                .collect(),
            leaf: s.leaf.clone(),
            roles,
        });
    }
    let settings = match settings_file(agent)? {
        None => Value::Object(Default::default()),
        Some(path) => settings_object(&fs::read(path).map_err(io)?)
            .ok_or_else(|| Refusal::Damaged(SETTINGS.into()))?,
    };
    let mut packages = vec![];
    if let Ok(entries) = fs::read_dir(agent.join("packages")) {
        let mut dirs: Vec<_> = entries
            .filter_map(Result::ok)
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| !e.file_name().to_string_lossy().starts_with('.'))
            .collect();
        dirs.sort_by_key(|e| e.file_name());
        for dir in dirs {
            let Ok(bytes) = fs::read(dir.path().join(".waing-package.json")) else {
                continue;
            };
            let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let (Some(source), Some(scope)) =
                (record["source"]["raw"].as_str(), record["scope"].as_str())
            else {
                continue;
            };
            packages.push(Package {
                path: rel(agent, &dir.path()),
                scope: scope.into(),
                source: source.into(),
                version: record["version"].as_str().map(str::to_owned),
            });
        }
    }
    Ok(Inventory {
        sessions: list,
        unreadable_sessions,
        settings,
        packages,
    })
}

/// Check that the upgrade copy holds exactly the recorded bytes.
pub fn verify(agent: &Path) -> Result<(), Refusal> {
    check_agent(agent)?;
    let mark = read_mark(agent)?.ok_or(Refusal::NotUpgraded)?;
    if mark.state == "staging" {
        return Err(Refusal::NotUpgraded);
    }
    verify_copy(agent, &mark, &agent.join(MARK).join("backup"))
}
fn verify_copy(agent: &Path, mark: &Mark, root: &Path) -> Result<(), Refusal> {
    let damaged = |what: &str| Refusal::Damaged(format!("the upgrade backup ({what})"));
    fn count(dir: &Path) -> io::Result<usize> {
        let mut n = 0;
        for entry in entries(dir, Instant::now() + LISTING)? {
            n += if entry.kind.is_dir() {
                count(&entry.path)?
            } else {
                1
            };
        }
        Ok(n)
    }
    for (path, saved) in &mark.files {
        let file = root.join(path);
        match own_file(agent, &file) {
            Ok(Some(_)) => {}
            _ => return Err(damaged(path)),
        }
        if sha(&fs::read(&file).map_err(io)?) != saved.sha256 {
            return Err(damaged(path));
        }
    }
    if count(root).map_err(|_| damaged("missing"))? != mark.files.len() {
        return Err(damaged("unexpected files"));
    }
    Ok(())
}

fn stage_file(
    agent: &Path,
    staging: &Path,
    file: &Path,
    files: &mut BTreeMap<String, Saved>,
) -> Result<(), Refusal> {
    let path = rel(agent, file);
    if !valid_key(&path) {
        return Err(Refusal::Foreign(path));
    }
    // The source name can change after the group check. Read only the
    // descriptor we validate, and do not block if a pipe was substituted.
    let mut source = fs::OpenOptions::new()
        .read(true)
        .custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .open(file)
        .map_err(|error| match error.raw_os_error() {
            Some(code) if code == rustix::io::Errno::LOOP.raw_os_error() => {
                Refusal::Foreign(path.clone())
            }
            _ => io(error),
        })?;
    let meta = source.metadata().map_err(io)?;
    if !meta.is_file() {
        return Err(Refusal::Foreign(path));
    }
    if meta.uid() != me() {
        return Err(Refusal::NotOwned(path));
    }
    let mut bytes = Vec::new();
    source.read_to_end(&mut bytes).map_err(io)?;
    drop(source);
    match kind(&path) {
        Kind::Session => check_format(agent, file, &bytes)?,
        Kind::Settings if !whole_settings(&bytes) => {
            return Err(Refusal::Damaged(SETTINGS.into()));
        }
        _ => {}
    }
    let target = staging.join(&path);
    let parent = target.parent().expect("inside staging");
    make_dirs(staging, parent)?;
    let mut out = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&target)
        .map_err(io)?;
    out.write_all(&bytes).map_err(io)?;
    out.sync_all().map_err(io)?;
    sync_dir(parent)?;
    let digest = sha(&bytes);
    if sha(&fs::read(&target).map_err(io)?) != digest {
        return Err(Refusal::Damaged(format!("the upgrade backup ({path})")));
    }
    files.insert(
        path,
        Saved {
            sha256: digest,
            mode: meta.permissions().mode() & 0o7777,
        },
    );
    Ok(())
}

pub fn upgrade(agent: &Path) -> Result<Upgraded, Refusal> {
    upgrade_observed(agent, &mut |_| {})
}
/// Upgrade, reporting each durable step to `observe` while the profile is held.
pub fn upgrade_observed(agent: &Path, observe: &mut dyn FnMut(Step)) -> Result<Upgraded, Refusal> {
    check_agent(agent)?;
    // Refuse before taking a lock or creating a file.
    let before = read_mark(agent)?;
    check_files(agent, &protected(agent)?)?;
    match state_of(&before) {
        State::Upgraded => {
            let mark = before.expect("upgraded");
            verify_copy(agent, &mark, &agent.join(MARK).join("backup"))?;
            return Ok(Upgraded {
                id: mark.id,
                already: true,
            });
        }
        State::RollingBack => return Err(Refusal::RollbackUnfinished),
        State::Original | State::Staging => {}
    }
    let held = hold(agent)?;
    // One listing. A session created after it is new, not original.
    let listed = jsonl_files(agent).and_then(|files| {
        let groups: std::collections::BTreeSet<PathBuf> =
            files.iter().map(|file| session_of(file)).collect();
        check_group_locks(agent, &groups)?;
        Ok((groups, read_mark(agent)?))
    });
    let (groups, current) = match listed {
        Ok(found) => found,
        Err(e) => {
            held.abandon(agent);
            return Err(e);
        }
    };
    match state_of(&current) {
        State::Upgraded => {
            let mark = current.expect("upgraded");
            verify_copy(agent, &mark, &agent.join(MARK).join("backup"))?;
            return Ok(Upgraded {
                id: mark.id,
                already: true,
            });
        }
        State::RollingBack => return Err(Refusal::RollbackUnfinished),
        State::Original | State::Staging => {}
    }
    observe(Step::Locked);
    let dir = agent.join(MARK);
    // An interrupted upgrade never touched the original: start over.
    remove_tmp(agent)?;
    for leftover in ["staging", "backup", "discard"] {
        remove_tree(&dir.join(leftover))?;
    }
    let id = random()?;
    let mut mark = Mark {
        format: FORMAT,
        tool: TOOL.into(),
        state: "staging".into(),
        id: id.clone(),
        files: BTreeMap::new(),
        choice: None,
        report: None,
    };
    write_mark(agent, &mark)?;
    observe(Step::Staged);
    let staging = dir.join("staging");
    make_dirs(&dir, &staging)?;
    // One group at a time, under its locks: the session, then its log. The
    // released app writes an artifact row before the session row that names
    // it, so a log read after its session holds every artifact the copied
    // session names. The log is looked for now, under the lock, also when
    // the listing did not have it yet.
    for session in groups {
        let _locked = lock_group(agent, &session)?;
        observe(Step::Group);
        for file in [session.clone(), log_of(&session)] {
            if own_file(agent, &file)?.is_some() {
                stage_file(agent, &staging, &file, &mut mark.files)?;
                observe(Step::Copied);
            }
        }
    }
    // The released app writes the settings without a lock: a copy taken in
    // the middle of that is not whole and is refused.
    if let Some(settings) = settings_file(agent)? {
        stage_file(agent, &staging, &settings, &mut mark.files)?;
        observe(Step::Copied);
    }
    verify_copy(agent, &mark, &staging)?;
    fs::rename(&staging, dir.join("backup")).map_err(io)?;
    sync_dir(&dir)?;
    observe(Step::Published);
    mark.state = "upgraded".into();
    write_mark(agent, &mark)?;
    observe(Step::Committed);
    drop(held);
    Ok(Upgraded { id, already: false })
}

/// The ids of records in a JSONL file, after its header.
fn records(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == b'\n')
        .filter_map(|l| serde_json::from_slice::<Value>(l).ok())
        .filter(|v| v["type"] != "session")
        .filter_map(|v| v["id"].as_str().map(str::to_owned))
        .collect()
}
/// How an artifact log ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tail {
    /// With a line end, or the log is empty.
    Ended,
    /// With a line cut off in the middle, which the released reader removes.
    Torn,
    /// With a whole row, or a blank line of a vertical tab or form feed,
    /// that has no line end: readable, but the released app would join its
    /// next row to it and then refuse the log.
    Open,
}
/// An artifact log as the released reader reads it: its rows and how it
/// ends, or `None` when that reader refuses the whole log.
///
/// A port of `ArtifactManifest._load_unlocked` and `_entry_from_record` of
/// 3.3.2 (`artifact_manifest.py:125-159`, `:238-293`). A row is given with
/// the eight fields that reader keeps, so two rows are equal when it finds
/// them equal. Where the two JSON parsers differ this one is the narrower: a
/// number outside 64 bits, `NaN` and a last line that is wrong rather than
/// cut off are refused here.
fn log(bytes: &[u8]) -> Option<(Vec<Value>, Tail)> {
    let blank = |line: &[u8]| {
        line.iter()
            .all(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
    };
    // Lines as Python's `splitlines(keepends=True)` cuts bytes.
    let mut lines = vec![];
    let mut start = 0;
    while start < bytes.len() {
        let end = match bytes[start..]
            .iter()
            .position(|b| matches!(b, b'\n' | b'\r'))
        {
            None => bytes.len(),
            Some(at) if bytes[start + at] == b'\r' && bytes.get(start + at + 1) == Some(&b'\n') => {
                start + at + 2
            }
            Some(at) => start + at + 1,
        };
        lines.push(&bytes[start..end]);
        start = end;
    }
    let mut rows: Vec<Value> = vec![];
    let mut seen: HashMap<String, usize> = HashMap::new();
    let mut tail = Tail::Ended;
    for (index, line) in lines.iter().enumerate() {
        let open = index + 1 == lines.len() && !line.ends_with(b"\n") && !line.ends_with(b"\r");
        if blank(line) {
            // Both readers skip it. But the released app writes its next row
            // straight after an open last line, and after a vertical tab or
            // a form feed that line is no row any more (`:169-182`).
            if open && line.iter().any(|b| !matches!(b, b' ' | b'\t')) {
                tail = Tail::Open;
            }
            continue;
        }
        let value: Value = match std::str::from_utf8(line).map(serde_json::from_str) {
            Ok(Ok(value)) => value,
            Err(_) if open => return Some((rows, Tail::Torn)),
            Ok(Err(e)) if open && e.is_eof() => return Some((rows, Tail::Torn)),
            _ => return None,
        };
        let row = log_row(&value)?;
        let id = row["id"].as_str()?.to_owned();
        if open {
            tail = Tail::Open;
        }
        match seen.get(&id) {
            Some(&at) if rows[at] != row => return None,
            Some(_) => {}
            None => {
                seen.insert(id, rows.len());
                rows.push(row);
            }
        }
    }
    Some((rows, tail))
}
/// One artifact row with the fields the released reader keeps, or `None`
/// when it refuses the row.
fn log_row(value: &Value) -> Option<Value> {
    let hex = |text: &str, len: usize| {
        text.len() == len && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    };
    let producer = value
        .get("producer")
        .filter(|_| value["type"] == "artifact")?;
    let producer = producer.as_object()?;
    let retained = match value.get("retained") {
        None => false,
        Some(retained) => retained.as_bool()?,
    };
    let id = value["id"].as_str()?;
    hex(id.strip_prefix("artifact-")?, 32).then_some(())?;
    let digest = value["digest"].as_str().filter(|d| hex(d, 64))?;
    let kind = value["kind"].as_str().filter(|k| !k.is_empty())?;
    let size = value["byteSize"].as_u64()?;
    let created = match &value["createdAtMs"] {
        Value::Number(n) if n.is_i64() || n.is_u64() => n,
        _ => return None,
    };
    // An id of the producer is left out, null, or text that is not empty.
    let of = |name: &str| match producer.get(name) {
        None | Some(Value::Null) => Some(Value::Null),
        Some(Value::String(id)) if !id.is_empty() => Some(Value::String(id.clone())),
        Some(_) => None,
    };
    Some(serde_json::json!({
        "type": "artifact",
        "id": id,
        "digest": digest,
        "kind": kind,
        "byteSize": size,
        "createdAtMs": created,
        "producer": {"sessionEntryId": of("sessionEntryId")?, "toolCallId": of("toolCallId")?},
        "retained": retained,
    }))
}
/// The rows a reader of this kind takes from a file, in order, or `None`
/// when the released reader would refuse or repair the file. A session is a
/// header of a format the released reader knows, then entries, each a whole
/// line holding a JSON object. An artifact log is what `log` reads, also when
/// its last line was cut off; a log whose last row has no line end is not.
/// Keeping is judged on these rows, never on bytes: the native artifact store
/// rewrites the whole log in its own key order when it adds a row.
fn rows(kind: Kind, bytes: &[u8]) -> Option<Vec<Value>> {
    if kind == Kind::Log {
        // A row without a line end is read, but the next append would join
        // another row to it: such a log is not one to hand back.
        return log(bytes)
            .filter(|(_, tail)| *tail != Tail::Open)
            .map(|(rows, _)| rows);
    }
    if !bytes.is_empty() && !bytes.ends_with(b"\n") {
        return None;
    }
    let mut rows: Vec<Value> = vec![];
    for line in bytes.split(|b| *b == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let row: Value = serde_json::from_slice(line).ok().filter(Value::is_object)?;
        if kind == Kind::Session && rows.is_empty() {
            let header = row["type"] == "session"
                && row["version"]
                    .as_u64()
                    .is_some_and(|v| (1..=SESSION_FORMAT).contains(&v))
                && row["id"].is_string()
                && row["cwd"].is_string();
            if !header {
                return None;
            }
        }
        // Older native writers could leave plain strings where the released
        // reader requires blocks. Check every branch before handing it back.
        if kind == Kind::Session
            && row["type"] == "message"
            && matches!(
                row["message"]["role"].as_str(),
                Some("assistant" | "toolResult")
            )
            && row["message"]["content"].is_string()
        {
            return None;
        }
        rows.push(row);
    }
    (kind != Kind::Session || !rows.is_empty()).then_some(rows)
}
/// True when both readers open this file as it is: the released reader (its
/// rows, or a whole settings object) and, for a session, the native reader.
fn opens(kind: Kind, file: &Path, bytes: &[u8]) -> bool {
    match kind {
        Kind::Settings => whole_settings(bytes),
        Kind::Log => rows(kind, bytes).is_some(),
        Kind::Session => rows(kind, bytes).is_some() && Session::read(file).is_ok(),
    }
}
/// The ids of the records `current` adds, when its reader still finds every
/// row of `backup` in it, unchanged and in order, followed only by records:
/// rows with an id and a type, other than a session header.
fn kept(kind: Kind, backup: &[u8], current: &[u8]) -> Option<Vec<String>> {
    let before = rows(kind, backup)?;
    let now = rows(kind, current)?;
    now.strip_prefix(before.as_slice())?
        .iter()
        .map(|row| {
            let id = row["id"].as_str().filter(|s| !s.is_empty())?;
            let ty = row["type"].as_str().filter(|t| !t.is_empty())?;
            (ty != "session").then(|| id.to_owned())
        })
        .collect()
}

/// Both ways back from the files as they are now. Each `Err` lists the files
/// that way cannot give the previous reader.
///
/// With `locked`, each session file and artifact log is read under the
/// locks of its group, so no row is read while the released app is writing
/// it, and the observer is told as each group is locked. A plan that is only
/// shown takes no lock and creates nothing.
fn compare(
    agent: &Path,
    mark: &Mark,
    mut locked: Option<&mut dyn FnMut(Step)>,
) -> Result<Plan, Refusal> {
    // A log written after the upgrade belongs to the same group as its
    // saved session. Include removed sessions too, to report their absence.
    let mut groups: std::collections::BTreeSet<_> = jsonl_files(agent)?
        .iter()
        .map(|file| session_of(file))
        .collect();
    groups.extend(
        mark.files
            .keys()
            .filter(|path| kind(path) != Kind::Settings)
            .map(|path| session_of(&agent.join(path))),
    );
    if locked.is_some() {
        check_group_locks(agent, &groups)?;
    }
    let backup = agent.join(MARK).join("backup");
    let (mut keep, mut restore) = (Report::default(), Report::default());
    keep.backup = Some(format!("{}/backup", archive(mark)));
    let (mut keep_cannot, mut new_cannot) = (vec![], vec![]);
    let mut new = vec![];
    let mut compare_file = |file: &Path| -> Result<(), Refusal> {
        let path = rel(agent, file);
        let kind = kind(&path);
        let current = match own_file(agent, file)? {
            None => None,
            Some(_) => Some(fs::read(file).map_err(io)?),
        };
        if !mark.files.contains_key(&path) {
            if let Some(now) = current {
                if !opens(kind, file, &now) {
                    new_cannot.push(path.clone());
                }
                new.push(path);
            }
            return Ok(());
        }
        let saved = fs::read(backup.join(&path)).map_err(io)?;
        if current.as_deref() == Some(&saved[..]) {
            if !opens(kind, file, &saved) {
                keep_cannot.push(path);
            }
            return Ok(());
        }
        let before: HashSet<_> = records(&saved).into_iter().collect();
        let added = |now: &[u8]| -> Vec<String> {
            records(now)
                .into_iter()
                .filter(|id| !before.contains(id))
                .collect()
        };
        restore.dropped.push(Change {
            path: path.clone(),
            records: match (&current, kind) {
                (Some(now), Kind::Session | Kind::Log) => added(now),
                _ => vec![],
            },
        });
        let Some(now) = current else {
            // The released reader needs the manifest to resolve artifacts.
            // A surviving chat must retain its nonempty saved manifest.
            if kind == Kind::Log
                && !saved.is_empty()
                && own_file(agent, &session_of(file))?.is_some()
            {
                keep_cannot.push(path);
            } else {
                keep.removed.push(path);
            }
            return Ok(());
        };
        let kept = match kind {
            Kind::Settings => Some(vec![]),
            Kind::Log | Kind::Session => kept(kind, &saved, &now),
        }
        .filter(|_| opens(kind, file, &now));
        match kept {
            Some(records) => keep.kept.push(Change { path, records }),
            None => keep_cannot.push(path),
        }
        Ok(())
    };
    for session in groups {
        let _group = if let Some(observe) = locked.as_mut() {
            let group = lock_group(agent, &session)?;
            observe(Step::Group);
            Some(group)
        } else {
            None
        };
        compare_file(&session)?;
        compare_file(&log_of(&session))?;
    }
    compare_file(&agent.join(SETTINGS))?;
    // Keep the report in path order even for names sharing a prefix.
    keep.kept.sort_by(|a, b| a.path.cmp(&b.path));
    keep.removed.sort();
    restore.dropped.sort_by(|a, b| a.path.cmp(&b.path));
    new.sort();
    new_cannot.sort();
    keep.new.clone_from(&new);
    restore.new = new;
    keep_cannot.extend(new_cannot.iter().cloned());
    keep_cannot.sort();
    Ok(Plan {
        keep: if keep_cannot.is_empty() {
            Ok(keep)
        } else {
            Err(keep_cannot)
        },
        restore: if new_cannot.is_empty() {
            Ok(restore)
        } else {
            Err(new_cannot)
        },
    })
}
/// True when the file at `path` holds exactly its pre-upgrade bytes.
fn restored(agent: &Path, path: &str) -> Result<bool, Refusal> {
    let saved = fs::read(agent.join(MARK).join("backup").join(path)).map_err(io)?;
    match fs::read(agent.join(path)) {
        Ok(now) => Ok(now == saved),
        Err(e) if missing(&e) => Ok(false),
        Err(e) => Err(io(e)),
    }
}
/// Add what an interrupted rollback already dropped: the records it listed
/// that are no longer in the file.
fn merge_earlier(agent: &Path, report: &mut Report, earlier: &Report) -> Result<(), Refusal> {
    for change in &earlier.dropped {
        let now: HashSet<String> = match fs::read(agent.join(&change.path)) {
            Ok(bytes) => records(&bytes).into_iter().collect(),
            Err(e) if missing(&e) => HashSet::new(),
            Err(e) => return Err(io(e)),
        };
        let gone: Vec<String> = change
            .records
            .iter()
            .filter(|id| !now.contains(*id))
            .cloned()
            .collect();
        match report.dropped.iter_mut().find(|c| c.path == change.path) {
            Some(later) => {
                let rest: Vec<String> = later
                    .records
                    .iter()
                    .filter(|id| !gone.contains(id))
                    .cloned()
                    .collect();
                later.records = gone.into_iter().chain(rest).collect();
            }
            None if !gone.is_empty() => report.dropped.push(Change {
                path: change.path.clone(),
                records: gone,
            }),
            // A file with no records listed, which the interrupted restore
            // already put back: it now has its pre-upgrade bytes.
            None if change.records.is_empty() && restored(agent, &change.path)? => {
                report.dropped.push(change.clone())
            }
            None => {}
        }
    }
    report.dropped.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(())
}

/// What each way back would do. Changes nothing.
pub fn plan(agent: &Path) -> Result<Plan, Refusal> {
    check_agent(agent)?;
    let mark = read_mark(agent)?.ok_or(Refusal::NotUpgraded)?;
    match mark.state.as_str() {
        "upgraded" => {}
        "rolling-back" => return Err(Refusal::RollbackUnfinished),
        _ => return Err(Refusal::NotUpgraded),
    }
    verify_copy(agent, &mark, &agent.join(MARK).join("backup"))?;
    compare(agent, &mark, None)
}

pub fn rollback(agent: &Path, choice: Choice) -> Result<Report, Refusal> {
    rollback_observed(agent, choice, &mut |_| {})
}
/// Roll back, reporting each durable step to `observe` while the profile is
/// held. An interrupted rollback is planned again with `choice` from the files
/// as they are, and its report includes what the interrupted call dropped.
pub fn rollback_observed(
    agent: &Path,
    choice: Choice,
    observe: &mut dyn FnMut(Step),
) -> Result<Report, Refusal> {
    check_agent(agent)?;
    let checked = |agent: &Path| -> Result<Mark, Refusal> {
        let mark = read_mark(agent)?;
        for file in session_paths(agent)? {
            check_format(agent, &file, &fs::read(&file).map_err(io)?)?;
        }
        match state_of(&mark) {
            State::Original | State::Staging => Err(Refusal::NotUpgraded),
            _ => Ok(mark.expect("marked")),
        }
    };
    let ready = |agent: &Path| -> Result<(), Refusal> {
        let active = journals(agent)?;
        if active.is_empty() {
            Ok(())
        } else {
            Err(Refusal::ActiveWork(active))
        }
    };
    let backup = agent.join(MARK).join("backup");
    let planned = |agent: &Path,
                   mark: &Mark,
                   locked: Option<&mut dyn FnMut(Step)>|
     -> Result<Report, Refusal> {
        let destination = archive(mark);
        match fs::symlink_metadata(agent.join(&destination)) {
            Ok(_) => return Err(Refusal::Foreign(destination)),
            Err(e) if missing(&e) => {}
            Err(e) => return Err(io(e)),
        }
        verify_copy(agent, mark, &backup)?;
        let plan = compare(agent, mark, locked)?;
        let mut report = match choice {
            Choice::Keep => plan.keep,
            Choice::Restore => plan.restore,
        }
        .map_err(Refusal::CannotKeep)?;
        if let Some(earlier) = &mark.report {
            merge_earlier(agent, &mut report, earlier)?;
        }
        Ok(report)
    };
    // Nothing in this version replaces a person's file (K11-9).
    if choice == Choice::Restore {
        return Err(Refusal::RestoreUnavailable);
    }
    #[cfg(not(any(target_os = "linux", target_vendor = "apple", target_os = "android")))]
    return Err(io("exclusive rollback publication unavailable"));
    // Refuse before taking a lock or creating a file.
    let mark = checked(agent)?;
    ready(agent)?;
    planned(agent, &mark, None)?;
    let held = hold(agent)?;
    let mut mark = checked(agent)?;
    ready(agent)?;
    observe(Step::Locked);
    // Read again, each group under its locks.
    let report = planned(agent, &mark, Some(&mut *observe))?;
    remove_tmp(agent)?;
    mark.state = "rolling-back".into();
    mark.choice = Some(choice);
    mark.report = Some(report.clone());
    write_mark(agent, &mark)?;
    observe(Step::RollingBack);
    // Do not split the receipt from the verified bytes, even across a kill.
    // A concurrent creation after preflight must never be replaced.
    #[cfg(any(target_os = "linux", target_vendor = "apple", target_os = "android"))]
    {
        use rustix::fs::{RenameFlags, renameat_with};
        let parent = File::open(agent).map_err(io)?;
        renameat_with(
            &parent,
            MARK,
            &parent,
            archive(&mark),
            RenameFlags::NOREPLACE,
        )
        .map_err(io)?;
        parent.sync_all().map_err(io)?;
    }

    observe(Step::Retired);
    observe(Step::Finished);
    drop(held);
    Ok(report)
}
/// Admit a running native app: upgrade the profile if needed, then hold it
/// shared until the returned value is dropped. Upgrade and rollback refuse
/// while any admission is held. Waits a short while for another app that is
/// upgrading the profile at the same moment.
pub fn admit(agent: &Path) -> Result<Admission, Refusal> {
    let deadline = Instant::now() + WAIT;
    // Each pass either admits, refuses, waits for another app, or upgrades
    // and tries again. A rollback can undo an upgrade between passes.
    for _ in 0..3 {
        loop {
            match try_admit(agent) {
                Err(Refusal::Busy) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                Ok(None) => break,
                Ok(Some(admitted)) => return Ok(admitted),
                Err(refusal) => return Err(refusal),
            }
        }
    }
    Err(Refusal::Busy)
}
/// `Ok(None)`: the profile was upgraded just now; try again.
fn try_admit(agent: &Path) -> Result<Option<Admission>, Refusal> {
    if let Some(held) = existing_hold(agent)? {
        return Ok(Some(held));
    }
    upgrade(agent)?;
    Ok(None)
}

/// Shared, read-only admission for a profile with a completed upgrade.
/// Never create a marker, resume staging or enter the automatic upgrade path.
pub fn admit_existing(agent: &Path) -> Result<Admission, Refusal> {
    let held = existing_hold(agent)?.ok_or(Refusal::NotUpgraded)?;
    verify(agent)?;
    check_files(agent, &protected(agent)?)?;
    Ok(held)
}

fn existing_hold(agent: &Path) -> Result<Option<Admission>, Refusal> {
    check_agent(agent)?;
    read_mark(agent)?;
    let dir = agent.join(MARK);
    if let Ok(file) = File::open(&dir) {
        match file.try_lock_shared() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(Refusal::Busy),
            Err(fs::TryLockError::Error(e)) => return Err(io(e)),
        }
        // Only a held profile tells a running operation from an interrupted one.
        if same(&file, &dir) {
            match state_of(&read_mark(agent)?) {
                State::Upgraded => return Ok(Some(Admission { _hold: file })),
                State::RollingBack => return Err(Refusal::RollbackUnfinished),
                State::Original | State::Staging => {}
            }
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::{Listed, Tail, listed, log};
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};

    #[test]
    fn staging_records_the_regular_sources_mode_and_keeps_the_copy_private() {
        use std::fs::{self, Permissions};
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let agent = home.path();
        let staging = agent.join(super::MARK).join("staging");
        fs::create_dir_all(&staging).unwrap();
        let file = agent.join(super::SETTINGS);
        let bytes = b"{}\n";
        fs::write(&file, bytes).unwrap();
        fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
        let mut files = std::collections::BTreeMap::new();
        super::stage_file(agent, &staging, &file, &mut files).unwrap();

        let saved = &files[super::SETTINGS];
        assert_eq!(saved.mode, 0o640);
        assert_eq!(saved.sha256, super::sha(bytes));
        let copy = staging.join(super::SETTINGS);
        assert_eq!(fs::read(&copy).unwrap(), bytes);
        assert_eq!(fs::metadata(copy).unwrap().permissions().mode() & 0o077, 0);
    }

    // Simulate a replacement between the group ownership check and the copy.
    // Step::Group fires before that check, so a public observer cannot do this.
    #[test]
    fn staging_refuses_a_swapped_link_without_copying_its_target() {
        use std::fs;
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join("agent");
        let staging = agent.join(super::MARK).join("staging");
        let key = "sessions/example.jsonl";
        let file = agent.join(key);
        let outside = home.path().join("unrelated");
        fs::create_dir_all(&staging).unwrap();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, b"original").unwrap();
        fs::write(&outside, b"synthetic sentinel").unwrap();
        assert!(super::own_file(&agent, &file).unwrap().is_some());
        fs::remove_file(&file).unwrap();
        std::os::unix::fs::symlink(&outside, &file).unwrap();

        let mut files = std::collections::BTreeMap::new();
        let result = super::stage_file(&agent, &staging, &file, &mut files);
        let staged = staging.join(key);
        let copied_sentinel = fs::read(&staged).is_ok_and(|bytes| bytes == b"synthetic sentinel");
        assert!(!copied_sentinel, "copied unrelated sentinel into staging");
        assert!(!staged.try_exists().unwrap());
        assert!(files.is_empty());
        assert_eq!(result, Err(super::Refusal::Foreign(key.into())));
        assert_eq!(fs::read(&outside).unwrap(), b"synthetic sentinel");
    }

    #[test]
    fn staging_rechecks_file_type_after_listing() {
        use std::fs;
        let home = tempfile::tempdir().unwrap();
        let agent = home.path();
        let staging = agent.join(super::MARK).join("staging");
        let file = agent.join(super::SETTINGS);
        fs::create_dir_all(&staging).unwrap();
        fs::write(&file, b"{}").unwrap();
        assert!(super::own_file(agent, &file).unwrap().is_some());
        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let mut files = std::collections::BTreeMap::new();
        assert_eq!(
            super::stage_file(agent, &staging, &file, &mut files),
            Err(super::Refusal::Foreign(super::SETTINGS.into()))
        );
        assert!(files.is_empty());
        assert!(!staging.join(super::SETTINGS).try_exists().unwrap());
    }

    /// The released 3.3.2 reader read each of these logs
    /// (`tests/fixtures/artifact_logs/generate.py`). The native reading of a
    /// log is the same: refused, or the same ids, with a torn last line seen.
    #[test]
    fn artifact_logs_are_read_as_the_released_reader_reads_them() {
        let cases: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/artifact_logs/cases.json"))
                .unwrap();
        let cases = cases.as_array().unwrap();
        assert!(cases.len() > 55);
        for case in cases {
            let hex = case["hex"].as_str().unwrap();
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
                .collect();
            let name = &case["name"];
            // Numbers of more than 64 bits: refused here, read there.
            if case["narrower"] == true {
                assert_eq!(case["refused"], false, "{name}");
                assert!(log(&bytes).is_none(), "{name}");
                continue;
            }
            match log(&bytes) {
                None => assert_eq!(case["refused"], true, "{name}"),
                Some((rows, tail)) => {
                    assert_eq!(case["refused"], false, "{name}");
                    let ids: Vec<_> = rows.iter().map(|r| r["id"].clone()).collect();
                    assert_eq!(case["ids"], serde_json::Value::Array(ids), "{name}");
                    assert_eq!(case["repaired"], tail == Tail::Torn, "{name}");
                    // A log the released app's next append would break is
                    // the one that ends open, and no other.
                    if case["append"] != "limit" {
                        assert_eq!(case["append"] == "corrupts", tail == Tail::Open, "{name}");
                    }
                }
            }
        }
        let open = b"{\"type\":\"artifact\"}".to_vec();
        assert!(log(&open).is_none());
    }

    /// Only names this module keys on must be text: a session file or
    /// artifact log, and the folders that lead to one.
    #[test]
    fn only_names_the_upgrade_keys_on_must_be_text() {
        let name = |b: &[u8]| OsStr::from_bytes(b).to_owned();
        assert_eq!(listed(&name(b"notes-\xff.txt"), false), Listed::Skip);
        assert_eq!(listed(&name(b"project-\xff"), true), Listed::Descend);
        assert_eq!(listed(&name(b"chat-\xff.jsonl"), false), Listed::Refuse);
        assert_eq!(listed(&name(b"a.jsonl.native-1-2"), true), Listed::Skip);
        assert_eq!(listed(&name(b"a.jsonl"), false), Listed::Jsonl);
        assert_eq!(listed(&name(b"a.jsonl.lock"), false), Listed::Skip);
    }
}
