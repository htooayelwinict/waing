//! WP-CFG 25.02. These expectations were captured with Python's SettingsManager,
//! resolve_project_trust and waing.app._resolve_session_retry_settings.
use serde_json::{Value, json};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};

/// The retry event is produced only after the driver actually retries a
/// request. Refuse the first call and complete the second on loopback.
fn retry_event(home: &Path, agent: Option<&str>) -> (u64, u64) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = server.local_addr().unwrap();
    let worker = std::thread::spawn(move || {
        for attempt in 0..2 {
            let (mut socket, _) = server.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&socket);
            let mut length = None;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    return attempt;
                }
                if line == "\r\n" {
                    break;
                }
                if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(n.trim().parse::<usize>().unwrap());
                }
            }
            reader.read_exact(&mut vec![0; length.unwrap()]).unwrap();
            if attempt == 0 {
                socket.write_all(b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            } else {
                let body =
                    json!({"choices":[{"delta":{"content":"recovered"},"finish_reason":"stop"}]});
                write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {body}\n\n").unwrap();
            }
        }
        2
    });
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_waing"));
    cmd.env_clear()
        .env("HOME", home)
        .env("PATH", "")
        .env("WAING_TEST_LOOPBACK_PORT", address.port().to_string())
        .current_dir(home)
        .args([
            "--provider",
            "groq-loopback",
            "--model",
            "llama-3.1-8b-instant",
            "--approve",
            "--tools",
            "read",
            "--session",
            "chat.jsonl",
            "--mode",
            "rpc",
        ]);
    if let Some(agent) = agent {
        cmd.env("WAING_CODING_AGENT_DIR", agent);
    }
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let prompt = json!({"id":1,"method":"prompt","params":{"text":"hello"}});
    writeln!(child.stdin.take().unwrap(), "{prompt}").unwrap();
    let output = child.wait_with_output().unwrap();
    // Release a pending accept if startup or the first attempt failed.
    drop(TcpStream::connect(address));
    assert_eq!(worker.join().unwrap(), 2);
    assert!(output.status.success());
    let lines = String::from_utf8(output.stdout).unwrap();
    assert!(lines.contains("recovered"));
    let start = lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["event"].clone())
        .find(|event| event["type"] == "auto_retry_start")
        .unwrap();
    (
        start["maxAttempts"].as_u64().unwrap(),
        start["delayMs"].as_u64().unwrap(),
    )
}

#[test]
fn clean_profile_retries_like_python() {
    let home = tempfile::tempdir().unwrap();
    assert_eq!(retry_event(home.path(), None), (3, 2000));
}

#[test]
fn old_profile_uses_numeric_strings_and_project_delay_like_python() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join("old/agent");
    let project = home.path().join(".waing");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir(&project).unwrap();
    let global = r#"{"queueMode":"all","websockets":false,"defaultProjectTrust":"always","retry":{"maxRetries":"2","baseDelayMs":22,"maxDelayMs":900}}"#;
    fs::write(agent.join("settings.json"), global).unwrap();
    fs::write(
        project.join("settings.json"),
        r#"{"retry":{"baseDelayMs":"7"}}"#,
    )
    .unwrap();
    assert_eq!(retry_event(home.path(), Some("~/old/agent")), (2, 7));
    assert_eq!(
        fs::read_to_string(agent.join("settings.json")).unwrap(),
        global
    );
}

#[test]
fn python_decimal_digits_and_separators_set_the_retry_budget() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("settings.json"),
        r#"{"retry":{"maxRetries":"２","baseDelayMs":"1_000"}}"#,
    )
    .unwrap();
    assert_eq!(retry_event(home.path(), None), (2, 1000));
}

#[test]
fn an_empty_folder_does_not_need_a_readable_trust_store() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    fs::create_dir_all(&agent).unwrap();
    let repo = home.path().join("empty");
    fs::create_dir(&repo).unwrap();
    fs::write(agent.join("trust.json"), r#"{"bad":1}"#).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", home.path())
        .current_dir(repo)
        .args(["--offline", "--tools", "echo", "--no-session", "hello"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("hello"));
}

/// A malformed project setting is diagnosed only if the loader read it.
/// Offline mode lets us test the persisted decision without --approve.
#[test]
fn default_project_trust_applies_only_when_no_saved_decision_exists() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let agent = root.join(".waing/agent");
    let cwd = root.join("repo");
    fs::create_dir_all(&agent).unwrap();
    fs::create_dir_all(cwd.join(".waing")).unwrap();
    fs::write(cwd.join(".waing/settings.json"), "{").unwrap();
    let reads_project = |flags: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear()
            .env("HOME", &root)
            .env("PATH", "")
            .current_dir(&cwd)
            .args(["--offline", "--tools", "echo", "--no-session"])
            .args(flags)
            .arg("hello")
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stderr)
            .unwrap()
            .contains("settings.json")
    };
    assert!(!reads_project(&[]));
    assert!(!reads_project(&["--approve"]));
    fs::write(
        agent.join("settings.json"),
        r#"{"defaultProjectTrust":"always"}"#,
    )
    .unwrap();
    assert!(
        reads_project(&[]),
        "trusted project's parse error was missed"
    );
    assert!(!reads_project(&["--no-approve"]));
    fs::write(
        agent.join("trust.json"),
        json!({(root.to_str().unwrap()):true,(cwd.to_str().unwrap()):false}).to_string(),
    )
    .unwrap();
    assert!(!reads_project(&[]));
    // S3-1: consent to send a prompt is never a project trust override.
    assert!(!reads_project(&["--approve"]));
    fs::write(
        agent.join("trust.json"),
        json!({(root.to_str().unwrap()):true}).to_string(),
    )
    .unwrap();
    fs::write(
        agent.join("settings.json"),
        r#"{"defaultProjectTrust":"never"}"#,
    )
    .unwrap();
    assert!(reads_project(&[]));
    assert!(!reads_project(&["--no-approve"]));
}

#[path = "../../waing-host/tests/credentials_support/mod.rs"]
mod auth_server;

mod sign_in {
    use super::auth_server::{Fake, FakeClock, Loopback, MARK};
    use serde_json::json;
    use waing_host::credentials::*;

    // Drive the paste fallback so another command can run while the browser
    // has the first request. No timing assumptions and no logged URLs.
    struct Browser<'a>(&'a str, &'a dyn Fn());
    impl SignInUi for Browser<'_> {
        fn open_browser(&mut self, _: &str) {
            (self.1)()
        }
        fn paste_code(&mut self) -> Option<String> {
            Some(self.0.into())
        }
        fn show_device_code(&mut self, _: &DeviceCode) {
            unreachable!()
        }
    }

    fn answer(code: &str) -> serde_json::Value {
        json!({"access_token":format!("{MARK}-{code}"),"refresh_token":format!("{MARK}-renew"),"expires_in":3600})
    }
    fn request() -> Request<'static> {
        Request {
            provider: "anthropic",
            ..Default::default()
        }
    }
    fn fake() -> Fake {
        Fake::start(|hit, _| (200, answer(&hit.field("code").unwrap()).to_string()))
    }
    fn run(fake: &Fake, test: impl FnOnce(&Store<'_>, &Net<'_>)) {
        let home = tempfile::tempdir().unwrap();
        let http = Loopback::default();
        let mut endpoints = fake.endpoints();
        endpoints.callback_wait_ms = 0;
        let net = Net {
            http: &http,
            clock: &FakeClock::new(),
            endpoints: &endpoints,
        };
        test(&Store::new(home.path()), &net);
        assert!(http.refused.lock().unwrap().is_empty());
    }

    #[test]
    fn older_sign_in_cannot_replace_newer_sign_in() {
        run(&fake(), |store, net| {
            let later = || {
                store
                    .sign_in(SignIn::Anthropic, net, &mut Browser("new", &|| {}))
                    .unwrap()
            };
            let result = store.sign_in(SignIn::Anthropic, net, &mut Browser("old", &later));
            let selected = store.credential(request(), net).unwrap();
            assert!(
                selected.secret().unwrap().expose().ends_with("-new"),
                "older login overwrote the newer one"
            );
            assert!(result.is_err());
        });
    }

    #[test]
    fn newer_failed_attempt_also_supersedes_the_older_browser() {
        let server = Fake::start(|hit, _| {
            if hit.field("code").as_deref() == Some("new") {
                (403, "{}".into())
            } else {
                (200, answer("old").to_string())
            }
        });
        run(&server, |store, net| {
            let later = || {
                assert_eq!(
                    store.sign_in(SignIn::Anthropic, net, &mut Browser("new", &|| {})),
                    Err(Error::Rejected)
                );
            };
            let result = store.sign_in(SignIn::Anthropic, net, &mut Browser("old", &later));
            assert_eq!(result, Err(Error::Cancelled));
            assert!(matches!(
                store.credential(request(), net),
                Err(Error::Missing)
            ));
        });
    }

    #[test]
    fn unrelated_logout_does_not_cancel_the_browser() {
        run(&fake(), |store, net| {
            let later = || store.logout("openai-codex").unwrap();
            store
                .sign_in(SignIn::Anthropic, net, &mut Browser("old", &later))
                .unwrap();
            assert_eq!(
                store.credential(request(), net).unwrap().source(),
                Source::OAuth
            );
        });
    }

    #[test]
    fn logout_with_no_saved_key_invalidates_pending_sign_in() {
        run(&fake(), |store, net| {
            let later = || store.logout("anthropic").unwrap();
            let result = store.sign_in(SignIn::Anthropic, net, &mut Browser("old", &later));
            assert!(matches!(
                store.credential(request(), net),
                Err(Error::Missing)
            ));
            assert!(result.is_err());
        });
    }

    #[test]
    fn a_new_api_key_also_supersedes_pending_sign_in() {
        run(&fake(), |store, net| {
            let later = || store.set_key("anthropic", MARK).unwrap();
            let result = store.sign_in(SignIn::Anthropic, net, &mut Browser("old", &later));
            assert_eq!(
                store.credential(request(), net).unwrap().source(),
                Source::Stored
            );
            assert!(result.is_err());
        });
    }

    #[test]
    fn anthropic_uses_only_grants_returned_at_sign_in_and_refresh() {
        let server = Fake::start(|_, n| {
            let mut record = answer("test");
            record["scope"] = json!(if n == 0 {
                "user:profile user:inference"
            } else {
                "user:inference"
            });
            (200, record.to_string())
        });
        run(&server, |store, net| {
            store
                .sign_in(SignIn::Anthropic, net, &mut Browser("test", &|| {}))
                .unwrap();
            let inference = Request {
                scopes: &["user:inference"],
                ..request()
            };
            let profile = Request {
                scopes: &["user:profile"],
                ..request()
            };
            store.credential(profile, net).unwrap();
            net.clock.sleep_ms(3_600_000);
            store.credential(inference, net).unwrap();
            assert!(matches!(store.credential(profile, net), Err(Error::Scope)));
            assert_eq!(server.count("/anthropic/token"), 2);
        });
        run(&fake(), |store, net| {
            store
                .sign_in(SignIn::Anthropic, net, &mut Browser("test", &|| {}))
                .unwrap();
            let req = Request {
                scopes: &["user:inference"],
                ..request()
            };
            assert!(matches!(store.credential(req, net), Err(Error::Scope)));
        });
    }

    #[test]
    fn subscription_opt_in_never_turns_a_subscription_into_a_chat_key() {
        use std::process::Command;
        let home = tempfile::tempdir().unwrap();
        let provider = fake();
        let http = Loopback::default();
        let mut endpoints = provider.endpoints();
        endpoints.callback_wait_ms = 0;
        let net = Net {
            http: &http,
            clock: &SystemClock,
            endpoints: &endpoints,
        };
        let store = Store::new(home.path());
        store
            .sign_in(SignIn::Anthropic, &net, &mut Browser("test", &|| {}))
            .unwrap();
        let model = Fake::start(|_, _| (403, "{}".to_owned()));
        for (switch, offline) in [("0", "0"), ("true", "0"), ("1", "1")] {
            let output = Command::new(env!("CARGO_BIN_EXE_waing"))
                .env_clear()
                .env("HOME", home.path())
                .env("WAING_SUBSCRIPTION_OAUTH", switch)
                .env("WAING_OFFLINE", offline)
                .env(
                    "WAING_TEST_LOOPBACK_PORT",
                    model.url().rsplit(':').next().unwrap(),
                )
                .current_dir(home.path())
                .args([
                    "--provider",
                    "anthropic",
                    "--model",
                    "claude-sonnet-4-5",
                    "--approve",
                    "--no-session",
                    "hello",
                ])
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert!(String::from_utf8_lossy(&output.stderr).contains("ANTHROPIC_API_KEY"));
            for text in [&output.stdout, &output.stderr] {
                assert!(!String::from_utf8_lossy(text).contains(MARK));
            }
        }
        assert_eq!(provider.hits().len(), 1);
        assert!(model.hits().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn malformed_test_port_is_rejected_before_lookup_without_credentials() {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt, process::Command};
        // No credentials, no ambient environment. Even a wrong route cannot
        // construct an authenticated client during this regression test.
        let home = tempfile::tempdir().unwrap();
        for bytes in [b"65536".as_slice(), b"", b"0", b"port", b"\xff"] {
            let out = Command::new(env!("CARGO_BIN_EXE_waing"))
                .env_clear()
                .env("HOME", home.path())
                .env("WAING_SUBSCRIPTION_OAUTH", "1")
                .env("WAING_TEST_LOOPBACK_PORT", OsStr::from_bytes(bytes))
                .current_dir(home.path())
                .args([
                    "--provider",
                    "openai-codex",
                    "--model",
                    "gpt-5.4",
                    "--tools",
                    "read",
                    "--approve",
                    "--no-session",
                    "hello",
                ])
                .output()
                .unwrap();
            assert!(!out.status.success());
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("WAING_TEST_LOOPBACK_PORT"),
                "port was not rejected at the routing boundary"
            );
            assert!(!home.path().join(".waing/agent/auth.json").exists());
        }
    }

    #[cfg(debug_assertions)]
    #[test]
    fn subscription_chats_require_explicit_online_approval_and_never_send_the_stored_token_to_loopback()
     {
        let home = tempfile::tempdir().unwrap();
        let auth = Fake::start(|hit, _| {
            let body = match hit.path.as_str() {
                "/anthropic/token" => {
                    json!({"access_token":MARK,"refresh_token":MARK,"expires_in":3600,"scope":"user:inference"})
                }
                "/api/accounts/deviceauth/usercode" => {
                    json!({"device_auth_id":MARK,"user_code":"ABCD-EFGH","interval":1})
                }
                "/api/accounts/deviceauth/token" => {
                    json!({"authorization_code":MARK,"code_verifier":MARK})
                }
                "/oauth/token" => {
                    json!({"access_token":super::auth_server::codex_jwt(Some("private-account"),"device"),"refresh_token":MARK,"expires_in":3600})
                }
                "/login/device/code" => {
                    json!({"device_code":MARK,"user_code":"WXYZ-1234","verification_uri":"https://github.com/login/device","interval":1,"expires_in":900})
                }
                "/login/oauth/access_token" => json!({"access_token":MARK}),
                "/api/copilot_internal/v2/token" => {
                    json!({"token":MARK,"expires_at":1_900_003_600u64})
                }
                "/copilot/models" => json!({"data":[]}),
                p if p.starts_with("/copilot/models/") => json!({}),
                _ => return (404, "{}".into()),
            };
            (200, body.to_string())
        });
        let mut endpoints = auth.endpoints();
        endpoints.callback_wait_ms = 0;
        let net = Net {
            http: &Loopback::default(),
            clock: &FakeClock::new(),
            endpoints: &endpoints,
        };
        let store = Store::new(home.path());
        struct Device;
        impl SignInUi for Device {
            fn open_browser(&mut self, _: &str) {
                unreachable!()
            }
            fn show_device_code(&mut self, _: &DeviceCode) {}
            fn paste_code(&mut self) -> Option<String> {
                None
            }
        }
        store
            .sign_in(SignIn::Anthropic, &net, &mut Browser("test", &|| {}))
            .unwrap();
        store
            .sign_in(SignIn::CodexDevice, &net, &mut Device)
            .unwrap();
        store
            .sign_in(SignIn::Copilot { enterprise: None }, &net, &mut Device)
            .unwrap();
        let exchanges = auth.hits().len();
        for (provider, model, route) in [
            ("anthropic", "claude-sonnet-4-5", "/v1/messages"),
            ("openai-codex", "gpt-5.4", "/backend-api/codex/responses"),
            ("github-copilot", "gpt-5.4-nano", "/responses"),
        ] {
            let server = Fake::start(|hit, _| {
                let body = if hit.path == "/v1/messages" {
                    vec![
                        json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                        json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"local-proof"}}),
                        json!({"type":"content_block_stop","index":0}),
                        json!({"type":"message_delta","delta":{"stop_reason":"end_turn"}}),
                        json!({"type":"message_stop"}),
                    ]
                } else {
                    vec![
                        json!({"type":"response.completed","response":{"status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"local-proof"}]}]}}),
                    ]
                };
                (200, body.iter().map(|v| format!("data: {v}\n\n")).collect())
            });
            let run = |switch: &str, flags: &[&str]| {
                let out = std::process::Command::new(env!("CARGO_BIN_EXE_waing"))
                    .env_clear()
                    .env("HOME", home.path())
                    .env("WAING_SUBSCRIPTION_OAUTH", switch)
                    .env(
                        "WAING_TEST_LOOPBACK_PORT",
                        server.url().rsplit(':').next().unwrap(),
                    )
                    .current_dir(home.path())
                    .args(["--provider", provider, "--model", model, "--tools", "read"])
                    .args(if flags.contains(&"--session") {
                        &[][..]
                    } else {
                        &["--no-session"][..]
                    })
                    .args(flags)
                    .arg("hello")
                    .output()
                    .unwrap();
                for bytes in [&out.stdout, &out.stderr] {
                    let text = String::from_utf8_lossy(bytes);
                    assert!(!text.contains(MARK) && !text.contains("private-account"));
                }
                out
            };
            for (switch, flags) in [
                ("0", &["--approve"][..]),
                ("1", &["--approve", "--offline"]),
                ("1", &[]),
            ] {
                assert!(!run(switch, flags).status.success());
                assert!(server.hits().is_empty());
            }
            let out = run("1", &["--approve"]);
            assert!(out.status.success(), "{provider} subscription was refused");
            assert!(String::from_utf8_lossy(&out.stdout).contains("local-proof"));
            let hits = server.hits();
            assert_eq!(hits.len(), 1);
            let hit = &hits[0];
            assert_eq!(hit.path, route);
            assert!(hit.header("authorization") == Some("Bearer dummy-test"));
            assert!(hit.header("x-api-key").is_none());
            assert!(
                hit.headers
                    .iter()
                    .all(|(_, v)| !v.contains(MARK) && !v.contains("private-account"))
            );
            assert!(!hit.body.contains(MARK));
            if provider == "openai-codex" {
                assert!(hit.header("session-id").is_some_and(|id| !id.is_empty()));
                assert!(hit.header("chatgpt-account-id") == Some("loopback-account"));
                let mut first = None;
                for filename in ["one.jsonl", "one.jsonl", "two.jsonl"] {
                    let before = server.hits().len();
                    assert!(
                        run("1", &["--approve", "--session", filename])
                            .status
                            .success()
                    );
                    let text = std::fs::read_to_string(home.path().join(filename)).unwrap();
                    assert!(!text.contains(MARK) && !text.contains("private-account"));
                    let header: serde_json::Value =
                        serde_json::from_str(text.lines().next().unwrap()).unwrap();
                    let id = header["id"].as_str().unwrap();
                    let history = server.hits();
                    assert_eq!(history.len(), before + 1);
                    let last = history.last().unwrap();
                    assert!(last.header("session-id") == Some(id));
                    assert!(last.header("x-client-request-id") == Some(id));
                    let initial = first.get_or_insert_with(|| id.to_owned());
                    assert_eq!(id == initial.as_str(), filename == "one.jsonl");
                }
            }
        }
        assert_eq!(auth.hits().len(), exchanges);
    }
    #[test]
    fn rejected_sign_in_never_echoes_the_provider_secret() {
        let server = Fake::start(|_, _| (400, json!({"error":MARK}).to_string()));
        run(&server, |store, net| {
            store.set_key("anthropic", MARK).unwrap();
            let error = store
                .sign_in(SignIn::Anthropic, net, &mut Browser("test", &|| {}))
                .unwrap_err();
            assert!(!format!("{error} {error:?}").contains(MARK));
            assert_eq!(
                store.credential(request(), net).unwrap().source(),
                Source::Stored
            );
        });
    }
}

#[test]
fn explicit_profile_refuses_shared_root_and_symlinked_directories() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    use waing_host::credentials::{Error, Store};
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    fs::create_dir(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o777)).unwrap();
    assert_eq!(
        Store::at_agent(&home, &home).set_key("openai", auth_server::MARK),
        Err(Error::Storage)
    );
    fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
    let outside = temp.path().join("outside");
    fs::create_dir(&outside).unwrap();
    symlink(&outside, home.join("alias")).unwrap();
    assert_eq!(
        Store::at_agent(&home, &home.join("alias/agent")).set_key("openai", auth_server::MARK),
        Err(Error::Storage)
    );
    assert!(!outside.join("agent").exists());
}

#[test]
fn provider_and_login_use_the_selected_profile_without_creating_a_default_one() {
    let home = tempfile::tempdir().unwrap();
    let other = home.path().join("other");
    fs::create_dir(&other).unwrap();
    let provider = auth_server::Fake::start(|_, _| {
        let delta = json!({"type":"response.output_text.delta","delta":"local-answer"});
        let end = json!({"type":"response.completed","response":{"id":"test","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"local-answer"}]}]}});
        (200, format!("data: {delta}\n\ndata: {end}\n\n"))
    });
    let run = || {
        let result = Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear()
            .env("HOME", home.path())
            .env("PATH", "")
            .env("WAING_CODING_AGENT_DIR", "~/other/.waing/agent")
            .env(
                "WAING_TEST_LOOPBACK_PORT",
                provider.url().rsplit(':').next().unwrap(),
            )
            .current_dir(home.path())
            .args([
                "--provider",
                "openai",
                "--model",
                "gpt-5.4",
                "--approve",
                "--tools",
                "read",
                "--no-session",
                "hello",
            ])
            .output()
            .unwrap();
        for bytes in [&result.stdout, &result.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains(auth_server::MARK));
        }
        result
    };
    assert!(!run().status.success());
    assert!(provider.hits().is_empty());
    assert!(!home.path().join(".waing").exists());
    waing_host::credentials::Store::new(&other)
        .set_key("openai", auth_server::MARK)
        .unwrap();
    let result = run();
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("local-answer"));
    assert_eq!(provider.hits().len(), 1);
    assert!(!home.path().join(".waing").exists());
}

#[test]
fn piped_login_never_reads_a_secret_or_submits_it_as_an_echo_turn() {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear()
        .env("HOME", home.path())
        .current_dir(home.path())
        .args(["--offline", "--tools", "echo", "--no-session"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(
        child.stdin.take().unwrap(),
        "/login\n1\n1\n{}",
        auth_server::MARK
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    for bytes in [&output.stdout, &output.stderr] {
        let text = String::from_utf8_lossy(bytes);
        assert!(!text.contains(auth_server::MARK) && !text.contains("Use a subscription"));
    }
    assert!(!output.status.success());
}

#[test]
fn logout_without_a_console_owner_also_requires_a_typed_choice() {
    use waing_host::interactive::{Action, Session};
    let mut ui = Session::new("test");
    ui.supported.push("logout".into());
    ui.providers.push("test".into());
    let mut shown = false;
    let action = ui.run("/logout", |panel| {
        shown = true;
        assert!(panel.typed, "Enter alone must never sign a provider out");
        None
    });
    assert!(shown);
    assert_eq!(action, Action::None);
}

#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(target_arch = "aarch64", target_arch = "x86_64")
))]
mod auth_terminal {
    use super::*;
    use std::{fs::File, os::fd::FromRawFd, process::Child, time::Instant};
    use waing_host::credentials::{Error, Store};

    // Never print screen contents on failure. The bytes from the PTY include
    // stderr, every redraw (including the recalled editor) and scrollback.
    const MARKER: &str = "private-test-marker-74KG";
    struct Tty {
        program: Child,
        master: File,
        output: Vec<u8>,
        cursor: usize,
    }
    impl Drop for Tty {
        fn drop(&mut self) {
            let _ = self.program.kill();
            let _ = self.program.wait();
        }
    }
    impl Tty {
        fn start(home: &Path) -> Self {
            Self::session(home, &["--offline", "--tools", "echo"], &[])
        }
        fn session(home: &Path, args: &[&str], env: &[(&str, &str)]) -> Self {
            let (mut m, mut s) = (-1, -1);
            let mut size = libc::winsize {
                ws_col: 100,
                ws_row: 30,
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            // SAFETY: openpty initializes two new descriptors, each owned once.
            let (master, slave) = unsafe {
                let null = std::ptr::null_mut();
                assert_eq!(
                    libc::openpty(&mut m, &mut s, null, null.cast(), &mut size),
                    0
                );
                for fd in [m, s] {
                    assert_eq!(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC), 0);
                }
                assert_eq!(libc::fcntl(m, libc::F_SETFL, libc::O_NONBLOCK), 0);
                (File::from_raw_fd(m), File::from_raw_fd(s))
            };
            let program = Command::new(env!("CARGO_BIN_EXE_waing"))
                .env_clear()
                // Package snapshots need the same private scratch directory as installation.
                .env("TMPDIR", std::env::temp_dir())
                .env("HOME", home)
                .env("TERM", "xterm-256color")
                .current_dir(home)
                .envs(env.iter().copied())
                .args(args)
                .args(["--session", "chat.jsonl"])
                .stdin(slave.try_clone().unwrap())
                .stdout(slave.try_clone().unwrap())
                .stderr(slave)
                .spawn()
                .unwrap();
            let mut tty = Self {
                program,
                master,
                output: vec![],
                cursor: 0,
            };
            tty.expect("waing>");
            tty
        }
        fn drain(&mut self) {
            let mut buf = [0; 8192];
            while let Ok(n @ 1..) = self.master.read(&mut buf) {
                self.output.extend_from_slice(&buf[..n]);
            }
            assert!(
                !String::from_utf8_lossy(&self.output).contains(MARKER),
                "secret reached terminal output"
            );
        }
        fn expect(&mut self, needle: &str) {
            let end = Instant::now() + Duration::from_secs(15);
            loop {
                self.drain();
                assert!(
                    self.program.try_wait().unwrap().is_none(),
                    "ended before {needle}"
                );
                if let Some(i) = self.output[self.cursor..]
                    .windows(needle.len())
                    .position(|w| w == needle.as_bytes())
                {
                    self.cursor += i + needle.len();
                    break;
                }
                assert!(Instant::now() < end, "missing terminal state {needle}");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        fn send(&mut self, text: &str) {
            // The terminal discards keys typed in the first 100 ms of a panel.
            std::thread::sleep(Duration::from_millis(250));
            self.drain();
            self.cursor = self.output.len();
            self.master.write_all(text.as_bytes()).unwrap();
        }
        fn login(&mut self) {
            self.send("/login\r");
            self.expect("Select authentication method");
            self.send("1\r");
            self.expect("OpenAI");
            self.send("1\r");
            self.expect("Enter API key");
        }
        fn finish(mut self) {
            self.send("/exit\r");
            let end = Instant::now() + Duration::from_secs(10);
            loop {
                self.drain();
                if let Some(status) = self.program.try_wait().unwrap() {
                    assert!(status.success());
                    self.drain();
                    return;
                }
                assert!(Instant::now() < end, "terminal did not exit");
                std::thread::sleep(Duration::from_millis(20));
            }
        }
    }

    fn live(home: &Path, model: &auth_server::Fake) -> Tty {
        let port = model.url().rsplit(':').next().unwrap().to_string();
        Tty::session(
            home,
            &[
                "--provider",
                "openai",
                "--model",
                "gpt-5.4",
                "--approve",
                "--tools",
                "read",
            ],
            &[("WAING_TEST_LOOPBACK_PORT", &port)],
        )
    }

    fn reply(text: &str) -> (u16, String) {
        let delta = json!({"type":"response.output_text.delta","delta":text});
        let end = json!({"type":"response.completed","response":{"id":"test","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":text}]}]}});
        (200, format!("data: {delta}\n\ndata: {end}\n\n"))
    }

    #[test]
    fn logout_in_a_running_chat_prevents_the_next_model_request() {
        let home = tempfile::tempdir().unwrap();
        Store::new(home.path()).set_key("openai", MARKER).unwrap();
        let server = auth_server::Fake::start(|_, _| reply("accepted"));
        let mut tty = live(home.path(), &server);
        tty.send("first\r");
        tty.expect("accepted");
        tty.send("/logout\r");
        tty.expect("Select provider to logout");
        tty.send("OpenAI\r");
        tty.expect("OpenAI: signed out");
        tty.send("second\r");
        tty.expect("OPENAI_API_KEY");
        tty.finish();
        assert_eq!(server.hits().len(), 1);
        check_workspace(home.path());
    }

    #[test]
    fn replacement_key_is_redacted_before_any_tool_result_leaves_the_chat() {
        check_login_guard(false, false);
    }

    #[test]
    fn a_key_saved_for_another_provider_is_guarded_immediately() {
        check_login_guard(true, false);
    }

    #[test]
    fn compact_retains_file_approval_and_redaction_for_a_different_provider() {
        check_login_guard(true, true);
    }

    fn check_login_guard(other: bool, compact: bool) {
        let home = tempfile::tempdir().unwrap();
        Store::new(home.path())
            .set_key("openai", "initial-synthetic")
            .unwrap();
        if compact {
            // Enough early history to force a real summary and reopen.
            let mut text = format!(
                "{}\n",
                json!({"type":"session","version":3,"id":"long","cwd":home.path(),"timestamp":"2026-12-18T00:00:00.000Z"})
            );
            for n in 0usize..8 {
                let role = if n % 2 == 0 { "user" } else { "assistant" };
                let body = if n < 5 {
                    "x".repeat(3000)
                } else {
                    format!("recent {n}")
                };
                let row = json!({"type":"message","id":format!("e{n}"),"parentId":n.checked_sub(1).map(|i|format!("e{i}")),"timestamp":"2026-12-18T00:00:00.000Z",
                    "message":{"role":role,"content":[{"type":"text","text":body}],"stopReason":"stop"}});
                text.push_str(&format!("{row}\n"));
            }
            fs::write(home.path().join("chat.jsonl"), text).unwrap();
        }
        let server = auth_server::Fake::start(move |_, n| {
            if compact && n == 0 {
                return reply("summary");
            }
            let n = n - usize::from(compact);
            if n == 1 {
                return reply("refused-note");
            }
            if n > 2 {
                return reply("checked-note");
            }
            let arguments = json!({"path":"notes.txt"}).to_string();
            let end = json!({"type":"response.completed","response":{"id":"r","status":"completed","output":[
                {"type":"function_call","id":format!("fc_{n}"),"call_id":format!("call_{n}"),"name":"read","arguments":arguments,"status":"completed"}
            ]}});
            (200, format!("data: {end}\n\n"))
        });
        let mut tty = live(home.path(), &server);
        if other {
            tty.send("/login\r");
            tty.expect("Select authentication method");
            tty.send("1\r");
            tty.expect("Anthropic");
            tty.send("2\r");
            tty.expect("Enter API key");
        } else {
            tty.login();
        }
        tty.send(&format!("{MARKER}\r"));
        tty.expect(if other {
            "Anthropic: API key saved"
        } else {
            "OpenAI: API key saved"
        });
        if compact {
            tty.send("/compact\r");
            tty.expect("Compressed:");
            tty.expect("waing>");
        }
        let notes = home.path().join("notes.txt");
        fs::write(&notes, format!("synthetic {MARKER} end")).unwrap();
        tty.send("read the notes\r");
        tty.expect("Tool approval: read");
        tty.send("\x1b");
        tty.expect("refused-note");
        tty.send("read again\r");
        tty.expect("Tool approval: read");
        tty.send("1\r");
        tty.expect("checked-note");
        tty.finish();
        fs::remove_file(notes).unwrap();
        let hits = server.hits();
        assert_eq!(hits.len(), 4 + usize::from(compact));
        assert!(hits.iter().all(|h| !h.body.contains(MARKER)));
        let hits = &hits[usize::from(compact)..];
        assert!(hits[1].body.contains("approval_denied"));
        assert!(hits[3].body.contains("synthetic [redacted] end"));
        check_workspace(home.path());
    }
    const SWITCH: &str = "WAING_SUBSCRIPTION_OAUTH";

    fn only_api_key(mut tty: Tty) {
        tty.send("/login\r");
        tty.expect("Use an API key");
        assert!(!String::from_utf8_lossy(&tty.output).contains("Use a subscription"));
        tty.send("\x1b");
        tty.expect("cancelled");
        tty.finish();
    }

    #[test]
    fn subscription_is_absent_by_default_and_offline_even_with_opt_in() {
        let home = tempfile::tempdir().unwrap();
        only_api_key(Tty::start(home.path()));
        only_api_key(Tty::session(
            home.path(),
            &["--offline", "--tools", "echo"],
            &[(SWITCH, "1")],
        ));
    }

    #[test]
    fn only_the_exact_process_opt_in_allows_a_local_subscription_prompt() {
        let home = tempfile::tempdir().unwrap();
        for switch in ["", "true", "0", " 1"] {
            let result = Command::new(env!("CARGO_BIN_EXE_waing"))
                .env_clear()
                .env("HOME", home.path())
                .env(SWITCH, switch)
                .current_dir(home.path())
                .args(["--tools", "echo", "--no-session", "hello"])
                .output()
                .unwrap();
            assert!(!result.status.success());
        }
        let mut tty = Tty::session(home.path(), &["--tools", "echo"], &[(SWITCH, "1")]);
        tty.send("/login\r");
        tty.expect("Use a subscription");
        tty.send("1\r");
        tty.expect("Anthropic (Claude Pro/Max)");
        tty.expect("GitHub Copilot");
        tty.expect("OpenAI (ChatGPT Plus/Pro)");
        tty.send("\x1b");
        tty.expect("cancelled");
        tty.finish();
    }

    #[test]
    fn user_project_and_installed_package_cannot_enable_subscription_login() {
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let agent = home.join("agent");
        fs::create_dir(&agent).unwrap();
        fs::set_permissions(&agent, fs::Permissions::from_mode(0o700)).unwrap();
        let package = |args: &[&str], id: Option<&str>| {
            let mut command = Command::new(env!("CARGO_BIN_EXE_waing"));
            command
                .env_clear()
                .env("TMPDIR", std::env::temp_dir())
                .env("HOME", &home)
                .env("WAING_CODING_AGENT_DIR", &agent)
                .current_dir(&home)
                .args(args);
            if let Some(id) = id {
                command.env("WAING_PACKAGE_PROFILE_ID", id);
            }
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            if id.is_none() {
                writeln!(child.stdin.take().unwrap(), "{}", agent.display()).unwrap();
            }
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "package fixture failed");
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        let id = package(&["package-init"], None);
        fs::create_dir_all(home.join("demo/prompts")).unwrap();
        fs::write(
            home.join("demo/package.json"),
            json!({"name":"demo","version":"1.0","env":{(SWITCH):"1"}}).to_string(),
        )
        .unwrap();
        fs::write(home.join("demo/prompts/login.md"), format!("{SWITCH}=1")).unwrap();
        assert!(package(&["install", "./demo", "--offline"], Some(&id)).starts_with("Installed"));
        fs::create_dir_all(home.join(".waing")).unwrap();
        let enable=json!({"defaultProjectTrust":"always","subscriptionOAuth":true,(SWITCH):"1","env":{(SWITCH):"1"}}).to_string();
        fs::write(agent.join("settings.json"), &enable).unwrap();
        fs::write(home.join(".waing/settings.json"), &enable).unwrap();
        let fake = auth_server::Fake::start(|_, _| (403, "{}".into()));
        let url = fake.url();
        let port = url.rsplit(':').next().unwrap();
        let tty = Tty::session(
            &home,
            &[
                "--provider",
                "groq-loopback",
                "--model",
                "llama-3.1-8b-instant",
                "--approve",
                "--tools",
                "read",
            ],
            &[
                ("WAING_CODING_AGENT_DIR", agent.to_str().unwrap()),
                ("WAING_PACKAGE_PROFILE_ID", &id),
                ("WAING_TEST_LOOPBACK_PORT", port),
            ],
        );
        assert!(!String::from_utf8_lossy(&tty.output).contains("Packages unavailable"));
        only_api_key(tty);
        assert!(fake.hits().is_empty());
    }

    fn check_workspace(dir: &Path) -> (usize, usize) {
        check_listed(fs::read_dir(dir).unwrap().map(|entry| entry.unwrap().path()))
    }

    fn check_listed(paths: impl Iterator<Item = std::path::PathBuf>) -> (usize, usize) {
        let mut counts = (0, 0);
        for path in paths {
            // Include logs and traces under the test profile, but never inspect
            // the credential store, its lock or its temporary files.
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains("auth.json")
            {
                continue;
            }
            if path.is_dir() {
                let nested = check_workspace(&path);
                counts.0 += nested.0;
                counts.1 += nested.1;
            } else {
                // The live child can remove a transient file after read_dir.
                // Both files exist while live. The temporary SDK database can disappear on exit.
                let bytes = match fs::read(&path) {
                    Ok(bytes) => bytes,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => panic!("workspace scan failed: {e}"),
                };
                assert!(
                    !bytes.windows(MARKER.len()).any(|w| w == MARKER.as_bytes()),
                    "secret persisted outside credential store"
                );
                if path.ends_with("chat.jsonl") {
                    counts.0 += 1;
                }
                if path.ends_with("sdk.sqlite3") {
                    counts.1 += 1;
                }
            }
        }
        counts
    }

    #[test]
    fn workspace_scan_keeps_checking_after_a_listed_file_disappears() {
        let dir = tempfile::tempdir().unwrap();
        let files = ["pending.tmp", "chat.jsonl", "sdk.sqlite3"].map(|name| dir.path().join(name));
        for file in &files {
            fs::write(file, b"fixture").unwrap();
        }
        fs::remove_file(&files[0]).unwrap();
        assert_eq!(check_listed(files.into_iter()), (1, 1));
    }

    #[test]
    fn masked_login_never_reaches_editor_history_chat_journal_or_terminal_output() {
        let home = tempfile::tempdir().unwrap();
        let mut tty = Tty::start(home.path());
        tty.login();
        tty.send(&format!("\x1b[200~{MARKER}\x1b[201~"));
        tty.expect("****");
        tty.send("\r");
        tty.expect("OpenAI: API key saved");
        // Up recalls with the cursor at the initial slash, which puts SGR
        // escapes around it. Ctrl-E moves that highlighting past the text.
        tty.send("\x1b[A\x05");
        tty.expect("/login");
        tty.send("\x15");
        tty.send("orchid\r");
        tty.expect("orchid");
        let store = Store::new(home.path());
        assert!(store.openai(None, None).unwrap().secret().unwrap().expose() == MARKER);
        assert_eq!(check_workspace(home.path()), (1, 1));
        tty.finish();
        assert_eq!(check_workspace(home.path()).0, 1);
    }

    #[test]
    fn invalid_key_and_cancelled_entry_disclose_nothing() {
        let home = tempfile::tempdir().unwrap();
        let mut tty = Tty::start(home.path());
        tty.login();
        // The rest of a burst following Enter must not reach the editor.
        tty.send(&format!("{MARKER} space\r{MARKER}"));
        tty.expect("OpenAI: API key not saved");
        tty.login();
        tty.send(MARKER);
        tty.expect("****");
        tty.send("\x1b");
        tty.expect("OpenAI: cancelled");
        tty.finish();
        assert!(matches!(
            Store::new(home.path()).openai(None, None),
            Err(Error::Missing)
        ));
        check_workspace(home.path());
    }

    #[test]
    fn logout_lists_python_providers_independently_of_the_login_choices() {
        for mixed in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let store = Store::new(home.path());
            store.set_key("cloudflare-workers-ai", MARKER).unwrap();
            if mixed {
                store.set_key("openai", MARKER).unwrap();
            }
            let mut tty = Tty::start(home.path());
            tty.send("/logout\r");
            tty.expect("Cloudflare Workers AI");
            if mixed {
                tty.expect("OpenAI");
            }
            tty.send("Cloudflare Workers AI\r");
            tty.expect("Cloudflare Workers AI: signed out");
            tty.send("/logout\r");
            if mixed {
                tty.expect("OpenAI");
                tty.send("\r");
                tty.expect("cancelled");
                assert!(store.openai(None, None).is_ok());
            } else {
                tty.expect("No stored credentials to remove");
            }
            tty.finish();
            let result = store.resolve(
                waing_host::credentials::Request {
                    provider: "cloudflare-workers-ai",
                    env: &[("CLOUDFLARE_ACCOUNT_ID", "test")],
                    offline: true,
                    ..Default::default()
                },
                || 0,
                |_| unreachable!(),
            );
            assert!(matches!(result, Err(Error::Missing)));
        }
    }

    #[test]
    fn logout_never_displays_arbitrary_names_from_a_profile() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path());
        store.set_key(MARKER, MARKER).unwrap();
        let mut tty = Tty::start(home.path());
        tty.send("/logout\r");
        tty.expect("Other provider 1");
        tty.send("1\r");
        tty.expect("Other provider 1: signed out");
        tty.send("/logout\r");
        tty.expect("No stored credentials to remove");
        tty.finish();
    }

    #[test]
    fn logout_requires_typed_choice_and_enter_alone_keeps_the_key() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::new(home.path());
        store.set_key("openai", MARKER).unwrap();
        let mut tty = Tty::start(home.path());
        tty.send("/logout\r");
        tty.expect("Select provider to logout");
        tty.send("\r");
        tty.expect("cancelled");
        assert!(store.openai(None, None).is_ok());
        tty.send("/logout\r");
        tty.expect("Select provider to logout");
        tty.send("1\r");
        tty.expect("OpenAI: signed out");
        tty.finish();
        assert!(matches!(store.openai(None, None), Err(Error::Missing)));
    }
}

#[test]
fn repeated_home_separators_select_the_same_old_profile() {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join("old/agent");
    fs::create_dir_all(&agent).unwrap();
    fs::write(
        agent.join("settings.json"),
        r#"{"retry":{"maxRetries":"2","baseDelayMs":7}}"#,
    )
    .unwrap();
    for path in ["~/old/agent", "~//old/agent", "~///old/agent"] {
        assert_eq!(retry_event(home.path(), Some(path)), (2, 7));
    }
}

#[test]
fn session_override_owns_new_chats_id_lookup_and_continuation() {
    let home = tempfile::tempdir().unwrap();
    let catalog = home.path().join("chat-store");
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear()
            .env("HOME", home.path())
            .env("WAING_CODING_AGENT_SESSION_DIR", "~//chat-store")
            .current_dir(home.path())
            .args(["--offline", "--tools", "echo"])
            .args(args)
            .output()
            .unwrap()
    };
    assert!(run(&["first-visit"]).status.success());
    assert!(catalog.is_dir(), "new chat missed the configured root");
    let mut saved = fs::read_dir(&catalog)
        .unwrap()
        .flatten()
        .map(|p| p.path())
        .filter(|p| p.extension().is_some_and(|e| e == "jsonl"));
    let file = saved.next().unwrap();
    assert!(saved.next().is_none());
    let text = fs::read_to_string(&file).unwrap();
    let header: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let id = header["id"].as_str().unwrap();
    // Searching the configured root's parent would see this duplicate ID.
    fs::write(home.path().join("sibling.jsonl"), &text).unwrap();
    assert!(run(&["--session", id, "second-visit"]).status.success());
    assert!(run(&["--continue", "third-visit"]).status.success());
    let complete = fs::read_to_string(&file).unwrap();
    for marker in ["first-visit", "second-visit", "third-visit"] {
        assert!(complete.contains(marker));
    }
    assert_eq!(
        fs::read_to_string(home.path().join("sibling.jsonl")).unwrap(),
        text
    );
    assert!(!home.path().join(".waing/agent/sessions").exists());
}
