//! The CLI method chooser through the real store and loopback exchanges.
use super::{
    test_provider::{self, Fake, FakeClock, MARK},
    *,
};
use serde_json::json;
use std::{
    collections::VecDeque,
    io::{Read, Write},
    net::TcpStream,
};
use waing_host::credentials::{Error, Request, Source};

#[derive(Default)]
struct Screen {
    choices: VecDeque<usize>,
    instructions: Vec<String>,
    browser: Option<std::thread::JoinHandle<()>>,
    paste: Option<String>,
}
impl AuthUi for Screen {
    fn choose(&mut self, _: &str, choices: &[&str]) -> io::Result<Option<usize>> {
        let n = self.choices.pop_front().expect("extra prompt");
        if n == usize::MAX {
            return Ok(None);
        }
        assert!(n < choices.len());
        Ok(Some(n))
    }
    fn secret(&mut self, _: &str) -> io::Result<Option<String>> {
        Ok(self.paste.take())
    }
    fn waiting(&mut self, text: &str) -> io::Result<bool> {
        assert!(
            !text.contains(MARK) && !text.contains("state=") && !text.contains("code_challenge=")
        );
        if self.browser.is_none()
            && let Some(local) = text
                .split_whitespace()
                .find_map(|s| s.strip_prefix("http://127.0.0.1:"))
            && !local.ends_with("/codex/device")
        {
            let (port, path) = local.split_once('/').unwrap();
            let port = port.parse::<u16>().unwrap();
            let path = path.to_owned();
            let callback = self.paste.is_none();
            self.browser = Some(std::thread::spawn(move || {
                let mut socket = TcpStream::connect(("127.0.0.1", port)).unwrap();
                write!(
                    socket,
                    "GET /{path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
                )
                .unwrap();
                let mut response = String::new();
                socket.read_to_string(&mut response).unwrap();
                let uri = response
                    .lines()
                    .find_map(|l| l.strip_prefix("Location: "))
                    .expect("browser was not redirected");
                assert!(uri.starts_with("http://127.0.0.1:"));
                if callback {
                    let redirect = test_provider::query(uri, "redirect_uri").unwrap();
                    let state = test_provider::query(uri, "state").unwrap();
                    test_provider::visit(&redirect, format!("code={MARK}-browser&state={state}"));
                }
            }));
        }
        if self.instructions.last().is_none_or(|s| s != text) {
            self.instructions.push(text.to_owned());
        }
        std::thread::sleep(std::time::Duration::from_millis(4));
        Ok(true)
    }
}

fn run(fake: &Fake, test: impl FnOnce(&Store<'_>, &Net<'_>)) {
    let home = tempfile::tempdir().unwrap();
    let port = fake.url().rsplit(':').next().unwrap().parse().unwrap();
    let http = CredentialHttp::loopback(port).unwrap();
    let net = Net {
        http: &http,
        clock: &FakeClock::new(),
        endpoints: &fake.endpoints(),
    };
    test(&Store::new(home.path()), &net);
}

#[test]
fn protect_the_committed_grant_even_if_next_lookup_would_be_expired() {
    // The response and commit see a current access token. Time then jumps
    // forward, so a second, offline lookup cannot stand in for that grant.
    struct Jump(std::cell::Cell<u32>);
    impl waing_host::credentials::Clock for Jump {
        fn now_ms(&self) -> u64 {
            let n = self.0.get();
            self.0.set(n + 1);
            test_provider::NOW + if n >= 2 { 3_600_000 } else { 0 }
        }
        fn sleep_ms(&self, _: u64) {}
    }
    let fake = Fake::start(|_, _| {
        (
            200,
            json!({"access_token":MARK,"refresh_token":MARK,"expires_in":3600}).to_string(),
        )
    });
    run(&fake, |store, original| {
        let net = Net {
            clock: &Jump(Default::default()),
            ..*original
        };
        let mut screen = Screen {
            choices: [0, 0].into(),
            ..Default::default()
        };
        let called = std::cell::Cell::new(false);
        let status = login(store, &mut screen, Some(&net), &|value| {
            assert!(value == MARK);
            called.set(true);
        })
        .unwrap();
        screen.browser.take().unwrap().join().unwrap();
        assert_eq!(status, "Anthropic: signed in");
        assert!(
            called.get(),
            "the committed access token was not registered"
        );
    });
}

#[test]
fn cancelled_login_registers_nothing() {
    let fake = Fake::start(|_, _| unreachable!());
    run(&fake, |store, net| {
        let mut screen = Screen {
            choices: [0, usize::MAX].into(),
            ..Default::default()
        };
        let status = login(store, &mut screen, Some(net), &|_| {
            panic!("cancelled grant registered")
        })
        .unwrap();
        assert_eq!(status, "Login cancelled");
        assert!(fake.hits().is_empty());
    });
}

#[test]
fn browser_login_and_explicit_refresh_keep_only_returned_grants() {
    let fake = Fake::start(|_, n| {
        (200,json!({"access_token":format!("{MARK}-{n}"),"refresh_token":MARK,"expires_in":3600,"scope":if n==0 {"user:inference user:profile"} else {"user:inference"}}).to_string())
    });
    run(&fake, |store, net| {
        let mut screen = Screen {
            choices: [0, 0].into(),
            ..Default::default()
        };
        let seen = std::cell::Cell::new(false);
        assert_eq!(
            login(store, &mut screen, Some(net), &|value| {
                assert!(value == format!("{MARK}-0"));
                seen.set(true)
            })
            .unwrap(),
            "Anthropic: signed in"
        );
        assert!(seen.get());
        screen.browser.take().unwrap().join().unwrap();
        let request = Request {
            provider: "anthropic",
            scopes: &["user:inference"],
            offline: true,
            ..Default::default()
        };
        assert_eq!(
            store.credential(request, net).unwrap().source(),
            Source::OAuth
        );
        net.clock.sleep_ms(3_600_000);
        screen.choices = [0, 0, 1].into();
        let seen = std::cell::Cell::new(false);
        assert_eq!(
            login(store, &mut screen, Some(net), &|value| {
                assert!(value == format!("{MARK}-1"));
                seen.set(true)
            })
            .unwrap(),
            "Anthropic: signed in"
        );
        assert!(seen.get());
        assert_eq!(fake.count("/anthropic/token"), 2);
        assert!(
            store
                .credential(request, net)
                .unwrap()
                .secret()
                .unwrap()
                .expose()
                .ends_with("-1")
        );
        assert!(matches!(
            store.credential(
                Request {
                    scopes: &["user:profile"],
                    ..request
                },
                net
            ),
            Err(Error::Scope)
        ));
    });
}

#[test]
fn pasted_redirect_and_rejected_exchange_stay_out_of_status() {
    let fake = Fake::start(|_, _| (403, json!({"error":MARK}).to_string()));
    run(&fake, |store, net| {
        let mut screen = Screen {
            choices: [0, 2, 0].into(),
            paste: Some(format!("{MARK}-pasted")),
            ..Default::default()
        };
        let mut endpoints = net.endpoints.clone();
        endpoints.callback_wait_ms = 0;
        let net = Net {
            endpoints: &endpoints,
            ..*net
        };
        let status = login(store, &mut screen, Some(&net), &|_| {}).unwrap();
        assert!(!status.contains(MARK));
        assert_eq!(status, "OpenAI Codex: sign-in failed");
        screen.browser.take().unwrap().join().unwrap();
        assert!(fake.hits()[0].field("code").unwrap().ends_with("-pasted"));
        assert!(!store.has_subscription("openai-codex").unwrap());
    });
}

#[test]
fn both_device_flows_show_only_the_public_challenge() {
    let fake = Fake::start(|hit, _| {
        let body = match hit.path.as_str() {
            "/api/accounts/deviceauth/usercode" => {
                json!({"device_auth_id":MARK,"user_code":"ABCD-EFGH","interval":1})
            }
            "/api/accounts/deviceauth/token" => {
                json!({"authorization_code":MARK,"code_verifier":MARK})
            }
            "/oauth/token" => {
                json!({"access_token":test_provider::codex_jwt(Some("private-test-account"),"device"),"refresh_token":MARK,"expires_in":3600})
            }
            "/login/device/code" => {
                json!({"device_code":MARK,"user_code":"WXYZ-1234","verification_uri":"https://github.com/login/device","interval":1,"expires_in":900})
            }
            "/login/oauth/access_token" => json!({"access_token":MARK}),
            "/api/copilot_internal/v2/token" => json!({"token":MARK,"expires_at":1_900_003_600u64}),
            "/copilot/models" => json!({"data":[]}),
            p if p.starts_with("/copilot/models/") => json!({}),
            _ => return (404, "{}".into()),
        };
        (200, body.to_string())
    });
    run(&fake, |store, net| {
        for (choices, provider, label, public) in [
            (vec![0, 2, 1], "openai-codex", "OpenAI Codex", "ABCD-EFGH"),
            (vec![0, 1], "github-copilot", "GitHub Copilot", "WXYZ-1234"),
        ] {
            let mut screen = Screen {
                choices: choices.into(),
                paste: Some("https://Enterprise.Example.org/".into()),
                ..Default::default()
            };
            let seen = std::cell::Cell::new(false);
            let status = login(store, &mut screen, Some(net), &|_| seen.set(true)).unwrap();
            assert!(seen.get());
            assert!(!status.contains(MARK));
            assert_eq!(status, format!("{label}: signed in"));
            assert!(screen.instructions.iter().any(|p| p.contains(public)));
            assert!(store.has_subscription(provider).unwrap());
            let grant = store
                .credential(
                    Request {
                        provider,
                        ..Default::default()
                    },
                    net,
                )
                .unwrap();
            assert_eq!(grant.source(), Source::OAuth);
            assert_eq!(grant.oauth_provider(), Some(provider));
            assert!(!grant.offline());
            let offline = store
                .credential(
                    Request {
                        provider,
                        offline: true,
                        ..Default::default()
                    },
                    net,
                )
                .unwrap();
            assert!(offline.offline());
            assert_eq!(offline.oauth_provider(), Some(provider));
            assert_eq!(
                grant.account_id(),
                (provider == "openai-codex").then_some("private-test-account")
            );
            assert_eq!(
                grant.enterprise_domain(),
                (provider == "github-copilot").then_some("enterprise.example.org")
            );
            let shown = format!("{grant:?}");
            assert!(
                !shown.contains("private-test-account")
                    && !shown.contains("enterprise.example.org")
                    && !shown.contains(MARK)
            );
        }
    });
}

#[test]
fn enterprise_prompt_rejects_ambiguous_hosts_before_any_request() {
    let fake = Fake::start(|_, _| (403, "{}".into()));
    run(&fake, |store, net| {
        for raw in [
            "user@company.example",
            "company.example:8080",
            "company.example/path",
            "xn--demo.example",
        ] {
            let mut screen = Screen {
                choices: [0, 1].into(),
                paste: Some(raw.to_string()),
                ..Default::default()
            };
            assert_eq!(
                login(store, &mut screen, Some(net), &|_| {}).unwrap(),
                "GitHub Copilot: sign-in failed"
            );
        }
        assert!(fake.hits().is_empty());
    });
}

#[test]
fn catalog_login_keeps_existing_shortcuts_and_collects_gateway_fields_atomically() {
    struct Input { answers:VecDeque<Option<String>> }
    impl AuthUi for Input {
        fn choose(&mut self,title:&str,choices:&[&str])->io::Result<Option<usize>> {
            if title=="Select authentication method:" {return Ok(Some(0));}
            assert_eq!(&choices[..2],&["OpenAI","Anthropic"]);
            assert!(choices.contains(&"DeepSeek"));
            assert!(!choices.contains(&"OpenAI Codex"));
            Ok(choices.iter().position(|name|name.to_ascii_lowercase().contains("cloudflare ai gateway")))
        }
        fn secret(&mut self,_:&str)->io::Result<Option<String>>{Ok(self.answers.pop_front().unwrap())}
        fn waiting(&mut self,_:&str)->io::Result<bool>{panic!("key setup is local")}
    }
    let home=tempfile::tempdir().unwrap();
    let store=Store::new(home.path());
    for last in [None,Some("../wrong"),Some("gateway-1")] {
        let mut ui=Input{answers:[Some(MARK.into()),Some("acct_01".into()),last.map(String::from)].into()};
        let status=login(&store,&mut ui,None,&|_|{}).unwrap();
        assert!(!status.contains(MARK));
        assert!(!status.contains("acct_01"));
        if last!=Some("gateway-1") {
            assert!(store.saved_providers().unwrap().is_empty());
            continue;
        }
        assert!(status.ends_with("API key saved"));
        let raw=std::fs::read(home.path().join(".waing/agent/auth.json")).unwrap();
        let records:serde_json::Value=serde_json::from_slice(&raw).unwrap();
        let entry=&records["cloudflare-ai-gateway"];
        assert!(entry["key"]==MARK);
        assert_eq!(entry["env"],json!({"CLOUDFLARE_ACCOUNT_ID":"acct_01","CLOUDFLARE_GATEWAY_ID":"gateway-1"}));
    }
}

#[test]
fn vertex_is_a_key_choice(){
    assert!(key_providers().iter().any(|p|p.0=="google-vertex"));
}
