//! Direct Slack actions. The host selects the admitted message and supplies
//! live authorization. Only a separate grant for the asker can search.
use super::{Failure, HTTP_TIMEOUT, PollError, SendDetail, Sent, Slack, id, rest, seconds, setup, throttle};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};

/// Borrowed from the host's authenticated installation. Never read from a message.
pub struct SearchGrant<'a> {
    app: &'a str,
    team: &'a str,
    actor: &'a str,
    token: &'a str,
}

impl<'a> SearchGrant<'a> {
    pub fn new(app: &'a str, team: &'a str, actor: &'a str, user_token: &'a str) -> Option<Self> {
        if !id(app, "A") || !id(team, "T") || !id(actor, "UW")
            || !user_token.starts_with("xoxp-") || !(6..=8192).contains(&user_token.len())
            || !user_token.bytes().all(|b| b.is_ascii_graphic())
        {
            return None;
        }
        Some(Self { app, team, actor, token:user_token })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchHit {
    pub channel: String,
    pub ts: String,
    pub root: String,
    pub author: String,
    pub text: String,
}

fn check(allowed: &impl Fn() -> bool) -> Result<(), PollError> {
    allowed().then_some(()).ok_or(PollError::Unauthorized)
}

fn position(ts: &str) -> Option<(i64, u32)> {
    Some((seconds(ts)?, ts.split_once('.')?.1.parse().ok()?))
}

impl Slack {
    fn read_action(&self, path: &str, auth: &str, allowed: &impl Fn() -> bool) -> Result<Value, PollError> {
        check(allowed)?;
        let response = rest::request(&self.origin, path, auth, None, None, HTTP_TIMEOUT)
            .map_err(|_| PollError::Unavailable)?;
        if let Some(t) = throttle(&response) { return Err(PollError::RateLimited(t)); }
        if let Some(error) = response.poll_error() { return Err(error); }
        if response.json["ok"] != true {
            return Err(match response.json["error"].as_str() {
                Some("invalid_auth" | "not_authed" | "account_inactive" | "token_revoked"
                    | "token_expired" | "missing_scope" | "not_allowed_token_type") => PollError::Unauthorized,
                _ => PollError::Unavailable,
            });
        }
        Ok(response.json)
    }

    // A cached socket verification alone cannot authorize an out-of-band action.
    fn installation_for_action(&self, allowed: &impl Fn() -> bool) -> Result<(), PollError> {
        check(allowed)?;
        let identity = setup(&self.origin, "/api/auth.test", &self.bot_auth)?;
        if identity["team_id"] != self.team || identity["user_id"] != self.bot {
            return Err(PollError::Unauthorized);
        }
        if let Some(app) = identity.get("app_id") {
            return (app == &self.app).then_some(()).ok_or(PollError::Unauthorized);
        }
        let bot_id = identity["bot_id"].as_str().filter(|v| id(v,"B"))
            .ok_or(PollError::Unauthorized)?;
        let info = self.read_action(&format!("/api/bots.info?bot={bot_id}"), &self.bot_auth, allowed)?;
        let bot = &info["bot"];
        if bot["id"] != bot_id || bot["app_id"] != self.app || bot["user_id"] != self.bot
            || bot.get("team_id").is_some_and(|team| team != &self.team) || bot["deleted"] == true
        {
            return Err(PollError::Unauthorized);
        }
        Ok(())
    }

    fn message_target<'a>(&self, thread: &'a str, ts: &str) -> Option<&'a str> {
        let mut parts = thread.split(':');
        let (team, channel, root, bot) = (parts.next()?,parts.next()?,parts.next()?,parts.next()?);
        let at = position(ts)?;
        if parts.next().is_some() || team != self.team || bot != self.bot || !id(channel,"CDG") {
            return None;
        }
        if !(channel.starts_with('D') && root == channel) && position(root)? > at {
            return None;
        }
        Some(channel)
    }

    /// The host binds ts to the exact admitted event, including for an unthreaded DM.
    /// Slack acknowledges the target; a reaction creates no new message timestamp.
    pub fn react(
        &mut self, thread: &str, ts: &str, emoji: &str, remove: bool, allowed: impl Fn() -> bool,
    ) -> Sent {
        self.detail = None;
        let Some(channel) = self.message_target(thread, ts) else { return Sent::Refused; };
        if !(1..=100).contains(&emoji.len())
            || !emoji.bytes().all(|c| c.is_ascii_alphanumeric() || b"_+-".contains(&c))
        {
            return Sent::Refused;
        }
        let path = if remove { "/api/reactions.remove" } else { "/api/reactions.add" };
        let body = json!({"channel":channel,"timestamp":ts,"name":emoji});
        self.message_change(channel,ts,path,body,allowed)
    }

    /// Pin only the specific admitted message, never the whole thread.
    pub fn pin(&mut self,thread:&str,ts:&str,remove:bool,allowed:impl Fn()->bool)->Sent{
        self.detail=None;
        let Some(channel)=self.message_target(thread,ts) else{return Sent::Refused;};
        let path=if remove {"/api/pins.remove"} else {"/api/pins.add"};
        self.message_change(channel,ts,path,json!({"channel":channel,"timestamp":ts}),allowed)
    }

    pub fn schedule(&mut self,thread:&str,ts:&str,text:&str,at:i64,allowed:impl Fn()->bool)->Sent{
        self.detail=None;
        let Some(channel)=self.message_target(thread,ts) else{return Sent::Refused;};
        let now=rest::unix_time();
        if at<=now || at>now+120*86400 || text.trim().is_empty() || text.chars().count()>40000 {
            return Sent::Refused;
        }
        let mut body=json!({"channel":channel,"text":text,"post_at":at});
        if let Some(root)=thread.split(':').nth(2).filter(|r|*r!=channel){
            body["thread_ts"]=json!(root);
        }
        self.message_change(channel,ts,"/api/chat.scheduleMessage",body,allowed)
    }

    pub fn cancel_scheduled(&mut self,thread:&str,ts:&str,scheduled:&str,allowed:impl Fn()->bool)->Sent{
        self.detail=None;
        let Some(channel)=self.message_target(thread,ts) else{return Sent::Refused;};
        if !id(scheduled,"Q"){return Sent::Refused;}
        self.message_change(channel,ts,"/api/chat.deleteScheduledMessage",
            json!({"channel":channel,"scheduled_message_id":scheduled}),allowed)
    }

    fn message_change(&mut self,channel:&str,ts:&str,path:&str,body:Value,allowed:impl Fn()->bool)->Sent{
        if let Err(err) = self.installation_for_action(&allowed) {
            match err {
                PollError::Unauthorized => return Sent::Refused,
                PollError::RateLimited(t) => self.detail = Some(SendDetail::RateLimited(t)),
                _ => {}
            }
            return Sent::NotSent;
        }
        if !allowed() { return Sent::Refused; }
        let response = match rest::request(&self.origin, path, &self.bot_auth, None, Some(&body), HTTP_TIMEOUT) {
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
        if response.status != 200 { return Sent::Unknown; }
        if response.json["ok"] == true {
            return match path {
                "/api/chat.scheduleMessage" => {
                    if response.json["channel"]!=channel || response.json["post_at"]!=body["post_at"]{
                        return Sent::Unknown;
                    }
                    response.json["scheduled_message_id"].as_str().filter(|s|id(s,"Q"))
                        .map_or(Sent::Unknown,|s|Sent::Accepted(s.to_owned()))
                }
                "/api/chat.deleteScheduledMessage"=>Sent::Accepted(body["scheduled_message_id"].as_str().unwrap().to_owned()),
                _=>Sent::Accepted(format!("{channel}:{ts}")),
            };
        }
        if response.json["ok"] == false && let Some(reason) = [
            "invalid_auth", "not_authed", "token_revoked", "token_expired", "account_inactive",
            "missing_scope", "not_in_channel", "channel_not_found", "is_archived", "restricted_action",
            "invalid_arguments", "already_reacted", "no_reaction", "invalid_name", "message_not_found",
            "too_many_reactions", "too_many_emoji", "not_reactable", "already_pinned", "no_pin",
            "invalid_time", "time_in_past", "time_too_far", "invalid_scheduled_message_id",
        ].into_iter().find(|code| response.json["error"] == *code) {
            self.detail = Some(SendDetail::ProviderCode(reason));
            return Sent::Refused;
        }
        Sent::Unknown
    }

    /// As in Orca's bot-automation-eval-slack-search, the asking person sees
    /// only their own public-channel memberships. Exclude shared workspaces.
    pub fn search(
        &mut self, actor: &str, query: &str, limit: usize, grant: Option<&SearchGrant<'_>>,
        allowed: impl Fn() -> bool,
    ) -> Result<Vec<SearchHit>, PollError> {
        let grant = grant.filter(|g| g.app == self.app && g.team == self.team && g.actor == actor
            && actor != self.bot && self.allowed.iter().any(|a| a == actor))
            .ok_or(PollError::Unauthorized)?;
        let query = query.trim();
        if !(1..=200).contains(&query.encode_utf16().count()) || query.chars().any(char::is_control)
            || !(1..=100).contains(&limit) {
            return Err(PollError::Conflict);
        }
        self.installation_for_action(&allowed)?;
        check(&allowed)?;
        let auth = format!("Bearer {}", grant.token);
        let user = setup(&self.origin, "/api/auth.test", &auth)?;
        if user["team_id"] != self.team || user["user_id"] != actor
            || user.get("bot_id").is_some() || user.get("app_id").is_some_and(|v| v != &self.app)
        {
            return Err(PollError::Unauthorized);
        }
        let count = limit.min(20);
        let path = format!("/api/search.messages?query={}&count={count}", rest::encode(query));
        let response = self.read_action(&path, &auth, &allowed)?;
        let hits = response["messages"]["matches"].as_array().ok_or(PollError::Unavailable)?;
        let mut channels = HashMap::new();
        let mut seen = HashSet::new();
        let mut result = Vec::new();
        for item in hits.iter().take(count) {
            let Some(hit) = search_hit(item, &self.team, query) else { continue; };
            if !seen.insert((hit.channel.clone(),hit.ts.clone())) { continue; }
            let public = match channels.get(&hit.channel) {
                Some(known) => *known,
                None => {
                    let path = format!("/api/conversations.info?channel={}", hit.channel);
                    let data = self.read_action(&path, &auth, &allowed)?;
                    let public = public_member(&data["channel"], &self.team, &hit.channel);
                    channels.insert(hit.channel.clone(), public);
                    public
                }
            };
            if public { result.push(hit); }
        }
        check(&allowed)?;
        Ok(result)
    }
}

fn local(value: &Value, team: &str) -> bool {
    ["team", "team_id", "context_team_id", "user_team", "source_team"].iter()
        .all(|k| value.get(*k).is_none_or(|v| v == team))
        && ["is_private","is_ext_shared","is_shared","is_org_shared","is_pending_ext_shared",
            "is_im","is_mpim","is_group"].iter().all(|k| value.get(*k).is_none_or(|v| v == false))
}

fn public_member(channel: &Value, team: &str, id: &str) -> bool {
    local(channel, team) && channel["id"] == id && channel["is_channel"] == true
        && channel["is_member"] == true && channel["is_private"] == false
        && channel["is_ext_shared"] == false && channel["is_shared"] == false
}

fn search_hit(hit: &Value, team: &str, query: &str) -> Option<SearchHit> {
    let channel = &hit["channel"];
    if !local(hit, team) || !local(channel, team) || hit["hidden"] == true { return None; }
    let channel = channel["id"].as_str().filter(|v| id(v, "C"))?;
    let author = hit["user"].as_str().filter(|v| id(v,"UW"))?;
    let ts = hit["ts"].as_str()?;
    let root = match hit.get("thread_ts") { None => ts, Some(v) => v.as_str()? };
    if position(root)? > position(ts)? { return None; }
    let raw = hit["text"].as_str().filter(|s| s.len() <= 160_000)?;
    let lower = raw.to_ascii_lowercase();
    if ["xoxb-","xoxp-","xapp-","bearer ","token=","password=","secret="]
        .iter().any(|s| lower.contains(s)) { return None; }
    Some(SearchHit { channel:channel.into(), ts:ts.into(), root:root.into(),
        author:author.into(), text:excerpt(raw, &lower, query) })
}

// Bound the excerpt around the earliest searched word without splitting a code point.
fn excerpt(text: &str, lower: &str, query: &str) -> String {
    const MAX: usize = 1500;
    let length = text.chars().count();
    if length <= MAX { return text.to_owned(); }
    let first = query.split_whitespace().filter(|w| !w.starts_with('-') && !w.contains(':'))
        .map(|w| w.trim_matches(['"', '*']).to_ascii_lowercase()).filter(|w| !w.is_empty())
        .filter_map(|w| lower.find(&w)).min().unwrap_or(0);
    let start = text[..first].chars().count().saturating_sub(MAX / 3).min(length - MAX);
    let mut out = String::new();
    if start > 0 { out.push('…'); }
    out.extend(text.chars().skip(start).take(MAX));
    if start + MAX < length { out.push('…'); }
    out
}
