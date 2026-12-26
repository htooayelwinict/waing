#[cfg(unix)]
mod binding;
#[cfg(unix)]
mod catalog;
#[cfg(unix)]
mod generations;
#[cfg(unix)]
mod git;
#[cfg(unix)]
mod legacy;
#[cfg(unix)]
mod operations;
#[cfg(unix)]
mod proof;
#[cfg(unix)]
mod provision;
#[cfg(unix)]
mod selection;
#[cfg(unix)]
mod session;
#[cfg(unix)]
mod settings;
#[cfg(unix)]
mod snapshot;
#[cfg(unix)]
mod source;
#[cfg(unix)]
mod writer;
#[cfg(unix)]
#[allow(unused_imports)] // Resource is exported for package_api.
pub use selection::{Resource, Selection};
#[cfg(unix)]
pub use session::{Bridge, Loaded};
use std::{path::PathBuf, sync::Arc};

#[derive(Debug)]
pub enum PackageError {
    Unknown,
    Pending,
    Conflict,
    Busy,
    Unavailable,
    Unsupported,
    Expired,
    WrongScope,
    UnknownId,
    InProgress(String),
    Offline,
    /// The request or package is malformed. Retrying it unchanged cannot help.
    Invalid,
}
impl PackageError {
    /// What the user can do about this refusal.
    pub fn advice(&self) -> Option<String> {
        match self {
            Self::InProgress(id) => Some(format!(
                "Package operation {id} is still pending. Finish it first: run the same command again with --operation-id {id}."
            )),
            _ => None,
        }
    }
}
type Result<T> = std::result::Result<T, PackageError>;
impl From<std::io::Error> for PackageError {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}
impl From<rusqlite::Error> for PackageError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unavailable
    }
}
impl From<serde_json::Error> for PackageError {
    fn from(_: serde_json::Error) -> Self {
        Self::Unavailable
    }
}
#[derive(Clone, Copy, serde::Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    Global,
    Project,
    Temporary,
}
#[derive(serde::Serialize)]
pub struct Record {
    pub source: String,
    pub scope: Scope,
    pub path: PathBuf,
    pub version: Option<String>,
    #[cfg(unix)]
    #[serde(skip)]
    /// Absent for a referenced directory, which is never retired.
    _lease: Option<Arc<binding::Lock>>,
    #[cfg(unix)]
    #[serde(skip)]
    payload: PathBuf,
}
#[cfg(unix)]
impl Record {
    /// Stable bytes for the lifetime of this record. The public path is the serving link.
    pub fn payload(&self) -> &std::path::Path {
        &self.payload
    }
}
pub struct Profile {
    pub agent: PathBuf,
    pub cwd: PathBuf,
    pub expected_profile: Option<String>,
    pub trusted: bool,
    pub offline: bool,
}
pub trait Host: Send + Sync {
    fn can_exclude_legacy(&self, root: &std::path::Path) -> bool;
}
#[derive(Default)]
pub struct LocalHost;
impl LocalHost {
    pub fn new() -> Self {
        Self
    }
}
impl Host for LocalHost {
    fn can_exclude_legacy(&self, _: &std::path::Path) -> bool {
        false
    }
}
pub struct Service {
    #[cfg(unix)]
    admission: binding::Admission,
    profile: Profile,
    _host: Arc<dyn Host>,
    trust: Option<bool>,
    #[cfg(unix)]
    temporary: std::sync::Mutex<Vec<selection::Temporary>>,
}
impl Service {
    pub fn open(profile: Profile, host: Arc<dyn Host>) -> Result<Self> {
        let trust = profile.trusted.then_some(true);
        Self::open_with_trust(profile, host, trust)
    }
    pub fn open_with_trust(
        profile: Profile,
        host: Arc<dyn Host>,
        trust: Option<bool>,
    ) -> Result<Self> {
        #[cfg(unix)]
        let admission = binding::Admission::pin(&profile)?;
        #[cfg(not(unix))]
        return Err(PackageError::Unsupported);
        #[cfg(unix)]
        Ok(Self {
            admission,
            trust,
            profile,
            _host: host,
            temporary: Default::default(),
        })
    }
    pub fn inventory(&self, scope: Scope) -> Result<Vec<Record>> {
        #[cfg(unix)]
        if self.admission.released {
            require(scope == Scope::Global)?;
            return self.admission.released_inventory(&self.profile);
        }
        #[cfg(unix)]
        if scope == Scope::Temporary {
            return self.attached();
        }
        #[cfg(unix)]
        return Ok(self.view(scope)?.records);
        #[cfg(not(unix))]
        Err(PackageError::Unsupported)
    }
    pub fn config(&self, scope: Scope) -> Result<Vec<String>> {
        #[cfg(unix)]
        {
            let view = self.view(scope)?;
            let Some(packages) = view.document.get("packages") else {
                return Ok(vec![]);
            };
            Ok(packages
                .as_array()
                .ok_or(PackageError::Unavailable)?
                .iter()
                .filter_map(|entry| entry.as_str().or_else(|| entry.get("source")?.as_str()))
                .map(str::to_owned)
                .collect())
        }
        #[cfg(not(unix))]
        Err(PackageError::Unsupported)
    }
    #[cfg(unix)]
    fn view(&self, scope: Scope) -> Result<catalog::View> {
        self.settled(|pending| self.read_view(scope, pending))
    }
    #[cfg(unix)]
    fn settled<T>(&self, read: impl Fn(&mut Option<Scope>) -> Result<T>) -> Result<T> {
        // Release shared locks before reconciling a witnessed pending operation.
        // The exclusive path repeats binding, trust and revision checks.
        for _ in 0..2 {
            let mut pending = None;
            let result = read(&mut pending);
            let Some(target) = pending else { return result };
            self.finish_projection(target)?;
        }
        read(&mut None)
    }
    #[cfg(unix)]
    fn read_view(&self, scope: Scope, pending: &mut Option<Scope>) -> Result<catalog::View> {
        let state = binding::inspect(&self.profile, Scope::Global)?;
        self.admission.verify(&state)?;
        if operations::pending(&state)? {
            *pending = Some(Scope::Global);
            return Err(PackageError::Pending);
        }
        let global = catalog::read(&state)?;
        let result = match scope {
            Scope::Global => global,
            Scope::Project => {
                let cwd = self.profile.cwd.canonicalize()?;
                let anchor = state.anchor.as_ref().ok_or(PackageError::Unavailable)?;
                let authorize =
                    || settings::authorize(&self.profile, &cwd, self.trust, &global.document);
                authorize()?;
                let local = binding::project(&self.profile.agent, &cwd, anchor)?;
                if operations::pending(&local)? {
                    *pending = Some(Scope::Project);
                    return Err(PackageError::Pending);
                }
                let result = catalog::read(&local)?;
                require(self.profile.cwd.canonicalize()? == cwd)?;
                authorize()?;
                binding::project(&self.profile.agent, &cwd, anchor)?;
                result
            }
            Scope::Temporary => return Err(PackageError::Unsupported),
        };
        let current = binding::inspect(&self.profile, Scope::Global)?;
        self.admission.verify(&current)?;
        require(current.anchor == state.anchor)?;
        Ok(result)
    }
}
fn require(valid: bool) -> Result<()> {
    if valid {
        Ok(())
    } else {
        Err(PackageError::Unavailable)
    }
}

#[cfg(all(test, unix))]
#[path = "../../../waing-cli/tests/package_support/fixture.rs"]
mod fixture;
#[cfg(all(test, unix))]
mod parity_packages;
#[cfg(all(test, unix))]
mod writer_tests;
