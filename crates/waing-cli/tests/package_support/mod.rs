use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::SystemTime;

#[derive(Debug, PartialEq)]
pub(crate) enum Contents {
    Directory,
    File(Vec<u8>),
    Link(PathBuf),
}

pub(crate) type Snapshot = BTreeMap<PathBuf, (u32, SystemTime, Contents)>;

pub(crate) fn snapshot(root: &Path) -> Snapshot {
    let mut entries = Snapshot::new();
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        let meta = fs::symlink_metadata(&path).unwrap();
        let contents = if meta.is_symlink() {
            Contents::Link(fs::read_link(&path).unwrap())
        } else if meta.is_dir() {
            pending.extend(
                fs::read_dir(&path)
                    .unwrap()
                    .map(|item| item.unwrap().path()),
            );
            Contents::Directory
        } else {
            Contents::File(fs::read(&path).unwrap())
        };
        entries.insert(
            path,
            (
                meta.permissions().mode(),
                meta.modified().unwrap(),
                contents,
            ),
        );
    }
    entries
}

pub fn list(home: &Path, profile: Option<&str>) -> Output {
    let before = snapshot(home);
    let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
    command
        .env_clear()
        // Catalog snapshots require writable scratch outside the profile.
        .env("TMPDIR", std::env::temp_dir())
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_CODING_AGENT_DIR", home.join("native"))
        .current_dir(home)
        .args(["list", "--offline", "--json"]);
    if let Some(id) = profile {
        command.env("WAING_PACKAGE_PROFILE_ID", id);
    }
    let out = command.output().unwrap();
    assert_eq!(snapshot(home), before);
    out
}

mod fixture;
pub use fixture::*;
