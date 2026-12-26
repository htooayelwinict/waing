//! Approved research package only. Registration, operation arguments and
//! unattended browser policy are checked by the host before use.
use super::{Workspace, proxy};
use serde_json::Value;
use std::{path::Path, sync::{Arc, atomic::AtomicBool}};

const RESEARCH: &[&str] = &[
    "research_recent",
    "research_discover",
    "research_start",
    "research_status",
    "research_follow_up",
    "research_attend",
    "research_resume",
    "research_cancel",
    "research_query",
    "research_export",
];

/// A dedicated channel that cannot be converted into a configured proxy.
pub struct Facade(proxy::facade::Facade);

impl Facade {
    pub fn new(root: &Path, command: &Path, args: &[&str], server: &str) -> Result<Self, String> {
        if server != "waing-evidence" {
            return Err("Unknown packaged research server".into());
        }
        let host = Arc::new(Workspace {
            cwd: root.canonicalize().map_err(|_| "Invalid research package root")?,
            search: vec![],
        });
        proxy::facade::Facade::new(root, command, args, server, RESEARCH, host).map(Self)
    }

    /// Return the public CallToolResult only. The caller owns projection,
    /// session-secret filtering, truncation and artifact lifetime.
    pub fn call(&mut self, name: &str, args: &Value, abort: &AtomicBool) -> Result<Value, ()> {
        self.0.call(name, args, abort)
    }
}
