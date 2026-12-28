//! A caller-supplied Google Workspace transport, bound to one Code session.
//!
//! This module neither discovers tools nor obtains credentials. The host supplies
//! a `Workspace` implementation after separately approving one exact operation.
//! The approval is consumed by `run`; every underlying connector exchange fences
//! the lease and the explicit revocation both before and after transport I/O.
use crate::core::{Error as CoreError, ToolLease};
use crate::runtime::ToolContext;
use serde_json::Value;
use std::{
    sync::{Arc, OnceLock, atomic::{AtomicBool, Ordering}},
};
pub use waing_connectors::google::{self, Workspace};

/// Retire an adapter and every approval it has issued. This handle contains no
/// account, credential, action, parameter, or transport state.
#[derive(Clone, Default)]
pub struct Revocation(Arc<AtomicBool>);
impl Revocation {
    pub fn revoke(&self) { self.0.store(true, Ordering::SeqCst); }
    pub fn revoked(&self) -> bool { self.0.load(Ordering::SeqCst) }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    Invalid,
    Revoked,
    Service(google::Error),
}

/// One host-approved operation. It is opaque and consumed by [`Adapter::run`],
/// preventing a result from being obtained by changing the action, account, or
/// parameters after the decision.
pub struct Approval {
    action: String,
    account: String,
    params: Value,
    lease: ToolLease,
    revocation: Revocation,
}

/// Bind an explicitly supplied Workspace implementation to a single Code SDK
/// session. The adapter never reads configuration, registers a tool, or looks
/// up an account or credentials.
pub struct Adapter<W> {
    workspace: W,
    lease: OnceLock<ToolLease>,
    revocation: Revocation,
}

impl<W: Workspace> Adapter<W> {
    pub fn new(workspace: W) -> Self {
        Self { workspace, lease: OnceLock::new(), revocation: Revocation::default() }
    }

    /// For a host building its registry before the first turn. Take the
    /// epoch directly from the owning SDK session.
    pub fn for_session(workspace: W, session: &crate::core::Session) -> Result<Self, CoreError> {
        let adapter = Self::new(workspace);
        adapter.lease.set(session.tool_lease()?).map_err(|_| CoreError::Revoked)?;
        Ok(adapter)
    }

    pub fn revocation(&self) -> Revocation { self.revocation.clone() }

    /// Attach this adapter to the live Code authority before any approval.
    /// A different session generation can never reuse its prior approvals.
    pub fn bind_session(&self, context: &ToolContext<'_>) -> Result<(), CoreError> {
        let lease = context.lease()?;
        if self.revocation.revoked() { return Err(CoreError::Revoked); }
        match self.lease.get() {
            Some(bound) if bound.same_authority(&lease) => Ok(()),
            Some(_) => Err(CoreError::Revoked),
            None => self.lease.set(lease).map_err(|_| CoreError::Revoked),
        }
    }

    fn live(&self, lease: &ToolLease) -> bool {
        !self.revocation.revoked()
            && self.lease.get().is_some_and(|bound| bound.same_authority(lease))
    }

    /// Validate the exact connector action and JSON parameters at the approval
    /// boundary. `services::describe` is the shared Google operation contract;
    /// unlisted actions and malformed parameter shapes never become approvals.
    pub fn approve(&self, account: &str, action: &str, params: Value) -> Result<Approval, Error> {
        let lease = self.lease.get().filter(|lease| self.live(lease)).cloned().ok_or(Error::Revoked)?;
        if account.trim().is_empty() || account.len() > 320 || !params.is_object() {
            return Err(Error::Invalid);
        }
        let accepted = waing_connectors::google::services::describe(action)
            .is_some_and(|spec| spec.accepts(&params));
        if !accepted { return Err(Error::Invalid); }
        if !self.workspace.permits_action(account, action) {
            return Err(if action == "google.gmail.search" { Error::Revoked } else { Error::Invalid });
        }
        Ok(Approval {
            action: action.to_owned(),
            account: account.to_owned(),
            params,
            lease,
            revocation: self.revocation.clone(),
        })
    }

    /// Run the one approved operation. The approval is moved into this call,
    /// and all connector requests observe the same session lease and revocation.
    pub fn run(&self, approval: Approval) -> Result<Value, Error> {
        self.run_cancellable(approval, &AtomicBool::new(false))
    }

    pub fn run_cancellable(&self, approval: Approval, abort: &AtomicBool) -> Result<Value, Error> {
        if !Arc::ptr_eq(&self.revocation.0, &approval.revocation.0) {
            return Err(Error::Revoked);
        }
        let bound = Bound { workspace: &self.workspace, adapter: self, approval: &approval, abort };
        if !bound.live() { return Err(Error::Revoked); }
        let result = google::run(&bound, &approval.account, &approval.action, &approval.params);
        // A scoped inbox lease can end while the connector assembles a page.
        if approval.action == "google.gmail.search"
            && !bound.permits_action(&approval.account, &approval.action)
        {
            return Err(Error::Revoked);
        }
        if !bound.live() { return Err(Error::Revoked); }
        result.map_err(Error::Service)
    }
}

struct Bound<'a, W> {
    workspace: &'a W,
    adapter: &'a Adapter<W>,
    approval: &'a Approval,
    abort: &'a AtomicBool,
}

impl<W: Workspace> Bound<'_, W> {
    fn live(&self) -> bool {
        !self.abort.load(Ordering::SeqCst) && self.adapter.live(&self.approval.lease)
    }

    fn exchange<T>(&self, request: impl FnOnce(&W) -> google::Result<T>) -> google::Result<T> {
        if !self.live() { return Err(google::Error::Denied); }
        let result = request(self.workspace);
        if !self.live() { return Err(google::Error::Denied); }
        result
    }
}

impl<W: Workspace> Workspace for Bound<'_, W> {
    fn permits_action(&self, account:&str, action:&str) -> bool {
        self.live() && self.workspace.permits_action(account,action)
    }
    fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>) -> google::Result<Value> {
        self.exchange(|workspace| workspace.request_checked(service, method, path, body, &|| self.live()))
    }
    fn drive_resource(&self, path: &str, key: &str) -> google::Result<Value> {
        self.exchange(|workspace| workspace.drive_resource(path, key))
    }
    fn drive_download(&self, path: &str, key: &str) -> google::Result<Vec<u8>> {
        self.exchange(|workspace| workspace.drive_download_checked(path, key, &|| self.live()))
    }
    fn zone_offset_ms(&self, zone: &str, instant_ms: i64) -> google::Result<i64> {
        self.exchange(|workspace| workspace.zone_offset_ms(zone, instant_ms))
    }
    fn download(&self, service: &'static str, path: &str) -> google::Result<Vec<u8>> {
        self.exchange(|workspace| workspace.download(service, path))
    }
    fn upload(&self, path: &str, metadata: &Value, bytes: &[u8], mime: &str) -> google::Result<Value> {
        self.exchange(|workspace| workspace.upload(path, metadata, bytes, mime))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Unused;
    impl Workspace for Unused {
        fn permits_action(&self, account:&str, action:&str) -> bool {
            account=="owner" && action=="google.gmail.search"
        }
        fn request(&self, _: &'static str, _: &'static str, _: &str, _: Option<&Value>)
            -> google::Result<Value> { panic!("unapproved workspace exchange") }
    }

    #[test]
    fn restricted_workspace_rejects_a_different_account_before_approval() {
        let adapter = Adapter::new(Unused);
        assert!(adapter.lease.set(ToolLease::default()).is_ok());
        assert!(adapter.approve("other", "google.gmail.search", json!({"query":"invoice"})).is_err());
        assert!(adapter.approve("owner", "google.drive.search", json!({"query":"invoice"})).is_err());
        assert!(adapter.approve("owner", "google.gmail.search", json!({"query":"invoice"})).is_ok());
    }

    #[test]
    fn one_session_cannot_move_a_review_between_accounts() {
        let lease = ToolLease::default();
        let first = Adapter::new(Unused);
        let second = Adapter::new(Unused);
        assert!(first.lease.set(lease.clone()).is_ok());
        assert!(second.lease.set(lease).is_ok());
        let approval = first.approve("owner", "google.gmail.search", json!({"query":"invoice"})).unwrap();
        assert_eq!(second.run(approval), Err(Error::Revoked));
    }

    #[test]
    fn cancellation_before_execution_never_opens_the_transport() {
        let adapter = Adapter::new(Unused);
        assert!(adapter.lease.set(ToolLease::default()).is_ok());
        let approval = adapter.approve("owner", "google.gmail.search", json!({"query":"invoice"})).unwrap();
        assert_eq!(adapter.run_cancellable(approval, &AtomicBool::new(true)), Err(Error::Revoked));
    }
}
