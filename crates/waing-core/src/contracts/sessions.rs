//! Python-compatible JSONL. The file is authoritative, never a cache or a checkpoint.
use super::Message;
use serde_json::{Value, json};
use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use tempfile::NamedTempFile;

// Match SessionStore's bytes.splitlines(keepends=True). Keep the terminators
// so quarantine offsets refer to the original bytes and CRLF counts once.
fn records(mut bytes: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || {
        if bytes.is_empty() {
            return None;
        }
        let end = match bytes.iter().position(|b| matches!(b, b'\r' | b'\n')) {
            Some(i) if bytes[i..].starts_with(b"\r\n") => i + 2,
            Some(i) => i + 1,
            None => bytes.len(),
        };
        let (row, rest) = bytes.split_at(end);
        bytes = rest;
        Some(row)
    })
}

fn invalid(reason: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason.into())
}
fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."))
}
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    name.into()
}
fn unique() -> io::Result<String> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}
/// The exact format of `unique`.
pub fn is_unique(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}
fn timestamp() -> io::Result<String> {
    // SQLite's UTC clock emits the ISO 8601 form used by SessionStore.
    rusqlite::Connection::open_in_memory()
        .and_then(|db| {
            db.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |row| {
                row.get(0)
            })
        })
        .map_err(io::Error::other)
}
fn options() -> OpenOptions {
    let mut opts = OpenOptions::new();
    opts.custom_flags((rustix::fs::OFlags::NOFOLLOW | rustix::fs::OFlags::NONBLOCK).bits() as i32)
        .mode(0o600);
    opts
}
fn lock(path: &Path) -> io::Result<File> {
    let file = options()
        .create(true)
        .append(true)
        .open(sibling(path, ".lock"))?;
    if !file.metadata()?.is_file() {
        return Err(invalid("invalid session lock"));
    }
    file.lock()?;
    Ok(file)
}
const STAGED: &str = ".staged-";
/// Serialize ownership changes beside a session. Release this before calling
/// any method that writes the session, which takes the same lock.
pub fn guard(path: &Path) -> io::Result<File> {
    lock(path)
}
fn publish(path: &Path, bytes: &[u8], replace: bool) -> io::Result<()> {
    let dir = parent(path);
    fs::create_dir_all(dir)?;
    let mut tmp = NamedTempFile::new_in(dir)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    if replace {
        tmp.persist(path)
    } else {
        tmp.persist_noclobber(path)
    }
    .map_err(|e| e.error)?;
    File::open(dir)?.sync_all()
}
fn header(cwd: &str, id: &str) -> io::Result<Value> {
    if cwd.is_empty() || id.is_empty() {
        return Err(invalid("missing session id or cwd"));
    }
    // session_store.py:564-572: the timestamp comes before the folder.
    Ok(json!({"type":"session","version":3,"id":id,"timestamp":timestamp()?,"cwd":cwd}))
}
// The released Python reader requires block lists for these roles. Remember
// the native shape outside the message so replay compares the exact input.
const STRING_CONTENT: &str = "nativeStringContent";

fn block_role(row: &Value) -> bool {
    row["type"] == "message"
        && matches!(
            row["message"]["role"].as_str(),
            Some("assistant" | "toolResult")
        )
}

fn disk_row(row: &Value) -> io::Result<Cow<'_, Value>> {
    if marked_text(row) {
        return Err(invalid("reserved native content marker"));
    }
    if !block_role(row) || !row["message"]["content"].is_string() {
        return Ok(Cow::Borrowed(row));
    }
    if row.get(STRING_CONTENT).is_some() {
        return Err(invalid("conflicting native content marker"));
    }
    let mut disk = row.clone();
    let text = disk["message"]["content"].take();
    disk["message"]["content"] = json!([{"type":"text","text":text}]);
    disk[STRING_CONTENT] = Value::Bool(true);
    Ok(Cow::Owned(disk))
}

// Never collapse a signed, extended or multi-block message.
fn marked_text(row: &Value) -> bool {
    if row[STRING_CONTENT] != true || !block_role(row) {
        return false;
    }
    let Some([block]) = row["message"]["content"].as_array().map(Vec::as_slice) else {
        return false;
    };
    block.as_object().is_some_and(|fields| fields.len() == 2)
        && block["type"] == "text"
        && block["text"].is_string()
}

fn native_row(mut row: Value) -> Value {
    if marked_text(&row) {
        let text = row["message"]["content"][0]["text"].take();
        row["message"]["content"] = text;
        row.as_object_mut().unwrap().remove(STRING_CONTENT);
    }
    row
}

fn line(row: &Value) -> io::Result<Vec<u8>> {
    let mut bytes = serde_json::to_vec(disk_row(row)?.as_ref())?;
    bytes.push(b'\n');
    Ok(bytes)
}
/// Text as Python's `json.dumps` escapes it by default: everything outside
/// printable ASCII is written as `\uXXXX`, in UTF-16 units.
struct Escaped;
impl serde_json::ser::Formatter for Escaped {
    fn write_string_fragment<W: ?Sized + io::Write>(
        &mut self,
        writer: &mut W,
        fragment: &str,
    ) -> io::Result<()> {
        for c in fragment.chars() {
            if (' '..='~').contains(&c) {
                writer.write_all(&[c as u8])?;
            } else {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    write!(writer, "\\u{unit:04x}")?;
                }
            }
        }
        Ok(())
    }
}
/// A row of an exported file, byte for byte as the reference writes it
/// (`export_to_jsonl`): compact, keys in their order, non-ASCII escaped.
fn exported(row: &Value) -> io::Result<Vec<u8>> {
    use serde::Serialize;
    let mut bytes = Vec::new();
    disk_row(row)?.serialize(&mut serde_json::Serializer::with_formatter(
        &mut bytes, Escaped,
    ))?;
    bytes.push(b'\n');
    Ok(bytes)
}

#[derive(PartialEq, Eq)]
struct Revision(u64, u64, u64, i64, i64, i64, i64);
fn revision(m: &fs::Metadata) -> Revision {
    Revision(
        m.dev(),
        m.ino(),
        m.len(),
        m.mtime(),
        m.mtime_nsec(),
        m.ctime(),
        m.ctime_nsec(),
    )
}
/// A compaction that ran during a turn.
pub struct Cut {
    /// How many of the turn's messages were in the context when it ran.
    pub at: usize,
    /// Where the kept tail began in that context, counted from its start.
    pub first_kept: usize,
    /// How many messages that context held.
    pub context: usize,
    /// The `compactionSummary` message that replaced the rest.
    pub summary: Message,
}
impl Cut {
    fn row(&self) -> Value {
        let field = |name: &str| self.summary.fields.get(name).cloned();
        let mut row = json!({"type":"compaction","summary":field("summary"),"firstKeptEntryId":"",
            "tokensBefore":field("tokensBefore").or_else(|| field("tokens_before"))});
        if let Some(details) = field("details").filter(|d| !d.is_null()) {
            row["details"] = details;
        }
        // What the run remembered, so that the same turn saved again can be
        // told from one whose compaction changed. Python reads rows by key
        // and passes this one over, as it does `nativeOperation`.
        row[CUT] = json!({"firstKept": self.first_kept, "context": self.context});
        row
    }
}
/// The key of a compaction row that holds its cut's own indexes.
const CUT: &str = "nativeCut";
/// The key of an answer that replaced a failed answer it could not be saved
/// beside: the failed answer's ID.
const REPLACES: &str = "nativeReplaces";
/// Why a save was refused: the chat as it is now cannot be read as a history,
/// so a compaction cannot be placed in it. Nothing was written.
#[derive(Debug)]
struct Unreadable(io::Error);
impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the chat cannot be read as a history: {}", self.0)
    }
}
impl std::error::Error for Unreadable {}
fn unreadable(e: io::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, Unreadable(e))
}
/// Whether a save with compactions was refused only because the chat cannot
/// be read as a history, so no compaction can be placed in it. This is the
/// one refusal after which the same turn may be saved without its
/// compactions. A turn that differs from what is saved is never this.
pub fn unplaceable(e: &io::Error) -> bool {
    e.get_ref().is_some_and(|why| why.is::<Unreadable>())
}
/// A row that is an answer that failed (not one a person stopped): a request
/// leaves such an answer out.
fn is_refused(row: &Value) -> bool {
    row["type"] == "message"
        && row["message"]["role"] == "assistant"
        && row["message"]["stopReason"] == "error"
}
/// The saved row `id` if it is an answer that failed.
fn refused<'a>(entries: &'a [Value], id: &str) -> Option<&'a Value> {
    entries
        .iter()
        .rev()
        .find(|e| e["id"] == id)
        .filter(|row| is_refused(row))
}
#[cfg(test)]
pub(crate) static TRANSCRIPT_CUT: std::sync::OnceLock<&str> = std::sync::OnceLock::new();
pub struct Session {
    revision: Revision,
    identity: Value,
    committed_ids: HashSet<String>,
    path: PathBuf,
    pub header: Value,
    pub entries: Vec<Value>,
    pub recovered_tail: Option<PathBuf>,
    pub leaf: Option<String>,
    /// The last row this handle itself opened the chat with, chose or wrote:
    /// what its run has in its context. The reload inside a save does not
    /// move it, so a row another writer added is never it.
    seen: Option<String>,
    /// The rows of the chat this handle knows: those it opened the chat
    /// with (or chose a branch of), then each row it wrote. A position a
    /// run remembers counts in these rows. The reload inside a save does
    /// not add to it.
    known: Vec<String>,
    /// How many compactions the last save left out because rows the run
    /// never knew were in the chat.
    declined: usize,
    selected: bool,
    writable: bool,
    separator: bool,
    read_count: u64,
    /// Where a turn's copy of the file is made before it replaces the file.
    staging: Option<PathBuf>,
}
impl Session {
    pub fn create(path: &Path, cwd: &str, id: &str) -> io::Result<Self> {
        let bytes = line(&header(cwd, id)?)?;
        fs::create_dir_all(parent(path))?;
        let _lock = lock(path)?;
        publish(path, &bytes, false)?;
        Ok(Self::load(path, true, None)?.opened())
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    /// Make the copy that `append_transcript` writes in `dir`, a private folder
    /// on the same volume, so that an interrupted save leaves nothing beside
    /// the file. With `None`, or when the folder is gone, the copy is made
    /// beside the file.
    pub fn stage_in(&mut self, dir: Option<&Path>) {
        self.staging = dir.map(Path::to_owned);
    }
    pub fn read(path: &Path) -> io::Result<Self> {
        Ok(Self::load(path, false, None)?.opened())
    }
    pub fn open(path: &Path) -> io::Result<Self> {
        // Validate compatibility before creating a lock file. Re-read under the writer lock.
        let bytes = Self::bytes(path)?;
        Self::validate_header(&bytes)?;
        let _lock = lock(path)?;
        Ok(Self::load(path, true, None)?.opened())
    }
    fn bytes(path: &Path) -> io::Result<Vec<u8>> {
        let mut file = options().read(true).open(path)?;
        if !file.metadata()?.is_file() {
            return Err(invalid("not a session file"));
        }
        let mut bytes = vec![];
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    fn validate_header(bytes: &[u8]) -> io::Result<Value> {
        let raw = records(bytes)
            .find(|l| !l.iter().all(u8::is_ascii_whitespace))
            .ok_or_else(|| invalid("missing session header"))?;
        let row: Value =
            serde_json::from_slice(raw).map_err(|_| invalid("invalid session header"))?;
        if row["type"] != "session"
            || !matches!(row["version"].as_u64(), Some(1..=3))
            || ["id", "cwd"]
                .iter()
                .any(|k| row[k].as_str().is_none_or(str::is_empty))
        {
            return Err(invalid("incompatible session header"));
        }
        Ok(row)
    }
    /// A handle that has just read the chat knows the rows it opens with.
    fn opened(mut self) -> Self {
        self.known = self.context_ids();
        self
    }
    fn context_ids(&self) -> Vec<String> {
        let rows = self.history_entries().unwrap_or_default();
        rows.into_iter().map(|(id, _)| id).collect()
    }
    /// The rows of the chat this handle knows: the rows it opened the chat
    /// with, then every row it wrote itself. Rows another writer added since
    /// are never among them. A save that has to be repeated by another
    /// handle (a replay) passes this list to `append_turn_from`.
    pub fn known(&self) -> Vec<String> {
        self.known.clone()
    }
    /// How many compactions the last `append_turn` or `append_turn_from`
    /// left out because rows its run never knew were in the chat. The
    /// turn's messages were saved all the same.
    pub fn declined(&self) -> usize {
        self.declined
    }
    fn load(path: &Path, writable: bool, expected: Option<&Value>) -> io::Result<Self> {
        let bytes = Self::bytes(path)?;
        let header = Self::validate_header(&bytes)?;
        if expected.is_some_and(|prior| prior != &header) {
            return Err(invalid("session identity changed"));
        }
        let mut entries = vec![];
        let mut seen = HashSet::new();
        let mut recovered_tail = None;
        let mut offset = 0;
        let mut first = true;
        for (i, raw) in records(&bytes).enumerate() {
            let start = offset;
            offset += raw.len();
            if raw.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            if first {
                first = false;
                continue;
            }
            let corrupt = || invalid(format!("corrupt session at line {}", i + 1));
            let row: Value = match serde_json::from_slice(raw) {
                Ok(v) => v,
                Err(e)
                    if writable && e.is_eof() && !raw.ends_with(b"\n") && !raw.ends_with(b"\r") =>
                {
                    let partial = sibling(path, &format!(".truncated-{}.partial", unique()?));
                    publish(&partial, raw, false)?;
                    publish(path, &bytes[..start], true)?;
                    recovered_tail = Some(partial);
                    break;
                }
                Err(_) => return Err(corrupt()),
            };
            let id = row["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or_else(corrupt)?;
            if row["type"]
                .as_str()
                .is_none_or(|s| s.is_empty() || s == "session")
                || (!row["parentId"].is_null()
                    && !row["parentId"].as_str().is_some_and(|p| seen.contains(p)))
                || !seen.insert(id.to_owned())
            {
                return Err(corrupt());
            }
            entries.push(native_row(row));
        }
        let leaf = entries
            .last()
            .and_then(|v| v["id"].as_str())
            .map(str::to_owned);
        let separator =
            recovered_tail.is_none() && !bytes.ends_with(b"\n") && !bytes.ends_with(b"\r");
        Ok(Self {
            path: path.into(),
            identity: header.clone(),
            committed_ids: seen,
            header,
            entries,
            recovered_tail,
            seen: leaf.clone(),
            leaf,
            known: vec![],
            declined: 0,
            selected: false,
            writable,
            separator,
            read_count: bytes.len() as u64,
            staging: None,
            revision: revision(&fs::symlink_metadata(path)?),
        })
    }
    pub fn branch(&mut self, id: &str) -> io::Result<()> {
        if !self.committed_ids.contains(id) {
            return Err(invalid("unknown branch"));
        }
        self.leaf = Some(id.to_owned());
        self.seen = self.leaf.clone();
        self.known = self.context_ids();
        self.selected = true;
        Ok(())
    }
    /// Verify the private selection and revision instead of trusting public
    /// presentation fields. A stale handle must be reopened before lookup.
    pub(super) fn current_source(&self, session: &str, head: &str) -> bool {
        self.identity["id"] == session
            && self.seen.as_deref() == Some(head)
            && self.leaf == self.seen
            && fs::symlink_metadata(&self.path).is_ok_and(|m| revision(&m) == self.revision)
    }

    pub(super) fn original_source(&self) -> io::Result<Self> {
        let mut chat = Self::load(&self.path, false, Some(&self.identity))?;
        if chat.revision != self.revision {
            return Err(invalid("session changed during history lookup"));
        }
        chat.leaf = self.seen.clone();
        Ok(chat)
    }

    pub(super) fn lineage(&self) -> io::Result<Vec<&Value>> {
        let mut branch = vec![];
        let mut next = self.leaf.as_deref();
        for e in self.entries.iter().rev() {
            if let Some(id) = next
                && e["id"] == id
            {
                branch.push(e);
                next = e["parentId"].as_str();
            }
        }
        if next.is_some() {
            return Err(invalid("invalid ancestry"));
        }
        branch.reverse();
        Ok(branch)
    }
    fn message_row(message: &Message) -> io::Result<Value> {
        let mut data = serde_json::to_value(message)?;
        if !matches!(
            message.role.as_str(),
            "user" | "assistant" | "toolResult" | "bashExecution"
        ) {
            return Err(invalid("unsupported message role"));
        }
        translate(&mut data, true);
        if data["timestamp"].is_null() {
            data["timestamp"] = json!(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(io::Error::other)?
                    .as_millis()
            )
        }
        Ok(json!({"type":"message","message":data}))
    }
    pub fn append(&mut self, message: &Message) -> io::Result<String> {
        self.append_entry(Self::message_row(message)?)
    }
    /// Publish one settled turn as a unit. An identical retry after a missed
    /// acknowledgement is safe. The operation key must come from the SDK.
    pub fn append_transcript(&mut self, operation: &str, messages: &[Message]) -> io::Result<()> {
        self.append_turn(operation, messages, &[])
    }
    /// `append_transcript` for a turn that compacted: each cut becomes a
    /// compaction row between the messages before and after it, as Python
    /// writes it (`compaction_adapter.py:155-192`). Rows already saved under
    /// this operation must be the start of the turn: they are kept and only
    /// the rest is written, after the last row in the file, so a turn can be
    /// saved in steps. Anything else under a used name is refused.
    ///
    /// Two programs can write one chat. Whatever a run remembers of the chat
    /// is bound to rows by their IDs under the chat lock, never applied to
    /// the file by position alone: a cut's indexes count in the rows this
    /// handle knows (`known`), and if a row it never knew is in the chat as
    /// it opens now, the cut is left out (`declined`) and the turn's
    /// messages are saved without it. The chat then reopens with everything,
    /// and compacts again when it is next over the trigger.
    pub fn append_turn(
        &mut self,
        operation: &str,
        messages: &[Message],
        cuts: &[Cut],
    ) -> io::Result<()> {
        self.save_turn(operation, messages, cuts, None)
    }
    /// `append_turn` for a handle that did not run the turn (a replay after
    /// the program died): `known` is what `known()` gave the run when the
    /// turn began. Rows of this operation in the file always count as known.
    pub fn append_turn_from(
        &mut self,
        operation: &str,
        messages: &[Message],
        cuts: &[Cut],
        known: &[String],
    ) -> io::Result<()> {
        self.save_turn(operation, messages, cuts, Some(known))
    }
    fn save_turn(
        &mut self,
        operation: &str,
        messages: &[Message],
        cuts: &[Cut],
        known: Option<&[String]>,
    ) -> io::Result<()> {
        if !self.writable {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if self.header != self.identity
            || operation.is_empty()
            || operation.len() > 128
            || operation.contains(char::from(0))
        {
            return Err(invalid("invalid transcript identity"));
        }
        if messages.is_empty() && cuts.is_empty() {
            return Ok(());
        }
        if cuts.last().is_some_and(|c| c.at > messages.len())
            || cuts.windows(2).any(|pair| pair[0].at > pair[1].at)
            || cuts.iter().any(|c| c.summary.role != "compactionSummary")
        {
            return Err(invalid("invalid compaction position"));
        }
        // Rows in file order. A cut's row waits for the ID of its first kept row.
        let mut rows = vec![];
        let mut pending = cuts.iter().peekable();
        for (i, message) in messages.iter().enumerate() {
            while let Some(cut) = pending.next_if(|c| c.at == i) {
                rows.push((cut.row(), Some((cut.first_kept, cut.context))));
            }
            rows.push((Self::message_row(message)?, None));
        }
        rows.extend(pending.map(|cut| (cut.row(), Some((cut.first_kept, cut.context)))));
        let _lock = lock(&self.path)?;
        // Never publish mutable presentation snapshots. Re-read the authoritative
        // file under the same lock as Python writers, preserving unknown records.
        let mut current = Self::load(&self.path, true, Some(&self.identity))?;
        current.read_count += self.read_count;
        current.staging = self.staging.clone();
        current.seen = self.seen.clone();
        // Rows already saved for this operation must be the start of this
        // turn. They are kept, and only the rest is written.
        let prior = current
            .entries
            .iter()
            .filter(|row| row["nativeOperation"] == operation)
            .collect::<Vec<_>>();
        // The rows already saved must be the start of this turn, each at its
        // own place. A message must be the same message. A compaction that
        // is saved must be the one this call lists at that place, with the
        // same summary and the same indexes; one this call lists at a place
        // already written without it was left out then, and is never placed
        // afterwards. Only a call that lists no compaction at all passes
        // over the saved ones (the turn saved again without them). Anything
        // else is a different turn under a used name, and nothing is written.
        let conflict = || invalid("conflicting transcript replay");
        let mut sent = messages.iter();
        let mut records = prior.iter().peekable();
        let mut saved = 0;
        let mut declined = 0;
        for (row, cut) in &rows {
            if cut.is_none() && cuts.is_empty() {
                while records.next_if(|r| r["type"] == "compaction").is_some() {}
            }
            let Some(record) = records.peek() else { break };
            if cut.is_some() {
                if record["type"] == "compaction" {
                    // The kept row's ID was resolved when it was written. A
                    // row saved before the indexes were kept has none.
                    if ["type", "summary", "tokensBefore", "details"]
                        .iter()
                        .any(|key| record[key] != row[key])
                        || (!record[CUT].is_null() && record[CUT] != row[CUT])
                    {
                        return Err(conflict());
                    }
                    records.next();
                } else {
                    declined += 1;
                }
            } else {
                let mut expected = row["message"].clone();
                if sent
                    .next()
                    .is_some_and(|m| m.fields.get("timestamp").is_none_or(Value::is_null))
                {
                    expected["timestamp"] = record["message"]["timestamp"].clone();
                }
                if record["type"] != "message" || record["message"] != expected {
                    return Err(conflict());
                }
                records.next();
            }
            saved += 1;
        }
        if cuts.is_empty() {
            while records.next_if(|r| r["type"] == "compaction").is_some() {}
        }
        if records.next().is_some() {
            return Err(conflict());
        }
        // The failed answer the first row of a turn may replace: the last
        // row its run had. For this handle's own run that is the row it
        // opened the chat with or wrote last. For a replay it is the last
        // row of the run's list, and with no list there is none: what this
        // handle read when it opened the chat later says nothing about what
        // the lost run knew.
        let target = match known {
            Some(list) => list.last().cloned(),
            None => self.seen.clone(),
        };
        // The rows of this turn so far, in its own order: each one's ID and
        // whether it is a failed answer.
        let mut turn: Vec<(String, bool)> = prior
            .iter()
            .map(|row| (row["id"].as_str().unwrap_or_default().to_owned(), is_refused(row)))
            .collect();
        // A cut still to be written is placed only if every row of the chat
        // as it opens now is one the run knew: then the chat is the rows the
        // run counted in. Rows of this turn are its own.
        let stale = rows[saved..].iter().any(|(_, cut)| cut.is_some()) && {
            let mut mine: HashSet<&str> = known
                .unwrap_or(&self.known)
                .iter()
                .map(String::as_str)
                .collect();
            mine.extend(turn.iter().map(|(id, _)| id.as_str()));
            // The chat as the rows will be added to it: after a branch this
            // session chose, or after the last row of the file.
            let last = current.leaf.clone();
            if self.selected {
                current.leaf = self.leaf.clone();
            }
            let now = current.history_entries();
            current.leaf = last;
            now.map_err(unreadable)?
                .iter()
                .any(|(id, _)| !mine.contains(id.as_str()))
        };
        if stale {
            declined += rows[saved..].iter().filter(|(_, cut)| cut.is_some()).count();
            rows.retain({
                let mut place = 0;
                move |(_, cut)| {
                    place += 1;
                    place <= saved || cut.is_none()
                }
            });
        }
        if saved == rows.len() {
            current.known = std::mem::take(&mut self.known);
            current.declined = declined;
            *self = current;
            return Ok(());
        }
        let rows = rows.split_off(saved);
        // Each row follows the last row in the file, whoever wrote it, as
        // the reference does (`session_store.py:647-653`, `:226-238`): with
        // two writers the chat stays one chain and opens with both turns. A
        // branch this session chose is where its next row goes, once
        // (`:672`).
        if self.selected {
            current.branch(
                self.leaf
                    .as_deref()
                    .ok_or_else(|| invalid("missing branch"))?,
            )?
        }
        // The IDs of the context a cut counts in: the chat as it opens now,
        // then each row of this turn, then each cut's own result.
        let mut context: Vec<String> = match cuts {
            [] => vec![],
            _ => current
                .history_entries()
                .map_err(unreadable)?
                .into_iter()
                .map(|(id, _)| id)
                .collect(),
        };
        let dir = parent(&self.path);
        let mut name = self
            .path
            .file_name()
            .ok_or_else(|| invalid("invalid session path"))?
            .to_owned();
        name.push(STAGED);
        name.push(unique()?);
        let staged = |dir: &Path| {
            tempfile::Builder::new()
                .prefix(&name)
                .rand_bytes(0)
                .tempfile_in(dir)
        };
        let mut tmp = match current.staging.as_deref().map(staged) {
            // The private folder is gone. Beside the file is always possible.
            Some(Err(e)) if e.kind() == io::ErrorKind::NotFound => staged(dir)?,
            Some(made) => made?,
            None => staged(dir)?,
        };
        let mut source = options().read(true).open(&self.path)?;
        if revision(&source.metadata()?) != current.revision {
            return Err(invalid("session changed during publication"));
        }
        // Replacing the file must not narrow or widen who can read it.
        let owner = source.metadata()?;
        tmp.as_file().set_permissions(owner.permissions())?;
        if owner.uid() != tmp.as_file().metadata()?.uid() {
            std::os::unix::fs::fchown(tmp.as_file(), Some(owner.uid()), Some(owner.gid()))?;
        }
        current.read_count += io::copy(&mut source, &mut tmp)?;
        if current.separator {
            tmp.write_all(b"\n")?;
        }
        let mut wrote = vec![];
        for (mut row, cut) in rows {
            let id = loop {
                let id = unique()?[..8].to_owned();
                if current.committed_ids.insert(id.clone()) {
                    break id;
                }
            };
            // A failed answer that the run took out of its context and asked
            // again stays in the file on a side branch, so that the chat
            // reopens as the run had it: a request leaves a failed answer out
            // together with the question before it. Which failed answer this
            // row replaces is known by identity, never by position alone
            // (K1-OV-6): it is the row before it in this turn's own rows, and
            // it must still be the last row of the file; for the first row
            // of a turn it is the last row its run had (`target`). If
            // another writer or a settings row came between, nothing is
            // stepped over and the row follows the last row of the file, so
            // every row stays on the one chain.
            let replaces = match turn.last() {
                Some((before, failed)) => *failed && current.leaf.as_deref() == Some(before.as_str()),
                None => {
                    current.leaf.is_some()
                        && current.leaf == target
                        && current
                            .leaf
                            .as_deref()
                            .is_some_and(|leaf| refused(&current.entries, leaf).is_some())
                }
            };
            // The first row of a turn is an answer to the question its run's
            // failed answer left open, and that failed answer is no longer
            // the last row. The two are in different turns, so the row names
            // the failed answer it replaces, and the chat is read with the
            // answer in its place (`history_entries`).
            if turn.is_empty()
                && !replaces
                && cut.is_none()
                && row["message"]["role"] == "assistant"
                && let Some(failed) = target.as_deref()
                && refused(&current.entries, failed).is_some()
            {
                row[REPLACES] = json!(failed);
            }
            // The run compacted a context that ended before the failed answer
            // (an overflow recovery). Python hangs the compaction on the last
            // row of the context it compacted (`compaction_adapter.py:281-290`).
            if replaces
                && let Some((_, held)) = cut
                && (1..context.len()).contains(&held)
                && context[held..]
                    .iter()
                    .all(|id| refused(&current.entries, id).is_some())
            {
                current.leaf = Some(context[held - 1].clone());
                context.truncate(held);
            }
            // The answer that came when the same request was asked again (an
            // output-limit recovery, a retry, an overflow recovery without a
            // compaction) is saved beside the failed answer, under the same
            // row. Python saves it under the failed answer and loses the
            // question at the next start; that is not followed (K1-OV-4).
            if replaces && cut.is_none() && row["message"]["role"] == "assistant" {
                let ours = |id: &str| {
                    turn.is_empty() || turn.iter().any(|(own, failed)| *failed && own == id)
                };
                while let Some(failed) = current
                    .leaf
                    .as_deref()
                    .filter(|&leaf| ours(leaf))
                    .and_then(|leaf| refused(&current.entries, leaf))
                {
                    let before = failed["parentId"].as_str().map(str::to_owned);
                    if context.last() == current.leaf.as_ref() {
                        context.pop();
                    }
                    current.leaf = before;
                }
            }
            match cut {
                // The file holds less than the run compacted: another writer
                // changed this chat, and the index would name the wrong row.
                // Keep all the chat opens with now: name its earliest row.
                Some((first_kept, held)) if context.len() < held.max(first_kept) => {
                    let place = |id: &String| current.entries.iter().position(|e| e["id"] == **id);
                    let earliest = context.iter().min_by_key(|id| place(id));
                    row["firstKeptEntryId"] = json!(earliest.map_or("", String::as_str));
                    // The chat reopens in file order behind this row, and a
                    // later cut of the same turn counts in that order.
                    context.sort_by_cached_key(place);
                    context.insert(0, id.clone());
                }
                // The run kept nothing of its context. The file can hold
                // rows that context never had, such as a failed answer that
                // was taken out before the compaction: they are not kept.
                Some((first_kept, held)) if first_kept >= held => {
                    row["firstKeptEntryId"] = json!("");
                    context = vec![id.clone()];
                }
                Some((first_kept, _)) => {
                    // Python's empty ID matches no row: nothing is kept.
                    let kept = context.split_off(first_kept);
                    // The chat reopens from the named row in file order.
                    // Rows of two writers' turns are read turn by turn, not
                    // in file order, so the first kept row of the context
                    // need not be the earliest in the file: name the
                    // earliest, and every kept row is read again.
                    let place = |id: &&String| current.entries.iter().position(|e| e["id"] == ***id);
                    let earliest = kept.iter().min_by_key(place);
                    row["firstKeptEntryId"] = json!(earliest.map_or("", String::as_str));
                    context = std::iter::once(id.clone()).chain(kept).collect();
                }
                None if !cuts.is_empty() => context.push(id.clone()),
                None => {}
            }
            row["id"] = json!(id);
            row["timestamp"] = json!(timestamp()?);
            row["parentId"] = json!(current.leaf);
            row["nativeOperation"] = json!(operation);
            tmp.write_all(&line(&row)?)?;
            turn.push((id.clone(), is_refused(&row)));
            wrote.push(id.clone());
            current.seen = Some(id.clone());
            current.leaf = Some(id);
            current.entries.push(row);
            #[cfg(test)]
            if TRANSCRIPT_CUT.get() == Some(&"staged") {
                std::process::exit(71);
            }
        }
        tmp.as_file().sync_all()?;
        if revision(&fs::symlink_metadata(&self.path)?) != current.revision {
            return Err(invalid("session changed during publication"));
        }
        let published = tmp.persist(&self.path).map_err(|e| e.error)?;
        File::open(dir)?.sync_all()?;
        #[cfg(test)]
        if TRANSCRIPT_CUT.get() == Some(&"published") {
            std::process::exit(71);
        }
        current.revision = revision(&published.metadata()?);
        current.separator = false;
        current.selected = false;
        current.known = std::mem::take(&mut self.known);
        current.known.extend(wrote);
        current.declined = declined;
        *self = current;
        Ok(())
    }
    /// Save a compaction made outside a turn (a person's `/compact`).
    /// `context` is the rows it was made from: the IDs `history_entries`
    /// gave, in order. The summary and its kept row are only true of that
    /// context, so the row is written only if the chat still opens with it,
    /// read under the chat lock on the branch the row goes to. Rows another
    /// writer added after it are kept when the compaction keeps a row (they
    /// follow it). If the chat opens with anything else now (another writer
    /// chose a branch or compacted), or rows were added and the compaction
    /// keeps none, nothing is written and the save is refused; this handle
    /// then holds the chat as it is now, so the command can be given again.
    pub fn append_compaction(&mut self, row: Value, context: &[String]) -> io::Result<String> {
        self.append_compaction_guarded(row, context, || Ok(()))
    }
    /// Revalidate host permission after taking the journal lock and
    /// checking the latest history. The callback must not reenter the journal.
    pub fn append_compaction_guarded(
        &mut self,
        row: Value,
        context: &[String],
        permit: impl FnOnce() -> io::Result<()>,
    ) -> io::Result<String> {
        if row["type"] != "compaction" {
            return Err(invalid("invalid entry"));
        }
        let kept = row["firstKeptEntryId"].as_str().filter(|id| !id.is_empty());
        self.append_checked(row.clone(), |now: &Self| {
            let now = now.context_ids_checked()?;
            let grown = now.len() > context.len();
            if !now.starts_with(context)
                || kept.is_some_and(|id| !context.iter().any(|known| known == id))
                || (grown && kept.is_none() && !row["firstKeptEntryId"].is_null())
            {
                return Err(invalid("the chat changed while it was compacted"));
            }
            permit()
        })
    }
    fn context_ids_checked(&self) -> io::Result<Vec<String>> {
        Ok(self.history_entries()?.into_iter().map(|(id, _)| id).collect())
    }
    pub fn append_entry(&mut self, row: Value) -> io::Result<String> {
        self.append_checked(row, |_| Ok(()))
    }
    /// Persist the complete generation-override object for the active branch.
    /// The caller owns the provider/model schema; this session layer preserves
    /// the exact JSON object without interpreting routing or credentials.
    pub fn replace_generation_params(&mut self,expected:&Value,params:Value)->io::Result<String> {
        if !params.is_object() { return Err(invalid("invalid generation parameters")); }
        self.append_checked(json!({"type":"generation_params_change","params":params}),|live| {
            if &live.generation_params()?!=expected { return Err(invalid("generation parameters changed")); }
            Ok(())
        })
    }

    pub fn saved_thinking_level(&self)->io::Result<Option<String>> {
        Ok(self.lineage()?.into_iter().rev().find(|entry|entry["type"]=="thinking_level_change")
            .and_then(|entry|entry["thinkingLevel"].as_str()).map(str::to_owned))
    }

    pub fn append_generation_params_change(&mut self, params: Value) -> io::Result<String> {
        if !params.is_object() {
            return Err(invalid("generation parameters must be an object"));
        }
        self.append_entry(json!({"type":"generation_params_change","params":params}))
    }
    /// Return the most recent durable generation override object on the active
    /// branch. A session with no override has the Python-compatible empty map.
    pub fn generation_params(&self) -> io::Result<Value> {
        for row in self.lineage()?.into_iter().rev() {
            if row["type"] == "generation_params_change" {
                return row["params"].as_object().map(|_| row["params"].clone())
                    .ok_or_else(|| invalid("invalid generation parameters row"));
            }
        }
        Ok(json!({}))
    }
    /// `append_entry`, with a check of the chat as it is under the lock,
    /// after any reload, before a byte is written.
    fn append_checked(
        &mut self,
        mut row: Value,
        check: impl FnOnce(&Self) -> io::Result<()>,
    ) -> io::Result<String> {
        if !self.writable {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        if row["type"]
            .as_str()
            .is_none_or(|s| s.is_empty() || s == "session")
        {
            return Err(invalid("invalid entry"));
        }
        if row["type"] == "message"
            && !matches!(
                row["message"]["role"].as_str(),
                Some("user" | "assistant" | "toolResult" | "bashExecution")
            )
        {
            return Err(invalid("invalid message"));
        }
        // Public snapshots are for presentation. Never trust them to identify the file or authorize a parent.
        if self.header != self.identity
            || self
                .leaf
                .as_ref()
                .is_some_and(|id| !self.committed_ids.contains(id))
        {
            return Err(invalid("invalid session identity or parent"));
        }
        let _lock = lock(&self.path)?;
        if self.revision != revision(&fs::symlink_metadata(&self.path)?) {
            let mut current = Self::load(&self.path, true, Some(&self.header))?;
            current.read_count += self.read_count;
            current.staging = self.staging.clone();
            current.seen = self.seen.clone();
            if self.selected
                && let Some(id) = self.leaf.as_deref()
            {
                current.branch(id)?
            }
            current.known = std::mem::take(&mut self.known);
            current.declined = self.declined;
            *self = current;
        }
        check(self)?;
        let id = loop {
            let candidate = unique()?[..8].to_owned();
            if !self.committed_ids.contains(&candidate) {
                break candidate;
            }
        };
        row["id"] = json!(id);
        row["parentId"] = json!(self.leaf);
        row["timestamp"] = json!(timestamp()?);
        let mut payload = line(&row)?;
        if self.separator {
            payload.insert(0, b'\n')
        }
        let mut file = options().append(true).open(&self.path)?;
        if self.revision != revision(&file.metadata()?) {
            return Err(invalid("invalid session file"));
        }
        file.write_all(&payload)?;
        file.sync_all()?;
        self.committed_ids.insert(id.clone());
        self.leaf = Some(id.clone());
        self.seen = self.leaf.clone();
        self.known.push(id.clone());
        self.selected = false;
        self.separator = false;
        self.entries.push(row);
        self.revision = revision(&file.metadata()?);
        Ok(id)
    }
}

/// The names that differ between memory and the session file.
const NAMES: [(&str, &str); 19] = [
    ("stop_reason", "stopReason"),
    ("error_message", "errorMessage"),
    ("response_id", "responseId"),
    ("response_model", "responseModel"),
    ("tool_call_id", "toolCallId"),
    ("tool_name", "toolName"),
    ("is_error", "isError"),
    ("added_tool_names", "addedToolNames"),
    ("exit_code", "exitCode"),
    ("full_output_path", "fullOutputPath"),
    ("exclude_from_context", "excludeFromContext"),
    ("mime_type", "mimeType"),
    ("thought_signature", "thoughtSignature"),
    ("text_signature", "textSignature"),
    ("thinking_signature", "thinkingSignature"),
    ("cache_read", "cacheRead"),
    ("cache_write", "cacheWrite"),
    ("total_tokens", "totalTokens"),
    ("cache_write_1h", "cacheWrite1h"),
];
fn translate(value: &mut Value, to_disk: bool) {
    let Some(map) = value.as_object_mut() else {
        return;
    };
    // A renamed key keeps its place. Where a map has both names, the
    // translated one wins, as it did when the map was sorted.
    let renamed = |key: &str| {
        NAMES
            .iter()
            .find(|n| key == if to_disk { n.0 } else { n.1 })
            .map(|n| if to_disk { n.1 } else { n.0 })
    };
    if map.keys().any(|k| renamed(k).is_some()) {
        let old = std::mem::take(map);
        let shadowed: Vec<&str> = old.keys().filter_map(|k| renamed(k)).collect();
        for (key, v) in &old {
            match renamed(key) {
                Some(to) => map.insert(to.into(), v.clone()),
                None if shadowed.contains(&key.as_str()) => None,
                None => map.insert(key.clone(), v.clone()),
            };
        }
    }
    if let Some(Value::Array(blocks)) = map.get_mut("content") {
        for block in blocks {
            translate(block, to_disk)
        }
    }
    if let Some(usage) = map.get_mut("usage") {
        translate(usage, to_disk)
    }
}
impl Session {
    pub fn history(&self) -> io::Result<Vec<Message>> {
        Ok(self.history_entries()?.into_iter().map(|(_, m)| m).collect())
    }
    /// The history with the ID of the row each message came from.
    pub fn history_entries(&self) -> io::Result<Vec<(String, Message)>> {
        let branch = self.lineage()?;
        let mut selected = vec![];
        if let Some(i) = branch.iter().rposition(|e| {
            e["type"] == "compaction" && e["summary"].as_str().is_some_and(|s| !s.is_empty())
        }) {
            let cut = branch[i];
            selected.push(cut);
            let start = if cut["firstKeptEntryId"].is_null() {
                0
            } else {
                branch[..i]
                    .iter()
                    .position(|e| e["id"] == cut["firstKeptEntryId"])
                    .unwrap_or(i)
            };
            selected.extend_from_slice(&branch[start..i]);
            selected.extend_from_slice(&branch[i + 1..]);
        } else {
            selected = branch
        }
        // A failed answer that its own turn replaced is not part of the chat:
        // the run took it out of its context and asked again. Where the
        // answer could not be saved beside it (a settings row or another
        // writer's rows came between, or the file is older than that rule),
        // both are on the chain. The chat is then read with the answer, and
        // the rest of the answer's turn, in the failed answer's place: the
        // question is read with its answer, whatever another writer saved
        // between them. Which rows replaced it is known by identity: a later
        // row of the same turn that is an answer, with no question of that
        // turn between, or the row that names it. Rows that name no turn
        // (Python's) are read as they are.
        let message = |e: &Value| e["type"] == "message";
        let replacement = |i: usize| -> Option<usize> {
            let row: &Value = selected[i];
            let turn = row["nativeOperation"].as_str().filter(|_| is_refused(row))?;
            let later = selected[i + 1..].iter().position(|e| {
                message(e) && (e["nativeOperation"] == turn || e[REPLACES] == row["id"])
            })?;
            Some(i + 1 + later).filter(|j| selected[*j]["message"]["role"] == "assistant")
        };
        let mut order = Vec::with_capacity(selected.len());
        let mut placed = vec![false; selected.len()];
        // Rows still to be read, last first; a replaced row's place is taken
        // by the rows of the turn that replaced it.
        let mut next: Vec<usize> = (0..selected.len()).rev().collect();
        while let Some(i) = next.pop() {
            if std::mem::replace(&mut placed[i], true) {
                continue;
            }
            let Some(first) = replacement(i) else {
                order.push(selected[i]);
                continue;
            };
            let turn = &selected[first]["nativeOperation"];
            let rest = (first..selected.len()).filter(|j| {
                *j == first || (turn.is_string() && message(selected[*j]) && selected[*j]["nativeOperation"] == *turn)
            });
            next.extend(rest.filter(|j| !placed[*j]).collect::<Vec<_>>().into_iter().rev());
        }
        let selected = order;
        let mut history = vec![];
        let mut calls = HashSet::new();
        for entry in selected {
            let mut data = match entry["type"].as_str() {
                Some("message") => entry["message"].clone(),
                Some("branch_summary" | "compaction") if entry["summary"].is_string() => {
                    json!({"role":if entry["type"]=="compaction"{"compactionSummary"}else{"branchSummary"},"summary":entry["summary"],"tokens_before":entry["tokensBefore"],"from_id":entry["fromId"],"details":entry["details"]})
                }
                Some("custom_message") => {
                    json!({"role":"custom","custom_type":entry["customType"],"content":entry["content"],"display":entry["display"],"details":entry["details"]})
                }
                _ => continue,
            };
            translate(&mut data, false);
            if data["role"] == "assistant"
                && let Some(blocks) = data["content"].as_array()
            {
                for block in blocks {
                    if block["type"] == "toolCall"
                        && let Some(id) = block["id"].as_str()
                    {
                        calls.insert(id.to_owned());
                    }
                }
            }
            let id = entry["id"].as_str().unwrap_or_default().to_owned();
            history.push((id, serde_json::from_value::<Message>(data)?));
        }
        history.retain(|(_, m)| {
            m.role != "toolResult"
                || m.fields
                    .get("tool_call_id")
                    .and_then(Value::as_str)
                    .is_none_or(|id| id.is_empty() || calls.contains(id))
        });
        Ok(history)
    }
    pub fn export(&self, path: &Path) -> io::Result<()> {
        // Exports never replace existing files, including hard links to live sessions.
        let mut bytes = exported(&header(
            self.header["cwd"].as_str().unwrap_or_default(),
            self.header["id"].as_str().unwrap_or_default(),
        )?)?;
        for row in self.lineage()? {
            bytes.extend(exported(row)?)
        }
        publish(path, &bytes, false)
    }
    pub fn fork(&self, path: &Path, id: &str) -> io::Result<()> {
        if self.leaf.is_none() || self.header["id"] == id {
            return Err(invalid("invalid fork"));
        }
        let mut h = header(self.header["cwd"].as_str().unwrap_or_default(), id)?;
        h["parentSession"] = json!(self.path);
        let mut bytes = line(&h)?;
        let mut previous = Value::Null;
        let mut labels = HashMap::new();
        for row in &self.entries {
            if row["type"] == "label"
                && let Some(target) = row["targetId"].as_str()
            {
                labels.insert(target, row);
            }
        }
        let mut retained = vec![];
        for row in self
            .lineage()?
            .into_iter()
            .filter(|row| row["type"] != "label")
        {
            let mut copy = row.clone();
            copy["parentId"] = previous;
            previous = copy["id"].clone();
            bytes.extend(line(&copy)?);
            if let Some(label) = previous.as_str().and_then(|k| labels.get(k))
                && label["label"].as_str().is_some_and(|s| !s.is_empty())
            {
                retained.push((*label).clone())
            }
        }
        for mut row in retained {
            row["id"] = json!(unique()?);
            row["parentId"] = previous;
            previous = row["id"].clone();
            bytes.extend(line(&row)?)
        }
        fs::create_dir_all(parent(path))?;
        let _lock = lock(path)?;
        if path.try_exists()? {
            return Err(io::ErrorKind::AlreadyExists.into());
        }
        let manifest = sibling(path, ".artifacts.jsonl");
        publish(&manifest, &[], false)?;
        if let Err(e) = publish(path, &bytes, false) {
            if e.kind() == io::ErrorKind::AlreadyExists || !path.exists() {
                let _ = fs::remove_file(manifest);
            }
            return Err(e);
        }
        Ok(())
    }
}

#[derive(Debug)]
pub struct Summary {
    pub id: String,
    pub path: PathBuf,
    pub cwd: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub preview: String,
    pub modified: SystemTime,
    pub created_at: String,
    stat: fs::Metadata,
}
/// Rebuild the catalog directly from JSONL so a missing or stale Python cache never hides a session.
pub fn catalog(root: &Path) -> io::Result<Vec<Summary>> {
    Ok(scan(root)?.0)
}
fn scan(root: &Path) -> io::Result<(Vec<Summary>, Vec<PathBuf>)> {
    let mut rows = vec![];
    let mut errors = vec![];
    if !root.try_exists()? {
        return Ok((rows, errors));
    }
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            let path = entry.path();
            if kind.is_dir() {
                // SDK journals are private to a running or interrupted owner.
                if !entry
                    .file_name()
                    .to_string_lossy()
                    .contains(".jsonl.native-")
                {
                    stack.push(path);
                }
                continue;
            }
            if !kind.is_file()
                || path.extension().is_none_or(|e| e != "jsonl")
                || entry
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".artifacts.jsonl")
            {
                continue;
            }
            let stat = entry.metadata()?;
            let session = match Session::read(&path) {
                Ok(s) => s,
                Err(_) => {
                    errors.push(path);
                    continue;
                }
            };
            let mut row = Summary {
                id: session.header["id"].as_str().unwrap_or_default().into(),
                cwd: session.header["cwd"].as_str().unwrap_or_default().into(),
                path,
                name: None,
                model: None,
                preview: String::new(),
                modified: stat.modified()?,
                created_at: session.header["timestamp"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                stat,
            };
            for e in session.entries {
                match e["type"].as_str() {
                    Some("session_info") => {
                        row.name = e["name"]
                            .as_str()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    }
                    Some("model_change") => {
                        if let (Some(p), Some(m)) = (e["provider"].as_str(), e["modelId"].as_str())
                        {
                            row.model = Some(format!("{p}/{m}"))
                        }
                    }
                    Some("message") if e["message"]["role"] == "user" => {
                        let content = &e["message"]["content"];
                        let text = if let Some(blocks) = content.as_array() {
                            blocks
                                .iter()
                                .filter(|b| b["type"] == "text")
                                .filter_map(|b| b["text"].as_str())
                                .collect::<Vec<_>>()
                                .join(" ")
                        } else {
                            content.as_str().unwrap_or_default().into()
                        };
                        let normalized = text.split_whitespace().collect::<Vec<_>>().join(" ");
                        row.preview = normalized.chars().take(120).collect();
                        if normalized.chars().count() > 120 {
                            row.preview.push_str("...")
                        }
                    }
                    _ => (),
                }
            }
            rows.push(row);
        }
    }
    rows.sort_by(|a, b| b.modified.cmp(&a.modified).then(b.path.cmp(&a.path)));
    Ok((rows, errors))
}

/// Explicitly reconcile Python's disposable index. Invalid files are reported,
/// never repaired or removed by a catalog operation.
pub fn reindex(root: &Path) -> io::Result<Vec<PathBuf>> {
    use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
    let root = root.canonicalize()?;
    let mut db = Connection::open_with_flags(
        root.join("catalog.sqlite3"),
        OpenFlags::default() | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(io::Error::other)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(io::Error::other)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS metadata(key TEXT PRIMARY KEY,value TEXT NOT NULL);",
    )
    .map_err(io::Error::other)?;
    let version: Option<String> = tx
        .query_row(
            "SELECT value FROM metadata WHERE key='schema_version'",
            [],
            |r| r.get(0),
        )
        .optional()
        .map_err(io::Error::other)?;
    if version.as_deref().is_some_and(|v| v != "1") {
        return Err(invalid("incompatible session index"));
    }
    tx.execute_batch("INSERT OR IGNORE INTO metadata VALUES('schema_version','1');
 CREATE TABLE IF NOT EXISTS sessions(path TEXT PRIMARY KEY,session_id TEXT NOT NULL,cwd TEXT NOT NULL,created_at TEXT NOT NULL,modified_ns INTEGER NOT NULL,size_bytes INTEGER NOT NULL,device INTEGER NOT NULL,inode INTEGER NOT NULL,name TEXT,preview TEXT NOT NULL,model TEXT);
 CREATE INDEX IF NOT EXISTS sessions_cwd_idx ON sessions(cwd);
 CREATE INDEX IF NOT EXISTS sessions_id_idx ON sessions(session_id);
 CREATE INDEX IF NOT EXISTS sessions_modified_idx ON sessions(modified_ns DESC);").map_err(io::Error::other)?;
    let (rows, errors) = scan(&root)?;
    let existing = tx
        .prepare("SELECT path FROM sessions")
        .and_then(|mut stmt| {
            stmt.query_map([], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()
        })
        .map_err(io::Error::other)?;
    for path in existing {
        let p = Path::new(&path);
        if p.starts_with(&root) && (!p.try_exists()? || errors.contains(&p.to_path_buf())) {
            tx.execute("DELETE FROM sessions WHERE path=?1", [path])
                .map_err(io::Error::other)?;
        }
    }
    for row in rows {
        let meta = &row.stat;
        let modified = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());
        let path = row
            .path
            .to_str()
            .ok_or_else(|| invalid("invalid path encoding"))?;
        tx.execute("INSERT OR REPLACE INTO sessions(path,session_id,cwd,created_at,modified_ns,size_bytes,device,inode,name,preview,model)
 VALUES(?1,?2,?3,coalesce(strftime('%Y-%m-%dT%H:%M:%fZ',?4),strftime('%Y-%m-%dT%H:%M:%fZ',?5/1000000000,'unixepoch')),?5,?6,?7,?8,?9,?10,?11)",params![path,row.id,row.cwd,row.created_at,modified,meta.len() as i64,meta.dev() as i64,meta.ino() as i64,row.name,row.preview,row.model]).map_err(io::Error::other)?;
    }
    tx.commit().map_err(io::Error::other)?;
    Ok(errors)
}

impl Session {
    /// Number of JSONL bytes loaded into snapshots by this handle.
    pub fn bytes_read(&self) -> u64 {
        self.read_count
    }
}

/// The caller supplies the existing profile's sessions directory.
pub fn workspace_path(root: &Path, cwd: &Path, id: &str) -> io::Result<PathBuf> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_'))
    {
        return Err(invalid("invalid session id"));
    }
    let resolved = cwd.canonicalize()?;
    let safe = resolved
        .to_str()
        .ok_or_else(|| invalid("invalid workspace encoding"))?
        .trim_start_matches(['/', '\\'])
        .replace(['/', '\\', ':'], "-");
    let stamp = timestamp()?.replace([':', '.'], "-");
    Ok(root
        .join(format!("--{safe}--"))
        .join(format!("{stamp}_{id}.jsonl")))
}

/// Resolve a session ID, preferring the exact workspace. None means continue the latest local session.
pub fn resolve(root: &Path, cwd: &Path, id: Option<&str>) -> io::Result<PathBuf> {
    let cwd = cwd.canonicalize()?;
    let rows = catalog(root)?;
    let local = |r: &Summary| Path::new(&r.cwd) == cwd;
    let Some(id) = id else {
        return rows
            .into_iter()
            .find(local)
            .map(|r| r.path)
            .ok_or(io::ErrorKind::NotFound.into());
    };
    let matches = rows.iter().filter(|r| r.id == id);
    for local_only in [true, false] {
        let mut candidates = matches.clone().filter(|r| !local_only || local(r));
        if let Some(found) = candidates.next() {
            if candidates.next().is_some() {
                return Err(invalid("ambiguous session id"));
            }
            return Ok(found.path.clone());
        }
    }
    Err(io::ErrorKind::NotFound.into())
}
