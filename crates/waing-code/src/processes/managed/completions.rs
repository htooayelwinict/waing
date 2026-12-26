//! Python ProcessCompletionStore v1. Only terminal data crosses an app restart.
//! The workspace digest and origin are the persistent scope, never a live handle.
use super::*;
use rusqlite::{Connection, OpenFlags, params};
use rustix::fs::OFlags;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    time::{SystemTime, UNIX_EPOCH},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const MAX: usize = 64 * 1024 * 1024;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS store_meta (
 id INTEGER PRIMARY KEY CHECK (id=1), schema_version INTEGER NOT NULL,
 total_output_bytes INTEGER NOT NULL, record_count INTEGER NOT NULL);
INSERT OR IGNORE INTO store_meta VALUES(1,1,0,0);
CREATE TABLE IF NOT EXISTS completions (
 workspace_digest TEXT NOT NULL, origin TEXT NOT NULL CHECK(origin IN ('agent','user')),
 session_id TEXT NOT NULL, state TEXT NOT NULL, exit_code INTEGER,
 output_size INTEGER NOT NULL CHECK(output_size>=0), total_lines INTEGER NOT NULL CHECK(total_lines>=0),
 elapsed_ms INTEGER NOT NULL CHECK(elapsed_ms>=0), completed_at REAL NOT NULL,
 launch_session_id TEXT, failure_code TEXT, tty INTEGER NOT NULL CHECK(tty IN (0,1)),
 relative_output_path TEXT NOT NULL, PRIMARY KEY(workspace_digest,origin,session_id));
CREATE INDEX IF NOT EXISTS completions_completed_at ON completions(completed_at,session_id);";

fn directory(path: &Path, create: bool) -> Result<()> {
    if create
        && let Err(e) = fs::DirBuilder::new().mode(0o700).create(path)
        && e.kind() != std::io::ErrorKind::AlreadyExists
    {
        return Err(e.into());
    }
    if !path.symlink_metadata()?.is_dir() {
        return Err("invalid directory".into());
    }
    Ok(())
}

fn file(path: &Path, create: bool) -> Result<File> {
    let f = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 {
        return Err("invalid file".into());
    }
    Ok(f)
}

// Python SessionFileLock uses flock on this same sibling. Keep publication,
// pruning and the startup sweep mutually exclusive across implementations.
fn writer(root: &Path) -> Result<File> {
    directory(root, true)?;
    let lock = file(&root.join("index.sqlite3.lock"), true)?;
    lock.lock()?;
    Ok(lock)
}

pub(super) fn initialize(agent: &Path) -> Result<PathBuf> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(agent)?;
    let root = agent.canonicalize()?.join("process-results");
    let _guard = writer(&root)?;
    let db = index(&root, true)?;
    // A failed scan must never invalidate the index or stop new writes.
    let _ = cleanup(&root, &db);
    Ok(root)
}

fn cleanup(root: &Path, db: &Connection) -> Result<()> {
    use rustix::fs::{AtFlags, Dir, Mode, open, openat, unlinkat};
    use std::collections::HashSet;
    let indexed = db
        .prepare("SELECT relative_output_path FROM completions")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let objects = open(root.join("objects"), flags, Mode::empty())?;
    for entry in Dir::read_from(&objects)? {
        let entry = entry?;
        let Ok(digest) = entry.file_name().to_str() else {
            continue;
        };
        if !hex(digest, 64) {
            continue;
        }
        let Ok(dir) = openat(&objects, digest, flags, Mode::empty()) else {
            continue;
        };
        for item in Dir::read_from(&dir)? {
            let item = item?;
            let Ok(name) = item.file_name().to_str() else {
                continue;
            };
            let Some((id, nonce)) = name.strip_suffix(".log").and_then(|s| s.split_once('-'))
            else {
                continue;
            };
            if !valid_id(id)
                || !hex(nonce, 32)
                || indexed.contains(&format!("objects/{digest}/{name}"))
            {
                continue;
            }
            let Ok(fd) = openat(
                &dir,
                name,
                OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK,
                Mode::empty(),
            ) else {
                continue;
            };
            let meta = File::from(fd).metadata()?;
            if meta.is_file()
                && meta.nlink() == 1
                && meta
                    .modified()?
                    .elapsed()
                    .is_ok_and(|age| age >= Duration::from_secs(3600))
            {
                let _ = unlinkat(&dir, name, AtFlags::empty());
            }
        }
    }
    Ok(())
}

fn index(root: &Path, write: bool) -> Result<Connection> {
    directory(root, write)?;
    directory(&root.join("objects"), write)?;
    let path = root.join("index.sqlite3");
    let _index = file(&path, write)?;
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(Duration::from_secs(5))?;
    if write {
        db.execute_batch(SCHEMA)?;
    }
    if db.query_row(
        "SELECT schema_version FROM store_meta WHERE id=1",
        [],
        |r| r.get::<_, i64>(0),
    )? != 1
    {
        return Err("unknown schema".into());
    }
    Ok(db)
}

fn scope(owner: &Owner) -> (String, &'static str) {
    (
        format!("{:x}", Sha256::digest(owner.workspace.as_bytes())),
        match owner.origin {
            Origin::Agent => "agent",
            Origin::User => "user",
        },
    )
}

fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn object(root: &Path, digest: &str, id: &str, relative: &str) -> Option<PathBuf> {
    let nonce = relative
        .strip_prefix(&format!("objects/{digest}/{id}-"))?
        .strip_suffix(".log")?;
    if !hex(digest, 64) || !valid_id(id) || !hex(nonce, 32) {
        return None;
    }
    directory(&root.join("objects").join(digest), false).ok()?;
    Some(root.join(relative))
}

pub(super) struct Save {
    pub root: PathBuf,
    pub keys: Keys,
    pub tty: bool,
}

impl Save {
    pub fn persist(&self, p: &Child, elapsed: u64) -> Result<()> {
        let state = match p.state {
            State::Exited(_) => "exited",
            State::Failed => "failed",
            State::Terminated => "terminated",
            State::TimedOut => "timed_out",
            _ => return Err("not settled".into()),
        };
        let mut text = p.text().to_owned();
        // Preserve byte cursors across recovery. Never persist a key, even if
        // the replacement itself happens to contain another protected value.
        let keys = (self.keys)();
        for key in keys.iter().filter(|k| !k.is_empty()) {
            if text.contains(key) {
                text = text.replace(key, &"*".repeat(key.len()));
            }
        }
        if text.len() > MAX || keys.iter().any(|k| !k.is_empty() && text.contains(k)) {
            return Err("unsafe output".into());
        }
        let (digest, origin) = scope(&p.owner);
        let _guard = writer(&self.root)?;
        let mut db = index(&self.root, true)?;
        let dir = self.root.join("objects").join(&digest);
        directory(&dir, true)?;
        let mut nonce = [0u8; 16];
        File::open("/dev/urandom")?.read_exact(&mut nonce)?;
        let relative = format!(
            "objects/{digest}/{}-{:032x}.log",
            p.id,
            u128::from_be_bytes(nonce)
        );
        let mut temp = tempfile::NamedTempFile::new_in(&dir)?;
        temp.write_all(text.as_bytes())?;
        temp.as_file().sync_all()?;
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs_f64();
        let failure = if p.limited {
            Some("output_limit")
        } else if p.input_lost() {
            Some("input_failure")
        } else {
            None
        };
        let tx = db.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute("INSERT INTO completions (workspace_digest,origin,session_id,state,exit_code,output_size,total_lines,elapsed_ms,completed_at,launch_session_id,failure_code,tty,relative_output_path)
            VALUES(?,?,?,?,?,?,?,?,?,NULL,?,?,?)",params![digest,origin,p.id,state,p.exit_code(),text.len() as i64,text.split_terminator('\n').count() as i64,i64::try_from(elapsed)?,now,failure,self.tty,relative])?;
        let keep = tx.last_insert_rowid();
        let mut stale = Vec::new();
        let (mut bytes, mut count): (i64, i64) = tx.query_row(
            "SELECT total_output_bytes,record_count FROM store_meta WHERE id=1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        bytes = bytes.checked_add(text.len() as i64).ok_or("size")?;
        count = count.checked_add(1).ok_or("count")?;
        loop {
            use rusqlite::OptionalExtension;
            let row=tx.query_row("SELECT rowid,workspace_digest,session_id,relative_output_path,output_size FROM completions WHERE rowid!=? AND (completed_at<=? OR ?) ORDER BY completed_at,session_id LIMIT 1",
            params![keep,now-604800.,bytes>256*1024*1024||count>10000],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,i64>(4)?))).optional()?;
            let Some((row, d, id, path, size)) = row else {
                break;
            };
            if let Some(path) = object(&self.root, &d, &id, &path) {
                stale.push(path)
            }
            tx.execute("DELETE FROM completions WHERE rowid=?", [row])?;
            bytes = bytes.checked_sub(size).ok_or("size")?;
            count = count.checked_sub(1).ok_or("count")?;
        }
        tx.execute(
            "UPDATE store_meta SET total_output_bytes=?,record_count=? WHERE id=1",
            params![bytes, count],
        )?;
        temp.into_temp_path()
            .persist_noclobber(self.root.join(&relative))?;
        if let Err(e) = File::open(dir)
            .and_then(|f| f.sync_all())
            .map_err(Box::<dyn std::error::Error>::from)
            .and_then(|_| Ok(tx.commit()?))
        {
            let _ = fs::remove_file(self.root.join(relative));
            return Err(e.into());
        }
        for path in stale {
            let _ = fs::remove_file(path);
        }
        Ok(())
    }
}

#[cfg(test)]
thread_local!(static READ:std::cell::Cell<usize>=const { std::cell::Cell::new(0) });

fn range(f: &File, start: usize, len: usize) -> Result<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    let mut bytes = vec![0; len];
    f.read_exact_at(&mut bytes, start as u64)?;
    #[cfg(test)]
    READ.set(READ.get() + len);
    Ok(bytes)
}

fn read_page(
    f: &File,
    size: usize,
    cursor: usize,
    max: usize,
    wait: bool,
) -> Result<(String, usize, Option<usize>)> {
    #[cfg(test)]
    READ.set(0);
    // Check one byte before selecting the window. A cursor inside a scalar
    // recovers the terminal tail, just like an out-of-range cursor.
    let continuation = |b: u8| b & 0xc0 == 0x80;
    let invalid = cursor > size || (cursor < size && continuation(range(f, cursor, 1)?[0]));
    if wait || invalid {
        // Keep a preceding newline, a trailing newline and enough slack to
        // align the beginning of the window to a UTF-8 boundary.
        let start = size.saturating_sub(PAGE + 6);
        let bytes = range(f, start, size - start)?;
        let skip = if start > 0 {
            bytes
                .iter()
                .take(3)
                .take_while(|&&b| continuation(b))
                .count()
        } else {
            0
        };
        let text = std::str::from_utf8(&bytes[skip..])?;
        return Ok((
            terminal_tail(text).to_owned(),
            size,
            invalid.then_some(cursor),
        ));
    }
    let mut bytes = range(f, cursor, max.min(size - cursor))?;
    if let Err(e) = std::str::from_utf8(&bytes) {
        if e.error_len().is_some() || cursor + bytes.len() == size {
            return Err(e.into());
        }
        bytes.truncate(e.valid_up_to());
    }
    let next = cursor + bytes.len();
    Ok((String::from_utf8(bytes)?, next, None))
}

pub(super) fn load(
    root: &Path,
    owner: &Owner,
    id: &str,
    page: Option<(usize, usize, bool)>,
) -> Result<Snapshot> {
    if !valid_id(id) || owner.app.is_empty() {
        return Err("invalid identity".into());
    }
    let db = index(root, false)?;
    let (mut snapshot, f) = metadata(&db, root, owner, id)?;
    let size = snapshot.size;
    let (output, next, recovered) = match page {
        Some((cursor, max, wait)) => read_page(&f, size, cursor, max, wait)?,
        None => (String::from_utf8(range(&f, 0, size)?)?, size, None),
    };
    snapshot.output = output;
    snapshot.next = next;
    snapshot.recovered = recovered;
    Ok(snapshot)
}

pub(super) fn inspect(root: &Path, owner: &Owner, ids: &[&str]) -> Vec<(String, Snapshot)> {
    if owner.app.is_empty() || ids.is_empty() || ids.len() > 64 {
        return Vec::new();
    }
    let Ok(db) = index(root, false) else {
        return Vec::new();
    };
    // Metadata is optional. Avoid waiting on a writer for every handle.
    if db.busy_timeout(Duration::ZERO).is_err() {
        return Vec::new();
    }
    ids.iter()
        .filter(|id| valid_id(id))
        .filter_map(|id| {
            let (snapshot, _) = metadata(&db, root, owner, id).ok()?;
            Some((id.to_string(), snapshot))
        })
        .collect()
}

fn metadata(db: &Connection, root: &Path, owner: &Owner, id: &str) -> Result<(Snapshot, File)> {
    let (digest, origin) = scope(owner);
    let (state,exit,size,failure,path):(String,Option<i32>,i64,Option<String>,String)=db.query_row(
        "SELECT state,exit_code,output_size,failure_code,relative_output_path FROM completions WHERE workspace_digest=? AND origin=? AND session_id=?",
        params![digest,origin,id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?)))?;
    let size = usize::try_from(size)?;
    let state = match state.as_str() {
        "exited" => State::Exited(exit.ok_or("missing exit")?),
        "timed_out" => State::TimedOut,
        "terminated" => State::Terminated,
        "failed" => State::Failed,
        _ => return Err("invalid state".into()),
    };
    let f = file(&object(root, &digest, id, &path).ok_or("bad path")?, false)?;
    if size > MAX || f.metadata()?.len() != size as u64 {
        return Err("invalid size".into());
    }
    Ok((
        Snapshot {
            state,
            durable_output: true,
            exit,
            output: String::new(),
            size,
            next: size,
            limited: failure.as_deref() == Some("output_limit"),
            input_lost: failure.as_deref() == Some("input_failure"),
            recovered: None,
        },
        f,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn durable_reopen_only_matches_workspace_and_origin_and_never_controls_a_transport() {
        let profile = tempfile::tempdir().unwrap();
        let cwd = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let id = "proc_00000000000000000000000000000001";
        let abort = AtomicBool::new(false);
        let open = |path: &Path| {
            Service::new(path, Path::new("/bin/bash"))
                .unwrap()
                .with_completions(profile.path())
        };
        let service = open(cwd.path());
        let args = json!({"session_id":id,"action":"poll","cursor":0});
        service
            .launch(
                "first",
                id,
                &json!({"command":"printf 'report\\n'"}),
                &abort,
            )
            .unwrap();
        assert!(service.control("second", &args, &abort).is_err());
        drop(service);
        let reopened = open(&cwd.path().join("."));
        let root = profile
            .path()
            .canonicalize()
            .unwrap()
            .join("process-results");
        assert_eq!(
            load(&root, &reopened.owner("second"), id, None)
                .unwrap()
                .output,
            "report\n"
        );
        let mut owner = reopened.owner("second");
        owner.origin = Origin::User;
        assert!(load(&root, &owner, id, None).is_err());
        assert!(open(other.path()).control("second", &args, &abort).is_err());
        assert_eq!(
            reopened.control("second", &args, &abort).unwrap().output,
            "report\n"
        );
        for action in ["kill", "write", "resize", "interrupt", "terminate"] {
            assert!(
                reopened
                    .control("second", &json!({"action":action,"session_id":id}), &abort)
                    .is_err()
            );
        }
        let path: String = index(&root, false)
            .unwrap()
            .query_row("SELECT relative_output_path FROM completions", [], |r| {
                r.get(0)
            })
            .unwrap();
        let path = root.join(path);
        assert_eq!(path.metadata().unwrap().mode() & 0o777, 0o600);
        fs::remove_file(&path).unwrap();
        let external = other.path().join("external");
        fs::write(&external, "secret\n").unwrap();
        std::os::unix::fs::symlink(external, path).unwrap();
        assert!(reopened.completed_output("second", id).is_none());
    }

    #[test]
    fn durable_poll_and_tail_bound_reads_on_large_output() {
        let profile = tempfile::tempdir().unwrap();
        let open = || {
            Service::new(profile.path(), Path::new("/bin/bash"))
                .unwrap()
                .with_completions(profile.path())
        };
        let id = "proc_00000000000000000000000000000002";
        let abort = AtomicBool::new(false);
        let launched = open()
            .launch(
                "first",
                id,
                &json!({"command":"printf '%0200000d\\nend\\n' 0"}),
                &abort,
            )
            .unwrap();
        assert_eq!(launched.output, "end");
        let reopened = open();
        let poll = reopened
            .control(
                "next",
                &json!({"action":"poll","session_id":id,"cursor":1,"max_bytes":1024}),
                &abort,
            )
            .unwrap();
        assert_eq!(poll.next, 1025);
        assert!(READ.get() <= 1028, "poll read {} bytes", READ.get());
        let tail = reopened
            .control(
                "next",
                &json!({"action":"wait","session_id":id,"cursor":0}),
                &abort,
            )
            .unwrap();
        assert_eq!(tail.output, launched.output);
        assert!(READ.get() <= PAGE + 8, "tail read {} bytes", READ.get());
    }

    #[test]
    fn durable_fresh_nested_profile_recovers_the_first_command() {
        let home = tempfile::tempdir().unwrap();
        let agent = home.path().join("new/profile");
        let open = || {
            Service::new(home.path(), Path::new("/bin/bash"))
                .unwrap()
                .with_completions(&agent)
        };
        let id = "proc_00000000000000000000000000000003";
        let first = open();
        fs::create_dir_all(agent.join("sessions")).unwrap();
        first
            .launch(
                "first",
                id,
                &json!({"command":"printf first"}),
                &AtomicBool::new(false),
            )
            .unwrap();
        drop(first);
        assert_eq!(
            open().completed_output("next", id).as_deref(),
            Some("first")
        );
    }

    #[test]
    fn durable_reopen_removes_only_stale_unindexed_logs() {
        let home = tempfile::tempdir().unwrap();
        let open = || {
            Service::new(home.path(), Path::new("/bin/bash"))
                .unwrap()
                .with_completions(home.path())
        };
        let id = "proc_00000000000000000000000000000004";
        let first = open();
        first
            .launch(
                "first",
                id,
                &json!({"command":"printf indexed"}),
                &AtomicBool::new(false),
            )
            .unwrap();
        let root = first.results.get().unwrap();
        let dir = root.join("objects").join(scope(&first.owner("first")).0);
        let indexed = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
        let old = dir.join(format!("{id}-{}.log", "a".repeat(32)));
        let recent = dir.join(format!("{id}-{}.log", "b".repeat(32)));
        fs::write(&old, b"stale").unwrap();
        fs::write(&recent, b"recent").unwrap();
        for path in [&old, &indexed] {
            File::open(path)
                .unwrap()
                .set_modified(UNIX_EPOCH + Duration::from_secs(1))
                .unwrap();
        }
        let outside = tempfile::tempdir().unwrap();
        let foreign = outside.path().join(old.file_name().unwrap());
        fs::copy(&old, &foreign).unwrap();
        File::open(&foreign)
            .unwrap()
            .set_modified(UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("objects").join("f".repeat(64)))
            .unwrap();
        drop(first);
        let second = open();
        assert_eq!(
            second.completed_output("next", id).as_deref(),
            Some("indexed")
        );
        assert!(recent.exists() && foreign.exists());
        assert!(!old.exists(), "stale unindexed output survived reopen");
    }
}
