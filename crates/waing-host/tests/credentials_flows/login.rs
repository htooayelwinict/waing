//! Sign-in flows against a loopback fake provider. No test reaches the network.
use crate::credentials_support::*;
use serde_json::{Value, json};
use std::{fs, path::Path};
use waing_host::credentials::*;

fn saved(home: &Path) -> Value {
    let p = home.join(".waing/agent/auth.json");
    fs::read(p)
        .map(|b| serde_json::from_slice(&b).unwrap())
        .unwrap_or(json!({}))
}
fn token_reply(account: Option<&str>, tag: &str) -> String {
    json!({
        "access_token": codex_jwt(account, tag),
        "refresh_token": format!("{MARK}-refresh-{tag}"),
        "expires_in": 3600,
    })
    .to_string()
}
/// A Codex fake whose device-token route is `device`.
fn codex(device: impl Fn(usize) -> (u16, String) + Send + Sync + 'static) -> Fake {
    Fake::start(move |hit, n| match hit.path.as_str() {
        "/oauth/token" => (200, token_reply(Some("acct-1"), "access")),
        "/api/accounts/deviceauth/usercode" => (
            200,
            json!({"device_auth_id":"dev-1","user_code":"ABCD-EFGH","interval":5}).to_string(),
        ),
        "/api/accounts/deviceauth/token" => device(n),
        _ => (404, "{}".into()),
    })
}
fn approved() -> (u16, String) {
    (
        200,
        json!({"authorization_code":format!("{MARK}-device-code"),"code_verifier":format!("{MARK}-device-verifier")})
            .to_string(),
    )
}
struct Run {
    home: tempfile::TempDir,
    clock: FakeClock,
    http: Loopback,
    endpoints: Endpoints,
}
impl Run {
    fn new(fake: &Fake) -> Self {
        Self {
            home: tempfile::tempdir().unwrap(),
            clock: FakeClock::new(),
            http: Loopback::default(),
            endpoints: fake.endpoints(),
        }
    }
    fn sign_in(&self, method: SignIn<'_>, ui: &mut Ui) -> Result<(), Error> {
        let net = Net {
            http: &self.http,
            clock: &self.clock,
            endpoints: &self.endpoints,
        };
        let result = Store::new(self.home.path()).sign_in(method, &net, ui);
        if let Err(e) = &result {
            shown(e);
        }
        result
    }
    fn saved(&self) -> Value {
        saved(self.home.path())
    }
}

// ---- OpenAI Codex, browser ----

#[test]
fn codex_browser_success_saves_python_shaped_record() {
    let fake = codex(|_| (500, "{}".into()));
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Approve);
    run.sign_in(SignIn::CodexBrowser, &mut ui).unwrap();
    let url = &ui.opened[0];
    assert!(url.starts_with(&format!("{}/oauth/authorize?", fake.url())));
    for (k, v) in [
        ("response_type", "code"),
        ("client_id", "app_EMoamEEZ73f0CkXaXp7hrann"),
        ("scope", "openid profile email offline_access"),
        ("code_challenge_method", "S256"),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "waing"),
    ] {
        assert_eq!(query(url, k).as_deref(), Some(v), "{k}");
    }
    let redirect = ui.query("redirect_uri");
    assert!(redirect.starts_with("http://localhost:") && redirect.ends_with("/auth/callback"));
    let exchange = &fake.hits()[0];
    assert_eq!(exchange.path, "/oauth/token");
    assert_eq!(
        exchange.header("content-type"),
        Some("application/x-www-form-urlencoded")
    );
    assert_eq!(exchange.field("grant_type").unwrap(), "authorization_code");
    assert_eq!(exchange.field("code").unwrap(), format!("{MARK}-code"));
    assert_eq!(exchange.field("redirect_uri").unwrap(), redirect);
    // PKCE: the challenge is the S256 of the verifier sent with the code.
    let verifier = exchange.field("code_verifier").unwrap();
    use sha2::Digest;
    assert_eq!(
        ui.query("code_challenge"),
        base64url(&sha2::Sha256::digest(verifier.as_bytes()))
    );
    let record = &run.saved()["openai-codex"];
    assert_eq!(record["type"], "oauth");
    assert_eq!(record["access"], codex_jwt(Some("acct-1"), "access"));
    assert_eq!(record["refresh"], format!("{MARK}-refresh-access"));
    assert_eq!(record["expires"], NOW + 3_600_000);
    assert_eq!(record["accountId"], "acct-1");
    assert_eq!(ui.pasted, 0);
}

#[test]
fn codex_browser_paste_fallback_accepts_redirect_url() {
    let fake = codex(|_| (500, "{}".into()));
    let mut run = Run::new(&fake);
    run.endpoints.callback_wait_ms = 100;
    let mut ui = Ui::new(Browser::Silent);
    // The URL is only known after the browser opens; paste the code with no state.
    ui.paste = Some(format!("  {MARK}-pasted  "));
    run.sign_in(SignIn::CodexBrowser, &mut ui).unwrap();
    assert_eq!(ui.pasted, 1);
    assert_eq!(
        fake.hits()[0].field("code").unwrap(),
        format!("{MARK}-pasted")
    );
    assert_eq!(run.saved()["openai-codex"]["accountId"], "acct-1");
}

#[test]
fn codex_browser_user_denial_ends_without_saving() {
    let fake = codex(|_| (500, "{}".into()));
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Deny);
    assert_eq!(
        run.sign_in(SignIn::CodexBrowser, &mut ui),
        Err(Error::Denied)
    );
    assert!(fake.hits().is_empty());
    assert_eq!(ui.pasted, 0);
    assert_eq!(run.saved(), json!({}));
}

#[test]
fn a_denial_for_another_sign_in_is_ignored() {
    let fake = codex(|_| (500, "{}".into()));
    let mut run = Run::new(&fake);
    run.endpoints.callback_wait_ms = 300;
    let mut ui = Ui::new(Browser::ForeignDeny);
    ui.paste = Some(format!("{MARK}-pasted"));
    run.sign_in(SignIn::CodexBrowser, &mut ui).unwrap();
    assert_eq!(ui.pasted, 1);
    assert_eq!(run.saved()["openai-codex"]["accountId"], "acct-1");
}

#[test]
fn stalled_local_connections_do_not_block_the_callback() {
    let fake = codex(|_| (500, "{}".into()));
    let mut run = Run::new(&fake);
    run.endpoints.callback_wait_ms = 5_000;
    let mut ui = Ui::new(Browser::StallThenApprove);
    let started = std::time::Instant::now();
    run.sign_in(SignIn::CodexBrowser, &mut ui).unwrap();
    assert!(started.elapsed() < std::time::Duration::from_secs(4));
    assert_eq!(ui.pasted, 0);
}

#[test]
fn codex_browser_expiry_without_code_times_out() {
    let fake = codex(|_| (500, "{}".into()));
    let mut run = Run::new(&fake);
    run.endpoints.callback_wait_ms = 100;
    let mut ui = Ui::new(Browser::Silent);
    assert_eq!(
        run.sign_in(SignIn::CodexBrowser, &mut ui),
        Err(Error::TimedOut)
    );
    assert_eq!(ui.pasted, 1);
    assert!(fake.hits().is_empty());
    assert_eq!(run.saved(), json!({}));
}

#[test]
fn codex_browser_state_mismatch_is_refused() {
    let fake = codex(|_| (500, "{}".into()));
    let mut run = Run::new(&fake);
    run.endpoints.callback_wait_ms = 300;
    // A callback with the wrong state is ignored; a pasted one is refused.
    let mut ui = Ui::new(Browser::WrongState);
    ui.paste = Some(format!(
        "http://localhost:1455/auth/callback?code={MARK}-x&state=other"
    ));
    assert_eq!(
        run.sign_in(SignIn::CodexBrowser, &mut ui),
        Err(Error::State)
    );
    assert_eq!(ui.pasted, 1);
    assert!(fake.hits().is_empty());
    assert_eq!(run.saved(), json!({}));
}

#[test]
fn codex_malformed_token_responses_save_nothing() {
    for reply in [
        "not json".to_owned(),
        json!({"access_token":codex_jwt(Some("a"),"x"),"expires_in":60}).to_string(),
        json!({"access_token":codex_jwt(Some("a"),"x"),"refresh_token":"r","expires_in":"60"})
            .to_string(),
        // No ChatGPT account in the token.
        token_reply(None, "noacct"),
        json!({"access_token":"not-a-jwt","refresh_token":"r","expires_in":60}).to_string(),
    ] {
        let fake = Fake::start(move |_, _| (200, reply.clone()));
        let run = Run::new(&fake);
        let mut ui = Ui::new(Browser::Approve);
        assert_eq!(
            run.sign_in(SignIn::CodexBrowser, &mut ui),
            Err(Error::Response)
        );
        assert_eq!(run.saved(), json!({}));
    }
}

#[test]
fn codex_refused_exchange_reports_without_provider_text() {
    let fake = Fake::start(|_, _| {
        (
            400,
            json!({"error":"invalid_grant","error_description":format!("{MARK}-echo")}).to_string(),
        )
    });
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Approve);
    let err = run.sign_in(SignIn::CodexBrowser, &mut ui).unwrap_err();
    assert_eq!(err, Error::Rejected);
    assert!(!shown(&err).contains(MARK));
    assert_eq!(run.saved(), json!({}));
}

#[test]
fn callback_listener_closes_after_sign_in() {
    let fake = codex(|_| (500, "{}".into()));
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Approve);
    run.sign_in(SignIn::CodexBrowser, &mut ui).unwrap();
    // The browser double prints the page; the hygiene test greps it for the code.
    let port: u16 = ui
        .query("redirect_uri")
        .trim_start_matches("http://localhost:")
        .split('/')
        .next()
        .unwrap()
        .parse()
        .unwrap();
    std::thread::sleep(std::time::Duration::from_millis(100));
    assert!(std::net::TcpStream::connect(("127.0.0.1", port)).is_err());
}

// ---- OpenAI Codex, device code ----

#[test]
fn codex_device_success_after_pending() {
    let fake = codex(|n| match n {
        0 => (
            403,
            json!({"error":{"code":"deviceauth_authorization_pending"}}).to_string(),
        ),
        1 => (404, "{}".into()),
        _ => approved(),
    });
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Silent);
    run.sign_in(SignIn::CodexDevice, &mut ui).unwrap();
    assert_eq!(
        ui.codes,
        vec![DeviceCode {
            user_code: "ABCD-EFGH".into(),
            verification_uri: format!("{}/codex/device", fake.url()),
            interval_seconds: 5,
            expires_in_seconds: 900,
        }]
    );
    assert_eq!(run.clock.sleeps(), vec![5_000, 5_000, 5_000]);
    let start = fake
        .hits()
        .into_iter()
        .find(|h| h.path == "/api/accounts/deviceauth/usercode")
        .unwrap();
    assert_eq!(
        start.json(),
        json!({"client_id":"app_EMoamEEZ73f0CkXaXp7hrann"})
    );
    let poll = fake
        .hits()
        .into_iter()
        .find(|h| h.path == "/api/accounts/deviceauth/token")
        .unwrap();
    assert_eq!(
        poll.json(),
        json!({"device_auth_id":"dev-1","user_code":"ABCD-EFGH"})
    );
    let exchange = fake
        .hits()
        .into_iter()
        .find(|h| h.path == "/oauth/token")
        .unwrap();
    assert_eq!(
        exchange.field("code").unwrap(),
        format!("{MARK}-device-code")
    );
    assert_eq!(
        exchange.field("code_verifier").unwrap(),
        format!("{MARK}-device-verifier")
    );
    assert_eq!(
        exchange.field("redirect_uri").unwrap(),
        format!("{}/deviceauth/callback", fake.url())
    );
    assert_eq!(run.saved()["openai-codex"]["accountId"], "acct-1");
    assert_eq!(
        run.saved()["openai-codex"]["expires"],
        NOW + 15_000 + 3_600_000
    );
}

#[test]
fn codex_device_zero_or_huge_interval() {
    // Python reads 0 as "use 5 seconds"; a huge interval is bounded by the window.
    // A tiny interval still waits at least a second, like the Copilot flow.
    for (interval, sleeps) in [
        (json!(0), vec![5_000]),
        (json!(1e20), vec![900_000]),
        (json!(0.0004), vec![1_000]),
    ] {
        let body = json!({"device_auth_id":"dev-1","user_code":"ABCD-EFGH","interval":interval})
            .to_string();
        let fake = Fake::start(move |hit, _| match hit.path.as_str() {
            "/api/accounts/deviceauth/usercode" => (200, body.clone()),
            "/oauth/token" => (200, token_reply(Some("acct-1"), "access")),
            _ => approved(),
        });
        let run = Run::new(&fake);
        run.sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent))
            .unwrap();
        assert_eq!(run.clock.sleeps(), sleeps);
    }
}

#[test]
fn codex_device_slow_down_lengthens_polling() {
    let fake = codex(|n| match n {
        0 | 1 => (400, json!({"error":"slow_down"}).to_string()),
        _ => approved(),
    });
    let run = Run::new(&fake);
    run.sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent))
        .unwrap();
    assert_eq!(run.clock.sleeps(), vec![5_000, 10_000, 15_000]);
}

#[test]
fn codex_device_denial_expiry_and_cancel() {
    for (reply, expected) in [
        (
            (400, json!({"error":{"code":"access_denied"}}).to_string()),
            Error::Denied,
        ),
        (
            (400, json!({"error":"expired_token"}).to_string()),
            Error::TimedOut,
        ),
        ((500, format!("{MARK}-echo")), Error::Rejected),
    ] {
        let fake = codex(move |_| reply.clone());
        let run = Run::new(&fake);
        let err = run
            .sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent))
            .unwrap_err();
        assert_eq!(err, expected);
        assert!(!shown(&err).contains(MARK));
        assert_eq!(run.saved(), json!({}));
    }
    // Always pending: the 15-minute window closes.
    let fake = codex(|_| (403, "{}".into()));
    let run = Run::new(&fake);
    assert_eq!(
        run.sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent)),
        Err(Error::TimedOut)
    );
    assert!(run.clock.now_ms() >= NOW + 900_000);
    assert_eq!(fake.count("/api/accounts/deviceauth/token"), 180);
    // Cancelled before the first poll.
    let fake = codex(|_| approved());
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Silent);
    ui.cancel = true;
    assert_eq!(
        run.sign_in(SignIn::CodexDevice, &mut ui),
        Err(Error::Cancelled)
    );
    assert_eq!(fake.count("/api/accounts/deviceauth/token"), 0);
}

#[test]
fn codex_device_malformed_responses() {
    for start in [
        json!({"user_code":"A"}),
        json!({"device_auth_id":"d","user_code":7}),
        json!({"device_auth_id":"d","user_code":"A","interval":-1}),
        json!(["d"]),
    ] {
        let body = start.to_string();
        let fake = Fake::start(move |hit, _| match hit.path.as_str() {
            "/api/accounts/deviceauth/usercode" => (200, body.clone()),
            _ => approved(),
        });
        let run = Run::new(&fake);
        assert_eq!(
            run.sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent)),
            Err(Error::Response),
            "{start}"
        );
        assert_eq!(fake.count("/api/accounts/deviceauth/token"), 0);
    }
    let fake = codex(|_| (200, json!({"authorization_code":"c"}).to_string()));
    let run = Run::new(&fake);
    assert_eq!(
        run.sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent)),
        Err(Error::Response)
    );
    assert_eq!(fake.count("/oauth/token"), 0);
    assert_eq!(run.saved(), json!({}));
}

// ---- Anthropic, browser ----

fn anthropic(reply: impl Fn() -> (u16, String) + Send + Sync + 'static) -> Fake {
    Fake::start(move |hit, _| match hit.path.as_str() {
        "/anthropic/token" => reply(),
        _ => (404, "{}".into()),
    })
}
fn anthropic_tokens() -> (u16, String) {
    (
        200,
        json!({"access_token":format!("{MARK}-a-access"),"refresh_token":format!("{MARK}-a-refresh"),"expires_in":3600})
            .to_string(),
    )
}

#[test]
fn anthropic_browser_success_matches_reference_request() {
    let fake = anthropic(anthropic_tokens);
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Approve);
    run.sign_in(SignIn::Anthropic, &mut ui).unwrap();
    let url = &ui.opened[0];
    assert!(url.starts_with(&format!("{}/anthropic/authorize?", fake.url())));
    assert_eq!(query(url, "code").as_deref(), Some("true"));
    assert_eq!(
        query(url, "client_id").as_deref(),
        Some("9d1c250a-e61b-44d9-88ed-5944d1962f5e")
    );
    assert_eq!(
        query(url, "scope").as_deref(),
        Some(
            "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload"
        )
    );
    assert!(ui.query("redirect_uri").ends_with("/callback"));
    let hit = &fake.hits()[0];
    assert_eq!(hit.header("content-type"), Some("application/json"));
    let body = hit.json();
    assert_eq!(body["grant_type"], "authorization_code");
    assert_eq!(body["code"], format!("{MARK}-code"));
    // The reference sends the verifier as the state.
    assert_eq!(body["state"], body["code_verifier"]);
    assert_eq!(body["state"], ui.query("state"));
    assert_eq!(body["redirect_uri"], ui.query("redirect_uri"));
    assert!(ui.progress.iter().any(|p| p.contains("Exchanging")));
    let record = &run.saved()["anthropic"];
    assert_eq!(
        record,
        &json!({"type":"oauth","access":format!("{MARK}-a-access"),"refresh":format!("{MARK}-a-refresh"),"expires":NOW + 3_600_000 - 300_000})
    );
}

#[test]
fn anthropic_paste_code_hash_state() {
    let fake = anthropic(anthropic_tokens);
    let mut run = Run::new(&fake);
    run.endpoints.callback_wait_ms = 100;
    // The state is not known in advance; a bare code is accepted like the reference.
    let mut ui = Ui::new(Browser::Silent);
    ui.paste = Some(format!("{MARK}-pasted"));
    run.sign_in(SignIn::Anthropic, &mut ui).unwrap();
    assert_eq!(fake.hits()[0].json()["code"], format!("{MARK}-pasted"));
    let mut ui = Ui::new(Browser::Silent);
    ui.paste = Some(format!("{MARK}-pasted#wrong-state"));
    assert_eq!(run.sign_in(SignIn::Anthropic, &mut ui), Err(Error::State));
}

#[test]
fn short_lived_tokens_are_saved_with_a_smaller_margin() {
    let fake = anthropic(|| {
        (
            200,
            json!({"access_token":"a","refresh_token":"r","expires_in":240}).to_string(),
        )
    });
    let run = Run::new(&fake);
    run.sign_in(SignIn::Anthropic, &mut Ui::new(Browser::Approve))
        .unwrap();
    assert_eq!(run.saved()["anthropic"]["expires"], NOW + 120_000);
}

#[test]
fn anthropic_denial_expiry_and_malformed() {
    let fake = anthropic(anthropic_tokens);
    let mut run = Run::new(&fake);
    assert_eq!(
        run.sign_in(SignIn::Anthropic, &mut Ui::new(Browser::Deny)),
        Err(Error::Denied)
    );
    run.endpoints.callback_wait_ms = 100;
    assert_eq!(
        run.sign_in(SignIn::Anthropic, &mut Ui::new(Browser::Silent)),
        Err(Error::TimedOut)
    );
    assert!(fake.hits().is_empty());
    for reply in [
        json!({"access_token":"a","expires_in":60}),
        json!({"access_token":"a","refresh_token":"r","expires_in":true}),
        json!({"access_token":"a b","refresh_token":"r","expires_in":60}),
    ] {
        let body = reply.to_string();
        let fake = anthropic(move || (200, body.clone()));
        let run = Run::new(&fake);
        assert_eq!(
            run.sign_in(SignIn::Anthropic, &mut Ui::new(Browser::Approve)),
            Err(Error::Response),
            "{reply}"
        );
        assert_eq!(run.saved(), json!({}));
    }
}

// ---- GitHub Copilot, device code ----

fn copilot(poll: impl Fn(usize) -> Value + Send + Sync + 'static) -> Fake {
    copilot_with(
        json!({"device_code":format!("{MARK}-device"),"user_code":"WXYZ-1234","verification_uri":"https://github.com/login/device","interval":5,"expires_in":900}),
        poll,
    )
}
fn copilot_with(start: Value, poll: impl Fn(usize) -> Value + Send + Sync + 'static) -> Fake {
    let start = start.to_string();
    Fake::start(move |hit, n| {
        match (hit.method.as_str(), hit.path.as_str()) {
        ("POST", "/login/device/code") => (200, start.clone()),
        ("POST", "/login/oauth/access_token") => (200, poll(n).to_string()),
        ("GET", "/api/copilot_internal/v2/token") => (
            200,
            json!({"token":format!("tid=1;{MARK}-copilot"),"expires_at":1_900_003_600u64}).to_string(),
        ),
        ("POST", p) if p.starts_with("/copilot/models/") => (200, "{}".into()),
        ("GET", "/copilot/models") => (
            200,
            json!({"data":[
                {"id":"m-on","model_picker_enabled":true,"policy":{"state":"enabled"}},
                {"id":"m-off","model_picker_enabled":true,"policy":{"state":"disabled"}},
                {"id":"m-hidden","model_picker_enabled":false},
                {"id":"m-notools","model_picker_enabled":true,"capabilities":{"supports":{"tool_calls":false}}}
            ]})
            .to_string(),
        ),
        _ => (404, "{}".into()),
    }
    })
}
fn github_token() -> Value {
    json!({"access_token":format!("{MARK}-gh")})
}

#[test]
fn copilot_device_success_saves_reference_record() {
    let fake = copilot(|n| {
        if n == 0 {
            json!({"error":"authorization_pending"})
        } else {
            github_token()
        }
    });
    let run = Run::new(&fake);
    let mut ui = Ui::new(Browser::Silent);
    run.sign_in(SignIn::Copilot { enterprise: None }, &mut ui)
        .unwrap();
    assert_eq!(
        ui.codes,
        vec![DeviceCode {
            user_code: "WXYZ-1234".into(),
            verification_uri: "https://github.com/login/device".into(),
            interval_seconds: 5,
            expires_in_seconds: 900,
        }]
    );
    let start = &fake.hits()[0];
    assert_eq!(start.field("client_id").unwrap(), "Iv1.b507a08c87ecfe98");
    assert_eq!(start.field("scope").unwrap(), "read:user");
    let poll = fake
        .hits()
        .into_iter()
        .find(|h| h.path == "/login/oauth/access_token")
        .unwrap();
    assert_eq!(
        poll.field("grant_type").unwrap(),
        "urn:ietf:params:oauth:grant-type:device_code"
    );
    let token = fake
        .hits()
        .into_iter()
        .find(|h| h.path == "/api/copilot_internal/v2/token")
        .unwrap();
    assert_eq!(
        token.header("authorization").unwrap(),
        format!("Bearer {MARK}-gh")
    );
    assert_eq!(token.header("editor-version"), Some("vscode/1.107.0"));
    // Every catalogued Copilot model is enabled once.
    let catalogued = waing_host::models::catalog()
        .into_iter()
        .filter(|m| m.provider == "github-copilot")
        .count();
    assert!(catalogued > 0);
    let enabled = fake
        .hits()
        .iter()
        .filter(|h| h.path.ends_with("/policy"))
        .count();
    assert_eq!(enabled, catalogued);
    assert!(ui.progress.iter().any(|p| p.contains("Enabling models")));
    assert_eq!(run.clock.sleeps(), vec![5_000, 5_000]);
    assert_eq!(
        run.saved()["github-copilot"],
        json!({
            "type":"oauth",
            "refresh":format!("{MARK}-gh"),
            "access":format!("tid=1;{MARK}-copilot"),
            "expires":1_900_003_600_000u64 - 300_000,
            "enterpriseUrl":null,
            "availableModelIds":["m-on"],
        })
    );
}

#[test]
fn copilot_interval_zero_means_five_seconds_and_huge_expiry_is_safe() {
    for start in [
        json!({"interval":0,"expires_in":900}),
        json!({"interval":5,"expires_in":1e300}),
    ] {
        let mut body = json!({"device_code":"d","user_code":"u","verification_uri":"https://github.com/login/device"});
        body.as_object_mut()
            .unwrap()
            .extend(start.as_object().unwrap().clone());
        let fake = copilot_with(body, |n| {
            if n == 0 {
                json!({"access_token":null,"error":"authorization_pending"})
            } else {
                github_token()
            }
        });
        let run = Run::new(&fake);
        run.sign_in(
            SignIn::Copilot { enterprise: None },
            &mut Ui::new(Browser::Silent),
        )
        .unwrap();
        assert_eq!(run.clock.sleeps(), vec![5_000, 5_000], "{start}");
    }
}

#[test]
fn copilot_token_already_expired_is_refused_clearly() {
    let fake = Fake::start(|hit, _| {
        match hit.path.as_str() {
        "/login/device/code" => (
            200,
            json!({"device_code":"d","user_code":"u","verification_uri":"https://github.com/login/device","expires_in":900}).to_string(),
        ),
        "/login/oauth/access_token" => (200, github_token().to_string()),
        "/api/copilot_internal/v2/token" => (
            200,
            json!({"token":"t","expires_at":(NOW / 1000) - 10}).to_string(),
        ),
        _ => (200, json!({"data":[]}).to_string()),
    }
    });
    let run = Run::new(&fake);
    assert_eq!(
        run.sign_in(
            SignIn::Copilot { enterprise: None },
            &mut Ui::new(Browser::Silent)
        ),
        Err(Error::Response)
    );
}

#[test]
fn copilot_slow_down_uses_server_interval_or_adds_five() {
    let fake = copilot(|n| match n {
        0 => json!({"error":"slow_down","interval":12}),
        1 => json!({"error":"slow_down"}),
        _ => github_token(),
    });
    let run = Run::new(&fake);
    run.sign_in(
        SignIn::Copilot { enterprise: None },
        &mut Ui::new(Browser::Silent),
    )
    .unwrap();
    assert_eq!(run.clock.sleeps(), vec![5_000, 12_000, 17_000]);
}

#[test]
fn copilot_denial_expiry_and_timeout() {
    for (poll, expected) in [
        (
            json!({"error":"access_denied","error_description":format!("{MARK}-echo")}),
            Error::Denied,
        ),
        (json!({"error":"expired_token"}), Error::TimedOut),
        (json!({"error":"unsupported_grant_type"}), Error::Rejected),
        (json!({"nothing":1}), Error::Response),
    ] {
        let fake = copilot(move |_| poll.clone());
        let run = Run::new(&fake);
        let err = run
            .sign_in(
                SignIn::Copilot { enterprise: None },
                &mut Ui::new(Browser::Silent),
            )
            .unwrap_err();
        assert_eq!(err, expected);
        assert!(!shown(&err).contains(MARK));
        assert_eq!(run.saved(), json!({}));
    }
    let fake = copilot(|_| json!({"error":"authorization_pending"}));
    let run = Run::new(&fake);
    assert_eq!(
        run.sign_in(
            SignIn::Copilot { enterprise: None },
            &mut Ui::new(Browser::Silent)
        ),
        Err(Error::TimedOut)
    );
    assert_eq!(run.clock.now_ms(), NOW + 900_000);
}

#[test]
fn copilot_malformed_device_response_and_enterprise_domain() {
    for start in [
        json!({"device_code":"d","user_code":"u","verification_uri":"javascript:alert(1)","expires_in":900}),
        json!({"device_code":"d","user_code":"u","verification_uri":"https://github.com/login/device"}),
        json!({"device_code":"d","user_code":"u","verification_uri":"https://github.com/login/device","interval":"5","expires_in":900}),
        // Python refuses an explicit null interval.
        json!({"device_code":"d","user_code":"u","verification_uri":"https://github.com/login/device","interval":null,"expires_in":900}),
    ] {
        let body = start.to_string();
        let fake = Fake::start(move |_, _| (200, body.clone()));
        let run = Run::new(&fake);
        assert_eq!(
            run.sign_in(
                SignIn::Copilot { enterprise: None },
                &mut Ui::new(Browser::Silent)
            ),
            Err(Error::Response),
            "{start}"
        );
        assert_eq!(fake.hits().len(), 1);
    }
    let fake = copilot(|_| github_token());
    let run = Run::new(&fake);
    assert_eq!(
        run.sign_in(
            SignIn::Copilot {
                enterprise: Some("bad domain")
            },
            &mut Ui::new(Browser::Silent)
        ),
        Err(Error::Malformed)
    );
    assert!(fake.hits().is_empty());
    run.sign_in(
        SignIn::Copilot {
            enterprise: Some(" https://Company.GHE.com/path "),
        },
        &mut Ui::new(Browser::Silent),
    )
    .unwrap();
    assert_eq!(
        run.saved()["github-copilot"]["enterpriseUrl"],
        "company.ghe.com"
    );
}

// ---- The network boundary ----

#[test]
fn real_provider_hosts_are_never_reached() {
    let home = tempfile::tempdir().unwrap();
    let http = Loopback::default();
    let clock = FakeClock::new();
    let live = Endpoints {
        callback_wait_ms: 100,
        codex_callback_port: 0,
        anthropic_callback_port: 0,
        ..Endpoints::default()
    };
    let net = Net {
        http: &http,
        clock: &clock,
        endpoints: &live,
    };
    let store = Store::new(home.path());
    let mut ui = Ui::new(Browser::Silent);
    ui.paste = Some(format!("{MARK}-code"));
    for method in [
        SignIn::CodexBrowser,
        SignIn::CodexDevice,
        SignIn::Anthropic,
        SignIn::Copilot { enterprise: None },
    ] {
        assert_eq!(store.sign_in(method, &net, &mut ui), Err(Error::Transport));
    }
    assert!(http.sent.lock().unwrap().is_empty());
    assert_eq!(
        *http.refused.lock().unwrap(),
        vec![
            "https://auth.openai.com/oauth/token".to_owned(),
            "https://auth.openai.com/api/accounts/deviceauth/usercode".into(),
            "https://platform.claude.com/v1/oauth/token".into(),
            "https://github.com/login/device/code".into(),
        ]
    );
    assert_eq!(saved(home.path()), json!({}));
}

#[test]
fn the_app_signs_in_then_obtains_the_credential() {
    let fake = codex(|_| approved());
    let run = Run::new(&fake);
    run.sign_in(SignIn::CodexDevice, &mut Ui::new(Browser::Silent))
        .unwrap();
    let net = Net {
        http: &run.http,
        clock: &run.clock,
        endpoints: &run.endpoints,
    };
    let got = Store::new(run.home.path())
        .credential(
            Request {
                provider: "openai-codex",
                ..Request::default()
            },
            &net,
        )
        .unwrap();
    assert_eq!(got.source(), Source::OAuth);
    assert!(got.secret().unwrap().expose() == codex_jwt(Some("acct-1"), "access"));
    assert!(!format!("{got:?}").contains(MARK));
}
