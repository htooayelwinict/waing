//! One direct synchronous WebSocket. No redirect loop, proxy, URL-bearing
//! diagnostic or externally configurable TLS connector.
use crate::{Origin, PollError};
use PollError::Unavailable;
use std::{
    io::ErrorKind,
    net::{TcpStream, ToSocketAddrs},
    time::{Duration, Instant},
};
use tungstenite::{
    Error, Message, WebSocket, client_tls_with_config, protocol::WebSocketConfig,
    stream::MaybeTlsStream,
};

const LIMIT: usize = 1 << 20;
const TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) enum Frame {
    Text(String),
    Binary(Vec<u8>),
}
pub(crate) struct Socket(WebSocket<MaybeTlsStream<TcpStream>>, Option<u16>);

/// A discovered endpoint must belong to the fixed socket host set for this
/// provider. A loopback REST fake may only discover another loopback fake.
pub fn allowed_url(url: &str, origin: &Origin, hosts: &[&str]) -> bool {
    destination(url, origin, hosts).is_some()
}
fn destination<'a>(url: &'a str, origin: &Origin, hosts: &[&str]) -> Option<(&'a str, u16)> {
    if url.len() > 8192 || !url.bytes().all(|b| b.is_ascii_graphic()) || url.contains(['#', '\\']) {
        return None;
    }
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split_once('/')?.0;
    match origin {
        Origin::Provider(_) if scheme == "wss" && hosts.contains(&authority) => {
            Some((authority, 443))
        }
        Origin::Loopback(_) if scheme == "ws" => {
            let port = authority.strip_prefix("127.0.0.1:")?;
            if !port.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(("127.0.0.1", port.parse::<u16>().ok().filter(|p| *p != 0)?))
        }
        _ => None,
    }
}

impl Socket {
    pub(crate) fn connect(url: &str, origin: &Origin, hosts: &[&str]) -> Result<Self, PollError> {
        let target = destination(url, origin, hosts).ok_or(Unavailable)?;
        let start = Instant::now();
        let stream = target
            .to_socket_addrs()
            .map_err(|_| Unavailable)?
            .take(8)
            .find_map(|addr| {
                TcpStream::connect_timeout(&addr, TIMEOUT.checked_sub(start.elapsed())?).ok()
            })
            .ok_or(Unavailable)?;
        stream
            .set_read_timeout(Some(TIMEOUT))
            .map_err(|_| Unavailable)?;
        stream
            .set_write_timeout(Some(TIMEOUT))
            .map_err(|_| Unavailable)?;
        let config = WebSocketConfig::default()
            .max_message_size(Some(LIMIT))
            .max_frame_size(Some(LIMIT))
            .write_buffer_size(0)
            .max_write_buffer_size(LIMIT + 1024);
        // The lower level handshake returns 3xx as errors. A TLS failure
        // never falls back to a plain connection or an alternate origin.
        let (socket, _) =
            client_tls_with_config(url, stream, Some(config), None).map_err(|_| Unavailable)?;
        Ok(Self(socket, None))
    }
    /// Preserve a gateway disposition without retaining arbitrary reason text.
    pub(crate) fn close_code(&self) -> Option<u16> {
        self.1
    }
    fn stream(&self) -> Result<&TcpStream, PollError> {
        match self.0.get_ref() {
            MaybeTlsStream::Plain(s) => Ok(s),
            MaybeTlsStream::NativeTls(s) => Ok(s.get_ref()),
            _ => Err(Unavailable),
        }
    }
    pub(crate) fn send(&mut self, frame: Frame) -> Result<(), PollError> {
        let message = match frame {
            Frame::Text(s) => Message::Text(s.into()),
            Frame::Binary(b) => Message::Binary(b.into()),
        };
        if message.len() > LIMIT {
            return Err(Unavailable);
        }
        self.0.send(message).map_err(|_| Unavailable)
    }
    pub(crate) fn read(&mut self, wait: Duration) -> Result<Option<Frame>, PollError> {
        let start = Instant::now();
        let budget = wait.clamp(Duration::from_millis(1), Duration::from_secs(600));
        for _ in 0..32 {
            let Some(left) = budget.checked_sub(start.elapsed()) else {
                return Ok(None);
            };
            self.stream()?
                .set_read_timeout(Some(left.max(Duration::from_millis(1))))
                .map_err(|_| Unavailable)?;
            match self.0.read() {
                Ok(Message::Text(text)) => return Ok(Some(Frame::Text(text.to_string()))),
                Ok(Message::Binary(bytes)) => return Ok(Some(Frame::Binary(bytes.to_vec()))),
                Ok(Message::Ping(_)) => self.0.flush().map_err(|_| Unavailable)?,
                Ok(Message::Pong(_)) => continue,
                Ok(Message::Close(frame)) => {
                    self.1 = frame.map(|f| u16::from(f.code));
                    return Err(Unavailable);
                }
                Err(Error::Io(e))
                    if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
                {
                    return Ok(None);
                }
                _ => return Err(Unavailable),
            }
        }
        Err(Unavailable)
    }
}
