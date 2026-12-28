//! Same lock name and replacement protocol as Python's FileAuthStorageBackend.
use super::{Error, Store};
use rustix::fs::{self, AtFlags, Mode, OFlags};
use serde::{
    Deserialize, Deserializer,
    de::{MapAccess, SeqAccess, Visitor},
};
use serde_json::{Map, Value};
use std::{
    fs::File,
    io::{Read, Write},
    os::unix::fs::{FileExt, MetadataExt},
    sync::atomic::{AtomicU64, Ordering},
};

type Records = Map<String, Value>;
const AUTH: &str = "auth.json";
const MAX: u64 = 4 * 1024 * 1024;

/// Resolve one profile for the coding app and both Bot clients.
/// The caller supplies the environment snapshot.
pub fn agent_dir(home: Option<&std::path::Path>, configured: Option<&str>) -> Option<std::path::PathBuf> {
    let dir = match configured.filter(|value| !value.is_empty()) {
        None => home?.join(".waing/agent"),
        Some("~") => home?.to_owned(),
        Some(value) if value.starts_with("~/") => home?.join(value[2..].trim_start_matches('/')),
        Some(value) if !value.starts_with('~') => value.into(),
        _ => return None,
    };
    std::path::absolute(dir).ok()
}

fn io<T, E>(_: E) -> Result<T, Error> {
    Err(Error::Storage)
}
fn directory(parent: &File, name: impl AsRef<std::ffi::OsStr>, uid: u32) -> Result<File, Error> {
    let name = name.as_ref();
    match fs::mkdirat(parent, name, Mode::from_raw_mode(0o700)) {
        Ok(()) | Err(rustix::io::Errno::EXIST) => (),
        Err(_) => return Err(Error::Storage),
    }
    let fd = fs::openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::DIRECTORY | OFlags::NOFOLLOW,
        Mode::empty(),
    )
    .or_else(io)?;
    let file = File::from(fd);
    let meta = file.metadata().or_else(io)?;
    if meta.uid() != uid || meta.mode() & 0o022 != 0 {
        return Err(Error::Storage);
    }
    Ok(file)
}
fn open(dir: &File, name: &str, flags: OFlags, uid: u32) -> Result<Option<File>, Error> {
    let fd = match fs::openat(
        dir,
        name,
        flags | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK,
        Mode::from_raw_mode(0o600),
    ) {
        Ok(fd) => fd,
        Err(rustix::io::Errno::NOENT) if !flags.contains(OFlags::CREATE) => return Ok(None),
        Err(_) => return Err(Error::Storage),
    };
    let file = File::from(fd);
    let m = file.metadata().or_else(io)?;
    if !m.is_file() || m.uid() != uid || m.nlink() != 1 || m.mode() & 0o077 != 0 {
        return Err(Error::Storage);
    }
    Ok(Some(file))
}

// Concurrent first opens on macOS can report ENOENT with O_CREAT and
// O_NOFOLLOW. Retry only acquisition of the stable Python lock, before
// reading credentials or invoking a callback. Never retry a transaction.
fn lock_file(dir: &File, uid: u32) -> Result<File, Error> {
    let name = "auth.json.lock";
    for _ in 0..8 {
        if let Some(file) = open(dir, name, OFlags::RDWR, uid)? {
            return Ok(file);
        }
        match fs::openat(
            dir,
            name,
            OFlags::RDWR | OFlags::CLOEXEC | OFlags::CREATE | OFlags::EXCL | OFlags::NOFOLLOW,
            Mode::from_raw_mode(0o600),
        ) {
            Ok(fd) => return Ok(File::from(fd)),
            Err(rustix::io::Errno::EXIST | rustix::io::Errno::NOENT) => continue,
            Err(_) => return Err(Error::Storage),
        }
    }
    Err(Error::Storage)
}

// Reject duplicate fields at every depth, including provider-specific env maps.
struct Unique(Value);
impl<'de> Deserialize<'de> for Unique {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct Json;
        impl<'de> Visitor<'de> for Json {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("credential data")
            }
            fn visit_unit<E>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_bool<E>(self, v: bool) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_u64<E>(self, v: u64) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_i64<E>(self, v: i64) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_f64<E>(self, v: f64) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_str<E>(self, v: &str) -> Result<Unique, E> {
                Ok(Unique(v.into()))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
                let mut items = Vec::new();
                while let Some(Unique(item)) = seq.next_element()? {
                    items.push(item);
                }
                Ok(Unique(Value::Array(items)))
            }
            fn visit_map<A: MapAccess<'de>>(self, mut entries: A) -> Result<Unique, A::Error> {
                let mut map = Map::new();
                while let Some((k, Unique(v))) = entries.next_entry::<String, Unique>()? {
                    if k.is_empty() || map.insert(k, v).is_some() {
                        return Err(serde::de::Error::custom("invalid field"));
                    }
                }
                Ok(Unique(Value::Object(map)))
            }
        }
        d.deserialize_any(Json)
    }
}
fn decode(bytes: &[u8]) -> Result<Records, Error> {
    match serde_json::from_slice::<Unique>(bytes) {
        Ok(Unique(Value::Object(records))) if records.values().all(Value::is_object) => Ok(records),
        _ => Err(Error::Malformed),
    }
}

fn persist(dir: &File, data: &Records, uid: u32) -> Result<(), Error> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let bytes = serde_json::to_vec_pretty(data).map_err(|_| Error::Malformed)?;
    if bytes.len() as u64 > MAX {
        return Err(Error::Storage);
    }
    decode(&bytes)?;
    let name = format!(
        ".auth.json.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    );
    let mut temp = open(
        dir,
        &name,
        OFlags::CREATE | OFlags::EXCL | OFlags::WRONLY,
        uid,
    )?
    .ok_or(Error::Storage)?;
    let result: Result<(), Error> = (|| {
        temp.write_all(&bytes).or_else(io)?;
        temp.sync_all().or_else(io)?;
        fs::renameat(dir, name.as_str(), dir, AUTH).or_else(io)
    })();
    if result.is_err() {
        let _ = fs::unlinkat(dir, name.as_str(), AtFlags::empty());
    }
    result?;
    dir.sync_all().map_err(|_| Error::CommitUncertain)
}
/// Every writer, Rust or Python, holds the lock while its temporary file exists,
/// so under the lock any `.auth.json.*.tmp` is left from a killed writer. Remove
/// those we own (a link is removed, never followed). Temporary files are never
/// read, so one that cannot be removed is left and does not block use.
fn sweep(dir: &File, uid: u32) -> Result<(), Error> {
    let entries = fs::Dir::read_from(dir).or_else(io)?;
    for entry in entries {
        let entry = entry.or_else(io)?;
        let Ok(name) = entry.file_name().to_str() else {
            continue;
        };
        if !(name.starts_with(".auth.json.") && name.ends_with(".tmp")) {
            continue;
        }
        let Ok(stat) = fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW) else {
            continue;
        };
        let kind = fs::FileType::from_raw_mode(stat.st_mode);
        if stat.st_uid == uid && matches!(kind, fs::FileType::RegularFile | fs::FileType::Symlink) {
            let _ = fs::unlinkat(dir, name, AtFlags::empty());
        }
    }
    Ok(())
}
// Python opens auth.json.lock in append mode and only flocks it
// (auth_storage.py:51-63). Give each OAuth provider a fixed, independent
// slot for a non-secret attempt ID. The stable lock survives processes,
// including logout when auth.json has no record to remove. No extra keys
// enter the Python credentials format. Never renumber these slots.
const ID_BYTES: usize = 16;
fn slot(provider: &str) -> Option<u64> {
    match provider {
        "openai-codex" => Some(0),
        "anthropic" => Some(ID_BYTES as u64),
        "github-copilot" => Some(2 * ID_BYTES as u64),
        _ => None,
    }
}

pub(super) fn invalidate(lock: &File, provider: &str) -> Result<(), Error> {
    if let Some(offset) = slot(provider) {
        lock.write_all_at(&[0; ID_BYTES], offset).or_else(io)?;
        lock.sync_data().or_else(io)?;
    }
    Ok(())
}

pub(super) struct Attempt {
    provider: &'static str,
    offset: u64,
    id: Vec<u8>,
    previous: Option<Value>,
}
impl Attempt {
    pub(super) fn begin(
        provider: &'static str,
        data: &Records,
        lock: &File,
    ) -> Result<Self, Error> {
        let offset = slot(provider).ok_or(Error::Unsupported)?;
        let id = super::codec::random(ID_BYTES)?;
        if id.iter().all(|byte| *byte == 0) {
            return Err(Error::Storage);
        }
        lock.write_all_at(&id, offset).or_else(io)?;
        lock.sync_data().or_else(io)?;
        Ok(Self {
            provider,
            offset,
            id,
            previous: data.get(provider).cloned(),
        })
    }

    pub(super) fn finish(
        self,
        data: &mut Records,
        lock: &File,
        record: Value,
    ) -> Result<(), Error> {
        let mut current = [0; ID_BYTES];
        lock.read_exact_at(&mut current, self.offset).or_else(io)?;
        // A Python writer or a concurrent refresh can also change the record.
        if self.id != current || data.get(self.provider) != self.previous.as_ref() {
            return Err(Error::Cancelled);
        }
        data.insert(self.provider.into(), record);
        Ok(())
    }
}

impl Store<'_> {
    fn agent_directory(&self, home: File, uid: u32) -> Result<File, Error> {
        let Some(agent) = self.agent else {
            return directory(&directory(&home, ".waing", uid)?, "agent", uid);
        };
        // Keep the default profile's descriptor-relative, no-symlink walk
        // even when the explicit path names that very same folder.
        if let Ok(path) = agent.strip_prefix(self.home) {
            // With WAING_CODING_AGENT_DIR=~ the walk has no components.
            // Apply the same directory checks to the root itself in that case.
            if path.as_os_str().is_empty() {
                return directory(&home, ".", uid);
            }
            let mut dir = home;
            for component in path.components() {
                let std::path::Component::Normal(name) = component else {
                    return Err(Error::Storage);
                };
                dir = directory(&dir, name, uid)?;
            }
            return Ok(dir);
        }
        // Outside HOME the explicitly chosen parent must already exist.
        let parent = agent
            .parent()
            .filter(|p| p.is_absolute())
            .ok_or(Error::Storage)?;
        let name = agent.file_name().ok_or(Error::Storage)?;
        let parent = File::open(parent).or_else(io)?;
        directory(&parent, name, uid)
    }

    pub(super) fn transaction<T>(
        &self,
        action: impl FnOnce(&mut Records, &File) -> Result<(T, bool), Error>,
    ) -> Result<T, Error> {
        let home = File::open(self.home).or_else(io)?;
        let uid = home.metadata().or_else(io)?.uid();
        let dir = self.agent_directory(home, uid)?;
        let lock = lock_file(&dir, uid)?;
        lock.lock().or_else(io)?;
        sweep(&dir, uid)?;
        let mut records = match open(&dir, AUTH, OFlags::RDONLY, uid)? {
            None => Map::new(),
            Some(file) => {
                let mut bytes = Vec::new();
                file.take(MAX + 1).read_to_end(&mut bytes).or_else(io)?;
                if bytes.len() as u64 > MAX {
                    return Err(Error::Storage);
                }
                // Python reads an empty file as no credentials.
                if bytes.is_empty() {
                    Map::new()
                } else {
                    decode(&bytes)?
                }
            }
        };
        let (result, changed) = action(&mut records, &lock)?;
        if changed {
            persist(&dir, &records, uid)?;
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // Creating a file owned by another user needs root, so check the comparison
    // from the other side: the same private file is refused for any other owner.
    #[test]
    fn files_and_folders_owned_by_someone_else_are_refused() {
        let home = tempfile::tempdir().unwrap();
        let dir = File::open(home.path()).unwrap();
        let me = dir.metadata().unwrap().uid();
        std::fs::write(home.path().join(AUTH), "{}").unwrap();
        use std::os::unix::fs::PermissionsExt;
        let private = std::fs::Permissions::from_mode(0o600);
        std::fs::set_permissions(home.path().join(AUTH), private).unwrap();
        assert!(open(&dir, AUTH, OFlags::RDONLY, me).unwrap().is_some());
        assert_eq!(
            open(&dir, AUTH, OFlags::RDONLY, me + 1).unwrap_err(),
            Error::Storage
        );
        std::fs::create_dir(home.path().join("agent")).unwrap();
        assert!(directory(&dir, "agent", me).is_ok());
        assert_eq!(
            directory(&dir, "agent", me + 1).unwrap_err(),
            Error::Storage
        );
        // A leftover owned by someone else is left alone and does not block use.
        std::fs::write(home.path().join(".auth.json.1.tmp"), "").unwrap();
        assert_eq!(sweep(&dir, me + 1), Ok(()));
        assert!(home.path().join(".auth.json.1.tmp").exists());
        sweep(&dir, me).unwrap();
        assert!(!home.path().join(".auth.json.1.tmp").exists());
    }
}
