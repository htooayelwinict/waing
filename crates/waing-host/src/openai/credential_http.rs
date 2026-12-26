//! The HTTP client that sign-in and token refresh use: the engine's
//! `credentials::Http` over the one libcurl transport. Requests and answers here
//! hold credentials, so nothing in this file writes, formats or keeps any part
//! of one: a failure is the engine's `TransportFailed`, which says nothing.
use super::transport::{self, Limits, Request};
use std::time::Duration;
use crate::credentials::{Http, HttpRequest, HttpResponse, Method, TransportFailed};

/// The largest answer body returned. A larger one is a failure, not a part.
const MOST: usize = 1024 * 1024;
/// The largest request body sent.
const LARGEST: usize = 1024 * 1024;
/// Seconds: to connect, of silence, and in all.
const LIMITS: Limits = Limits {
    connect: 15,
    stall: 30,
    total: 60,
    refusal: Duration::from_secs(30),
};

/// One exchange per call: GET, or POST with the caller's body (a form or JSON,
/// as its `Content-Type` header says). HTTPS only. No ambient proxy, no
/// redirect, no retry, no log. The answer of any status comes back whole.
#[derive(Clone, Copy, Debug, Default)]
pub struct CredentialHttp {
    /// Set only for a loopback client.
    port: Option<u16>,
}
impl CredentialHttp {
    /// The real providers: only `https://` URLs are sent.
    pub fn new() -> Self {
        Self::default()
    }
    /// For tests with a local fake: only `http://127.0.0.1:<port>/…` is sent,
    /// and nothing else is reachable, HTTPS included.
    pub fn loopback(port: u16) -> Result<Self, crate::Error> {
        if port == 0 {
            return Err(crate::Error::Invalid);
        }
        Ok(Self { port: Some(port) })
    }
    fn allows(&self, url: &str) -> bool {
        if url.len() > 8192 || url.bytes().any(|b| b <= b' ' || b >= 0x7f) {
            return false;
        }
        let authority = |rest: &str| {
            let end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
            let (host, _) = rest.split_at(end);
            // No user or password part: a URL never carries a secret.
            (!host.is_empty() && !host.contains(['@', '\\'])).then(|| host.to_owned())
        };
        match self.port {
            None => url.strip_prefix("https://").and_then(authority).is_some(),
            Some(port) => url
                .strip_prefix("http://")
                .and_then(authority)
                .is_some_and(|host| host == format!("127.0.0.1:{port}")),
        }
    }
}
/// Headers that decide how the request is framed or where it goes. They are the
/// transport's: a caller's `Expect` would bring back the 100-continue wait and
/// with it libcurl's own resend after a 417.
const FRAMING: [&str; 5] = ["expect", "content-length", "transfer-encoding", "host", "connection"];
/// A header line, when the name is a plain token that is not the transport's
/// and the value has no line break or control character that could add a header.
fn line((name, value): &(String, String)) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let token = !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
        && !FRAMING.contains(&lower.as_str())
        && !lower.starts_with("proxy-");
    let plain = value.bytes().all(|b| b == b'\t' || (b >= b' ' && b != 0x7f));
    // libcurl reads `Name:` as "remove this header" and `Name;` as "send it empty".
    (token && plain).then(|| match value.trim().is_empty() {
        true => format!("{name};"),
        false => format!("{name}: {}", value.trim()),
    })
}
impl Http for CredentialHttp {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportFailed> {
        self.send_controlled(request, &|| false)
    }
}

impl CredentialHttp {
    /// A caller can withdraw a pending exchange without releasing the transport
    /// to a background task. All endpoint and framing checks still apply.
    pub fn send_controlled(
        &self,
        request: &HttpRequest,
        stop: &dyn Fn() -> bool,
    ) -> Result<HttpResponse, TransportFailed> {
        if !self.allows(&request.url) || request.body.len() > LARGEST {
            return Err(TransportFailed);
        }
        let headers: Option<Vec<String>> = request.headers.iter().map(line).collect();
        let typed = request
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
        let body = match request.method {
            // A GET sends no body.
            Method::Get if !request.body.is_empty() => return Err(TransportFailed),
            Method::Get => None,
            // libcurl would call an untyped body a form on its own.
            Method::Post if !request.body.is_empty() && !typed => return Err(TransportFailed),
            Method::Post => Some(request.body.as_slice()),
        };
        let framed = Request {
            url: request.url.clone(),
            headers: headers.ok_or(TransportFailed)?,
            limits: LIMITS,
        };
        let (status, headers, body) =
            transport::exchange_controlled(&framed, body, MOST, stop).ok_or(TransportFailed)?;
        Ok(HttpResponse {
            status,
            headers,
            body,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_real_client_allows_only_plain_https_addresses() {
        let real = CredentialHttp::new();
        for url in [
            "https://auth.openai.com/oauth/token",
            "https://console.anthropic.com/v1/oauth/token?x=1",
            "https://example.com:8443/a#b",
            "https://[::1]:8443/a",
        ] {
            assert!(real.allows(url), "{url}");
        }
        for url in [
            "http://auth.openai.com/",
            "HTTPS://auth.openai.com/",
            "Https://auth.openai.com/",
            "https:/auth.openai.com/",
            "https:auth.openai.com/",
            "https:\\\\auth.openai.com/",
            "https://",
            "https:///path",
            "https://?x",
            "https://user@auth.openai.com/",
            "https://user:pass@auth.openai.com/",
            "https://auth.openai.com\\@evil.example/",
            "https://auth.openai.com/a b",
            "https://auth.openai.com/\ta",
            "https://auth.openai.com/\r\nX: y",
            "https://auth.openai.com/\u{7f}",
            "https://auth.openai.com/\u{e9}",
            " https://auth.openai.com/",
            "ftp://auth.openai.com/",
            "file:///etc/hosts",
            "",
        ] {
            assert!(!real.allows(url), "{url:?}");
        }
        assert!(!real.allows(&format!("https://example.com/{}", "a".repeat(8192))));
    }

    #[test]
    fn the_local_client_allows_only_its_own_port_on_the_loopback_address() {
        let local = CredentialHttp::loopback(8080).unwrap();
        for url in ["http://127.0.0.1:8080", "http://127.0.0.1:8080/", "http://127.0.0.1:8080/a?b#c", "http://127.0.0.1:8080?b", "http://127.0.0.1:8080#c"] {
            assert!(local.allows(url), "{url}");
        }
        for url in [
            "https://127.0.0.1:8080/",
            "http://127.0.0.1/",
            "http://127.0.0.1:80/",
            "http://127.0.0.1:80800/",
            "http://127.0.0.1:08080/",
            "http://127.0.0.1:8080.example.com/",
            "http://127.0.0.1:8080@example.com/",
            "http://example.com@127.0.0.1:8080/",
            "http://127.0.0.1:8080:9/",
            "http://localhost:8080/",
            "http://127.1:8080/",
            "http://[::1]:8080/",
            "http://0.0.0.0:8080/",
            "http://example.com/127.0.0.1:8080/",
            "HTTP://127.0.0.1:8080/",
        ] {
            assert!(!local.allows(url), "{url:?}");
        }
    }

    #[test]
    fn the_transports_own_headers_and_broken_lines_are_refused() {
        let header = |name: &str, value: &str| line(&(name.into(), value.into()));
        assert_eq!(header("Authorization", " Bearer x "), Some("Authorization: Bearer x".into()));
        assert_eq!(header("X-Empty", ""), Some("X-Empty;".into()));
        assert_eq!(header("X-Tab", "a\tb"), Some("X-Tab: a\tb".into()));
        for name in [
            "Expect", "expect", "EXPECT", "Content-Length", "Transfer-Encoding", "Host",
            "Connection", "Proxy-Authorization", "proxy-connection", "", "X A", "X-A:", "X\r\nY",
        ] {
            assert_eq!(header(name, "v"), None, "{name:?}");
        }
        for value in ["a\r\nB: c", "a\nb", "a\rb", "a\0b", "a\u{7f}b", "a\u{1b}b"] {
            assert_eq!(header("X-A", value), None, "{value:?}");
        }
    }
}
