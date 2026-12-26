//! Sign-in and refresh for the subscription providers, following
//! `waing/ai/providers/subscription_oauth.py` and `github_copilot_oauth.py`.
//! Errors carry no provider text: response bodies can echo codes and tokens.
use super::{
    DeviceCode, Error, HttpRequest, Method, Net, SignIn, SignInUi,
    callback::{Callback, Outcome},
    codec::{base64url, base64url_decode, encode, form, pasted, random},
    validate,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

const CODEX_CLIENT: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_SCOPE: &str = "openid profile email offline_access";
const CODEX_DEVICE_WINDOW_S: u64 = 15 * 60;
const ANTHROPIC_CLIENT: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
const ANTHROPIC_SCOPE: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
const COPILOT_CLIENT: &str = "Iv1.b507a08c87ecfe98";
const COPILOT_HEADERS: [(&str, &str); 4] = [
    ("User-Agent", "GitHubCopilotChat/0.35.0"),
    ("Editor-Version", "vscode/1.107.0"),
    ("Editor-Plugin-Version", "copilot-chat/0.35.0"),
    ("Copilot-Integration-Id", "vscode-chat"),
];
const COPILOT_API_VERSION: &str = "2026-06-01";
/// Renewed and new tokens are treated as expiring five minutes early, as in the
/// reference, but never by more than half their lifetime, so a token that lives
/// five minutes or less is still usable once (the reference saves it expired).
fn early(now: u64, ends_ms: f64) -> u64 {
    let life = (ends_ms - now as f64).max(0.0);
    (ends_ms - (5.0 * 60.0 * 1000.0f64).min(life / 2.0)).max(0.0) as u64
}
const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

struct Reply {
    status: u16,
    body: Option<Value>,
}
impl Reply {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
    /// The JSON object of a successful reply.
    fn object(self) -> Result<Map<String, Value>, Error> {
        if self.status == 429 || self.status >= 500 {
            // Busy or failing; the request may succeed later.
            return Err(Error::Transport);
        }
        if !self.ok() {
            return Err(Error::Rejected);
        }
        match self.body {
            Some(Value::Object(map)) => Ok(map),
            _ => Err(Error::Response),
        }
    }
}
fn send(
    net: &Net<'_>,
    method: Method,
    url: String,
    headers: &[(&str, &str)],
    body: Vec<u8>,
) -> Result<Reply, Error> {
    let request = HttpRequest {
        method,
        url,
        headers: headers
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect(),
        body,
    };
    let response = net.http.send(&request).map_err(|_| Error::Transport)?;
    Ok(Reply {
        status: response.status,
        body: serde_json::from_slice(&response.body).ok(),
    })
}
fn post_json(net: &Net<'_>, url: String, body: Value) -> Result<Reply, Error> {
    let headers = [("Content-Type", JSON), ("Accept", JSON)];
    send(
        net,
        Method::Post,
        url,
        &headers,
        body.to_string().into_bytes(),
    )
}
fn post_form(
    net: &Net<'_>,
    url: String,
    pairs: &[(&str, &str)],
    extra: &[(&str, &str)],
) -> Result<Reply, Error> {
    let mut headers = vec![("Content-Type", FORM), ("Accept", JSON)];
    headers.extend_from_slice(extra);
    send(net, Method::Post, url, &headers, form(pairs).into_bytes())
}

/// A finite, non-negative JSON number; never a boolean or a string.
fn number(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
}
fn token(v: Option<&Value>) -> Result<String, Error> {
    let text = v.and_then(Value::as_str).ok_or(Error::Response)?;
    validate(text).map_err(|_| Error::Response)?;
    Ok(text.into())
}

// ---- shared OAuth pieces ----

fn pkce() -> Result<(String, String), Error> {
    let verifier = base64url(&random(32)?);
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()));
    Ok((verifier, challenge))
}
fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Runs the browser half: listener, authorize URL, wait, paste fallback.
/// Returns the code and the redirect URI the provider saw.
fn browser(
    net: &Net<'_>,
    ui: &mut dyn SignInUi,
    port: u16,
    path: &'static str,
    fixed_redirect: &str,
    state: &str,
    authorize: impl FnOnce(&str) -> String,
) -> Result<(String, String), Error> {
    let e = net.endpoints;
    let listener = Callback::start(&e.callback_host, port, path, state);
    let redirect = listener
        .as_ref()
        .and_then(Callback::redirect_uri)
        .filter(|_| port == 0)
        .unwrap_or_else(|| fixed_redirect.to_owned());
    ui.open_browser(&authorize(&redirect));
    let outcome = match &listener {
        Some(l) => l.wait(e.callback_wait_ms, ui),
        None => Outcome::Nothing,
    };
    drop(listener);
    if ui.cancelled() {
        return Err(Error::Cancelled);
    }
    let code = match outcome {
        Outcome::Code(code) => code,
        Outcome::Denied => return Err(Error::Denied),
        Outcome::Nothing => {
            let (code, returned) = ui.paste_code().map_or((None, None), |t| pasted(&t));
            if returned.as_deref().is_some_and(|s| s != state) {
                return Err(Error::State);
            }
            code.ok_or(Error::TimedOut)?
        }
    };
    validate(&code).map_err(|_| Error::Malformed)?;
    Ok((code, redirect))
}

// ---- OpenAI Codex ----

pub(super) fn codex_account(access: &str) -> Result<String, Error> {
    let mut parts = access.split('.');
    let (Some(_), Some(payload), Some(_), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(Error::Response);
    };
    let claims: Value = base64url_decode(payload)
        .and_then(|b| serde_json::from_slice(&b).ok())
        .ok_or(Error::Response)?;
    let id = claims["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or(Error::Response)?;
    validate(id).map_err(|_| Error::Response)?;
    Ok(id.into())
}
fn codex_record(net: &Net<'_>, reply: Reply) -> Result<Value, Error> {
    let map = reply.object()?;
    let access = token(map.get("access_token"))?;
    let refresh = token(map.get("refresh_token"))?;
    let expires_in = number(map.get("expires_in")).ok_or(Error::Response)?;
    let account = codex_account(&access)?;
    Ok(json!({
        "type": "oauth",
        "access": access,
        "refresh": refresh,
        "expires": (net.clock.now_ms() as f64 + expires_in * 1000.0) as u64,
        "accountId": account,
    }))
}
fn codex_exchange(
    net: &Net<'_>,
    code: &str,
    verifier: &str,
    redirect: &str,
) -> Result<Value, Error> {
    let url = format!("{}/oauth/token", net.endpoints.openai_auth);
    let pairs = [
        ("grant_type", "authorization_code"),
        ("client_id", CODEX_CLIENT),
        ("code", code),
        ("code_verifier", verifier),
        ("redirect_uri", redirect),
    ];
    codex_record(net, post_form(net, url, &pairs, &[])?)
}
fn codex_browser(net: &Net<'_>, ui: &mut dyn SignInUi) -> Result<Value, Error> {
    let (verifier, challenge) = pkce()?;
    let state = hex(&random(16)?);
    let base = &net.endpoints.openai_auth;
    let (code, redirect) = browser(
        net,
        ui,
        net.endpoints.codex_callback_port,
        "/auth/callback",
        "http://localhost:1455/auth/callback",
        &state,
        |redirect| {
            format!(
                "{base}/oauth/authorize?{}",
                form(&[
                    ("response_type", "code"),
                    ("client_id", CODEX_CLIENT),
                    ("redirect_uri", redirect),
                    ("scope", CODEX_SCOPE),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("state", &state),
                    ("id_token_add_organizations", "true"),
                    ("codex_cli_simplified_flow", "true"),
                    ("originator", "waing"),
                ])
            )
        },
    )?;
    codex_exchange(net, &code, &verifier, &redirect)
}
/// The error code of a refused poll: `{"error":{"code":..}}` or `{"error":".."}`.
fn error_code(body: &Option<Value>) -> Option<&str> {
    let error = body.as_ref()?.get("error")?;
    error.get("code").unwrap_or(error).as_str()
}
fn codex_device(net: &Net<'_>, ui: &mut dyn SignInUi) -> Result<Value, Error> {
    let base = &net.endpoints.openai_auth;
    let start = post_json(
        net,
        format!("{base}/api/accounts/deviceauth/usercode"),
        json!({"client_id": CODEX_CLIENT}),
    )?
    .object()?;
    let device = token(start.get("device_auth_id"))?;
    let user_code = start
        .get("user_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(Error::Response)?
        .to_owned();
    let interval = match start.get("interval") {
        None | Some(Value::Null) => 5.0,
        Some(Value::String(s)) => s.trim().parse::<f64>().map_err(|_| Error::Response)?,
        Some(v) => v.as_f64().ok_or(Error::Response)?,
    };
    if !interval.is_finite() || interval < 0.0 {
        return Err(Error::Response);
    }
    // Python's `float(interval or 5)`: zero means the default.
    let interval = if interval == 0.0 { 5.0 } else { interval };
    // At least a second between polls, as the Copilot flow does.
    let mut delay = (interval.max(1.0) * 1000.0) as u64;
    ui.show_device_code(&DeviceCode {
        user_code: user_code.clone(),
        verification_uri: format!("{base}/codex/device"),
        interval_seconds: delay / 1000,
        expires_in_seconds: CODEX_DEVICE_WINDOW_S,
    });
    let deadline = net.clock.now_ms() + CODEX_DEVICE_WINDOW_S * 1000;
    while net.clock.now_ms() < deadline {
        if ui.cancelled() {
            return Err(Error::Cancelled);
        }
        net.clock
            .sleep_ms(delay.min(deadline.saturating_sub(net.clock.now_ms())));
        if ui.cancelled() {
            return Err(Error::Cancelled);
        }
        let reply = post_json(
            net,
            format!("{base}/api/accounts/deviceauth/token"),
            json!({"device_auth_id": device, "user_code": user_code}),
        )?;
        if reply.ok() {
            let map = reply.object()?;
            let code = token(map.get("authorization_code"))?;
            let verifier = token(map.get("code_verifier"))?;
            return codex_exchange(
                net,
                &code,
                &verifier,
                &format!("{base}/deviceauth/callback"),
            );
        }
        match error_code(&reply.body) {
            _ if matches!(reply.status, 403 | 404) => {}
            Some("deviceauth_authorization_pending" | "authorization_pending") => {}
            Some("slow_down") => delay = delay.saturating_add(5_000),
            Some("access_denied" | "authorization_declined") => return Err(Error::Denied),
            Some("expired_token" | "deviceauth_expired") => return Err(Error::TimedOut),
            _ => return Err(Error::Rejected),
        }
    }
    Err(Error::TimedOut)
}
pub(super) fn refresh_codex(net: &Net<'_>, record: &Value) -> Result<Value, Error> {
    let refresh = token(record.get("refresh")).map_err(|_| Error::Malformed)?;
    let url = format!("{}/oauth/token", net.endpoints.openai_auth);
    let pairs = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh.as_str()),
        ("client_id", CODEX_CLIENT),
    ];
    codex_record(net, post_form(net, url, &pairs, &[])?)
}

// ---- Anthropic ----

fn anthropic_record(net: &Net<'_>, reply: Reply) -> Result<Value, Error> {
    let map = reply.object()?;
    let access = token(map.get("access_token"))?;
    let refresh = token(map.get("refresh_token"))?;
    let expires_in = number(map.get("expires_in")).ok_or(Error::Response)?;
    let now = net.clock.now_ms();
    let expires = early(now, now as f64 + expires_in * 1000.0);
    let mut record =
        json!({"type": "oauth", "access": access, "refresh": refresh, "expires": expires});
    // Never infer grants from the request or from a previous access token.
    // Both the initial exchange and a refresh come through this function.
    match map.get("scope").or_else(|| map.get("scopes")) {
        Some(scope @ Value::String(_)) => record["scope"] = scope.clone(),
        Some(scope @ Value::Array(items)) if items.iter().all(Value::is_string) => {
            record["scopes"] = scope.clone();
        }
        _ => {}
    }
    Ok(record)
}
fn anthropic_browser(net: &Net<'_>, ui: &mut dyn SignInUi) -> Result<Value, Error> {
    let (verifier, challenge) = pkce()?;
    // The reference sends the verifier as the state, and the provider expects it.
    let state = verifier.clone();
    let authorize = &net.endpoints.anthropic_authorize;
    let (code, redirect) = browser(
        net,
        ui,
        net.endpoints.anthropic_callback_port,
        "/callback",
        "http://localhost:53692/callback",
        &state,
        |redirect| {
            format!(
                "{authorize}?{}",
                form(&[
                    ("code", "true"),
                    ("client_id", ANTHROPIC_CLIENT),
                    ("response_type", "code"),
                    ("redirect_uri", redirect),
                    ("scope", ANTHROPIC_SCOPE),
                    ("code_challenge", &challenge),
                    ("code_challenge_method", "S256"),
                    ("state", &state),
                ])
            )
        },
    )?;
    ui.progress("Exchanging authorization code for tokens...");
    let body = json!({
        "grant_type": "authorization_code",
        "client_id": ANTHROPIC_CLIENT,
        "code": code,
        "state": state,
        "redirect_uri": redirect,
        "code_verifier": verifier,
    });
    anthropic_record(
        net,
        post_json(net, net.endpoints.anthropic_token.clone(), body)?,
    )
}
pub(super) fn refresh_anthropic(net: &Net<'_>, record: &Value) -> Result<Value, Error> {
    let refresh = token(record.get("refresh")).map_err(|_| Error::Malformed)?;
    let body = json!({"grant_type": "refresh_token", "client_id": ANTHROPIC_CLIENT, "refresh_token": refresh});
    anthropic_record(
        net,
        post_json(net, net.endpoints.anthropic_token.clone(), body)?,
    )
}

// ---- GitHub Copilot ----

/// The host name in a GitHub Enterprise URL or domain, lower case.
pub(super) fn normalize_domain(value: &str) -> Option<String> {
    let text = value.trim();
    if text.is_empty() {
        return None;
    }
    let rest = text.split_once("://").map_or(text, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    let host = host.split(':').next()?.to_ascii_lowercase();
    let label_ok =
        |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
    (host.split('.').all(label_ok)).then_some(host)
}
fn github(net: &Net<'_>, domain: &str) -> String {
    net.endpoints
        .github
        .clone()
        .unwrap_or_else(|| format!("https://{domain}"))
}
fn github_api(net: &Net<'_>, domain: &str) -> String {
    net.endpoints
        .github_api
        .clone()
        .unwrap_or_else(|| format!("https://api.{domain}"))
}
fn copilot_base(net: &Net<'_>, access: &str, enterprise: Option<&str>) -> String {
    if let Some(base) = &net.endpoints.copilot_api {
        return base.clone();
    }
    let proxy = access
        .split(';')
        .find_map(|p| p.strip_prefix("proxy-ep="))
        .filter(|h| normalize_domain(h).as_deref() == Some(*h));
    match (proxy, enterprise) {
        (Some(host), _) => format!(
            "https://{}",
            host.strip_prefix("proxy.")
                .map_or(host.to_owned(), |h| format!("api.{h}"))
        ),
        (None, Some(domain)) => format!("https://copilot-api.{domain}"),
        (None, None) => "https://api.individual.githubcopilot.com".into(),
    }
}
fn bearer(token: &str) -> String {
    format!("Bearer {token}")
}
fn copilot_token(
    net: &Net<'_>,
    github_token: &str,
    enterprise: Option<&str>,
) -> Result<Value, Error> {
    let domain = enterprise.unwrap_or("github.com");
    let auth = bearer(github_token);
    let mut headers = vec![("Accept", JSON), ("Authorization", auth.as_str())];
    headers.extend_from_slice(&COPILOT_HEADERS);
    let url = format!("{}/copilot_internal/v2/token", github_api(net, domain));
    let map = send(net, Method::Get, url, &headers, Vec::new())?.object()?;
    let access = token(map.get("token"))?;
    let expires_at = number(map.get("expires_at")).ok_or(Error::Response)?;
    Ok(json!({
        "type": "oauth",
        "refresh": github_token,
        "access": access,
        "expires": early(net.clock.now_ms(), expires_at * 1000.0),
        "enterpriseUrl": enterprise,
    }))
}
fn copilot_headers(auth: &str) -> Vec<(&str, &str)> {
    let mut headers = vec![("Authorization", auth)];
    headers.extend_from_slice(&COPILOT_HEADERS);
    headers
}
fn copilot_models(
    net: &Net<'_>,
    access: &str,
    enterprise: Option<&str>,
) -> Result<Vec<Value>, Error> {
    let auth = bearer(access);
    let mut headers = copilot_headers(&auth);
    headers.extend([
        ("Accept", JSON),
        ("X-GitHub-Api-Version", COPILOT_API_VERSION),
    ]);
    let url = format!("{}/models", copilot_base(net, access, enterprise));
    let map = send(net, Method::Get, url, &headers, Vec::new())?.object()?;
    let data = map
        .get("data")
        .and_then(Value::as_array)
        .ok_or(Error::Response)?;
    let selectable = |m: &&Value| {
        m["model_picker_enabled"] == true
            && m["policy"]["state"] != "disabled"
            && m["capabilities"]["supports"]["tool_calls"] != false
    };
    Ok(data
        .iter()
        .filter(selectable)
        .filter_map(|m| m["id"].as_str())
        .map(Value::from)
        .collect())
}
fn with_models(net: &Net<'_>, mut record: Value, enterprise: Option<&str>) -> Result<Value, Error> {
    let access = record["access"].as_str().unwrap_or_default().to_owned();
    record["availableModelIds"] = Value::Array(copilot_models(net, &access, enterprise)?);
    Ok(record)
}
fn copilot_device(
    net: &Net<'_>,
    ui: &mut dyn SignInUi,
    enterprise: Option<&str>,
) -> Result<Value, Error> {
    let enterprise = match enterprise.map(str::trim).filter(|s| !s.is_empty()) {
        None => None,
        Some(raw) => Some(normalize_domain(raw).ok_or(Error::Malformed)?),
    };
    let enterprise = enterprise.as_deref();
    let domain = enterprise.unwrap_or("github.com");
    let web = github(net, domain);
    let ua = [COPILOT_HEADERS[0]];
    let start = post_form(
        net,
        format!("{web}/login/device/code"),
        &[("client_id", COPILOT_CLIENT), ("scope", "read:user")],
        &ua,
    )?
    .object()?;
    let device = token(start.get("device_code"))?;
    let user_code = start
        .get("user_code")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(Error::Response)?;
    let uri = start
        .get("verification_uri")
        .and_then(Value::as_str)
        .ok_or(Error::Response)?;
    let trusted = uri.split_once("://").is_some_and(|(scheme, rest)| {
        matches!(scheme, "http" | "https")
            && normalize_domain(rest.split(['/', '?', '#']).next().unwrap_or("")).is_some()
    }) && !uri.chars().any(|c| c.is_control() || c.is_whitespace());
    if !trusted {
        return Err(Error::Response);
    }
    // Python refuses a present interval that is not a number, null included.
    let interval = match start.get("interval") {
        None => None,
        Some(v) => Some(number(Some(v)).ok_or(Error::Response)?),
    };
    let expires_in = number(start.get("expires_in")).ok_or(Error::Response)?;
    // Python's `_number(interval) or 5.0`: zero means the default.
    let interval = interval.filter(|n| *n > 0.0).unwrap_or(5.0);
    let mut interval_ms = (interval.max(1.0) * 1000.0) as u64;
    ui.show_device_code(&DeviceCode {
        user_code: user_code.into(),
        verification_uri: uri.into(),
        interval_seconds: interval_ms / 1000,
        expires_in_seconds: expires_in as u64,
    });
    let deadline = net
        .clock
        .now_ms()
        .saturating_add((expires_in * 1000.0) as u64);
    let remaining = || deadline.saturating_sub(net.clock.now_ms());
    let pause = |ms: u64, ui: &dyn SignInUi| {
        if ui.cancelled() {
            return Err(Error::Cancelled);
        }
        net.clock.sleep_ms(ms);
        if ui.cancelled() {
            Err(Error::Cancelled)
        } else {
            Ok(())
        }
    };
    pause(interval_ms.min(remaining()), ui)?;
    let github_token = loop {
        if net.clock.now_ms() >= deadline {
            return Err(Error::TimedOut);
        }
        let map = post_form(
            net,
            format!("{web}/login/oauth/access_token"),
            &[
                ("client_id", COPILOT_CLIENT),
                ("device_code", &device),
                ("grant_type", "urn:ietf:params:oauth:grant-type:device_code"),
            ],
            &ua,
        )?
        .object()?;
        if map.get("access_token").and_then(Value::as_str).is_some() {
            break token(map.get("access_token"))?;
        }
        match map.get("error").and_then(Value::as_str) {
            Some("authorization_pending") => {}
            Some("slow_down") => {
                interval_ms = match number(map.get("interval")).filter(|n| *n > 0.0) {
                    Some(server) => (server.max(1.0) * 1000.0) as u64,
                    None => interval_ms.saturating_add(5_000),
                };
            }
            Some("access_denied") => return Err(Error::Denied),
            Some("expired_token") => return Err(Error::TimedOut),
            Some(_) => return Err(Error::Rejected),
            None => return Err(Error::Response),
        }
        if remaining() == 0 {
            return Err(Error::TimedOut);
        }
        pause(interval_ms.min(remaining()), ui)?;
    };
    let record = copilot_token(net, &github_token, enterprise)?;
    ui.progress("Enabling models...");
    let access = record["access"].as_str().unwrap_or_default().to_owned();
    enable_models(net, &access, enterprise);
    with_models(net, record, enterprise)
}
/// Best effort, as in the reference: a refused policy change does not stop sign-in.
fn enable_models(net: &Net<'_>, access: &str, enterprise: Option<&str>) {
    let base = copilot_base(net, access, enterprise);
    let auth = bearer(access);
    let mut headers = copilot_headers(&auth);
    headers.extend([
        ("Content-Type", JSON),
        ("openai-intent", "chat-policy"),
        ("x-interaction-type", "chat-policy"),
    ]);
    for model in crate::models::catalog()
        .iter()
        .filter(|m| m.provider == "github-copilot")
    {
        let url = format!("{base}/models/{}/policy", encode(&model.id));
        let _ = send(
            net,
            Method::Post,
            url,
            &headers,
            br#"{"state":"enabled"}"#.to_vec(),
        );
    }
}
/// Validate a destination before parsing a saved record or prompting for
/// device approval. A URL with an alternate authority or path is not a host.
pub fn enterprise_host(raw: &str) -> Result<String, Error> {
    let raw = raw.trim();
    let host = raw.strip_prefix("https://").unwrap_or(raw);
    let host = host.strip_suffix('/').unwrap_or(host);
    let valid = |label: &str| {
        (1..=63).contains(&label.len())
            && !label.starts_with('-')
            && !label.ends_with('-')
            && !label.to_ascii_lowercase().starts_with("xn--")
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    if host.len() > 253
        || !host.contains('.')
        || !host.split('.').all(valid)
        || !host
            .rsplit('.')
            .next()
            .is_some_and(|tld| tld.bytes().all(|b| b.is_ascii_alphabetic()))
    {
        return Err(Error::Malformed);
    }
    Ok(host.to_ascii_lowercase())
}
pub(super) fn enterprise_domain(record: &Value) -> Result<Option<String>, Error> {
    let enterprise = match record.get("enterpriseUrl") {
        None | Some(Value::Null) => None,
        // Never fall back to github.com with an enterprise token. A blank string
        // means github.com, as in the reference; any other non-host is refused.
        Some(Value::String(raw)) if raw.trim().is_empty() => None,
        Some(Value::String(raw)) => Some(enterprise_host(raw)?),
        Some(_) => return Err(Error::Malformed),
    };
    Ok(enterprise)
}
pub(super) fn refresh_copilot(net: &Net<'_>, record: &Value) -> Result<Value, Error> {
    let refresh = token(record.get("refresh")).map_err(|_| Error::Malformed)?;
    let enterprise = enterprise_domain(record)?;
    let next = copilot_token(net, &refresh, enterprise.as_deref())?;
    with_models(net, next, enterprise.as_deref())
}

pub(super) fn sign_in(
    method: SignIn<'_>,
    net: &Net<'_>,
    ui: &mut dyn SignInUi,
) -> Result<Value, Error> {
    if ui.cancelled() {
        return Err(Error::Cancelled);
    }
    match method {
        SignIn::CodexBrowser => codex_browser(net, ui),
        SignIn::CodexDevice => codex_device(net, ui),
        SignIn::Anthropic => anthropic_browser(net, ui),
        SignIn::Copilot { enterprise } => copilot_device(net, ui, enterprise),
    }
}
pub(super) fn refresh(provider: &str, net: &Net<'_>, record: &Value) -> Result<Value, Error> {
    match provider {
        "openai-codex" => refresh_codex(net, record),
        "anthropic" => refresh_anthropic(net, record),
        "github-copilot" => refresh_copilot(net, record),
        _ => Err(Error::Unsupported),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::credentials::{Endpoints, Http, HttpResponse, SystemClock, TransportFailed};
    struct Never;
    impl Http for Never {
        fn send(&self, _: &HttpRequest) -> Result<HttpResponse, TransportFailed> {
            Err(TransportFailed)
        }
    }
    fn base(access: &str, enterprise: Option<&str>) -> String {
        let endpoints = Endpoints::default();
        let net = Net {
            http: &Never,
            clock: &SystemClock,
            endpoints: &endpoints,
        };
        copilot_base(&net, access, enterprise)
    }
    #[test]
    fn copilot_hosts_follow_the_reference() {
        let individual = "https://api.individual.githubcopilot.com";
        assert_eq!(
            base(
                "tid=1;proxy-ep=proxy.individual.githubcopilot.com;x=1",
                None
            ),
            individual
        );
        assert_eq!(
            base(
                "proxy-ep=proxy.business.githubcopilot.com",
                Some("ghe.example")
            ),
            "https://api.business.githubcopilot.com"
        );
        assert_eq!(
            base("proxy-ep=copilot.example.com", None),
            "https://copilot.example.com"
        );
        // A proxy host that is not a plain lower-case host name is ignored.
        for token in [
            "proxy-ep=proxy.Evil.com",
            "proxy-ep=evil.com:8443",
            "proxy-ep=evil.com/path",
            "proxy-ep=user@evil.com",
            "proxy-ep=",
        ] {
            assert_eq!(base(token, None), individual, "{token}");
        }
        assert_eq!(
            base("tid=1", Some("ghe.example")),
            "https://copilot-api.ghe.example"
        );
        let endpoints = Endpoints::default();
        let net = Net {
            http: &Never,
            clock: &SystemClock,
            endpoints: &endpoints,
        };
        assert_eq!(github(&net, "ghe.example"), "https://ghe.example");
        assert_eq!(github_api(&net, "github.com"), "https://api.github.com");
        assert_eq!(
            normalize_domain(" HTTPS://User@GHE.Example:443/x "),
            Some("ghe.example".into())
        );
        for bad in ["", "bad domain", "a..b", "ghe_corp.example", "https://"] {
            assert_eq!(normalize_domain(bad), None, "{bad}");
        }
    }
}
