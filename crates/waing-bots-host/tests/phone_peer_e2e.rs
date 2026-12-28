#![cfg(any(target_os = "macos", target_os = "linux"))]
//! WP8c end to end: the host peer (`share_devices`) and the teammate computer's client
//! (`pairing`) in two real processes over loopback TCP. Each message is one frame in the
//! `waing-bots-wire` shape: a big-endian u32 byte count and one JSON object. The authenticated
//! host link (`peers.rs`, plan task 22) does not exist yet, so this test carries the frame
//! code and tells the server which teammate computer is calling.
//!
//! Either side is killed at each durable step, restarted, and the phone is then unpaired:
//! no phone key may outlive the unpairing.
use waing_bots_host::{
    open,
    pairing::{Answer, PhoneHost, Revoked, Share},
    share_devices::{CAPABILITIES, Grant},
    turns::Audience::Owner,
};
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Child, Command},
    time::Duration,
};

fn write_frame(stream: &mut TcpStream, value: &Value) -> std::io::Result<()> {
    let body = value.to_string().into_bytes();
    stream.write_all(&(body.len() as u32).to_be_bytes())?;
    stream.write_all(&body)
}
fn read_frame(stream: &mut TcpStream) -> std::io::Result<Value> {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len)?;
    let len = u32::from_be_bytes(len) as usize;
    if len > waing_bots_wire::MAX_BODY {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut body = vec![0; len];
    stream.read_exact(&mut body)?;
    serde_json::from_slice(&body).map_err(|_| std::io::ErrorKind::InvalidData.into())
}

/// Dies here when this process was started for this cut.
fn cut(point: &str) {
    if std::env::var("WP8C_CUT").as_deref() == Ok(point) {
        std::process::exit(73);
    }
}

// The host peer process.

/// Runs only as a child: serves the host peer for one teammate computer until killed.
#[test]
fn peer_server() {
    let Some(root) = std::env::var_os("WP8C_SERVE") else {
        return;
    };
    let parent = std::env::var("WP8C_PARENT").unwrap();
    let mut lose = std::env::var("WP8C_LOSE").is_ok();
    let h = open(Path::new(&root)).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port_file = PathBuf::from(std::env::var_os("WP8C_PORT").unwrap());
    let tmp = port_file.with_extension("tmp");
    std::fs::write(&tmp, listener.local_addr().unwrap().port().to_string()).unwrap();
    std::fs::rename(tmp, &port_file).unwrap();
    // Exits when idle, so a server left behind by a killed test run does not hang about.
    listener.set_nonblocking(true).unwrap();
    let mut idle = std::time::Instant::now();
    loop {
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) if idle.elapsed() > Duration::from_secs(120) => return,
            Err(_) => {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
        };
        idle = std::time::Instant::now();
        if stream.set_nonblocking(false).is_err()
            || stream
                .set_read_timeout(Some(Duration::from_secs(10)))
                .is_err()
        {
            continue;
        }
        let Ok(ask) = read_frame(&mut stream) else {
            continue;
        };
        let text = |key: &str| ask[key].as_str().unwrap_or_default().to_string();
        let answer = match ask["op"].as_str() {
            Some("capabilities") => json!({"capabilities": CAPABILITIES}),
            Some("provision") => {
                let grant = h.provision_share_phone(&parent, &text("share"), &text("public"));
                cut("peer_provisioned");
                if std::mem::take(&mut lose) {
                    // The answer is lost: committed here, never heard there.
                    continue;
                }
                match grant {
                    Ok(Grant::Key(key)) => json!({"key": key}),
                    Ok(Grant::Refused) => json!({"refused": true}),
                    Err(fault) => json!({"error": fault.code}),
                }
            }
            Some("end") => {
                let ended = h.end_share_phone(&parent, &text("share"), &text("public"));
                cut("peer_ended");
                match ended {
                    Ok(Revoked::Ended) => json!({"revoked": "ended"}),
                    Ok(Revoked::NotKnown) => json!({"revoked": "not_known"}),
                    Ok(Revoked::Failed) | Err(_) => json!({"error": "failed"}),
                }
            }
            Some("phones") => {
                let rows = h.share_devices(&Owner).unwrap();
                let phones: Vec<Value> = rows
                    .into_iter()
                    .filter(|d| d.parent.is_some())
                    .map(|d| json!({"device": d.device, "public": d.public}))
                    .collect();
                json!({ "phones": phones })
            }
            _ => json!({"error": "invalid_argument"}),
        };
        let _ = write_frame(&mut stream, &answer);
    }
}

struct Server {
    child: Child,
    port: u16,
}
impl Server {
    fn start(host: &Path, parent: &str, scratch: &Path, cut: Option<&str>, lose: bool) -> Self {
        let port_file = scratch.join("port");
        let _ = std::fs::remove_file(&port_file);
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["peer_server", "--exact", "--test-threads=1", "--nocapture"])
            .env("WP8C_SERVE", host)
            .env("WP8C_PARENT", parent)
            .env("WP8C_PORT", &port_file)
            .env_remove("WP8C_CUT")
            .env_remove("WP8C_LOSE");
        if let Some(cut) = cut {
            command.env("WP8C_CUT", cut);
        }
        if lose {
            command.env("WP8C_LOSE", "1");
        }
        let child = command.spawn().unwrap();
        for _ in 0..600 {
            if let Ok(port) = std::fs::read_to_string(&port_file) {
                return Server {
                    child,
                    port: port.parse().unwrap(),
                };
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("peer server did not start");
    }
    fn stop(mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
    /// Waits, at most 30 seconds, for a server started for a cut to die there.
    fn died(mut self) -> bool {
        for _ in 0..3000 {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.code() == Some(73);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        false
    }
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

// The teammate computer's side of the link.

/// The live link from the teammate's computer to the bot's host. No answer is `Failed`.
struct Link {
    port: u16,
    finals: bool,
}
impl Link {
    fn connect(port: u16) -> Self {
        let mut link = Link {
            port,
            finals: false,
        };
        link.finals = link
            .call(json!({"op": "capabilities"}))
            .and_then(|answer| answer["capabilities"].as_array().cloned())
            .is_some_and(|names| names.contains(&json!("bot-share-phone-final-answers")));
        link
    }
    fn call(&mut self, ask: Value) -> Option<Value> {
        let mut stream = TcpStream::connect(("127.0.0.1", self.port)).ok()?;
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .ok()?;
        write_frame(&mut stream, &ask).ok()?;
        read_frame(&mut stream).ok()
    }
    fn phones(&mut self) -> Vec<String> {
        let answer = self.call(json!({"op": "phones"})).unwrap();
        answer["phones"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["device"].as_str().unwrap().to_string())
            .collect()
    }
}
impl PhoneHost for Link {
    type Offer = ();
    fn final_answers(&self) -> bool {
        self.finals
    }
    fn provision(&mut self, share: &str, public: &str) -> Answer<()> {
        cut("client_asked");
        let answer = self.call(json!({"op": "provision", "share": share, "public": public}));
        cut("client_answered");
        match answer {
            Some(a) if a["key"].is_string() => Answer::Key(a["key"].as_str().unwrap().into(), ()),
            Some(a) if a["refused"] == true => Answer::Refused,
            _ => Answer::Failed,
        }
    }
    fn end(&mut self, share: &str, public: &str) -> Revoked {
        cut("client_ending");
        let answer = self.call(json!({"op": "end", "share": share, "public": public}));
        cut("client_ended");
        match answer.as_ref().and_then(|a| a["revoked"].as_str()) {
            Some("ended") => Revoked::Ended,
            Some("not_known") => Revoked::NotKnown,
            _ => Revoked::Failed,
        }
    }
}

fn private_dir(path: &Path) -> PathBuf {
    std::fs::create_dir_all(path).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    path.to_path_buf()
}

/// The teammate computer's steps: pair the phone, unpair it, end its keys. Run in this process,
/// or in a child that dies at a client cut.
fn client_steps(computer: &Path, share: &str, port: u16) -> Option<String> {
    let h = open(computer).unwrap();
    let mut link = Link::connect(port);
    let got = h
        .grant_phone(&Owner, share, "phone", "K1", Some("host"), &mut link)
        .ok()
        .map(|(key, ())| key);
    cut("client_granted");
    h.forget_phone(&Owner, "phone").unwrap();
    let _ = h.end_removed(share, Some("host"), &mut link);
    got
}

/// Runs only as a child: the client steps, dying at the cut it was started for.
#[test]
fn client_process() {
    let Some(computer) = std::env::var_os("WP8C_CLIENT") else {
        return;
    };
    let share = std::env::var("WP8C_SHARE").unwrap();
    let port = std::env::var("WP8C_ADDR").unwrap().parse().unwrap();
    client_steps(Path::new(&computer), &share, port);
    panic!("missed cut {}", std::env::var("WP8C_CUT").unwrap());
}

const PEER_CUTS: [&str; 2] = ["peer_provisioned", "peer_ended"];
const CLIENT_CUTS: [&str; 5] = [
    "client_asked",
    "client_answered",
    "client_granted",
    "client_ending",
    "client_ended",
];

/// Pair, share, lose an answer, unpair, and kill either side at each durable step: after the
/// restart and the unpairing, the host holds no phone key and refuses the phone's device key.
#[test]
fn no_phone_key_outlives_unpairing_across_two_processes() {
    let cases = ["none", "lost"]
        .into_iter()
        .chain(PEER_CUTS)
        .chain(CLIENT_CUTS);
    for case in cases {
        let scratch = tempfile::tempdir().unwrap();
        let bot_host = private_dir(&scratch.path().join("host"));
        let computer = private_dir(&scratch.path().join("computer"));
        // The owner shares the bot with the teammate's account; the teammate's computer is
        // admitted on the host.
        let (share, parent) = {
            let h = open(&bot_host).unwrap();
            let share = h.grant_bot_share(&Owner, "b", "acct").unwrap();
            let Grant::Key(parent) = h.admit_share_computer("b", "acct", "C").unwrap() else {
                panic!("computer refused");
            };
            (share, parent)
        };
        {
            let h = open(&computer).unwrap();
            h.sharing(&Owner, true, true).unwrap();
            let listed = Share {
                id: &share,
                host_key: Some("host"),
                ready: true,
            };
            h.apply_shares(&Owner, &[listed]).unwrap();
        }
        let peer_cut = PEER_CUTS.contains(&case).then_some(case);
        let mut server =
            Server::start(&bot_host, &parent, scratch.path(), peer_cut, case == "lost");
        if CLIENT_CUTS.contains(&case) {
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "client_process",
                    "--exact",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env("WP8C_CLIENT", &computer)
                .env("WP8C_SHARE", &share)
                .env("WP8C_ADDR", server.port.to_string())
                .env("WP8C_CUT", case)
                .env_remove("WP8C_SERVE")
                .status()
                .unwrap();
            assert_eq!(status.code(), Some(73), "client missed cut {case}");
        } else {
            let got = client_steps(&computer, &share, server.port);
            // The phone gets its key unless the provision's answer was lost or its server died.
            let lost = matches!(case, "lost" | "peer_provisioned");
            assert_eq!(got.is_some(), !lost, "case {case}");
        }
        if let Some(cut) = peer_cut {
            assert!(server.died(), "server missed cut {cut}");
            server = Server::start(&bot_host, &parent, scratch.path(), None, false);
        }
        // The cut mattered: the host holds the phone's row exactly when it committed one that
        // the run did not end before it died.
        let mut link = Link::connect(server.port);
        let held = matches!(
            case,
            "peer_provisioned" | "client_answered" | "client_granted" | "client_ending"
        );
        assert_eq!(
            link.phones().len(),
            usize::from(held),
            "case {case} before recovery"
        );
        // Recovery: the killed side is back; the phone stays unpaired, and its keys are ended.
        {
            let h = open(&computer).unwrap();
            h.forget_phone(&Owner, "phone").unwrap();
            let mut left = usize::MAX;
            for _ in 0..3 {
                left = h.end_removed(&share, Some("host"), &mut link).unwrap();
                if left == 0 {
                    break;
                }
            }
            assert_eq!(left, 0, "case {case}");
            assert!(h.owed().unwrap().is_empty(), "case {case}");
        }
        assert_eq!(link.phones(), Vec::<String>::new(), "case {case}");
        assert_eq!(
            link.provision(&share, "K1"),
            Answer::Refused,
            "case {case}: the device key is refused for good"
        );
        server.stop();
    }
}

/// A host peer without the capability (as Orca 3036a454) is refused before any key is asked.
#[test]
fn client_refuses_a_peer_without_final_answers() {
    let scratch = tempfile::tempdir().unwrap();
    let computer = private_dir(&scratch.path().join("computer"));
    let h = open(&computer).unwrap();
    h.sharing(&Owner, true, true).unwrap();
    let listed = Share {
        id: "s",
        host_key: Some("host"),
        ready: true,
    };
    h.apply_shares(&Owner, &[listed]).unwrap();
    // A listener that answers capabilities with none.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (done, wait_done) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        read_frame(&mut stream).unwrap();
        write_frame(&mut stream, &json!({"capabilities": []})).unwrap();
        wait_done.recv().unwrap();
        listener.set_nonblocking(true).unwrap();
        listener.accept().is_err()
    });
    let mut link = Link::connect(port);
    let got = h.grant_phone(&Owner, "s", "phone", "K1", Some("host"), &mut link);
    done.send(()).unwrap();
    assert_eq!(got.err().map(|e| e.code), Some("host_unsupported"));
    assert!(server.join().unwrap(), "the provision reached the peer");
    assert!(h.phone_keys("s").unwrap().is_empty());
}
