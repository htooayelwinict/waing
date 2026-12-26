//! Read the released Python package inventory without opening a catalog,
//! adopting a package, or resolving anything in its payload.
use super::{PackageError, Record, Result, Scope, provision, require};
use rustix::fs::{Dir, Mode, OFlags, openat};
use std::{
    fs::{self, File},
    io::Read,
    os::unix::fs::MetadataExt,
    path::Path,
};

/// Distinguish the released agent layout from arbitrary nonempty directories
/// and from an interrupted or damaged native installation.
pub(super) fn recognized(agent: &Path) -> bool {
    ["settings.json", "operations.sqlite3"]
        .iter()
        .all(|name| fs::symlink_metadata(agent.join(name)).is_ok_and(|m| m.is_file()))
        && fs::symlink_metadata(agent.join("sessions")).is_ok_and(|m| m.is_dir())
        && provision::unowned(agent).is_ok()
        && provision::unowned(&agent.join("packages")).is_ok()
}

#[derive(serde::Deserialize)]
struct Installed {
    source: Source,
    scope: String,
    version: Option<String>,
}
#[derive(serde::Deserialize)]
struct Source {
    raw: String,
}

pub(super) fn records(root: &Path, store: &File) -> Result<Vec<Record>> {
    let mut rows = Vec::new();
    let flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    for entry in Dir::read_from(store).map_err(std::io::Error::from)? {
        let entry = entry.map_err(std::io::Error::from)?;
        let name = entry
            .file_name()
            .to_str()
            .map_err(|_| PackageError::Unavailable)?;
        if name.starts_with('.') {
            continue;
        }
        let dir = openat(store, name, flags | OFlags::DIRECTORY, Mode::empty())
            .map_err(std::io::Error::from)?;
        let file = File::from(
            openat(
                &dir,
                ".waing-package.json",
                flags | OFlags::NONBLOCK,
                Mode::empty(),
            )
            .map_err(std::io::Error::from)?,
        );
        let meta = file.metadata()?;
        require(meta.is_file() && meta.nlink() == 1)?;
        let mut bytes = Vec::new();
        file.take(1024 * 1024 + 1).read_to_end(&mut bytes)?;
        require(bytes.len() <= 1024 * 1024)?;
        let record: Installed = serde_json::from_slice(&bytes)?;
        require(
            record.scope == "global"
                && !record.source.raw.is_empty()
                && !record.source.raw.chars().any(char::is_control)
                && !name.chars().any(char::is_control)
                && !record
                    .version
                    .as_ref()
                    .is_some_and(|s| s.chars().any(char::is_control)),
        )?;
        let path = root.join(name);
        rows.push(Record {
            source: record.source.raw,
            scope: Scope::Global,
            payload: path.clone(),
            path,
            version: record.version,
            _lease: None,
        });
    }
    rows.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(rows)
}
