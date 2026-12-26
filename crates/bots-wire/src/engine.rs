//! Authenticated engine frames are separate from public CLI requests.
use super::{Fault, MAX_BODY, canonical};
use hmac::{Hmac, Mac};
use serde_json::{Value, json};
use sha2::Sha256;
use std::io::{Read, Write};

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
#[serde(try_from = "i64")]
pub struct Cursor(pub u64);

impl TryFrom<i64> for Cursor {
    type Error = std::num::TryFromIntError;
    fn try_from(value: i64) -> Result<Self, Self::Error> {
        u64::try_from(value).map(Self)
    }
}

#[derive(serde::Serialize, serde::Deserialize, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Attempt {
    pub session: String,
    pub generation: i64,
    pub epoch: i64,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hello {
    pub major: u64,
    pub session: String,
    pub generation: i64,
    pub epoch: i64,
    pub cursor: Cursor,
    pub challenge: String,
    pub nonce: String,
    pub signature: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Snapshot {
    pub state: Value,
    pub signature: String,
}

impl Snapshot {
    /// Bind the read to one terminal entry within the authenticated history.
    pub fn result_id(&self, operation: &str, position: i64, digest: &str) -> String {
        use sha2::Digest;
        let state = &self.state;
        let fields = json!([
            state["session"],
            state["generation"],
            state["epoch"],
            state["revision"],
            state["cursor"],
            state["projection_hash"],
            state["admission_hash"],
            operation,
            position,
            digest
        ]);
        format!("{:x}", Sha256::digest(fields.to_string()))
    }
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultChunk {
    pub snapshot: String,
    pub offset: usize,
    pub total: usize,
    pub data: String,
    pub sha256: String,
    #[serde(rename = "final")]
    pub last: bool,
}

fn mac(key: &[u8; 32], role: &str, fields: &Value) -> Hmac<Sha256> {
    let message = json!({"protocol":"waing-engine-v1","role":role,"fields":fields});
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("fixed key");
    mac.update(canonical(&message).as_bytes());
    mac
}

pub fn sign(key: &[u8; 32], role: &str, fields: &Value) -> String {
    format!("{:x}", mac(key, role, fields).finalize().into_bytes())
}

pub fn verify(key: &[u8; 32], role: &str, fields: &Value, tag: &str) -> bool {
    if !tag.is_ascii() || tag.len() != 64 {
        return false;
    }
    let mut bytes = [0; 32];
    for (index, out) in bytes.iter_mut().enumerate() {
        let start = index * 2;
        let Ok(value) = u8::from_str_radix(&tag[start..start + 2], 16) else {
            return false;
        };
        *out = value;
    }
    mac(key, role, fields).verify_slice(&bytes).is_ok()
}

pub fn read_message(stream: &mut impl Read) -> Result<Value, Fault> {
    let mut prefix = [0u8; 4];
    stream.read_exact(&mut prefix).map_err(super::read_error)?;
    let size = u32::from_be_bytes(prefix) as usize;
    if size > MAX_BODY {
        return Err(Fault::new("frame_too_large"));
    }
    let mut buf = vec![0u8; size];
    stream.read_exact(&mut buf).map_err(super::read_error)?;
    let value: Value = serde_json::from_slice(&buf).map_err(|_| Fault::new("invalid_frame"))?;
    if !value.is_object() || canonical(&value).as_bytes() != buf {
        return Err(Fault::new("invalid_frame"));
    }
    Ok(value)
}

pub fn write_message(stream: &mut impl Write, value: &Value) -> Result<(), Fault> {
    let bytes = canonical(value).into_bytes();
    if !value.is_object() {
        return Err(Fault::new("invalid_frame"));
    }
    if bytes.len() > MAX_BODY {
        return Err(Fault::new("frame_too_large"));
    }
    stream
        .write_all(&(bytes.len() as u32).to_be_bytes())
        .and_then(|_| stream.write_all(&bytes))
        .map_err(|_| Fault::new("transport_error"))
}

pub fn epoch_key(key: &[u8; 32], session: &str, generation: i64, epoch: i64) -> [u8; 32] {
    mac(
        key,
        "epoch",
        &json!({"session":session,"generation":generation,"epoch":epoch}),
    )
    .finalize()
    .into_bytes()
    .into()
}

#[derive(serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
struct Admission {
    #[serde(default = "version")]
    major: u64,
    operation_id: String,
    turn_id: String,
    method: String,
    generation: u64,
    expected_revision: u64,
    target: String,
    payload: String,
}
fn version() -> u64 {
    1
}

pub fn normalize(value: &Value, actor: &super::Actor) -> Result<Value, Fault> {
    if !value.is_object() {
        return Err(Fault::new("invalid_request"));
    }
    let request: Admission =
        serde_json::from_value(value.clone()).map_err(|_| Fault::new("invalid_request"))?;
    if request.major != 1 {
        return Err(Fault::new("incompatible_major"));
    }
    if request.target != actor.bot {
        return Err(Fault::new("access_denied"));
    }
    if !matches!(
        request.method.as_str(),
        "submit" | "queue" | "steer" | "cancel"
    ) || request.expected_revision > i64::MAX as u64
        || request.generation > i64::MAX as u64
        || [&request.target, &request.operation_id, &request.turn_id]
            .iter()
            .any(|s| s.is_empty() || s.contains('\0') || s.len() > 128)
    {
        return Err(Fault::new("invalid_request"));
    }
    Ok(json!(request))
}
