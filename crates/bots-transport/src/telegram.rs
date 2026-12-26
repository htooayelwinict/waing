//! Telegram Bot API over long polling (`getUpdates`), as Orca's poller uses it.
//!
//! Long polling has no per-update signature. Authenticity comes from the connection:
//! HTTPS to `api.telegram.org` with certificate and host checks, opened with the bot
//! token, with no proxy and no redirects. The token is sent nowhere else.
mod addressing;
pub mod setup;
use crate::http::{self, Failure, Origin};
use crate::{Inbound, PollError, Provider, Sender, Sent, Update};
pub use addressing::GroupAddress;
use serde_json::{Value, json};
use std::collections::{HashMap, VecDeque};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const OFFICIAL: Origin = Origin::Provider("api.telegram.org");
/// Telegram's limit for one message.
pub const MAX_TEXT: usize = 4096;

pub struct Telegram {
    origin: Origin,
    token: String,
    bot: String,
    topics: Box<PrivateTopics>,
    groups: HashMap<i64, GroupAddress>,
}

/// The host scopes claims to the installation. No text or token is retained.
pub enum TopicClaim {
    Fresh,
    Replay(Option<i64>),
}

pub trait TopicClaims: Send + Sync {
    fn claim(
        &self,
        chat: i64,
        message: i64,
        inferred: Option<i64>,
        now_ms: i64,
    ) -> Result<TopicClaim, PollError>;
}

// Orca telegram-router.ts and telegram-state-codec.ts. One poller owns one
// bot account. The host remains the durable owner of admission and replies.
#[derive(Default)]
struct PrivateTopics {
    claims: Option<Box<dyn TopicClaims>>,
    recent: HashMap<i64, (i64, i64)>,
    // Key by chat/message, since a redelivery can have a new update id.
    routed: HashMap<(i64, i64), Option<i64>>,
    order: VecDeque<(i64, (i64, i64))>,
}

impl PrivateTopics {
    fn expire(&mut self, now: i64) {
        self.recent
            .retain(|_, (_, at)| (0..=10_000).contains(&now.saturating_sub(*at)));
        while self
            .order
            .front()
            .is_some_and(|(at, _)| now.saturating_sub(*at) > 7 * 86_400_000)
        {
            self.evict();
        }
    }

    fn evict(&mut self) {
        if let Some((_, key)) = self.order.pop_front() {
            self.routed.remove(&key);
        }
    }

    fn route(&mut self, m: &Value, now: i64) -> Result<Option<i64>, PollError> {
        let (Some(chat), Some(id), Some(date)) = (
            m["chat"]["id"].as_i64(),
            m["message_id"].as_i64(),
            m["date"].as_i64(),
        ) else {
            return Ok(None);
        };
        if m["from"]["id"].as_i64() != Some(chat)
            || m["from"]["is_bot"] != false
            || (now / 1000).saturating_sub(date) > 86_400
        {
            return Ok(None);
        }
        let key = (chat, id);
        let thread = m["message_thread_id"].as_i64().filter(|n| *n > 0);
        let created = m["forum_topic_created"].is_object();
        let explicit = m["is_topic_message"] == true && thread.is_some();
        let inferred = if created || explicit {
            None
        } else {
            self.recent.get(&chat).map(|(topic, _)| *topic)
        };
        // Claim before changing the hint. A replay never opens or consumes
        // a topic, even if Telegram changes its update number after restart.
        if let Some(store) = &self.claims {
            if let TopicClaim::Replay(saved) = store.claim(chat, id, inferred, now)? {
                return Ok(saved);
            }
        } else {
            // Direct transport consumers have no host database.
            if let Some(saved) = self.routed.get(&key) {
                return Ok(*saved);
            }
            if self.order.len() >= 5000 {
                self.evict();
            }
            self.order.push_back((now, key));
            self.routed.insert(key, inferred);
        }
        if created {
            if let Some(thread) = thread {
                self.recent.insert(chat, (thread, now));
            }
        } else if inferred.is_some() {
            self.recent.remove(&chat);
        }
        Ok(inferred)
    }
}

impl std::fmt::Debug for Telegram {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Telegram")
            .field("bot", &self.bot)
            .finish_non_exhaustive()
    }
}
impl Telegram {
    /// None when the token does not look like `<bot id>:<secret>`.
    pub fn new(token: &str, origin: Origin) -> Option<Self> {
        let (bot, secret) = token.split_once(':')?;
        let valid = (1..=20).contains(&bot.len())
            && bot.bytes().all(|b| b.is_ascii_digit())
            && (20..=128).contains(&secret.len())
            && secret
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        valid.then(|| Self {
            origin,
            token: token.into(),
            bot: bot.into(),
            topics: Box::default(),
            groups: HashMap::new(),
        })
    }
    fn updates(
        &mut self,
        items: &[Value],
        after: Option<i64>,
        now_ms: i64,
    ) -> Result<Vec<Update>, PollError> {
        // Validate the whole batch before consuming any one-shot routing state.
        let mut ordered = items
            .iter()
            .map(|u| {
                u["update_id"]
                    .as_i64()
                    .map(|id| (id, u))
                    .ok_or(PollError::Unavailable)
            })
            .collect::<Result<Vec<_>, _>>()?;
        ordered.sort_by_key(|(id, _)| *id);
        self.groups.clear();
        if ordered
            .windows(2)
            .any(|pair| pair[0].0 == pair[1].0 && pair[0].1 != pair[1].1)
        {
            return Err(PollError::Unavailable);
        }
        let mut name = None;
        self.topics.expire(now_ms);
        let mut updates = Vec::with_capacity(ordered.len());
        for (id, u) in ordered {
            let m = &u["message"];
            let mut inbound = message(u);
            if m["from"]["id"]
                .as_i64()
                .is_some_and(|sender| sender.to_string() == self.bot)
            {
                inbound = None;
            } else if m["chat"]["type"] == "private" && after.is_none_or(|cursor| id > cursor) {
                let inferred = self.topics.route(m, now_ms)?;
                if m["forum_topic_created"].is_object() {
                    inbound = None;
                } else if let (Some(message), Some(topic)) = (&mut inbound, inferred) {
                    message.thread = format!("{}/{topic}", m["chat"]["id"]);
                }
            }
            if matches!(m["chat"]["type"].as_str(), Some("group" | "supergroup"))
                && let Some(msg) = inbound.as_mut()
                && msg.sender.as_ref().is_some_and(|s| !s.bot)
                && after.is_none_or(|cursor| id > cursor)
                && (now_ms / 1000).saturating_sub(msg.sent_at) <= 1800
            {
                if name.is_none() && msg.text.contains('@') {
                    name = Some(self.username()?);
                }
                if let Some(group) = self.address(m, msg, name.as_deref()) {
                    self.groups.insert(id, group);
                }
            }
            updates.push(Update {
                id,
                message: inbound,
            });
        }
        Ok(updates)
    }
    fn call(&self, method: &str, body: &Value, timeout: Duration) -> Result<(u16, Value), Failure> {
        let path = format!("/bot{}/{method}", self.token);
        let response = http::post(&self.origin, &path, &body.to_string(), timeout)?;
        // A body that is not JSON is read as an empty object: the status still counts.
        let value = serde_json::from_slice(&response.body).unwrap_or(Value::Null);
        Ok((response.status, value))
    }
}
fn rate_limited(body: &Value) -> PollError {
    let secs = body["parameters"]["retry_after"].as_u64().unwrap_or(1);
    PollError::RateLimited(Duration::from_secs(secs.clamp(1, 3600)))
}

fn message(update: &Value) -> Option<Inbound> {
    let m = update.get("message")?;
    let chat = m.get("chat")?;
    let chat_id = chat.get("id")?.as_i64()?;
    let id = m.get("message_id")?.as_i64()?;
    let text = m.get("text")?.as_str()?;
    let sender = m.get("from").and_then(|from| {
        Some(Sender {
            id: from.get("id")?.as_i64()?.to_string(),
            bot: from.get("is_bot")?.as_bool()?,
        })
    });
    let direct = chat.get("type")?.as_str()? == "private";
    let thread = match m
        .get("message_thread_id")
        .and_then(Value::as_i64)
        .filter(|_| !direct || m["is_topic_message"] == true)
    {
        Some(topic) => format!("{chat_id}/{topic}"),
        None => chat_id.to_string(),
    };
    Some(Inbound {
        event: format!("{chat_id}:{id}"),
        thread,
        sender,
        direct,
        text: text.into(),
        sent_at: m.get("date")?.as_i64()?,
    })
}
/// The longest prefix of `text` Telegram accepts in one message.
/// Telegram counts the limit in UTF-16 code units.
pub fn split_message(text: &str) -> (&str,&str) {
    let mut units=0;
    for (offset,c) in text.char_indices() {
        units+=c.len_utf16();
        if units>MAX_TEXT {return text.split_at(offset);}
    }
    (text,"")
}
impl Provider for Telegram {
    fn telegram_group(&self, update_id: i64) -> Option<GroupAddress> {
        self.groups.get(&update_id).copied()
    }
    fn bind_topic_claims(&mut self, claims: Box<dyn TopicClaims>) {
        self.topics = Box::new(PrivateTopics {
            claims: Some(claims),
            ..Default::default()
        });
    }
    fn origin(&self) -> &'static str {
        "telegram"
    }
    fn account(&self) -> &str {
        &self.bot
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        let mut body = json!({"timeout": wait.as_secs(), "allowed_updates": ["message"]});
        if let Some(offset) = after.and_then(|id| id.checked_add(1)) {
            body["offset"] = offset.into();
        }
        let (status, value) = self
            .call("getUpdates", &body, wait + Duration::from_secs(15))
            .map_err(|_| PollError::Unavailable)?;
        match status {
            200 if value["ok"] == true => (),
            401 => return Err(PollError::Unauthorized),
            409 => return Err(PollError::Conflict),
            429 => return Err(rate_limited(&value)),
            _ => return Err(PollError::Unavailable),
        }
        let Some(items) = value["result"].as_array() else {
            return Err(PollError::Unavailable);
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| PollError::Unavailable)?;
        self.updates(items, after, now.as_millis() as i64)
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        let (thread, reply) = match thread.split_once('#') {
            Some((chat, root)) => {
                let Ok(root) = root.parse::<i64>() else {
                    return Sent::Refused;
                };
                if root <= 0 || !chat.parse::<i64>().is_ok_and(|n| n < 0) {
                    return Sent::Refused;
                }
                (chat, Some(root))
            }
            None => (thread, None),
        };
        let (chat, topic) = match thread.split_once('/') {
            Some((chat, topic)) => (chat, Some(topic)),
            None => (thread, None),
        };
        let (Ok(chat_id), Ok(topic)) = (
            chat.parse::<i64>(),
            topic.map(str::parse::<i64>).transpose(),
        ) else {
            return Sent::Refused;
        };
        // Only the durable queue can account for a partially sent reply.
        if !split_message(text).1.is_empty() { return Sent::Refused; }
        let mut body = json!({"chat_id": chat_id, "text": text});
        if let Some(topic) = topic {
            body["message_thread_id"] = topic.into();
        }
        if let Some(id) = reply {
            body["reply_parameters"] = json!({"message_id":id,"allow_sending_without_reply":true});
        }
        match self.call("sendMessage", &body, Duration::from_secs(30)) {
            Err(Failure::NotSent) => Sent::NotSent,
            Err(Failure::Unknown) => Sent::Unknown,
            Ok((200, value)) => match value["result"]["message_id"].as_i64() {
                Some(id) if value["ok"] == true => Sent::Accepted(format!("{chat_id}:{id}")),
                _ => Sent::Unknown,
            },
            // Telegram answered without posting: the request was refused or throttled.
            Ok((429 | 401, _)) => Sent::NotSent,
            Ok((400 | 403 | 404, value)) if value["ok"] == false => Sent::Refused,
            Ok(_) => Sent::Unknown,
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    /// A server on loopback that reads one whole request, then closes without a word.
    fn reads_then_hangs_up() -> (u16, std::thread::JoinHandle<String>) {
        use std::io::Read;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let seen = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut got = vec![];
            let mut chunk = [0; 4096];
            loop {
                let text = String::from_utf8_lossy(&got).into_owned();
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length = head
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().to_owned())
                        })
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    if body.len() >= length {
                        return text;
                    }
                }
                let n = socket.read(&mut chunk).unwrap();
                assert!(n > 0, "the request ended early");
                got.extend_from_slice(&chunk[..n]);
            }
        });
        (port, seen)
    }
    /// BX-1: a send the server received in full, whose answer never came, may have
    /// been delivered. It must read Unknown, never NotSent, which would send it again.
    #[test]
    fn a_send_the_server_read_but_never_answered_is_unknown() {
        let (port, seen) = reads_then_hangs_up();
        let mut t = Telegram::new("123:0123456789abcdefghijKLMN", Origin::Loopback(port)).unwrap();
        let got = t.send("42", "hello");
        assert!(seen.join().unwrap().contains("\"text\":\"hello\""));
        assert_eq!(got, Sent::Unknown);
    }
    /// Nothing listening: nothing left this machine, so the reply may be sent later.
    #[test]
    fn a_send_that_never_connected_is_not_sent() {
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let mut t = Telegram::new("123:0123456789abcdefghijKLMN", Origin::Loopback(port)).unwrap();
        assert_eq!(t.send("42", "hello"), Sent::NotSent);
    }
    #[test]
    fn token_shape_is_checked_and_never_printed() {
        assert!(Telegram::new("123:short", OFFICIAL).is_none());
        assert!(Telegram::new("abc:0123456789abcdefghijKLMN", OFFICIAL).is_none());
        let t = Telegram::new("123:0123456789abcdefghijKLMN", OFFICIAL).unwrap();
        assert_eq!(t.account(), "123");
        assert!(!format!("{t:?}").contains("0123456789"));
    }
    #[test]
    fn only_the_official_origin_or_loopback_exist() {
        assert_eq!(OFFICIAL.base(), "https://api.telegram.org");
        assert_eq!(Origin::Loopback(9).base(), "http://127.0.0.1:9");
    }
    /// Telegram counts its limit in UTF-16 code units, so an emoji counts twice.
    #[test]
    fn a_long_answer_splits_without_losing_the_remainder() {
        let long = "😀".repeat(3000);
        let (first, tail) = split_message(&long);
        assert_eq!(first.encode_utf16().count(), MAX_TEXT);
        assert_eq!(format!("{first}{tail}"),long);
        assert_eq!(split_message("short"), ("short",""));
    }
    #[test]
    fn reads_a_private_text_message() {
        let u = json!({"update_id": 7, "message": {"message_id": 3, "date": 100,
            "chat": {"id": 42, "type": "private"}, "from": {"id": 42, "is_bot": false},
            "text": "hi"}});
        assert_eq!(
            message(&u),
            Some(Inbound {
                event: "42:3".into(),
                thread: "42".into(),
                sender: Some(Sender {
                    id: "42".into(),
                    bot: false
                }),
                direct: true,
                text: "hi".into(),
                sent_at: 100,
            })
        );
        assert_eq!(
            message(&json!({"update_id": 8, "edited_message": {}})),
            None
        );
    }
}

#[cfg(test)]
mod private_topics {
    use super::*;

    fn dm(id: i64, person: i64) -> Value {
        json!({"update_id":id, "message":{"message_id":id,"date":100,
            "chat":{"id":person,"type":"private"},"from":{"id":person,"is_bot":false},"text":"hi"}})
    }
    fn created() -> Value {
        let mut u = dm(10, 42);
        let m = &mut u["message"];
        m.as_object_mut().unwrap().remove("text");
        m["forum_topic_created"] = json!({"name":"notes"});
        m["message_thread_id"] = 77.into();
        u
    }
    fn bot() -> Telegram {
        Telegram::new("999:fixture-0123456789abcdef", Origin::Loopback(1)).unwrap()
    }
    fn threads(updates: Vec<Update>) -> Vec<String> {
        updates
            .into_iter()
            .filter_map(|u| u.message.map(|m| m.thread))
            .collect()
    }

    #[test]
    fn android_window_is_inclusive_scoped_and_used_once_even_across_polls() {
        for (elapsed, expected) in [(10_000, "42/77"), (10_001, "42")] {
            let mut tg = bot();
            let first = tg.updates(&[created()], None, 100_000).unwrap();
            assert_eq!(first[0].message, None);
            let batch = [dm(13, 42), dm(11, 43), dm(12, 42)];
            let second = tg.updates(&batch, Some(10), 100_000 + elapsed).unwrap();
            assert_eq!(threads(second), ["43", expected, "42"]);
            let retry = tg.updates(&batch[2..], Some(11), 150_000).unwrap();
            assert_eq!(threads(retry), [expected]);
        }
    }

    #[test]
    fn stale_bot_and_acknowledged_creation_updates_cannot_redirect_a_dm() {
        for kind in ["old", "self", "bot", "offset", "foreign"] {
            let mut u = created();
            match kind {
                "old" => u["message"]["date"] = (-90_000).into(),
                "self" => u["message"]["from"]["id"] = 999.into(),
                "bot" => u["message"]["from"]["is_bot"] = true.into(),
                "foreign" => u["message"]["from"]["id"] = 43.into(),
                _ => {}
            }
            let next = bot()
                .updates(&[u, dm(11, 42)], (kind == "offset").then_some(10), 100_000)
                .unwrap();
            assert_eq!(threads(next), ["42"], "{kind}");
        }
    }

    #[test]
    fn reoffered_messages_cannot_consume_or_rearm_an_android_topic() {
        let mut tg = bot();
        let mut early = dm(9, 42);
        tg.updates(&[early.clone(), created()], None, 100_000)
            .unwrap();
        early["update_id"] = 11.into();
        let second = tg.updates(&[early, dm(12, 42)], Some(10), 101_000).unwrap();
        assert_eq!(threads(second), ["42", "42/77"]);
        let mut repeated = created();
        repeated["update_id"] = 13.into();
        let third = tg
            .updates(&[repeated, dm(14, 42)], Some(12), 102_000)
            .unwrap();
        assert_eq!(threads(third), ["42"]);
        tg.updates(&[], Some(12), 103_000).unwrap();
        let mut replay = dm(12, 42);
        replay["update_id"] = 15.into();
        let retry = tg.updates(&[replay], Some(14), 151_000).unwrap();
        assert_eq!(threads(retry), ["42/77"]);
    }

    #[test]
    fn a_bot_cannot_send_itself_a_private_message_even_with_a_false_bot_flag() {
        let offered = bot().updates(&[dm(11, 999)], None, 100_000).unwrap();
        assert!(threads(offered).is_empty());
    }

    #[test]
    fn android_routes_age_out_and_keep_at_most_the_orca_seen_limit() {
        let mut tg = bot();
        for id in 1..=5001 {
            tg.updates(&[dm(id, 42)], Some(id - 1), 100_000 + id)
                .unwrap();
        }
        assert_eq!(tg.topics.routed.len(), 5000);
        tg.updates(&[], None, 105_001 + 7 * 86_400_000).unwrap();
        assert_eq!(tg.topics.routed.len(), 1);
        tg.updates(&[], None, 105_002 + 7 * 86_400_000).unwrap();
        assert!(tg.topics.routed.is_empty());
    }
}
