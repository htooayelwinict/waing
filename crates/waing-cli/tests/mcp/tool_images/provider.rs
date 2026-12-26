use serde_json::Value;
use std::{
    io::{self, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    os::{fd::AsRawFd, unix::net::UnixStream},
    sync::mpsc::{self, Receiver, Sender},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const HEADER_LIMIT: usize = 32 * 1024;
const BODY_LIMIT: usize = 8 * 1024 * 1024;
const COMPLETION_GRACE: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Accept,
    Header,
    Body,
    Response,
    Completion,
}

#[derive(Debug)]
pub(super) struct Failure {
    request: usize,
    phase: Phase,
    cause: io::Error,
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "provider fixture request {} {:?}: {}",
            self.request, self.phase, self.cause
        )
    }
}

type Outcome = Result<Vec<Value>, Failure>;

pub(super) struct ImageProvider {
    pub(super) port: u16,
    cancel: Option<UnixStream>,
    worker: Option<JoinHandle<()>>,
    result: Receiver<Outcome>,
    phases: Receiver<Phase>,
    deadline: Instant,
}

impl ImageProvider {
    pub(super) fn start(replies: Vec<Vec<Value>>, budget: Duration) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (cancel, wake) = UnixStream::pair().unwrap();
        let (completion, result) = mpsc::channel();
        let (notice, phases) = mpsc::channel();
        let deadline = Instant::now() + budget;
        let worker = thread::spawn(move || {
            let outcome = serve(listener, wake, deadline, replies, &notice);
            let _ = completion.send(outcome);
        });
        Self {
            port,
            cancel: Some(cancel),
            worker: Some(worker),
            result,
            phases,
            deadline,
        }
    }

    pub(super) fn finish(mut self) -> Outcome {
        self.collect(self.deadline + COMPLETION_GRACE)
    }

    fn collect(&mut self, deadline: Instant) -> Outcome {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let outcome = self
            .result
            .recv_timeout(remaining)
            .map_err(|error| Failure {
                request: 0,
                phase: Phase::Completion,
                cause: io::Error::new(
                    match error {
                        mpsc::RecvTimeoutError::Timeout => io::ErrorKind::TimedOut,
                        mpsc::RecvTimeoutError::Disconnected => io::ErrorKind::BrokenPipe,
                    },
                    error,
                ),
            })?;
        self.worker
            .take()
            .unwrap()
            .join()
            .expect("image provider fixture panicked");
        outcome
    }
}

impl Drop for ImageProvider {
    fn drop(&mut self) {
        // Closing the peer wakes accept and any in-flight read or write.
        drop(self.cancel.take());
        if let Some(worker) = self.worker.take() {
            // The worker uses nonblocking sockets and bounded parsing, and
            // all socket readiness waits also watch the cancellation peer.
            // Preserve the original panic if a test is already unwinding.
            let _ = worker.join();
        }
    }
}

fn serve(
    listener: TcpListener,
    wake: UnixStream,
    deadline: Instant,
    replies: Vec<Vec<Value>>,
    notice: &Sender<Phase>,
) -> Outcome {
    let mut bodies = Vec::with_capacity(replies.len());
    let mut phase = Phase::Accept;
    for (index, frames) in replies.into_iter().enumerate() {
        let mut step = |value| {
            phase = value;
            let _ = notice.send(value);
        };
        let result = (|| -> io::Result<Value> {
            step(Phase::Accept);
            let socket = ready_io(&listener, &wake, deadline, libc::POLLIN, || {
                listener.accept()
            })?
            .0;
            socket.set_nonblocking(true)?;
            let mut stream = BufReader::new(Exchange {
                socket,
                wake: &wake,
                deadline,
            });
            step(Phase::Header);
            let length = read_length(&mut stream)?;
            step(Phase::Body);
            let mut body = vec![0; length];
            stream.read_exact(&mut body)?;
            let body = serde_json::from_slice(&body).map_err(invalid)?;
            step(Phase::Response);
            let stream = stream.get_mut();
            stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            )?;
            for frame in frames {
                writeln!(stream, "data: {frame}\n")?;
            }
            Ok(body)
        })();
        bodies.push(result.map_err(|cause| Failure {
            request: index + 1,
            phase,
            cause,
        })?);
    }
    Ok(bodies)
}

fn invalid(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn read_length(stream: &mut impl Read) -> io::Result<usize> {
    let mut header = Vec::new();
    while !header.ends_with(b"\r\n\r\n") {
        if header.len() == HEADER_LIMIT {
            return Err(invalid("provider fixture header exceeded its limit"));
        }
        let mut byte = [0];
        stream.read_exact(&mut byte)?;
        header.push(byte[0]);
    }
    let header = std::str::from_utf8(&header).map_err(invalid)?;
    let length = header
        .lines()
        .filter_map(|line| line.split_once(':'))
        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
        .ok_or_else(|| invalid("provider fixture request has no content length"))?
        .1
        .trim()
        .parse()
        .map_err(invalid)?;
    if length > BODY_LIMIT {
        return Err(invalid("provider fixture body exceeded its limit"));
    }
    Ok(length)
}

struct Exchange<'a> {
    socket: TcpStream,
    wake: &'a UnixStream,
    deadline: Instant,
}

impl Read for Exchange<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        ready_io(&self.socket, self.wake, self.deadline, libc::POLLIN, || {
            (&self.socket).read(buffer)
        })
    }
}

impl Write for Exchange<'_> {
    fn write(&mut self, buffer: &[u8]) -> io::Result<usize> {
        ready_io(
            &self.socket,
            self.wake,
            self.deadline,
            libc::POLLOUT,
            || (&self.socket).write(buffer),
        )
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn ready_io<T>(
    fd: &impl AsRawFd,
    wake: &UnixStream,
    deadline: Instant,
    events: libc::c_short,
    mut operation: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "provider fixture budget expired",
            ));
        }
        let timeout = (remaining.as_millis() + 1).min(i32::MAX as u128) as i32;
        let mut fds = [
            libc::pollfd {
                fd: fd.as_raw_fd(),
                events,
                revents: 0,
            },
            libc::pollfd {
                fd: wake.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        // SAFETY: both descriptors stay owned for the call and fds has two initialized entries.
        let count = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) };
        if count < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if fds[1].revents != 0 {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionAborted,
                "provider fixture cancelled",
            ));
        }
        if fds[0].revents == 0 || Instant::now() >= deadline {
            continue;
        }
        match operation() {
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            result => return result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Shutdown;

    const IO_LIMIT: Duration = Duration::from_secs(2);
    const BODY_PREFIX: &[u8] = b"POST / HTTP/1.1\r\nContent-Length: 2\r\n\r\n{";

    fn send_prefix(server: &ImageProvider, bytes: &[u8]) -> TcpStream {
        let mut socket =
            TcpStream::connect_timeout(&([127, 0, 0, 1], server.port).into(), IO_LIMIT).unwrap();
        socket.set_write_timeout(Some(IO_LIMIT)).unwrap();
        socket.write_all(bytes).unwrap();
        socket
    }

    fn assert_failure(failure: Failure, phase: Phase, kind: io::ErrorKind) {
        assert_eq!(failure.request, 1, "{failure}");
        assert_eq!(failure.phase, phase, "{failure}");
        assert_eq!(failure.cause.kind(), kind, "{failure}");
    }

    fn await_phase(server: &ImageProvider, phase: Phase) {
        let limit = Instant::now() + IO_LIMIT;
        loop {
            let remaining = limit.saturating_duration_since(Instant::now());
            if server.phases.recv_timeout(remaining).unwrap() == phase {
                return;
            }
        }
    }

    #[test]
    fn mcp_local_tool_images_provider_reports_missing_connection() {
        let server = ImageProvider::start(vec![vec![]], Duration::from_millis(100));
        assert_failure(
            server.finish().unwrap_err(),
            Phase::Accept,
            io::ErrorKind::TimedOut,
        );
    }

    #[test]
    fn mcp_local_tool_images_provider_reports_partial_connections() {
        for (prefix, phase) in [
            (&b"POST / HTTP/1.1\r\n"[..], Phase::Header),
            (BODY_PREFIX, Phase::Body),
        ] {
            let server = ImageProvider::start(vec![vec![]], IO_LIMIT);
            let socket = send_prefix(&server, prefix);
            socket.shutdown(Shutdown::Write).unwrap();
            assert_failure(
                server.finish().unwrap_err(),
                phase,
                io::ErrorKind::UnexpectedEof,
            );
        }

        let server = ImageProvider::start(vec![vec![]], IO_LIMIT);
        let stalled = send_prefix(&server, BODY_PREFIX);
        assert_failure(
            server.finish().unwrap_err(),
            Phase::Body,
            io::ErrorKind::TimedOut,
        );
        drop(stalled);
    }

    #[test]
    fn mcp_local_tool_images_provider_cancels_waits() {
        for prefix in [None, Some(BODY_PREFIX)] {
            let mut server = ImageProvider::start(vec![vec![]], Duration::from_secs(30));
            let connection = prefix.map(|bytes| send_prefix(&server, bytes));
            let phase = if connection.is_some() {
                Phase::Body
            } else {
                Phase::Accept
            };
            await_phase(&server, phase);
            drop(server.cancel.take());
            assert_failure(
                server.collect(Instant::now() + IO_LIMIT).unwrap_err(),
                phase,
                io::ErrorKind::ConnectionAborted,
            );
            drop(connection);
        }

        let server = ImageProvider::start(vec![vec![]], Duration::from_secs(30));
        let mut connection = send_prefix(&server, BODY_PREFIX);
        await_phase(&server, Phase::Body);
        let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _server = server;
            panic!("image provider unwind control");
        }))
        .unwrap_err();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"image provider unwind control")
        );
        connection.set_read_timeout(Some(IO_LIMIT)).unwrap();
        match connection.read(&mut [0]) {
            Ok(0) => {}
            Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
            other => panic!("provider socket survived unwind: {other:?}"),
        }
    }
}
