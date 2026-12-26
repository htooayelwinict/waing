//! Repository events and issue comments for one GitHub App installation.
//! Use an installation token scoped to this repository. The same event key
//! identifies an opening or comment over REST and a signed webhook.
use crate::rest::{self, SendDetail};
use crate::{Failure, Inbound, Origin, PollError, Provider, Sender, Sent, Update, signature};
use serde_json::{Value, json};
use std::time::Duration;

const HOST: &str = "api.github.com";
pub const OFFICIAL: Origin = Origin::Provider(HOST);
const PAGE: usize = 100;

pub struct GitHub {
    origin: Origin,
    auth: String,
    repo: String,
    repo_id: u64,
    account: String,
    actors: Vec<u64>,
    etag: Option<String>,
    pending: Vec<Update>,
    detail: Option<SendDetail>,
    open_filter:Option<Box<dyn Fn(u64)->bool + Send + Sync>>,
    review_threads: bool,
    send_guard: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

fn positive(v: &Value) -> Option<u64> {
    v.as_u64().filter(|&n| n != 0)
}

impl GitHub {
    /// Bind both the repository path and its immutable numeric ID. The actor
    /// list contains the numeric GitHub user IDs permitted to trigger work.
    pub fn new(
        token: &str,
        origin: Origin,
        repo: &str,
        repo_id: u64,
        actors: &[u64],
    ) -> Option<Self> {
        let (owner, name) = repo.split_once('/')?;
        if !rest::allowed(&origin, HOST)
            || token.is_empty()
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || repo_id == 0
            || [owner, name].iter().any(|s| {
                matches!(*s, "" | "." | "..")
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        {
            return None;
        }
        Some(Self {
            origin,
            auth: format!("Bearer {token}"),
            repo: repo.into(),
            repo_id,
            account: repo_id.to_string(),
            actors: actors.into(),
            etag: None,
            pending: Vec::new(),
            detail: None,
            open_filter:None,
            review_threads:false,
            send_guard: None,
        })
    }

    pub fn with_open_filter(mut self,allow:impl Fn(u64)->bool + Send + Sync + 'static)->Self {
        self.pending.clear();
        self.etag=None;
        self.open_filter=Some(Box::new(allow));
        self
    }

    /// Keep review discussions separate from the issue conversation.
    /// Install before polling so the persisted route survives process restart.
    pub fn with_review_threads(mut self)->Self {
        self.review_threads=true;
        self
    }

    /// Owner-managed replies may outlive a repository name or a local watch.
    /// Check the immutable repository ID and then the watch before each write.
    pub fn with_send_scope(mut self, active: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.send_guard = Some(Box::new(active));
        self
    }

    fn check_send_scope(&mut self) -> Result<(), Sent> {
        let Some(active) = &self.send_guard else { return Ok(()); };
        let response = rest::request(
            &self.origin,
            &format!("/repos/{}", self.repo),
            &self.auth,
            None,
            None,
            Duration::from_secs(30),
        ).map_err(|_| Sent::NotSent)?;
        self.detail = response.detail();
        match self.detail {
            Some(SendDetail::RateLimited(_)) => return Err(Sent::NotSent),
            Some(_) => return Err(Sent::Refused),
            None if response.status != 200 => return Err(Sent::NotSent),
            None => {}
        }
        let id = positive(&response.json["id"]).ok_or(Sent::NotSent)?;
        let name = response.json["full_name"].as_str().filter(|s| !s.is_empty()).ok_or(Sent::NotSent)?;
        if id != self.repo_id || name != self.repo {
            return Err(Sent::Refused);
        }
        if !active() {
            return Err(Sent::NotSent);
        }
        Ok(())
    }

    pub fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }

    // The text-bearing actions below have both a stable object
    // key and a creation time authenticated by the webhook signature.
    fn message(&self, actor: &Value, payload: &Value) -> Option<Inbound> {
        let sender = positive(&actor["id"])?;
        if !self.actors.contains(&sender) || actor["type"] == "Bot" {
            return None;
        }
        let review;
        let mut timestamp="created_at";
        let mut root=None;
        let (object, number, event, text) = match payload["action"].as_str()? {
            "created" if payload.get("pull_request").is_some() => {
                let c=&payload["comment"];
                if self.review_threads {
                    let id=positive(&c["id"])?;
                    root=Some(match c.get("in_reply_to_id"){
                        Some(parent)=>positive(parent).filter(|parent|*parent!=id)?,
                        None=>id,
                    });
                }
                let path=c["path"].as_str()?;
                if path.len()>1024 || path.contains(['\\',':']) || path.chars().any(char::is_control)
                    || path.split('/').any(|s|matches!(s,""|"."|"..")) {return None;}
                let side=match c["side"].as_str()? {"LEFT"=>"LEFT","RIGHT"=>"RIGHT",_=>return None};
                let line=positive(&c["line"])?;
                let body=c["body"].as_str()?.trim();
                if body.is_empty() {return None;}
                review=format!("{path}:{line} ({side})\n{body}");
                (c,positive(&payload["pull_request"]["number"])?,format!("review:{}",positive(&c["id"])?),review.as_str())
            }
            "submitted" if self.review_threads=>{
                let item=&payload["review"];
                let state=item["state"].as_str()?.to_ascii_lowercase();
                if !matches!(state.as_str(),"approved"|"changes_requested"|"commented"){return None;}
                let body=match &item["body"]{
                    Value::Null=>"",
                    Value::String(s)=>s.trim(),
                    _=>return None,
                };
                if body.is_empty() && state=="commented" {return None;}
                review=if body.is_empty(){state}else{format!("{state}\n{body}")};
                timestamp="submitted_at";
                (item,positive(&payload["pull_request"]["number"])?,
                    format!("pr-review:{}",positive(&item["id"])?),review.as_str())
            }
            "created" => {
                let comment = &payload["comment"];
                (
                    comment,
                    positive(&payload["issue"]["number"])?,
                    format!("comment:{}", positive(&comment["id"])?),
                    comment["body"].as_str()?,
                )
            }
            "opened" => {
                let (kind, item) = if let Some(pr) = payload.get("pull_request") {
                    if self.open_filter.as_ref().is_some_and(|allow|!allow(sender)) {return None;}
                    ("pr", pr)
                } else {
                    ("issue", &payload["issue"])
                };
                (
                    item,
                    positive(&item["number"])?,
                    format!("{kind}:{}:opened", positive(&item["id"])?),
                    item["title"].as_str()?,
                )
            }
            _ => return None,
        };
        if positive(&object["user"]["id"])? != sender
            || object["user"]["type"] != "User"
            || text.trim().is_empty()
        {
            return None;
        }
        Some(Inbound {
            event,
            thread: match root {
                None=>format!("{}#{number}", self.repo),
                Some(id)=>format!("{}#{number}/review/{id}",self.repo),
            },
            sender: Some(Sender {
                id: sender.to_string(),
                bot: false,
            }),
            direct: false,
            text: text.into(),
            sent_at: rest::timestamp(object[timestamp].as_str()?)?,
        })
    }

    /// Authenticate the exact bytes and X-Hub-Signature-256 value before
    /// parsing. GitHub sends no signed delivery timestamp, so use the signed
    /// object's creation time. The host must deduplicate by Inbound.event.
    pub fn webhook(
        &self,
        secret: &[u8],
        body: &[u8],
        signature: &str,
        now: i64,
    ) -> Option<Inbound> {
        if !signature::verify_hex(secret, body, signature.strip_prefix("sha256=")?) {
            return None;
        }
        let json: Value = serde_json::from_slice(body).ok()?;
        let repo = &json["repository"];
        if positive(&repo["id"])? != self.repo_id || repo["full_name"] != self.repo {
            return None;
        }
        let msg = self.message(&json["sender"], &json)?;
        signature::fresh(now, msg.sent_at).then_some(msg)
    }

    fn parse_event(&self, item: &Value) -> Option<Update> {
        if positive(&item["repo"]["id"])? != self.repo_id
            || item["repo"]["name"] != self.repo
            || !matches!(
                item["type"].as_str()?,
                "IssueCommentEvent" | "PullRequestEvent" | "IssuesEvent" | "PullRequestReviewCommentEvent" | "PullRequestReviewEvent"
            )
        {
            return None;
        }
        let id = item["id"]
            .as_str()?
            .parse::<i64>()
            .ok()
            .filter(|&id| id > 0)?;
        Some(Update {
            id,
            message: Some(self.message(&item["actor"], &item["payload"])?),
        })
    }
    pub fn poll_at(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        now: i64,
    ) -> Result<Vec<Update>, PollError> {
        let cursor = after.unwrap_or(0);
        let eligible = |u: &Update| {
            u.id > cursor
                && u.message
                    .as_ref()
                    .is_some_and(|m| signature::fresh(now, m.sent_at))
        };
        self.pending.retain(eligible);
        if !self.pending.is_empty() {
            return Ok(self.pending.clone());
        }
        // The repository Events timeline is newest first, up to 300 events.
        // Never install a validator for a partially fetched timeline.
        let mut offered = Vec::new();
        let mut next_etag = None;
        let base = format!("/repos/{}/events?per_page={PAGE}", self.repo);
        for page in 1..=3 {
            let (path, etag) = if page == 1 {
                (base.clone(), self.etag.as_deref())
            } else {
                (format!("{base}&page={page}"), None)
            };
            let response = rest::request(
                &self.origin,
                &path,
                &self.auth,
                etag,
                None,
                wait.max(Duration::from_secs(10)),
            )
            .map_err(|_| PollError::Unavailable)?;
            if response.status == 304 && etag.is_some() {
                return Ok(Vec::new());
            }
            if let Some(error) = response.poll_error() {
                return Err(error);
            }
            let items = response
                .json
                .as_array()
                .filter(|a| a.len() <= PAGE)
                .ok_or(PollError::Unavailable)?;
            if page == 1 {
                next_etag = response.etag;
            }
            offered.extend(
                items
                    .iter()
                    .filter_map(|e| self.parse_event(e))
                    .filter(eligible),
            );
            if items.len() < PAGE
                || items.iter().any(|e| {
                    e["id"]
                        .as_str()
                        .and_then(|s| s.parse::<i64>().ok())
                        .is_some_and(|id| id > 0 && id <= cursor)
                })
            {
                break;
            }
        }
        offered.sort_unstable_by_key(|u| u.id);
        offered.dedup_by_key(|u| u.id);
        self.etag = next_etag;
        self.pending = offered;
        Ok(self.pending.clone())
    }
}

impl Provider for GitHub {
    fn origin(&self) -> &'static str {
        "github"
    }
    fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }
    fn account(&self) -> &str {
        &self.account
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        self.poll_at(after, wait, rest::unix_time())
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        self.detail = None;
        let Some((repo, number)) = thread.split_once('#') else {
            return Sent::Refused;
        };
        let (number,review)=match number.split_once("/review/") {
            Some((number,root)) if self.review_threads=>{
                let Some(id)=root.parse::<u64>().ok().filter(|id|*id>0 && id.to_string()==root)
                    else{return Sent::Refused};
                if number.parse::<u64>().ok().is_none_or(|n|n.to_string()!=number){return Sent::Refused;}
                (number,Some(id))
            }
            _=>(number,None),
        };
        let Ok(number) = number.parse::<u64>() else {
            return Sent::Refused;
        };
        if repo != self.repo || number == 0 || text.trim().is_empty() {
            return Sent::Refused;
        }
        if let Err(result) = self.check_send_scope() {
            return result;
        }
        let path=match review {
            Some(id)=>format!("/repos/{repo}/pulls/{number}/comments/{id}/replies"),
            None=>format!("/repos/{repo}/issues/{number}/comments"),
        };
        let response = match rest::request(
            &self.origin,
            &path,
            &self.auth,
            None,
            Some(&json!({"body":text})),
            Duration::from_secs(30),
        ) {
            Err(Failure::NotSent) => return Sent::NotSent,
            Err(Failure::Unknown) => return Sent::Unknown,
            Ok(r) => r,
        };
        self.detail = response.detail();
        match self.detail {
            Some(SendDetail::RateLimited(_)) => Sent::NotSent,
            Some(_) => Sent::Refused,
            None if review.is_some() && positive(&response.json["in_reply_to_id"])!=review=>Sent::Unknown,
            None if response.status == 201 => positive(&response.json["id"])
                .map_or(Sent::Unknown, |id| Sent::Accepted(id.to_string())),
            None => Sent::Unknown,
        }
    }
}
