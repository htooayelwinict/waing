//! The loopback listener that receives the browser redirect after sign-in.
//! Pages never repeat the code, the state or the provider's error text.
use super::{SignInUi, codec::param};
use std::{
    io::{Read, Write},
    net::{IpAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

pub(super) enum Outcome {
    Code(String),
    Denied,
    /// No usable redirect arrived in time, or the listener could not start.
    Nothing,
}
pub(super) struct Callback {
    listener: TcpListener,
    path: &'static str,
    state: String,
}
impl Callback {
    /// `None` when the port is taken or the host is not loopback; the paste
    /// fallback still works, as in the reference.
    pub(super) fn start(host: &str, port: u16, path: &'static str, state: &str) -> Option<Self> {
        let ip: IpAddr = host.parse().ok()?;
        if !ip.is_loopback() {
            return None;
        }
        let listener = TcpListener::bind((ip, port)).ok()?;
        listener.set_nonblocking(true).ok()?;
        Some(Self {
            listener,
            path,
            state: state.into(),
        })
    }
    pub(super) fn redirect_uri(&self) -> Option<String> {
        let port = self.listener.local_addr().ok()?.port();
        Some(format!("http://localhost:{port}{}", self.path))
    }
    pub(super) fn wait(&self, wait_ms: u64, ui: &dyn SignInUi) -> Outcome {
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        while Instant::now() < deadline && !ui.cancelled() {
            match self.listener.accept() {
                Ok((stream, _)) => {
                    // One connection gets at most a second of the remaining wait.
                    let limit = deadline.min(Instant::now() + Duration::from_secs(1));
                    if let Some(outcome) = self.serve(stream, limit, ui) {
                        return outcome;
                    }
                }
                Err(_) => std::thread::sleep(Duration::from_millis(20)),
            }
        }
        Outcome::Nothing
    }
    fn serve(&self, mut stream: TcpStream, limit: Instant, ui: &dyn SignInUi) -> Option<Outcome> {
        let _ = stream.set_nonblocking(false);
        let mut head = Vec::new();
        let mut chunk = [0u8; 1024];
        while !head.windows(4).any(|w| w == b"\r\n\r\n") && head.len() < 16 * 1024 {
            let left = limit.saturating_duration_since(Instant::now());
            if left.is_zero() || ui.cancelled() {
                return None;
            }
            let _ = stream.set_read_timeout(Some(left.min(Duration::from_millis(100))));
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => break,
            }
        }
        let line = head.split(|b| *b == b'\r').next().unwrap_or_default();
        let line = String::from_utf8_lossy(line);
        let mut parts = line.split(' ');
        let target = match (parts.next(), parts.next()) {
            (Some("GET"), Some(target)) => target,
            _ => return reply(stream, 400, "The sign-in request was not understood.", None),
        };
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        if path != self.path {
            return reply(stream, 404, "This page is not part of the sign-in.", None);
        }
        let ours = param(query, "state").as_deref() == Some(self.state.as_str());
        if param(query, "error").is_some() {
            return if ours {
                reply(
                    stream,
                    400,
                    "Sign-in was declined. You can close this window.",
                    Some(Outcome::Denied),
                )
            } else {
                reply(
                    stream,
                    400,
                    "This sign-in does not belong to Waing.",
                    None,
                )
            };
        }
        match param(query, "code").filter(|c| !c.is_empty()) {
            Some(code) if ours => reply(
                stream,
                200,
                "Waing sign-in is complete. You can close this window.",
                Some(Outcome::Code(code)),
            ),
            _ => reply(
                stream,
                400,
                "The code is missing or does not belong to this sign-in.",
                None,
            ),
        }
    }
}
fn reply(
    mut stream: TcpStream,
    status: u16,
    message: &str,
    outcome: Option<Outcome>,
) -> Option<Outcome> {
    let body = format!(
        "<!doctype html><meta charset=utf-8><title>Waing authentication</title><p>{message}</p>"
    );
    let _ = write!(
        stream,
        "HTTP/1.1 {status} {}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\n\r\n{body}",
        if status == 200 { "OK" } else { "Error" },
        body.len()
    );
    let _ = stream.flush();
    outcome
}
