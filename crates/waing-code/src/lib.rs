//! Workspace services and tool policy for coding sessions.
//! The host chooses the workspace and grants. The session and loop live in Core.
pub use waing_core as core;
#[cfg(all(unix, feature = "mcp"))]
use waing_core::media;
use waing_core::{contracts, r#loop, models, runtime};

pub mod automation;
pub mod cli;
pub mod config;
pub mod extensions;
pub mod files;
#[cfg(feature = "google")]
pub mod google;
#[cfg(feature = "mcp")]
pub mod integrations;
pub mod interactive;
pub mod language;
pub mod policy;
pub mod processes;
pub mod resources;
pub mod terminal;
pub mod validation;

mod packages;
pub mod package_api {
    #[cfg(unix)]
    pub use crate::packages::{Bridge, Loaded, Resource, Selection};
    pub use crate::packages::{Host, LocalHost, PackageError, Profile, Record, Scope, Service};
}
