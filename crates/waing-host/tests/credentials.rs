use serde_json::{Value, json};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
};
use waing_host::credentials::*;

fn path(home: &Path) -> PathBuf {
    home.join(".waing/agent/auth.json")
}
fn seed(home: &Path, data: &str) {
    let p = path(home);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, data).unwrap();
    fs::set_permissions(p, fs::Permissions::from_mode(0o600)).unwrap();
}
fn read(home: &Path) -> Value {
    serde_json::from_slice(&fs::read(path(home)).unwrap()).unwrap()
}
// WP9-1: removing one provider leaves the others in the order they were saved.
#[test]
fn logout_keeps_the_other_providers_in_their_order() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::new(dir.path());
    for name in ["one", "two", "three"] {
        store.set_key(name, "fixture").unwrap();
    }
    store.logout("one").unwrap();
    let left = read(dir.path());
    let names: Vec<_> = left.as_object().unwrap().keys().collect();
    assert_eq!(names, ["two", "three"]);
}
#[test]
fn atomic_provider_updates_and_logout() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::new(home);
    store.set_key("one", "fixture-one").unwrap();
    assert_eq!(fs::metadata(path(home)).unwrap().mode() & 0o777, 0o600);
    let before = read(home);
    store.set_key("two", "fixture-two").unwrap();
    assert!(read(home)["two"]["type"] == "api_key");
    store.logout("two").unwrap();
    assert!(read(home) == before);
    store.logout("one").unwrap();
    assert!(read(home) == json!({}));
}
#[test]
fn malformed_storage_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    for raw in [
        "{malformed",
        "[]",
        "null",
        r#"{"one":null}"#,
        r#"{"one":{},"one":{}}"#,
    ] {
        seed(home, raw);
        let store = Store::new(home);
        assert_eq!(store.set_key("two", "fixture"), Err(Error::Malformed));
        assert_eq!(store.logout("one"), Err(Error::Malformed));
        assert!(fs::read_to_string(path(home)).unwrap() == raw);
    }
}
#[test]
fn private_regular_files_only() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::new(home);
    seed(home, "{}");
    let p = path(home);
    fs::set_permissions(&p, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(store.set_key("one", "fixture").is_err());
    fs::set_permissions(&p, fs::Permissions::from_mode(0o600)).unwrap();
    let other = home.join("other");
    fs::hard_link(&p, &other).unwrap();
    assert!(store.set_key("one", "fixture").is_err());
    fs::remove_file(&p).unwrap();
    symlink(&other, &p).unwrap();
    assert!(store.set_key("one", "fixture").is_err());
    assert!(fs::read_to_string(other).unwrap() == "{}");
}
fn openai(store: &Store, runtime: Option<&str>, env: Option<&str>) -> Result<Resolved, Error> {
    store.openai(runtime, env)
}
#[test]
fn openai_precedence_and_redaction() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    assert_eq!(openai(&s, None, None).unwrap_err(), Error::Missing);
    let known = "synthetic-marker";
    let env = openai(&s, None, Some(known)).unwrap();
    assert_eq!(env.source(), Source::Environment);
    assert!(env.secret().unwrap().expose() == known);
    assert!(!format!("{env:?} {:?}", env.secret()).contains(known));
    s.set_key("openai", "stored").unwrap();
    assert_eq!(
        openai(&s, None, Some(known)).unwrap().source(),
        Source::Stored
    );
    assert_eq!(
        openai(&s, Some(known), Some("fallback")).unwrap().source(),
        Source::Runtime
    );
    s.logout("openai").unwrap();
    assert_eq!(openai(&s, None, None).unwrap_err(), Error::Missing);
    assert!(openai(&s, Some("bad\r\nvalue"), None).is_err());
    assert!(openai(&s, None, Some("  ")).is_err());
}
#[test]
fn unsupported_record_blocks_fallback() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    seed(
        d.path(),
        r#"{"openai":{"type":"oauth","access":"fixture"}}"#,
    );
    assert_eq!(
        s.openai(None, Some("fixture")).unwrap_err(),
        Error::Unsupported
    );
    assert_eq!(
        s.openai(Some("runtime"), None).unwrap().source(),
        Source::Runtime
    );
}
use std::sync::{
    Barrier,
    atomic::{AtomicUsize, Ordering},
};
const NOW: u64 = 1_900_000_000_000;
fn oauth() -> Request<'static> {
    Request {
        provider: "openai-codex",
        account: Some("acct"),
        scopes: &["read"],
        ..Request::default()
    }
}
fn oauth_record(exp: u64) -> Value {
    json!({"type":"oauth","access":"old","refresh":"renew","accountId":"acct","scope":"read write","expires":exp})
}
fn oauth_seed(home: &Path, exp: u64) {
    seed(home, &json!({"openai-codex":oauth_record(exp)}).to_string())
}
fn refreshed() -> Value {
    let mut new = oauth_record(NOW + 1000);
    new["access"] = json!("new");
    new
}
#[test]
fn once_at_expiry_across_independent_stores() {
    let d = tempfile::tempdir().unwrap();
    let home = d.path();
    oauth_seed(home, NOW / 1000);
    let calls = AtomicUsize::new(0);
    let gate = Barrier::new(6);
    std::thread::scope(|t| {
        for _ in 0..6 {
            t.spawn(|| {
                let store = Store::new(home);
                gate.wait();
                let result = store
                    .resolve(
                        oauth(),
                        || NOW,
                        |old| {
                            assert!(old["refresh"] == "renew");
                            calls.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(std::time::Duration::from_millis(10));
                            Ok(refreshed())
                        },
                    )
                    .unwrap();
                assert_eq!(result.source(), Source::OAuth);
                assert!(result.secret().unwrap().expose() == "new");
            });
        }
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(read(home)["openai-codex"] == refreshed());
    Store::new(home).logout("openai-codex").unwrap();
    assert_eq!(
        Store::new(home)
            .resolve(oauth(), || NOW, |_| panic!())
            .unwrap_err(),
        Error::Missing
    );
}
#[test]
fn expired_offline_and_mismatched_identity_never_refresh() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    oauth_seed(d.path(), NOW);
    let before = read(d.path());
    for (request, error) in [
        (
            Request {
                offline: true,
                ..oauth()
            },
            Error::Expired,
        ),
        (
            Request {
                account: Some("different"),
                ..oauth()
            },
            Error::Account,
        ),
        (
            Request {
                scopes: &["read", "missing"],
                ..oauth()
            },
            Error::Scope,
        ),
    ] {
        assert_eq!(s.resolve(request, || NOW, |_| panic!()).unwrap_err(), error);
    }
    assert!(read(d.path()) == before);
}
#[test]
fn refresh_cannot_change_identity_or_commit_expired_data() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    oauth_seed(d.path(), NOW);
    let before = read(d.path());
    for (field, bad, expected) in [
        ("accountId", json!("other"), Error::Account),
        ("scope", json!("write"), Error::Scope),
        ("expires", json!(NOW), Error::Expired),
        ("access", json!(""), Error::Malformed),
    ] {
        let mut new = refreshed();
        new[field] = bad;
        assert_eq!(
            s.resolve(oauth(), || NOW, |_| Ok(new)).unwrap_err(),
            expected
        );
        assert!(read(d.path()) == before);
    }
    assert_eq!(
        s.resolve(oauth(), || NOW, |_| Err(RefreshFailed))
            .unwrap_err(),
        Error::Refresh
    );
    assert!(read(d.path()) == before);
}
#[test]
fn provider_environment_order_and_ambient_requirements() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let resolve = |provider: &'static str, env: &[(&str, &str)], adc: bool| {
        let req = Request {
            provider,
            env,
            adc_exists: adc,
            ..Request::default()
        };
        s.resolve(req, || NOW, |_| panic!())
    };
    let env = [
        ("ANTHROPIC_API_KEY", "second"),
        ("ANTHROPIC_OAUTH_TOKEN", "first"),
    ];
    assert!(
        resolve("anthropic", &env, false)
            .unwrap()
            .secret()
            .unwrap()
            .expose()
            == "first"
    );
    assert_eq!(
        resolve(
            "github-copilot",
            &[("COPILOT_GITHUB_TOKEN", "fixture")],
            false
        )
        .unwrap()
        .source(),
        Source::Environment
    );
    for names in [
        &["AWS_PROFILE"][..],
        &["AWS_BEARER_TOKEN_BEDROCK"],
        &["AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY"],
        &["AWS_CONTAINER_CREDENTIALS_RELATIVE_URI"],
        &["AWS_CONTAINER_CREDENTIALS_FULL_URI"],
        &["AWS_WEB_IDENTITY_TOKEN_FILE"],
    ] {
        let env = names.iter().map(|k| (*k, "fixture")).collect::<Vec<_>>();
        let r = resolve("amazon-bedrock", &env, false).unwrap();
        assert_eq!(r.source(), Source::Ambient);
        assert!(r.secret().is_none());
    }
    assert_eq!(
        resolve("amazon-bedrock", &[("AWS_ACCESS_KEY_ID", "one")], false).unwrap_err(),
        Error::Missing
    );
    let g = [
        ("GCLOUD_PROJECT", "project"),
        ("GOOGLE_CLOUD_LOCATION", "loc"),
    ];
    assert_eq!(
        resolve("google-vertex", &g, false).unwrap_err(),
        Error::Missing
    );
    assert_eq!(
        resolve("google-vertex", &g, true).unwrap().source(),
        Source::Ambient
    );
    assert_eq!(
        resolve(
            "google-vertex",
            &[("GOOGLE_CLOUD_API_KEY", "fixture")],
            false
        )
        .unwrap()
        .source(),
        Source::Environment
    );
}
#[test]
fn configured_environment_optional_and_cloudflare() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let custom = Request {
        provider: "custom",
        key_names: &["CUSTOM_KEY"],
        env: &[("CUSTOM_KEY", "fixture")],
        ..Request::default()
    };
    assert_eq!(
        s.resolve(custom, || NOW, |_| panic!()).unwrap().source(),
        Source::Environment
    );
    let optional = Request {
        provider: "local",
        keyless_endpoint: true,
        ..Request::default()
    };
    assert_eq!(
        s.resolve(optional, || NOW, |_| panic!()).unwrap().source(),
        Source::Keyless
    );
    let req = Request {
        provider: "cloudflare-ai-gateway",
        env: &[
            ("CLOUDFLARE_API_KEY", "fixture"),
            ("CLOUDFLARE_ACCOUNT_ID", "acct"),
        ],
        ..Request::default()
    };
    assert_eq!(
        s.resolve(req, || NOW, |_| panic!()).unwrap_err(),
        Error::Missing
    );
    assert_eq!(
        s.resolve(
            Request {
                provider: "cloudflare-workers-ai",
                ..req
            },
            || NOW,
            |_| panic!()
        )
        .unwrap()
        .source(),
        Source::Environment
    );
    seed(
        d.path(),
        r#"{"cloudflare-ai-gateway":{"type":"api_key","key":"fixture","env":{"CLOUDFLARE_GATEWAY_ID":"gate"}}}"#,
    );
    assert_eq!(
        s.resolve(req, || NOW, |_| panic!()).unwrap().source(),
        Source::Stored
    );
}
#[test]
fn cannot_bypass_account_or_scope_with_an_unbound_key() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    for request in [
        Request {
            provider: "anthropic",
            runtime: Some("fixture"),
            account: Some("acct"),
            ..Request::default()
        },
        Request {
            provider: "anthropic",
            runtime: Some("fixture"),
            scopes: &["read"],
            ..Request::default()
        },
    ] {
        assert!(matches!(
            s.resolve(request, || NOW, |_| panic!()),
            Err(Error::Scope | Error::Account)
        ));
    }
}
#[test]
fn oauth_sources_and_expiry_alias() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    for provider in ["anthropic", "openai-codex", "github-copilot"] {
        let mut record = oauth_record(1);
        record.as_object_mut().unwrap().remove("expires");
        record["expires_at"] = json!((NOW / 1000 + 1).to_string());
        seed(d.path(), &json!({(provider):record}).to_string());
        let r = s
            .resolve(
                Request {
                    provider,
                    offline: true,
                    ..oauth()
                },
                || NOW,
                |_| panic!(),
            )
            .unwrap();
        assert_eq!(r.source(), Source::OAuth);
        assert!(r.secret().unwrap().expose() == "old");
    }
}
#[test]
fn path_and_lock_symlinks_are_never_followed() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let other = tempfile::tempdir().unwrap();
    let base = d.path().join(".waing");
    symlink(other.path(), &base).unwrap();
    assert_eq!(s.set_key("one", "fixture"), Err(Error::Storage));
    assert_eq!(fs::read_dir(other.path()).unwrap().count(), 0);
    fs::remove_file(base).unwrap();
    seed(d.path(), "{}");
    let target = other.path().join("other");
    fs::write(&target, "{}").unwrap();
    symlink(&target, path(d.path()).with_extension("json.lock")).unwrap();
    assert_eq!(s.set_key("one", "fixture"), Err(Error::Storage));
}
#[test]
fn malformed_expiry_fails_closed_without_fallback() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let mut record = oauth_record(NOW);
    record["expires"] = json!("invalid");
    seed(d.path(), &json!({"openai-codex":record}).to_string());
    assert_eq!(
        s.resolve(oauth(), || NOW, |_| panic!()).unwrap_err(),
        Error::Malformed
    );
}
#[test]
fn refreshed_account_must_match_even_without_caller_pin() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    oauth_seed(d.path(), NOW);
    let mut new = refreshed();
    new["accountId"] = json!("other");
    assert_eq!(
        s.resolve(
            Request {
                account: None,
                ..oauth()
            },
            || NOW,
            |_| Ok(new)
        )
        .unwrap_err(),
        Error::Account
    );
}
#[test]
fn duplicate_nested_fields_and_unsafe_key_writes_are_rejected() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    seed(
        d.path(),
        r#"{"openai":{"type":"api_key","key":"fixture","key":"other"}}"#,
    );
    assert_eq!(s.openai(None, None).unwrap_err(), Error::Malformed);
    assert_eq!(s.logout("openai"), Err(Error::Malformed));
    seed(d.path(), "{}");
    for key in ["", "  ", "two\nlines", "tab\there"] {
        assert_eq!(s.set_key("one", key), Err(Error::Malformed));
    }
    assert!(read(d.path()) == json!({}));
}
#[test]
fn refresh_without_type_is_normalized_and_account_must_be_present() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    oauth_seed(d.path(), NOW);
    let mut new = refreshed();
    new.as_object_mut().unwrap().remove("type");
    let r = s.resolve(oauth(), || NOW, |_| Ok(new)).unwrap();
    assert_eq!(r.source(), Source::OAuth);
    assert!(read(d.path())["openai-codex"] == refreshed());
    let mut no_account = refreshed();
    no_account.as_object_mut().unwrap().remove("accountId");
    seed(d.path(), &json!({"openai-codex":no_account}).to_string());
    assert_eq!(
        s.resolve(oauth(), || NOW, |_| panic!()).unwrap_err(),
        Error::Account
    );
}

#[test]
fn rotation_keeps_stored_cloudflare_settings() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    seed(
        d.path(),
        r#"{"cloudflare-ai-gateway":{"type":"api_key","key":"fixture","env":{"CLOUDFLARE_GATEWAY_ID":"gw","CLOUDFLARE_ACCOUNT_ID":"id"}}}"#,
    );
    let req = Request {
        provider: "cloudflare-ai-gateway",
        ..Request::default()
    };
    s.set_key(req.provider, "replacement").unwrap();
    let resolved = s.resolve(req, || NOW, |_| panic!()).unwrap();
    assert!(resolved.secret().unwrap().expose() == "replacement");
}
#[test]
fn nested_duplicate_fields_are_rejected() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    let raw = r#"{"cloudflare-workers-ai":{"type":"api_key","key":"fixture","env":{"CLOUDFLARE_ACCOUNT_ID":"a","CLOUDFLARE_ACCOUNT_ID":"b"}}}"#;
    seed(d.path(), raw);
    assert_eq!(s.set_key("other", "key"), Err(Error::Malformed));
    assert!(fs::read_to_string(path(d.path())).unwrap() == raw);
}
#[test]
fn refresh_cannot_poison_unrelated_credentials() {
    let d = tempfile::tempdir().unwrap();
    let s = Store::new(d.path());
    oauth_seed(d.path(), NOW);
    s.set_key("openai", "other").unwrap();
    let before = read(d.path());
    let mut new = refreshed();
    new[""] = json!("invalid");
    assert_eq!(
        s.resolve(oauth(), || NOW, |_| Ok(new)).unwrap_err(),
        Error::Malformed
    );
    assert!(before == read(d.path()));
    assert!(s.openai(None, None).is_ok());
}
