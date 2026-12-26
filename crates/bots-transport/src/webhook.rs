//! Stateless Standard Webhooks ingress. The caller resolves a distinct signing
//! key per hook and deduplicates the authenticated ID within that hook before
//! dispatch. An automation call has no chat reply path.
use crate::{Inbound, Sender, Update, signature::fresh};
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;

/// Values of webhook-id, webhook-timestamp, webhook-signature and the exact
/// request body as delivered. The listener must reject duplicate headers.
pub struct Signed<'a> {
    pub id: &'a str,
    pub timestamp: &'a str,
    pub signature: &'a str,
    pub body: &'a [u8],
}

/// Owner setup uses the same key grammar as ingress before enabling signing.
pub fn valid_secret(secret: &str) -> bool {
    secret.len()<=1024 && secret.strip_prefix("whsec_").and_then(decode).is_some()
}

impl Signed<'_> {
    /// Authenticate a JSON payload using the hook's whsec_ key and Unix seconds.
    /// A space-separated signature list permits signing-key rotation.
    pub fn verify(&self, secret: &str, now: i64) -> Option<Value> {
        serde_json::from_slice(self.authenticated_body(secret,now)?).ok()
    }

    /// A trusted envelope decoder selects the media type after authentication.
    pub fn authenticated_body(&self,secret:&str,now:i64)->Option<&[u8]> {
        if self.body.len() > 1 << 20
            || !(1..=256).contains(&self.id.len())
            || !self.id.bytes().all(|b| b.is_ascii_graphic())
            || !(1..=19).contains(&self.timestamp.len())
            || !self.timestamp.bytes().all(|b| b.is_ascii_digit())
            || !fresh(now, self.timestamp.parse().ok()?)
            || !(1..=8192).contains(&self.signature.len())
            || secret.len() > 1024
        {
            return None;
        }

        let key = decode(secret.strip_prefix("whsec_")?)?;
        let mut mac = Hmac::<Sha256>::new_from_slice(&key).ok()?;
        mac.update(self.id.as_bytes());
        mac.update(b".");
        mac.update(self.timestamp.as_bytes());
        mac.update(b".");
        mac.update(self.body);
        let valid = self.signature.split(' ').any(|part| {
            part.strip_prefix("v1,")
                .filter(|s| s.len() == 44)
                .and_then(decode)
                .is_some_and(|digest| mac.clone().verify_slice(&digest).is_ok())
        });
        if !valid {
            return None;
        }
        Some(self.body)
    }
}

/// Map the authenticated request to Orca's configured hook actor. Body fields
/// have no authority over the sender, destination, event key or timestamp.
pub fn parse(
    signed: &Signed<'_>,
    secret: &str,
    hook: &str,
    now: i64,
    offset: i64,
) -> Option<Update> {
    let suffix = hook.strip_prefix("wh_")?;
    if suffix.len() != 16 || !suffix.bytes().all(|b| b.is_ascii_alphanumeric()) {
        return None;
    }
    let value = signed.verify(secret, now)?;
    let text = value
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or(std::str::from_utf8(signed.body).ok()?);
    Some(Update {
        id: offset,
        message: Some(Inbound {
            event: signed.id.into(),
            thread: hook.into(),
            sender: Some(Sender {
                id: format!("webhook:{hook}"),
                bot: true,
            }),
            direct: false,
            text: text.into(),
            sent_at: signed.timestamp.parse().ok()?,
        }),
    })
}

// RFC 4648 standard alphabet, required padding, no ignored trailing bits.
fn decode(encoded: &str) -> Option<Vec<u8>> {
    if encoded.is_empty() || !encoded.len().is_multiple_of(4) {
        return None;
    }
    let digits = encoded.trim_end_matches('=');
    if encoded.len() - digits.len() > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(encoded.len() / 4 * 3);
    let mut bits = 0;
    let mut pending = 0u16;
    for b in digits.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        pending = (pending << 6) | u16::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((pending >> bits) as u8);
            pending &= (1 << bits) - 1;
        }
    }
    (pending == 0).then_some(out)
}
