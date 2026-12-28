//! Bots v1 uses a big-endian u32 byte count followed by a closed UTF-8 JSON object.
//! This protocol is independent of the public line-oriented RPC endpoint.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::{self, Read};

pub mod orchestration;
pub mod google_owner;
#[cfg(unix)]
pub mod native;

pub const MAX_BODY: usize = 1 << 20;
/// A 32 MiB package, 1 MiB transport manifest, tar headers, padding and end blocks.
pub const ARCHIVE_HEX_LIMIT: usize = 2 * (33 * 1024 * 1024 + (513 * 2 + 20) * 512);
/// Each non-final part ends on both a base64 quartet and a hex byte.
pub const PANEL_CHUNK: usize = MAX_BODY / 2;
pub const AVATAR_BASE64_LIMIT: usize = (2usize * 1024 * 1024).div_ceil(3) * 4;

/// Compact JSON with the keys of every object sorted. Every digest, tag and
/// private frame is made from these bytes, so they do not depend on the order
/// in which a value was built or received.
pub fn canonical(value: &serde_json::Value) -> String {
    let mut value = value.clone();
    value.sort_all_objects();
    value.to_string()
}
pub const MAX_OPERATION_ID_BYTES: usize = 128; // Echoed in receipts alongside the digest.

/// UTC milliseconds for persisted events.
pub type InstantUtc = i64;

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub enum Action {
    #[serde(rename = "bots.list")]
    List,
    #[serde(rename = "bots.create")]
    Create,
    #[serde(rename = "bots.update")]
    Update,
    #[serde(rename = "bots.delete")]
    Delete,
    #[serde(rename = "settings.update")]
    Settings,
}

fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(
    d: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestFields {
    action: Action,
    expected_revision: u64,
    major: u64,
    operation_id: String,
    target: String,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    after: Option<u64>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    name: Option<String>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    paused: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    enabled: Option<bool>,
    #[serde(
        default,
        deserialize_with = "present",
        skip_serializing_if = "Option::is_none"
    )]
    delete_folder: Option<bool>,
}

/// Only the frame decoder can construct a validated request.
///
/// ```compile_fail
/// let _ = serde_json::from_str::<waing_bots_wire::Request>(r#"["bots.list",0,1,"op",""]"#);
/// ```
#[derive(Debug, Serialize)]
#[serde(transparent)]
pub struct Request(RequestFields);

impl Request {
    pub fn after(&self) -> Option<u64> {
        self.0.after
    }
    pub fn name(&self) -> Option<&str> {
        self.0.name.as_deref()
    }
    pub fn paused(&self) -> Option<bool> {
        self.0.paused
    }
    pub fn enabled(&self) -> Option<bool> {
        self.0.enabled
    }
    pub fn delete_folder(&self) -> Option<bool> {
        self.0.delete_folder
    }

    pub fn action(&self) -> &Action {
        &self.0.action
    }

    pub fn expected_revision(&self) -> u64 {
        self.0.expected_revision
    }

    pub fn operation_id(&self) -> &str {
        &self.0.operation_id
    }

    pub fn target(&self) -> &str {
        &self.0.target
    }
}

// Accept only the string spelling, never an externally tagged JSON object.
impl TryFrom<String> for Action {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        match value.as_str() {
            "bots.list" => Ok(Self::List),
            "bots.create" => Ok(Self::Create),
            "bots.update" => Ok(Self::Update),
            "bots.delete" => Ok(Self::Delete),
            "settings.update" => Ok(Self::Settings),
            _ => Err("unknown action"),
        }
    }
}

/// Supplied by the authenticated transport, never a field of Request.
///
/// ```compile_fail
/// let _ = serde_json::from_str::<waing_bots_wire::Actor>(r#"["b1",3,"local","terminal","p1",4,"owner","t1"]"#);
/// ```
#[derive(Debug, Serialize)]
pub struct Actor {
    pub bot: String,
    pub grant_revision: u64,
    pub host: String,
    pub origin: String,
    pub person: String,
    pub policy_revision: u64,
    pub role: String,
    pub tenant: String,
}

#[derive(Debug, Serialize)]
pub struct Command {
    pub actor: Actor,
    pub request: Request,
}

/// Outbound only. The host does not take receipts from the requesting client.
///
/// ```compile_fail
/// let _ = serde_json::from_str::<waing_bots_wire::Receipt>(r#"["op","digest","accepted",1,7]"#);
/// ```
#[derive(Debug, Serialize)]
pub struct Receipt {
    operation_id: String,
    digest: String,
    status: String,
    revision: u64,
    cursor: u64,
}

pub type Outcome = Result<Receipt, Fault>;

impl Command {
    pub fn receipt(&self, status: &str, revision: u64, cursor: u64) -> Outcome {
        let too_large = Fault::new("frame_too_large");
        if status.len() > MAX_BODY {
            return Err(too_large);
        }
        let receipt = Receipt {
            operation_id: self.request.operation_id().to_owned(),
            digest: self.digest(),
            status: status.to_owned(),
            revision,
            cursor,
        };
        if serde_json::to_vec(&receipt)
            .expect("closed receipt record")
            .len()
            > MAX_BODY
        {
            return Err(too_large);
        }
        Ok(receipt)
    }

    /// Compact UTF-8 JSON with sorted ASCII keys. No floats or transport metadata.
    pub fn digest(&self) -> String {
        let value = serde_json::to_value(self).expect("closed command record");
        format!("{:x}", Sha256::digest(canonical(&value)))
    }
}

#[derive(Debug)]
pub struct Fault {
    pub code: &'static str,
    /// The operation is in the journal but still needs recovery.
    pub committed: bool,
}
impl Fault {
    pub fn new(code: &'static str) -> Self {
        Self {
            code,
            committed: false,
        }
    }
}

fn read_error(error: io::Error) -> Fault {
    Fault::new(if error.kind() == io::ErrorKind::UnexpectedEof {
        "truncated_frame"
    } else {
        "read_error"
    })
}

/// Consume exactly one request from a blocking stream. Close the stream on failure.
pub fn read_frame(stream: &mut impl Read) -> Result<Request, Fault> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).map_err(read_error)?;
    let size = u32::from_be_bytes(prefix) as usize;
    if size > MAX_BODY {
        return Err(Fault::new("frame_too_large"));
    }
    let mut body = vec![0; size];
    stream.read_exact(&mut body).map_err(read_error)?;
    let text = std::str::from_utf8(&body).map_err(|_| Fault::new("invalid_utf8"))?;
    // Serde also accepts positional sequences for structs. Require named fields.
    let invalid = || Fault::new("invalid_request");
    if !text.trim_start().starts_with('{') {
        return Err(invalid());
    }
    let request: RequestFields = serde_json::from_str(text).map_err(|_| invalid())?;
    let shape = (
        request.name.is_some(),
        request.paused.is_some(),
        request.enabled.is_some(),
        request.delete_folder.is_some(),
    );
    let valid = match request.action {
        Action::List => shape == (false, false, false, false),
        Action::Create => shape == (true, false, false, false),
        Action::Update => (shape.0 || shape.1) && !shape.2 && !shape.3,
        Action::Settings => shape == (false, false, true, false),
        Action::Delete => shape == (false, false, false, true),
    };
    if !valid
        || request.after.is_some_and(|value| {
            request.action != Action::List || value == 0 || value > i64::MAX as u64
        })
    {
        return Err(invalid());
    }
    if request.operation_id.is_empty()
        || request.operation_id.len() > MAX_OPERATION_ID_BYTES
        || request.target.is_empty()
    {
        return Err(invalid());
    }
    if request.major != 1 {
        return Err(Fault::new("incompatible_major"));
    }
    Ok(Request(request))
}

pub fn decode(mut data: &[u8]) -> Result<Request, Fault> {
    let request = read_frame(&mut data)?;
    if !data.is_empty() {
        return Err(Fault::new("trailing_data"));
    }
    Ok(request)
}

pub mod engine;
