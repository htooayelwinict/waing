//! Session-local extension registrations. Callers supply trusted native factories
//! or an optional compatibility adapter. No interpreter or package discovery runs here.
//! A session's threads share one host. No lock is held while a handler runs.
#[cfg(all(unix, feature = "extensions"))]
pub mod plugins;
#[cfg(unix)]
use crate::packages::Selection;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError, Weak},
};

#[derive(Debug, PartialEq)]
pub enum Source {
    Local(PathBuf),
    Git(String, Option<String>),
    Python(String, Option<String>),
}

impl Source {
    /// Classify explicit sources without probing disk. Resolve home paths and bare local names upstream.
    pub fn parse(raw: &str, cwd: &Path) -> Result<Self, String> {
        let value = raw.trim();
        if value.is_empty() {
            return Err("Package source cannot be empty".into());
        }
        if value.starts_with("./") || value.starts_with("../") || Path::new(value).is_absolute() {
            return Ok(Self::Local(cwd.join(value).components().collect()));
        }
        if let Some(git) = value.strip_prefix("git+") {
            if let Some((path, rev)) = git.rsplit_once('@')
                && !rev.is_empty()
                && (path.ends_with(".git") || path.contains(".git/"))
            {
                return Ok(Self::Git(path.into(), Some(rev.into())));
            }
            return Ok(Self::Git(git.into(), None));
        }
        if !value.as_bytes()[0].is_ascii_alphanumeric() || value.contains(['\n', '\r', '\0']) {
            return Err(format!("Invalid Python package source: {raw}"));
        }
        let name = value
            .split(|c: char| !c.is_ascii_alphanumeric() && !"_.-".contains(c))
            .next()
            .unwrap();
        let revision = value
            .split_once("==")
            .and_then(|(_, v)| {
                v.trim_start()
                    .split(|c: char| c.is_whitespace() || ",;".contains(c))
                    .next()
            })
            .filter(|v| !v.is_empty())
            .map(String::from);
        Ok(Self::Python(name.into(), revision))
    }
}

type Factory = Arc<dyn Fn(&mut Registration) -> Result<(), String> + Send + Sync>;
/// Load one selected Python path into a private registration. The adapter
/// resolves legacy arity and awaits Python results before returning JSON.
/// Register the Python runtime lease release with Registration::cleanup.
/// The bridge itself runs only while packages load. What it registers is
/// called, and released, from any of the session's threads.
pub type PythonBridge<'a> = dyn Fn(&str, &mut Registration) -> Result<(), String> + 'a;
#[derive(Clone)]
pub struct Package {
    pub path: String,
    pub enabled: bool,
    /// Command or tool names denied when this selected package fails to load.
    pub required_for: Vec<String>,
    factory: Option<Factory>,
}

impl Package {
    pub fn python(path: &str) -> Self {
        Self {
            path: path.into(),
            enabled: true,
            required_for: vec![],
            factory: None,
        }
    }

    pub fn native(
        path: &str,
        f: impl Fn(&mut Registration) -> Result<(), String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            factory: Some(Arc::new(f)),
            ..Self::python(path)
        }
    }
}

type Handler<T> = Box<dyn Fn(&T, &Context) -> Result<Value, String> + Send + Sync>;
/// The session's model. Every generation of one session shares it, so a
/// change made during a reload is not lost.
type Model = Arc<Mutex<Value>>;
#[derive(Default)]
pub struct Registration {
    commands: Vec<(String, String, Handler<str>)>,
    handlers: Vec<(String, Handler<Value>)>,
    cleanup: Mutex<Vec<Box<dyn FnOnce() + Send>>>,
}

impl Registration {
    pub fn command(
        &mut self,
        name: &str,
        f: impl Fn(&str, &Context) -> Result<Value, String> + Send + Sync + 'static,
    ) {
        self.commands.push((name.into(), name.into(), Box::new(f)))
    }

    pub fn on(
        &mut self,
        event: &str,
        f: impl Fn(&Value, &Context) -> Result<Value, String> + Send + Sync + 'static,
    ) {
        self.handlers.push((event.into(), Box::new(f)))
    }

    /// Runs on whichever thread drops the last lease.
    pub fn cleanup(&mut self, f: impl FnOnce() + Send + 'static) {
        held(&self.cleanup).push(Box::new(f))
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        let cleanups = std::mem::take(&mut *held(&self.cleanup));
        for cleanup in cleanups.into_iter().rev() {
            cleanup()
        }
    }
}

/// No handler runs under these locks, so a panic cannot leave their data torn.
fn held<T>(lock: &Mutex<T>) -> MutexGuard<'_, T> {
    lock.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Reading through a context never owns the runtime, so it never releases one.
pub struct Context(Weak<Runtime>, Model);
impl Context {
    pub fn model(&self) -> Result<Value, String> {
        if self.0.strong_count() == 0 {
            return Err("This extension ctx is stale after session replacement or reload.".into());
        }
        Ok(held(&self.1).clone())
    }
}
/// Extension path, event (or "load"), and message.
pub type Diagnostic = (String, String, String);
const UNAVAILABLE: &str = "Python interpreter unavailable";
#[derive(Default)]
struct Runtime {
    #[cfg(all(unix, feature = "extensions"))]
    plugins: plugins::Slot,
    model: Model,
    packages: Vec<(String, Registration)>,
    // Dropped after the registrations that may still read these versions.
    #[cfg(unix)]
    selection: Option<Selection>,
    /// An optional bridge loaded at least one of these packages.
    bridged: bool,
    /// Python packages skipped because no bridge was supplied.
    unavailable: Vec<String>,
    denied: Vec<(String, String)>,
    diagnostics: Mutex<Vec<Diagnostic>>,
    /// Packages that failed while this runtime loaded. Still failing the same
    /// way takes nothing away, so it does not refuse a reload.
    failed: Vec<Diagnostic>,
}

impl Runtime {
    fn deny(&mut self, package: &Package) {
        for action in &package.required_for {
            self.denied.push((action.clone(), package.path.clone()));
        }
    }
}

/// A lease on one generation. Dropping the last lease releases its registrations.
pub struct Host(Arc<Runtime>);
impl Host {
    pub fn load(model: Value, packages: &[Package], bridge: Option<&PythonBridge>) -> Self {
        Self::generation(Arc::new(Mutex::new(model)), packages, bridge)
    }

    fn generation(model: Model, packages: &[Package], bridge: Option<&PythonBridge>) -> Self {
        let mut runtime = Runtime {
            model,
            ..Runtime::default()
        };
        let mut loaded = std::collections::HashMap::new();
        let mut names = std::collections::HashSet::new();
        for p in packages.iter().filter(|p| p.enabled) {
            let mut r = Registration::default();
            let result = if let Some(factory) = &p.factory {
                factory(&mut r)
            } else {
                match loaded.get(&p.path) {
                    Some(true) => continue,
                    Some(false) => {
                        runtime.deny(p);
                        continue;
                    }
                    None => {}
                }
                let result = match bridge {
                    Some(load) => load(&p.path, &mut r),
                    None => {
                        runtime.unavailable.push(p.path.clone());
                        Err(UNAVAILABLE.into())
                    }
                };
                loaded.insert(&p.path, result.is_ok());
                runtime.bridged |= result.is_ok();
                result
            };
            if let Err(error) = result {
                let entry = (p.path.clone(), "load".into(), error);
                held(&runtime.diagnostics).push(entry);
                runtime.deny(p);
                continue;
            }
            for (name, original, _) in &mut r.commands {
                let mut suffix = 1;
                while !names.insert(name.clone()) {
                    *name = format!("{original}:{suffix}");
                    suffix += 1;
                }
            }
            runtime.packages.push((p.path.clone(), r));
        }
        runtime.failed = held(&runtime.diagnostics).clone();
        Self(Arc::new(runtime))
    }

    pub fn lease(&self) -> Self {
        Self(self.0.clone())
    }

    pub fn context(&self) -> Context {
        Context(Arc::downgrade(&self.0), self.0.model.clone())
    }

    pub fn reload(&mut self, packages: &[Package], bridge: Option<&PythonBridge>) {
        #[cfg(unix)]
        if self.0.selection.is_some() {
            let message = "Package resources are in use; reload them with a new selection";
            let entry = ("".into(), "load".into(), message.into());
            return held(&self.0.diagnostics).push(entry);
        }
        let candidate = Self::generation(self.0.model.clone(), packages, bridge);
        let problems = candidate.diagnostics();
        if problems.is_empty() {
            #[cfg(all(unix, feature = "extensions"))]
            self.0.plugins.retire();
            *self = candidate;
        } else {
            held(&self.0.diagnostics).extend(problems);
        }
    }

    /// Package resources accepted together with these registrations.
    #[cfg(unix)]
    pub fn selection(&self) -> Option<&Selection> {
        self.0.selection.as_ref()
    }

    /// `packages` followed by the selected extensions, which load through
    /// the bridge.
    #[cfg(unix)]
    fn with_selected(
        selection: &Selection,
        packages: &[Package],
        bridge: Option<&PythonBridge>,
    ) -> Vec<Package> {
        let mut packages = packages.to_vec();
        for resource in selection
            .resources
            .iter()
            .filter(|r| r.kind == "extensions")
        {
            // Loading hands the path to code that may keep it.
            let path = match bridge {
                Some(_) => resource.export_path(),
                None => resource.path().to_owned(),
            };
            packages.push(Package::python(&path.to_string_lossy()));
        }
        packages
    }

    /// A new session's registrations and package resources. Nothing is in
    /// use yet, so a broken extension is reported and the rest still loads.
    #[cfg(unix)]
    pub fn load_selected(
        model: Value,
        selection: Selection,
        packages: &[Package],
        bridge: Option<&PythonBridge>,
    ) -> Self {
        let packages = Self::with_selected(&selection, packages, bridge);
        let mut runtime = Self::load(model, &packages, bridge);
        if let Some(fresh) = Arc::get_mut(&mut runtime.0) {
            fresh.selection = Some(selection);
        }
        runtime
    }

    /// Replace registrations and package resources together. Selected
    /// extensions load through the bridge, after `packages`. On refusal the
    /// current runtime keeps both. In-flight leases keep the versions they use.
    #[cfg(unix)]
    pub fn reload_selected(
        &mut self,
        selection: Selection,
        packages: &[Package],
        bridge: Option<&PythonBridge>,
    ) -> Result<(), Vec<Diagnostic>> {
        let packages = Self::with_selected(&selection, packages, bridge);
        let mut next = Self::generation(self.0.model.clone(), &packages, bridge);
        // A package in use now may not disappear because it broke. A problem
        // that was already accepted does not block later reloads.
        let now = self.0.selection.as_ref();
        let lost = now.map(|now| selection.losses(now)).unwrap_or_default();
        let refused: Vec<_> = next
            .diagnostics()
            .into_iter()
            .filter(|(path, _, _)| self.0.bridged || !next.0.unavailable.contains(path))
            .filter(|problem| !self.0.failed.contains(problem))
            .chain(lost)
            .collect();
        if !refused.is_empty() {
            held(&self.0.diagnostics).extend(refused.clone());
            return Err(refused);
        }
        // A fresh runtime has no other owner until it is published.
        Arc::get_mut(&mut next.0)
            .ok_or_else(|| vec![("".into(), "load".into(), "Runtime is already shared".into())])?
            .selection = Some(selection);
        #[cfg(all(unix, feature = "extensions"))]
        self.0.plugins.retire();
        *self = next;
        Ok(())
    }

    /// Selected resources of one kind, for the session's skill, prompt,
    /// theme and role lists. Valid while this runtime, which holds their
    /// versions, is alive.
    #[cfg(unix)]
    pub fn candidates(&self, kind: crate::resources::Kind) -> Vec<crate::resources::Candidate> {
        self.0
            .selection
            .as_ref()
            .map(|s| s.candidates(kind))
            .unwrap_or_default()
    }

    pub fn diagnostics(&self) -> Vec<Diagnostic> {
        held(&self.0.diagnostics).clone()
    }

    /// Invocation name, original registration name, and owning package in load order.
    pub fn commands(&self) -> Vec<(&str, &str, &str)> {
        self.0
            .packages
            .iter()
            .flat_map(|(path, r)| {
                r.commands
                    .iter()
                    .map(move |(n, original, _)| (n.as_str(), original.as_str(), path.as_str()))
            })
            .collect()
    }

    pub fn execute(&self, text: &str) -> Result<Option<Vec<Value>>, String> {
        let Some(command) = text.strip_prefix('/').filter(|s| !s.is_empty()) else {
            return Ok(None);
        };
        let (name, args) = command.split_once(' ').unwrap_or((command, ""));
        for (_, r) in &self.0.packages {
            for (n, original, f) in &r.commands {
                if n == name {
                    self.allowed(original)?;
                    self.allowed(name)?;
                    return Ok(Some(match f(args, &self.context())? {
                        Value::Array(items) => items,
                        _ => vec![],
                    }));
                }
            }
        }
        Ok(None)
    }

    /// Checks load failures only. Dispatch tool_call for active policy callbacks.
    pub fn allowed(&self, action: &str) -> Result<(), String> {
        if let Some((_, path)) = self.0.denied.iter().find(|(a, _)| a == action) {
            return Err(path.clone());
        }
        Ok(())
    }

    /// Whether `emit` would reach a handler for this event type.
    pub fn has_handlers(&self, kind: &str) -> bool {
        let mut handlers = self.0.packages.iter().flat_map(|(_, r)| &r.handlers);
        handlers.any(|(name, _)| name == kind)
    }

    pub fn emit(&self, event: Value) -> Result<Value, String> {
        let kind = event["type"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or("Extension event must include a string 'type'")?;
        if kind == "tool_call"
            && let Some(action) = event["toolName"].as_str()
        {
            self.allowed(action)?;
        }
        let mut result = Value::Null;
        let ctx = self.context();
        for (path, r) in &self.0.packages {
            for (name, f) in &r.handlers {
                if name != kind {
                    continue;
                }
                let value = match f(&event, &ctx) {
                    Ok(v) => v,
                    Err(e) if kind == "tool_call" => return Err(e),
                    Err(e) => {
                        held(&self.0.diagnostics).push((path.clone(), kind.into(), e));
                        continue;
                    }
                };
                match kind {
                    "tool_call" if value.is_object() => {
                        if value["block"] == true {
                            return Ok(value);
                        }
                        result = value
                    }
                    "session_before_switch"
                    | "session_before_fork"
                    | "session_before_compact"
                    | "session_before_tree" => {
                        if value["cancel"] == true {
                            return Ok(value);
                        }
                        if value.as_object().is_some_and(|v| !v.is_empty()) {
                            result = value
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(result)
    }

    /// The session changes its model from one place at a time.
    pub fn set_model(&self, model: Value, source: &str, listener: impl FnOnce(&Value, &Value)) {
        let prev = std::mem::replace(&mut *held(&self.0.model), model.clone());
        listener(&prev, &model);
        let _ = self.emit(
            json!({"type":"model_select","previousModel":prev,"model":model,"source":source}),
        );
    }
}
