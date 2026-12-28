//! Profile-local authority. Applications supply verified identity and transport.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;
use waing_connectors::google::account::permits;
pub use waing_connectors::google::account::{InboxGrant, WATCH};

#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub enum Consumer {
    Code(String),
    Watch { rule: String, revision: u64 },
    Bot { id: String, revision: u64 },
}
#[derive(Debug, Eq, PartialEq)]
pub enum AccountError {
    Denied,
    Stale,
    Unavailable,
}

struct Entry {
    grant: InboxGrant,
    client: String,
    generation: u64,
    expires: Instant,
    revoked: bool,
    rotation: u64,
    consumers: HashMap<Consumer, u64>,
}
#[derive(Default)]
struct State {
    accounts: HashMap<String, Entry>,
    serial: u64,
}
#[derive(Default, Clone)]
pub struct AccountManager {
    state: Arc<Mutex<State>>,
    // A concurrent lease check can briefly pin the state. Only managers
    // keep the owner lifetime alive.
    owner: Arc<()>,
}
pub struct AccountLease {
    state: Weak<Mutex<State>>,
    owner: Weak<()>,
    email: String,
    consumer: Consumer,
    action: String,
    generation: u64,
    serial: u64,
}
type Result<T> = std::result::Result<T, AccountError>;
impl AccountManager {
    fn state(&self) -> Result<std::sync::MutexGuard<'_, State>> {
        self.state.lock().map_err(|_| AccountError::Unavailable)
    }
    pub fn attach(
        &self,
        grant: InboxGrant,
        client: &str,
        generation: u64,
        expires: Instant,
    ) -> Result<()> {
        let mut s = self.state()?;
        if client.is_empty() || generation == 0 || Instant::now() >= expires {
            return Err(AccountError::Denied);
        }
        if s.accounts.get(grant.email()).is_some_and(|e| {
            generation <= e.generation || e.grant.subject() != grant.subject() || e.client != client
        }) {
            return Err(AccountError::Stale);
        }
        s.accounts.insert(
            grant.email().to_owned(),
            Entry {
                grant,
                client: client.into(),
                generation,
                expires,
                rotation: 0,
                revoked: false,
                consumers: HashMap::new(),
            },
        );
        Ok(())
    }
    pub fn allow(&self, account: &str, generation: u64, consumer: Consumer) -> Result<()> {
        let mut s = self.state()?;
        s.serial = s.serial.checked_add(1).ok_or(AccountError::Unavailable)?;
        let serial = s.serial;
        let e = s.accounts.get_mut(account).ok_or(AccountError::Denied)?;
        if e.revoked || e.generation != generation || Instant::now() >= e.expires {
            return Err(AccountError::Stale);
        }
        match &consumer {
            Consumer::Bot { id, revision } if !id.is_empty() && *revision > 0 => {
                if e.consumers
                    .keys()
                    .any(|c| matches!(c, Consumer::Bot{id:i,revision:r} if i==id && r>revision))
                {
                    return Err(AccountError::Stale);
                }
                e.consumers
                    .retain(|c, _| !matches!(c, Consumer::Bot{id:i,..} if i==id));
            }
            Consumer::Watch { rule, revision } if !rule.is_empty() && *revision > 0 => (),
            Consumer::Code(id) if !id.is_empty() => (),
            _ => return Err(AccountError::Denied),
        }
        e.consumers.insert(consumer, serial);
        Ok(())
    }
    pub fn select(&self, account: &str, consumer: Consumer, action: &str) -> Result<AccountLease> {
        let s = self.state()?;
        let e = s.accounts.get(account).ok_or(AccountError::Denied)?;
        if e.revoked
            || Instant::now() >= e.expires
            || !permits(action, e.grant.scopes())
            || !matches!(
                (&consumer, action),
                (Consumer::Bot { .. } | Consumer::Watch { .. }, WATCH) | (Consumer::Code(_), "google.gmail.search")
            )
        {
            return Err(AccountError::Denied);
        }
        let serial = *e.consumers.get(&consumer).ok_or(AccountError::Denied)?;
        Ok(AccountLease {
            state: Arc::downgrade(&self.state),
            owner: Arc::downgrade(&self.owner),
            email: account.into(),
            consumer,
            action: action.into(),
            generation: e.generation,
            serial,
        })
    }
    /// Passive session check. It grants no consumer access.
    pub fn is_current(&self, account: &str, generation: u64) -> bool {
        self.state().is_ok_and(|s| s.accounts.get(account).is_some_and(|entry| {
            !entry.revoked && entry.generation == generation && Instant::now() < entry.expires
        }))
    }

    pub fn revoke(&self, account: &str, generation: u64) -> Result<()> {
        let mut s = self.state()?;
        let e = s.accounts.get_mut(account).ok_or(AccountError::Denied)?;
        if generation != e.generation {
            return Err(AccountError::Stale);
        }
        e.revoked = true;
        e.expires = Instant::now();
        e.consumers.clear();
        Ok(())
    }
}
impl AccountLease {
    pub fn check(&self) -> Result<()> {
        let state = self.state.upgrade().ok_or(AccountError::Unavailable)?;
        let s = state.lock().map_err(|_| AccountError::Unavailable)?;
        if self.owner.upgrade().is_none() {
            return Err(AccountError::Unavailable);
        }
        let e = s.accounts.get(&self.email).ok_or(AccountError::Denied)?;
        if e.revoked
            || e.generation != self.generation
            || e.client.is_empty()
            || Instant::now() >= e.expires
            || !permits(&self.action, e.grant.scopes())
            || e.consumers.get(&self.consumer) != Some(&self.serial)
        {
            return Err(AccountError::Stale);
        }
        Ok(())
    }
    pub fn email(&self) -> &str {
        &self.email
    }
}

/// The Code adapter checks both the profile decision and the one-shot tool
/// lease. Revocation while the request is in flight suppresses publication.
#[cfg(feature = "google-code")]
mod code {
    use super::*;
    use serde_json::Value;
    use waing_connectors::google::{Error, Result as GoogleResult, Workspace};

    struct Scoped<W>(AccountLease, W);
    impl<W: Workspace> Workspace for Scoped<W> {
        fn permits_action(&self, account: &str, action: &str) -> bool {
            self.0.email == account
                && self.0.action == action
                && self.1.permits_action(account, action)
                && self.0.check().is_ok()
        }
        fn request(
            &self,
            service: &'static str,
            method: &'static str,
            path: &str,
            body: Option<&Value>,
        ) -> GoogleResult<Value> {
            self.request_checked(service, method, path, body, &|| true)
        }
        fn request_checked(
            &self,
            service: &'static str,
            method: &'static str,
            path: &str,
            body: Option<&Value>,
            live: &dyn Fn() -> bool,
        ) -> GoogleResult<Value> {
            let current = || live() && self.0.check().is_ok();
            if service != "gmail" || method != "GET" || body.is_some() || !current() {
                return Err(Error::Denied);
            }
            let result = self
                .1
                .request_checked(service, method, path, body, &current)?;
            if !current() {
                return Err(Error::Denied);
            }
            Ok(result)
        }
    }
    impl<W> Drop for Scoped<W> {
        fn drop(&mut self) {
            let lease = &self.0;
            if let Some(shared) = lease.state.upgrade()
                && let Ok(mut state) = shared.lock()
                && let Some(e) = state.accounts.get_mut(&lease.email)
                && e.generation == lease.generation
                && e.consumers.get(&lease.consumer) == Some(&lease.serial)
            {
                e.consumers.remove(&lease.consumer);
            }
        }
    }
    impl AccountLease {
        pub fn code_workspace<W: Workspace>(self, workspace: W) -> Result<impl Workspace> {
            self.check()?;
            if !matches!(self.consumer, Consumer::Code(_)) {
                return Err(AccountError::Denied);
            }
            Ok(Scoped(self, workspace))
        }
    }
}

pub use waing_connectors::google::account::Renewal;

/// A successful lock is exclusive across owners of the same profile.
/// Implementations keep unpublished rotations quarantined until commit.
/// There is deliberately no file or environment fallback for a locked vault.
pub trait RenewalVault {
    type Guard<'a>: LockedRenewal
    where
        Self: 'a;
    fn lock(
        &self,
        account: &str,
        client: &str,
        generation: u64,
    ) -> std::result::Result<Self::Guard<'_>, AccountError>;
}
pub trait LockedRenewal {
    /// Coalesce concurrent requests by the last published rotation. A
    /// previous interruption must be reconciled or refused before new I/O.
    fn prepare(&mut self, rotation: u64) -> Renewal;
    /// Atomically validate durable authority and publish the new version.
    fn commit(&mut self, generation: u64, rotation: u64) -> std::result::Result<(), AccountError>;
    fn quarantine(&mut self);
}

impl AccountManager {
    pub fn renew(
        &self,
        address: &str,
        generation: u64,
        rotation: u64,
        vault: &impl RenewalVault,
    ) -> Result<u64> {
        let client = {
            let s = self.state()?;
            let e = s.accounts.get(address).ok_or(AccountError::Denied)?;
            if e.generation != generation || e.revoked || rotation > e.rotation {
                return Err(AccountError::Stale);
            }
            e.client.clone()
        };
        let mut guard = vault.lock(address, &client, generation)?;
        {
            let s = self.state()?;
            let e = s.accounts.get(address).ok_or(AccountError::Denied)?;
            if e.generation != generation || e.revoked {
                return Err(AccountError::Stale);
            }
            if e.rotation > rotation {
                return Ok(e.rotation);
            }
        }
        // Disconnect must be able to win during the remote exchange.
        let started = Instant::now();
        let outcome = guard.prepare(rotation);
        let mut s = self.state()?;
        let e = s.accounts.get_mut(address).ok_or(AccountError::Denied)?;
        if e.generation != generation || e.rotation != rotation || e.revoked {
            guard.quarantine();
            return Err(AccountError::Stale);
        }
        match outcome {
            Renewal::RetryLater => Err(AccountError::Unavailable),
            Renewal::Renewed {
                grant,
                client: actual,
                lifetime,
            } if actual == client
                && grant.email() == address
                && grant.subject() == e.grant.subject()
                && permits(WATCH, grant.scopes())
                && lifetime > started.elapsed()
                && lifetime <= std::time::Duration::from_secs(3600) =>
            {
                let next = rotation.checked_add(1).ok_or(AccountError::Unavailable)?;
                if let Err(error) = guard.commit(generation, next) {
                    guard.quarantine();
                    e.revoked = true;
                    e.consumers.clear();
                    return Err(error);
                }
                e.expires = started + lifetime;
                e.rotation = next;
                Ok(next)
            }
            _ => {
                guard.quarantine();
                e.revoked = true;
                e.expires = Instant::now();
                e.consumers.clear();
                Err(AccountError::Denied)
            }
        }
    }
}

impl AccountManager {
    /// The exclusive profile owner already committed this credential rotation.
    /// Preserve live consumer leases only for the same verified identity.
    pub fn accept_rotation(&self, grant:&InboxGrant, client:&str, generation:u64,
        rotation:u64, expires:Instant)->Result<u64> {
        let mut state=self.state()?;
        let entry=state.accounts.get_mut(grant.email()).ok_or(AccountError::Denied)?;
        if entry.revoked || entry.generation!=generation || entry.rotation!=rotation ||
            entry.client!=client || entry.grant.subject()!=grant.subject() ||
            !permits(WATCH,grant.scopes()) || expires<=Instant::now() ||
            expires.saturating_duration_since(Instant::now())>std::time::Duration::from_secs(3600) {
            return Err(AccountError::Stale)
        }
        entry.rotation=rotation.checked_add(1).ok_or(AccountError::Unavailable)?;
        entry.expires=expires;
        Ok(entry.rotation)
    }
}
