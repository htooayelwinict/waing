use super::{
    Host, PackageError, Result, Service,
    binding::{self, Anchor, Binding, Locator},
    proof::{self, Proof, Token},
    require, writer,
};
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::Write,
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
    sync::Arc,
};

impl Anchor {
    pub(super) fn single(profile: &str, b: &Binding) -> Self {
        Self {
            format: 2,
            proof: ".package-revision".into(),
            membership: 1,
            profile: profile.into(),
            epoch: b.epoch,
            state: "active".into(),
            bindings: vec![b.clone()],
        }
    }
}

fn absent(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.into()),
    }
}
fn sync(dir: &Path) -> Result<()> {
    File::open(dir)?.sync_all()?;
    Ok(())
}
fn create(dir: &Path) -> Result<()> {
    fs::DirBuilder::new().mode(0o700).create(dir)?;
    sync(dir.parent().ok_or(PackageError::Unavailable)?)
}
fn publish(path: &Path, data: &[u8]) -> Result<()> {
    let parent = path.parent().ok_or(PackageError::Unavailable)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    tmp.write_all(data)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)
        .map_err(|_| PackageError::Conflict)?;
    sync(parent)
}
fn exact_or_create(path: &Path, bytes: &[u8]) -> Result<()> {
    if absent(path)? {
        return publish(path, bytes);
    }
    binding::regular(path)?;
    require(fs::read(path)? == bytes)?;
    sync(path.parent().ok_or(PackageError::Unavailable)?)
}
fn exclusive(dir: &Path) -> Result<binding::Lock> {
    let file = binding::Lock::open(dir)?;
    file.take(true)?;
    binding::check_dir(dir, &file)?;
    Ok(file)
}
pub(super) fn unowned(base: &Path) -> Result<()> {
    for marker in [
        ".package-activation",
        ".package-prepare",
        ".package-transition",
        ".package-owner",
        ".package-catalog.sqlite3",
        ".package-revision",
    ] {
        require(absent(&base.join(marker))?)?;
    }
    Ok(())
}
fn dedicated(dir: &Path) -> Result<()> {
    let parent = dir.parent().ok_or(PackageError::Unavailable)?;
    require(
        dir.is_absolute()
            && parent.canonicalize()? == parent
            && (absent(dir)? || dir.canonicalize()? == dir),
    )?;
    // Reserve storage components even for a missing leaf on a folding
    // filesystem. Check physical aliases plus native ownership boundaries
    // at every existing ancestor, including profiles from other rosters.
    for component in dir.ancestors() {
        let Some(base) = component.parent() else {
            break;
        };
        let name = component.file_name().ok_or(PackageError::Unavailable)?;
        require(!name.as_encoded_bytes().eq_ignore_ascii_case(b".waing"))?;
        let reserved = base.join(".waing");
        if !absent(&reserved)? && !absent(component)? {
            let lhs = component.metadata()?;
            let rhs = reserved.metadata()?;
            require((lhs.dev(), lhs.ino()) != (rhs.dev(), rhs.ino()))?;
        }
        unowned(base)?;
    }
    let home = std::env::var_os("HOME").ok_or(PackageError::Unavailable)?;
    let reserved = Path::new(&home).canonicalize()?.join(".waing");
    require(!dir.starts_with(&reserved) && !reserved.starts_with(dir))?;
    for legacy in [&reserved, &reserved.join("agent")] {
        if !absent(legacy)? {
            let physical = legacy.canonicalize()?;
            require(!dir.starts_with(&physical) && !physical.starts_with(dir))?;
        }
    }
    Ok(())
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Genesis {
    profile: String,
    binding: Binding,
    target: Token,
}
fn seed(db: &mut Connection, profile: &str, b: &Binding, txid: &str) -> Result<()> {
    let tx = db.transaction()?;
    tx.execute_batch("PRAGMA user_version=2")?;
    for (_, ddl, _) in proof::TABLES {
        tx.execute(ddl, [])?;
    }
    tx.execute(
        "INSERT INTO decisions VALUES(1,?,'genesis','initial','ok')",
        [txid],
    )?;
    tx.execute(
        "INSERT INTO meta VALUES(?,?,?,0)",
        params![b.catalog, profile, b.epoch as i64],
    )?;
    tx.execute(
        "INSERT INTO bindings VALUES(?,?,?,0,?,?)",
        params![
            b.id,
            b.scope,
            b.root.to_str().ok_or(PackageError::Unavailable)?,
            b"{}".as_slice(),
            format!("{:x}", Sha256::digest(b"{}"))
        ],
    )?;
    tx.commit()?;
    Ok(())
}

impl Genesis {
    fn prepare(dir: &Path, profile: &str, scope: &str, epoch: u64) -> Result<Self> {
        let root = dir.join("packages");
        create(&root)?;
        let m = dir.metadata()?;
        let r = root.metadata()?;
        let binding = Binding {
            id: writer::uuid()?,
            scope: scope.into(),
            root,
            settings: dir.join("settings.json"),
            parent_dev: m.dev(),
            parent_ino: m.ino(),
            root_dev: r.dev(),
            root_ino: r.ino(),
            catalog: writer::uuid()?,
            epoch,
        };
        let mut memory = Connection::open_in_memory()?;
        seed(&mut memory, profile, &binding, &writer::uuid()?)?;
        let target = proof::for_binding(&memory, profile, &binding)?;
        Ok(Self {
            profile: profile.into(),
            binding,
            target,
        })
    }

    fn finish(&self, dir: &Path, anchor: &Path, fresh: bool, prepared_only: bool) -> Result<()> {
        let b = &self.binding;
        require(b.settings == dir.join("settings.json") && b.root == dir.join("packages"))?;
        let m = fs::symlink_metadata(dir)?;
        let r = fs::symlink_metadata(&b.root)?;
        require(
            m.is_dir()
                && r.is_dir()
                && (m.dev(), m.ino(), r.dev(), r.ino())
                    == (b.parent_dev, b.parent_ino, b.root_dev, b.root_ino),
        )?;
        // Once publication has begun these files are evidence, never repair inputs.
        if !prepared_only {
            for file in [
                dir.join(".package-revision"),
                b.settings.clone(),
                b.root.join(".package-owner"),
            ] {
                binding::regular(&file)?;
            }
        }
        let mut expected = Connection::open_in_memory()?;
        seed(&mut expected, &self.profile, b, &self.target.2)?;
        require(proof::for_binding(&expected, &self.profile, b)? == self.target)?;
        let path = dir.join(".package-catalog.sqlite3");
        if fresh {
            File::options()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)?;
            let mut db = Connection::open(&path)?;
            db.execute_batch("PRAGMA synchronous=FULL; PRAGMA fullfsync=ON;")?;
            seed(&mut db, &self.profile, b, &self.target.2)?;
            db.close().map_err(|_| PackageError::Unavailable)?;
            sync(dir)?;
        }
        binding::regular(&path)?;
        let copy = super::snapshot::Snapshot::capture(&path)?;
        require(proof::for_binding(&copy.db, &self.profile, b)? == self.target)?;
        let stable = Proof::stable(self.target.clone());
        let checksum = format!("{:x}", Sha256::digest(serde_json::to_vec(&stable)?));
        exact_or_create(
            &dir.join(".package-revision"),
            &serde_json::to_vec(&(stable, checksum))?,
        )?;
        exact_or_create(&b.settings, b"{}")?;
        let owner = Locator {
            anchor: anchor.to_owned(),
            profile: self.profile.clone(),
            epoch: b.epoch,
            id: b.id.clone(),
        };
        exact_or_create(&b.root.join(".package-owner"), &serde_json::to_vec(&owner)?)
    }
}

impl Service {
    pub fn initialize(agent: &Path, _host: Arc<dyn Host>) -> Result<String> {
        dedicated(agent)?;
        let parent = agent.parent().ok_or(PackageError::Unavailable)?;
        let _parent = exclusive(parent)?;
        if absent(agent)? {
            create(agent)?;
        }
        let _agent = exclusive(agent)?;
        let anchor = agent.join(".package-activation");
        let gate = agent.join(".package-prepare");
        let fresh = absent(&gate)?;
        let pending = if fresh {
            require(fs::read_dir(agent)?.next().is_none())?;
            let genesis = Genesis::prepare(agent, &writer::uuid()?, "global", 1)?;
            publish(&gate, &serde_json::to_vec(&genesis)?)?;
            genesis
        } else {
            binding::regular(&gate)?;
            serde_json::from_slice::<Genesis>(&fs::read(&gate)?)?
        };
        require(
            pending.binding.scope == "global"
                && pending.binding.epoch == 1
                && binding::uuid(&pending.profile),
        )?;
        #[cfg(test)]
        cuts::hit("prepared");
        pending.finish(agent, &anchor, fresh, absent(&anchor)?)?;
        #[cfg(test)]
        cuts::hit("genesis");
        exact_or_create(
            &anchor,
            &serde_json::to_vec(&Anchor::single(&pending.profile, &pending.binding))?,
        )?;
        #[cfg(test)]
        cuts::hit("activated");
        fs::remove_file(gate)?;
        sync(agent)?;
        Ok(pending.profile)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Transition {
    old_digest: String,
    next_digest: String,
    base: Anchor,
    genesis: Genesis,
}
fn digest(anchor: &Anchor) -> Result<String> {
    Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(anchor)?)))
}
fn extend(base: &Anchor, b: &Binding) -> Result<Anchor> {
    let mut next = base.clone();
    next.membership = next
        .membership
        .checked_add(1)
        .ok_or(PackageError::Unavailable)?;
    next.bindings.push(b.clone());
    Ok(next)
}
impl Service {
    pub fn enroll_project(&self, cwd: &Path) -> Result<()> {
        use super::{Scope, catalog, snapshot::Snapshot};
        dedicated(cwd)?;
        let agent = &self.profile.agent;
        dedicated(agent)?;
        let state = binding::inspect_locked(&self.profile, Scope::Global, true)?;
        self.admission.verify(&state)?;
        let active = state.anchor.as_ref().ok_or(PackageError::Unavailable)?;
        let (_, global) = state.active.as_ref().ok_or(PackageError::Unavailable)?;
        let gate = agent.join(".package-transition");
        let anchor = agent.join(".package-activation");
        let dir = cwd.join(".waing");
        let fresh = absent(&gate)?;
        let _workspace = exclusive(cwd)?;
        // Enrollment adds storage inside an existing workspace. The locked
        // workspace is itself an ancestor of the proposed store.
        unowned(cwd)?;
        let pending = if fresh {
            // Checked before the gate exists, because the gate stops the
            // recovery that would finish this operation.
            if let Some(id) = super::operations::unfinished(&state)? {
                return Err(PackageError::InProgress(id));
            }
            catalog::read(&state)?;
            for b in &active.bindings {
                let root = b.root.parent().ok_or(PackageError::Unavailable)?;
                let other = if b.scope == "global" {
                    root
                } else {
                    root.parent().ok_or(PackageError::Unavailable)?
                };
                require(!cwd.starts_with(other) && !other.starts_with(cwd))?;
            }
            create(&dir)?;
            let genesis = Genesis::prepare(&dir, &active.profile, "project", active.epoch)?;
            let tx = Transition {
                old_digest: digest(active)?,
                next_digest: digest(&extend(active, &genesis.binding)?)?,
                base: active.clone(),
                genesis,
            };
            publish(&gate, &serde_json::to_vec(&tx)?)?;
            tx
        } else {
            binding::regular(&gate)?;
            serde_json::from_slice(&fs::read(&gate)?)?
        };
        let genesis = &pending.genesis;
        let b = &genesis.binding;
        require(
            genesis.profile == active.profile
                && b.scope == "project"
                && b.epoch == active.epoch
                && b.root == dir.join("packages"),
        )?;
        let next = extend(&pending.base, b)?;
        require(
            pending.old_digest == digest(&pending.base)? && pending.next_digest == digest(&next)?,
        )?;
        require(active == &pending.base || active == &next)?;
        let _project = exclusive(&dir)?;
        let _store = exclusive(&b.root)?;
        writer::recover_locked(&state, |_| {})?;
        let roster = || {
            let snapshot = Snapshot::enrolled(&state)?;
            proof::verify(&snapshot.db, &state)?;
            catalog::roster(&snapshot.db, &active.profile, global)
        };
        let current = roster()?;
        require((current == pending.base && active == &pending.base) || current == next)?;
        genesis.finish(&dir, &anchor, fresh, current == pending.base)?;
        #[cfg(test)]
        cuts::hit("project");
        let request = serde_json::to_string(&next)?;
        writer::decide_locked(
            &state,
            &format!("roster:{}", b.id),
            &request,
            |_| Ok(()),
            |_| {},
        )?;
        #[cfg(test)]
        cuts::hit("roster");
        let verify = || {
            require(roster()? == next)?;
            genesis.finish(&dir, &anchor, false, false)
        };
        verify()?;
        binding::regular(&anchor)?;
        require(serde_json::from_slice::<Anchor>(&fs::read(&anchor)?)? == *active)?;
        if active != &next {
            let mut tmp = tempfile::NamedTempFile::new_in(agent)?;
            tmp.write_all(request.as_bytes())?;
            tmp.as_file().sync_all()?;
            tmp.persist(&anchor).map_err(|_| PackageError::Pending)?;
        }
        sync(agent)?;
        #[cfg(test)]
        cuts::hit("anchor");
        require(fs::read(&anchor)? == request.as_bytes())?;
        writer::decide_locked(
            &state,
            &format!("complete:{}", b.id),
            &request,
            |_| Ok(()),
            |_| {},
        )?;
        #[cfg(test)]
        cuts::hit("receipt");
        verify()?;
        require(fs::read(&anchor)? == request.as_bytes())?;
        fs::remove_file(gate)?;
        sync(agent)
    }
}

#[cfg(test)]
mod cuts {
    use super::*;
    use crate::packages::{LocalHost, Profile, Scope};
    use std::cell::Cell;
    thread_local! {pub static STOP: Cell<&'static str>=const {Cell::new("")};}
    pub fn hit(point: &str) {
        if STOP.get() == point {
            std::panic::panic_any("activation cut")
        }
    }
    fn interrupt(at: &'static str, f: impl FnOnce()) {
        STOP.set(at);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        STOP.set("");
        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"activation cut")
        );
    }
    fn service(agent: &Path, cwd: &Path, pin: &str) -> Service {
        Service::open(
            Profile {
                agent: agent.into(),
                cwd: cwd.into(),
                expected_profile: Some(pin.into()),
                trusted: true,
                offline: true,
            },
            Arc::new(LocalHost),
        )
        .unwrap()
    }
    #[test]
    fn initial_activation_last() {
        for cut in ["prepared", "genesis", "activated"] {
            let t = tempfile::tempdir().unwrap();
            let home = t.path().canonicalize().unwrap();
            let agent = home.join("native");
            let init = || Service::initialize(&agent, Arc::new(LocalHost));
            interrupt(cut, || {
                let _ = init();
            });
            let gate = agent.join(".package-prepare");
            assert!(gate.is_file());
            if cut == "prepared" {
                assert!(init().is_err());
                continue;
            }
            let pin = init().unwrap();
            assert!(!gate.exists());
            assert!(
                service(&agent, &home, &pin)
                    .inventory(Scope::Global)
                    .unwrap()
                    .is_empty()
            );
        }
    }
    #[test]
    fn repeated_activation_cuts() {
        for cut in ["project", "roster", "anchor", "receipt"] {
            let t = tempfile::tempdir().unwrap();
            let home = t.path().canonicalize().unwrap();
            let agent = home.join("native");
            let pin = Service::initialize(&agent, Arc::new(LocalHost)).unwrap();
            let cwd = home.join("p");
            fs::create_dir(&cwd).unwrap();
            let svc = service(&agent, &cwd, &pin);
            for _ in 0..2 {
                interrupt(cut, || {
                    let _ = svc.enroll_project(&cwd);
                });
                assert!(svc.inventory(Scope::Global).is_err());
                assert!(svc.config(Scope::Project).is_err());
            }
            svc.enroll_project(&cwd).unwrap();
            assert!(svc.inventory(Scope::Project).unwrap().is_empty());
            let db = Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
            assert_eq!(
                db.query_row("SELECT count(*) FROM decisions", [], |r| r.get::<_, i64>(0))
                    .unwrap(),
                3
            );
        }
    }
    #[test]
    fn lost_project_proof_after_roster_is_not_recreated() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let agent = home.join("native");
        let pin = Service::initialize(&agent, Arc::new(LocalHost)).unwrap();
        let cwd = home.join("p");
        fs::create_dir(&cwd).unwrap();
        let svc = service(&agent, &cwd, &pin);
        interrupt("roster", || {
            let _ = svc.enroll_project(&cwd);
        });
        let proof = cwd.join(".waing/.package-revision");
        fs::rename(&proof, home.join("saved")).unwrap();
        assert!(svc.enroll_project(&cwd).is_err());
        assert!(!proof.exists());
        assert!(agent.join(".package-transition").is_file());
    }

    #[test]
    fn activation_never_replaces_lost_initial_proof() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let agent = home.join("native");
        let init = || Service::initialize(&agent, Arc::new(LocalHost));
        interrupt("activated", || {
            let _ = init();
        });
        fs::rename(agent.join(".package-revision"), home.join("saved")).unwrap();
        assert!(init().is_err());
    }
    #[test]
    fn gate_binds_both_membership_digests() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().canonicalize().unwrap();
        let agent = home.join("native");
        let pin = Service::initialize(&agent, Arc::new(LocalHost)).unwrap();
        let cwd = home.join("p");
        fs::create_dir(&cwd).unwrap();
        let svc = service(&agent, &cwd, &pin);
        interrupt("project", || {
            let _ = svc.enroll_project(&cwd);
        });
        let gate = agent.join(".package-transition");
        let mut value: serde_json::Value =
            serde_json::from_slice(&fs::read(&gate).unwrap()).unwrap();
        for key in ["old_digest", "next_digest"] {
            assert_eq!(value[key].as_str().map(str::len), Some(64));
        }
        value["next_digest"] = value["old_digest"].clone();
        fs::write(&gate, value.to_string()).unwrap();
        assert!(svc.enroll_project(&cwd).is_err());
        assert!(gate.exists());
    }
}
