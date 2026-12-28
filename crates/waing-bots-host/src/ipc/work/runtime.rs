//! Trusted bridge from a host-admitted coding runtime to the personal-work
//! controls. The bridge deliberately has no constructor from IPC JSON: its
//! caller must already hold the retained work reservation and the live coding
//! capability supplied by the local Waing runtime.
use super::{coding::{ApprovedWork, Coding}, delegation, Host, Result};
use serde_json::Value;

/// Immutable facts recorded when the local runtime accepted the reservation.
/// They are display-safe identifiers only; the capability and its approval
/// remain borrowed and cannot be reconstructed from this value.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Binding {
    pub workspace: String,
    pub session: String,
    pub generation: i64,
    pub identity: [u8; 32],
}

/// A concrete, local coding path. It keeps the Waing `Coding` capability
/// borrowed for its full lifetime, while `ApprovedWork` rechecks the active
/// workspace identity and the same Bot/work/generation before every control.
pub struct Runtime<'a> {
    approved: ApprovedWork<'a>,
    binding: Binding,
}

impl Host {
    /// Bind one local coding capability to an existing Orca work reservation.
    /// `work` comes from delegation, not a personal panel request, and the
    /// returned runtime has no route to start a process or run a shell.
    pub fn coding_runtime<'a>(
        &'a self,
        bot: &str,
        work: &delegation::Work,
        driver: &'a dyn Coding,
    ) -> Result<Runtime<'a>> {
        let approved = self.coding_work(bot, work, driver)?;
        let binding = approved.binding();
        Ok(Runtime { approved, binding })
    }
}

impl Runtime<'_> {
    pub fn binding(&self) -> &Binding { &self.binding }

    /// Dispatch one already-approved control. `ApprovedWork::request` adds
    /// the pinned work id and generation itself and refuses caller-supplied
    /// substitutes, so personal panel data cannot switch workspaces or chats.
    pub fn request(&self, input: Value) -> Result<Value> {
        self.approved.request(input)
    }
}

use std::sync::{Arc,Weak};

/// Private owner approval for a single exact control. Only the workspace
/// owner keeps a strong reference. Dropping it withdraws unused permission.
#[must_use]
pub struct PanelPermit {
    driver: Arc<dyn Coding + Send>,
    binding: Binding,
}

pub(crate) type Pending = std::collections::HashMap<String,Weak<PanelPermit>>;

fn key(bot:&str,request:&Value)->String {
    crate::imports::sha256(waing_bots_wire::canonical(&serde_json::json!([bot,request])).as_bytes())
}

impl Host {
    /// A trusted coding application calls this after its owner reviewed
    /// the command. Neither the CLI nor a saved reservation can mint one.
    pub fn approve_work_panel(&self,bot:&str,work:&delegation::Work,
        driver:Arc<dyn Coding + Send>, request:&Value)->Result<Arc<PanelPermit>> {
        if request["workId"].as_i64()!=Some(work.id) ||
            request["generation"].as_i64()!=Some(work.generation) ||
            !matches!(request["action"].as_str(),Some("inspect"|"chooseBase"|"steer"|
                "stop"|"takeOver"|"releaseBotHome")) {
            return Err(super::invalid());
        }
        let binding=self.coding_work(bot,work,driver.as_ref())?.binding();
        let permit=Arc::new(PanelPermit { driver,binding });
        let mut pending=self.work_permits.lock().map_err(|_|crate::fault("storage_error"))?;
        pending.retain(|_,weak|weak.strong_count()>0);
        let digest=key(bot,request);
        if pending.len()>=64 || pending.contains_key(&digest) {
            return Err(crate::fault("host_busy"));
        }
        pending.insert(digest,Arc::downgrade(&permit));
        Ok(permit)
    }
}

pub(super) fn dispatch(host:&Host,bot:&str,request:&Value,action:&str)->Result<Value> {
    let permit=host.work_permits.lock().map_err(|_|crate::fault("storage_error"))?
        .remove(&key(bot,request)).and_then(|weak|weak.upgrade());
    let Some(permit)=permit else {
        return super::coding::request(host,bot,request,action,None);
    };
    let work=delegation::Work {
        id:super::positive(&request["workId"])?,
        generation:super::positive(&request["generation"])?,
    };
    let approved=host.coding_work(bot,&work,permit.driver.as_ref())?;
    if approved.binding()!=permit.binding { return Err(crate::fault("stale_revision")); }
    super::coding::request(host,bot,request,action,Some(&approved))
}
