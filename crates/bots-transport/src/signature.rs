//! Verify raw request bytes before interpreting any JSON.
use hmac::{Hmac, Mac};
use sha2::Sha256;

pub fn fresh(now: i64, seconds: i64) -> bool {
    now.abs_diff(seconds) <= 300
}

pub fn verify_hex(secret: &[u8], body: &[u8], hex: &str) -> bool {
    if secret.is_empty()
        || body.len() > 8 << 20
        || hex.len() != 64
        || !hex.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return false;
    }
    let mut digest = [0; 32];
    let (pairs, _) = hex.as_bytes().as_chunks::<2>();
    for (slot, pair) in digest.iter_mut().zip(pairs) {
        let digit = |b: u8| (b as char).to_digit(16).unwrap() as u8;
        *slot = digit(pair[0]) * 16 + digit(pair[1]);
    }
    let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret) else {
        return false;
    };
    mac.update(body);
    mac.verify_slice(&digest).is_ok()
}
