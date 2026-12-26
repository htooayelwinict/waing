//! Browser and device sign-in. The only HTTP targets are the engine's provider
//! endpoints. No settings file or package can override them.
use std::{
    cell::{Cell, RefCell},
    io::{self, Read, Write},
    net::TcpListener,
    time::{Duration, Instant},
};
use waing_host::{
    automation::AuthUi,
    credentials::{DeviceCode, Error, Net, Request, Resolved, SignIn, SignInUi, Store},
};

const PROVIDERS: [(&str, &str, &str); 3] = [
    ("anthropic", "Anthropic", "Anthropic (Claude Pro/Max)"),
    ("github-copilot", "GitHub Copilot", "GitHub Copilot"),
    ("openai-codex", "OpenAI Codex", "OpenAI (ChatGPT Plus/Pro)"),
];

pub(super) fn login(
    store: &Store<'_>,
    ui: &mut dyn AuthUi,
    net: &Net<'_>,
    protect: &dyn Fn(&str),
) -> io::Result<String> {
    let labels = PROVIDERS.map(|p| p.2);
    let choice = ui.choose("Select provider to configure:", &labels)?;
    let Some(&(id, label, _)) = choice.and_then(|i| PROVIDERS.get(i)) else {
        return Ok("Login cancelled".into());
    };
    let cancelled = || format!("{label}: cancelled");
    let status = |result: Result<Resolved, Error>| match result {
        Ok(grant) if grant.oauth_provider() == Some(id) => {
            // Protect the committed snapshot, even if another chat has
            // already changed or removed it from storage.
            let Some(access) = grant.secret() else {
                return format!("{label}: sign-in failed");
            };
            protect(access.expose());
            format!("{label}: signed in")
        }
        Err(Error::Cancelled) => cancelled(),
        _ => format!("{label}: sign-in failed"),
    };
    // This explicit renewal never happens just by opening a local chat.
    match store.has_subscription(id) {
        Err(e) => return Ok(status(Err(e))),
        Ok(true) => match ui.choose(
            "Select sign-in action:",
            &["Sign in again", "Use saved sign-in (refresh if expired)"],
        )? {
            Some(0) => {}
            Some(1) => {
                let request = Request {
                    provider: id,
                    ..Default::default()
                };
                return Ok(status(store.credential(request, net)));
            }
            _ => return Ok(cancelled()),
        },
        Ok(false) => {}
    }
    let enterprise;
    let method = match id {
        "anthropic" => SignIn::Anthropic,
        "github-copilot" => {
            let Some(domain) = ui.secret("GitHub Enterprise URL/domain (blank for github.com)")?
            else {
                return Ok(cancelled());
            };
            enterprise = if domain.trim().is_empty() {
                None
            } else {
                match waing_host::credentials::enterprise_host(&domain) {
                    Ok(host) => Some(host),
                    Err(e) => return Ok(status(Err(e))),
                }
            };
            SignIn::Copilot {
                enterprise: enterprise.as_deref(),
            }
        }
        "openai-codex" => match ui.choose(
            "Select OpenAI Codex login method:",
            &["Browser login (default)", "Device code login (headless)"],
        )? {
            Some(0) => SignIn::CodexBrowser,
            Some(1) => SignIn::CodexDevice,
            _ => return Ok(cancelled()),
        },
        _ => unreachable!(),
    };
    let mut guide = Guide {
        ui: RefCell::new(ui),
        message: "Starting sign-in (Esc to cancel)".into(),
        stopped: Cell::new(false),
    };
    Ok(status(store.sign_in_grant(method, net, &mut guide)))
}

struct Guide<'a> {
    ui: RefCell<&'a mut dyn AuthUi>,
    message: String,
    stopped: Cell<bool>,
}

impl SignInUi for Guide<'_> {
    fn cancelled(&self) -> bool {
        if !self.stopped.get() && !self.ui.borrow_mut().waiting(&self.message).unwrap_or(false) {
            self.stopped.set(true);
        }
        self.stopped.get()
    }
    fn open_browser(&mut self, url: &str) {
        if !self.browser_link(url).unwrap_or(false) {
            self.stopped.set(true);
        }
        self.message = "Finish signing in in your browser (Esc to cancel)".into();
    }
    fn show_device_code(&mut self, code: &DeviceCode) {
        // Display only the public challenge. Refuse terminal control bytes,
        // unexpected URL components, and unbounded error text.
        let uri = &code.verification_uri;
        let challenge = &code.user_code;
        if !(1..=32).contains(&challenge.len())
            || !challenge
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || uri.len() > 512
            || !uri.is_ascii()
            || uri
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
            || !(uri.starts_with("https://") || uri.starts_with("http://127.0.0.1:"))
            || uri.contains(['?', '#', '@'])
        {
            self.stopped.set(true);
            return;
        }
        self.message = format!("Visit {uri}\nDevice code: {challenge}\nEsc to cancel");
    }
    fn paste_code(&mut self) -> Option<String> {
        self.ui
            .get_mut()
            .secret("Paste the authorization code or full redirect URL:")
            .ok()
            .flatten()
    }
}

impl Guide<'_> {
    /// Anthropic puts the PKCE verifier in the URL. Never display that URL,
    /// log it, or pass it in argv. A single-use local link takes the browser
    /// to it, on a separate port from the provider's callback.
    fn browser_link(&mut self, url: &str) -> io::Result<bool> {
        if url.chars().any(char::is_control) {
            return Ok(false);
        }
        let listener = TcpListener::bind(("127.0.0.1", 0))?;
        listener.set_nonblocking(true)?;
        let address = listener.local_addr()?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|_| io::Error::other("Link unavailable"))?;
        let nonce = u128::from_be_bytes(random);
        let path = format!("/{nonce:032x}");
        self.message =
            format!("Open in this computer's browser:\nhttp://{address}{path}\nEsc to cancel");
        let end = Instant::now() + Duration::from_secs(300);
        while Instant::now() < end && !self.cancelled() {
            let mut socket = match listener.accept() {
                Ok((socket, _)) => socket,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) => return Err(e),
            };
            let mut input = [0u8; 8192];
            let used = read_request(&mut socket, &mut input)?;
            let Ok(request) = std::str::from_utf8(&input[..used]) else {
                continue;
            };
            let Some((head, _)) = request.split_once("\r\n\r\n") else {
                continue;
            };
            let mut lines = head.lines();
            if !lines
                .next()
                .is_some_and(|line| line == format!("GET {path} HTTP/1.1"))
                || !lines.any(|line| line.eq_ignore_ascii_case(&format!("Host: {address}")))
            {
                continue;
            }
            write!(
                socket,
                "HTTP/1.1 302 Found\r\nLocation: {url}\r\nReferrer-Policy: no-referrer\r\nCache-Control: no-store\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            )?;
            return Ok(true);
        }
        Ok(false)
    }
}

fn read_request(socket: &mut std::net::TcpStream, input: &mut [u8]) -> io::Result<usize> {
    // macOS can inherit nonblocking mode from the listener. Wait for
    // subsequent header fragments under the socket timeouts below.
    socket.set_nonblocking(false)?;
    let limit = Some(Duration::from_millis(500));
    socket.set_read_timeout(limit)?;
    socket.set_write_timeout(limit)?;

    let mut used = 0;
    let deadline = Instant::now() + Duration::from_millis(500);
    while used < input.len() && Instant::now() < deadline {
        let Ok(n @ 1..) = socket.read(&mut input[used..]) else {
            break;
        };
        used += n;
        if input[..used].windows(4).any(|w| w == b"\r\n\r\n") {
            break;
        }
    }
    Ok(used)
}

#[test]
fn browser_link_reads_split_headers_on_an_inherited_nonblocking_socket() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let mut browser = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
    let (mut socket, _) = listener.accept().unwrap();
    socket.set_nonblocking(true).unwrap();
    browser.write_all(b"GET / HTTP/1.1\r\n").unwrap();
    let sender = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(40));
        browser.write_all(b"Host: localhost\r\n\r\n").unwrap();
    });
    let mut input = [0; 8192];
    let used = read_request(&mut socket, &mut input).unwrap();
    sender.join().unwrap();
    assert_eq!(&input[..used], b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n");
}
