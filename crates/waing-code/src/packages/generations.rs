// Only selected local directories are copied. No interpreter, shell or network.
use super::{
    PackageError as Error, Result,
    binding::{Binding, Lock},
    catalog, require,
    source::{Manifest, Origin},
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Link {
    pub path: PathBuf,
    pub old: Option<PathBuf>,
    pub new: Option<PathBuf>,
}
fn read(path: &Path) -> Result<Option<PathBuf>> {
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_symlink() => Ok(Some(fs::read_link(path)?)),
        _ => Err(Error::Conflict),
    }
}
impl Link {
    pub fn plan(b: &Binding, path: PathBuf, existing: bool, new: Option<PathBuf>) -> Result<Self> {
        require(path.parent() == Some(&b.root))?;
        let old = read(&path)?;
        require(existing == old.is_some())?;
        Ok(Self { path, old, new })
    }
    pub fn published(&self) -> Result<bool> {
        Ok(read(&self.path)? == self.new)
    }
    pub fn publish(&self, b: &Binding) -> Result<()> {
        require(self.path.parent() == Some(&b.root))?;
        let current = read(&self.path)?;
        if current != self.new {
            require(current == self.old)?;
            if let Some(target) = &self.new {
                let stage = tempfile::tempdir_in(&b.root)?;
                let tmp = stage.path().join("link");
                symlink(target, &tmp)?;
                require(read(&self.path)? == self.old)?;
                fs::rename(tmp, &self.path)?;
            } else {
                fs::remove_file(&self.path)?;
            }
        }
        File::open(&b.root)?.sync_all()?;
        require(read(&self.path)? == self.new)
    }
}
/// Copy a tree with its modes. Links inside the package become the content
/// they name. Broken, cyclic and escaping links are refused. `chain` holds the
/// physical directories being copied, outermost first, and reports whether
/// any link was replaced.
fn copy_tree(chain: &mut Vec<PathBuf>, dst: &Path) -> Result<bool> {
    let src = chain.last().ok_or(Error::Unavailable)?.clone();
    let mut linked = false;
    fs::create_dir(dst)?;
    for child in fs::read_dir(&src)? {
        let item = child?;
        let path = dst.join(item.file_name());
        let mut from = item.path();
        if item.file_type()?.is_symlink() {
            from = from.canonicalize().map_err(|_| Error::Unsupported)?;
            if !from.starts_with(&chain[0]) || chain.contains(&from) {
                return Err(Error::Unsupported);
            }
            linked = true;
        }
        let kind = fs::symlink_metadata(&from)?.file_type();
        if kind.is_dir() {
            chain.push(from);
            linked |= copy_tree(chain, &path)?;
            chain.pop();
        } else if kind.is_file() {
            // Copy bytes and mode only. A cloned copy would keep flags that
            // stop us from deleting it later.
            let mut input = File::open(from)?;
            let mut output = File::create_new(path)?;
            std::io::copy(&mut input, &mut output)?;
            output.set_permissions(input.metadata()?.permissions())?;
            output.sync_all()?;
        } else {
            return Err(Error::Unsupported);
        }
    }
    let dir = File::open(dst)?;
    // The package root stays writable for its install record.
    let owner = if chain.len() == 1 { 0o700 } else { 0 };
    dir.set_permissions(fs::Permissions::from_mode(
        fs::metadata(&src)?.permissions().mode() & 0o7777 | owner,
    ))?;
    dir.sync_all()?;
    Ok(linked)
}
/// Delete a condemned tree, or the export inside a private stage, including
/// read-only directories. Links are removed, never followed.
fn erase(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)?;
    require(meta.is_dir())?;
    let mode = meta.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(dir, fs::Permissions::from_mode(mode | 0o700))?;
    }
    for item in fs::read_dir(dir)? {
        let item = item?;
        if item.file_type()?.is_dir() {
            erase(&item.path())?
        } else {
            fs::remove_file(item.path())?;
            #[cfg(test)]
            super::parity_packages::hit("retiring");
        }
    }
    Ok(fs::remove_dir(dir)?)
}
fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}
/// Whether `path` is the directory with this identity. Errors are reported.
fn holds(path: &Path, id: Physical) -> Result<bool> {
    Ok(exists(path)? && identity(path)? == id)
}
/// The names a recorded tree passes through on its way out of the store:
/// its own, `.leaving<name>` once moved aside, and `.condemned<name>` once
/// checked there. Each is derived from the record, never generated.
fn exits(root: &Path, name: &Path) -> Result<[PathBuf; 3]> {
    let text = name.to_str().ok_or(Error::Unavailable)?;
    require(name.components().count() == 1 && text.starts_with('.'))?;
    Ok([
        root.join(name),
        root.join(format!(".leaving{text}")),
        root.join(format!(".condemned{text}")),
    ])
}
/// Collect the recorded tree `name` with identity `id`, from whichever step
/// a killed process reached. The caller has checked it under its own name
/// and holds what keeps readers out. It is moved aside in one rename, so no
/// name in the store leads to it, then checked again with `whole`. A tree
/// that fails goes back under its name. One that passes is condemned, and
/// only a tree with the recorded identity is ever deleted. Directories with
/// these names but another identity are not ours and stay.
fn collect(
    root: &Path,
    name: &Path,
    id: Physical,
    whole: impl Fn(&Path) -> Result<()>,
) -> Result<()> {
    let [live, leaving, condemned] = exits(root, name)?;
    if holds(&live, id)? {
        #[cfg(test)]
        super::parity_packages::hit("leaving");
        require(!exists(&leaving)? && !exists(&condemned)?)?;
        fs::rename(&live, &leaving)?;
        sync(root)?;
        #[cfg(test)]
        super::parity_packages::hit("trashed");
    }
    if holds(&leaving, id)? {
        if let Err(error) = whole(&leaving) {
            if matches!(exists(&live), Ok(false)) {
                let _ = fs::rename(&leaving, &live).and_then(|()| File::open(root)?.sync_all());
            }
            return Err(error);
        }
        require(!exists(&condemned)?)?;
        fs::rename(&leaving, &condemned)?;
        sync(root)?;
        #[cfg(test)]
        super::parity_packages::hit("condemned");
    }
    if holds(&condemned, id)? {
        // The top directory goes last, so a partial tree keeps the identity.
        erase(&condemned)?;
        sync(root)?;
    }
    Ok(())
}
pub(super) struct Staged {
    scratch: PathBuf,
    identity: Physical,
    pub generation: String,
    pub digest: String,
    pub location: PathBuf,
    /// `local` or `git`, as recorded in the catalog.
    pub kind: &'static str,
    pub name: String,
    pub version: Option<String>,
}
impl Drop for Staged {
    fn drop(&mut self) {
        // Absent once sealed. A leftover is still recorded by its operation.
        let (Some(root), Some(name)) = (self.scratch.parent(), self.scratch.file_name()) else {
            return;
        };
        let _ = collect(root, Path::new(name), self.identity, |_| Ok(()));
    }
}
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
/// No serving link in the store may name this generation.
fn unserved(b: &Binding, generation: &Path) -> Result<()> {
    for item in fs::read_dir(&b.root)? {
        let item = item?;
        if item.file_type()?.is_symlink() {
            require(fs::read_link(item.path())? != generation.join("payload"))?;
        }
    }
    Ok(())
}
/// A private directory created for one target. Its identity is saved before
/// anything is copied into it, so a later process can tell it from a stranger.
#[derive(Clone, Serialize, Deserialize)]
pub(super) struct Stage {
    name: String,
    identity: Physical,
}
impl Stage {
    fn path(&self, b: &Binding, prefix: &str) -> PathBuf {
        b.root.join(format!("{prefix}{}", self.name))
    }
    /// The caller holds the executor and saves the result before using it.
    pub fn create(b: &Binding) -> Result<Self> {
        let name = super::writer::uuid()?.replace('-', "");
        let path = b.root.join(format!(".stage-{name}"));
        fs::DirBuilder::new().mode(0o700).create(&path)?;
        #[cfg(test)]
        super::parity_packages::hit("named");
        Ok(Self {
            name,
            identity: identity(&path)?,
        })
    }
    /// Reclaim what an unpublished operation left, from whichever step of
    /// its collection a killed process reached. Anything else now using
    /// these names is not ours and stays.
    pub fn discard(&self, b: &Binding) -> Result<()> {
        for prefix in [".stage-", ".generation-"] {
            let name = PathBuf::from(format!("{prefix}{}", self.name));
            if holds(&b.root.join(&name), self.identity)? {
                unserved(b, &name)?;
            }
            collect(&b.root, &name, self.identity, |_| Ok(()))?;
        }
        Ok(())
    }
}
/// A process that died before saving its stage can only have left it empty.
/// The caller holds the executor, so no stage is being created now.
pub(super) fn tidy(b: &Binding) -> Result<()> {
    for item in fs::read_dir(&b.root)? {
        let item = item?;
        // Only names that `Stage::create` generates.
        if item
            .file_name()
            .to_str()
            .and_then(|n| n.strip_prefix(".stage-"))
            .is_some_and(generated)
        {
            // Fails, as intended, unless it is an empty directory.
            let _ = fs::remove_dir(item.path());
        }
    }
    Ok(())
}
/// A stage name as `Stage::create` makes it: a version 4 UUID in lower-case
/// hex without dashes.
fn generated(name: &str) -> bool {
    let bytes = name.as_bytes();
    crate::contracts::sessions::is_unique(name)
        && bytes[12] == b'4'
        && matches!(bytes[16], b'8' | b'9' | b'a' | b'b')
}
fn identity(path: &Path) -> Result<Physical> {
    let m = fs::symlink_metadata(path)?;
    Ok((m.dev(), m.ino()))
}
impl Staged {
    /// Copy the package into the stage. A Git source is first exported
    /// inside the stage; `hold` is the executor lock and `previous` the
    /// commit installed for this source, if any.
    pub fn acquire(
        b: &Binding,
        raw: &str,
        origin: &Origin,
        owned: &Stage,
        hold: &File,
        previous: Option<&str>,
    ) -> Result<Self> {
        let (location, kind) = match origin {
            Origin::Local(path) => (path.canonicalize()?, "local"),
            Origin::Git(repository) => (repository.path.clone(), "git"),
        };
        require(
            !b.root.starts_with(&location) && !location.starts_with(&b.root) && location.is_dir(),
        )?;
        let mut stage = Self {
            scratch: owned.path(b, ".stage-"),
            identity: owned.identity,
            generation: format!(".generation-{}", owned.name),
            digest: String::new(),
            location: location.clone(),
            kind,
            name: String::new(),
            version: None,
        };
        require(identity(&stage.scratch)? == stage.identity)?;
        let fetch = stage.scratch.join("fetch");
        let (src, origin_record) = match origin {
            Origin::Local(_) => (location.clone(), json!({"kind":"local","revision":null})),
            Origin::Git(repository) => {
                fs::DirBuilder::new().mode(0o700).create(&fetch)?;
                let fetched = super::git::export(repository, &fetch, hold, previous)?;
                #[cfg(test)]
                super::parity_packages::hit("fetched");
                let record =
                    json!({"kind":"git","revision":repository.revision,"commit":fetched.commit});
                (fetched.tree, record)
            }
        };
        let payload = stage.scratch.join("payload");
        let before = catalog::manifest(&src)?;
        let linked = copy_tree(&mut vec![src.clone()], &payload)?;
        require(
            catalog::manifest(&src)? == before
                && (linked || catalog::manifest(&payload)? == before),
        )?;
        let package = Manifest::read(&payload)?;
        package.validate(&payload)?;
        stage.version = package.version;
        stage.name = package
            .name
            .filter(|s| !s.is_empty())
            .or_else(|| Some(location.file_stem()?.to_str()?.to_owned()))
            .unwrap_or_else(|| "package".into());
        // The export lies inside the private stage. If this is interrupted,
        // the stage is collected as a whole by its recorded identity.
        if exists(&fetch)? {
            erase(&fetch)?;
        }
        let mut source = json!({"raw":raw,"location":location});
        source.as_object_mut().ok_or(Error::Unavailable)?.extend(
            origin_record
                .as_object()
                .into_iter()
                .flatten()
                .map(|(k, v)| (k.clone(), v.clone())),
        );
        let record = json!({"source":source,"scope":b.scope,"version":stage.version});
        let file = payload.join(".waing-package.json");
        if file.try_exists()? {
            fs::remove_file(&file)?;
        }
        let mut file = File::create_new(file)?;
        file.write_all(&serde_json::to_vec_pretty(&record)?)?;
        file.sync_all()?;
        File::open(&payload)?.sync_all()?;
        File::open(&stage.scratch)?.sync_all()?;
        #[cfg(test)]
        super::parity_packages::hit("staged");
        stage.digest = catalog::manifest(&payload)?;
        Ok(stage)
    }
    pub fn serving(&self, raw: &str) -> String {
        let mut stem = String::new();
        let mut invalid = false;
        for c in self.name.chars() {
            if c.is_ascii_alphanumeric() || "._-".contains(c) {
                stem.push(c);
                invalid = false
            } else if !invalid {
                stem.push('-');
                invalid = true
            }
        }
        let stem = stem.trim_matches(['-', '.']);
        let hash = format!("{:x}", Sha256::digest(raw.as_bytes()));
        format!(
            "{}-{}",
            if stem.is_empty() { "package" } else { stem },
            &hash[..10]
        )
    }
    pub fn seal(&self, b: &Binding) -> Result<()> {
        let path = b.root.join(&self.generation);
        require(
            matches!(fs::symlink_metadata(&path),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        )?;
        fs::rename(&self.scratch, &path)?;
        File::open(&b.root)?.sync_all()?;
        require(catalog::manifest(&path.join("payload"))? == self.digest)
    }
}

use std::{
    collections::HashMap,
    os::unix::fs::MetadataExt,
    sync::{Arc, LazyLock, Mutex, Weak},
};
type Physical = (u64, u64);
type Pins = HashMap<Physical, Weak<Lock>>;
static PINS: LazyLock<Mutex<Pins>> = LazyLock::new(|| Mutex::new(HashMap::new()));
pub(super) fn pin(path: &Path) -> Result<Arc<Lock>> {
    let m = fs::symlink_metadata(path)?;
    require(m.is_dir())?;
    let key = (m.dev(), m.ino());
    let mut registry = PINS.lock().map_err(|_| Error::Busy)?;
    registry.retain(|_, v| v.strong_count() > 0);
    if let Some(file) = registry.get(&key).and_then(Weak::upgrade) {
        return Ok(file);
    }
    let file = Arc::new(Lock::open(path)?);
    file.take(false)?;
    super::binding::check_dir(path, &file)?;
    registry.insert(key, Arc::downgrade(&file));
    Ok(file)
}

#[derive(Serialize, Deserialize)]
pub(super) struct Retired {
    generation: PathBuf,
    identity: Physical,
    digest: String,
    /// Found idle and complete, and recorded as such before its deletion.
    #[serde(default)]
    verified: bool,
}
impl Retired {
    pub fn capture(b: &Binding, old: &Path) -> Result<Self> {
        let generation = old.parent().ok_or(Error::Unavailable)?.to_owned();
        require(
            generation.components().count() == 1
                && generation.to_string_lossy().starts_with(".generation-")
                && old == generation.join("payload"),
        )?;
        let dir = b.root.join(&generation);
        let m = fs::symlink_metadata(&dir)?;
        require(m.is_dir())?;
        Ok(Self {
            generation,
            identity: (m.dev(), m.ino()),
            digest: catalog::manifest(&dir.join("payload"))?,
            verified: false,
        })
    }
    /// Lock the retired version once no reader holds it.
    fn lock(&self, b: &Binding) -> Result<Lock> {
        let dir = b.root.join(&self.generation);
        require(dir.parent() == Some(&b.root))?;
        let handle = Lock::open(&dir)?;
        handle.take(true)?;
        let m = handle.metadata()?;
        require(self.identity == (m.dev(), m.ino()))?;
        super::binding::check_dir(&dir, &handle)?;
        unserved(b, &self.generation)?;
        Ok(handle)
    }
    /// Deleted after its deletion was saved: none of its names is left. A
    /// version that is missing for any other reason stays recorded, because
    /// absence alone proves nothing.
    pub fn gone(&self, b: &Binding) -> bool {
        self.verified
            && exits(&b.root, &self.generation)
                .is_ok_and(|names| names.iter().all(|p| matches!(exists(p), Ok(false))))
    }
    /// The same directory, complete and unchanged.
    fn matches(&self, dir: &Path) -> Result<()> {
        require(
            identity(dir)? == self.identity
                && fs::read_dir(dir)?.count() == 1
                && catalog::manifest(&dir.join("payload"))? == self.digest,
        )
    }
    /// Lock an idle version that is still complete and unchanged.
    fn intact(&self, b: &Binding) -> Result<Lock> {
        let handle = self.lock(b)?;
        self.matches(&b.root.join(&self.generation))?;
        Ok(handle)
    }
    /// The caller saves this result before deleting anything.
    pub fn verify(&mut self, b: &Binding) -> Result<()> {
        if !self.verified {
            self.intact(b)?;
            self.verified = true;
        }
        Ok(())
    }
    /// Delete a verified, idle version that still matches, checking it
    /// again once moved aside. A version that differs stays in place and
    /// stays recorded.
    pub fn reclaim(&self, b: &Binding) -> Result<()> {
        require(self.verified)?;
        // Held through the move, so no reader has it open. Once moved, no
        // name that a reader resolves leads to it.
        let _handle = match exists(&b.root.join(&self.generation))? {
            true => Some(self.intact(b)?),
            false => None,
        };
        collect(&b.root, &self.generation, self.identity, |moved| {
            self.matches(moved)
        })
    }
}
