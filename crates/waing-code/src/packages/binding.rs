use super::{PackageError, Profile, Result, Scope, require};
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Anchor {
    pub(super) format: u32,
    pub(super) proof: String,
    pub(super) membership: u64,
    pub(super) profile: String,
    pub(super) epoch: u64,
    pub(super) state: String,
    pub(super) bindings: Vec<Binding>,
}
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Binding {
    pub id: String,
    pub(super) scope: String,
    pub root: PathBuf,
    pub settings: PathBuf,
    pub(super) parent_dev: u64,
    pub(super) parent_ino: u64,
    pub(super) root_dev: u64,
    pub(super) root_ino: u64,
    pub catalog: String,
    pub epoch: u64,
}
#[derive(Deserialize, Serialize, Clone, PartialEq, Eq)]
pub(super) struct Locator {
    pub(super) anchor: PathBuf,
    pub(super) profile: String,
    pub(super) epoch: u64,
    pub(super) id: String,
}
pub(super) struct BindingState {
    pub active: Option<(String, Binding)>,
    pub anchor: Option<Anchor>,
    _agent: Lock,
    _parent: Lock,
    _root: Option<Lock>,
}

/// A directory or file handle whose lock ends with its owner.
pub(super) struct Lock(File);
impl Lock {
    pub fn open(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        #[cfg(test)]
        super::parity_packages::keep_copy(&file);
        Ok(Self(file))
    }
    /// Never waits. A conflicting owner is reported as busy.
    pub fn take(&self, exclusive: bool) -> Result<()> {
        if exclusive {
            self.0.try_lock()
        } else {
            self.0.try_lock_shared()
        }
        .map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => PackageError::Busy,
            std::fs::TryLockError::Error(_) => PackageError::Unavailable,
        })
    }
}
impl Drop for Lock {
    fn drop(&mut self) {
        // Closing is not enough. A child process that is just starting holds a
        // copy of this handle, and the lock would last as long as that copy.
        let _ = self.0.unlock();
    }
}
impl std::ops::Deref for Lock {
    type Target = File;
    fn deref(&self) -> &File {
        &self.0
    }
}

pub(super) fn regular(p: &Path) -> Result<()> {
    require(fs::symlink_metadata(p)?.is_file())
}
// Discover all physical roots before acquisition. Writers take the same
// directory locks exclusively. Revalidate names only after the full set.
fn acquire(parent: &Lock, agent: &Lock, store: Option<&Lock>, exclusive: bool) -> Result<()> {
    let mut dirs = Vec::new();
    for f in [Some(parent), Some(agent), store].into_iter().flatten() {
        let m = f.metadata()?;
        require(m.is_dir())?;
        dirs.push(((m.dev(), m.ino()), f));
    }
    dirs.sort_by_key(|d| d.0);
    dirs.dedup_by_key(|d| d.0);
    for (_, dir) in dirs {
        dir.take(exclusive)?;
    }
    Ok(())
}
pub(super) fn check_dir(p: &Path, dir: &File) -> Result<()> {
    let held = dir.metadata()?;
    let current = fs::symlink_metadata(p)?;
    require(current.is_dir() && (held.dev(), held.ino()) == (current.dev(), current.ino()))
}
pub(super) fn uuid(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(i, b)| {
            if matches!(i, 8 | 13 | 18 | 23) {
                b == b'-'
            } else {
                b.is_ascii_hexdigit()
            }
        })
}
pub(super) fn inspect(profile: &Profile, scope: Scope) -> Result<BindingState> {
    inspect_locked(profile, scope, false)
}
pub(super) fn inspect_locked(
    profile: &Profile,
    scope: Scope,
    exclusive: bool,
) -> Result<BindingState> {
    if scope != Scope::Global {
        return Err(PackageError::Unsupported);
    }
    let (canonical, state) = directories(profile, exclusive)?;
    native(profile, canonical, state)
}

fn directories(profile: &Profile, exclusive: bool) -> Result<(PathBuf, BindingState)> {
    let agent = &profile.agent;
    require(agent.is_absolute() && fs::symlink_metadata(agent)?.is_dir())?;
    let canonical = agent.canonicalize()?;
    let parent_path = canonical.parent().ok_or(PackageError::Unavailable)?;
    let parent = Lock::open(parent_path)?;
    let dir = Lock::open(&canonical)?;
    let root = canonical.join("packages");
    let store = match fs::symlink_metadata(&root) {
        Ok(m) if m.is_dir() => Some(Lock::open(&root)?),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        _ => return Err(PackageError::Unavailable),
    };
    acquire(&parent, &dir, store.as_ref(), exclusive)?;
    check_dir(parent_path, &parent)?;
    check_dir(&canonical, &dir)?;
    if let Some(f) = &store {
        check_dir(&root, f)?;
    }
    require(agent.canonicalize()? == canonical)?;
    let state = BindingState {
        active: None,
        anchor: None,
        _agent: dir,
        _parent: parent,
        _root: store,
    };
    Ok((canonical, state))
}

fn native(profile: &Profile, canonical: PathBuf, mut state: BindingState) -> Result<BindingState> {
    if fs::read_dir(&canonical)?.next().is_none() {
        require(profile.expected_profile.is_none() && fs::read_dir(&canonical)?.next().is_none())?;
        return Ok(state);
    }
    require(
        matches!(fs::symlink_metadata(canonical.join(".package-prepare")), Err(e) if e.kind()==std::io::ErrorKind::NotFound),
    )?;
    let anchor = canonical.join(".package-activation");
    regular(&anchor)?;
    let a: Anchor = serde_json::from_slice(&fs::read(&anchor)?)?;
    require(
        a.format == 2
            && a.proof == ".package-revision"
            && a.membership == a.bindings.len() as u64
            && a.membership > 0
            && a.state == "active"
            && a.epoch > 0
            && uuid(&a.profile)
            && profile
                .expected_profile
                .as_ref()
                .is_some_and(|id| id == &a.profile),
    )?;
    state.anchor = Some(a.clone());
    let mut globals = a.bindings.into_iter().filter(|b| b.scope == "global");
    let b = globals.next().ok_or(PackageError::Unavailable)?;
    require(
        globals.next().is_none()
            && !b.id.is_empty()
            && uuid(&b.catalog)
            && b.epoch == a.epoch
            && b.root == canonical.join("packages")
            && b.settings == canonical.join("settings.json"),
    )?;
    require(state._root.is_some())?;
    let m = state._agent.metadata()?;
    let r = fs::symlink_metadata(&b.root)?;
    require(
        r.is_dir()
            && (m.dev(), m.ino(), r.dev(), r.ino())
                == (b.parent_dev, b.parent_ino, b.root_dev, b.root_ino),
    )?;
    let owner = b.root.join(".package-owner");
    regular(&owner)?;
    let loc: Locator = serde_json::from_slice(&fs::read(owner)?)?;
    require(
        loc.anchor == anchor && loc.profile == a.profile && loc.epoch == a.epoch && loc.id == b.id,
    )?;
    state.active = Some((a.profile, b));
    Ok(state)
}

// Keep independent handles open so a deleted inode cannot be reused. Do not
// retain the admission locks across calls or block an intervening writer.
pub(super) struct Admission {
    agent: File,
    store: Option<File>,
    pub(super) released: bool,
    active: Option<(String, Binding)>,
}

impl Admission {
    pub fn pin(profile: &Profile) -> Result<Self> {
        let (canonical, state) = directories(profile, false)?;
        // A released inventory is never a fallback after a failed native check.
        if profile.offline
            && profile.expected_profile.is_none()
            && super::legacy::recognized(&canonical)
        {
            return Ok(Self {
                agent: state._agent.try_clone()?,
                store: state
                    ._root
                    .as_ref()
                    .map(|dir| dir.try_clone())
                    .transpose()?,
                active: None,
                released: true,
            });
        }
        let state = native(profile, canonical, state)?;
        let admission = Self {
            agent: File::open(&profile.agent)?,
            store: state
                .active
                .as_ref()
                .map(|(_, b)| File::open(&b.root))
                .transpose()?,
            active: state.active.clone(),
            released: false,
        };
        admission.verify(&state)?;
        Ok(admission)
    }

    pub fn released_inventory(&self, profile: &Profile) -> Result<Vec<super::Record>> {
        let (agent, state) = directories(profile, false)?;
        check_dir(&agent, &self.agent)?;
        require(super::legacy::recognized(&agent))?;
        let root = agent.join("packages");
        match (&self.store, &state._root) {
            (None, None) => Ok(Vec::new()),
            (Some(store), Some(dir)) => {
                check_dir(&root, store)?;
                super::legacy::records(&root, dir)
            }
            _ => Err(PackageError::Unavailable),
        }
    }

    pub fn verify(&self, state: &BindingState) -> Result<()> {
        require(!self.released)?;
        let pinned = self.agent.metadata()?;
        let current = state._agent.metadata()?;
        require(
            (pinned.dev(), pinned.ino()) == (current.dev(), current.ino())
                && self.active == state.active,
        )?;
        if let (Some(store), Some((_, b))) = (&self.store, &self.active) {
            let m = store.metadata()?;
            require((m.dev(), m.ino()) == (b.root_dev, b.root_ino))?;
        }
        Ok(())
    }
}

pub(super) fn project(agent: &Path, cwd: &Path, anchor: &Anchor) -> Result<BindingState> {
    project_locked(agent, cwd, anchor, false)
}
pub(super) fn project_locked(
    agent: &Path,
    cwd: &Path,
    anchor: &Anchor,
    exclusive: bool,
) -> Result<BindingState> {
    let dir = cwd.join(".waing");
    let root = dir.join("packages");
    let mut projects = anchor
        .bindings
        .iter()
        .filter(|b| b.scope == "project" && b.root == root);
    let b = projects.next().ok_or(PackageError::Unavailable)?;
    require(
        projects.next().is_none()
            && b.settings == dir.join("settings.json")
            && b.epoch == anchor.epoch
            && uuid(&b.id)
            && uuid(&b.catalog),
    )?;
    let parent = Lock::open(cwd)?;
    let state_dir = Lock::open(&dir)?;
    let store = Lock::open(&root)?;
    acquire(&parent, &state_dir, Some(&store), exclusive)?;
    check_dir(cwd, &parent)?;
    check_dir(&dir, &state_dir)?;
    check_dir(&root, &store)?;
    let m = state_dir.metadata()?;
    let r = store.metadata()?;
    require(
        (m.dev(), m.ino(), r.dev(), r.ino())
            == (b.parent_dev, b.parent_ino, b.root_dev, b.root_ino),
    )?;
    let owner = root.join(".package-owner");
    regular(&owner)?;
    let loc: Locator = serde_json::from_slice(&fs::read(owner)?)?;
    require(
        loc.anchor == agent.canonicalize()?.join(".package-activation")
            && loc.profile == anchor.profile
            && loc.epoch == anchor.epoch
            && loc.id == b.id,
    )?;
    Ok(BindingState {
        active: Some((anchor.profile.clone(), b.clone())),
        anchor: Some(anchor.clone()),
        _parent: parent,
        _agent: state_dir,
        _root: Some(store),
    })
}
