//! A scripted server. A missing answer closes after reading the entire request.
use waing_bots_transport::Origin;
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::Duration,
};

pub fn reply(status: u16, headers: &str, body: &str) -> Option<String> {
    Some(format!(
        "HTTP/1.1 {status} test\r\nConnection: close\r\n{headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    ))
}

pub struct Fake(u16, mpsc::Receiver<String>);
impl Fake {
    pub fn new(answers: Vec<Option<String>>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for answer in answers {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&socket);
                let mut request = String::new();
                while !request.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut request).unwrap() > 0);
                }
                let len = request
                    .lines()
                    .find_map(|l| {
                        l.to_ascii_lowercase()
                            .strip_prefix("content-length: ")?
                            .parse::<u64>()
                            .ok()
                    })
                    .unwrap_or_default();
                reader.take(len).read_to_string(&mut request).unwrap();
                let _ = tx.send(request);
                if let Some(answer) = answer {
                    let _ = socket.write_all(answer.as_bytes());
                }
            }
        });
        Self(port, rx)
    }
    pub fn origin(&self) -> Origin {
        Origin::Loopback(self.0)
    }
    pub fn recv(&self) -> String {
        self.1.recv_timeout(Duration::from_secs(5)).unwrap()
    }
}
