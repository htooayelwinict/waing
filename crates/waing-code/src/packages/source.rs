// What a raw source names and what a local package declares. Nothing here
// spawns a process, opens a connection or imports package code.
use super::{PackageError as Error, Result, require};
use crate::extensions::Source;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};

pub(super) const KINDS: [&str; 5] = ["extensions", "skills", "prompts", "themes", "roles"];

fn place(value: &str, cwd: &Path) -> Result<PathBuf> {
    Ok(match value.strip_prefix('~') {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => {
            PathBuf::from(std::env::var_os("HOME").ok_or(Error::Unavailable)?)
                .join(rest.trim_start_matches('/'))
        }
        _ => cwd.join(value),
    })
}
/// Whether nothing inside `cwd` takes part in resolving this source. A link
/// there could otherwise send a shared setting to any directory.
pub(super) fn independent(raw: &str, cwd: &Path) -> bool {
    fn clear(path: &Path, cwd: &Path, links: u32) -> bool {
        path.ancestors().all(|step| {
            if step.canonicalize().is_ok_and(|real| real.starts_with(cwd)) {
                return false;
            }
            match (fs::read_link(step), step.parent()) {
                (Ok(target), Some(parent)) => {
                    links > 0 && clear(&parent.join(target), cwd, links - 1)
                }
                _ => true,
            }
        })
    }
    place(raw.trim(), cwd).is_ok_and(|path| clear(&path, cwd, 8))
}
/// The directory named by a local source. Other kinds need an acquisition
/// adapter, so they are refused before anything is admitted or staged.
pub(super) fn local(raw: &str, cwd: &Path, offline: bool) -> Result<PathBuf> {
    let value = raw.trim();
    let path = place(value, cwd)?;
    // An explicit scheme keeps its meaning beside a directory of that name.
    let scheme = value.starts_with("git+");
    if !value.is_empty() && !scheme && (value.starts_with('~') || path.try_exists()?) {
        let path = path.canonicalize()?;
        require(path.is_dir())?;
        return Ok(path);
    }
    match Source::parse(raw, cwd).map_err(|_| Error::Invalid)? {
        Source::Local(_) => Err(Error::Unavailable),
        _ if offline => Err(Error::Offline),
        _ => Err(Error::Unsupported),
    }
}

/// Where a package's files come from.
pub(super) enum Origin {
    Local(PathBuf),
    Git(super::git::Git),
}
/// Resolve a source that can be installed. A Git source also needs the git
/// program, which is checked here, before anything is admitted or staged.
pub(super) fn origin(raw: &str, cwd: &Path, offline: bool) -> Result<Origin> {
    if let Some(repository) = super::git::parse(raw, offline)? {
        super::git::client()?;
        return Ok(Origin::Git(repository));
    }
    local(raw, cwd, offline).map(Origin::Local)
}

#[derive(Default)]
pub(super) struct Manifest {
    pub name: Option<String>,
    pub version: Option<String>,
    /// Kinds the package lists explicitly. An absent kind uses its directory.
    pub resources: BTreeMap<&'static str, Vec<String>>,
}
impl Manifest {
    pub fn read(root: &Path) -> Result<Self> {
        let path = root.join("package.json");
        let doc: Map<String, Value> = if path.is_file() {
            serde_json::from_slice(&fs::read(path)?).map_err(|_| Error::Invalid)?
        } else if root.join("pyproject.toml").is_file() {
            pyproject(&fs::read(root.join("pyproject.toml"))?)?
        } else {
            return Ok(Self::default());
        };
        let text = |key| match doc.get(key) {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) => Some(s.clone()),
            Some(other) => Some(other.to_string()),
        };
        let mut resources = BTreeMap::new();
        match doc.get("waing") {
            None | Some(Value::Null) => {}
            Some(Value::Object(listed)) => {
                for kind in KINDS {
                    let entries = match listed.get(kind) {
                        None | Some(Value::Null) => continue,
                        Some(Value::String(one)) => vec![one.clone()],
                        Some(many) => {
                            serde_json::from_value(many.clone()).map_err(|_| Error::Invalid)?
                        }
                    };
                    resources.insert(kind, entries);
                }
            }
            Some(_) => return Err(Error::Invalid),
        }
        Ok(Self {
            name: text("name"),
            version: text("version"),
            resources,
        })
    }
    /// Every listed resource must exist inside the package.
    pub fn validate(&self, root: &Path) -> Result<()> {
        let root = root.canonicalize()?;
        for (kind, entries) in &self.resources {
            for entry in entries.iter().filter(|e| !e.starts_with('!')) {
                let path = root
                    .join(entry)
                    .canonicalize()
                    .map_err(|_| Error::Invalid)?;
                let python = path.extension().is_some_and(|x| x == "py");
                if !path.starts_with(&root) || (*kind == "extensions" && path.is_file() && !python)
                {
                    return Err(Error::Invalid);
                }
            }
        }
        Ok(())
    }
}

/// The package.json shape of a pyproject.toml: `[project]` name and version,
/// and `[tool.waing]` ahead of `[tool.waing]` as the resource list. The
/// file is only parsed. A `project` or `tool` that is not a table is ignored,
/// as in the Python reference.
fn pyproject(bytes: &[u8]) -> Result<Map<String, Value>> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::Invalid)?;
    let doc: toml::Table = toml::from_str(text).map_err(|_| Error::Invalid)?;
    let table = |key| match doc.get(key) {
        Some(toml::Value::Table(t)) => Some(t),
        _ => None,
    };
    let mut result = Map::new();
    if let Some(project) = table("project") {
        for key in ["name", "version"] {
            let value = match project.get(key) {
                None => continue,
                Some(toml::Value::String(s)) => Value::String(s.clone()),
                Some(other) => Value::String(serde_json::to_value(other)?.to_string()),
            };
            result.insert(key.into(), value);
        }
    }
    if let Some(tool) = table("tool")
        && let Some(listed) = tool.get("waing").or_else(|| tool.get("waing"))
    {
        result.insert("waing".into(), serde_json::to_value(listed)?);
    }
    Ok(result)
}
