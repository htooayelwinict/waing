//! The trusted session host supplies one complete catalog per agent and binds
//! the session name before exposing reads. Compaction never rewrites sidecars.
mod memory;
mod reader;
pub use memory::{Memory, MemoryError, MemorySettings, Scope};
use rustix::fs::OFlags;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashSet},
    fs::{self, File, OpenOptions},
    io::{self, ErrorKind, Read, Result, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

pub struct Limits {
    pub object_bytes: u64,
    pub session_bytes: u64,
    pub session_objects: usize,
    pub physical_bytes: u64,
    pub physical_objects: usize,
    pub reserve_bytes: u64,
}
impl Default for Limits {
    fn default() -> Self {
        Self {
            object_bytes: 64 << 20,
            session_bytes: 512 << 20,
            session_objects: 10000,
            physical_bytes: 2 << 30,
            physical_objects: 100000,
            reserve_bytes: 128 << 20,
        }
    }
}
#[derive(Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Producer {
    pub session_entry_id: Option<String>,
    pub tool_call_id: Option<String>,
}
#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct Entry {
    r#type: String,
    id: String,
    digest: String,
    kind: String,
    byte_size: u64,
    created_at_ms: u64,
    producer: Producer,
    #[serde(default)]
    retained: bool,
}
fn check(ok: bool) -> Result<()> {
    if ok {
        Ok(())
    } else {
        Err(io::Error::new(
            ErrorKind::InvalidData,
            "invalid artifact or storage limit exceeded",
        ))
    }
}
fn hex(s: &str, n: usize) -> bool {
    s.len() == n
        && s.bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}
fn digest(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}
fn random_id(prefix: &str) -> Result<String> {
    let mut bytes = [0; 16];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{prefix}{:032x}", u128::from_be_bytes(bytes)))
}
fn directory(p: &Path) -> Result<()> {
    check(p.symlink_metadata()?.is_dir())
}
fn ensure(p: &Path) -> Result<()> {
    match fs::DirBuilder::new().mode(0o700).create(p) {
        Ok(()) => File::open(p.parent().unwrap())?.sync_all(),
        Err(e) if e.kind() == ErrorKind::AlreadyExists => directory(p),
        Err(e) => Err(e),
    }
}
fn regular(p: &Path, create: bool) -> Result<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(create)
        .create(create)
        .mode(0o600)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(p)?;
    let m = file.metadata()?;
    check(m.is_file() && m.nlink() == 1)?;
    Ok(file)
}
fn lock(p: &Path) -> Result<File> {
    let f = regular(p, true)?;
    f.lock()?;
    Ok(f)
}
fn staging_directory(destination: &Path, artifact_root: Option<&Path>) -> PathBuf {
    // The strict object scanner must never encounter interrupted writes.
    artifact_root
        .unwrap_or_else(|| destination.parent().unwrap())
        .to_path_buf()
}
fn publish(p: &Path, data: &[u8], replace: bool, artifact_root: Option<&Path>) -> Result<()> {
    let parent = p.parent().unwrap();
    let mut f = NamedTempFile::new_in(staging_directory(p, artifact_root))?;
    f.write_all(data)?;
    f.as_file().sync_all()?;
    if replace {
        f.persist(p)?;
    } else {
        f.persist_noclobber(p)?;
    }
    File::open(parent)?.sync_all()
}
const MAX_MANIFEST: u64 = 32 << 20;
fn entries(p: &Path, missing_ok: bool) -> Result<Vec<Entry>> {
    let file = match regular(p, false) {
        Err(e) if missing_ok && e.kind() == ErrorKind::NotFound => return Ok(vec![]),
        other => other?,
    };
    let mut data = Vec::new();
    file.take(MAX_MANIFEST + 1).read_to_end(&mut data)?;
    check(data.len() as u64 <= MAX_MANIFEST && (data.is_empty() || data.ends_with(b"\n")))?;
    let mut seen = BTreeMap::new();
    let mut rows: Vec<Entry> = vec![];
    for line in data
        .split(|c| *c == b'\n')
        .filter(|l| !l.trim_ascii().is_empty())
    {
        let e: Entry = serde_json::from_slice(line)?;
        check(
            e.r#type == "artifact"
                && e.id.strip_prefix("artifact-").is_some_and(|v| hex(v, 32))
                && hex(&e.digest, 64)
                && !e.kind.is_empty()
                && e.producer.session_entry_id.as_deref() != Some("")
                && e.producer.tool_call_id.as_deref() != Some(""),
        )?;
        if let Some(&index) = seen.get(&e.id) {
            check(rows[index] == e)?;
        } else {
            seen.insert(e.id.clone(), rows.len());
            rows.push(e);
        }
    }
    Ok(rows)
}
pub struct Store {
    root: PathBuf,
    catalog: PathBuf,
    pub limits: Limits,
}
/// The rows of the branch a chat is on and the tool calls they hold
/// (Python `_branch_tool_call_ids`, session_persistence.py:571-589; a
/// `toolCall` block of a saved message names its call by `id`).
fn reach(session: &crate::contracts::sessions::Session) -> (HashSet<String>, HashSet<String>) {
    fn visit(value: &serde_json::Value, under: &str, found: &mut HashSet<String>) {
        match value {
            serde_json::Value::Object(map) => {
                let call = map.get("type").is_some_and(|kind| kind == "toolCall");
                for (key, child) in map {
                    let key = key.replace('_', "").to_lowercase();
                    let names = key == "toolcallid" || key == "id" && (call || matches!(under, "toolcalls" | "toolcall"));
                    if let (true, Some(id)) = (names, child.as_str().filter(|id| !id.is_empty())) {
                        found.insert(id.to_owned());
                    }
                    visit(child, &key, found);
                }
            }
            serde_json::Value::Array(list) => list.iter().for_each(|child| visit(child, under, found)),
            _ => (),
        }
    }
    let (mut rows, mut tools) = (HashSet::new(), HashSet::new());
    let mut next = session.leaf.clone();
    for row in session.entries.iter().rev() {
        if next.is_some() && row["id"].as_str() == next.as_deref() {
            rows.insert(next.take().unwrap_or_default());
            next = row["parentId"].as_str().map(str::to_owned);
            visit(row, "", &mut tools);
        }
    }
    (rows, tools)
}
pub enum Collection {
    DryRun,
    Sweep(usize),
}
impl Store {
    pub fn new(agent: &Path, catalog: &Path, limits: Limits) -> Result<Self> {
        directory(agent)?;
        directory(catalog)?;
        Ok(Self {
            root: agent.canonicalize()?.join("artifacts"),
            catalog: catalog.canonicalize()?,
            limits,
        })
    }
    fn maintenance(&self) -> Result<File> {
        directory(&self.catalog)?;
        ensure(&self.root)?;
        let guard = lock(&self.root.join(".lock"))?;
        ensure(&self.root.join("objects"))?;
        Ok(guard)
    }
    fn manifest(&self, session: &str) -> Result<PathBuf> {
        check(session.ends_with(".jsonl") && !session.ends_with(".artifacts.jsonl"))?;
        let mut path = self.catalog.clone();
        for part in Path::new(session).parent().unwrap().components() {
            let Component::Normal(name) = part else {
                return Err(io::Error::other("invalid session"));
            };
            path.push(name);
            directory(&path)?;
        }
        Ok(self.catalog.join(format!("{session}.artifacts.jsonl")))
    }
    fn save(&self, p: &Path, rows: &[Entry], replace: bool) -> Result<()> {
        check(rows.len() <= self.limits.session_objects)?;
        let mut remaining = self.limits.session_bytes;
        let mut data = vec![];
        for row in rows {
            remaining = remaining
                .checked_sub(row.byte_size)
                .ok_or_else(|| io::Error::other("session byte limit"))?;
            serde_json::to_writer(&mut data, row)?;
            data.push(b'\n');
            check(data.len() as u64 <= MAX_MANIFEST)?;
        }
        publish(p, &data, replace, None)
    }
    fn object(&self, key: &str) -> PathBuf {
        self.root.join("objects").join(&key[..2]).join(key)
    }
    fn verify(&self, key: &str, size: u64, offset: u64, limit: usize) -> Result<Vec<u8>> {
        self.verify_with(key, size, offset, limit, |_| Ok(()))
    }
    fn verify_with(
        &self,
        key: &str,
        size: u64,
        offset: u64,
        limit: usize,
        mut inspect: impl FnMut(&[u8]) -> Result<()>,
    ) -> Result<Vec<u8>> {
        check(offset <= size)?;
        let p = self.object(key);
        directory(p.parent().unwrap())?;
        let mut file = regular(&p, false)?;
        check(file.metadata()?.len() == size)?;
        let mut hash = Sha256::new();
        let mut buf = [0; 16384];
        let mut out = Vec::new();
        let mut pos = 0;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            inspect(&buf[..n])?;
            hash.update(&buf[..n]);
            let start = offset.saturating_sub(pos).min(n as u64) as usize;
            let end = n.min(start + (limit - out.len()));
            out.extend_from_slice(&buf[start..end]);
            pos += n as u64;
            check(pos <= size)?;
        }
        check(pos == size && format!("{:x}", hash.finalize()) == key)?;
        Ok(out)
    }
    pub fn read(&self, session: &str, id: &str, offset: u64, limit: usize) -> Result<Vec<u8>> {
        check((1..=51200).contains(&limit))?;
        let _guard = self.maintenance()?;
        let row = entries(&self.manifest(session)?, true)?
            .into_iter()
            .find(|e| e.id == id)
            .ok_or_else(|| io::Error::other("unauthorized artifact"))?;
        self.verify(&row.digest, row.byte_size, offset, limit)
    }
    fn objects(&self) -> Result<BTreeMap<String, u64>> {
        let mut objects = BTreeMap::new();
        for shard in fs::read_dir(self.root.join("objects"))? {
            let shard = shard?;
            let prefix = shard
                .file_name()
                .into_string()
                .map_err(|_| io::Error::other("bad shard"))?;
            check(hex(&prefix, 2) && shard.file_type()?.is_dir())?;
            for item in fs::read_dir(shard.path())? {
                let item = item?;
                let key = item
                    .file_name()
                    .into_string()
                    .map_err(|_| io::Error::other("bad object"))?;
                check(hex(&key, 64) && key.starts_with(&prefix) && item.file_type()?.is_file())?;
                objects.insert(key, item.metadata()?.len());
            }
        }
        Ok(objects)
    }
    pub fn promote(
        &self,
        session: &str,
        data: &[u8],
        kind: &str,
        producer: Producer,
        retained: bool,
        now_ms: u64,
    ) -> Result<String> {
        let n = data.len() as u64;
        check(
            n <= self.limits.object_bytes
                && !kind.is_empty()
                && producer.session_entry_id.as_deref() != Some("")
                && producer.tool_call_id.as_deref() != Some(""),
        )?;
        let manifest = self.manifest(session)?;
        let _guard = self.maintenance()?;
        let _session = lock(&self.catalog.join(format!("{session}.artifacts.jsonl.lock")))?;
        let mut rows = entries(&manifest, true)?;
        let id = random_id("artifact-")?;
        let key = digest(data);
        let path = self.object(&key);
        check(
            rows.len() < self.limits.session_objects
                && rows
                    .iter()
                    .try_fold(n, |a, e| a.checked_add(e.byte_size))
                    .is_some_and(|total| total <= self.limits.session_bytes),
        )?;
        ensure(path.parent().unwrap())?;
        if path.try_exists()? {
            self.verify(&key, n, 0, 0)?;
        } else {
            let objects = self.objects()?;
            check(
                objects.len() < self.limits.physical_objects
                    && objects
                        .values()
                        .try_fold(n, |a, &v| a.checked_add(v))
                        .is_some_and(|v| v <= self.limits.physical_bytes),
            )?;
            let disk = rustix::fs::statvfs(&self.root)?;
            check(
                disk.f_bavail
                    .saturating_mul(disk.f_frsize)
                    .checked_sub(n)
                    .is_some_and(|v| v >= self.limits.reserve_bytes),
            )?;
            publish(&path, data, false, Some(&self.root))?;
        }
        rows.push(Entry {
            r#type: "artifact".into(),
            id: id.clone(),
            kind: kind.into(),
            digest: key,
            byte_size: n,
            created_at_ms: now_ms,
            producer,
            retained,
        });
        self.save(&manifest, &rows, true)?;
        Ok(id)
    }
    pub fn fork(
        &self,
        source: &str,
        target: &str,
        entry_ids: &[&str],
        tool_ids: &[&str],
    ) -> Result<()> {
        self.copy(source, target, |e| {
            e.retained
                || e.producer
                    .session_entry_id
                    .as_deref()
                    .is_some_and(|v| entry_ids.contains(&v))
                || e.producer
                    .tool_call_id
                    .as_deref()
                    .is_some_and(|v| tool_ids.contains(&v))
        })
    }
    /// The chat's own fork with the references its branch reaches: Python
    /// `create_branched_session` (session_persistence.py:185-201). The
    /// child's file and its empty manifest are made by `Session::fork`; the
    /// manifest is then filled with what was retained or was produced by a
    /// row or a tool call of the branch. No object is copied. A fork whose
    /// references cannot be written is taken away again.
    pub fn fork_session(&self, parent: &crate::contracts::sessions::Session, path: &Path, id: &str) -> Result<()> {
        let name = |path: &Path| -> Result<String> {
            let invalid = || io::Error::other("invalid session");
            let folder = path.parent().ok_or_else(invalid)?.canonicalize()?;
            let full = folder.join(path.file_name().ok_or_else(invalid)?);
            let inside = full.strip_prefix(&self.catalog).map_err(|_| invalid())?;
            Ok(inside.to_str().ok_or_else(invalid)?.to_owned())
        };
        let (source, target) = (name(parent.path())?, name(path)?);
        let (rows, tools) = reach(parent);
        parent.fork(path, id)?;
        let filled = self.fill(&source, &target, &rows, &tools);
        if filled.is_err() {
            let _ = fs::remove_file(path);
            let _ = fs::remove_file(self.catalog.join(format!("{target}.artifacts.jsonl")));
        }
        filled
    }
    fn fill(&self, source: &str, target: &str, rows: &HashSet<String>, tools: &HashSet<String>) -> Result<()> {
        let _guard = self.maintenance()?;
        let mut kept = entries(&self.manifest(source)?, true)?;
        let dest = self.manifest(target)?;
        // Only the manifest the fork has just made is written over.
        check(entries(&dest, false)?.is_empty())?;
        let within = |id: &Option<String>, set: &HashSet<String>| id.as_ref().is_some_and(|id| set.contains(id));
        kept.retain(|e| e.retained || within(&e.producer.session_entry_id, rows) || within(&e.producer.tool_call_id, tools));
        self.save(&dest, &kept, true)
    }
    pub fn clone_session(&self, source: &str, target: &str) -> Result<()> {
        self.copy(source, target, |_| true)
    }
    fn copy(&self, source: &str, target: &str, keep: impl Fn(&Entry) -> bool) -> Result<()> {
        let _guard = self.maintenance()?;
        let mut rows = entries(&self.manifest(source)?, true)?;
        let dest = self.manifest(target)?;
        check(!self.catalog.join(target).try_exists()?)?;
        rows.retain(keep);
        self.save(&dest, &rows, false)
    }
    /// Explicit maintenance only. Every invocation re-marks the entire catalog,
    /// including after interruption. A sweep returns only the completed batch.
    pub fn collect(&self, mode: Collection) -> Result<Vec<String>> {
        self.collect_with(mode, &mut |_| Ok(()))
    }
    /// `collect`, telling `removed` each object as it goes; an error from it
    /// stops the sweep there, as a process that died would.
    pub fn collect_with(&self, mode: Collection, removed: &mut dyn FnMut(&str) -> Result<()>) -> Result<Vec<String>> {
        let _guard = self.maintenance()?;
        let mut dirs = vec![self.catalog.clone()];
        let mut live = HashSet::new();
        let objects = self.objects()?;
        while let Some(dir) = dirs.pop() {
            for item in fs::read_dir(dir)? {
                let item = item?;
                let ty = item.file_type()?;
                if ty.is_dir() {
                    dirs.push(item.path());
                    continue;
                }
                check(ty.is_file())?;
                if item
                    .file_name()
                    .as_encoded_bytes()
                    .ends_with(b".artifacts.jsonl")
                {
                    for row in entries(&item.path(), false)? {
                        check(objects.get(&row.digest) == Some(&row.byte_size))?;
                        live.insert(row.digest);
                    }
                }
            }
        }
        let mut candidates = vec![];
        for (key, size) in objects {
            self.verify(&key, size, 0, 0)?;
            if !live.contains(&key) {
                candidates.push(key);
            }
        }
        if let Collection::Sweep(max) = mode {
            candidates.truncate(max);
            for key in &candidates {
                let path = self.object(key);
                fs::remove_file(&path)?;
                File::open(path.parent().unwrap())?.sync_all()?;
                removed(key)?;
            }
        }
        Ok(candidates)
    }
}

#[test]
fn interrupted_staging_leaves_the_object_namespace_clean() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().to_path_buf();
    let shard = root.join("objects/ab");
    std::fs::create_dir_all(&shard).unwrap();
    let stage = staging_directory(&shard.join("ab".repeat(32)), Some(&root));
    let residue = stage.join(".partial");
    std::fs::write(&residue, b"interrupted").unwrap();
    assert_eq!(std::fs::read_dir(&shard).unwrap().count(), 0);
    std::fs::remove_file(residue).unwrap();
}
