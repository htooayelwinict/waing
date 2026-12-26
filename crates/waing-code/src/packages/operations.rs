use super::generations::{Link, Stage, Staged};
use std::path::{Path, PathBuf};
// The current operation book is one protected decisions row. Replace it
// inside the same witnessed transaction as its binding and inventory.
use super::{
    PackageError as Error, Result, Scope, Service,
    binding::{self, Binding, BindingState},
    catalog, proof, require, settings,
    snapshot::Snapshot,
    source, writer,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::Write,
    time::{SystemTime, UNIX_EPOCH},
};

fn now() -> Result<u64> {
    Ok(SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| Error::Unavailable)?
        .as_secs())
}
fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
fn parse(id: &str) -> Result<(&str, u64)> {
    let bad = || Error::UnknownId;
    let (uuid, seq) = id
        .strip_prefix("v1-")
        .and_then(|s| s.split_once('-'))
        .ok_or_else(bad)?;
    if uuid.len() != 32
        || seq.len() != 16
        || !uuid
            .bytes()
            .chain(seq.bytes())
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    {
        return Err(bad());
    }
    Ok((
        uuid,
        u64::from_str_radix(seq, 16)
            .ok()
            .filter(|x| *x > 0)
            .ok_or_else(bad)?,
    ))
}

#[derive(Serialize, Deserialize, Default)]
struct Book {
    #[serde(default)]
    retired: Vec<super::generations::Retired>,
    high: u64,
    order: u64,
    entries: BTreeMap<String, Entry>,
    /// The next save completes an interrupted operation over a leftover
    /// journal. It records that completion and nothing else.
    #[serde(skip)]
    closing: bool,
}
#[derive(Serialize, Deserialize)]
struct Entry {
    start: u64,
    closed: Option<(u64, u64)>,
    digest: Option<String>,
    state: String,
    revision: i64,
    outcomes: Vec<String>,
    before: Option<String>,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    link: Option<Link>,
    /// The stage this operation may have left behind.
    #[serde(default)]
    stage: Option<Stage>,
}
impl Entry {
    fn public(&self, id: &str, b: &Binding) -> Value {
        json!({"id":id,"binding":b.id,"state":self.state,"revision":self.revision,
        "applied":self.outcomes.iter().filter(|s|s.as_str()=="applied").count(),
        "outcomes":self.outcomes,"pending":if self.closed.is_none() && self.digest.is_some(){Some(self.outcomes.len())}else{None},
        "retry":self.closed.is_none()})
    }
}
impl Book {
    /// The caller holds the executor, so no other process is staging.
    fn unstage(&mut self, b: &Binding, id: &str) -> Result<()> {
        super::generations::tidy(b)?;
        let entry = self.entries.get_mut(id).ok_or(Error::Expired)?;
        if let Some(stage) = &entry.stage {
            stage.discard(b)?;
            entry.stage = None;
        }
        Ok(())
    }
    fn load(state: &BindingState) -> Result<Self> {
        let copy = Snapshot::enrolled(state)?;
        proof::verify(&copy.db, state)?;
        let raw: Option<String> = copy
            .db
            .query_row(
                "SELECT request FROM decisions WHERE op GLOB 'ops:*'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        let mut book: Self = match raw {
            Some(s) => serde_json::from_str(&s)?,
            None => Self::default(),
        };
        book.closing =
            Snapshot::leftover(state)? && book.entries.values().any(|e| e.before.is_some());
        book.expire(now()?);
        Ok(book)
    }
    fn expire(&mut self, time: u64) {
        if self.closing {
            return;
        }
        self.entries.retain(|_, entry| match entry.closed {
            Some((at, order)) => {
                time.saturating_sub(at) < 30 * 86400 && self.order.saturating_sub(order) < 4096
            }
            None => entry.digest.is_some() || time.saturating_sub(entry.start) < 86400,
        });
    }
    /// Every save also moves retirement forward, because a save of its own
    /// would add another moment that a killed process cannot recover from.
    /// This save records which versions are idle and intact, and only then
    /// are they deleted. The next one forgets those that are gone.
    fn save(
        &mut self,
        state: &BindingState,
        change: impl FnOnce(&Transaction<'_>) -> Result<()>,
    ) -> Result<()> {
        let b = selected(state)?;
        self.retired.retain(|item| !item.gone(b));
        let idle = self.retired.iter_mut().filter(|_| !self.closing);
        for item in idle {
            // A version still being read stays for a later save.
            let _ = item.verify(b);
        }
        writer::decide_locked(
            state,
            &format!("ops:{}", writer::uuid()?),
            &serde_json::to_string(self)?,
            |tx| {
                tx.execute("DELETE FROM decisions WHERE op GLOB 'ops:*'", [])?;
                change(tx)
            },
            |_cut| {
                #[cfg(test)]
                super::parity_packages::hit(&format!("{_cut:?}"));
            },
        )?;
        for item in &self.retired {
            let _ = item.reclaim(b);
        }
        if std::mem::take(&mut self.closing) {
            self.expire(now()?);
        }
        Ok(())
    }
    fn get(&self, id: &str, b: &Binding) -> Result<&Entry> {
        let (uuid, seq) = parse(id)?;
        if uuid != b.catalog.replace('-', "") {
            return Err(Error::WrongScope);
        }
        self.entries.get(id).ok_or(if seq > self.high {
            Error::UnknownId
        } else {
            Error::Expired
        })
    }
    fn close(&mut self, state: &BindingState, id: &str, result: &str) -> Result<()> {
        let time = now()?;
        self.order = self.order.checked_add(1).ok_or(Error::Unavailable)?;
        let e = self.entries.get_mut(id).ok_or(Error::Expired)?;
        e.closed = Some((time, self.order));
        e.state = result.into();
        e.before = None;
        self.expire(time);
        self.save(state, |_| Ok(()))
    }
}
/// Accept a finished external settings edit as its own revision. The caller
/// holds the write locks and has no projection outstanding.
fn adopt(state: &BindingState, b: &Binding, book: &mut Book) -> Result<()> {
    binding::regular(&b.settings)?;
    let bytes = fs::read(&b.settings)?;
    let edited = hash(&bytes);
    let saved: String = Snapshot::enrolled(state)?.db.query_row(
        "SELECT digest FROM bindings WHERE id=?",
        [&b.id],
        |r| r.get(0),
    )?;
    if edited == saved {
        return Ok(());
    }
    let doc: Value = serde_json::from_slice(&bytes)?;
    require(doc.is_object() && doc.get("packages").is_none_or(Value::is_array))?;
    let rev = next_revision(state)?;
    book.save(state, |tx| {
        require(fs::read(&b.settings)? == bytes)?;
        revise(tx, b, &bytes, &saved, rev)
    })
}
fn next_revision(state: &BindingState) -> Result<i64> {
    writer::recover_locked(state, |_| {})?
        .checked_add(1)
        .ok_or(Error::Unavailable)
}
fn revise(tx: &Transaction<'_>, b: &Binding, doc: &[u8], old: &str, rev: i64) -> Result<()> {
    require(
        tx.execute(
            "UPDATE bindings SET document=?,digest=?,revision=? WHERE id=? AND digest=?",
            params![doc, hash(doc), rev, b.id, old],
        )? == 1,
    )?;
    tx.execute("UPDATE meta SET high_water=max(high_water,?)", [rev])?;
    Ok(())
}
fn selected(state: &BindingState) -> Result<&Binding> {
    state
        .active
        .as_ref()
        .map(|(_, b)| b)
        .ok_or(Error::Unavailable)
}
fn reconcile(state: &BindingState, book: &mut Book, id: &str) -> Result<()> {
    let b = selected(state)?;
    let e = book.get(id, b)?;
    let before = e.before.as_ref().ok_or(Error::Pending)?;
    let db = Snapshot::enrolled(state)?;
    proof::verify(&db.db, state)?;
    let target: Vec<u8> = db.db.query_row(
        "SELECT document FROM bindings WHERE id=? AND revision=?",
        params![b.id, e.revision],
        |r| r.get(0),
    )?;
    binding::regular(&b.settings)?;
    let old = fs::read(&b.settings)?;
    let root = proof::root(state)?;
    if old != target {
        require(hash(&old) == *before)?;
        let mut scratch = tempfile::NamedTempFile::new_in(&root)?;
        scratch
            .as_file()
            .set_permissions(b.settings.metadata()?.permissions())?;
        scratch.write_all(&target)?;
        scratch.as_file().sync_all()?;
        binding::regular(&b.settings)?;
        require(fs::read(&b.settings)? == old)?;
        scratch.persist(&b.settings).map_err(|_| Error::Pending)?;
    }
    File::open(root)?.sync_all()?;
    #[cfg(test)]
    super::parity_packages::hit("settings");
    if let Some(link) = &e.link {
        link.publish(b)?;
    }
    #[cfg(test)]
    super::parity_packages::hit("linked");
    // Check every destination again, right before recording completion.
    catalog::read(state)?;
    if let Some(link) = &e.link {
        require(link.published()?)?;
    }
    let done = e.outcomes.len() >= e.targets.len();
    let entry = book.entries.get_mut(id).ok_or(Error::Expired)?;
    entry.link = None;
    entry.before = None;
    if done {
        book.close(state, id, "completed")
    } else {
        entry.state = "running".into();
        book.save(state, |_| Ok(()))
    }
}
pub(super) fn pending(state: &BindingState) -> Result<bool> {
    Ok(unfinished(state)?.is_some())
}
/// The operation whose committed changes are not yet recorded as complete.
pub(super) fn unfinished(state: &BindingState) -> Result<Option<String>> {
    if state.active.is_none() {
        return Ok(None);
    }
    let mut entries = Book::load(state)?.entries.into_iter();
    Ok(entries.find(|(_, e)| e.before.is_some()).map(|(id, _)| id))
}
impl Service {
    pub(super) fn finish_projection(&self, scope: Scope) -> Result<()> {
        self.operation(scope, true, |_, _, _| Ok(()))
    }
    pub fn valid_id(id: &str) -> bool {
        parse(id).is_ok()
    }
    fn operation<T>(
        &self,
        scope: Scope,
        write: bool,
        action: impl FnOnce(&BindingState, &Binding, &mut Book) -> Result<T>,
    ) -> Result<T> {
        let mut global = binding::inspect_locked(
            &self.profile,
            Scope::Global,
            write && scope == Scope::Global,
        )?;
        self.admission.verify(&global)?;
        let local;
        let state = match scope {
            Scope::Global => &global,
            Scope::Project => {
                let doc = match catalog::read(&global) {
                    Ok(view) => view.document,
                    Err(_) if write => {
                        // Settle the global store under its own write locks,
                        // then verify it again. Any other fault still refuses.
                        drop(global);
                        self.finish_projection(Scope::Global)?;
                        global = binding::inspect(&self.profile, Scope::Global)?;
                        self.admission.verify(&global)?;
                        catalog::read(&global)?.document
                    }
                    Err(error) => return Err(error),
                };
                let cwd = self.profile.cwd.canonicalize()?;
                settings::authorize(&self.profile, &cwd, self.trust, &doc)?;
                local = binding::project_locked(
                    &self.profile.agent,
                    &cwd,
                    global.anchor.as_ref().ok_or(Error::Unavailable)?,
                    write,
                )?;
                settings::authorize(&self.profile, &cwd, self.trust, &doc)?;
                &local
            }
            Scope::Temporary => return Err(Error::Unsupported),
        };
        let b = selected(state)?;
        require(
            matches!(fs::symlink_metadata(proof::root(state)?.join(".package-transition")),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
        )?;
        if write {
            writer::recover_locked(state, |_| {})?;
        }
        let mut book = Book::load(state)?;
        if let Some(id) = book
            .entries
            .iter()
            .find(|(_, e)| e.before.is_some())
            .map(|(k, _)| k.clone())
        {
            if write {
                reconcile(state, &mut book, &id)?;
            }
        } else {
            if write {
                adopt(state, b, &mut book)?;
            }
            catalog::read(state)?;
        }
        action(state, b, &mut book)
    }
    pub fn reserve(&self, scope: Scope) -> Result<String> {
        self.operation(scope, true, |state, b, book| {
            if book
                .entries
                .values()
                .filter(|e| e.closed.is_none() && e.digest.is_none())
                .count()
                >= 256
            {
                return Err(Error::Busy);
            }
            book.high = book.high.checked_add(1).ok_or(Error::Unavailable)?;
            let id = format!("v1-{}-{:016x}", b.catalog.replace('-', ""), book.high);
            book.entries.insert(
                id.clone(),
                Entry {
                    start: now()?,
                    closed: None,
                    digest: None,
                    state: "reserved".into(),
                    revision: 0,
                    outcomes: vec![],
                    before: None,
                    targets: vec![],
                    link: None,
                    stage: None,
                },
            );
            book.save(state, |_| Ok(()))?;
            Ok(id)
        })
    }
    pub fn lookup(&self, scope: Scope, id: &str) -> Result<Value> {
        self.operation(scope, false, |_, b, book| {
            Ok(book.get(id, b)?.public(id, b))
        })
    }
    pub fn abandon(&self, scope: Scope, id: &str) -> Result<Value> {
        self.operation(scope, true, |state, b, book| {
            let entry = book.get(id, b)?;
            if entry.closed.is_none() {
                let _owner = executor(b)?;
                book.unstage(b, id)?;
                book.close(state, id, "abandoned")?;
            }
            Ok(book.get(id, b)?.public(id, b))
        })
    }
    pub fn execute(
        &self,
        scope: Scope,
        id: &str,
        verb: &str,
        source: Option<&str>,
    ) -> Result<Value> {
        require(matches!(
            verb,
            "add" | "drop" | "install" | "update" | "remove"
        ))?;
        require(source.map_or(verb == "update", |s| !s.trim().is_empty()))?;
        let cwd = self.profile.cwd.canonicalize()?;
        let key = hash(&serde_json::to_vec(&(
            scope,
            verb,
            source,
            &cwd,
            self.profile.offline,
        ))?);
        // Pin the physical executor independently of catalog locks. Staging
        // can release root locks without permitting a second executor.
        let acquires = matches!(verb, "install" | "update");
        let (binding, mut ready, executor) = self.operation(scope, true, |state, b, book| {
            let owner = executor(b)?;
            let mut ready = None;
            let entry = book.get(id, b)?;
            if entry.digest.as_ref().is_some_and(|d| *d != key)
                || (entry.closed.is_some() && entry.digest.is_none())
            {
                return Err(Error::Conflict);
            }
            if entry.digest.is_none() {
                if let Some((other, _)) = book
                    .entries
                    .iter()
                    .find(|(k, e)| *k != id && e.closed.is_none() && e.digest.is_some())
                {
                    return Err(Error::InProgress(other.clone()));
                }
                // A request that can never start leaves its reservation unused.
                if let ("install", Some(raw)) = (verb, source) {
                    source::origin(raw, &cwd, self.profile.offline)?;
                }
                let targets = targets(state, b, verb, source)?;
                // An update that cannot reach a recorded Git source is
                // refused before anything starts, not after earlier targets.
                if verb == "update" {
                    for raw in &targets {
                        if location(state, b, raw)?.0 == "git" {
                            source::origin(raw, &cwd, self.profile.offline)?;
                        }
                    }
                }
                if acquires && !targets.is_empty() {
                    // Saved with the admission, not as a decision of its own.
                    super::generations::tidy(b)?;
                    ready = Some(Stage::create(b)?);
                }
                let e = book.entries.get_mut(id).ok_or(Error::Expired)?;
                e.stage = ready.clone();
                e.targets = targets;
                e.digest = Some(key.clone());
                e.state = "running".into();
                if e.targets.is_empty() {
                    book.close(state, id, "completed")?
                } else {
                    book.save(state, |_| Ok(()))?
                }
            }
            Ok((b.clone(), ready, owner))
        })?;
        #[cfg(test)]
        super::parity_packages::hit("admitted");
        loop {
            let (receipt, next) = self.operation(scope, true, |state, b, book| {
                require(b == &binding)?;
                let e = book.get(id, b)?;
                require(e.digest.as_ref() == Some(&key))?;
                if e.closed.is_some() {
                    return Ok((e.public(id, b), None));
                }
                let raw = e
                    .targets
                    .get(e.outcomes.len())
                    .ok_or(Error::Conflict)?
                    .clone();
                // An update repeats the recorded source, whatever the same
                // spelling means from this directory.
                let recorded = (verb == "update")
                    .then(|| location(state, b, &raw))
                    .transpose()?;
                let previous = if acquires {
                    installed_commit(state, &raw)?
                } else {
                    None
                };
                let stage = if !acquires {
                    None
                } else if let Some(stage) = ready.take() {
                    Some(stage)
                } else {
                    book.unstage(b, id)?;
                    let stage = Stage::create(b)?;
                    let entry = book.entries.get_mut(id).ok_or(Error::Expired)?;
                    entry.stage = Some(stage.clone());
                    book.save(state, |_| Ok(()))?;
                    Some(stage)
                };
                Ok((Value::Null, Some((raw, recorded, previous, stage))))
            })?;
            let Some((raw, recorded, previous, stage)) = next else {
                #[cfg(test)]
                super::parity_packages::hit("released");
                return Ok(receipt);
            };
            let staged = if let Some(owned) = stage {
                let result =
                    match recorded {
                        Some((kind, path)) if kind == "local" => Ok(source::Origin::Local(path)),
                        // A Git source names an absolute repository. It must still
                        // be the recorded one.
                        Some((_, path)) => source::origin(&raw, &cwd, self.profile.offline)
                            .and_then(|found| match found {
                                source::Origin::Git(git) if git.path == path => {
                                    Ok(source::Origin::Git(git))
                                }
                                _ => Err(Error::Conflict),
                            }),
                        None => source::origin(&raw, &cwd, self.profile.offline),
                    }
                    .and_then(|origin| {
                        Staged::acquire(
                            &binding,
                            &raw,
                            &origin,
                            &owned,
                            &executor,
                            previous.as_deref(),
                        )
                    });
                match result {
                    Ok(stage) => Some(stage),
                    Err(error) => {
                        self.operation(scope, true, |state, b, book| {
                            require(b == &binding)?;
                            book.unstage(b, id)?;
                            let entry = book.entries.get_mut(id).ok_or(Error::Expired)?;
                            entry.state = "failed".into();
                            book.save(state, |_| Ok(()))
                        })?;
                        return Err(error);
                    }
                }
            } else {
                None
            };
            ready = self.operation(scope, true, |state, b, book| {
                require(b == &binding && self.profile.cwd.canonicalize()? == cwd)?;
                let e = book.get(id, b)?;
                require(
                    e.closed.is_none()
                        && e.digest.as_ref() == Some(&key)
                        && e.targets.get(e.outcomes.len()) == Some(&raw),
                )?;
                publish(state, b, book, id, verb, &raw, staged)
            })?;
        }
    }
}

fn executor(b: &Binding) -> Result<binding::Lock> {
    let f = binding::Lock::open(&b.root.join(".package-owner"))?;
    f.take(true)?;
    Ok(f)
}
fn targets(
    state: &BindingState,
    b: &Binding,
    verb: &str,
    source: Option<&str>,
) -> Result<Vec<String>> {
    if !matches!(verb, "update" | "remove") {
        return Ok(vec![source.ok_or(Error::Conflict)?.into()]);
    }
    let records = catalog::read(state)?.records;
    let Some(key) = source else {
        return Ok(records.into_iter().map(|r| r.source).collect());
    };
    if records.iter().any(|r| r.source == key) {
        return Ok(vec![key.into()]);
    }
    let mut hits = vec![];
    for record in records {
        let (_, location) = location(state, b, &record.source)?;
        if location == Path::new(key)
            || location.file_stem() == Some(key.as_ref())
            || record.path.file_name() == Some(key.as_ref())
        {
            hits.push(record.source)
        }
    }
    if hits.len() != 1 {
        return Err(Error::Conflict);
    }
    Ok(hits)
}
/// The recorded kind and location of an installed source.
fn location(state: &BindingState, b: &Binding, raw: &str) -> Result<(String, PathBuf)> {
    let db = Snapshot::enrolled(state)?;
    proof::verify(&db.db, state)?;
    let (kind, found): (String, String) = db.db.query_row(
        "SELECT kind,location FROM installs WHERE binding=? AND raw=? AND kind IN ('local','git')",
        params![b.id, raw],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok((kind, found.into()))
}
/// The commit served for this source, read from its verified payload.
fn installed_commit(state: &BindingState, raw: &str) -> Result<Option<String>> {
    let view = catalog::read(state)?;
    let Some(record) = view.records.iter().find(|r| r.source == raw) else {
        return Ok(None);
    };
    let bytes = fs::read(record.payload.join(".waing-package.json"))?;
    let doc: Value = serde_json::from_slice(&bytes)?;
    Ok(doc["source"]["commit"].as_str().map(str::to_owned))
}
fn publish(
    state: &BindingState,
    b: &Binding,
    book: &mut Book,
    id: &str,
    verb: &str,
    raw: &str,
    stage: Option<Staged>,
) -> Result<Option<Stage>> {
    let view = catalog::read(state)?;
    let mut doc = view.document;
    let old = fs::read(&b.settings)?;
    require(serde_json::from_slice::<Value>(&old)? == doc)?;
    let previous = view.records.iter().find(|r| r.source == raw);
    let link = if let Some(stage) = &stage {
        let path = previous
            .map(|r| r.path.clone())
            .unwrap_or_else(|| b.root.join(stage.serving(raw)));
        let link = Link::plan(
            b,
            path,
            previous.is_some(),
            Some(Path::new(&stage.generation).join("payload")),
        )?;
        stage.seal(b)?;
        #[cfg(test)]
        super::parity_packages::hit("sealed");
        Some(link)
    } else if verb == "remove" {
        Some(Link::plan(
            b,
            previous.ok_or(Error::Conflict)?.path.clone(),
            true,
            None,
        )?)
    } else {
        None
    };
    if verb != "update" {
        let list = doc
            .as_object_mut()
            .ok_or(Error::Unavailable)?
            .entry("packages")
            .or_insert(json!([]))
            .as_array_mut()
            .ok_or(Error::Unavailable)?;
        let matches = |v: &Value| v.as_str().or_else(|| v.get("source")?.as_str()) == Some(raw);
        if verb != "add" {
            list.retain(|v| !matches(v))
        }
        // Adding compares literal entries. A disabled object stays beside it.
        if verb == "install" || (verb == "add" && !list.contains(&json!(raw))) {
            list.push(json!(raw))
        }
    }
    if let Some(old) = link.as_ref().and_then(|link| link.old.as_ref()) {
        book.retired
            .push(super::generations::Retired::capture(b, old)?);
    }
    drop(view.records);
    let bytes = if doc == serde_json::from_slice::<Value>(&old)? {
        old.clone()
    } else {
        serde_json::to_vec(&doc)?
    };
    let rev = next_revision(state)?;
    let e = book.entries.get_mut(id).ok_or(Error::Expired)?;
    e.before = Some(hash(&old));
    e.link = link.clone();
    e.revision = rev;
    e.state = "pending".into();
    e.outcomes.push("applied".into());
    // The next target's stage is saved here, not as a decision of its own.
    let more = stage.is_some() && e.outcomes.len() < e.targets.len();
    let next = more.then(|| Stage::create(b)).transpose()?;
    e.stage = next.clone();
    book.save(state,|tx|{
        require(fs::read(&b.settings)?==old)?;
        revise(tx, b, &bytes, &hash(&old), rev)?;
        if let Some(link)=&link{
            if let Some(stage)=&stage{
                tx.execute("INSERT INTO installs VALUES(?,?,?,?,?,?,?,?,?,?,(SELECT COALESCE(MAX(ordinal),-1)+1 FROM installs)) ON CONFLICT(binding,raw) DO UPDATE SET kind=excluded.kind,location=excluded.location,revision=excluded.revision,name=excluded.name,version=excluded.version,generation=excluded.generation,digest=excluded.digest",
                    params![b.id,raw,stage.kind,stage.location.to_str().ok_or(Error::Unavailable)?,rev,stage.name,stage.version,link.path.to_str().ok_or(Error::Unavailable)?,stage.generation,stage.digest])?;
            }else{
                require(tx.execute("DELETE FROM installs WHERE binding=? AND raw=?",params![b.id,raw])?==1)?;
            }
        }
        Ok(())
    })?;
    #[cfg(test)]
    super::parity_packages::hit("committed");
    #[cfg(test)]
    if STOP.get() {
        return Err(Error::Pending);
    }
    reconcile(state, book, id)?;
    Ok(next)
}

#[cfg(test)]
thread_local! {static STOP:std::cell::Cell<bool>=const{std::cell::Cell::new(false)};}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::packages::{LocalHost, Profile};
    use std::sync::Arc;
    fn profile() -> (tempfile::TempDir, Service) {
        let t = tempfile::tempdir().unwrap();
        let cwd = t.path().canonicalize().unwrap();
        let agent = cwd.join("native");
        let host = Arc::new(LocalHost);
        let pin = Service::initialize(&agent, host.clone()).unwrap();
        let service = Service::open(
            Profile {
                agent,
                cwd,
                trusted: false,
                offline: true,
                expected_profile: Some(pin),
            },
            host,
        )
        .unwrap();
        (t, service)
    }
    #[test]
    fn before_projection_read() {
        let (_home, s) = profile();
        let id = s.reserve(Scope::Global).unwrap();
        STOP.set(true);
        assert!(matches!(
            s.execute(Scope::Global, &id, "add", Some("test")),
            Err(Error::Pending)
        ));
        STOP.set(false);
        let status = s.lookup(Scope::Global, &id).unwrap();
        assert_eq!(status["state"], "pending");
        assert_eq!(
            fs::read(s.profile.agent.join("settings.json")).unwrap(),
            b"{}"
        );
        assert_eq!(s.config(Scope::Global).unwrap(), ["test"]);
        assert_eq!(s.lookup(Scope::Global, &id).unwrap()["state"], "completed");
    }
    #[test]
    fn reservation_clock() {
        let mut book = Book::default();
        let entry = |closed| Entry {
            start: 0,
            closed,
            digest: None,
            state: "reserved".into(),
            revision: 0,
            outcomes: vec![],
            before: None,
            link: None,
            stage: None,
            targets: vec![],
        };
        book.entries.insert("reserved".into(), entry(None));
        book.entries.insert("closed".into(), entry(Some((0, 1))));
        let mut pending = entry(None);
        pending.digest = Some("active".into());
        book.entries.insert("pending".into(), pending);
        book.expire(86399);
        assert_eq!(book.entries.len(), 3);
        book.expire(86400);
        assert!(!book.entries.contains_key("reserved"));
        book.expire(86400 * 30 - 1);
        assert!(book.entries.contains_key("closed"));
        book.expire(86400 * 30);
        assert!(!book.entries.contains_key("closed"));
        assert!(book.entries.contains_key("pending"));
        book.order = 4097;
        for i in 1..=4097 {
            book.entries.insert(i.to_string(), entry(Some((0, i))));
        }
        book.expire(0);
        assert!(!book.entries.contains_key("1"));
        assert!(book.entries.contains_key("2"));
        assert_eq!(book.entries.len(), 4097);
    }
}
