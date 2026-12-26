//! Compatibility entry points. The host selects the model and measures history.
use super::Protocol;
pub use super::target::Target;
use crate::Error;
use serde_json::Value;
use waing_ai::{Message, prepare as ai};

fn sdk_error(e: ai::Error) -> Error {
    match e {
        ai::Error::Invalid => Error::Invalid,
        ai::Error::Unsupported => Error::Unsupported,
    }
}

/// Convert history for the vendor's own endpoint. Use [`prepare_for`] when the
/// selected provider is known, so its native IDs and signatures can be kept.
pub fn prepare(
    p: Protocol,
    model: &str,
    messages: &[Message],
    tools: &[Value],
) -> Result<Value, Error> {
    prepare_for(&Target::native(p, model), messages, tools)
}

/// Convert a settled conversation for the selected model.
pub fn prepare_for(t: &Target, messages: &[Message], tools: &[Value]) -> Result<Value, Error> {
    let limit = (t.protocol == Protocol::Anthropic).then(|| t.output_limit(messages, tools));
    prepare_limited(t, messages, tools, limit)
}

pub(in crate::openai) fn prepare_limited(
    t: &Target,
    messages: &[Message],
    tools: &[Value],
    limit: Option<u64>,
) -> Result<Value, Error> {
    ai::prepare_for(&t.projection(), messages, tools, limit).map_err(sdk_error)
}

pub fn check_tools(tools: &[Value]) -> Result<(), Error> {
    ai::check_tools(tools).map_err(sdk_error)
}

pub fn responses_parts(
    t: &Target,
    system: &str,
    tools: &[Value],
) -> Result<(Option<Value>, Option<Value>), Error> {
    ai::responses_parts(&t.projection(), system, tools).map_err(sdk_error)
}
