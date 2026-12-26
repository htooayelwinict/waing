//! Renewing an expired sign-in through the HTTP transport.
use crate::credentials_support::*;
use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
};
use waing_host::credentials::*;

pub fn auth_path(home: &Path) -> PathBuf {
    home.join(".waing/agent/auth.json")
}
pub fn seed(home: &Path, data: &Value) {
    let p = auth_path(home);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, serde_json::to_vec_pretty(data).unwrap()).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
}
fn codex_record(expires: u64) -> Value {
    json!({"type":"oauth","access":codex_jwt(Some("acct-1"),"old"),"refresh":format!("{MARK}-renew-1"),"expires":expires,"accountId":"acct-1"})
}
fn codex_tokens(refresh: &str) -> String {
    json!({"access_token":codex_jwt(Some("acct-1"),"fresh"),"refresh_token":refresh,"expires_in":3600}).to_string()
}
fn request(provider: &str) -> Request<'_> {
    Request {
        provider,
        ..Request::default()
    }
}
fn get(home: &Path, fake: &Fake, provider: &str) -> Result<Resolved, Error> {
    get_with(home, &fake.endpoints(), provider)
}
fn get_with(home: &Path, endpoints: &Endpoints, provider: &str) -> Result<Resolved, Error> {
    let (http, clock) = (Loopback::default(), FakeClock::new());
    let net = Net {
        http: &http,
        clock: &clock,
        endpoints,
    };
    let result = Store::new(home).credential(request(provider), &net);
    if let Err(e) = &result {
        shown(e);
    }
    result
}

#[test]
fn expired_codex_refreshes_once_and_persists() {
    let fake = Fake::start(|_, _| (200, codex_tokens(&format!("{MARK}-renew-2"))));
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), &json!({"openai-codex": codex_record(NOW)}));
    for _ in 0..3 {
        let got = get(home.path(), &fake, "openai-codex").unwrap();
        assert_eq!(got.source(), Source::OAuth);
        assert!(got.secret().unwrap().expose() == codex_jwt(Some("acct-1"), "fresh"));
    }
    assert_eq!(fake.count("/oauth/token"), 1);
    let hit = &fake.hits()[0];
    assert_eq!(hit.field("grant_type").unwrap(), "refresh_token");
    assert_eq!(
        hit.field("refresh_token").unwrap(),
        format!("{MARK}-renew-1")
    );
    assert_eq!(
        hit.field("client_id").unwrap(),
        "app_EMoamEEZ73f0CkXaXp7hrann"
    );
    let saved: Value = serde_json::from_slice(&fs::read(auth_path(home.path())).unwrap()).unwrap();
    assert_eq!(
        saved["openai-codex"],
        json!({"type":"oauth","access":codex_jwt(Some("acct-1"),"fresh"),"refresh":format!("{MARK}-renew-2"),"expires":NOW + 3_600_000,"accountId":"acct-1"})
    );
}

#[test]
fn expired_anthropic_and_copilot_refresh_like_the_reference() {
    let fake = Fake::start(|hit, _| {
        match hit.path.as_str() {
        "/anthropic/token" => (
            200,
            json!({"access_token":format!("{MARK}-a2"),"refresh_token":format!("{MARK}-ar2"),"expires_in":3600}).to_string(),
        ),
        "/api/copilot_internal/v2/token" => (
            200,
            json!({"token":format!("{MARK}-c2"),"expires_at":1_900_003_600u64}).to_string(),
        ),
        "/copilot/models" => (
            200,
            json!({"data":[{"id":"m-on","model_picker_enabled":true}]}).to_string(),
        ),
        _ => (404, "{}".into()),
    }
    });
    let home = tempfile::tempdir().unwrap();
    seed(
        home.path(),
        &json!({
            "anthropic":{"type":"oauth","access":"old","refresh":format!("{MARK}-ar1"),"expires":1},
            "github-copilot":{"type":"oauth","access":"old","refresh":format!("{MARK}-gh"),"expires":1,"enterpriseUrl":"company.ghe.com"},
        }),
    );
    let a = get(home.path(), &fake, "anthropic").unwrap();
    assert!(a.secret().unwrap().expose() == format!("{MARK}-a2"));
    let body = fake.hits()[0].json();
    assert_eq!(
        body,
        json!({"grant_type":"refresh_token","client_id":"9d1c250a-e61b-44d9-88ed-5944d1962f5e","refresh_token":format!("{MARK}-ar1")})
    );
    let c = get(home.path(), &fake, "github-copilot").unwrap();
    assert!(c.secret().unwrap().expose() == format!("{MARK}-c2"));
    let token = fake
        .hits()
        .into_iter()
        .find(|h| h.path == "/api/copilot_internal/v2/token")
        .unwrap();
    assert_eq!(token.method, "GET");
    assert_eq!(
        token.header("authorization").unwrap(),
        format!("Bearer {MARK}-gh")
    );
    let saved: Value = serde_json::from_slice(&fs::read(auth_path(home.path())).unwrap()).unwrap();
    assert_eq!(
        saved["github-copilot"],
        json!({"type":"oauth","refresh":format!("{MARK}-gh"),"access":format!("{MARK}-c2"),"expires":1_900_003_300_000u64,"enterpriseUrl":"company.ghe.com","availableModelIds":["m-on"]})
    );
    assert_eq!(saved["anthropic"]["expires"], NOW + 3_600_000 - 300_000);
}

#[test]
fn failed_refresh_keeps_the_saved_credential_and_says_so() {
    let home = tempfile::tempdir().unwrap();
    let original = json!({"openai-codex": codex_record(NOW)});
    for reply in [
        (400, json!({"error":"invalid_grant","error_description":format!("{MARK}-echo")}).to_string()),
        (200, "not json".to_owned()),
        (200, json!({"access_token":codex_jwt(Some("other"),"x"),"refresh_token":"r","expires_in":60}).to_string()),
    ] {
        seed(home.path(), &original);
        let before = fs::read(auth_path(home.path())).unwrap();
        let fake = Fake::start(move |_, _| reply.clone());
        let err = get(home.path(), &fake, "openai-codex").unwrap_err();
        assert!(matches!(err, Error::Refresh | Error::Account), "{err:?}");
        let text = shown(&err);
        assert!(!text.contains(MARK));
        assert_eq!(fs::read(auth_path(home.path())).unwrap(), before);
    }
    let fake = Fake::start(|_, _| (400, "{}".into()));
    let err = get(home.path(), &fake, "openai-codex").unwrap_err();
    assert_eq!(err, Error::Refresh);
    let text = shown(&err);
    assert!(
        text.contains("sign in again") && text.contains("kept"),
        "{text}"
    );
}

#[test]
fn an_unreadable_enterprise_host_never_falls_back_to_github_com() {
    let fake = Fake::start(|_, _| (500, "{}".into()));
    let home = tempfile::tempdir().unwrap();
    for enterprise in [json!("ghe_corp.example"), json!(7), json!({"host":"x"})] {
        seed(
            home.path(),
            &json!({"github-copilot":{"type":"oauth","access":"old","refresh":format!("{MARK}-ghe"),"expires":1,"enterpriseUrl":enterprise}}),
        );
        let mut endpoints = fake.endpoints();
        endpoints.github_api = None;
        let (http, clock) = (Loopback::default(), FakeClock::new());
        let net = Net {
            http: &http,
            clock: &clock,
            endpoints: &endpoints,
        };
        let err = Store::new(home.path())
            .credential(request("github-copilot"), &net)
            .unwrap_err();
        shown(&err);
        assert_eq!(err, Error::Refresh);
        assert!(http.refused.lock().unwrap().is_empty());
        assert!(http.sent.lock().unwrap().is_empty());
    }
}

#[test]
fn a_busy_provider_is_reported_as_unreachable_not_as_sign_in_again() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), &json!({"openai-codex": codex_record(NOW)}));
    let before = fs::read(auth_path(home.path())).unwrap();
    for status in [429, 503] {
        let fake = Fake::start(move |_, _| (status, "{}".into()));
        assert_eq!(
            get(home.path(), &fake, "openai-codex").unwrap_err(),
            Error::Transport
        );
        assert_eq!(fs::read(auth_path(home.path())).unwrap(), before);
    }
}

#[test]
fn unreachable_provider_reports_transport_and_keeps_credential() {
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), &json!({"openai-codex": codex_record(NOW)}));
    let before = fs::read(auth_path(home.path())).unwrap();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = closed.local_addr().unwrap().port();
    drop(closed);
    let endpoints = Endpoints {
        openai_auth: format!("http://127.0.0.1:{port}"),
        ..Endpoints::default()
    };
    let err = get_with(home.path(), &endpoints, "openai-codex").unwrap_err();
    assert_eq!(err, Error::Transport);
    assert!(shown(&err).contains("could not be reached"));
    assert_eq!(fs::read(auth_path(home.path())).unwrap(), before);
}

// Two processes refresh at once. The fake rotates the refresh token and revokes
// the old one, so a second refresh with the old token would fail; a stale
// writer would save the revoked token over the fresh one.
#[test]
fn two_processes_refresh_once_and_keep_the_rotated_token() {
    let used = std::sync::Arc::new(AtomicBool::new(false));
    let flag = used.clone();
    let fake = Fake::start(move |hit, _| {
        if hit.field("refresh_token").as_deref() == Some(&format!("{MARK}-renew-1"))
            && !flag.swap(true, Ordering::SeqCst)
        {
            std::thread::sleep(std::time::Duration::from_millis(300));
            (200, codex_tokens(&format!("{MARK}-renew-2")))
        } else {
            (400, json!({"error":"invalid_grant"}).to_string())
        }
    });
    let home = tempfile::tempdir().unwrap();
    seed(home.path(), &json!({"openai-codex": codex_record(1)}));
    let go = home.path().join("go");
    let children: Vec<_> = (0..2)
        .map(|_| {
            Command::new(std::env::current_exe().unwrap())
                .args([
                    "refresh::child_refresh",
                    "--exact",
                    "--ignored",
                    "--nocapture",
                    "--test-threads=1",
                ])
                .env("CRED_CHILD_HOME", home.path())
                .env("CRED_CHILD_FAKE", fake.url())
                .env("CRED_CHILD_GO", &go)
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()
                .unwrap()
        })
        .collect();
    std::thread::sleep(std::time::Duration::from_millis(200));
    fs::write(&go, "").unwrap();
    for child in children {
        let out = child.wait_with_output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success());
        assert!(text.contains("child-result fresh=true"), "child failed");
    }
    assert_eq!(fake.count("/oauth/token"), 1);
    let saved: Value = serde_json::from_slice(&fs::read(auth_path(home.path())).unwrap()).unwrap();
    assert_eq!(saved["openai-codex"]["refresh"], format!("{MARK}-renew-2"));
}

/// Helper process for the test above.
#[test]
#[ignore = "helper process"]
fn child_refresh() {
    let Ok(home) = std::env::var("CRED_CHILD_HOME") else {
        return;
    };
    let go = PathBuf::from(std::env::var("CRED_CHILD_GO").unwrap());
    while !go.exists() {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    let endpoints = Endpoints {
        openai_auth: std::env::var("CRED_CHILD_FAKE").unwrap(),
        ..Endpoints::default()
    };
    let http = Loopback::default();
    let net = Net {
        http: &http,
        clock: &SystemClock,
        endpoints: &endpoints,
    };
    match Store::new(Path::new(&home)).credential(request("openai-codex"), &net) {
        Ok(got) => println!(
            "child-result fresh={}",
            got.secret().unwrap().expose() == codex_jwt(Some("acct-1"), "fresh")
        ),
        Err(e) => println!("child-result error={e:?}"),
    }
}
