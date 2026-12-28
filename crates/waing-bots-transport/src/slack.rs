//! Direct Slack Socket Mode. One app installation, one in-flight envelope.
//! The host should poll again with the saved offset as soon as it persists
//! the event. Slack can redeliver before then with a different envelope ID.
//! Slack signs HTTP Events API requests, not Socket Mode frames. The checked
//! connection, app, team and human sender bind the message to this installation.
use crate::rest::{self, Response, SendDetail};
use crate::signature::fresh;
use crate::ws::{Frame, Socket};
use crate::{Failure, Inbound, Origin, PollError, Provider, Sender, Sent, Update};
use serde_json::{Value, json};
use std::time::{Duration, Instant};

mod actions;
mod files;
pub use actions::{SearchGrant, SearchHit};
pub use files::FileMetadata;

#[cfg(test)]
mod tests;

const API: &str = "slack.com";
pub const OFFICIAL: Origin = Origin::Provider(API);
const SOCKETS: &[&str] = &[
    "wss-primary.slack.com",
    "wss-backup.slack.com",
    "wss.slack.com",
];
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);

struct Pending {
    envelope: String,
    event_time: i64,
    update: Update,
    files: Vec<FileMetadata>,
}

pub struct Slack {
    origin: Origin,
    app_auth: String,
    bot_auth: String,
    app: String,
    team: String,
    bot: String,
    account: String,
    allowed: Vec<String>,
    verified: bool,
    socket: Option<Socket>,
    pending: Option<Pending>,
    last_id: i64,
    detail: Option<SendDetail>,
}

fn id(s: &str, prefixes: &str) -> bool {
    (2..=64).contains(&s.len())
        && prefixes.as_bytes().contains(&s.as_bytes()[0])
        && s.bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
}
fn seconds(s: &str) -> Option<i64> {
    let (secs, micros) = s.split_once('.')?;
    if !(1..=12).contains(&secs.len())
        || micros.len() != 6
        || !secs
            .bytes()
            .chain(micros.bytes())
            .all(|b| b.is_ascii_digit())
    {
        return None;
    }
    secs.parse().ok()
}

fn throttle(response: &Response) -> Option<Duration> {
    (response.status == 429
        || (response.status == 200
            && response.json["ok"] == false
            && response.json["error"] == "ratelimited"))
        .then(|| response.retry_after.unwrap_or(Duration::from_secs(1)))
}

fn setup(origin: &Origin, path: &str, auth: &str) -> Result<Value, PollError> {
    let r = rest::request(origin, path, auth, None, Some(&json!({})), HTTP_TIMEOUT)
        .map_err(|_| PollError::Unavailable)?;
    if let Some(t) = throttle(&r) {
        return Err(PollError::RateLimited(t));
    }
    if let Some(err) = r.poll_error() {
        return Err(err);
    }
    if r.json["ok"] != true {
        return Err(match r.json["error"].as_str() {
            Some(
                "invalid_auth" | "not_authed" | "token_revoked" | "token_expired"
                | "account_inactive" | "missing_scope",
            ) => PollError::Unauthorized,
            _ => PollError::Unavailable,
        });
    }
    Ok(r.json)
}

impl Slack {
    /// An app-level token for apps.connections.open and a bot token for the
    /// named team's replies. Neither credential is accepted from an event.
    pub fn new(
        app_token: &str,
        bot_token: &str,
        app: &str,
        team: &str,
        bot: &str,
        allowed: &[&str],
        origin: Origin,
    ) -> Option<Self> {
        if !rest::allowed(&origin, API)
            || !id(app, "A")
            || !id(team, "T")
            || !id(bot, "UW")
            || allowed.is_empty()
            || !allowed.iter().all(|s| id(s, "UW"))
            || !app_token.starts_with("xapp-")
            || !bot_token.starts_with("xoxb-")
            || [app_token, bot_token]
                .iter()
                .any(|s| !(6..=8192).contains(&s.len()) || !s.bytes().all(|b| b.is_ascii_graphic()))
        {
            return None;
        }
        Some(Self {
            origin,
            app_auth: format!("Bearer {app_token}"),
            bot_auth: format!("Bearer {bot_token}"),
            app: app.into(),
            team: team.into(),
            bot: bot.into(),
            account: format!("{team}:{bot}"),
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
            verified: false,
            socket: None,
            pending: None,
            last_id: 0,
            detail: None,
        })
    }
    pub fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }

    /// Authenticate the bot and pinned workspace before the host records
    /// a configured account. Socket Mode still checks each event's app id.
    pub fn verify_account(&mut self) -> Result<(), PollError> {
        self.verified=false;
        self.verify_bot()
    }
    fn verify_bot(&mut self) -> Result<(), PollError> {
        if !self.verified {
            let auth = setup(&self.origin, "/api/auth.test", &self.bot_auth)?;
            if auth["team_id"] != self.team || auth["user_id"] != self.bot {
                return Err(PollError::Unauthorized);
            }
            self.verified = true;
        }
        Ok(())
    }

    fn message(&self, payload: &Value, now: i64) -> Option<(i64, Inbound, Vec<FileMetadata>)> {
        let event = &payload["event"];
        let user = event["user"].as_str()?;
        let channel = event["channel"].as_str()?;
        let ts = event["ts"].as_str()?;
        let sent_at = seconds(ts)?;
        let event_time = payload["event_time"].as_i64()?;
        let direct = channel.starts_with('D') && event["channel_type"] == "im";
        let expected = if direct { "message" } else { "app_mention" };
        let text = match event.get("text") {
            None => "",
            Some(value) => value.as_str()?,
        };
        if payload["type"] != "event_callback"
            || payload["team_id"] != self.team
            || payload["api_app_id"] != self.app
            || !fresh(now, event_time)
            || !fresh(now, sent_at)
            || event["type"] != expected
            || !id(channel, "CDG")
            || user == self.bot
            || !self.allowed.iter().any(|u| u == user)
            || ["bot_id", "bot_profile", "app_id"]
                .iter()
                .any(|key| event.get(*key).is_some())
            || event.get("subtype").is_some_and(|v| v != "file_share")
            || event["hidden"] == true
            || event.get("team").is_some_and(|t| t != &self.team)
            || text.len() > 160_000
        {
            return None;
        }
        // An unthreaded DM uses T:D:D:UBOT and stays in the channel.
        // An explicit thread, even in a DM, keeps its timestamp.
        let root = match event.get("thread_ts") {
            Some(v) => {
                let root = v.as_str()?;
                seconds(root)?;
                root
            }
            None if channel.starts_with('D') => channel,
            None => ts,
        };
        let files = files::attached(payload, &self.team, user);
        let text = if text.trim().is_empty() {
            if files.is_empty() { return None; }
            "[Slack file attachment]"
        } else { text };
        Some((
            event_time,
            Inbound {
                event: format!("slack:{}:{channel}:{ts}", self.team),
                thread: format!("{}:{channel}:{root}:{}", self.team, self.bot),
                sender: Some(Sender {
                    id: user.into(),
                    bot: false,
                }),
                direct,
                text: text.into(),
                sent_at,
            },
            files,
        ))
    }

    fn ack(&mut self, envelope: &str) -> Result<(), PollError> {
        let ack = json!({"envelope_id":envelope}).to_string();
        self.socket
            .as_mut()
            .ok_or(PollError::Unavailable)?
            .send(Frame::Text(ack))
    }

    /// Use the host clock for freshness, including cached redeliveries.
    pub fn poll_at(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        now: i64,
    ) -> Result<Vec<Update>, PollError> {
        let result = self.receive(after.unwrap_or(0), wait, now);
        if result.is_err() {
            self.socket = None;
        }
        result
    }
    fn receive(&mut self, after: i64, wait: Duration, now: i64) -> Result<Vec<Update>, PollError> {
        let start = Instant::now();
        if let Some(pending) = self.pending.take() {
            if after < pending.update.id {
                if !fresh(now, pending.event_time)
                    || !pending
                        .update
                        .message
                        .as_ref()
                        .is_some_and(|m| fresh(now, m.sent_at))
                {
                    // Expiry cannot stand in for a durable host acknowledgement.
                    self.socket = None;
                    return Ok(vec![]);
                }
                let update = pending.update.clone();
                self.pending = Some(pending);
                return Ok(vec![update]);
            }
            self.ack(&pending.envelope)?;
        }
        if self.socket.is_none() {
            self.verify_bot()?;
            let open = setup(&self.origin, "/api/apps.connections.open", &self.app_auth)?;
            let url = open["url"].as_str().ok_or(PollError::Unavailable)?;
            self.socket = Some(Socket::connect(url, &self.origin, SOCKETS)?);
        }
        for _ in 0..16 {
            let socket = self.socket.as_mut().ok_or(PollError::Unavailable)?;
            let Some(frame) = socket.read(wait.saturating_sub(start.elapsed()))? else {
                return Ok(vec![]);
            };
            let Frame::Text(text) = frame else {
                return Err(PollError::Unavailable);
            };
            let delivery: Value =
                serde_json::from_str(&text).map_err(|_| PollError::Unavailable)?;
            match delivery["type"].as_str() {
                Some("hello") => continue,
                Some("disconnect") => {
                    self.socket = None;
                    return Ok(vec![]);
                }
                _ => {}
            }
            let envelope = delivery["envelope_id"]
                .as_str()
                .filter(|s| (1..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_graphic()))
                .ok_or(PollError::Unavailable)?;
            let received_at = now.saturating_add(start.elapsed().as_secs() as i64);
            if delivery["type"] == "events_api"
                && let Some((event_time, message, files)) = self.message(&delivery["payload"], received_at)
            {
                self.last_id = self
                    .last_id
                    .max(after)
                    .checked_add(1)
                    .ok_or(PollError::Unavailable)?;
                let update = Update {
                    id: self.last_id,
                    message: Some(message),
                };
                self.pending = Some(Pending {
                    envelope: envelope.into(),
                    event_time,
                    update: update.clone(),
                    files,
                });
                return Ok(vec![update]);
            }
            // No eligible event or host side effect exists for this envelope.
            self.ack(envelope)?;
            return Ok(vec![]);
        }
        Ok(vec![])
    }
}

impl Provider for Slack {
    fn installation(&self) -> &str { &self.app }
    fn slack_files(&self, id: i64) -> &[FileMetadata] { self.message_files(id) }
    fn last_send(&self) -> Option<&SendDetail> { self.detail.as_ref() }
    fn acknowledge(&mut self, id:i64) {
        if self.pending.as_ref().is_some_and(|p|p.update.id==id) {
            if let Some(pending)=self.pending.take() {
                if self.ack(&pending.envelope).is_err() {self.socket=None;}
            }
        }
    }
    fn origin(&self) -> &'static str {
        "slack"
    }
    fn account(&self) -> &str {
        &self.account
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        self.poll_at(after, wait, rest::unix_time())
    }

    fn send(&mut self, thread: &str, text: &str) -> Sent {
        self.detail = None;
        let mut fields = thread.split(':');
        let (Some(team), Some(channel), Some(root), Some(bot), None) = (
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
            fields.next(),
        ) else {
            return Sent::Refused;
        };
        if team != self.team
            || bot != self.bot
            || !id(channel, "CDG")
            || (!(channel.starts_with('D') && root == channel) && seconds(root).is_none())
            || text.trim().is_empty()
            || text.chars().count() > 40000
        {
            return Sent::Refused;
        }
        if let Err(error) = self.verify_bot() {
            if let PollError::RateLimited(t) = error {
                self.detail = Some(SendDetail::RateLimited(t));
            }
            return Sent::NotSent;
        }
        let mut body = json!({"channel":channel,"text":text});
        if root != channel {
            body["thread_ts"] = root.into();
        }
        let response = match rest::request(
            &self.origin,
            "/api/chat.postMessage",
            &self.bot_auth,
            None,
            Some(&body),
            HTTP_TIMEOUT,
        ) {
            Ok(r) => r,
            Err(Failure::NotSent) => return Sent::NotSent,
            Err(Failure::Unknown) => return Sent::Unknown,
        };
        if let Some(t) = throttle(&response) {
            self.detail = Some(SendDetail::RateLimited(t));
            return Sent::NotSent;
        }
        if matches!(response.status, 400 | 401 | 403 | 404 | 413 | 422) {
            self.detail = response.detail();
            return Sent::Refused;
        }
        if response.status != 200 {
            return Sent::Unknown;
        }
        let json = response.json;
        if json["ok"] == true
            && json["channel"] == channel
            && let Some(ts) = json["ts"].as_str().filter(|ts| seconds(ts).is_some())
        {
            return Sent::Accepted(format!("{channel}:{ts}"));
        }
        // Slack errors such as internal_error can mean a partial success.
        // Recognize definitive refusals only. Do not echo provider strings.
        if json["ok"] == false
            && let Some(reason) = [
                "invalid_auth",
                "not_authed",
                "account_inactive",
                "token_revoked",
                "token_expired",
                "missing_scope",
                "not_in_channel",
                "channel_not_found",
                "is_archived",
                "no_text",
                "msg_too_long",
                "restricted_action",
                "thread_not_found",
                "invalid_arguments",
            ]
            .into_iter()
            .find(|s| json["error"] == *s)
        {
            self.detail = Some(SendDetail::ProviderCode(reason));
            return Sent::Refused;
        }
        Sent::Unknown
    }
}
