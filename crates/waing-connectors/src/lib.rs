//! Protocol clients shared by Code and Bots. Hosts supply transport and policy.
//!
//! The typed MCP boundary needs no workspace, filesystem or process. Unix
//! callers can also use a configured remote client. The `local-config`
//! feature lets Code supply its workspace configuration and supervisor.
//! Enabling a client never registers or authorizes a server by itself.

#[cfg(feature = "google")]
pub mod google;
#[cfg(feature = "mcp")]
pub mod mcp;
