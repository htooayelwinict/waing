//! Workspace service availability. No provider text or URLs in owner output.
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State { Ready, Disabled, Permission, Admin, Error }

impl State {
    pub fn label(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Disabled => "api-disabled",
            Self::Permission => "needs-permission",
            Self::Admin => "blocked-by-admin",
            Self::Error => "error",
        }
    }
}

pub fn classify(service: &str, status: u16, body: &Value) -> State {
    if !super::services::SERVICES.contains(&service) { return State::Error; }
    if (200..300).contains(&status) ||
        (matches!(service, "docs" | "sheets") && matches!(status, 400 | 404)) {
        return State::Ready;
    }
    let error = &body["error"];
    let has = |names: &[&str]| {
        error["status"].as_str().is_some_and(|s| names.contains(&s)) ||
        ["errors","details"].iter().any(|&key| error[key].as_array().is_some_and(|entries|
            entries.iter().any(|v| v["reason"].as_str().is_some_and(|s| names.contains(&s)))))
    };
    if has(&["SERVICE_DISABLED","accessNotConfigured"]) { return State::Disabled; }
    if has(&["ACCESS_TOKEN_SCOPE_INSUFFICIENT","insufficientPermissions"]) {
        return State::Permission;
    }
    if matches!(status, 400 | 403) {
        let message = error["message"].as_str().unwrap_or_default().to_ascii_lowercase();
        if ["admin", "domain policy", "not enabled for this user", "not enabled for the user",
            "not enabled for this domain", "not enabled for the domain", "mail service not enabled"]
            .iter().any(|&fragment| message.contains(fragment)) {
            return State::Admin;
        }
    }
    State::Error
}
