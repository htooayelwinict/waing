use super::*;
use crate::openai::anthropic_oauth::tests::header;
use std::{
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    process::Command,
    time::{Duration, Instant},
};

#[test]
fn catalog_profile_and_url_policy() {
    let explicit = ModelCatalog::new(
        "https://base.invalid/v1",
        " https://models.invalid/list ",
        &[],
    );
    assert!(
        explicit
            .request(Some("http://example.invalid"), None)
            .unwrap()
            .url
            == "https://models.invalid/list"
    );
    let profile = ModelCatalog::new("https://base.invalid/v1///", "", &[]);
    assert_eq!(profile.request(None, None).unwrap().limits.total, 8);
    assert!(
        ModelCatalog::new("https://base.invalid", "", &[])
            .with_timeout(0)
            .request(None, None)
            .is_none()
    );
    assert!(profile.request(Some(""), None).unwrap().url == "https://base.invalid/v1/models");
    assert!(
        profile
            .request(Some("https://override.invalid"), None)
            .unwrap()
            .url
            == "https://override.invalid/models"
    );
    assert!(ModelCatalog::new("", "", &[]).request(None, None).is_none());
    for url in [
        "http://localhost:3000/v1",
        "http://127.0.0.2",
        "http://[::1]:11434",
        "https://example.invalid",
    ] {
        assert!(profile.request(Some(url), None).is_some());
    }
    for url in [
        "file:///temp",
        "ftp://localhost",
        "http://example.invalid",
        "http://localhost.invalid",
        "http://127.0.0.1@evil.invalid",
        "http://[::1]evil.invalid",
        "http://localhost:77:33",
        "http://localhost:0",
        "http://localhost%2Fevil.invalid",
        "https://",
        "https://@evil.invalid",
        "https://x\\@evil.invalid",
        "https://host\ninjected",
        "http://[::ffff:192.0.2.1]",
    ] {
        assert!(profile.request(Some(url), None).is_none());
    }
    for name in [
        "Host",
        "content-length",
        "expect",
        "proxy-authorization",
        "Transfer-Encoding",
        "connection",
        "bad:field",
        "",
    ] {
        assert!(
            ModelCatalog::new("https://example.invalid", "", &[(name, "a")])
                .request(None, None)
                .is_none()
        );
    }
    assert!(profile.request(None, Some("x\r\ninjected")).is_none());
    assert!(
        ModelCatalog::new("https://example.invalid", "", &[("X-Test", "ab\ncd")])
            .request(None, None)
            .is_none()
    );
}

fn get(status: u16, bytes: Vec<u8>, auth: bool) -> Option<Vec<String>> {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1/", listener.local_addr().unwrap());
    let trap = TcpListener::bind("127.0.0.1:0").unwrap();
    trap.set_nonblocking(true).unwrap();
    let addr = trap.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let start = Instant::now();
        let mut socket = loop {
            if let Ok((s, _)) = listener.accept() {
                break s;
            }
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(5));
        };
        // On macOS accept inherits nonblocking mode. The 2 MiB boundary
        // response can fill the send buffer before the client drains it.
        socket.set_nonblocking(false).unwrap();
        socket
            .set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut r = BufReader::new(&socket);
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            assert!(r.read_line(&mut head).unwrap() > 0);
        }
        assert!(head.starts_with("GET /v1/models HTTP/"));
        assert!(header(&head, "authorization") == auth.then_some("Bearer dummy-test"));
        assert!(header(&head, "accept") == Some("application/json"));
        assert!(header(&head, "user-agent") == Some(if auth { "profile" } else { "waing" }));
        assert!(header(&head, "x-test") == auth.then_some("yes"));
        write!(socket,"HTTP/1.1 {status} Reply\r\nLocation: http://{addr}/other\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",bytes.len()).unwrap();
        let sent = socket.write_all(&bytes);
        if status == 200 && bytes.len() <= MOST {
            sent.expect("the fake must send the entire in-limit response");
        }
    });
    let headers: &[(&str, &str)] = if auth {
        &[
            ("X-Test", "yes"),
            ("user-AGENT", "profile"),
            ("X-Api-Key", "local-probe"),
            ("X-Client-Secret", "profile-marker"),
            ("Cookie", "first=cookie-marker; second=other-marker"),
        ]
    } else {
        &[]
    };
    let found =
        ModelCatalog::new(&url, "", headers).fetch_models(None, auth.then_some("dummy-test"));
    server.join().unwrap();
    assert!(trap.accept().is_err());
    found
}

#[test]
fn catalog_get_is_bounded_and_best_effort() {
    assert!(
        get(
            200,
            br#"{"data":[{"id":"a"},null,{"id":2},{"id":"b"},{"id":"a"}]}"#.to_vec(),
            true
        ) == Some(vec!["a".into(), "b".into(), "a".into()])
    );
    let mut exact = b"[]".to_vec();
    exact.resize(2 * 1024 * 1024, b' ');
    assert!(get(200, exact.clone(), false) == Some(vec![]));
    exact.push(b' ');
    assert!(get(200, exact, false).is_none());
    for (status, body) in [
        (200, "{}"),
        (200, "broken"),
        (307, "[]"),
        (400, "[]"),
        (200, r#"[{"id":"dummy-test"}]"#),
        (200, r#"[{"id":"local-probe"}]"#),
        (200, r#"[{"id":"profile-marker"}]"#),
        (200, r#"[{"id":"cookie-marker"}]"#),
        (200, r#"[{"id":"other-marker"}]"#),
    ] {
        assert!(get(status, body.as_bytes().to_vec(), true).is_none());
    }
}

#[test]
fn catalog_offline_sends_nothing() {
    const CHILD: &str = "WPSUB_MODELS_TEST";
    if std::env::var_os(CHILD).is_none() {
        let ok = Command::new(std::env::current_exe().unwrap())
            .arg(std::thread::current().name().unwrap())
            .arg("--exact")
            .env_clear()
            .env(CHILD, "1")
            .env("WAING_OFFLINE", "1")
            .status()
            .unwrap();
        assert!(ok.success());
        return;
    }
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    server.set_nonblocking(true).unwrap();
    let url = format!("http://{}", server.local_addr().unwrap());
    assert!(
        ModelCatalog::new(&url, "", &[])
            .fetch_models(None, None)
            .is_none()
    );
    assert!(server.accept().is_err());
}
