//! Strict Responses streaming with ordered publication and terminal validation.
use crate::{Message, Protocol, Response, Usage};
use serde_json::{Value, json};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};
mod live;
mod stream;
pub use live::{Live, holds};
pub use stream::Stream;
