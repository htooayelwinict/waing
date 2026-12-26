//! Code owns package generations. A tool handle may outlive a generation,
//! but successful replacement must retire every grant in the old one.
use super::{Host, held};
use crate::core::{Error, runtime::Tools};
use std::{
    path::Path,
    sync::{Arc, Mutex, Weak},
};
use waing_extensions::core::CoreTools;

pub fn workspace(path: &Path) -> Result<[u8; 32], Error> {
    crate::files::Files::new(path)
        .and_then(|files| files.workspace_identity())
        .map_err(|_| Error::Revoked)
}

#[derive(Default)]
pub(super) struct Slot(Mutex<State>);
#[derive(Default)]
struct State {
    retired: bool,
    current: Weak<CoreTools>,
}

impl Slot {
    pub(super) fn retire(&self) {
        let old = {
            let mut state = held(&self.0);
            state.retired = true;
            std::mem::take(&mut state.current)
        };
        if let Some(tools) = old.upgrade() {
            tools.revoke();
        }
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.retire();
    }
}

impl Host {
    /// Call only after preparing all definitions and policy entries. A
    /// rejected replacement leaves the previous tool selection intact.
    pub fn link_plugins(&self, tools: &Arc<CoreTools>, identity: [u8; 32]) -> Result<(), Error> {
        if tools.workspace_identity()? != Some(identity) {
            return Err(Error::Revoked);
        }
        let old = {
            let mut state = held(&self.0.plugins.0);
            if state.retired {
                return Err(Error::Revoked);
            }
            std::mem::replace(&mut state.current, Arc::downgrade(tools))
        };
        if let Some(prior) = old.upgrade() {
            if !Arc::ptr_eq(&prior, tools) {
                prior.revoke();
            }
        }
        Ok(())
    }
}
