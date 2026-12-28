//! Managed ownership uses the existing private socket and directory lock.
//! Only an explicit provider-bound panel can grant permission for work.
use super::{DeadlineStream, Host, Result, fault, io_failure, denied};
use serde_json::{Value, json};
use std::{fs::OpenOptions, io::{Read, Write}, os::unix::fs::OpenOptionsExt,
    path::Path, sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}}, time::Duration};

pub(super) struct Control {
    started: std::time::Instant,
    authority: Option<std::sync::Arc<dyn super::ScheduleAuthority>>,
    #[cfg(feature="google")]
    google:super::google::watch::Owner,
    draining: AtomicBool,
    handoff: Mutex<Option<std::thread::JoinHandle<()>>>,
    local: Option<std::sync::Arc<super::authority::Approvals>>,
    schedules: std::sync::Mutex<std::collections::HashMap<String, (
        crate::schedules::ScheduleConsent, super::authority::Grant<crate::schedules::ScheduleConsent>
    )>>,
}

pub(super) fn record(event: &str) {
    // Keep a fixed set of status events only. A logging error cannot grant
    // work or divert the service into an unverified path.
    let Ok(mut log) = OpenOptions::new().write(true).custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK).open("service.log") else {
        if let Ok(mut file) = OpenOptions::new().write(true).create_new(true)
            .mode(0o600).open("service.log") { let _ = writeln!(file, "{event}"); }
        return;
    };
    let Ok(meta) = log.metadata() else { return };
    use std::os::unix::fs::MetadataExt;
    if !meta.is_file() || meta.uid() != nix::unistd::geteuid().as_raw()
        || meta.nlink() != 1 || meta.mode() & 0o077 != 0 { return; }
    if meta.len() >= 4096 { let _ = log.set_len(0); }
    if std::io::Seek::seek(&mut log, std::io::SeekFrom::End(0)).is_ok() {
        let _ = writeln!(log, "{event}");
    }
}

impl Control {
    pub(super) fn new(authority: Option<std::sync::Arc<dyn super::ScheduleAuthority>>) -> Self {
        let local = authority.is_none().then(|| std::sync::Arc::new(super::authority::Approvals::new(|_| {})));
        let authority = authority.or_else(|| local.clone().map(|owner| owner as std::sync::Arc<dyn super::ScheduleAuthority>));
        Self { started: std::time::Instant::now(), #[cfg(feature="google")] google:Default::default(), authority, local, schedules:Default::default(), handoff:Mutex::new(None), draining: AtomicBool::new(false) }
    }

    pub(super) fn authority(&self) -> Option<std::sync::Arc<dyn super::ScheduleAuthority>> {
        self.authority.clone()
    }

    fn validate(&self, host: &Host, q: &Value) -> Result<()> {
        if self.draining() || self.local.is_none() || q.as_object().is_none_or(|map| map.len() != 7)
            || q["roster"] != host.roster_id || q["instance"] != host.instance {
            return Err(fault("admission_refused"));
        }
        Ok(())
    }

    pub(super) fn handoff(&self, host: &Arc<Host>, q: &Value, client: waing_host::openai::OpenAi) -> Result<Value> {
        self.validate(host, q)?;
        let bot = id(q, "bot")?.to_owned();
        let session = id(q, "session")?.to_owned();
        let message = id(q, "message_id")?.to_owned();
        let item = id(q, "item")?.to_owned();
        let mut worker = self.handoff.lock().map_err(denied)?;
        if self.draining() || worker.as_ref().is_some_and(|job| !job.is_finished()) {
            return Err(fault("host_busy"));
        }
        host.reserve_handoff(&bot, &session, &message, &item)?;
        let host = Arc::clone(host);
        *worker = Some(std::thread::Builder::new().spawn(move || {
            // The delivery ledger owns the outcome. A failed attempt is never
            // retried automatically, including after a lost client response.
            let result = host.deliver_mail_with_tools(&bot, &session, &message, client);
            if result.is_err() { record("recovery_required"); }
        }).map_err(denied)?);
        Ok(json!({"panel":"handoff-approve","data":{"message_id":q["message_id"],"delivery":"reserved"}}))
    }

    pub(super) fn schedule(&self, host: &Host, q: &Value, client: Option<waing_host::openai::OpenAi>) -> Result<Value> {
        self.validate(host, q)?;
        let denied = || fault("admission_refused");
        let id = |key: &str| id(q, key);
        let bot = id("bot")?;
        let rule = id("rule")?;
        let session = id("session")?;
        let revision = q["revision"].as_i64().filter(|n| *n > 0).ok_or_else(denied)?;
        let mut grants = self.schedules.lock().map_err(|_| denied())?;
        if self.draining() { return Err(denied()); }
        let owner = self.local.as_ref().ok_or_else(denied)?;
        let action = q["panel"].as_str().ok_or_else(denied)?;
        let approved = match (action, client) {
            ("schedule-approve", Some(client)) => {
                host.check_bot_start(bot)?;
                host.lifecycle(|tx| {
                    let valid: bool = tx.query_row(
                        "SELECT EXISTS(SELECT 1 FROM owner_schedules o JOIN bot_chats c ON c.bot=o.bot
                         WHERE o.bot=? AND o.id=? AND c.id=? AND c.viewer='owner' AND c.visible
                         AND NOT c.retired AND NOT c.background AND NOT c.linked AND c.agent=?
                         AND json_extract(o.definition,'$.revision')=? AND NOT o.consumed
                         AND json_type(o.definition,'$.clock')='true'
                         AND json_type(o.definition,'$.enabled')='true'
                         AND json_extract(o.definition,'$.bot.runsIn')='chat'
                         AND json_extract(o.definition,'$.bot.resultsTo')='chat'
                         AND COALESCE(json_extract(o.definition,'$.bot.chat.sessionId'),CASE WHEN c.home THEN c.id END)=c.id)",
                        rusqlite::params![bot,rule,session,crate::session_adapter::EXECUTOR,revision],
                        |r| r.get(0)
                    ).map_err(|_| denied())?;
                    if !valid { return Err(denied()); }
                    Ok(())
                })?;
                let consent = crate::schedules::ScheduleConsent {
                    bot: bot.to_owned(), rule: rule.to_owned(), revision, session: session.to_owned(),
                    provider:client.route(), model:client.binding().0.to_owned(),
                };
                let grant = owner.schedule(host, consent.clone(), move || Ok(client.clone()))?;
                grants.insert(rule.to_owned(), (consent, grant));
                true
            }
            ("schedule-revoke", None) => {
                let (consent, _) = grants.get(rule).ok_or_else(denied)?;
                if consent.bot != bot || consent.session != session || consent.revision != revision {
                    return Err(denied());
                }
                grants.remove(rule);
                false
            }
            _ => return Err(denied()),
        };
        Ok(json!({"panel":action,"data":{"approved":approved,"rule":rule,"revision":revision,"session":session}}))
    }

    pub(super) fn draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    #[cfg(feature="google")]
    pub(super) fn google(&self,host:&Host,reader:&mut DeadlineStream<'_>)->Result<Value>{
        let mut id=[0;32];
        let mut size=[0;4];
        reader.read_exact(&mut id).map_err(io_failure)?;
        reader.read_exact(&mut size).map_err(io_failure)?;
        if id!=host.instance.as_bytes() || u32::from_be_bytes(size)>4096 {return Err(denied(()))}
        let mut bytes=vec![0;u32::from_be_bytes(size) as usize];
        reader.read_exact(&mut bytes).map_err(io_failure)?;
        let mut body:Value=serde_json::from_slice(&bytes).map_err(denied)?;
        if body["version"]!=waing_host::VERSION || body.as_object().is_none_or(|o|o.len()!=2)
            || waing_bots_wire::canonical(&body).as_bytes()!=bytes {return Err(fault("unsupported_version"))}
        let request=serde_json::from_value(body["request"].take()).map_err(denied)?;
        let owner=self.local.as_ref().ok_or_else(||fault("admission_refused"))?;
        let data=self.google.handle(host,owner,request).unwrap_or_else(|e|json!({"error":e.code}));
        Ok(json!({"version":waing_host::VERSION,"instance":host.instance,"data":data}))
    }

    pub(super) fn handle(&self, host: &Host, reader: &mut DeadlineStream<'_>) -> Result<Value> {
        let mut request = [0; 33];
        reader.read_exact(&mut request).map_err(io_failure)?;
        if &request[1..] != host.instance.as_bytes() {
            return Err(fault("stale_revision"));
        }
        match request[0] {
            0 => (),
            1 => {
                self.draining.store(true, Ordering::Release);
                host.dispatch.drain();
                #[cfg(feature="google")]
                self.google.drain()?;
                self.schedules.lock().map_err(denied)?.clear();
                record("draining");
            }
            _ => return Err(fault("invalid_request")),
        }
        let grants = self.authority.as_ref().map_or(0, |owner| owner.grants());
        Ok(json!({"instance":host.instance, "ready":!self.draining(), "grants":grants,
            "ageSeconds":self.started.elapsed().as_secs()}))
    }
}

fn id<'a>(q: &'a Value, key: &str) -> Result<&'a str> {
    q[key].as_str().filter(|value| value.len() == 32
        && value.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
        .ok_or_else(|| fault("admission_refused"))
}

pub fn serve(root: &Path) -> Result<()> {
    super::listen(root, super::Mode::Managed)
}

/// This one-shot helper never creates a profile or falls back to starting
/// another listener on an unknown result.
pub fn inspect(root: &Path, stop: Option<&str>) -> Result<Value> {
    exchange(root,stop,None)
}

#[cfg(feature="google")]
pub fn google_owner(root:&Path)->Result<Value>{
    let mut bytes=Vec::new();
    std::io::stdin().take(4097).read_to_end(&mut bytes).map_err(io_failure)?;
    if bytes.is_empty() || bytes.len()>4096{return Err(fault("invalid_request"))}
    exchange(root,None,Some(&bytes))
}

fn exchange(root:&Path,stop:Option<&str>,owner:Option<&[u8]>)->Result<Value>{
    let state = super::state_dir(root, false)?;
    super::check_endpoint(&state)?;
    std::env::set_current_dir(&state).map_err(denied)?;
    let lock = OpenOptions::new().read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open("host.lock").map_err(denied)?;
    let (socket, _) = super::published(Path::new("."), &lock)?;
    let instance = socket.file_name().and_then(|s| s.to_str())
        .and_then(|s| s.strip_prefix(".host-")).and_then(|s| s.strip_suffix(".sock"))
        .ok_or_else(|| fault("access_denied"))?;
    if stop.is_some_and(|id| id != instance) { return Err(fault("stale_revision")); }
    let mut stream = match super::connect(Path::new("."), &lock) {
        Err(e) if stop.is_none() && e.code == "host_offline" => {
            // A crashed owner can leave both socket links behind. Only report
            // offline if the profile lease is free and the pair still matches.
            let directory = std::fs::File::open(".").map_err(denied)?;
            directory.try_lock().map_err(denied)?;
            if super::published(Path::new("."), &lock)?.0 != socket {
                return Err(fault("stale_revision"));
            }
            return Err(fault("service_offline"));
        }
        result => result?,
    };
    stream.set_write_timeout(Some(Duration::from_secs(3))).map_err(io_failure)?;
    if let Some(bytes)=owner {
        stream.write_all(b"GOW1").map_err(io_failure)?;
        stream.write_all(instance.as_bytes()).map_err(io_failure)?;
        stream.write_all(&(bytes.len() as u32).to_be_bytes()).map_err(io_failure)?;
        stream.write_all(bytes).map_err(io_failure)?;
    } else {
    stream.write_all(b"SVC1").map_err(io_failure)?;
    stream.write_all(&[u8::from(stop.is_some())]).map_err(io_failure)?;
    stream.write_all(instance.as_bytes()).map_err(io_failure)?;
    }
    let mut reader = DeadlineStream::exchange(&mut stream);
    let mut length = [0; 4];
    reader.read_exact(&mut length).map_err(io_failure)?;
    let length = u32::from_be_bytes(length) as usize;
    let limit = if owner.is_some() { 4096 } else { 1024 };
    if length > limit { return Err(fault("invalid_response")); }
    let mut bytes = vec![0; length];
    reader.read_exact(&mut bytes).map_err(io_failure)?;
    let data: Value = serde_json::from_slice(&bytes).map_err(denied)?;
    if owner.is_some(){
        if data["instance"]!=instance || data["version"]!=waing_host::VERSION || !data["data"].is_object(){
            return Err(fault("google_unavailable"));
        }
        return Ok(data)
    }
    if stop.is_none() && data == json!({"error":"foreground_active"}) {
        return Err(fault("foreground_active"));
    }
    if data["instance"] != instance || !data["ready"].is_boolean() || !data["grants"].is_u64()
        || (stop.is_some() && data["ready"] != false)
    {
        return Err(fault("host_unavailable"));
    }
    Ok(data)
}

#[cfg(feature="google")]
impl Control {
    pub(super) fn maintain_google(&self,host:&Host){
        if !self.draining() && let Some(owner)=&self.local {
            self.google.maintain(host,owner.clone());
        }
    }
}
