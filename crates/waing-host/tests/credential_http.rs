//! The sign-in HTTP client against a local server: what is sent, what comes
//! back, what is refused, and that nothing it handles can reach an error text.
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
};
use waing_host::credentials::{Http, HttpRequest, HttpResponse, Method, TransportFailed};
use waing_host::openai::CredentialHttp;

const FORM: (&str, &str) = ("Content-Type", "application/x-www-form-urlencoded");
/// Not credentials: made up for these tests.
const BEARER: &str = "synthetic-bearer-0123456789";
const REFRESH: &str = "synthetic-refresh-abcdefghij";
const ECHOED: &str = "synthetic-echoed-zyxwvutsrq";

/// Each connection gets the next reply, written as it is. What arrived is kept.
struct Server {
    port: u16,
    seen: Arc<Mutex<Vec<(String, Vec<u8>)>>>,
}
impl Server {
    fn new(replies: Vec<Vec<u8>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = Arc::new(Mutex::new(vec![]));
        let log = seen.clone();
        std::thread::spawn(move || {
            for reply in replies {
                let Ok((mut socket, _)) = listener.accept() else {
                    return;
                };
                let (mut head, mut byte) = (vec![], [0]);
                while !head.ends_with(b"\r\n\r\n") {
                    if socket.read_exact(&mut byte).is_err() {
                        return;
                    }
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap();
                let length: usize = head
                    .to_lowercase()
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: ")?.parse().ok())
                    .unwrap_or(0);
                let mut body = vec![0; length];
                socket.read_exact(&mut body).unwrap();
                log.lock().unwrap().push((head, body));
                let _ = socket.write_all(&reply);
            }
        });
        Self { port, seen }
    }
    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
    fn seen(&self) -> Vec<(String, Vec<u8>)> {
        self.seen.lock().unwrap().clone()
    }
    fn client(&self) -> CredentialHttp {
        CredentialHttp::loopback(self.port).unwrap()
    }
}
fn reply(status: &str, body: &[u8]) -> Vec<u8> {
    let mut out = format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}
fn request(method: Method, url: String, headers: &[(&str, &str)], body: &[u8]) -> HttpRequest {
    HttpRequest {
        method,
        url,
        headers: headers.iter().map(|(k, v)| ((*k).into(), (*v).into())).collect(),
        body: body.to_vec(),
    }
}
fn header<'a>(head: &'a str, name: &str) -> Vec<&'a str> {
    head.lines()
        .skip(1)
        .filter_map(|l| l.split_once(':'))
        .filter(|(n, _)| n.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.trim())
        .collect()
}
fn shown(result: &Result<HttpResponse, TransportFailed>) -> String {
    format!("{result:?} {result:#?}")
}

#[test]
fn a_get_and_a_post_arrive_as_they_were_given() {
    let server = Server::new(vec![
        reply("200 OK", br#"{"ok":1}"#),
        reply("200 OK", br#"{"ok":2}"#),
        reply("200 OK", br#"{"ok":3}"#),
    ]);
    let client = server.client();

    let bearer = format!("Bearer {BEARER}");
    let got = client
        .send(&request(
            Method::Get,
            server.url("/userinfo?x=1"),
            &[("Authorization", &bearer), ("Accept", "application/json")],
            b"",
        ))
        .unwrap();
    assert_eq!((got.status, got.body.as_slice()), (200, &br#"{"ok":1}"#[..]));

    let form = format!("grant_type=refresh_token&refresh_token={REFRESH}");
    let got = client
        .send(&request(
            Method::Post,
            server.url("/oauth/token"),
            &[("Content-Type", "application/x-www-form-urlencoded")],
            form.as_bytes(),
        ))
        .unwrap();
    assert_eq!(got.body, br#"{"ok":2}"#);

    // A JSON body, with a zero byte to show the size is sent, not a C string.
    let json = b"{\"code\":\"a\0b\"}";
    let got = client
        .send(&request(
            Method::Post,
            server.url("/device"),
            &[("Content-Type", "application/json"), ("X-Empty", "")],
            json,
        ))
        .unwrap();
    assert_eq!(got.body, br#"{"ok":3}"#);

    let seen = server.seen();
    let (head, body) = &seen[0];
    assert!(head.starts_with("GET /userinfo?x=1 HTTP/1.1\r\n"), "{head}");
    assert_eq!(header(head, "authorization"), [bearer.as_str()]);
    assert_eq!(header(head, "accept"), ["application/json"]);
    assert!(header(head, "content-type").is_empty() && header(head, "content-length").is_empty());
    assert!(body.is_empty());

    let (head, body) = &seen[1];
    assert!(head.starts_with("POST /oauth/token HTTP/1.1\r\n"), "{head}");
    assert_eq!(header(head, "content-type"), ["application/x-www-form-urlencoded"]);
    assert_eq!(body, form.as_bytes());

    let (head, body) = &seen[2];
    assert_eq!(header(head, "content-type"), ["application/json"]);
    assert_eq!(header(head, "x-empty"), [""]);
    assert_eq!(body, json);
    for (head, _) in &seen {
        // Nothing of a model call's framing, no 100-continue wait, no proxy talk.
        assert!(header(head, "expect").is_empty(), "{head}");
        assert_ne!(header(head, "accept"), ["text/event-stream"], "{head}");
        assert!(header(head, "proxy-connection").is_empty(), "{head}");
        assert!(header(head, "cookie").is_empty(), "{head}");
    }
}

#[test]
fn an_answer_of_any_status_comes_back_whole_and_is_asked_for_once() {
    // Larger than the 64 KiB a model refusal keeps.
    let long = vec![b'e'; 200 * 1024];
    for (status, code, body) in [
        ("201 Created", 201, &b"{}"[..]),
        ("204 No Content", 204, &b""[..]),
        ("400 Bad Request", 400, &br#"{"error":"authorization_pending"}"#[..]),
        ("401 Unauthorized", 401, &br#"{"error":"invalid_grant"}"#[..]),
        ("403 Forbidden", 403, &long[..]),
        ("429 Too Many Requests", 429, &br#"{"error":"slow_down"}"#[..]),
        ("500 Internal Server Error", 500, &b"oops"[..]),
        ("503 Service Unavailable", 503, &b""[..]),
    ] {
        // A second reply waits for a second request that must never come.
        let server = Server::new(vec![reply(status, body), reply("200 OK", b"again")]);
        let got = server
            .client()
            .send(&request(Method::Post, server.url("/token"), &[FORM], b"a=b"))
            .unwrap();
        assert_eq!(got.status, code);
        assert_eq!(got.body, body, "{status}");
        assert_eq!(server.seen().len(), 1, "{status}: sent once");
    }
}

#[test]
fn a_redirect_is_returned_and_not_followed() {
    let elsewhere = Server::new(vec![reply("200 OK", b"followed")]);
    let location = elsewhere.url("/stolen");
    let moved = format!(
        "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
    );
    let server = Server::new(vec![moved.into_bytes()]);
    let bearer = format!("Bearer {BEARER}");
    let got = server
        .client()
        .send(&request(Method::Get, server.url("/me"), &[("Authorization", &bearer)], b""))
        .unwrap();
    assert_eq!(got.status, 302);
    assert!(elsewhere.seen().is_empty(), "the credential did not travel on");
}

#[test]
fn only_https_goes_out_and_a_local_client_reaches_only_its_port() {
    let server = Server::new(vec![reply("200 OK", b"reached")]);
    let other = Server::new(vec![reply("200 OK", b"reached")]);
    let port = server.port;
    let get = |client: &CredentialHttp, url: String| {
        client.send(&request(Method::Get, url, &[], b"")).is_err()
    };
    // The client for real providers sends nothing in the clear, wherever to.
    let real = CredentialHttp::new();
    for url in [
        server.url("/"),
        format!("http://localhost:{port}/"),
        format!("HTTP://127.0.0.1:{port}/"),
        format!("ftp://127.0.0.1:{port}/"),
        format!("file:///etc/hosts"),
        format!("https://user:pass@127.0.0.1:{port}/"),
        format!("https://127.0.0.1:{port}/a b"),
        format!("https://127.0.0.1:{port}/\r\nX: y"),
        "https://".into(),
        String::new(),
    ] {
        assert!(get(&real, url.clone()), "{url:?}");
    }
    // The test client reaches its own port and nothing else.
    let local = server.client();
    for url in [
        other.url("/"),
        format!("https://127.0.0.1:{port}/"),
        format!("http://localhost:{port}/"),
        format!("http://127.0.0.1:{port}@127.0.0.1:{}/", other.port),
        format!("http://127.0.0.1:{port}.example.com/"),
        format!("http://127.0.0.1:{}{port}/", ""),
        format!("http://127.0.0.1:1{port}/"),
        "https://example.com/".into(),
    ]
    .into_iter()
    .filter(|url| *url != server.url("/"))
    {
        assert!(get(&local, url.clone()), "{url:?}");
    }
    assert!(CredentialHttp::loopback(0).is_err());
    assert!(server.seen().is_empty() && other.seen().is_empty(), "nothing arrived anywhere");
    // And the one allowed address does answer.
    assert!(!get(&local, server.url("/")));
    assert_eq!(server.seen().len(), 1);
}

#[test]
fn a_request_that_could_smuggle_a_header_or_a_get_with_a_body_is_not_sent() {
    let server = Server::new(vec![reply("200 OK", b"reached")]);
    let client = server.client();
    for header in [
        ("X-A", "b\r\nAuthorization: Bearer injected"),
        ("X-A", "b\nC: d"),
        ("X-A\r\nC", "d"),
        ("X A", "b"),
        ("", "b"),
        ("X-A:", "b"),
        ("X-A", "b\0c"),
        // The transport's own: how the request is framed and where it goes.
        ("Expect", "100-continue"),
        ("expect", ""),
        ("Content-Length", "1"),
        ("Transfer-Encoding", "chunked"),
        ("Host", "example.com"),
        ("Connection", "keep-alive"),
        ("Proxy-Authorization", "Basic eDp5"),
    ] {
        let sent = client.send(&request(Method::Post, server.url("/"), &[FORM, header], b"x"));
        assert!(sent.is_err(), "{header:?}");
    }
    assert!(client.send(&request(Method::Get, server.url("/"), &[], b"body")).is_err());
    // A body with no type would go out as a form by libcurl's own choice.
    assert!(client.send(&request(Method::Post, server.url("/"), &[], b"x")).is_err());
    let large = vec![b'x'; 1024 * 1024 + 1];
    assert!(client.send(&request(Method::Post, server.url("/"), &[FORM], &large)).is_err());
    assert!(server.seen().is_empty());
}

#[test]
fn an_answer_that_is_too_large_or_cut_off_is_a_failure_not_a_part() {
    let most = 1024 * 1024;
    for status in ["200 OK", "400 Bad Request"] {
        // Exactly the limit comes back whole.
        let server = Server::new(vec![reply(status, &vec![b'a'; most])]);
        let got = server.client().send(&request(Method::Get, server.url("/"), &[], b"")).unwrap();
        assert_eq!(got.body.len(), most, "{status}");
        // One byte more does not come back at all.
        let server = Server::new(vec![reply(status, &vec![b'a'; most + 1])]);
        let got = server.client().send(&request(Method::Get, server.url("/"), &[], b""));
        assert!(got.is_err(), "{status}");
        // A body whose end only the closing of the connection marks: a cut
        // would look the same, so it is not taken for an answer.
        let unframed = format!("HTTP/1.1 {status}\r\nConnection: close\r\n\r\n{ECHOED}").into_bytes();
        let server = Server::new(vec![unframed]);
        let got = server.client().send(&request(Method::Get, server.url("/"), &[], b""));
        assert!(got.is_err(), "{status}");
        // In chunks it is whole.
        let chunked = format!(
            "HTTP/1.1 {status}\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n5\r\nhello\r\n0\r\n\r\n"
        );
        let server = Server::new(vec![chunked.into_bytes()]);
        let got = server.client().send(&request(Method::Get, server.url("/"), &[], b"")).unwrap();
        assert_eq!(got.body, b"hello", "{status}");
        // A body that ends before its stated length.
        let cut = format!("HTTP/1.1 {status}\r\nContent-Length: 100\r\n\r\n{ECHOED}").into_bytes();
        let server = Server::new(vec![cut]);
        let got = server.client().send(&request(Method::Get, server.url("/"), &[], b""));
        assert!(got.is_err(), "{status}");
        assert!(!shown(&got).contains(ECHOED));
    }
}

/// An authorization header, a token in a form body and a token in an error body
/// are in no text this client can produce, whatever the outcome.
#[test]
fn no_outcome_puts_a_credential_into_any_text() {
    let bearer = format!("Bearer {BEARER}");
    let form = format!("grant_type=refresh_token&refresh_token={REFRESH}");
    let echo = format!(r#"{{"error":"invalid_grant","error_description":"token {ECHOED} was revoked"}}"#);
    let headers = [("Authorization", bearer.as_str())];
    let headers = [headers[0], FORM];
    let ask = |url: String| request(Method::Post, url, &headers, form.as_bytes());
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let mut texts = vec![];
    // A refusal that echoes a token; a success that carries one; no status line;
    // a connection that is closed at once; nobody listening; a URL that is refused.
    for replies in [
        vec![reply("401 Unauthorized", echo.as_bytes())],
        vec![reply("200 OK", echo.as_bytes())],
        vec![format!("garbage {ECHOED}\r\n\r\n").into_bytes()],
        vec![vec![]],
    ] {
        let server = Server::new(replies);
        let result = server.client().send(&ask(server.url("/token")));
        if let Ok(answer) = &result {
            // The caller gets the body itself, to read the error from.
            assert_eq!(answer.body, echo.as_bytes());
        }
        texts.push(shown(&result));
        assert_eq!(server.seen().len(), 1);
    }
    let nobody = CredentialHttp::loopback(closed).unwrap();
    let url = format!("http://127.0.0.1:{closed}/token");
    texts.push(shown(&nobody.send(&ask(url.clone()))));
    texts.push(shown(&CredentialHttp::new().send(&ask(url.clone()))));
    texts.push(format!("{:?}", ask(url)));
    texts.push(format!("{:?} {:?}", CredentialHttp::new(), nobody));
    assert_eq!(texts.len(), 8);
    for text in &texts {
        for secret in [BEARER, REFRESH, ECHOED, "Bearer", "refresh_token"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }
    assert!(texts[4].contains("TransportFailed") && texts[5].contains("TransportFailed"));
}

#[test]
fn a_post_without_a_body_is_a_post_of_nothing() {
    let server = Server::new(vec![reply("200 OK", b"ok")]);
    let got = server.client().send(&request(Method::Post, server.url("/revoke"), &[], b"")).unwrap();
    assert_eq!(got.body, b"ok");
    let (head, body) = &server.seen()[0];
    assert!(head.starts_with("POST /revoke HTTP/1.1\r\n"), "{head}");
    assert_eq!(header(head, "content-length"), ["0"]);
    assert!(body.is_empty());
}

/// Run inside the child process of the test below, and only there.
#[test]
fn child_sends_with_proxies_set() {
    let Ok(ports) = std::env::var("CREDENTIAL_HTTP_CHILD") else {
        return;
    };
    let mut ports = ports.split(',').map(|p| p.parse::<u16>().unwrap());
    let (port, closed) = (ports.next().unwrap(), ports.next().unwrap());
    let bearer = format!("Bearer {BEARER}");
    let form = format!("grant_type=refresh_token&refresh_token={REFRESH}");
    let headers = [("Authorization", bearer.as_str()), FORM];
    // A refusal that echoes a token, a cut answer, and nobody listening.
    for (port, path) in [(port, "/refused"), (port, "/cut"), (closed, "/nobody")] {
        let client = CredentialHttp::loopback(port).unwrap();
        let url = format!("http://127.0.0.1:{port}{path}");
        let _ = client.send(&request(Method::Post, url, &headers, form.as_bytes()));
    }
    // HTTPS to a plain server: the handshake fails after the proxy would have been asked.
    let _ = CredentialHttp::new().send(&request(
        Method::Post,
        format!("https://127.0.0.1:{closed}/tls"),
        &headers,
        form.as_bytes(),
    ));
}

/// The environment's proxies are not used, and nothing is written to the
/// process's output, whatever happens to the request.
#[test]
fn ambient_proxies_are_ignored_and_nothing_is_printed() {
    let echo = format!(r#"{{"error":"invalid_grant","error_description":"token {ECHOED} was revoked"}}"#);
    let cut = format!("HTTP/1.1 500 Oops\r\nContent-Length: 500\r\n\r\n{ECHOED}").into_bytes();
    let server = Server::new(vec![reply("401 Unauthorized", echo.as_bytes()), cut]);
    // A proxy would be asked for every request; this one must hear nothing.
    let proxy = TcpListener::bind("127.0.0.1:0").unwrap();
    proxy.set_nonblocking(true).unwrap();
    let address = format!("http://127.0.0.1:{}", proxy.local_addr().unwrap().port());
    let closed = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args(["--exact", "child_sends_with_proxies_set", "--nocapture", "--test-threads=1"])
        .env("CREDENTIAL_HTTP_CHILD", format!("{},{closed}", server.port))
        .env_remove("NO_PROXY")
        .env_remove("no_proxy");
    for name in ["http_proxy", "HTTP_PROXY", "https_proxy", "HTTPS_PROXY", "all_proxy", "ALL_PROXY"] {
        child.env(name, &address);
    }
    let out = child.output().unwrap();
    assert!(out.status.success(), "{:?}", out.status);
    let printed = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(printed.contains("1 passed"), "the child ran its requests: {printed}");
    for secret in [BEARER, REFRESH, ECHOED, "refresh_token", "Authorization", "invalid_grant"] {
        assert!(!printed.contains(secret), "{secret} was printed");
    }
    assert!(proxy.accept().is_err(), "no connection reached the proxy");
    let seen = server.seen();
    assert_eq!(seen.len(), 2, "both requests went straight to the server");
    assert!(seen[0].0.starts_with("POST /refused HTTP/1.1\r\n"), "{}", seen[0].0);
}

/// The final answer's header lines come back, names in lower case, values
/// trimmed, in order, repeats kept; an interim answer's lines do not. An MCP
/// server names its session this way (`Mcp-Session-Id`).
#[test]
fn the_final_answers_headers_come_back_lower_cased_and_in_order() {
    let mut raw = b"HTTP/1.1 100 Continue\r\nX-Interim: no\r\n\r\n".to_vec();
    raw.extend_from_slice(
        b"HTTP/1.1 200 OK\r\nMcp-Session-Id:  session-1 \r\nSET-COOKIE: a=1\r\nSet-Cookie: b=2\r\nX-Empty:\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
    );
    let server = Server::new(vec![raw]);
    let answer = server
        .client()
        .send(&request(Method::Post, server.url("/mcp"), &[FORM], b"x=1"))
        .unwrap();
    assert_eq!((answer.status, answer.body.as_slice()), (200, &b"{}"[..]));
    let pairs: Vec<(&str, &str)> =
        answer.headers.iter().map(|(n, v)| (n.as_str(), v.as_str())).collect();
    assert_eq!(
        pairs,
        [
            ("mcp-session-id", "session-1"),
            ("set-cookie", "a=1"),
            ("set-cookie", "b=2"),
            ("x-empty", ""),
            ("content-length", "2"),
            ("connection", "close"),
        ]
    );
    // A header may hold a session's secret: Debug shows how many, never which.
    let shown = format!("{answer:?}");
    assert!(shown.contains("headers: 6"), "{shown}");
    assert!(!shown.contains("session-1") && !shown.contains("a=1"), "{shown}");
}

/// A refusal's headers come back too, and a line that is not a header a
/// program can use (a name that is no token, a value with a control
/// character or bytes that are not text) is left out, not passed on.
#[test]
fn a_refusals_headers_come_back_and_a_malformed_line_is_left_out() {
    let mut raw = b"HTTP/1.1 404 Not Found\r\nMcp-Session-Id: gone\r\nBad Name: x\r\nX-Control: a\x01b\r\nX-Bytes: \xff\xfe\r\n".to_vec();
    raw.extend_from_slice(b"Content-Length: 0\r\nConnection: close\r\n\r\n");
    let server = Server::new(vec![raw]);
    let answer = server
        .client()
        .send(&request(Method::Get, server.url("/mcp"), &[], b""))
        .unwrap();
    assert_eq!(answer.status, 404);
    let names: Vec<&str> = answer.headers.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["mcp-session-id", "content-length", "connection"]);
}

/// More header lines, or more header bytes, than the bound is a failure, not
/// a part: a caller never gets a list that silently lacks its header.
#[test]
fn an_answer_with_too_many_or_too_large_headers_is_a_failure() {
    let many: String = (0..101).map(|i| format!("X-H{i}: v\r\n")).collect();
    let large = format!("X-Large: {}\r\n", "v".repeat(70 * 1024));
    let fits: String = (0..90).map(|i| format!("X-H{i}: v\r\n")).collect();
    for (lines, ok) in [(many, false), (large, false), (fits, true)] {
        let raw = format!("HTTP/1.1 200 OK\r\n{lines}Content-Length: 0\r\nConnection: close\r\n\r\n");
        let server = Server::new(vec![raw.into_bytes()]);
        let answer = server.client().send(&request(Method::Get, server.url("/x"), &[], b""));
        assert_eq!(answer.is_ok(), ok, "{}", shown(&answer));
    }
}

/// The bounds count every field line of the final answer, usable or not, and
/// never the status line: 100 lines and 64 KiB of them pass, one more of
/// either fails, and lines a program cannot use do not hide behind the filter.
#[test]
fn the_header_bounds_count_every_field_line_and_not_the_status_line() {
    const FIXED: &[u8] = b"Content-Length: 0\r\nConnection: close\r\n";
    let short = |count: usize| -> Vec<u8> {
        (0..count).flat_map(|i| format!("X-H{i}: v\r\n").into_bytes()).collect()
    };
    // One line that brings the field lines to exactly `total` bytes.
    let filled = |total: usize| -> Vec<u8> {
        let mut line = b"X-Fill: ".to_vec();
        line.resize(total - FIXED.len() - 2, b'v');
        line.extend_from_slice(b"\r\n");
        line
    };
    let unusable: Vec<u8> = (0..99).flat_map(|_| b"X-Bytes: \xff\xfe\r\n".to_vec()).collect();
    for (name, lines, ok) in [
        ("100 lines", short(98), true),
        ("101 lines", short(99), false),
        ("101 lines, 99 of them unusable", unusable, false),
        ("65536 bytes", filled(64 * 1024), true),
        ("65537 bytes", filled(64 * 1024 + 1), false),
    ] {
        let mut raw = b"HTTP/1.1 200 OK\r\n".to_vec();
        raw.extend_from_slice(&lines);
        raw.extend_from_slice(FIXED);
        raw.extend_from_slice(b"\r\n");
        let server = Server::new(vec![raw]);
        let answer = server.client().send(&request(Method::Get, server.url("/x"), &[], b""));
        assert_eq!(answer.is_ok(), ok, "{name}: {}", shown(&answer));
    }
}
