//! Explicitly selected, trusted native tools. This library does not load code
//! or sandbox factories. Only computation and bounded progress are admitted.
//! Host effects must go through the owning application's authorization journal.
mod binding;
#[cfg(feature = "core")]
pub mod core;
mod registry;
pub use binding::{Binding, Context, Handle, Receipt};
pub use registry::Registry;
pub use serde_json::{Value, json};

pub const CONTRACT: u16 = 1;
const MAX_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Error {
    Manifest,
    Conflict,
    Denied,
    Input,
    Output,
    Limit,
    Cancelled,
    Unavailable,
    Unknown,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub enum Capability {
    Compute,
    Progress,
}

#[derive(Clone)]
pub struct Manifest {
    pub id: String,
    pub version: String,
    pub contract: u16,
    pub tools: Vec<Tool>,
}

#[derive(Clone)]
pub struct Tool {
    pub name: String,
    pub description: String,
    pub input: Value,
    pub output: Value,
    pub capabilities: Vec<Capability>,
    pub sequential: bool,
    /// Encoded input, encoded output and total progress are each bounded.
    pub max_bytes: usize,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Scope {
    pub principal: String,
    pub session: String,
    pub generation: u64,
    pub workspace: Option<[u8; 32]>,
    pub bot_chat: Option<(String, String)>,
}

impl Scope {
    pub fn new(principal: &str, session: &str, generation: u64) -> Self {
        Self {
            principal: principal.into(),
            session: session.into(),
            generation,
            workspace: None,
            bot_chat: None,
        }
    }
}

/// One instance per selected plugin per binding. Use Drop for final cleanup.
/// Calls can overlap. Poll Context::cancelled during expensive work.
pub trait Plugin: Send + Sync {
    fn invoke(&self, ctx: &mut Context<'_>, input: &Value) -> Result<Value, Error>;
}
