//! Workspace example. E14, E16 and E17 are read-only. Supply ACCOUNT PROJECT CLIENT_FILE THREAD_ID_1
//! THREAD_ID_2. Use two synthetic inbox threads selected by the operator. Open the printed loopback URL manually.
//! For Drive use --drive FOLDER_ID FILE_ID or --drive-snapshot to pipe the verified version.
//! For Calendar use --calendar with the approved secondary ID on stdin.
//! Pipe its availability summary directly into the E16 scorer.
//! --draft THREAD PEER SUBJECT creates one unsent reply on the synthetic test exchange.

#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
#[path = "personal_inbox/draft.rs"]
mod draft;
#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
#[path = "../../../scripts/rust-live/workspace_fixtures/draft.rs"]
#[allow(dead_code)]
mod draft_wire;

#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
#[path = "personal_inbox/calendar.rs"]
mod calendar;
#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
#[path = "../../../scripts/rust-live/workspace_fixtures/calendar.rs"]
#[allow(dead_code)]
mod week;

#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
#[path = "personal_inbox/drive.rs"]
mod drive;

#[cfg(all(feature = "google-code", any(target_os = "macos", target_os = "linux")))]
#[path = "personal_inbox/native.rs"]
mod native;

#[cfg(not(all(feature = "google", any(target_os = "macos", target_os = "linux"))))]
fn main() -> Result<(), &'static str> {
    Err("Requires waing-bots-host/google on Linux or macOS")
}

#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
fn main() -> Result<(), &'static str> {
    probe::run()
}

#[cfg(all(feature = "google", any(target_os = "macos", target_os = "linux")))]
mod probe {
    use waing_bots_host::workspace_consent::{Operation, Pending};
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};
    use waing_connectors::google::{Workspace, client::DesktopClient};

    #[cfg(test)]
    mod tests {
        use super::*;
        use serde_json::json;

        #[test]
        fn only_two_approved_threads() {
            let f = Fixture::new("ab", "cd").unwrap();
            assert!(Fixture::new("ab", "ab").is_err());
            assert!(Fixture::new("ab", "../cd").is_err());
            for path in [&f.metadata[0], &f.metadata[1]] {
                assert!(f.permits("gmail", "GET", path, None));
                assert!(!f.permits("gmail", "POST", path, None));
                assert!(!f.permits("gmail", "GET", path, Some(&Value::Null)));
                assert!(!f.permits("gmail", "GET", &format!("{path}&extra=1"), None));
            }
            assert!(!f.permits("gmail", "GET", &f.metadata[0].replace("/ab?", "/ef?"), None));
            assert!(!f.permits(
                "gmail",
                "GET",
                &f.metadata[0].replace("metadata", "full"),
                None
            ));
        }

        #[test]
        fn membership_and_message_flags_are_exact() {
            let mut data = json!({"id":"ab","messages":[
                {"id":"1","threadId":"ab","labelIds":["UNREAD"]},
                {"id":"2","threadId":"ab","labelIds":["INBOX"]}
            ]});
            assert!(flags("ab", &data).is_err());
            data["messages"][0]["labelIds"] = json!(["INBOX", "UNREAD"]);
            let initial = flags("ab", &data).unwrap();
            data["messages"][1]["labelIds"] = json!(["UNREAD"]);
            assert_ne!(initial, flags("ab", &data).unwrap());
            assert!(flags("cd", &data).is_err());
            data["messages"][1]["id"] = json!("1");
            assert!(flags("ab", &data).is_err());
        }

        #[test]
        fn loopback_host_and_method_are_required() {
            let host = "127.0.0.1:4321";
            assert_eq!(
                target("GET /start HTTP/1.1\r\nHost: 127.0.0.1:4321\r\n\r\n", host),
                Some("/start")
            );
            assert!(target("GET /start HTTP/1.1\r\nHost: other\r\n\r\n", host).is_none());
            assert!(target("POST /start HTTP/1.1\r\nHost: 127.0.0.1:4321\r\n\r\n", host).is_none());
        }
    }

    type Result<T> = std::result::Result<T, &'static str>;
    const INVALID: &str = "Unexpected Gmail fixture state";
    const LOCAL: &str = "Loopback consent unavailable";
    const ROOT: &str = "/gmail/v1/users/me/threads";

    #[derive(Clone)]
    struct Fixture {
        ids: [String; 2],
        metadata: [String; 2],
    }

    impl Fixture {
        fn new(first: &str, second: &str) -> Result<Self> {
            let ids = [first, second];
            if first.eq_ignore_ascii_case(second)
                || ids.iter().any(|id| {
                    id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit())
                })
            {
                return Err("Expected two distinct hex thread IDs");
            }
            Ok(Self {
                ids: ids.map(str::to_owned),
                metadata: ids.map(|id| format!("{ROOT}/{id}?format=metadata&fields=id%2Cmessages%28id%2CthreadId%2ClabelIds%29")),
            })
        }

        fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
            service == "gmail"
                && method == "GET"
                && body.is_none()
                && self.metadata.iter().any(|p| p == path)
        }

        fn snapshot(&self, workspace: &dyn Workspace) -> Result<[Flags; 2]> {
            let read = |path: &str| {
                workspace
                    .request("gmail", "GET", path, None)
                    .map_err(|_| "Gmail read failed")
            };
            let thread = |i: usize| flags(&self.ids[i], &read(&self.metadata[i])?);
            Ok([thread(0)?, thread(1)?])
        }
    }

    type Flags = BTreeMap<String, BTreeSet<String>>;

    fn flags(expected: &str, value: &Value) -> Result<Flags> {
        if value["id"] != expected {
            return Err(INVALID);
        }
        let mut flags = Flags::new();
        for message in value["messages"].as_array().ok_or(INVALID)? {
            let id = message["id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .ok_or(INVALID)?;
            let labels = message["labelIds"]
                .as_array()
                .ok_or(INVALID)?
                .iter()
                .map(|label| label.as_str().map(str::to_owned).ok_or(INVALID))
                .collect::<Result<BTreeSet<_>>>()?;
            if message["threadId"] != expected || flags.insert(id.into(), labels).is_some() {
                return Err(INVALID);
            }
        }
        if !flags
            .values()
            .any(|labels| labels.contains("UNREAD") && labels.contains("INBOX"))
        {
            return Err(INVALID);
        }
        Ok(flags)
    }

    fn target<'a>(request: &'a str, host: &str) -> Option<&'a str> {
        let (headers, _) = request.split_once("\r\n\r\n")?;
        let mut lines = headers.split("\r\n");
        let path = lines
            .next()?
            .strip_prefix("GET ")?
            .strip_suffix(" HTTP/1.1")?;
        let mut hosts = lines.filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host").then_some(value.trim())
        });
        (hosts.next() == Some(host)
            && hosts.next().is_none()
            && path.bytes().all(|b| b.is_ascii_graphic()))
        .then_some(path)
    }

    fn request(stream: &mut TcpStream, host: &str) -> Option<String> {
        stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
        stream
            .set_write_timeout(Some(Duration::from_secs(2)))
            .ok()?;
        let mut bytes = [0; 16384];
        let mut used = 0;
        let end = Instant::now() + Duration::from_secs(2);
        while Instant::now() < end {
            let n = stream.read(&mut bytes[used..]).ok()?;
            if n == 0 {
                break;
            }
            used += n;
            if bytes[..used].windows(4).any(|s| s == b"\r\n\r\n") {
                return target(std::str::from_utf8(&bytes[..used]).ok()?, host).map(str::to_owned);
            }
        }
        None
    }

    #[test]
    fn repeated_start_visits_show_a_link_before_one_challenge() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let host = listener.local_addr().unwrap().to_string();
        let address = host.clone();
        let server = std::thread::spawn(move || {
            callback(listener, &address, || {
                Ok(((), waing_connectors::google::consent::Prompt {
                    flow_id: "fixture".into(),
                    authorize_url: "https://example.invalid/fixture".into(),
                    redirect_uri: String::new(),
                    scopes: vec![],
                    ttl: Duration::from_secs(10),
                }))
            })
        });
        let get = |path: &str| {
            let mut stream = TcpStream::connect(&host).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            write!(stream, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            response
        };
        for _ in 0..2 {
            let page = get("/start");
            assert!(page.contains("href=\"/authorize\""));
            assert!(!page.contains("example.invalid"));
        }
        let redirect = get("/authorize");
        assert!(redirect.contains("Location: https://example.invalid/fixture"));
        assert_eq!(get("/authorize"), redirect);
        assert!(get("/google/callback?fixture").contains("200 OK"));
        assert!(server.join().unwrap().is_ok());
    }

    fn callback<T>(
        listener: TcpListener,
        host: &str,
        begin: impl FnOnce() -> Result<(T, waing_connectors::google::consent::Prompt)>,
    ) -> Result<(T, String)> {
        listener.set_nonblocking(true).map_err(|_| LOCAL)?;
        let mut deadline = Instant::now() + Duration::from_secs(1800);
        let mut start = Some(begin);
        let mut pending = None;
        eprintln!("Open http://{host}/start locally to sign in");
        let mut redirect = None;
        const HEADERS: &str = "Connection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n";
        const PAGE: &str = "<!doctype html><title>Waing</title><h1>Waing</h1><a href=\"/authorize\">Continue to Google</a>";
        while Instant::now() < deadline {
            let mut stream = match listener.accept() {
                Ok((stream, _)) => stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                Err(_) => return Err(LOCAL),
            };
            stream.set_nonblocking(false).map_err(|_| LOCAL)?;
            let Some(path) = request(&mut stream, host) else {
                continue;
            };
            if path == "/start" {
                write!(stream, "HTTP/1.1 200 OK\r\n{HEADERS}Content-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\r\n{PAGE}", PAGE.len())
                    .map_err(|_| LOCAL)?;
            } else if path == "/authorize" {
                if let Some(begin) = start.take() {
                    let (flow, prompt) = begin()?;
                    deadline = Instant::now() + prompt.ttl;
                    redirect = Some(prompt.authorize_url);
                    pending = Some(flow);
                }
                let url = redirect.as_ref().ok_or(LOCAL)?;
                write!(
                    stream,
                    "HTTP/1.1 302 Found\r\n{HEADERS}Content-Length: 0\r\nLocation: {url}\r\n\r\n"
                )
                .map_err(|_| LOCAL)?;
            } else if pending.is_some() && path.starts_with("/google/callback?") {
                write!(stream, "HTTP/1.1 200 OK\r\n{HEADERS}Content-Type: text/plain\r\n\r\nGoogle response received. Return to Waing for the result.").map_err(|_| LOCAL)?;
                return Ok((pending.take().ok_or(LOCAL)?, format!("http://{host}{path}")));
            } else {
                let _ = write!(stream, "HTTP/1.1 404 Not Found\r\n{HEADERS}Content-Length: 0\r\n\r\n");
            }
        }
        Err("Consent expired")
    }

    fn snapshot_pipe(fd: &impl std::os::fd::AsFd) -> bool {
        use nix::sys::stat::{SFlag, fstat};
        fstat(fd).is_ok_and(|st| st.st_mode & SFlag::S_IFMT.bits() == SFlag::S_IFIFO.bits())
    }
    #[test]
    fn availability_output_requires_a_pipe() {
        let file = tempfile::tempfile().unwrap();
        assert!(!snapshot_pipe(&file));
        let (_, write) = nix::unistd::pipe().unwrap();
        assert!(snapshot_pipe(&write));
    }

    #[cfg(feature = "google-code")]
    fn luna_key() -> Result<String> {
        let mut key = String::new();
        std::io::stdin().read_line(&mut key).map_err(|_| "Missing Luna key")?;
        Ok(key.trim().to_owned())
    }

    pub fn run() -> Result<()> {
        let args: Vec<_> = std::env::args().skip(1).collect();
        let [account, project, file, rest @ ..] = args.as_slice() else {
            return Err("Expected ACCOUNT PROJECT CLIENT_FILE and fixture IDs");
        };
        #[derive(Clone)]
        enum Selected {
            #[cfg(feature = "google-code")]
            ModelDraft(super::draft::Fixture, String, String),
            #[cfg(feature = "google-code")]
            DraftReplay(super::native::DraftReplay),
            #[cfg(feature = "google-code")]
            NativeInbox(super::native::Inbox),
            #[cfg(feature = "google-code")]
            NativeCalendar(super::native::Calendar),
            #[cfg(feature = "google-code")]
            NativeDrive(super::native::Drive),
            Draft(super::draft::Fixture),
            Calendar(super::calendar::Fixture),
            Drive(super::drive::Fixture, bool),
            Inbox(Fixture),
        }
        let (selected, operation) = match rest {
            #[cfg(feature = "google-code")]
            [mode, thread, peer, subject, digest] if mode == "--live-draft" => {
                let draft = super::draft::Fixture::new(thread, peer, subject, file.into())?.for_model(digest)?;
                (
                    Selected::ModelDraft(draft, thread.clone(), peer.clone()),
                    Operation::Draft { thread: thread.clone() },
                )
            }
            #[cfg(feature = "google-code")]
            [mode, thread, draft] if mode == "--live-draft-replay" => (
                Selected::DraftReplay(super::native::DraftReplay::new(thread, draft)?),
                Operation::Draft { thread: thread.clone() },
            ),
            #[cfg(feature = "google-code")]
            [mode, marker, first, second] if mode == "--live-inbox" => (
                Selected::NativeInbox(super::native::Inbox::new(marker, first, second)?),
                Operation::Inbox,
            ),
            #[cfg(feature = "google-code")]
            [mode, other] if mode == "--live-calendar" => (
                Selected::NativeCalendar(super::native::Calendar::new(other)?),
                Operation::Calendar,
            ),
            #[cfg(feature = "google-code")]
            [mode, folder, file] if mode == "--live-drive" => (
                Selected::NativeDrive(super::native::Drive::new(folder, file)?),
                Operation::Drive,
            ),
            [mode, thread, peer, subject] if mode == "--draft" || mode == "--draft-confirmed" => {
                let fixture = super::draft::Fixture::new(thread, peer, subject, file.into())?;
                let fixture = if mode == "--draft-confirmed" { fixture.confirmation() } else { fixture };
                (Selected::Draft(fixture), Operation::Draft { thread: thread.clone() })
            }
            [mode] if mode == "--calendar" => {
                if !snapshot_pipe(&std::io::stdout()) {
                    return Err("Pipe calendar availability to the scorer");
                }
                let mut id = String::new();
                std::io::stdin()
                    .take(320)
                    .read_to_string(&mut id)
                    .map_err(|_| "Missing calendar ID")?;
                (
                    Selected::Calendar(super::calendar::Fixture::new(id.trim())?),
                    Operation::Calendar,
                )
            }
            [mode, folder, file] if mode == "--drive" || mode == "--drive-snapshot" => {
                let project_version = mode == "--drive-snapshot";
                if project_version && !snapshot_pipe(&std::io::stdout()) {
                    return Err("Pipe the Drive version to the scorer");
                }
                (
                    Selected::Drive(super::drive::Fixture::new(folder, file)?, project_version),
                    Operation::Drive,
                )
            }
            [first, second] => (
                Selected::Inbox(Fixture::new(first, second)?),
                Operation::Inbox,
            ),
            _ => {
                return Err(
                    "Expected two Gmail thread IDs, --calendar or --drive FOLDER_ID FILE_ID",
                );
            }
        };
        let mut bytes = Vec::new();
        std::fs::File::open(file)
            .and_then(|f| f.take(65537).read_to_end(&mut bytes))
            .map_err(|_| "Cannot read desktop client")?;
        let client = DesktopClient::import(&bytes).map_err(|_| "Invalid desktop client")?;
        drop(bytes);
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|_| LOCAL)?;
        let addr = listener.local_addr().map_err(|_| LOCAL)?;
        let (pending, address) = callback(listener, &addr.to_string(), || {
            Pending::start_personal(&client, project, account, addr.port(), operation)
                .map_err(|_| "Personal consent could not start")
        })?;
        let workspace = pending
            .finish(&address, {
                let allowed = selected.clone();
                move |s, m, p, b| match &allowed {
                    #[cfg(feature = "google-code")]
                    Selected::ModelDraft(draft, _, _) => draft.permits(s, m, p, b),
                    #[cfg(feature = "google-code")]
                    Selected::DraftReplay(replay) => replay.permits(s, m, p, b),
                    #[cfg(feature = "google-code")]
                    Selected::NativeInbox(inbox) => inbox.permits(s, m, p, b),
                    #[cfg(feature = "google-code")]
                    Selected::NativeCalendar(calendar) => calendar.permits(s, m, p, b),
                    #[cfg(feature = "google-code")]
                    Selected::NativeDrive(drive) => drive.fixture.permits_search(s, m, p, b),
                    Selected::Draft(f) => f.permits(s, m, p, b),
                    Selected::Calendar(f) => f.permits(s, m, p, b),
                    Selected::Drive(f, _) => f.permits(s, m, p, b),
                    Selected::Inbox(f) => f.permits(s, m, p, b),
                }
            })
            .map_err(|_| "Personal consent failed")?;
        let fixture = match selected {
            #[cfg(feature = "google-code")]
            Selected::ModelDraft(draft, thread, peer) => {
                let scenario = super::native::NewDraft::new(&thread, &peer);
                super::native::execute(draft.guarded(workspace, account), account, &luna_key()?, scenario)?;
                println!("E15 one native draft created and confirmed by Luna");
                return Ok(());
            }
            #[cfg(feature = "google-code")]
            Selected::DraftReplay(replay) => {
                replay.run(workspace, account, &luna_key()?)?;
                println!("E15 existing draft confirmed and duplicate blocked");
                return Ok(());
            }
            #[cfg(feature = "google-code")]
            Selected::NativeInbox(inbox) => {
                super::native::execute(workspace, account, &luna_key()?, inbox)?;
                println!("E14 native inbox matched");
                return Ok(());
            }
            #[cfg(feature = "google-code")]
            Selected::NativeCalendar(calendar) => {
                super::native::execute(workspace, account, &luna_key()?, calendar)?;
                println!("E16 native calendar matched");
                return Ok(());
            }
            #[cfg(feature = "google-code")]
            Selected::NativeDrive(drive) => {
                drive.run(workspace, account, &luna_key()?)?;
                println!("E17 native search and read matched");
                return Ok(());
            }
            Selected::Draft(f) => {
                f.check(&workspace, account)?;
                println!("drafts_created=1 send_calls=0");
                return Ok(());
            }
            Selected::Calendar(f) => {
                println!("{}", f.snapshot(&workspace)?);
                return Ok(());
            }
            Selected::Drive(f, project_version) => {
                let version = f.check(&workspace, account)?;
                if project_version {
                    println!("{version}");
                } else {
                    println!("files=1 version_stable=true requirements=3");
                }
                return Ok(());
            }
            Selected::Inbox(f) => f,
        };
        let before = fixture.snapshot(&workspace)?;
        if before != fixture.snapshot(&workspace)? {
            return Err("Message membership or labels changed");
        }
        let messages = before.iter().map(BTreeMap::len).sum::<usize>();
        let unread = before
            .iter()
            .flat_map(|thread| thread.values())
            .filter(|labels| labels.contains("UNREAD"))
            .count();
        println!(
            "threads={} messages={messages} unread={unread}",
            before.len()
        );
        Ok(())
    }
}
