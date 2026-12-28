//! The service owns the loopback flow and performs the exchange once.
//! Only a short-lived local start address goes to the desktop opener.
use super::*;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    process::{Command, Stdio},
};
use waing_connectors::google::{Error, consent::Flow};

pub(super) fn begin(
    owner: &Arc<Mutex<State>>,
    s: &mut State,
    h: &Host,
    address: &str,
    setup: &str,
    remember: bool,
) -> Result<Value> {
    if s.pending.is_some() {
        return Err(fault("host_busy"));
    }
    let (_, client) = s
        .setup
        .as_ref()
        .filter(|(run, _)| run == setup)
        .ok_or_else(stale)?;
    let client = client.clone();
    let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|_| held())?;
    listener.set_nonblocking(true).map_err(|_| held())?;
    let port = listener.local_addr().map_err(|_| held())?.port();
    let (mut flow, prompt) = if remember {
        Flow::remember_inbox(client.id(), port, address)
    } else {
        Flow::start_for_actions(client.id(), port, address, &[WATCH])
    }
    .map_err(|_| invalid())?;
    let pending = (prompt.flow_id.clone(), address.to_owned());
    let run = pending.clone();
    let owner = Arc::downgrade(owner);
    let host = h.clone();
    let epoch = host.lifecycle(|t| {
        schema(t)?;
        t.query_row(
            "SELECT revision FROM google_epoch WHERE singleton=1",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map_err(db)
    })?;
    std::thread::Builder::new()
        .spawn(move || {
            let current = || {
                owner.upgrade().is_some_and(|o| {
                    o.lock()
                        .is_ok_and(|s| !s.stopped && s.pending.as_ref() == Some(&run))
                })
            };
            let login = || -> Result<()> {
                if !current() {
                    return Err(stale());
                }
                let start = format!("/start/{}", id()?);
                #[cfg(target_os = "macos")]
                let opener = "/usr/bin/open";
                #[cfg(target_os = "linux")]
                let opener = "/usr/bin/xdg-open";
                let mut child = Command::new(opener)
                    .arg(format!("http://127.0.0.1:{port}{start}"))
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                    .map_err(|_| held())?;
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                let callback =
                    listen(listener, &start, &prompt.authorize_url, prompt.ttl, current)?;
                let code = flow.callback(&run.0, &callback).map_err(|_| invalid())?;
                if !current() {
                    return Err(stale());
                }
                let before = Instant::now();
                let (session, scopes, subject, ttl, refresh) = client
                    .exchange_once(code, |form| {
                        if remember {
                            WorkspaceSession::remembered_inbox(form, &run.1, None)
                                .map(|(s, g, u, t, r)| (s, g, u, t, Some(r)))
                        } else {
                            WorkspaceSession::exchange_inbox(form, &run.1)
                                .map(|(s, g, u, t)| (s, g, u, t, None))
                        }
                        .map_err(|_| Error::Denied)
                    })
                    .map_err(|_| held())?;
                let grant = InboxGrant::verify(&subject, &run.1, &scopes).map_err(|_| held())?;
                if !current() {
                    return Err(stale());
                }
                let slot = refresh
                    .as_deref()
                    .map(|r| vault::save(&host, &run.1, &client, &subject, r))
                    .transpose()?;
                let result = (|| {
                    let owner = owner.upgrade().ok_or_else(stale)?;
                    let mut s = owner.lock().map_err(|_| storage())?;
                    if s.pending.as_ref() != Some(&run) || s.stopped {
                        return Err(stale());
                    }
                    let mut sessions = host.google_sessions.lock().map_err(|_| storage())?;
                    flow.publish_for_actions(&run.0, Some(&run.1), &scopes, || {
                        let until = before + Duration::from_secs(ttl.saturating_sub(15));
                        let generation = s
                            .publish(
                                &host,
                                grant,
                                client.id(),
                                until,
                                Some(epoch),
                                slot.as_deref(),
                            )
                            .map_err(|_| Error::Denied)?;
                        sessions.insert(run.1.clone(), (generation, Arc::new(session)));
                        Ok(())
                    })
                    .map_err(|_| held())
                })();
                if result.is_err()
                    && let Some(slot) = slot
                {
                    let _ = vault::abandon(&host, &slot);
                }
                result
            };
            let failed = login().is_err();
            if let Some(o) = owner.upgrade()
                && let Ok(mut state) = o.lock()
                && state.pending.as_ref() == Some(&run)
            {
                state.pending = None;
                state.failed = failed.then(|| run.1.clone());
            }
        })
        .map_err(|_| held())?;
    s.pending = Some(pending);
    s.failed = None;
    Ok(json!({"account":"awaiting_consent","expiresIn":300}))
}

fn listen(
    listener: TcpListener,
    start: &str,
    url: &str,
    ttl: Duration,
    current: impl Fn() -> bool,
) -> Result<String> {
    let deadline = Instant::now() + ttl;
    let addr = listener.local_addr().map_err(|_| held())?;
    let mut started = false;
    while Instant::now() < deadline && current() {
        let (mut stream, peer) = match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
            Err(_) => return Err(held()),
            Ok(pair) => pair,
        };
        if !peer.ip().is_loopback() {
            continue;
        }
        // On macOS an accepted socket inherits the listener's nonblocking
        // mode. Wait for a bounded HTTP request even if the first packet
        // arrives after accept.
        stream.set_nonblocking(false).map_err(|_| held())?;
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .map_err(|_| held())?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .map_err(|_| held())?;
        let mut request = String::new();
        let mut input = BufReader::new((&stream).take(12288));
        let until = Instant::now() + Duration::from_secs(2);
        while !request.ends_with("\r\n\r\n") && Instant::now() < until {
            if !matches!(input.read_line(&mut request),Ok(n) if n>0) {
                break;
            }
        }
        if !request.ends_with("\r\n\r\n")
            || !request
                .lines()
                .any(|line| line.eq_ignore_ascii_case(&format!("Host: {addr}")))
        {
            continue;
        }
        let Some(path) = request
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("GET "))
            .and_then(|l| l.strip_suffix(" HTTP/1.1"))
        else {
            continue;
        };
        let headers =
            "Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close";
        if !started && path == start {
            started = true;
            write!(
                stream,
                "HTTP/1.1 302 Found\r\n{headers}\r\nLocation: {url}\r\n\r\n"
            )
            .map_err(|_| held())?;
        } else if started && path.starts_with("/google/callback?") {
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\n{headers}\r\nContent-Type: text/plain\r\n\r\nCheck waing google status. You can close this window."
            );
            return Ok(format!("http://{addr}{path}"));
        } else {
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nConnection: close\r\n\r\n");
        }
    }
    Err(stale())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpStream;

    #[test]
    fn browser_redirect_is_loopback_only_and_returns_no_callback_data() {
        let socket = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        socket.set_nonblocking(true).unwrap();
        let addr = socket.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            listen(
                socket,
                "/start/test",
                "https://example.invalid/consent",
                Duration::from_secs(5),
                || true,
            )
        });
        let send = |path: &str| {
            let mut s = TcpStream::connect(addr).unwrap();
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            std::thread::sleep(Duration::from_millis(150));
            write!(s, "GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
            let mut response = String::new();
            s.read_to_string(&mut response).unwrap();
            response
        };
        assert!(send("/google/callback?code=early").starts_with("HTTP/1.1 404"));
        let redirect = send("/start/test");
        assert!(
            redirect.starts_with("HTTP/1.1 302")
                && redirect.contains("Location: https://example.invalid/consent")
        );
        assert!(send("/start/test").starts_with("HTTP/1.1 404"));
        let path = "/google/callback?code=fixture-value&state=fixture-state";
        let response = send(path);
        assert!(
            response.starts_with("HTTP/1.1 200")
                && response.contains("no-store")
                && !response.contains("fixture")
        );
        assert_eq!(
            handle.join().unwrap().unwrap(),
            format!("http://{addr}{path}")
        );
    }
}
