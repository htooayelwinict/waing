//! Encodings the sign-in flows need, without extra dependencies.
use super::Error;
use std::io::Read;

pub(super) fn random(n: usize) -> Result<Vec<u8>, Error> {
    let mut bytes = vec![0; n];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|_| Error::Storage)?;
    Ok(bytes)
}

const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
/// Unpadded base64url, as PKCE and JWTs use.
pub(super) fn base64url(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for c in bytes.chunks(3) {
        let n = (c[0] as u32) << 16
            | (*c.get(1).unwrap_or(&0) as u32) << 8
            | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}
pub(super) fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=');
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    let (mut acc, mut bits) = (0u32, 0);
    for b in text.bytes() {
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return None,
        };
        acc = acc << 6 | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    (text.len() % 4 != 1).then_some(out)
}

/// Percent-encode everything except RFC 3986 unreserved characters.
pub(super) fn encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for b in text.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
pub(super) fn form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", encode(k), encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}
fn decode(text: &str) -> Option<String> {
    let b = text.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => out.push(b' '),
            b'%' => {
                let hex = text.get(i + 1..i + 3)?;
                if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return None;
                }
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 2;
            }
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8(out).ok()
}
/// The first value of `name` in a query string, decoded.
pub(super) fn param(query: &str, name: &str) -> Option<String> {
    query
        .split('&')
        .filter_map(|p| p.split_once('=').or(Some((p, ""))))
        .find(|(k, _)| decode(k).as_deref() == Some(name))
        .and_then(|(_, v)| decode(v))
}

/// The code and state in pasted text, as the reference reads it: a redirect URL,
/// `code#state`, a query string or a bare code.
pub(super) fn pasted(text: &str) -> (Option<String>, Option<String>) {
    let text = text.trim();
    let nonempty = |s: Option<String>| s.filter(|s| !s.is_empty());
    if text.is_empty() {
        return (None, None);
    }
    if let Some((scheme, rest)) = text.split_once("://")
        && !scheme.is_empty()
        && !rest.is_empty()
    {
        let query = rest
            .split_once('?')
            .map_or("", |(_, q)| q.split('#').next().unwrap_or(""));
        return (
            nonempty(param(query, "code")),
            nonempty(param(query, "state")),
        );
    }
    if let Some((code, state)) = text.split_once('#') {
        return (nonempty(Some(code.into())), nonempty(Some(state.into())));
    }
    if text.contains("code=") {
        return (
            nonempty(param(text, "code")),
            nonempty(param(text, "state")),
        );
    }
    (Some(text.into()), None)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn percent_escapes_need_two_hex_digits() {
        assert_eq!(param("a=x%41y", "a").as_deref(), Some("xAy"));
        for bad in ["x%+1", "x%-1", "x%4", "x%G1"] {
            assert_eq!(param(&format!("a={bad}"), "a"), None, "{bad}");
        }
    }
    #[test]
    fn base64url_round_trip_and_pasted_forms() {
        for n in 0..8 {
            let bytes: Vec<u8> = (0..n).map(|i| i * 37).collect();
            assert_eq!(base64url_decode(&base64url(&bytes)).unwrap(), bytes);
        }
        let both = |c: &str, s: &str| (Some(c.to_owned()), Some(s.to_owned()));
        assert_eq!(
            pasted("http://localhost:1/cb?code=c1&state=s1"),
            both("c1", "s1")
        );
        assert_eq!(pasted("c2#s2"), both("c2", "s2"));
        assert_eq!(pasted("code=c3&state=s3"), both("c3", "s3"));
        assert_eq!(pasted(" c4 "), (Some("c4".into()), None));
        assert_eq!(pasted("  "), (None, None));
    }
}
