//! What sign-in and refresh need from the host: one HTTPS exchange, a clock, the
//! provider endpoints and a way to talk to the person signing in. The engine has
//! no HTTP client of its own; the app supplies one (the SDK's libcurl transport).
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}

/// One request. Header values and the body can hold secrets, so `Debug` shows
/// only the method, the URL and the header names. URLs never carry a secret.
pub struct HttpRequest {
    pub method: Method,
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = self.headers.iter().map(|(k, _)| k.as_str()).collect();
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("headers", &names)
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// The status, header lines and body of a completed exchange. `Debug` never
/// shows the body or a header: either may hold a credential or a session's
/// secret.
pub struct HttpResponse {
    pub status: u16,
    /// The final answer's header lines in order, names in lower case, values
    /// trimmed. An implementation that does not read them gives none.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}
impl fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponse")
            .field("status", &self.status)
            .field("headers", &self.headers.len())
            .field("body_bytes", &self.body.len())
            .finish()
    }
}

/// No response arrived: connection, TLS, timeout or cancellation.
#[derive(Debug)]
pub struct TransportFailed;

/// One HTTPS exchange. Implementations must not log headers or bodies, follow
/// redirects, use ambient proxies or retry, and must bound the time and size.
pub trait Http {
    fn send(&self, request: &HttpRequest) -> Result<HttpResponse, TransportFailed>;
}

/// Wall-clock milliseconds since the Unix epoch, and a sleep between polls.
pub trait Clock {
    fn now_ms(&self) -> u64;
    fn sleep_ms(&self, ms: u64);
}
pub struct SystemClock;
impl Clock for SystemClock {
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64)
    }
    fn sleep_ms(&self, ms: u64) {
        std::thread::sleep(std::time::Duration::from_millis(ms));
    }
}

/// Provider endpoints. `Endpoints::default()` is the real providers, matching the
/// Python reference. Tests point every field at a loopback fake.
#[derive(Debug, Clone)]
pub struct Endpoints {
    /// OpenAI sign-in origin: authorize, token and device-code routes.
    pub openai_auth: String,
    pub anthropic_authorize: String,
    pub anthropic_token: String,
    /// Replaces `https://{domain}` for GitHub device sign-in.
    pub github: Option<String>,
    /// Replaces `https://api.{domain}` for the Copilot token.
    pub github_api: Option<String>,
    /// Replaces the Copilot API base used to list and enable models.
    pub copilot_api: Option<String>,
    /// Address the browser callback listener binds. Only a loopback address is
    /// used; any other value turns the listener off and the paste fallback runs.
    /// (Python also honours `WAING_OAUTH_CALLBACK_HOST`, e.g. `0.0.0.0`.)
    pub callback_host: String,
    /// 0 binds any free port (tests); the provider registrations need 1455 and 53692.
    pub codex_callback_port: u16,
    pub anthropic_callback_port: u16,
    /// How long to wait for the browser before asking for a pasted code.
    pub callback_wait_ms: u64,
}
impl Default for Endpoints {
    fn default() -> Self {
        Self {
            openai_auth: "https://auth.openai.com".into(),
            anthropic_authorize: "https://claude.ai/oauth/authorize".into(),
            anthropic_token: "https://platform.claude.com/v1/oauth/token".into(),
            github: None,
            github_api: None,
            copilot_api: None,
            callback_host: "127.0.0.1".into(),
            codex_callback_port: 1455,
            anthropic_callback_port: 53692,
            callback_wait_ms: 300_000,
        }
    }
}

/// Everything a network-capable credential call needs.
#[derive(Clone, Copy)]
pub struct Net<'a> {
    pub http: &'a dyn Http,
    pub clock: &'a dyn Clock,
    pub endpoints: &'a Endpoints,
}

/// The code the person types on the provider's page.
#[derive(Debug, Clone, PartialEq)]
pub struct DeviceCode {
    pub user_code: String,
    pub verification_uri: String,
    pub interval_seconds: u64,
    pub expires_in_seconds: u64,
}

/// How a sign-in talks to the person. No access token, refresh token or
/// authorization code is passed to these; the device user code is meant to be shown.
pub trait SignInUi {
    /// Show or open the provider's sign-in page. For Anthropic the URL's `state`
    /// is the PKCE verifier, as in the reference: do not log the URL or put it in
    /// another process's arguments (open it through an API, not a command line).
    fn open_browser(&mut self, url: &str);
    fn show_device_code(&mut self, code: &DeviceCode);
    /// The browser did not return; ask for the code or the redirect URL.
    fn paste_code(&mut self) -> Option<String>;
    fn progress(&mut self, _message: &str) {}
    fn cancelled(&self) -> bool {
        false
    }
}

/// A sign-in method the Python reference supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn<'a> {
    /// ChatGPT Plus/Pro in a browser (PKCE, loopback callback, paste fallback).
    CodexBrowser,
    /// ChatGPT Plus/Pro with a device code, for a headless machine.
    CodexDevice,
    /// Claude Pro/Max in a browser (PKCE, loopback callback, paste fallback).
    Anthropic,
    /// GitHub Copilot with a device code; `enterprise` is a GitHub Enterprise domain.
    Copilot { enterprise: Option<&'a str> },
}
impl SignIn<'_> {
    pub fn provider(&self) -> &'static str {
        match self {
            SignIn::CodexBrowser | SignIn::CodexDevice => "openai-codex",
            SignIn::Anthropic => "anthropic",
            SignIn::Copilot { .. } => "github-copilot",
        }
    }
}
