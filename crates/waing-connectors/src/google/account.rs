//! Capabilities for an isolated, identity-verified inbox session.
//! Account identity comes from the trusted UserInfo exchange, never a login hint.
use super::{Error, Result, consent};

pub const WATCH: &str = "google.gmail.watch";

pub fn permits(action: &str, scopes: &[String]) -> bool {
    matches!(action, WATCH | "google.gmail.search") && consent::actions_ready(&[action], scopes)
}

#[derive(Clone)]
pub struct InboxGrant {
    subject: String,
    email: String,
    scopes: Vec<String>,
}

impl InboxGrant {
    pub fn verify(subject: &str, email: &str, scopes: &[String]) -> Result<Self> {
        let (user, domain) = email.split_once('@').ok_or(Error::Invalid)?;
        if user.is_empty()
            || domain.is_empty()
            || domain.contains('@')
            || email.len() > 320
            || email
                .chars()
                .any(|c| c.is_control() || c.is_whitespace() || ":/<>".contains(c))
            || subject.is_empty()
            || subject.len() > 255
            || !subject.bytes().all(|b| b.is_ascii_graphic())
            || !permits(WATCH, scopes)
        {
            return Err(Error::Denied);
        }
        Ok(Self {
            subject: subject.into(),
            email: email.to_lowercase(),
            scopes: scopes.to_owned(),
        })
    }
    pub fn subject(&self) -> &str {
        &self.subject
    }
    pub fn email(&self) -> &str {
        &self.email
    }
    pub fn scopes(&self) -> &[String] {
        &self.scopes
    }
}

/// Metadata from an online renewal. Credential material stays inside the
/// provider and the secure store, including during a refresh-token rotation.
pub enum Renewal {
    Renewed {
        grant: InboxGrant,
        client: String,
        lifetime: std::time::Duration,
    },
    RetryLater,
    Reconnect,
}
