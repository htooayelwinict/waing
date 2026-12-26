// One frozen choice of package resources. Everything is read under the same
// shared locks, and each managed file carries a lease on its own version.
use super::{
    PackageError as Error, Profile, Record, Result, Scope, Service, binding,
    catalog::{self, View},
    generations, operations, require, settings,
    source::{self, KINDS, Manifest},
};
use serde_json::Value;
use std::{
    collections::HashSet,
    fs::{self, File},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

/// Versions whose plain path left this process's control. They stay leased
/// until exit because the receiver cannot return the lease.
static EXPORTED: Mutex<Vec<Arc<binding::Lock>>> = Mutex::new(Vec::new());

pub struct Resource {
    /// One of `extensions`, `skills`, `prompts`, `themes` or `roles`.
    pub kind: &'static str,
    pub scope: Scope,
    /// The package's exact source. None for a top-level resource.
    pub source: Option<String>,
    path: PathBuf,
    lease: Option<Arc<binding::Lock>>,
}
impl Resource {
    /// For display and reads while this resource lives. Use `export_path`
    /// before handing the path to code that may keep it.
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn read(&self) -> std::io::Result<Vec<u8>> {
        fs::read(&self.path)
    }
    /// A path whose managed bytes stay available until this process exits.
    pub fn export_path(&self) -> PathBuf {
        if let Some(lease) = &self.lease {
            let mut kept = EXPORTED.lock().unwrap_or_else(|e| e.into_inner());
            if !kept.iter().any(|held| Arc::ptr_eq(held, lease)) {
                kept.push(lease.clone());
            }
        }
        self.path.clone()
    }
}
#[derive(Default)]
pub struct Selection {
    pub resources: Vec<Resource>,
    /// Severity, source or path, and message.
    pub diagnostics: Vec<(String, String, String)>,
    /// Extension paths that could not be used, with the source they belong to.
    unread: Vec<(Option<String>, String)>,
}
impl Selection {
    /// Problems that would take away something `now` supplies. A problem that
    /// `now` already had, or a deliberate removal, is not one.
    pub(crate) fn losses(&self, now: &Self) -> Vec<(String, String, String)> {
        let packages = self.diagnostics.iter().filter(|entry| {
            !now.diagnostics.contains(entry)
                && now
                    .resources
                    .iter()
                    .any(|r| r.source.as_ref() == Some(&entry.1))
        });
        let packages = packages.map(|(_, about, message)| (about, message.as_str()));
        let files = self.unread.iter().filter(|entry| {
            !now.unread.contains(entry)
                && now
                    .resources
                    .iter()
                    .any(|r| r.kind == "extensions" && r.source == entry.0)
        });
        let files = files.map(|(_, path)| (path, "Extension cannot be read"));
        packages
            .chain(files)
            .map(|(about, message)| (about.clone(), "select".into(), message.into()))
            .collect()
    }
}

impl Selection {
    /// Resources of one kind in the form the session's resource lists use.
    /// A skill is named after its folder when its file is `SKILL.md`.
    pub fn candidates(&self, kind: crate::resources::Kind) -> Vec<crate::resources::Candidate> {
        use crate::resources::{Candidate, Kind, Scope as Place};
        let label = match kind {
            Kind::Skills => "skills",
            Kind::Prompts => "prompts",
            Kind::Themes => "themes",
            Kind::Roles => "roles",
        };
        let name = |path: &Path| {
            let named = if path.file_name() == Some("SKILL.md".as_ref()) {
                path.parent().and_then(Path::file_name)
            } else {
                path.file_stem()
            };
            named.map(|n| n.to_string_lossy().into_owned())
        };
        self.resources
            .iter()
            .filter(|r| r.kind == label)
            .filter_map(|r| {
                let scope = match r.scope {
                    Scope::Global => Place::Global,
                    Scope::Project => Place::Project,
                    Scope::Temporary => Place::Temporary,
                };
                Some(Candidate::new(&name(&r.path)?, scope, r.path.clone()))
            })
            .collect()
    }
}

/// A validated local directory referenced by one service, never installed.
pub(super) struct Temporary {
    raw: String,
    location: PathBuf,
}
impl Temporary {
    fn record(&self) -> Result<Record> {
        let package = Manifest::read(&self.location)?;
        package.validate(&self.location)?;
        Ok(Record {
            source: self.raw.clone(),
            scope: Scope::Temporary,
            path: self.location.clone(),
            version: package.version,
            _lease: None,
            payload: self.location.clone(),
        })
    }
}

struct Builder<'a> {
    profile: &'a Profile,
    cwd: &'a Path,
    /// The working directory may supply configured packages.
    trusted: bool,
    kinds: &'a [&'static str],
    installed: Vec<&'a Record>,
    stores: Vec<&'a Path>,
    result: Selection,
}
impl Builder<'_> {
    fn note(&mut self, severity: &str, about: &str, message: impl Into<String>) {
        let entry = (severity.into(), about.into(), message.into());
        self.result.diagnostics.push(entry);
    }
    /// Lease a file inside a managed store. Only a served version qualifies.
    fn add(
        &mut self,
        kind: &'static str,
        scope: Scope,
        source: Option<&str>,
        path: PathBuf,
    ) -> Result<()> {
        let mut lease = None;
        if self.stores.iter().any(|root| path.starts_with(root)) {
            let Some(owner) = self.installed.iter().find(|r| path.starts_with(&r.payload)) else {
                let about = path.display().to_string();
                self.note(
                    "warning",
                    &about,
                    "Resource is not part of an installed package version",
                );
                return Ok(());
            };
            lease = Some(generations::pin(
                owner.payload.parent().ok_or(Error::Unavailable)?,
            )?);
        }
        self.result.resources.push(Resource {
            kind,
            scope,
            source: source.map(str::to_owned),
            path,
            lease,
        });
        Ok(())
    }
    fn unread(&mut self, kind: &str, source: Option<&str>, path: &Path) {
        if kind == "extensions" {
            let entry = (source.map(str::to_owned), path.display().to_string());
            self.result.unread.push(entry);
        }
    }
    /// Bad paths are reported and the rest stays usable.
    fn search(
        &mut self,
        path: &Path,
        kind: &str,
        source: Option<&str>,
        within: Option<&Path>,
    ) -> Vec<PathBuf> {
        let found = search(path, kind, within);
        for (path, message) in found.problems {
            self.note("warning", &path.display().to_string(), message);
            self.unread(kind, source, &path);
        }
        found.files
    }
    fn package(&mut self, root: &Path, scope: Scope, raw: &str) -> Result<()> {
        let found = root.canonicalize().map_err(Error::from).and_then(|root| {
            let package = Manifest::read(&root)?;
            package.validate(&root)?;
            Ok((package, root))
        });
        let (package, root) = match found {
            Ok(found) => found,
            Err(_) => {
                self.note("error", raw, "Package or its manifest cannot be used");
                return Ok(());
            }
        };
        for &kind in self.kinds {
            let places: Vec<PathBuf> = match package.resources.get(kind) {
                None => vec![root.join(kind)],
                Some(listed) => listed
                    .iter()
                    .filter(|entry| !entry.starts_with('!'))
                    .map(|entry| root.join(entry))
                    .collect(),
            };
            for path in places {
                for file in self.search(&path, kind, Some(raw), Some(&root)) {
                    if file.starts_with(&root) {
                        self.add(kind, scope, Some(raw), file)?;
                    } else {
                        let about = file.display().to_string();
                        self.note("error", &about, "Resource is outside its package");
                        self.unread(kind, Some(raw), &file);
                    }
                }
            }
        }
        Ok(())
    }
    fn requested(&mut self, raw: &str, explicit: bool, temporary: &[Temporary]) -> Result<()> {
        if let Some(record) = self.installed.iter().copied().find(|r| r.source == raw) {
            return self.package(&record.payload, record.scope, raw);
        }
        if let Some(held) = temporary.iter().find(|t| t.raw == raw) {
            return self.package(&held.location, Scope::Temporary, raw);
        }
        // A shared setting must not turn an untrusted directory into code.
        let own = || source::independent(raw, self.cwd);
        match source::local(raw, &self.profile.cwd, self.profile.offline) {
            Ok(root) if explicit || self.trusted || own() => {
                self.package(&root, Scope::Temporary, raw)?
            }
            Err(Error::Invalid) => {
                self.note("error", raw, format!("Invalid package source: {raw}"))
            }
            _ => self.note(
                "warning",
                raw,
                format!(
                    "Configured package \"{raw}\" is not installed; run package install explicitly"
                ),
            ),
        }
        Ok(())
    }
}

/// Global entries then project entries. The first mention sets the order and
/// the last one decides whether the source is enabled.
fn configured<'a>(views: &[&'a View]) -> Vec<(&'a str, bool)> {
    let mut found: Vec<(&str, bool)> = vec![];
    let entries = views
        .iter()
        .filter_map(|view| view.document.get("packages")?.as_array())
        .flatten();
    for entry in entries {
        let (raw, enabled) = match entry {
            Value::String(raw) => (raw.as_str(), true),
            other => match other.get("source").and_then(Value::as_str) {
                Some(raw) => (raw, other.get("enabled") != Some(&Value::Bool(false))),
                None => continue,
            },
        };
        match found.iter_mut().find(|(known, _)| *known == raw) {
            Some(known) => known.1 = enabled,
            None => found.push((raw, enabled)),
        }
    }
    found
}

impl Service {
    /// Select configured, requested and installed packages plus top-level
    /// resources. Project data takes part only when trusted and enrolled.
    pub fn select(&self, requested: &[&str]) -> Result<Selection> {
        self.settled(|pending| self.read_selection(requested, false, pending))
    }
    /// Global extensions only, for resolving trust before project data loads.
    pub fn select_pretrust(&self) -> Result<Selection> {
        self.settled(|pending| self.read_selection(&[], true, pending))
    }
    fn read_selection(
        &self,
        requested: &[&str],
        pretrust: bool,
        pending: &mut Option<Scope>,
    ) -> Result<Selection> {
        let global = binding::inspect(&self.profile, Scope::Global)?;
        self.admission.verify(&global)?;
        let shared = settle(current(&global), Scope::Global, pending)?;
        let cwd = self.profile.cwd.canonicalize()?;
        let trusted = || settings::allowed(&self.profile, &cwd, self.trust, &shared.document);
        let store = cwd.join(".waing/packages");
        let anchor = global.anchor.as_ref().filter(|a| {
            a.bindings
                .iter()
                .any(|b| b.scope == "project" && b.root == store)
        });
        let mut local = None;
        let open = !pretrust && trusted()?;
        if let Some(anchor) = anchor
            && open
        {
            let state = binding::project(&self.profile.agent, &cwd, anchor)?;
            let view = settle(current(&state), Scope::Project, pending)?;
            local = Some((state, view));
        }
        let mut views = vec![&shared];
        views.extend(local.as_ref().map(|(_, view)| view));
        let agent = self.profile.agent.canonicalize()?;
        let mut build = Builder {
            profile: &self.profile,
            cwd: &cwd,
            trusted: open,
            kinds: if pretrust { &KINDS[..1] } else { &KINDS },
            installed: views.iter().flat_map(|view| &view.records).collect(),
            stores: global
                .anchor
                .iter()
                .flat_map(|a| a.bindings.iter().map(|b| b.root.as_path()))
                .collect(),
            result: Selection::default(),
        };
        let held = self.temporary.lock().map_err(|_| Error::Busy)?;
        let temporary: &[Temporary] = if pretrust { &[] } else { &held };
        let known = configured(&views);
        let enabled = known.iter().filter(|(_, on)| *on).map(|(raw, _)| *raw);
        let mut seen = HashSet::new();
        for raw in enabled.chain(requested.iter().copied()) {
            if seen.insert(raw) {
                build.requested(raw, requested.contains(&raw), temporary)?;
            }
        }
        let skip = |raw: &str| seen.contains(raw) || known.iter().any(|(k, _)| *k == raw);
        for record in build.installed.clone() {
            if !skip(&record.source) {
                build.package(&record.payload, record.scope, &record.source)?;
            }
        }
        for held in temporary.iter().filter(|t| !skip(&t.raw)) {
            build.package(&held.location, Scope::Temporary, &held.raw)?;
        }
        let mut bases = vec![(agent, Scope::Global)];
        if local.is_some() {
            bases.push((cwd.join(".waing"), Scope::Project));
        }
        for (base, scope) in bases {
            for &kind in build.kinds {
                let root = base.join(kind);
                for file in build.search(&root, kind, None, None) {
                    // Discovery follows links and returns canonical paths. A
                    // global link does not let the project bypass trust. Keep
                    // actual global files when cwd is e.g. the user's HOME.
                    if !open && file.starts_with(&cwd) && !file.starts_with(&root) {
                        build.note(
                            "warning",
                            &file.display().to_string(),
                            "Global resource points into an untrusted project",
                        );
                        continue;
                    }
                    build.add(kind, scope, None, file)?;
                }
            }
        }
        let result = build.result;
        require(self.profile.cwd.canonicalize()? == cwd && (local.is_none() || trusted()?))?;
        let current = binding::inspect(&self.profile, Scope::Global)?;
        self.admission.verify(&current)?;
        require(current.anchor == global.anchor)?;
        Ok(result)
    }

    /// Reference a local package for this service only. Nothing is copied or
    /// saved, and another service never sees it.
    pub fn attach(&self, raw: &str) -> Result<Record> {
        let location = source::local(raw, &self.profile.cwd, self.profile.offline)?;
        // Installed versions are selected by source, with a lease.
        if let Some(anchor) = binding::inspect(&self.profile, Scope::Global)?.anchor
            && anchor
                .bindings
                .iter()
                .any(|b| location.starts_with(&b.root))
        {
            return Err(Error::Invalid);
        }
        let held = Temporary {
            raw: raw.into(),
            location,
        };
        let record = held.record()?;
        let mut list = self.temporary.lock().map_err(|_| Error::Busy)?;
        list.retain(|t| t.raw != raw);
        list.push(held);
        Ok(record)
    }
    /// Forget a temporary reference. Its directory is never touched.
    pub fn detach(&self, identifier: &str) -> Result<bool> {
        let mut list = self.temporary.lock().map_err(|_| Error::Busy)?;
        let exact = list.iter().position(|t| t.raw == identifier);
        let mut named = list.iter().enumerate().filter(|(_, t)| {
            t.location == Path::new(identifier)
                || t.location.file_name() == Some(identifier.as_ref())
                || t.location.file_stem() == Some(identifier.as_ref())
        });
        let index = match (exact, named.next(), named.next()) {
            (Some(index), _, _) | (None, Some((index, _)), None) => index,
            (None, None, _) => return Ok(false),
            _ => return Err(Error::Conflict),
        };
        list.remove(index);
        Ok(true)
    }
    pub(super) fn attached(&self) -> Result<Vec<Record>> {
        let list = self.temporary.lock().map_err(|_| Error::Busy)?;
        // A directory that vanished or broke is reported by `select`.
        Ok(list.iter().filter_map(|t| t.record().ok()).collect())
    }
}

fn current(state: &binding::BindingState) -> Result<View> {
    if operations::pending(state)? {
        return Err(Error::Pending);
    }
    let view = catalog::load(state)?;
    if view.edited {
        // A write access checks a hand edit and records it as a revision.
        return Err(Error::Pending);
    }
    Ok(view)
}
/// A read that stopped at recoverable state names the scope to settle.
fn settle<T>(result: Result<T>, scope: Scope, pending: &mut Option<Scope>) -> Result<T> {
    if matches!(result, Err(Error::Pending)) {
        *pending = Some(scope);
    }
    result
}

const SKIPPED: [&str; 8] = [
    ".git",
    ".mypy_cache",
    ".pytest_cache",
    ".ruff_cache",
    "__pycache__",
    "build",
    "dist",
    "node_modules",
];
#[derive(Default)]
struct Found {
    files: Vec<PathBuf>,
    problems: Vec<(PathBuf, &'static str)>,
}
/// Find one kind of resource below `path`. The naming and ignore rules are
/// those of `resources::discover`, which has no extension kind and fails as a
/// whole on one bad path. Links to directories are followed once, and never
/// out of `within`.
fn search(path: &Path, kind: &str, within: Option<&Path>) -> Found {
    let (suffix, entries): (&str, &[&str]) = match kind {
        "extensions" => ("py", &["__init__.py", "index.py"]),
        "skills" => ("md", &["SKILL.md"]),
        "prompts" => ("md", &[]),
        _ => ("json", &[]),
    };
    let mut found = Found::default();
    if fs::symlink_metadata(path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return found;
    }
    let patterns: Vec<String> = [".gitignore", ".ignore", ".fdignore"]
        .iter()
        .filter_map(|name| fs::read_to_string(path.join(name)).ok())
        .flat_map(|text| {
            text.lines()
                .map(|l| l.trim().to_owned())
                .collect::<Vec<_>>()
        })
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    let relative = |p: &Path| {
        let below = p.strip_prefix(path).unwrap_or(p);
        below.to_string_lossy().into_owned()
    };
    let mut visited = HashSet::new();
    let mut stack = vec![path.to_owned()];
    while let Some(next) = stack.pop() {
        let top = next == path;
        let dir = next.is_dir();
        let name = next.file_name().unwrap_or_default();
        if !top
            && (dir && SKIPPED.iter().any(|s| name == *s)
                || ignored(&relative(&next), dir, &patterns))
        {
            continue;
        }
        let Ok(real) = next.canonicalize() else {
            found.problems.push((next, "Resource cannot be read"));
            continue;
        };
        if !dir {
            if real.is_file() && next.extension().is_some_and(|x| x == suffix) {
                found.files.push(real);
            }
            continue;
        }
        if within.is_some_and(|root| !real.starts_with(root)) {
            let message = "Directory is outside its package";
            found.problems.push((next, message));
            continue;
        }
        if !visited.insert(real) {
            let message = "Directory was already searched through another path";
            found.problems.push((next, message));
            continue;
        }
        // Every skill directory has an entry file. An extension package has
        // one only at its root.
        let entry = entries
            .iter()
            .map(|name| next.join(name))
            .find(|p| {
                // Anything present, or not provably absent, is the entry.
                (top || kind == "skills")
                    && !matches!(fs::symlink_metadata(p), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            });
        if let Some(entry) = entry {
            if top || !ignored(&relative(&entry), false, &patterns) {
                // No fallback: another file would silently replace this one.
                match entry.canonicalize() {
                    // A pipe would block here, so check the type first.
                    Ok(real) if real.is_file() && File::open(&real).is_ok() => {
                        found.files.push(real)
                    }
                    _ => found.problems.push((entry, "Resource cannot be read")),
                }
            }
            continue;
        }
        let listed = fs::read_dir(&next).and_then(|items| {
            items
                .map(|e| Ok(e?.path()))
                .collect::<std::io::Result<Vec<_>>>()
        });
        match listed {
            Ok(mut children) => {
                children.sort();
                stack.extend(children.into_iter().rev());
            }
            Err(_) => found.problems.push((next, "Directory cannot be read")),
        }
    }
    found
}
fn ignored(relative: &str, dir: bool, patterns: &[String]) -> bool {
    let mut result = false;
    for raw in patterns {
        let pattern = raw.strip_prefix('!').unwrap_or(raw);
        let name = pattern.trim_matches('/');
        if name.is_empty() || (pattern.ends_with('/') && !dir) {
            continue;
        }
        let hit = if name.contains('/') {
            glob(relative, name) || glob(relative, &format!("{name}/**"))
        } else {
            relative.split('/').any(|part| glob(part, name))
        };
        if hit {
            result = !raw.starts_with('!');
        }
    }
    result
}
/// `*` and `?` only, in linear space and without recursion.
fn glob(text: &str, pattern: &str) -> bool {
    let (text, pattern): (Vec<char>, Vec<char>) =
        (text.chars().collect(), pattern.chars().collect());
    let (mut t, mut p, mut star) = (0, 0, None);
    while t < text.len() {
        if pattern.get(p) == Some(&'*') {
            star = Some((p, t));
            p += 1;
        } else if pattern.get(p).is_some_and(|c| *c == '?' || *c == text[t]) {
            t += 1;
            p += 1;
        } else if let Some((at, from)) = star {
            star = Some((at, from + 1));
            t = from + 1;
            p = at + 1;
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}
