//! Best-effort model discovery for a caller-selected provider profile.
//! No retries, logging or ambient proxies. The shared transport disables
//! redirects, so a second origin can never receive the profile's credentials.
use super::transport::{self, Limits, Request};
use std::{ffi::c_long, time::Duration};
use crate::models::providers::{allowed_url, model_ids, models_url};

const MOST: usize = 2 * 1024 * 1024;

/// Borrow trusted profile settings. A nonempty models URL takes precedence
/// over both the base URL and the call's explicit base override.
/// Use a single opaque credential per custom header. Cookies may contain
/// multiple name/value pairs. Authorization may include a scheme.
pub struct ModelCatalog<'a> {
    base: &'a str,
    url: &'a str,
    headers: &'a [(&'a str, &'a str)],
    timeout: c_long,
}
impl<'a> ModelCatalog<'a> {
    pub fn new(base: &'a str, models_url: &'a str, headers: &'a [(&'a str, &'a str)]) -> Self {
        Self {
            base,
            url: models_url,
            headers,
            timeout: 8,
        }
    }

    pub fn with_timeout(mut self, seconds: u16) -> Self {
        self.timeout = seconds.into();
        self
    }

    fn request(&self, base: Option<&str>, api_key: Option<&str>) -> Option<Request> {
        let url = models_url(
            self.url,
            base.filter(|s| !s.is_empty()).unwrap_or(self.base),
        )?;
        if self.timeout == 0 || !valid(&url) {
            return None;
        }
        let mut lines = std::collections::BTreeMap::new();
        let mut add = |name: &str, value: &str| {
            let lower = name.to_ascii_lowercase();
            if !valid_header(&lower, value) {
                return None;
            }
            let line = if value.trim().is_empty() {
                format!("{name};")
            } else {
                format!("{name}: {}", value.trim())
            };
            lines.insert(lower, line);
            Some(())
        };
        if let Some(key) = api_key.filter(|k| !k.is_empty()) {
            if !key.bytes().all(|b| b.is_ascii_graphic()) {
                return None;
            }
            add("Authorization", &format!("Bearer {key}"))?;
        }
        add("Accept", "application/json")?;
        add("User-Agent", "waing")?;
        for &(key, value) in self.headers {
            add(key, value)?;
        }
        let t = self.timeout;
        Some(Request {
            url,
            headers: lines.into_values().collect(),
            limits: Limits {
                connect: t,
                stall: t,
                total: t,
                refusal: Duration::from_secs(t as u64),
            },
        })
    }

    /// The caller must authorize the effective provider URL for this key.
    /// A successful empty list is distinct from a failed discovery.
    /// Only complete, framed catalogs up to 2 MiB are accepted. The transport
    /// stops a 200 on overflow. Other statuses can drain until the timeout
    /// with at most one extra byte retained for overflow detection.
    pub fn fetch_models(&self, base: Option<&str>, api_key: Option<&str>) -> Option<Vec<String>> {
        if std::env::var_os("WAING_OFFLINE").is_some_and(|v| v != "0" && !v.is_empty())
            || std::env::args_os()
                .take_while(|a| a != "--")
                .any(|a| a == "--offline")
        {
            return None;
        }
        let request = self.request(base, api_key)?;
        let (200..=299, _, data) = transport::exchange(&request, None, MOST)? else {
            return None;
        };
        let ids = model_ids(&data).ok()?;
        // Catalog IDs are shown in the UI. A provider echoing a credential
        // must fail discovery even when auth came from a profile header.
        let echoed = |value: &str| !value.is_empty() && ids.iter().any(|id| id.contains(value));
        if api_key.is_some_and(echoed)
            || self.headers.iter().any(|(_, value)| {
                // A profile can put a key under any name. Withhold full
                // values, each whitespace-separated part and each cookie
                // value, including quoted values and embedded '=' padding.
                echoed(value.trim())
                    || value.split_ascii_whitespace().any(echoed)
                    || value.split(';').any(|part| {
                        part.split_once('=')
                            .is_some_and(|(_, v)| echoed(v.trim().trim_matches('"')))
                    })
            })
        {
            return None;
        }
        Some(ids)
    }
}

pub(super) fn valid_header(lower: &str, value: &str) -> bool {
    !(lower.is_empty()
        || !lower
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_".contains(&b))
        || matches!(
            lower,
            "expect"
                | "host"
                | "connection"
                | "transfer-encoding"
                | "content-length"
                | "upgrade"
                | "trailer"
        )
        || lower.starts_with("proxy-")
        || !value.bytes().all(|b| b == b' ' || b.is_ascii_graphic()))
}

// The engine classifies schemes and loopback addresses. Also require a
// complete unambiguous authority before handing a URL to libcurl.
pub(super) fn valid(url: &str) -> bool {
    if url.len() > 8192
        || !url.bytes().all(|b| b.is_ascii_graphic())
        || url.contains('\\')
        || !allowed_url(url)
    {
        return false;
    }
    let Some((_, rest)) = url.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let port = if let Some(rest) = authority.strip_prefix('[') {
        let Some((ip, tail)) = rest.split_once(']') else {
            return false;
        };
        if ip.parse::<std::net::Ipv6Addr>().is_err() {
            return false;
        }
        tail
    } else {
        let (host, tail) = authority.split_at(authority.find(':').unwrap_or(authority.len()));
        if host.trim_end_matches('.').is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b))
        {
            return false;
        }
        tail
    };
    port.is_empty()
        || port.strip_prefix(':').is_some_and(|s| {
            s.bytes().all(|b| b.is_ascii_digit()) && s.parse::<u16>().is_ok_and(|p| p > 0)
        })
}

#[cfg(test)]
mod tests;
