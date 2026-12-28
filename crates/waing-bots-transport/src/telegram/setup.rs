//! Account checks use the existing private Bot API client. No provider text,
//! webhook URL or token is returned to the panel.
use super::{Failure, Telegram};
use serde_json::{Value, json};
use std::time::Duration;

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Check {
    Privacy,
    Verify,
    /// Only after the owner accepts an existing webhook conflict.
    ClearWebhook,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Privacy {
    pub read_all: bool,
    pub join_groups: bool,
    pub topics: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SetupError {
    Unauthorized,
    WebhookConflict,
    RateLimited,
    Unavailable,
    Uncertain,
}

impl SetupError {
    pub fn code(self) -> &'static str {
        match self {
            Self::Unauthorized => "unauthorized",
            Self::WebhookConflict => "webhook_conflict",
            Self::RateLimited => "rate_limited",
            Self::Unavailable => "unavailable",
            Self::Uncertain => "uncertain",
        }
    }
}

fn inspect(
    account: &str, check: Check,
    mut call: impl FnMut(&'static str, &Value) -> Result<(u16, Value), Failure>,
) -> Result<Privacy, SetupError> {
    use SetupError::*;
    let mut request = |method: &'static str, body: &Value| {
        let clear = method == "deleteWebhook";
        let (status, response) = call(method, body).map_err(|failure| {
            if clear && failure == Failure::Unknown { Uncertain } else { Unavailable }
        })?;
        match status {
            200 if response["ok"] == true => Ok(response),
            401 => Err(Unauthorized),
            409 => Err(WebhookConflict),
            429 => Err(RateLimited),
            _ if clear => Err(Uncertain),
            _ => Err(Unavailable),
        }
    };
    let reply = request("getMe", &json!({}))?;
    let me = &reply["result"];
    if me["is_bot"] != true || !me["id"].as_u64().is_some_and(|id| id > 0 && id.to_string() == account) {
        return Err(Unauthorized);
    }
    let flag = |key: &str, fallback| me.get(key).map_or(Ok(fallback), |v| v.as_bool().ok_or(Unavailable));
    let privacy = Privacy {
        read_all:flag("can_read_all_group_messages", false)?,
        join_groups:flag("can_join_groups", true)?,
        topics:flag("has_topics_enabled", false)?,
    };
    if check != Check::Privacy {
        let info = request("getWebhookInfo", &json!({}))?;
        if !info["result"]["url"].as_str().ok_or(Unavailable)?.is_empty() {
            if check != Check::ClearWebhook { return Err(WebhookConflict); }
            let deleted = request("deleteWebhook", &json!({"drop_pending_updates":false}))?;
            if deleted["result"] != true { return Err(Uncertain); }
        }
    }
    Ok(privacy)
}

impl Telegram {
    pub fn check_setup(&self, check: Check) -> Result<Privacy, SetupError> {
        inspect(&self.bot, check, |method, body| self.call(method, body, Duration::from_secs(8)))
    }
}
