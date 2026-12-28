//! The packaged host's Telegram mode: `waing-bots-host telegram <root>`.
//!
//! Reads `<root>/telegram.json`, a private file the app writes (mode 0600, owned by
//! this user). It holds the bot token and the model key; neither is ever printed,
//! logged or stored anywhere else, and the token goes only to `api.telegram.org`, or
//! to 127.0.0.1 when the file names a loopback port for a local fake.
use crate::bridge::{Agent, Ask, Binding, Bridge, Scheduled, StepError};
use crate::{Result, fault};
use waing_bots_transport::telegram::{OFFICIAL, Telegram};
use waing_bots_transport::{Origin, PollError};
use serde_json::Value;
use std::sync::Arc;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use waing_host::openai::OpenAi;
use waing_core::{
    Capability, Config, OperationId, OperationState, Sdk, Session, SessionId, SessionKey,
    SessionSpec, Turn, TurnRequest,
};

pub const CONFIG: &str = "telegram.json";

pub(crate) struct TopicStore {
    pub host: crate::Host,
    pub account: String,
    pub installation: String,
}

impl waing_bots_transport::telegram::TopicClaims for TopicStore {
    fn claim(
        &self,
        chat: i64,
        message: i64,
        inferred: Option<i64>,
        now_ms: i64,
    ) -> std::result::Result<waing_bots_transport::telegram::TopicClaim, PollError> {
        use waing_bots_transport::telegram::TopicClaim;
        use rusqlite::params;
        let unavailable = |_| PollError::Unavailable;
        let mut db = self.host.connection().map_err(|_| PollError::Unavailable)?;
        let tx = db.transaction().map_err(unavailable)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS telegram_topics(
                account TEXT,installation TEXT,chat INTEGER,message INTEGER,
                inferred INTEGER,seen INTEGER NOT NULL,
                PRIMARY KEY(account,installation,chat,message));
             CREATE INDEX IF NOT EXISTS telegram_topics_age
                ON telegram_topics(account,installation,seen);",
        )
        .map_err(unavailable)?;
        tx.execute(
            "DELETE FROM telegram_topics WHERE account=? AND installation=? AND seen<?",
            params![
                self.account,
                self.installation,
                now_ms.saturating_sub(7 * 86_400_000)
            ],
        )
        .map_err(unavailable)?;
        let inserted = tx
            .execute(
                "INSERT INTO telegram_topics VALUES(?,?,?,?,?,?) ON CONFLICT DO NOTHING",
                params![
                    self.account,
                    self.installation,
                    chat,
                    message,
                    inferred,
                    now_ms
                ],
            )
            .map_err(unavailable)?;
        let result = if inserted == 1 {
            tx.execute(
                "DELETE FROM telegram_topics WHERE rowid IN (
                    SELECT rowid FROM telegram_topics WHERE account=? AND installation=?
                    ORDER BY seen DESC,rowid DESC LIMIT -1 OFFSET 5000)",
                params![self.account, self.installation],
            )
            .map_err(unavailable)?;
            TopicClaim::Fresh
        } else {
            let saved = tx.query_row(
                "SELECT inferred FROM telegram_topics WHERE account=? AND installation=? AND chat=? AND message=?",
                params![self.account,self.installation,chat,message], |row| row.get(0),
            ).map_err(unavailable)?;
            TopicClaim::Replay(saved)
        };
        tx.commit().map_err(unavailable)?;
        Ok(result)
    }
}

fn invalid<T>(_: T) -> waing_bots_wire::Fault {
    fault("invalid_config")
}
fn read_private(path: &Path) -> Result<Value> {
    use std::io::Read;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW)
        .open(path)
        .map_err(|_| fault("not_configured"))?;
    let meta = file.metadata().map_err(invalid)?;
    if !meta.is_file() || meta.uid() != nix::unistd::geteuid().as_raw() || meta.mode() & 0o077 != 0
    {
        return Err(fault("access_denied"));
    }
    let mut text = String::new();
    file.take(1 << 20)
        .read_to_string(&mut text)
        .map_err(invalid)?;
    serde_json::from_str(&text).map_err(invalid)
}
fn text(v: &Value, key: &str) -> Result<String> {
    v[key]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| fault("invalid_config"))
}
/// The official origin, or a fake on 127.0.0.1: plain (`loopback`) or with full
/// certificate checks (`loopback_tls`). No other host can be named.
fn origin(v: &Value) -> Result<Origin> {
    let port = |key: &str| {
        v[key]
            .as_u64()
            .and_then(|p| u16::try_from(p).ok())
            .filter(|p| *p != 0)
            .ok_or_else(|| fault("invalid_config"))
    };
    match (&v["loopback"], &v["loopback_tls"]) {
        (Value::Null, Value::Null) => Ok(OFFICIAL),
        (_, Value::Null) => port("loopback").map(Origin::Loopback),
        (Value::Null, _) => port("loopback_tls").map(Origin::LoopbackTls),
        _ => Err(fault("invalid_config")),
    }
}
/// Personal Core sessions with a native OpenAI provider and no coding tools.
pub struct OpenAiAgent {
    client: OpenAi,
    sdk: Arc<Sdk>,
    turns: u64,
}
impl OpenAiAgent {
    fn config(principal: String) -> Config {
        Config {
            version: (1, 0),
            principal,
            policy_revision: 1,
            required: vec![Capability::Prompt],
        }
    }
    pub fn new(client: OpenAi) -> Result<Self> {
        let sdk =
            Sdk::local(Self::config("owner".into())).map_err(|_| fault("engine_unavailable"))?;
        Ok(Self {
            client,
            sdk: Arc::new(sdk),
            turns: 0,
        })
    }
    pub(crate) fn for_host(client: OpenAi, host: &crate::Host) -> Result<Self> {
        let mut slot = host
            .connector_sdk
            .lock()
            .map_err(|_| fault("storage_error"))?;
        let sdk = match slot.upgrade() {
            Some(sdk) => sdk,
            None => {
                let sdk = Arc::new(Self::open_journal(host)?);
                *slot = Arc::downgrade(&sdk);
                sdk
            }
        };
        Ok(Self {
            client,
            sdk,
            turns: 0,
        })
    }
    fn open_journal(host: &crate::Host) -> Result<Sdk> {
        use crate::ipc;
        use rusqlite::OpenFlags;
        let storage = |_| fault("storage_error");
        // The roster holds the last confirmed digest. During a write it
        // accepts exactly the previous and proposed checkpoints, until Core
        // confirms the durable write. No host transaction spans model I/O.
        let existing: bool = {
            let mut db = host.connection()?;
            let tx = db.transaction().map_err(storage)?;
            tx.execute_batch(
                "CREATE TABLE IF NOT EXISTS connector_core(
                    id INTEGER PRIMARY KEY CHECK(id=1),digest BLOB NOT NULL,pending BLOB);
                 INSERT OR IGNORE INTO connector_core VALUES(1,x'',NULL);",
            )
            .map_err(storage)?;
            let initialized = tx
                .query_row(
                    "SELECT length(digest)>0 FROM connector_core WHERE id=1",
                    [],
                    |r| r.get(0),
                )
                .map_err(storage)?;
            tx.commit().map_err(storage)?;
            initialized
        };
        let state = ipc::short_path(&host.directory)?;
        let path = state.join("sdk.sqlite3");
        if existing
            && !path
                .symlink_metadata()
                .is_ok_and(|m| m.is_file() && m.len() > 0)
        {
            return Err(fault("storage_error"));
        }
        let file = ipc::private_file(&path)?;
        ipc::check_private_db(&state, "sdk.sqlite3", &file)?;
        let conn = crate::local_db::open(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(storage)?;
        ipc::check_private_db(&state, "sdk.sqlite3", &file)?;
        // Close this descriptor before SQLite acquires its process locks.
        drop(file);
        if !existing {
            host.directory
                .sync_all()
                .map_err(|_| fault("storage_error"))?;
        }
        let config = Self::config(format!("connector:{}", host.roster_id));
        let host = host.clone();
        Sdk::from_private_journal(conn, config, move |head, pending| {
            use waing_core::Error::Unavailable;
            let db = host.connection().map_err(|_| Unavailable)?;
            let updated = db
                .execute(
                    "UPDATE connector_core SET digest=?1,pending=?2
                 WHERE id=1 AND (digest=?1 OR pending=?1)",
                    (head, pending),
                )
                .map_err(|_| Unavailable)?;
            if updated != 1 {
                return Err(Unavailable);
            }
            Ok(())
        })
        .map_err(|_| fault("engine_unavailable"))
    }
    fn session(&self, id: &SessionId) -> Option<Session> {
        let key = SessionKey {
            id: id.clone(),
            generation: 1,
        };
        match self.sdk.local_session(SessionSpec::Resume(key.clone())) {
            Err(waing_core::Error::UnknownSession) => {
                self.sdk.local_session(SessionSpec::Create(key)).ok()
            }
            result => result.ok(),
        }
    }
}
impl Agent for OpenAiAgent {
    fn answer(&mut self, ask: &Ask) -> Option<String> {
        let key = serde_json::json!([ask.room, ask.person, ask.rule]).to_string();
        use sha2::{Digest, Sha256};
        let id = SessionId::new(&format!("bots-{:x}", Sha256::digest(key))).ok()?;
        self.answer_in(ask, &id)
    }
    fn answer_in(&mut self, ask: &Ask, id: &SessionId) -> Option<String> {
        self.turns += 1;
        let operation = OperationId::new(&format!("turn-{}-{}", now(), self.turns)).ok()?;
        self.answer_operation(ask, id, operation)
    }
    fn answer_operation(
        &mut self,
        ask: &Ask,
        id: &SessionId,
        operation: OperationId,
    ) -> Option<String> {
        let session = self.session(id)?;
        let receipt = self
            .client
            .run(
                session.automation_handle(),
                session.epoch(),
                TurnRequest {
                    operation,
                    turn: Turn::Prompt {
                        text: ask.text.into(),
                        images: vec![],
                    },
                },
                None,
            )
            .ok()?;
        let OperationState::Terminal { result, .. } =
            session.automation_handle().lookup(receipt.operation).ok()?
        else {
            return None;
        };
        let trace: Value = serde_json::from_str(&result).ok()?;
        trace["result"].as_str().map(str::to_owned)
    }
}
fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}
/// Open the host at `root` and serve Telegram until stopped. The host directory lock
/// makes this exclusive with `serve`; inside that process, call [`run`] instead.
pub fn serve(root: &Path) -> Result<()> {
    run(crate::open(root)?, root)
}
/// Serve the profile's Telegram configuration on an open host until stopped. Returns
/// only on a configuration error, a host fault, a refused token (`unauthorized`) or
/// another client polling the same bot (`conflict`).
pub fn run(host: crate::Host, root: &Path) -> Result<()> {
    let config = read_private(&root.join(CONFIG))?;
    let telegram = &config["telegram"];
    let provider = Telegram::new(&text(telegram, "token")?, origin(telegram)?)
        .ok_or_else(|| fault("invalid_config"))?;
    let model = &config["model"];
    let client = match origin(model)? {
        Origin::Loopback(port) => OpenAi::loopback(&text(model, "name")?, port),
        Origin::Provider(_) => OpenAi::new(&text(model, "name")?, &text(model, "api_key")?),
        Origin::LoopbackTls(_) => return Err(fault("invalid_config")),
    }
    .map_err(invalid)?;
    let people = config["people"]
        .as_object()
        .ok_or_else(|| fault("invalid_config"))?
        .iter()
        .map(|(id, person)| {
            Ok((
                id.clone(),
                person
                    .as_str()
                    .ok_or_else(|| fault("invalid_config"))?
                    .to_owned(),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let binding = Binding {
        room: text(&config, "room")?,
        bot: text(&config, "bot")?,
        host: text(&config, "host")?,
        device: text(&config, "device")?,
        people,
    };
    let schedules = config["schedules"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .map(|s| {
            Ok(Scheduled {
                id: text(s, "id")?,
                schedule: text(s, "schedule")?,
                zone: s["zone"].as_str().map(str::to_owned),
                grace: s["grace_ms"].as_i64().unwrap_or(15 * 60 * 1000),
                prompt: text(s, "prompt")?,
                thread: text(s, "thread")?,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let wait = Duration::from_secs(config["poll_seconds"].as_u64().unwrap_or(25).clamp(1, 50));
    let mut agent = OpenAiAgent::for_host(client, &host)?;
    let mut bridge = Bridge::new(host, provider, binding, schedules, now())?;
    bridge.recover()?;
    let mut pacing = Pacing::new(Instant::now());
    loop {
        // A failed tick is tried again next pass. Only fault codes reach stderr.
        if let Err(fault) = bridge.tick(&mut agent, now()) {
            eprintln!("schedule: {}", fault.code);
        }
        if !pacing.poll_due(Instant::now()) {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        let result = bridge.step(&mut agent, now(), wait);
        if let Err(StepError::Host(code)) = &result {
            eprintln!("delivery: {code}");
        }
        if let Some(stop) = pacing.after(&result, Instant::now()) {
            return Err(stop);
        }
    }
}
/// The reply state of every admitted send, as JSON lines on stdout, for the app.
pub fn status(root: &Path) -> Result<()> {
    let config = read_private(&root.join(CONFIG))?;
    let telegram = &config["telegram"];
    let provider = Telegram::new(&text(telegram, "token")?, origin(telegram)?)
        .ok_or_else(|| fault("invalid_config"))?;
    let binding = Binding {
        room: text(&config, "room")?,
        bot: text(&config, "bot")?,
        host: text(&config, "host")?,
        device: text(&config, "device")?,
        people: vec![],
    };
    let bridge = Bridge::new(crate::open(root)?, provider, binding, vec![], now())?;
    for (event, reply) in bridge.replies()? {
        use crate::outbox::Reply;
        let state = match reply {
            Reply::Pending => "pending",
            Reply::Held => "held",
            Reply::Delivered(_) => "delivered",
            Reply::Unknown => "unknown",
            Reply::Refused => "refused",
            Reply::Denied => "denied",
            Reply::Expired => "expired",
            Reply::NotSent => "not_sent",
        };
        println!("{}", serde_json::json!({"event": event, "reply": state}));
    }
    Ok(())
}

/// When the serve loop polls next. Schedules tick every pass whatever happened to
/// the last poll, so a long rate limit or a host fault never makes them miss.
pub(crate) struct Pacing {
    next_poll: Instant,
    backoff: Duration,
}
impl Pacing {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            next_poll: now,
            backoff: Duration::from_secs(1),
        }
    }
    pub(crate) fn poll_due(&self, now: Instant) -> bool {
        now >= self.next_poll
    }
    /// Record a step's result. Some fault when serving must stop.
    pub(crate) fn after(
        &mut self,
        result: &std::result::Result<crate::bridge::Report, StepError>,
        now: Instant,
    ) -> Option<waing_bots_wire::Fault> {
        match result {
            Ok(_) => {
                self.next_poll = now;
                self.backoff = Duration::from_secs(1);
            }
            Err(StepError::Provider(PollError::Unauthorized)) => {
                return Some(fault("unauthorized"));
            }
            Err(StepError::Provider(PollError::Conflict)) => return Some(fault("conflict")),
            Err(StepError::Provider(PollError::RateLimited(delay))) => {
                self.next_poll = now + *delay
            }
            Err(_) => {
                self.next_poll = now + self.backoff;
                self.backoff = (self.backoff * 2).min(Duration::from_secs(30));
            }
        }
        None
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_rate_limit_delays_polling_only() {
        let t = Instant::now();
        let mut p = Pacing::new(t);
        assert!(p.poll_due(t));
        let limited = Err(StepError::Provider(PollError::RateLimited(
            Duration::from_secs(1800),
        )));
        assert!(p.after(&limited, t).is_none());
        assert!(!p.poll_due(t + Duration::from_secs(60)));
        assert!(p.poll_due(t + Duration::from_secs(1800)));
    }
    #[test]
    fn host_faults_back_off_and_a_refused_token_stops() {
        let t = Instant::now();
        let mut p = Pacing::new(t);
        let fault = Err(StepError::Host("storage_error".into()));
        assert!(p.after(&fault, t).is_none());
        assert!(!p.poll_due(t));
        assert!(p.poll_due(t + Duration::from_secs(1)));
        assert!(p.after(&fault, t).is_none());
        assert!(!p.poll_due(t + Duration::from_secs(1)));
        assert!(p.after(&Ok(Default::default()), t).is_none());
        assert!(p.poll_due(t));
        let refused = Err(StepError::Provider(PollError::Unauthorized));
        assert_eq!(p.after(&refused, t).map(|f| f.code), Some("unauthorized"));
        let conflict = Err(StepError::Provider(PollError::Conflict));
        assert_eq!(p.after(&conflict, t).map(|f| f.code), Some("conflict"));
    }
    /// W7B-K1: a stream that cannot take its next message is offered it again after
    /// 1, 2, 4, 8 and 16 seconds, then every 30, and at once after a step that moved.
    #[test]
    fn a_stuck_stream_is_tried_again_at_most_thirty_seconds_apart() {
        let t = Instant::now();
        let mut p = Pacing::new(t);
        let stuck = Err(StepError::Host("delivery_unavailable".into()));
        for wait in [1, 2, 4, 8, 16, 30, 30, 30] {
            assert!(p.after(&stuck, t).is_none());
            assert!(!p.poll_due(t + Duration::from_secs(wait - 1)));
            assert!(p.poll_due(t + Duration::from_secs(wait)));
        }
        assert!(p.after(&Ok(Default::default()), t).is_none());
        assert!(p.poll_due(t));
        assert!(p.after(&stuck, t).is_none());
        assert!(p.poll_due(t + Duration::from_secs(1)));
    }
}

#[test]
fn durable_topic_claims_expire_and_are_bounded_per_account_and_installation() {
    use waing_bots_transport::telegram::{TopicClaim, TopicClaims};
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(
        dir.path(),
        std::os::unix::fs::PermissionsExt::from_mode(0o700),
    )
    .unwrap();
    let host = crate::open(dir.path()).unwrap();
    let store = |account: &str, installation: &str| TopicStore {
        host: host.clone(),
        account: account.into(),
        installation: installation.into(),
    };
    let first = store("A", "one");
    let second = store("B", "one");
    let other = store("A", "two");
    for claim in [&first, &second, &other] {
        assert!(matches!(
            claim.claim(42, 1, Some(77), 1).unwrap(),
            TopicClaim::Fresh
        ));
    }
    {
        let db = host.connection().unwrap();
        db.execute_batch(
            "WITH RECURSIVE n(i) AS (VALUES(2) UNION ALL SELECT i+1 FROM n WHERE i<5000)
             INSERT INTO telegram_topics SELECT 'A','one',42,i,NULL,2 FROM n;",
        )
        .unwrap();
    }
    assert!(matches!(
        first.claim(42, 5001, None, 2).unwrap(),
        TopicClaim::Fresh
    ));
    assert!(matches!(
        first.claim(42, 1, None, 3).unwrap(),
        TopicClaim::Fresh
    ));
    for claim in [&second, &other] {
        assert!(matches!(
            claim.claim(42, 1, None, 1 + 7 * 86_400_000).unwrap(),
            TopicClaim::Replay(Some(77))
        ));
        assert!(matches!(
            claim.claim(42, 1, None, 2 + 7 * 86_400_000).unwrap(),
            TopicClaim::Fresh
        ));
    }
}
