//! Configured Azure Responses URL normalization.
use crate::openai::{Error, catalog};
use std::fmt::Write as _;
use crate::models::providers::hostname;

pub(super) fn endpoint(base: &str) -> Result<String, Error> {
    let base = base.trim().trim_end_matches('/');
    if !catalog::valid(base) {
        return Err(Error::Invalid);
    }
    let (base, _) = base.split_once('#').unwrap_or((base, ""));
    let (base, query) = base.split_once('?').unwrap_or((base, ""));
    let (scheme, address) = base.split_once("://").ok_or(Error::Invalid)?;
    let (authority, path) = address.split_once('/').unwrap_or((address, ""));
    let path = path.trim_end_matches('/');
    let host = hostname(base);
    let azure_host = [
        ".openai.azure.com",
        ".cognitiveservices.azure.com",
        ".ai.azure.com",
    ]
    .into_iter()
    .any(|suffix| host.ends_with(suffix));

    // The reference replaces the Azure resource shorthand and starts a new query.
    let (path, query) = if azure_host && matches!(path, "" | "openai" | "openai/v1/responses") {
        ("openai/v1", "")
    } else {
        (path, query)
    };
    let mut url = format!("{}://{authority}", scheme.to_ascii_lowercase());
    if !path.is_empty() {
        url.push('/');
        url.push_str(path);
    }
    if path != "responses" && !path.ends_with("/responses") {
        url.push_str("/responses");
    }
    url.push('?');
    append_query(&mut url, query);
    if !catalog::valid(&url) {
        return Err(Error::Invalid);
    }
    Ok(url)
}

fn append_query(url: &mut String, query: &str) {
    // Python's parse_qsl followed by dict keeps the last value at the first key's position.
    let mut params: Vec<(String, String)> = Vec::new();
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (key, value) = pair.split_once('=').unwrap_or((pair, ""));
        let key = decode_component(key);
        let value = decode_component(value);
        if let Some((_, old)) = params.iter_mut().find(|(name, _)| name == &key) {
            *old = value;
        } else {
            params.push((key, value));
        }
    }
    if !params.iter().any(|(key, _)| key == "api-version") {
        params.push(("api-version".into(), "v1".into()));
    }
    for (index, (key, value)) in params.iter().enumerate() {
        if index > 0 {
            url.push('&');
        }
        encode_component(url, key);
        url.push('=');
        encode_component(url, value);
    }
}

fn decode_component(value: &str) -> String {
    let mut decoded = Vec::with_capacity(value.len());
    let mut bytes = value.as_bytes();
    while let Some((&byte, rest)) = bytes.split_first() {
        if byte == b'%'
            && let Some(hex) = rest.get(..2)
            && hex.iter().all(u8::is_ascii_hexdigit)
            && let Ok(hex) = std::str::from_utf8(hex)
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            decoded.push(byte);
            bytes = &rest[2..];
            continue;
        }
        decoded.push(if byte == b'+' { b' ' } else { byte });
        bytes = rest;
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

fn encode_component(url: &mut String, value: &str) {
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            url.push(char::from(byte));
        } else if byte == b' ' {
            url.push('+');
        } else {
            write!(url, "%{byte:02X}").expect("writing to a String");
        }
    }
}
