//! Lark and Feishu long connections. The tenant's own app credentials authenticate
//! discovery and the provider's regional WSS connection authenticates frames.
//! Drive poll regularly, including between turns, for pings and saved-offset ACKs.
mod pbbp2;
#[cfg(test)]
mod routing_tests;

use crate::rest::{self, Response, SendDetail};
use crate::signature::fresh;
use crate::ws::{Frame, Socket};
use crate::{Failure, Inbound, Origin, PollError, Provider, Sender, Sent, Update};
use PollError::Unavailable;
use pbbp2::{Fragments, Packet};
use serde_json::{Value, json};
use std::{
    hash::{BuildHasher, RandomState},
    time::{Duration, Instant},
};

pub const LARK: Origin = Origin::Provider("open.larksuite.com");
pub const FEISHU: Origin = Origin::Provider("open.feishu.cn");
const DEADLINE: Duration = Duration::from_secs(30);

struct Connection {
    socket: Socket,
    service: u32,
    fragments: Fragments,
    interval: Duration,
    next_ping: Instant,
    unanswered: Option<Instant>,
    buffered: Option<Frame>,
}
struct Pending {
    update: Update,
    envelope_time: i64,
    mentioned: bool,
    card: Option<CardAction>,
    ack: Vec<u8>,
}

struct Offer {
    message: Inbound,
    envelope_time: i64,
    mentioned: bool,
    card: Option<CardAction>,
}

pub struct CardAction {
    pub message: String,
    pub chat: String,
    pub operator: String,
    pub choice: Choice,
}

pub enum Choice {
    Stop { external_id: String },
    Answer { prompt_id: String, option_id: String },
}

pub struct Lark {
    app: String,
    secret: String,
    tenant: String,
    allowed: Vec<String>,
    bot_open_id: Option<String>,
    origin: Origin,
    connection: Option<Connection>,
    pending: Option<Pending>,
    last_id: i64,
    detail: Option<SendDetail>,
}

fn identifier(s: &str) -> bool {
    (1..=256).contains(&s.len())
        && s.bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
}
fn millis(v: &Value) -> Option<i64> {
    Some(v.as_str()?.parse::<i64>().ok()? / 1000)
}

fn interval(config: &Value) -> Option<Duration> {
    let seconds = config["PingInterval"].as_f64()?;
    (0.01..=2147483.)
        .contains(&seconds)
        .then(|| Duration::from_secs_f64(seconds))
}

fn throttle(r: &Response) -> Option<SendDetail> {
    (r.status == 429 || (matches!(r.status, 200 | 400) && r.json["code"] == 99991400))
        .then(|| SendDetail::RateLimited(r.retry_after.unwrap_or(Duration::from_secs(1))))
}

impl Connection {
    fn ping(&mut self) -> Result<(), PollError> {
        let now = Instant::now();
        if self.unanswered.is_some_and(|t| now >= t) {
            return Err(Unavailable);
        }
        if now >= self.next_ping {
            self.socket.send(Frame::Binary(pbbp2::ping(self.service)))?;
            // Only inbound frames clear the first unanswered ping's timeout.
            self.unanswered.get_or_insert(now + DEADLINE);
            self.next_ping = now + self.interval;
        }
        Ok(())
    }

    // While a host save is outstanding, process pongs without consuming the
    // next event. At most one bounded frame can wait behind the pending update.
    fn keep_alive(&mut self) -> Result<(), PollError> {
        self.ping()?;
        if self.buffered.is_some() {
            return Ok(());
        }
        if let Some(Frame::Binary(bytes)) = self.socket.read(Duration::ZERO)? {
            self.unanswered = None;
            if let Some(packet) = Packet::decode(&bytes, self.service)
                && self.apply_pong(&packet)
            {
                return Ok(());
            }
            self.buffered = Some(Frame::Binary(bytes));
        }
        Ok(())
    }

    fn apply_pong(&mut self, packet: &Packet) -> bool {
        let Some(config) = packet.pong() else {
            return false;
        };
        if let Some(new) = serde_json::from_slice::<Value>(config)
            .ok()
            .as_ref()
            .and_then(interval)
        {
            self.interval = new;
            self.next_ping = Instant::now() + new;
        }
        true
    }

    fn receive(&mut self, wait: Duration) -> Result<Option<Frame>, PollError> {
        if self.buffered.is_some() {
            return Ok(self.buffered.take());
        }
        self.ping()?;
        let now = Instant::now();
        let wake = self
            .next_ping
            .min(self.unanswered.unwrap_or(self.next_ping));
        let result = self
            .socket
            .read(wait.min(wake.saturating_duration_since(now)))?;
        if result.is_some() {
            self.unanswered = None
        }
        Ok(result)
    }
}

impl Lark {
    pub fn new(
        app: &str,
        secret: &str,
        tenant: &str,
        open_ids: &[&str],
        origin: Origin,
    ) -> Option<Self> {
        if !matches!(
            origin,
            LARK | FEISHU | Origin::Loopback(_) | Origin::LoopbackTls(_)
        ) || !identifier(app)
            || !identifier(tenant)
            || secret.is_empty()
            || secret.len() > 4096
            || !secret.bytes().all(|b| b.is_ascii_graphic())
            || open_ids.is_empty()
            || !open_ids.iter().all(|s| identifier(s))
        {
            return None;
        }
        Some(Self {
            app: app.into(),
            secret: secret.into(),
            tenant: tenant.into(),
            allowed: open_ids.iter().map(|s| s.to_string()).collect(),
            bot_open_id: None,
            origin,
            connection: None,
            pending: None,
            last_id: 0,
            detail: None,
        })
    }
    pub fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }

    /// The app's own open id comes from the authenticated setup probe.
    pub fn with_bot_open_id(mut self, bot: &str) -> Option<Self> {
        if !identifier(bot) || self.pending.is_some() || self.connection.is_some() {
            return None;
        }
        self.bot_open_id = Some(bot.to_owned());
        Some(self)
    }

    fn post(&self, path: &str, token: &str, body: Value) -> Result<Response, Failure> {
        rest::request(
            &self.origin,
            path,
            token,
            None,
            Some(&body),
            Duration::from_secs(15),
        )
    }

    fn discover(&self) -> Result<Connection, PollError> {
        let answer = self
            .post(
                "/callback/ws/endpoint",
                "",
                json!({"AppID":self.app,"AppSecret":self.secret}),
            )
            .map_err(|_| Unavailable)?;
        if let Some(err) = answer.poll_error() {
            return Err(err);
        }
        match answer.json["code"].as_i64() {
            Some(0) => (),
            Some(1000040345 | 10003 | 10014 | 20001 | 99991660 | 99991665) => {
                return Err(PollError::Unauthorized);
            }
            Some(99991400) => {
                return Err(PollError::RateLimited(
                    answer.retry_after.unwrap_or(Duration::from_secs(1)),
                ));
            }
            _ => return Err(Unavailable),
        }
        let data = &answer.json["data"];
        let url = data["URL"].as_str().ok_or(Unavailable)?;
        let mut ids = url
            .split_once('?')
            .ok_or(Unavailable)?
            .1
            .split('&')
            .filter_map(|s| s.strip_prefix("service_id="));
        let service = ids
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or(Unavailable)?;
        if ids.next().is_some() {
            return Err(Unavailable);
        }
        let hosts = if self.origin == FEISHU {
            ["open-ws.feishu.cn", "msg-frontier.feishu.cn"]
        } else {
            ["open-ws.larksuite.com", "msg-frontier.larksuite.com"]
        };
        let socket = Socket::connect(url, &self.origin, &hosts)?;
        Ok(Connection {
            socket,
            service,
            fragments: Fragments::default(),
            interval: interval(&data["ClientConfig"]).unwrap_or(Duration::from_secs(120)),
            next_ping: Instant::now(),
            unanswered: None,
            buffered: None,
        })
    }

    fn inbound(&self, payload: &[u8], now: i64) -> Option<Offer> {
        let value: Value = serde_json::from_slice(payload).ok()?;
        let header = &value["header"];
        let sender = &value["event"]["sender"];
        let message = &value["event"]["message"];
        let envelope_time = millis(&header["create_time"])?;
        if value["schema"] != "2.0"
            || header["app_id"] != self.app
            || header["tenant_key"] != self.tenant
            || !fresh(now, envelope_time)
        {
            return None;
        }
        if header["event_type"] == "card.action.trigger" {
            return self.callback(header,&value["event"],envelope_time);
        }
        let sent_at = millis(&message["create_time"])?;
        let user = sender["sender_id"]["open_id"].as_str()?;
        if header["event_type"] != "im.message.receive_v1"
            || !fresh(now, sent_at)
            || self.bot_open_id.as_deref() == Some(user)
            || sender["sender_type"] != "user"
            || sender["tenant_key"] != self.tenant
            || !self.allowed.iter().any(|id| id == user)
            || message["message_type"] != "text"
        {
            return None;
        }
        let chat = message["chat_id"].as_str().filter(|s| identifier(s))?;
        let event = message["message_id"].as_str().filter(|s| identifier(s))?;
        let (thread, direct) = match message["chat_type"].as_str()? {
            "p2p" => (chat.to_owned(), true),
            "group" => {
                let root = match message.get("root_id") {
                    None => event,
                    Some(v) => match v.as_str()? {
                        "" => event,
                        root => root,
                    },
                };
                if !identifier(root) {
                    return None;
                }
                (format!("{chat}/{root}"), false)
            }
            _ => return None,
        };
        let content: Value = serde_json::from_str(message["content"].as_str()?).ok()?;
        let mut text = content["text"].as_str()?.trim().to_owned();
        let mut mentioned = false;
        if let Some(bot) = &self.bot_open_id && let Some(entries) = message["mentions"].as_array() {
            for entry in entries.iter().take(100) {
                let open = entry["id"].get("open_id").unwrap_or(&entry["open_id"]);
                if open.as_str() == Some(bot.as_str()) {
                    mentioned = true;
                    if let Some(key) = entry["key"].as_str()
                        .filter(|s| s.starts_with("@_user_") && s.len() < 80)
                    {
                        text = text.replace(key,"").trim().to_owned();
                    }
                }
            }
        }
        if text.is_empty() {
            return None;
        }
        Some(Offer {
            message: Inbound {
                event: event.into(),
                thread,
                sender: Some(Sender {
                    id: user.into(),
                    bot: false,
                }),
                direct,
                text,
                sent_at,
            },
            envelope_time,
            mentioned,
            card: None,
        })
    }

    fn callback(&self, header: &Value, e: &Value, at: i64) -> Option<Offer> {
        let bot = self.bot_open_id.as_deref()?;
        let user = e["operator"]["open_id"].as_str()?;
        if user == bot || !self.allowed.iter().any(|id| id == user)
            || e["operator"].get("tenant_key").is_some_and(|v| v != &self.tenant)
        {
            return None;
        }
        let event = header["event_id"].as_str().filter(|s| identifier(s))?;
        let chat = e["context"].get("open_chat_id").unwrap_or(&e["open_chat_id"])
            .as_str().filter(|s| identifier(s))?;
        let message = e["context"].get("open_message_id").unwrap_or(&e["open_message_id"])
            .as_str().filter(|s| identifier(s))?;
        let v = &e["action"]["value"];
        let choice = match v["action"].as_str()? {
            "stop" => {
                let external = v["externalId"].as_str()?;
                let (app,target) = external.split_once(':')?;
                if app != self.app || target.is_empty() || target.len() > 513 { return None; }
                Choice::Stop { external_id:external.to_owned() }
            }
            "answer" => Choice::Answer {
                prompt_id:v["promptId"].as_str().filter(|s| identifier(s))?.to_owned(),
                option_id:v["optionId"].as_str().filter(|s| identifier(s))?.to_owned(),
            },
            _ => return None,
        };
        Some(Offer {
            message:Inbound { event:format!("card:{event}"),thread:chat.into(),
                sender:Some(Sender{id:user.into(),bot:false}),direct:true,text:String::new(),sent_at:at },
            envelope_time:at,mentioned:false,
            card:Some(CardAction { message:message.into(),chat:chat.into(),operator:user.into(),choice }),
        })
    }

    /// Drive polling against a host-supplied Unix clock, in seconds.
    pub fn poll_at(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        now: i64,
    ) -> Result<Vec<Update>, PollError> {
        let started = Instant::now();
        self.drive(after, wait, || {
            now.saturating_add(started.elapsed().as_secs() as i64)
        })
    }

    fn drive(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        clock: impl Fn() -> i64,
    ) -> Result<Vec<Update>, PollError> {
        let result = self.next(after, wait, clock);
        if result.is_err() {
            self.connection = None;
        }
        result
    }

    fn next(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        clock: impl Fn() -> i64,
    ) -> Result<Vec<Update>, PollError> {
        let saved = after.unwrap_or(0);
        match self.pending.take() {
            None => {}
            Some(pending) if saved >= pending.update.id => {
                // An acknowledgement belongs only to the original connection.
                if let Some(conn) = &mut self.connection {
                    conn.socket.send(Frame::Binary(pending.ack))?;
                }
                if wait.is_zero() {
                    return Ok(Vec::new());
                }
            }
            Some(pending) => {
                // Never let an unsaved, expired offer block a new connection.
                // Dropping the socket also discards any read-ahead or fragments.
                let now = clock();
                if !fresh(now, pending.envelope_time)
                    || !pending
                        .update
                        .message
                        .as_ref()
                        .is_some_and(|m| fresh(now, m.sent_at))
                {
                    self.connection = None;
                    return Ok(Vec::new());
                }
                let replay = pending.update.clone();
                self.pending = Some(pending);
                if let Some(conn) = &mut self.connection {
                    conn.keep_alive()?;
                }
                return Ok(vec![replay]);
            }
        }
        if self.connection.is_none() {
            self.connection = Some(self.discover()?)
        }
        let start = Instant::now();
        for _ in 0..1024 {
            let remaining = wait.saturating_sub(start.elapsed());
            let conn = self.connection.as_mut().ok_or(Unavailable)?;
            let received = conn.receive(remaining)?;
            let Some(frame) = received else {
                if start.elapsed() >= wait {
                    break;
                }
                continue;
            };
            let Frame::Binary(bytes) = frame else {
                continue;
            };
            let Some(packet) = Packet::decode(&bytes, conn.service) else {
                continue;
            };
            if conn.apply_pong(&packet) {
                continue;
            }
            let Some(payload) = conn.fragments.assemble(&packet) else {
                continue;
            };
            let received = Instant::now();
            let delivery = self.inbound(&payload, clock());
            let ack = packet.ack(received.elapsed());
            let Some(Offer { message, envelope_time, mentioned, card }) = delivery else {
                self.connection
                    .as_mut()
                    .ok_or(Unavailable)?
                    .socket
                    .send(Frame::Binary(ack))?;
                continue;
            };
            self.last_id = self.last_id.max(saved).checked_add(1).ok_or(Unavailable)?;
            let update = Update {
                id: self.last_id,
                message: Some(message),
            };
            self.pending = Some(Pending {
                update: update.clone(),
                envelope_time,
                mentioned,
                card,
                ack,
            });
            return Ok(vec![update]);
        }
        Ok(vec![])
    }

    /// Use the host's durable delivery UUID when one is available.
    /// This never replays a POST, including after rate limiting or token expiry.
    pub fn send_with_uuid(&mut self, thread: &str, text: &str, uuid: &str) -> Sent {
        self.send_content(thread,text,uuid,false)
    }

    fn send_content(&mut self, thread: &str, text: &str, uuid: &str, interactive: bool) -> Sent {
        self.detail = None;
        let (room, root) = thread
            .split_once('/')
            .map_or((thread, None), |(a, b)| (a, Some(b)));
        if !identifier(room)
            || root.is_some_and(|s| !identifier(s))
            || text.trim().is_empty()
            || text.len() > 20_000
            || !identifier(uuid)
            || uuid.len() > 50
        {
            return Sent::Refused;
        }
        let auth = match self.post(
            "/open-apis/auth/v3/tenant_access_token/internal",
            "",
            json!({"app_id":self.app,"app_secret":self.secret}),
        ) {
            Ok(r) => r,
            Err(_) => return Sent::NotSent,
        };
        if auth.status != 200 || auth.json["code"] != 0 {
            self.detail = throttle(&auth).or_else(|| auth.detail());
            return Sent::NotSent;
        }
        let Some(token) = auth.json["tenant_access_token"].as_str().filter(|s| {
            !s.is_empty() && s.len() <= 4096 && s.bytes().all(|b| b.is_ascii_graphic())
        }) else {
            return Sent::NotSent;
        };
        let mut body = if interactive {
            json!({"msg_type":"interactive","uuid":uuid,"content":text})
        } else {
            json!({"msg_type":"text","uuid":uuid,"content":json!({"text":text}).to_string()})
        };
        let path = if let Some(id) = root {
            body["reply_in_thread"] = true.into();
            format!("/open-apis/im/v1/messages/{id}/reply")
        } else {
            body["receive_id"] = room.into();
            "/open-apis/im/v1/messages?receive_id_type=chat_id".into()
        };
        let r = match self.post(&path, &format!("Bearer {token}"), body) {
            Ok(r) => r,
            Err(Failure::Unknown) => return Sent::Unknown,
            Err(Failure::NotSent) => return Sent::NotSent,
        };
        if let Some(detail) = throttle(&r) {
            self.detail = Some(detail);
            return Sent::NotSent;
        }
        if (400..500).contains(&r.status) {
            self.detail = r.detail();
            return Sent::Refused;
        }
        if r.status != 200 {
            return Sent::Unknown;
        }
        match r.json["code"].as_u64() {
            Some(0) => {
                let data = &r.json["data"];
                if data.get("chat_id").is_some_and(|v| v != room) {
                    return Sent::Unknown;
                }
                match data["message_id"].as_str() {
                    Some(id)
                        if identifier(id) && !id.contains(token) && !id.contains(&self.secret) =>
                    {
                        Sent::Accepted(id.into())
                    }
                    _ => Sent::Unknown,
                }
            }
            Some(code) => {
                let reason = match code {
                    230027 => "230027",
                    99991663 => "99991663",
                    99991672 => "99991672",
                    99991679 => "99991679",
                    _ => "lark_error",
                };
                self.detail = Some(SendDetail::ProviderCode(reason));
                Sent::Refused
            }
            None => Sent::Unknown,
        }
    }
}

impl Provider for Lark {
    fn origin(&self) -> &'static str {
        "lark"
    }
    fn account(&self) -> &str {
        &self.app
    }
    fn installation(&self) -> &str {
        &self.app
    }
    fn lark_mention(&self, id: i64) -> bool {
        self.pending.as_ref().is_some_and(|p| p.update.id == id && p.mentioned)
    }
    fn lark_card(&self, id: i64) -> Option<&CardAction> {
        self.pending.as_ref().filter(|p| p.update.id == id)?.card.as_ref()
    }
    fn lark_send_card(&mut self, thread: &str, card: &Value, uuid: &str) -> Sent {
        if !card.is_object() {
            return Sent::Refused;
        }
        self.send_content(thread,&card.to_string(),uuid,true)
    }
    fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        self.drive(after, wait, rest::unix_time)
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        // A fresh per-attempt key, never a hash of the message or credential.
        let random = RandomState::new();
        let a = random.hash_one(0u8);
        let b = random.hash_one(1u8);
        let uuid = format!(
            "{:08x}-{:04x}-4{:03x}-{:04x}-{:012x}",
            a >> 32,
            (a >> 16) & 0xffff,
            a & 0xfff,
            ((b >> 48) & 0x3fff) | 0x8000,
            b & 0xffffffffffff
        );
        self.send_with_uuid(thread, text, &uuid)
    }
}
