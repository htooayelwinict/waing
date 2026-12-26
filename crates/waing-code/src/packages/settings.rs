use super::{PackageError, Profile, Result, binding, require};
use serde_json::Value;
use std::{fs, path::Path};

pub(super) fn authorize(
    profile: &Profile,
    cwd: &Path,
    override_value: Option<bool>,
    document: &Value,
) -> Result<()> {
    require(allowed(profile, cwd, override_value, document)?)
}
/// The same decision for a reader that can continue without the project.
pub(super) fn allowed(
    profile: &Profile,
    cwd: &Path,
    override_value: Option<bool>,
    document: &Value,
) -> Result<bool> {
    resolve(
        profile,
        cwd,
        override_value,
        document,
        true,
        || None,
        || None,
    )
}

// Loading resources and admitting a local operation are separate decisions.
// Only the interactive host supplies pretrust global and UI callbacks.
fn resolve(
    profile: &Profile,
    cwd: &Path,
    override_value: Option<bool>,
    document: &Value,
    resources: bool,
    global: impl FnOnce() -> Option<bool>,
    ui: impl FnOnce() -> Option<bool>,
) -> Result<bool> {
    if let Some(value) = override_value {
        return Ok(value);
    }
    if !resources {
        return Ok(true);
    }
    if let Some(value) = global() {
        return Ok(value);
    }
    let path = profile.agent.join("trust.json");
    match fs::symlink_metadata(&path) {
        Ok(_) => {
            binding::regular(&path)?;
            let saved: Value = serde_json::from_slice(&fs::read(path)?)?;
            let map = saved.as_object().ok_or(PackageError::Unavailable)?;
            for ancestor in cwd.ancestors() {
                match map.get(ancestor.to_str().ok_or(PackageError::Unavailable)?) {
                    None | Some(Value::Null) => continue,
                    Some(Value::Bool(value)) => return Ok(*value),
                    _ => return Err(PackageError::Unavailable),
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e.into()),
    }
    Ok(
        match document.get("defaultProjectTrust").and_then(Value::as_str) {
            Some("always") => true,
            Some("never") => false,
            _ => ui().unwrap_or(false),
        },
    )
}

impl super::Service {
    /// Startup only. The host supplies eligible global callbacks, never project code.
    /// Durable choices belong to the caller's explicit trust-store operation.
    pub fn startup_trust(
        &self,
        resources: bool,
        global: impl FnOnce() -> Option<bool>,
        ui: impl FnOnce() -> Option<bool>,
    ) -> Result<bool> {
        let cwd = self.profile.cwd.canonicalize()?;
        let document = self.view(super::Scope::Global)?.document;
        resolve(
            &self.profile,
            &cwd,
            self.trust,
            &document,
            resources,
            global,
            ui,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn startup_trust_order() {
        let t = tempfile::tempdir().unwrap();
        let cwd = t.path().canonicalize().unwrap();
        let profile = Profile {
            agent: cwd.clone(),
            cwd: cwd.clone(),
            expected_profile: None,
            trusted: false,
            offline: true,
        };
        let path = cwd.join("trust.json");
        let saved = serde_json::json!({(cwd.to_str().unwrap()):true}).to_string();
        fs::write(&path, &saved).unwrap();
        let resolve = |override_value: Option<bool>,
                       resources: bool,
                       extension: Option<bool>,
                       default: &str,
                       ui: Option<bool>| {
            let doc = serde_json::json!({"defaultProjectTrust":default});
            super::resolve(
                &profile,
                &cwd,
                override_value,
                &doc,
                resources,
                || extension,
                || ui,
            )
            .unwrap()
        };
        assert!(!resolve(None, true, Some(false), "always", Some(true)));
        assert!(resolve(Some(true), true, Some(false), "never", None));
        assert!(!resolve(Some(false), false, Some(true), "always", None));
        assert_eq!(fs::read_to_string(&path).unwrap(), saved);
        fs::write(&path, "{}").unwrap();
        assert!(resolve(None, false, Some(false), "never", None));
        assert!(resolve(None, true, Some(true), "never", None));
        assert!(!resolve(None, true, None, "never", Some(true)));
        assert!(resolve(None, true, None, "ask", Some(true)));
        assert!(!resolve(None, true, None, "ask", None));
        assert_eq!(fs::read_to_string(path).unwrap(), "{}");
    }
}
