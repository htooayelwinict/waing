//! One Discord channel (a guild channel or a DM) and its permitted people.
//! The caller drives the Gateway by polling. Resume state is per live instance.
//! Host offsets are independent of Discord's per-session sequence numbers.
use crate::rest::{self, SendDetail};
use crate::signature::fresh;
use crate::ws::{Frame, Socket};
use crate::{Failure, Inbound, Origin, PollError, Provider, Sender, Sent, Update};
use PollError::Unavailable;
use serde_json::{Value, json};
use std::time::{Duration, Instant};

const HOST: &str = "discord.com";
const GATEWAY: &[&str] = &["gateway.discord.gg"];
pub const OFFICIAL: Origin = Origin::Provider(HOST);

#[cfg(test)]
mod route_cases;
mod route;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Revocation {
    Guild,
    Channel,
}

type Withdrawal = Box<dyn Fn(&str, Revocation) -> bool + Send + Sync>;
type DeliveryCheck = Box<dyn Fn(&str) -> bool + Send + Sync>;

struct Session {
    id: String,
    /// Last dispatch consumed, excluding the message still waiting on the host.
    sequence: u64,
}
struct Heartbeat {
    interval: Duration,
    next: Instant,
    waiting: bool,
}
struct Connection {
    socket: Socket,
    /// Absent until the server's Hello.
    heartbeat: Option<Heartbeat>,
}
impl Connection {
    fn post(&mut self, value: Value) -> Result<(), PollError> {
        self.socket.send(Frame::Text(value.to_string()))
    }
    fn beat(&mut self, sequence: Option<u64>) -> Result<(), PollError> {
        self.post(json!({"op":1,"d":sequence}))?;
        let timer = self.heartbeat.as_mut().ok_or(Unavailable)?;
        timer.next = Instant::now() + timer.interval;
        timer.waiting = true;
        Ok(())
    }
}

pub struct Discord {
    origin: Origin,
    token: String,
    bot: String,
    guild: Option<String>,
    channel: String,
    installation: String,
    revoked: bool,
    parent: Option<String>,
    unavailable: bool,
    withdrawal: Option<Withdrawal>,
    outstanding: Option<Revocation>,
    delivery_check: Option<DeliveryCheck>,
    people: Vec<String>,
    gateway: Option<String>,
    connection: Option<Connection>,
    session: Option<Session>,
    pending: Option<(u64, Update)>,
    offset: i64,
    detail: Option<SendDetail>,
}

fn snowflake(s: &str) -> bool {
    (17..=20).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_digit())
        && !s.starts_with('0')
        && s.parse::<u64>().is_ok()
}

impl Discord {
    /// Public identity for one Gateway route. Discord threads have their
    /// own channel IDs, so each thread retains its own stream and outbox.
    pub fn installation_key(bot: &str, guild: Option<&str>, channel: &str) -> Option<String> {
        if !snowflake(bot) || !snowflake(channel) || guild.is_some_and(|id| !snowflake(id)) {
            return None;
        }
        Some(format!("discord:{bot}:{}:{channel}",guild.unwrap_or("dm")))
    }

    /// A disconnected route can only be restored on a fresh provider. Old
    /// held replies keep the original revision, including across restarts.
    pub fn bind_revision(&mut self, revision: i64) -> bool {
        if revision < 1 || self.installation.contains('@') || self.connection.is_some()
            || self.gateway.is_some() || self.revoked {
            return false;
        }
        self.installation.push_str(&format!("@{revision}"));
        true
    }

    pub fn people(&self) -> &[String] { &self.people }

    /// `guild` is None for a DM. A Discord thread has its own channel ID.
    pub fn new(
        token: &str,
        bot: &str,
        guild: Option<&str>,
        channel: &str,
        people: &[&str],
        origin: Origin,
    ) -> Option<Self> {
        let installation = Self::installation_key(bot,guild,channel)?;
        if !rest::allowed(&origin, HOST)
            || !(1..=1024).contains(&token.len())
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || people.is_empty()
            || guild.is_none() && people.len() != 1
            || people.iter().any(|s| !snowflake(s) || *s == bot || guild == Some(*s))
            || people.iter().collect::<std::collections::HashSet<_>>().len() != people.len()
        {
            return None;
        }
        Some(Self {
            origin,
            token: token.into(),
            bot: bot.into(),
            guild: guild.map(str::to_owned),
            channel: channel.into(),
            installation,
            revoked: false,
            parent: None,
            unavailable: false,
            withdrawal: None,
            outstanding: None,
            delivery_check: None,
            people: people.iter().map(|s| s.to_string()).collect(),
            gateway: None,
            connection: None,
            session: None,
            pending: None,
            offset: 0,
            detail: None,
        })
    }

    pub fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }

    fn connect(&mut self) -> Result<Connection, PollError> {
        if self.gateway.is_none() {
            let r = rest::request(
                &self.origin,
                "/api/v10/gateway/bot",
                &format!("Bot {}", self.token),
                None,
                None,
                Duration::from_secs(10),
            )
            .map_err(|_| Unavailable)?;
            if let Some(error) = r.poll_error() {
                return Err(error);
            }
            let base = r.json["url"]
                .as_str()
                .ok_or(Unavailable)?
                .trim_end_matches('/');
            if base.len() > 256 || base.contains(['?', '#']) {
                return Err(Unavailable);
            }
            self.gateway = Some(format!("{base}/?v=10&encoding=json"));
        }
        // Keep the same pinned gateway for Resume. A dispatch cannot choose
        // a new destination for the bot token through resume_gateway_url.
        let socket = Socket::connect(
            self.gateway.as_deref().ok_or(Unavailable)?,
            &self.origin,
            GATEWAY,
        )?;
        Ok(Connection {
            socket,
            heartbeat: None,
        })
    }

    fn hello(&self, c: &mut Connection, data: &Value) -> Result<(), PollError> {
        let millis = data["heartbeat_interval"]
            .as_u64()
            .filter(|n| (1..=120000).contains(n))
            .ok_or(Unavailable)?;
        let interval = Duration::from_millis(millis);
        c.heartbeat = Some(Heartbeat {
            interval,
            next: Instant::now() + interval,
            waiting: false,
        });
        if let Some(session) = &self.session {
            c.post(json!({"op":6,"d":{"token":self.token,"session_id":session.id,"seq":session.sequence}}))
        } else {
            // GUILDS for revocation plus guild messages and content, or DMs.
            let intents = if self.guild.is_some() {
                1 | (1 << 9) | (1 << 15)
            } else {
                1 << 12
            };
            c.post(json!({"op":2,"d":{"token":self.token,"intents":intents,
                "properties":{"os":std::env::consts::OS,"browser":"Waing","device":"Waing"}}}))
        }
    }

    fn message(&self, d: &Value, now: i64) -> Option<Inbound> {
        let sender = d["author"]["id"].as_str()?;
        let event = d["id"].as_str()?;
        let text = d["content"].as_str()?;
        let sent_at = rest::timestamp(d["timestamp"].as_str()?)?;
        let guild_matches = match self.guild.as_deref() {
            Some(guild) => d["guild_id"] == guild,
            None => d.get("guild_id").is_none(),
        };
        if !guild_matches
            || d["channel_id"] != self.channel
            || !self.people.iter().any(|id| id == sender)
            || d["author"].get("bot").is_some_and(|b| b != false)
            || d["author"].get("system").is_some_and(|b| b != false)
            || d.get("webhook_id").is_some()
            || !matches!(d["type"].as_u64(), Some(0 | 19))
            || !snowflake(event)
            || !fresh(now, sent_at)
            || text.trim().is_empty()
            || text.len() > 16384
        {
            return None;
        }
        Some(Inbound {
            event: event.into(),
            thread: self.channel.clone(),
            sender: Some(Sender {
                id: sender.into(),
                bot: false,
            }),
            direct: self.guild.is_none(),
            text: text.into(),
            sent_at,
        })
    }

    fn dispatch(&mut self, v: &Value, now: i64) -> Result<Option<Update>, PollError> {
        let seq = v["s"].as_u64().ok_or(Unavailable)?;
        let kind = v["t"].as_str().ok_or(Unavailable)?;
        let data = &v["d"];
        if kind == "READY" {
            if self.session.is_some()
                || data["user"]["id"] != self.bot
                || data["user"]["bot"] != true
            {
                self.revoked = true;
                self.pending = None;
                self.session = None;
                return Err(PollError::Unauthorized);
            }
            let id = data["session_id"]
                .as_str()
                .filter(|s| (1..=256).contains(&s.len()))
                .ok_or(Unavailable)?;
            self.session = Some(Session {
                id: id.into(),
                sequence: seq,
            });
            return Ok(None);
        }
        let last = self.session.as_ref().ok_or(Unavailable)?.sequence;
        if seq <= last {
            return Ok(None);
        }
        if let Err(e) = self.pending_control(v) {
            if self.unavailable && let Some(session) = &mut self.session {
                session.sequence = seq;
            }
            return Err(e);
        }
        if !self.unavailable && kind == "MESSAGE_CREATE"
            && let Some(m) = self.message(data, now)
        {
            self.offset = self.offset.checked_add(1).ok_or(Unavailable)?;
            let update = Update {
                id: self.offset,
                message: Some(m),
            };
            self.pending = Some((seq, update.clone()));
            return Ok(Some(update));
        }
        self.session.as_mut().ok_or(Unavailable)?.sequence = seq;
        Ok(None)
    }

    /// As for Provider::poll, with an explicit wall clock for timestamp checks.
    pub fn poll_at(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        now: i64,
    ) -> Result<Vec<Update>, PollError> {
        self.current()?;
        let started = Instant::now();
        let updates = self.receive(after, wait, now, false)?;
        if !updates.is_empty() {
            self.preflight()?;
            let wall = now.saturating_add(started.elapsed().as_secs() as i64);
            if updates.iter().any(|u| u.message.as_ref().is_some_and(|m| !fresh(wall, m.sent_at))) {
                self.pending = None;
                self.connection = None;
                return Ok(vec![]);
            }
        }
        Ok(updates)
    }

    fn receive(&mut self, after: Option<i64>, wait: Duration, now: i64, controls: bool)
        -> Result<Vec<Update>, PollError>
    {
        let start = Instant::now();
        self.offset = self.offset.max(after.unwrap_or_default());
        let replay = if let Some((seq, update)) = &self.pending {
            if Some(update.id) <= after {
                // Only a saved offset can consume a previously offered dispatch.
                if let Some(session) = &mut self.session {
                    session.sequence = *seq;
                }
                self.pending = None;
                None
            } else if update
                .message
                .as_ref()
                .is_some_and(|m| fresh(now, m.sent_at))
            {
                Some(update.clone())
            } else {
                // Resume from before the expired offer. A redelivery gets the
                // same timestamp checks as any other new dispatch.
                self.pending = None;
                self.connection = None;
                return Ok(vec![]);
            }
        } else {
            None
        };
        let budget = if replay.is_some() {
            wait.min(Duration::from_millis(10))
        } else {
            wait
        };
        let deadline = start + budget.clamp(Duration::from_millis(1), Duration::from_secs(60));
        // Returning early on a connection error discards the socket, preserving
        // the last safe checkpoint for a Resume on the next call.
        let mut c = match self.connection.take() {
            Some(c) => c,
            None if replay.is_some() => return Ok(replay.into_iter().collect()),
            None => self.connect()?,
        };
        let mut updates: Vec<_> = replay.into_iter().collect();
        let mut skipped = false;
        for _ in 0..128 {
            let mut until = deadline;
            if let Some(h) = &c.heartbeat {
                if Instant::now() >= h.next {
                    if h.waiting {
                        return Err(Unavailable);
                    }
                    c.beat(self.session.as_ref().map(|s| s.sequence))?;
                    continue;
                }
                until = until.min(h.next);
            }
            let Some(timeout) = until.checked_duration_since(Instant::now()) else {
                break;
            };
            let frame = match c.socket.read(timeout) {
                Ok(frame) => frame,
                Err(err) => {
                    match c.socket.close_code() {
                        Some(4004) => {
                            self.revoked = true;
                            self.pending = None;
                            self.session = None;
                            return Err(PollError::Unauthorized);
                        }
                        Some(4007 | 4009) => self.session = None,
                        _ => {}
                    }
                    if !updates.is_empty() {
                        return Ok(updates);
                    }
                    return Err(err);
                }
            };
            let Some(frame) = frame else {
                if Instant::now() >= deadline {
                    break;
                }
                continue;
            };
            let Frame::Text(raw) = frame else {
                return Err(Unavailable);
            };
            let v: Value = serde_json::from_str(&raw).map_err(|_| Unavailable)?;
            let op = v["op"].as_u64().ok_or(Unavailable)?;
            if c.heartbeat.is_none() {
                if op != 10 {
                    return Err(Unavailable);
                }
                self.hello(&mut c, &v["d"])?;
                continue;
            }
            match op {
                0 => {
                    // Do not buffer an unbounded stream behind a pending
                    // message. Disconnect and resume after the host saves it.
                    if !updates.is_empty() {
                        self.pending_control(&v)?;
                        if controls {
                            skipped = true;
                            continue;
                        }
                        return Ok(updates);
                    }
                    let wall = now.saturating_add(start.elapsed().as_secs() as i64);
                    if let Some(update) = self.dispatch(&v, wall)? {
                        updates.push(update);
                        break;
                    }
                }
                1 => c.beat(self.session.as_ref().map(|s| s.sequence))?,
                7 => return Ok(updates),
                9 => {
                    if v["d"] != true {
                        self.session = None;
                    }
                    return Err(Unavailable);
                }
                11 => c.heartbeat.as_mut().ok_or(Unavailable)?.waiting = false,
                _ => return Err(Unavailable),
            }
            // Serve one control frame without delaying the replay.
            if !controls && !updates.is_empty() {
                break;
            }
        }
        // Resume before any later dispatch read solely to detect access loss.
        if !skipped { self.connection = Some(c); }
        Ok(updates)
    }
}

impl Provider for Discord {
    fn origin(&self) -> &'static str {
        "discord"
    }
    fn account(&self) -> &str {
        &self.bot
    }
    fn installation(&self) -> &str { &self.installation }
    fn last_send(&self) -> Option<&SendDetail> { self.detail.as_ref() }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        self.poll_at(after, wait, rest::unix_time())
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        self.detail = None;
        if self.revoked || thread != self.channel || text.trim().is_empty() || text.encode_utf16().count() > 2000 {
            self.flush_withdrawal();
            return Sent::Refused;
        }
        if let Err(e) = self.before_delivery() {
            return match e {
                PollError::Unauthorized => Sent::Refused,
                PollError::RateLimited(delay) => {
                    self.detail = Some(SendDetail::RateLimited(delay));
                    Sent::NotSent
                }
                _ => Sent::NotSent,
            };
        }
        let path = format!("/api/v10/channels/{thread}/messages");
        let response = match rest::request(
            &self.origin,
            &path,
            &format!("Bot {}", self.token),
            None,
            Some(&json!({"content":text,"allowed_mentions":{"parse":[]}})),
            Duration::from_secs(30),
        ) {
            Ok(r) => r,
            Err(Failure::Unknown) => return Sent::Unknown,
            Err(Failure::NotSent) => return Sent::NotSent,
        };
        match response.status {
            200 if response.json["channel_id"] == thread
                && response.json.get("guild_id").is_none_or(|id| id.as_str().is_some() && id.as_str()==self.guild.as_deref())
                && response.json.get("author").is_none_or(|a| a["id"]==self.bot) => {
                match response.json["id"].as_str().filter(|s| snowflake(s)) {
                    Some(id) => Sent::Accepted(id.into()),
                    None => Sent::Unknown,
                }
            }
            429 => {
                let delay = response.json["retry_after"]
                    .as_f64()
                    .filter(|s| *s > 0.0 && s.is_finite())
                    .map(|s| Duration::from_secs_f64(s.clamp(0.001, 86400.0)))
                    .or(response.retry_after)
                    .unwrap_or(Duration::from_secs(1));
                self.detail = Some(SendDetail::RateLimited(delay));
                Sent::NotSent
            }
            400 | 401 | 403 | 404 | 413 => {
                if matches!(response.status,403|404)
                    && matches!(response.json["code"].as_u64(),Some(50001|10003)) {
                    self.revoke(Revocation::Channel);
                }
                // Never echo Discord's free-form error message.
                self.detail = Some(match response.json["code"].as_u64() {
                    Some(50013) => SendDetail::ProviderCode("50013"),
                    Some(50001) => SendDetail::ProviderCode("50001"),
                    Some(10003) => SendDetail::ProviderCode("10003"),
                    _ => SendDetail::Refused(response.status),
                });
                Sent::Refused
            }
            _ => Sent::Unknown,
        }
    }
}
