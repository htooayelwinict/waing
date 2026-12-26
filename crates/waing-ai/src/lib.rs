//! Provider-facing types and protocols for Waing.

pub mod catalog;
pub mod media;
pub mod models;
pub mod prepare;
pub mod protocol;
pub mod providers;
pub mod registry;
pub mod signatures;
pub mod stream;
mod values;

pub use protocol::Protocol;
pub use stream::{Response, decode};
pub use values::{Message, Usage};

pub mod client;
#[doc(hidden)]
pub mod transport;

#[doc(hidden)]
pub mod aws;

pub use values::StreamEvent;
pub mod projection;
pub mod registered;
#[doc(hidden)]
pub mod responses;
pub use registered::dispatch_registered;
