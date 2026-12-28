use waing_bots_wire::engine::{Attempt, sign};
use serde_json::json;
use std::{
    fs,
    io::{Read, Write},
    os::{
        fd::FromRawFd,
        unix::{
            fs::{FileTypeExt, MetadataExt},
            net::{UnixListener, UnixStream},
        },
    },
    path::Path,
    time::Duration,
};
#[cfg(test)]
use waing_core::SessionSpec;
use waing_core::{Config, GenerationStart, Owner, SessionId, SessionKey};
use waing_host::openai::client::Client;
type Result<T> = std::io::Result<T>;
fn invalid() -> std::io::Error {
    std::io::ErrorKind::InvalidData.into()
}

fn check(stream: &UnixStream) -> Result<()> {
    #[cfg(target_os = "macos")]
    let uid = nix::unistd::getpeereid(stream)?.0.as_raw();
    #[cfg(target_os = "linux")]
    let uid =
        nix::sys::socket::getsockopt(stream, nix::sys::socket::sockopt::PeerCredentials)?.uid();
    if uid != nix::unistd::geteuid().as_raw() {
        return Err(invalid());
    }
    Ok(())
}

struct Exchange {
    socket: UnixStream,
    deadline: std::time::Instant,
}
impl Exchange {
    fn new(socket: UnixStream) -> Result<Self> {
        check(&socket)?;
        Ok(Self {
            socket,
            deadline: std::time::Instant::now() + Duration::from_secs(3),
        })
    }
    fn remaining(&self) -> Result<Duration> {
        let left = self
            .deadline
            .saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            return Err(std::io::ErrorKind::TimedOut.into());
        }
        Ok(left)
    }
}
impl Read for Exchange {
    fn read(&mut self, buf: &mut [u8]) -> Result<usize> {
        self.socket.set_read_timeout(Some(self.remaining()?))?;
        let n = self.socket.read(buf)?;
        self.remaining()?;
        Ok(n)
    }
}
impl Write for Exchange {
    fn write(&mut self, buf: &[u8]) -> Result<usize> {
        self.socket.set_write_timeout(Some(self.remaining()?))?;
        self.socket.write(buf)
    }
    fn flush(&mut self) -> Result<()> {
        self.socket.flush()
    }
}

pub fn serve() -> Result<()> {
    let mut args: Vec<_> = std::env::args().skip(1).collect();
    let flag = args.pop_if(|v| matches!(v.as_str(), "--openai" | "--anthropic" | "--bedrock"));
    let offline = args
        .last()
        .and_then(|s| s.strip_prefix("--offline-fixture="))
        .map(str::to_owned);
    let fixture = offline
        .as_deref()
        .map(waing_core::runtime::Offline::scenario)
        .transpose()
        .map_err(|_| invalid())?;
    if offline.is_some() {
        if flag.is_some() {
            return Err(invalid());
        }
        args.pop();
    }
    let [session, generation, epoch, rest @ ..] = args.as_slice() else {
        return Err(invalid());
    };
    let mode = match rest {
        [] => GenerationStart::Create,
        [flag] if flag == "resume" => GenerationStart::Resume,
        [flag] if flag == "interrupted" => GenerationStart::Interrupted,
        _ => return Err(invalid()),
    };
    let mut a = Attempt {
        session: session.clone(),
        generation: generation.parse().map_err(|_| invalid())?,
        epoch: epoch.parse().map_err(|_| invalid())?,
    };
    if a.epoch < 1
        || a.generation < 1
        || session.len() != 32
        || !session.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid());
    }
    nix::sys::stat::umask(nix::sys::stat::Mode::from_bits_truncate(0o077));
    let dir = Path::new(".");
    let lease = fs::File::open(dir)?;
    lease.try_lock().map_err(|_| invalid())?;
    let meta = dir.metadata()?;
    if meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
        return Err(invalid());
    }
    // SAFETY: this private executable takes sole ownership of the inherited
    // bootstrap socket on stdin. It never uses std::io::stdin.
    let mut boot = unsafe { UnixStream::from_raw_fd(0) };
    check(&boot)?;
    boot.set_read_timeout(Some(Duration::from_secs(3)))?;
    boot.set_write_timeout(Some(Duration::from_secs(3)))?;
    let mut secret = [0; 32];
    boot.read_exact(&mut secret)?;
    let client = match &flag {
        Some(flag) => Client::receive(flag, &mut boot)?,
        None => None,
    };
    let principal = match &client {
        Some(p) => sign(&secret, "sdk-owner", &p.identity(session)),
        None => sign(&secret, "sdk-owner", &json!([session, offline])),
    };
    let mut provider = client.map(crate::provider::Provider::new);
    let key = SessionKey {
        id: SessionId::new(session).map_err(|_| invalid())?,
        generation: a.generation as u64,
    };
    let config = Config {
        version: (1, 0),
        principal,
        policy_revision: 1,
        required: vec![],
    };
    let open_mode = if mode == GenerationStart::Create {
        // The directory lease covers publication. Only expose a closed,
        // committed checkpoint at the authoritative name. A crash before
        // linking leaves no journal there, and a link never replaces history.
        let staging = tempfile::tempdir_in(dir)?;
        drop(
            Owner::open_runner_session(staging.path(), config.clone(), key.clone(), mode)
                .map_err(|_| invalid())?,
        );
        let name = match key.generation {
            1 => "sdk.sqlite3".to_owned(),
            n => format!("sdk-{n}.sqlite3"),
        };
        fs::hard_link(staging.path().join(&name), dir.join(name))?;
        lease.sync_all()?;
        GenerationStart::Resume
    } else {
        mode
    };
    let handle = Owner::open_runner_session(dir, config, key, open_mode).map_err(|_| invalid())?;
    handle.attach_epoch(a.epoch as u64).map_err(|_| invalid())?;
    let path = if a.generation == 1 {
        "engine.sock".to_owned()
    } else {
        format!("engine-{}.sock", a.generation)
    };
    if mode != GenerationStart::Create
        && let Ok(meta) = fs::symlink_metadata(&path)
    {
        if !meta.file_type().is_socket()
            || meta.uid() != nix::unistd::geteuid().as_raw()
            || meta.nlink() != 1
        {
            return Err(invalid());
        }
        fs::remove_file(&path)?;
    }
    let listener = UnixListener::bind(path)?;
    boot.write_all(b"1")?;
    boot.write_all(
        sign(
            &secret,
            "native-ready",
            &json!([
                a,
                std::process::id(),
                provider
                    .as_ref()
                    .map(|p| p.identity())
                    .unwrap_or_else(|| "rust-v1".into())
            ]),
        )
        .as_bytes(),
    )?;
    drop(boot);

    // One owner and one append-only history per runner. Rebuild from the
    // durable checkpoint once, before the first authenticated request.
    let mut history = History::default();
    history.refresh(&handle, 0)?;
    for peer in listener.incoming() {
        let _ = exchange(
            peer?,
            &secret,
            &mut a,
            &handle,
            fixture.as_ref(),
            provider.as_mut(),
            &mut history,
        );
    }
    Ok(())
}

use waing_bots_wire::engine::{Hello, epoch_key, read_message, verify, write_message};
use serde_json::Value;
use sha2::{Digest, Sha256};
use waing_core::{Cursor, EventKind, Handle, OperationId, Turn, TurnRequest};

fn hash(fields: Value) -> String {
    format!("{:x}", Sha256::digest(waing_bots_wire::canonical(&fields)))
}

#[derive(Default)]
struct History {
    uncertain: bool,
    contradictory: bool,
    cancelled_turns: std::collections::HashSet<String>,
    receipts: Vec<Value>,
    events: Vec<Value>,
    projection: String,
    prefixes: Vec<String>,
    by_id: std::collections::HashMap<String, usize>,
    results: std::collections::HashMap<String, (Cursor, String)>,
    admissions: String,
}
impl History {
    fn refresh(&mut self, handle: &Handle, through: u64) -> Result<()> {
        if self.contradictory {
            return Ok(());
        }
        let mut cursor = Cursor(self.events.len() as u64);
        loop {
            let mut page = handle.events(cursor).map_err(|_| invalid())?.peekable();
            if page.peek().is_none() {
                break;
            }
            for item in page {
                let e = item.map_err(|_| invalid())?;
                #[cfg(test)]
                READS.set(READS.get() + 1);
                cursor = e.cursor;
                let id = &e.operation;
                let context = handle
                    .admission_context(id)
                    .map_err(|_| invalid())?
                    .ok_or_else(invalid)?;
                if e.kind == EventKind::Accepted && context["request"]["method"] == "cancel" {
                    self.cancelled_turns.insert(
                        context["request"]["turn_id"]
                            .as_str()
                            .ok_or_else(invalid)?
                            .to_owned(),
                    );
                }
                let digest = hash(context);
                let (kind, result) = match e.kind {
                    EventKind::Accepted => {
                        let revision = self.receipts.len() + 1;
                        self.by_id
                            .insert(id.as_str().to_owned(), self.receipts.len());
                        self.receipts.push(json!({"operation_id":id,"digest":digest,"revision":revision,"cursor":cursor,"status":"accepted"}));
                        self.admissions = hash(json!([self.admissions, [cursor, id, digest]]));
                        ("accepted", Value::Null)
                    }
                    EventKind::Running => ("running", Value::Null),
                    EventKind::CancelRequested => ("cancel_requested", Value::Null),
                    EventKind::Uncertain => {
                        self.uncertain = true;
                        ("uncertain", Value::Null)
                    }
                    EventKind::Settled => {
                        // A complete host prefix can ACK without fetching chunks again.
                        // Prove both representations before offering any commitment.
                        let state = handle.lookup(id.clone()).map_err(|_| invalid())?;
                        let waing_core::OperationState::Terminal {
                            cursor: position,
                            result,
                        } = state
                        else {
                            self.contradictory = true;
                            return Ok(());
                        };
                        if position != cursor
                            || if e.result_in_lookup {
                                !e.payload.is_empty()
                            } else {
                                e.payload != result
                            }
                        {
                            self.contradictory = true;
                            return Ok(());
                        }
                        ("settled", Value::String(result))
                    }
                    _ => return Err(invalid()),
                };
                if let Some(text) = result.as_str() {
                    #[cfg(test)]
                    DIGESTS.set(DIGESTS.get() + 1);
                    self.results.insert(
                        id.as_str().to_owned(),
                        (cursor, format!("{:x}", Sha256::digest(text.as_bytes()))),
                    );
                }
                self.events.push(json!([cursor, id, kind]));
                let previous = self.prefixes.last().map(String::as_str).unwrap_or_default();
                self.prefixes
                    .push(hash(json!([previous, [cursor, id, kind, digest, result]])));
            }
        }
        self.projection = through
            .checked_sub(1)
            .and_then(|n| self.prefixes.get(n as usize))
            .cloned()
            .unwrap_or_default();
        Ok(())
    }
    fn receipt(&self, op: &str) -> Option<&Value> {
        self.by_id.get(op).and_then(|i| self.receipts.get(*i))
    }
    fn dispatch(&self, a: &Attempt, handle: &Handle, body: &Value) -> Result<Value> {
        let op = &body["operation_id"];
        Ok(match body["method"].as_str() {
            Some("receipt") if body["after_revision"].is_u64() => {
                let after = body["after_revision"].as_u64().unwrap() as usize;
                json!({"receipts":self.receipts.get(after..).ok_or_else(invalid)?.iter().take(64).collect::<Vec<_>>()})
            }
            Some("receipt") if op.is_string() => {
                let found = self.receipt(op.as_str().ok_or_else(invalid)?);
                if found.is_none() && body.get("dispatch").is_some() {
                    json!({"error":"recovery_required"})
                } else {
                    json!({"receipt":found})
                }
            }
            Some("events" | "snapshot") => {
                let after = body["after"].as_u64().ok_or_else(invalid)? as usize;
                json!({"events":self.events.get(after..).ok_or_else(invalid)?.iter().take(64).collect::<Vec<_>>(),"state":{"session":a.session,"generation":a.generation,"epoch":a.epoch,"cursor":self.events.len()}})
            }
            Some("ack") => {
                let cursor = body["cursor"].as_u64().ok_or_else(invalid)?;
                handle
                    .acknowledge(a.epoch as u64, Cursor(cursor))
                    .map_err(|_| invalid())?;
                json!({"cursor":cursor})
            }

            _ => json!({"error":"invalid_request"}),
        })
    }
    fn admit(
        &self,
        a: &Attempt,
        handle: &Handle,
        body: &Value,
        fixture: Option<&waing_core::runtime::Offline>,
        provider: Option<&mut crate::provider::Provider>,
    ) -> Result<Value> {
        let req = &body["request"];
        let actor = &body["actor"];
        if req["major"] != 1
            || !matches!(req["method"].as_str(), Some("submit" | "cancel"))
            || req["target"] != actor["bot"]
            || req["generation"] != a.generation
        {
            return Ok(json!({"error":"invalid_request"}));
        }
        let id = OperationId::new(req["operation_id"].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())?;
        let context = json!({"session":a.session,"actor":actor,"request":req});
        let digest = hash(context.clone());
        if let Some(saved) = self.receipt(id.as_str()) {
            return Ok(if saved["digest"] == digest {
                json!({"receipt":saved})
            } else {
                json!({"error":"operation_conflict"})
            });
        }
        if req["expected_revision"] != self.receipts.len() {
            return Ok(json!({"error":"stale_revision"}));
        }
        if req["method"] == "cancel" {
            use waing_core::CancelRefusal::*;
            return match handle.cancel_queued(a.epoch as u64, id, context) {
                Ok(receipt) => Ok(
                    json!({"receipt":{"operation_id":receipt.operation,"cursor":receipt.cursor,"status":"accepted","revision":self.receipts.len()+1,"digest":digest}}),
                ),
                Err(refusal) => Ok(
                    json!({"error":match refusal{Missing=>"turn_missing",Active=>"turn_active",Denied=>"access_denied",Conflict=>"operation_conflict",Unavailable=>"recovery_required"}}),
                ),
            };
        }
        if self
            .cancelled_turns
            .contains(req["turn_id"].as_str().ok_or_else(invalid)?)
        {
            return Ok(json!({"error":"turn_cancelled"}));
        }
        let turn = Turn::Prompt {
            text: req["payload"].as_str().ok_or_else(invalid)?.into(),
            images: vec![],
        };
        let request = TurnRequest {
            operation: id,
            turn,
        };
        let admission = match (fixture, provider) {
            (None, Some(p)) if body.get("board_item").is_some() && body.get("mail_tools").is_none() => {
                p.admit_board(handle, a.epoch as u64, request, context,
                    body["board_item"].as_str().ok_or_else(invalid)?)
            }
            _ if body.get("board_item").is_some() => return Ok(json!({"error":"access_denied"})),
            (None, Some(p)) if body["mail_tools"] == true && p.supports_mail() => {
                p.admit_mail(handle, a.epoch as u64, request, context)
            }
            _ if body.get("mail_tools").is_some() => return Ok(json!({"error":"access_denied"})),
            (Some(f), None) => f.run(handle, a.epoch as u64, request, Some(context)),
            (None, Some(p)) => p.admit(handle, a.epoch as u64, request, context),
            (Some(_), Some(_)) => return Err(invalid()),
            (None, None) => handle.submit_bound(request, Some(context)),
        };
        let receipt = match admission {
            Ok(receipt) => receipt,
            Err(waing_core::Error::QueueFull) => return Ok(json!({"error":"queue_full"})),
            Err(_) => return Err(invalid()),
        };
        Ok(
            json!({"receipt":{"operation_id":receipt.operation,"cursor":receipt.cursor,"status":"accepted","revision":self.receipts.len()+1,"digest":digest}}),
        )
    }
}

fn exchange(
    stream: UnixStream,
    secret: &[u8; 32],
    a: &mut Attempt,
    handle: &Handle,
    fixture: Option<&waing_core::runtime::Offline>,
    provider: Option<&mut crate::provider::Provider>,
    history: &mut History,
) -> Result<()> {
    let mut stream = Exchange::new(stream)?;
    let mut random = [0u8; 32];
    fs::File::open("/dev/urandom")?.read_exact(&mut random)?;
    let challenge = format!("{:x}", Sha256::digest(random));
    write_message(&mut stream, &json!({"challenge":challenge})).map_err(|_| invalid())?;
    let mut fields = read_message(&mut stream).map_err(|_| invalid())?;
    let hello: Hello = serde_json::from_value(fields.clone()).map_err(|_| invalid())?;
    fields
        .as_object_mut()
        .ok_or_else(invalid)?
        .shift_remove("signature");
    let key = epoch_key(secret, &a.session, a.generation, hello.epoch);
    if hello.major != 1
        || hello.session != a.session
        || hello.epoch < a.epoch
        || hello.generation != a.generation
        || hello.challenge != challenge
        || !verify(&key, "host", &fields, &hello.signature)
    {
        return Err(invalid());
    }
    let handle = &handle
        .attach_runner_epoch(hello.epoch as u64)
        .map_err(|_| invalid())?;
    a.epoch = hello.epoch;
    history.refresh(handle, hello.cursor.0)?;
    // Offline execution is synchronous. An accepted tail observed between
    // exchanges has no worker to finish it. Preserve evidence and refuse ACK.
    if (fixture.is_some() || provider.is_some())
        && history.events.last().is_some_and(|e| e[2] == "accepted")
    {
        history.uncertain = true;
    }
    let mut capabilities = vec!["admit","receipt","events","snapshot","ack"];
    if provider.as_ref().is_some_and(|p| p.supports_mail()) {
        capabilities.push("mail_tools_v1");
    }
    if provider.as_ref().is_some_and(|p| p.supports_board()) {
        capabilities.push("board_tools_v1");
    }
    if provider.as_ref().is_some_and(|p| p.supports_owner_steer()) {
        capabilities.push("owner_steer_v1");
    }
    let state = json!({"implementation":provider.as_ref().map(|p|p.identity()).unwrap_or_else(||"rust-v1".into()),"session":a.session,"epoch":a.epoch,"generation":a.generation,
        "capabilities":capabilities,"cursor":history.events.len(),"revision":history.receipts.len(),
        "admission_hash":history.admissions,"projection_hash":history.projection,"read_only":history.uncertain,"recovery_required":history.contradictory || history.uncertain || hello.cursor.0>history.events.len() as u64});
    let signature = sign(&key, "engine", &json!({"hello":fields,"state":state}));
    write_message(&mut stream, &json!({"state":state,"signature":signature}))
        .map_err(|_| invalid())?;
    if hello.cursor.0 > history.events.len() as u64 {
        return Err(invalid());
    }
    let message = read_message(&mut stream).map_err(|_| invalid())?;
    let body = &message["body"];
    if !verify(
        &key,
        "request",
        &json!({"hello":fields,"body":body}),
        message["signature"].as_str().ok_or_else(invalid)?,
    ) {
        return Err(invalid());
    }
    stream.remaining()?;
    let mut reply = match body["method"].as_str() {
        _ if history.contradictory => json!({"error":"recovery_required"}),
        // After an interrupted effect only previously settled receipts may
        // be read. Never accept work, move the ACK or issue a rollover seal.
        _ if history.uncertain
            && !(body["method"] == "receipt"
                && body["operation_id"].is_string()
                && history
                    .results
                    .contains_key(body["operation_id"].as_str().unwrap_or_default())) =>
        {
            json!({"error":"recovery_required"})
        }
        Some("ack")
            if body["cursor"] == history.events.len()
                && hello.cursor.0 == history.events.len() as u64 =>
        {
            let reply = history.dispatch(a, handle, body)?;
            if history.results.len() == history.receipts.len() {
                let digest = handle.checkpoint_digest().map_err(|_| invalid())?;
                let fields = json!([
                    a,
                    hello.cursor,
                    history.projection,
                    history.admissions,
                    history.receipts.len(),
                    digest
                ]);
                let signature = sign(secret, "native-seal", &fields);
                use std::io::Write;
                let mut file = tempfile::NamedTempFile::new_in(".")?;
                file.write_all(
                    json!({"fields":fields,"signature":signature})
                        .to_string()
                        .as_bytes(),
                )?;
                file.as_file().sync_all()?;
                file.persist(format!("seal-{}", a.generation))
                    .map_err(|_| invalid())?;
                fs::File::open(".")?.sync_all()?;
            }
            reply
        }
        Some("mail_poll" | "mail_answer" | "board_poll" | "board_answer" | "owner_steer") => {
            let running = history.events.last().is_some_and(|event|
                event[1]==body["operation_id"] && event[2]=="running");
            match provider {
                Some(p) if running => p.callback(body),
                _ if matches!(body["method"].as_str(), Some("mail_poll" | "board_poll")) => json!({"callback":null}),
                Some(_) if body["method"]=="owner_steer" => json!({"accepted":false}),
                _ => json!({"error":"access_denied"}),
            }
        }
        Some("admit") => history.admit(a, handle, body, fixture, provider)?,
        Some("settlement") => settlement(
            history,
            handle,
            body,
            waing_bots_wire::engine::Snapshot { state, signature },
        )?,
        _ => history.dispatch(a, handle, body)?,
    };
    // Only explicit offline qualification can observe this process-local count.
    if let Some(fixture) = fixture
        && body["method"] == "events"
        && body["fixture_observation"] == true
    {
        reply["fixture_calls"] = fixture.calls().into();
    }
    let tag = sign(&key, "reply", &json!({"hello":fields,"body":reply}));
    write_message(&mut stream, &json!({"body":reply,"signature":tag})).map_err(|_| invalid())
}

fn settlement(
    history: &History,
    handle: &Handle,
    body: &Value,
    snapshot: waing_bots_wire::engine::Snapshot,
) -> Result<Value> {
    let op = body["operation_id"].as_str().ok_or_else(invalid)?;
    let id = OperationId::new(op).map_err(|_| invalid())?;
    let &(cursor, ref sha) = history.results.get(op).ok_or_else(invalid)?;
    let digest = history
        .receipt(op)
        .and_then(|r| r["digest"].as_str())
        .ok_or_else(invalid)?;
    let tag = snapshot.result_id(op, cursor.0 as i64, digest);
    let offset = body["offset"].as_u64().ok_or_else(invalid)? as usize;
    if body["snapshot"] != tag || body["position"] != cursor.0 {
        return Err(invalid());
    }
    let (total, data) = handle
        .result_chunk(&id, cursor, offset)
        .map_err(|_| invalid())?;
    Ok(
        json!({"snapshot":tag,"offset":offset,"total":total,"data":data,"sha256":sha,"final":offset+data.len()==total}),
    )
}

#[cfg(test)]
thread_local! {
    static READS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
    static DIGESTS: std::cell::Cell<usize> = const {std::cell::Cell::new(0)};
}
#[test]
fn repeated_chunks_only_index_new_events() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    };
    let h = owner.session(SessionSpec::Create(key.clone())).unwrap();
    let text = "雪".repeat(150000);
    let mut prefix = String::new();
    let mut joined = String::new();
    let mut history = History::default();
    for n in 1..=2 {
        let op = OperationId::new(&format!("op{n}")).unwrap();
        h.submit_bound(
            TurnRequest {
                operation: op.clone(),
                turn: Turn::Prompt {
                    text: "hi".into(),
                    images: vec![],
                },
            },
            Some(json!({"op":n})),
        )
        .unwrap();
        owner
            .observe(
                &key,
                1,
                &op,
                waing_core::Observation::Settled(text.clone()),
            )
            .unwrap();
        history.refresh(&h, 2).unwrap();
        if n == 1 {
            prefix = history.projection.clone();
        }
        assert_eq!(history.projection, prefix);
    }
    while joined.len() < text.len() {
        history.refresh(&h, 4).unwrap();
        let snap = waing_bots_wire::engine::Snapshot {
            state: json!({"cursor":4,"projection_hash":history.projection}),
            signature: String::new(),
        };
        let tag = snap.result_id("op1", 2, history.receipts[0]["digest"].as_str().unwrap());
        let part = settlement(
            &history,
            &h,
            &json!({"operation_id":"op1","snapshot":tag,"position":2,"offset":joined.len()}),
            snap,
        )
        .unwrap();
        assert_eq!(
            part["sha256"],
            format!("{:x}", Sha256::digest(text.as_bytes()))
        );
        joined.push_str(part["data"].as_str().unwrap());
    }
    assert_eq!(joined, text);
    assert_eq!((READS.get(), DIGESTS.get()), (4, 2));
}

#[test]
fn progress_does_not_extend_exchange_deadline() {
    let (socket, mut writer) = UnixStream::pair().unwrap();
    let mut reader = Exchange::new(socket).unwrap();
    let peer = std::thread::spawn(move || {
        for _ in 0..4 {
            std::thread::sleep(Duration::from_millis(850));
            if writer.write_all(b"x").is_err() {
                break;
            }
        }
    });
    let outcome = reader.read_exact(&mut [0; 4]);
    peer.join().unwrap();
    assert!(
        outcome.is_err(),
        "accepted a frame after the three second exchange deadline"
    );
}

#[test]
fn running_target_refuses_queued_cancel() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    };
    let h = owner.session(SessionSpec::Create(key.clone())).unwrap();
    let a = Attempt {
        session: "fixture".into(),
        epoch: 1,
        generation: 1,
    };
    let mut history = History::default();
    let req = |method: &str, id: &str, revision: u64| json!({"actor":{"bot":"b"},"request":{"method":method,"operation_id":id,"generation":1,"target":"b","major":1,"turn_id":"t","expected_revision":revision,"payload":"x"}});
    history
        .admit(&a, &h, &req("submit", "op", 0), None, None)
        .unwrap();
    owner
        .observe(
            &key,
            1,
            &OperationId::new("op").unwrap(),
            waing_core::Observation::Running,
        )
        .unwrap();
    history.refresh(&h, 2).unwrap();
    assert_eq!(
        history
            .admit(&a, &h, &req("cancel", "stop", 1), None, None)
            .unwrap()["error"],
        "turn_active"
    );
    assert_eq!(h.events(Cursor(0)).unwrap().count(), 2);
}

// WP9-1: the admission digest is pinned for a fixed input, and a retry whose
// keys arrive in another order is the same operation.
#[test]
fn admission_digest_is_pinned_and_ignores_key_order() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let key = SessionKey {
        id: SessionId::new("fixture").unwrap(),
        generation: 1,
    };
    let h = owner.session(SessionSpec::Create(key)).unwrap();
    let a = Attempt {
        session: "fixture".into(),
        epoch: 1,
        generation: 1,
    };
    let mut history = History::default();
    let parsed = |text: &str| serde_json::from_str::<Value>(text).unwrap();
    let first = history.admit(&a, &h, &parsed(r#"{"actor":{"bot":"b"},"request":{"method":"submit","operation_id":"op","generation":1,"target":"b","major":1,"turn_id":"t","expected_revision":0,"payload":"x"}}"#), None, None).unwrap();
    assert_eq!(
        first["receipt"]["digest"],
        "e95bb28c45678a1037ca0fece7dfd9449147fad436732afeeea9c07b900d5890"
    );
    let again = history.admit(&a, &h, &parsed(r#"{"request":{"payload":"x","expected_revision":0,"turn_id":"t","major":1,"target":"b","generation":1,"operation_id":"op","method":"submit"},"actor":{"bot":"b"}}"#), None, None).unwrap();
    assert_eq!(again, first);
    let stop = history.admit(&a, &h, &parsed(r#"{"actor":{"bot":"b"},"request":{"method":"cancel","operation_id":"stop","generation":1,"target":"b","major":1,"turn_id":"t","expected_revision":0,"payload":"x"}}"#), None, None).unwrap();
    assert!(stop["receipt"].is_object(), "{stop}");
    let again = history.admit(&a, &h, &parsed(r#"{"request":{"payload":"x","expected_revision":0,"turn_id":"t","major":1,"target":"b","generation":1,"operation_id":"stop","method":"cancel"},"actor":{"bot":"b"}}"#), None, None).unwrap();
    assert_eq!(again, stop);
}
