// The packages a session uses: one call loads them, one call reloads them.
use super::{PackageError, Service};
use crate::automation::Packages;
use crate::extensions::{Diagnostic, Host, Package, PythonBridge, Registration};
use crate::{interactive, resources::Kind};
use serde_json::Value;
use std::sync::{Mutex, PoisonError};

/// A bridge that a reload may call from any thread.
pub type Bridge = Box<dyn Fn(&str, &mut Registration) -> Result<(), String> + Send + Sync>;

/// The packages of one running session, shared by its threads.
pub struct Loaded {
    service: Service,
    native: Vec<Package>,
    bridge: Option<Bridge>,
    host: Mutex<Host>,
}

impl Service {
    pub fn load_session(
        &self,
        model: Value,
        requested: &[&str],
        native: &[Package],
        bridge: Option<&PythonBridge>,
    ) -> Result<Host, PackageError> {
        let selection = self.select(requested)?;
        Ok(Host::load_selected(model, selection, native, bridge))
    }
    pub fn reload_session(
        &self,
        host: &mut Host,
        requested: &[&str],
        native: &[Package],
        bridge: Option<&PythonBridge>,
    ) -> Result<(), Vec<Diagnostic>> {
        let selection = self.select(requested).map_err(|_| {
            vec![(
                "".into(),
                "select".into(),
                "Package storage unavailable".into(),
            )]
        })?;
        host.reload_selected(selection, native, bridge)
    }
    /// Load every enabled package for a session whose threads share them.
    pub fn session(
        self,
        model: Value,
        native: Vec<Package>,
        bridge: Option<Bridge>,
    ) -> Result<Loaded, PackageError> {
        let borrowed = bridge.as_deref().map(|b| b as &PythonBridge);
        let host = Mutex::new(self.load_session(model, &[], &native, borrowed)?);
        Ok(Loaded {
            service: self,
            native,
            bridge,
            host,
        })
    }
}

impl Loaded {
    /// Swap or copy the set in use. Packages load, and are released, outside
    /// this lock, so it is never held across their code.
    fn current(&self, next: Option<Host>) -> Host {
        let mut host = self.host.lock().unwrap_or_else(PoisonError::into_inner);
        match next {
            Some(next) => std::mem::replace(&mut *host, next),
            None => host.lease(),
        }
    }
    /// The set in use now. The caller keeps it across a reload.
    pub fn host(&self) -> Host {
        self.current(None)
    }
    /// Load the installed set again. On refusal the old set stays in use.
    /// What a chat says about it is `Packages::reload`.
    pub fn reload(&self) -> Result<(), Vec<Diagnostic>> {
        let (service, mut next) = (&self.service, self.host());
        let bridge = self.bridge.as_deref().map(|b| b as &PythonBridge);
        service.reload_session(&mut next, &[], &self.native, bridge)?;
        self.current(Some(next));
        Ok(())
    }
}

/// The chat's own commands come before a package's, as in Python
/// (`interactive_command_dispatcher.py`, `_dispatch_prompt`). A view without
/// packages completes only its own names, and it completes all of them:
/// `interactive.rs` has no check by name to call.
fn reserved(name: &str) -> bool {
    let own = interactive::Session::new("").complete(&format!("/{name}"));
    own.iter().any(|known| known == name)
}

impl Packages for Loaded {
    fn configure(&self, ui: &mut interactive::Session) {
        let host = self.host();
        let names = |kind| host.candidates(kind).into_iter().map(|c| c.name);
        let commands = host.commands().into_iter().filter(|c| !reserved(c.0));
        ui.extensions = commands.map(|c| c.0.to_owned()).collect();
        ui.skills = names(Kind::Skills).map(|n| format!("skill:{n}")).collect();
        ui.templates = names(Kind::Prompts).collect();
    }
    fn reload(&self) -> Result<String, String> {
        let named = |path: &str, message: &str| match path {
            "" => message.to_owned(),
            path => format!("{path}: {message}"),
        };
        if let Err(problems) = Loaded::reload(self) {
            let problems: Vec<_> = problems.iter().map(|(p, _, m)| named(p, m)).collect();
            return Err(format!("Extension reload failed: {}", problems.join("; ")));
        }
        let host = self.host();
        let failed = host.diagnostics();
        let count = failed.len();
        let mut said = vec![format!(
            "Extensions reloaded (extensions: {count}; skills: 0; prompts: 0; themes: 0)"
        )];
        said.extend(
            failed
                .iter()
                .map(|(p, _, m)| format!("extension: {p}: {m}")),
        );
        let packages = host.selection().map(|s| s.diagnostics.as_slice());
        let packages = packages.unwrap_or_default().iter();
        said.extend(packages.map(|(_, about, m)| format!("package: {}", named(about, m))));
        Ok(said.join("\n"))
    }
    fn run(&self, text: &str) -> Option<Result<(), String>> {
        let host = self.host();
        let name = text.strip_prefix('/')?.split(' ').next()?;
        let path = host
            .commands()
            .into_iter()
            .find(|c| c.0 == name && !reserved(name))?
            .2
            .to_owned();
        let failed = |e: String| format!("Extension command /{name} failed ({path}): {e}");
        Some(host.execute(text).map(drop).map_err(failed))
    }
}
