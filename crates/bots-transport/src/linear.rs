//! Linear comments and opt-in issue creation and status changes. One OAuth
//! grant, workspace, issue and permitted human author per stream. The direct
//! GraphQL and signed callback paths share comment IDs.
use crate::rest::{self, Response, SendDetail};
use crate::signature::{fresh, verify_hex};
use crate::{Failure, Inbound, Origin, PollError, Provider, Sender, Sent, Update};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::{Duration, Instant};

const HOST: &str = "api.linear.app";
pub const OFFICIAL: Origin = Origin::Provider(HOST);
const PAGE: usize = 50;
const COMMENTS: usize = 500;
const READ: &str = r#"query IssueComments($id: String!, $first: Int, $after: String) {
    viewer { id organization { id } }
    issue(id: $id) {
        id
        team { id }
        project { id }
        comments(first: $first, after: $after) {
            nodes { id body createdAt user { id } }
            pageInfo { hasNextPage endCursor }
        }
    }
}"#;
// Orca issue-activity-raw.ts and issue-context-graphql.ts. Each connection
// has its own next page. An exhausted connection stays out of later requests.
const READ_EVENTS: &str = r#"query IssueEvents($id: String!, $first: Int, $after: String,
    $historyAfter: String, $readComments: Boolean!, $readHistory: Boolean!) {
    viewer { id organization { id } }
    issue(id: $id) {
        id createdAt creator { id } team { id } project { id }
        comments(first: $first, after: $after) @include(if: $readComments) {
            nodes { id body createdAt user { id } }
            pageInfo { hasNextPage endCursor }
        }
        history(first: $first, after: $historyAfter) @include(if: $readHistory) {
            nodes {
                id createdAt actor { id } botActor { id }
                fromState { id } toState { id }
                fromTeam { id } toTeam { id }
                fromProject { id } toProject { id }
            }
            pageInfo { hasNextPage endCursor }
        }
    }
}"#;
const SCOPE: &str = r#"query IssueScope($id: String!) {
    viewer { id organization { id } }
    issue(id: $id) { id team { id } project { id } }
}"#;
const WRITE: &str = r#"mutation CommentCreate($input: CommentCreateInput!) {
    commentCreate(input: $input) { success comment { id } }
}"#;

pub struct Linear {
    origin: Origin,
    auth: String,
    workspace: String,
    issue: String,
    author: String,
    team: Option<String>,
    project: Option<String>,
    created: bool,
    moved: bool,
    send_guard: Option<Box<dyn Fn() -> bool + Send + Sync>>,
    detail: Option<SendDetail>,
    pending: Vec<Update>,
}

fn identifier(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| (1..=256).contains(&s.len()))
}

#[derive(Default)]
struct Pages {
    after: Option<String>,
    visited: HashSet<String>,
    done: bool,
}

impl Pages {
    fn take<'a>(&mut self, connection: &'a Value) -> Result<&'a [Value], PollError> {
        if self.done { return Ok(&[]); }
        let nodes = connection["nodes"].as_array().filter(|a| a.len() <= PAGE)
            .ok_or(PollError::Unavailable)?;
        let info = &connection["pageInfo"];
        self.done = !info["hasNextPage"].as_bool().ok_or(PollError::Unavailable)?;
        if !self.done {
            let next = info["endCursor"].as_str().filter(|s| !s.is_empty() && s.len() <= 4096)
                .ok_or(PollError::Unavailable)?;
            if nodes.is_empty() || !self.visited.insert(next.to_owned()) {
                return Err(PollError::Unavailable);
            }
            self.after = Some(next.to_owned());
        }
        Ok(nodes)
    }
}

// Preserve the established comment cursor scale and provider order within
// a millisecond. The low three digits distinguish simultaneous deliveries.
fn tick(created: &str) -> Option<i64> {
    let seconds = rest::timestamp(created)?;
    let millis = created.split_once('.').map_or(0, |(_, fraction)| {
        fraction.bytes().take_while(u8::is_ascii_digit).chain(std::iter::repeat(b'0'))
            .take(3).fold(0_i64, |n, b| n * 10 + i64::from(b - b'0'))
    });
    Some(seconds * 1_000_000 + millis * 1000)
}

fn event_id(id: &str) -> bool {
    (1..=240).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_".contains(&c))
}

// Only recognized provider codes can leave this module. Messages, HTTP
// bodies and unknown GraphQL errors could contain sensitive information.
fn code(response: &Response) -> Option<&'static str> {
    let errors = response.json["errors"].as_array()?;
    if errors.len() != 1 || !response.json["data"].is_null() {
        return None;
    }
    let e = &errors[0];
    if e["type"] == "AuthenticationError" || e["extensions"]["type"] == "AuthenticationError" {
        return Some("AUTHENTICATION_ERROR");
    }
    [
        "AUTHENTICATION_ERROR",
        "FORBIDDEN",
        "RATELIMITED",
        "BAD_USER_INPUT",
        "GRAPHQL_VALIDATION_FAILED",
    ]
    .into_iter()
    .find(|s| e["extensions"]["code"] == *s)
}

fn retry(response: &Response) -> Option<Duration> {
    (response.status == 429 || code(response) == Some("RATELIMITED"))
        .then(|| response.retry_after.unwrap_or(Duration::from_secs(1)))
}

impl Linear {
    /// Use the immutable issue UUID, not a workspace-relative alias such as DEV-1.
    pub fn new(
        token: &str,
        workspace: &str,
        issue: &str,
        author: &str,
        origin: Origin,
    ) -> Option<Self> {
        if !rest::allowed(&origin, HOST)
            || token.is_empty()
            || token.len() > 8192
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || [workspace, issue, author]
                .iter()
                .any(|s| !(1..=256).contains(&s.len()) || s.trim() != *s)
        {
            return None;
        }
        Some(Self {
            origin,
            auth: format!("Bearer {token}"),
            workspace: workspace.into(),
            issue: issue.into(),
            author: author.into(),
            team: None,
            project: None,
            created: false,
            moved: false,
            send_guard: None,
            detail: None,
            pending: Vec::new(),
        })
    }

    pub fn with_selection(mut self,team:Option<&str>,project:Option<&str>)->Option<Self> {
        if [team,project].into_iter().flatten().any(|v|v.is_empty() || v.len()>256
            || v.trim()!=v || v.chars().any(char::is_control)) {return None;}
        self.team=team.map(str::to_owned);
        self.project=project.map(str::to_owned);
        self.pending.clear();
        Some(self)
    }

    /// Additional direct events are opt-in. A watched author is never
    /// sufficient proof of the owner's identity for assignments or mentions.
    pub fn with_issue_events(mut self, events: &[&str]) -> Option<Self> {
        if events.is_empty() || !event_id(&self.issue) { return None; }
        self.created = false;
        self.moved = false;
        for kind in events {
            match *kind {
                "issue_created" if !self.created => self.created = true,
                "issue_moved" if !self.moved => self.moved = true,
                _ => return None,
            }
        }
        self.pending.clear();
        Some(self)
    }

    fn issue_event(&self, event: String, text: String, at: i64) -> Inbound {
        Inbound {
            event, text, thread:self.issue.clone(), direct:false,
            sender:Some(Sender { id:self.author.clone(), bot:false }),
            sent_at:at.div_euclid(1_000_000),
        }
    }

    fn move_event(&self, node: &Value) -> Option<Inbound> {
        if !self.moved || node["actor"]["id"] != self.author || node.get("botActor") != Some(&Value::Null) {
            return None;
        }
        let key = identifier(&node["id"]).filter(|v| event_id(v))?;
        let from = identifier(&node["fromState"]["id"]).filter(|v| event_id(v))?;
        let to = identifier(&node["toState"]["id"]).filter(|v| event_id(v))?;
        if from == to { return None; }
        let at = tick(node["createdAt"].as_str()?)?;
        Some(self.issue_event(format!("issue_moved:{key}"),
            format!("Linear issue {} moved from status {from} to {to}.", self.issue), at))
    }

    fn activity_authorized(&self) -> Result<(), PollError> {
        if (self.created || self.moved) && self.send_guard.as_ref().is_some_and(|active| !active()) {
            return Err(PollError::Unauthorized);
        }
        Ok(())
    }

    /// Owner watches also require a fresh workspace check when no team or
    /// project filter is set. The local watch can change while this read runs.
    pub fn with_send_scope(mut self, active: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.send_guard = Some(Box::new(active));
        self
    }

    // Missing fields indicate an incomplete read. A null project means the
    // issue currently has no project and cannot match a selected one.
    fn matches_scope(&self, data: &Value) -> Option<bool> {
        let viewer = identifier(&data["viewer"]["id"])?;
        let workspace = identifier(&data["viewer"]["organization"]["id"])?;
        let issue = &data["issue"];
        if workspace != self.workspace || viewer == self.author || identifier(&issue["id"])? != self.issue {
            return Some(false);
        }
        for (key, selected) in [("team", &self.team), ("project", &self.project)] {
            if let Some(expected) = selected {
                let actual = issue.get(key)?;
                if actual.is_null() || identifier(&actual["id"])? != expected.as_str() {
                    return Some(false);
                }
            }
        }
        Some(true)
    }

    fn check_send_scope(&mut self) -> Result<(), Sent> {
        if self.send_guard.is_none() && self.team.is_none() && self.project.is_none() {
            return Ok(());
        }
        let response = self.call(SCOPE, json!({"id":self.issue}), Duration::from_secs(30))
            .map_err(|_| Sent::NotSent)?;
        if let Some(delay) = retry(&response) {
            self.detail = Some(SendDetail::RateLimited(delay));
            return Err(Sent::NotSent);
        }
        if (200..=499).contains(&response.status) && let Some(reason) = code(&response) {
            self.detail = Some(SendDetail::ProviderCode(reason));
            return Err(Sent::Refused);
        }
        self.detail = response.detail();
        match self.detail {
            Some(SendDetail::RateLimited(_)) => return Err(Sent::NotSent),
            Some(_) => return Err(Sent::Refused),
            None => {}
        }
        if response.status != 200 || !response.json["errors"].is_null() {
            return Err(Sent::NotSent);
        }
        if !self.matches_scope(&response.json["data"]).ok_or(Sent::NotSent)? {
            return Err(Sent::Refused);
        }
        if self.send_guard.as_ref().is_some_and(|active| !active()) {
            return Err(Sent::NotSent);
        }
        Ok(())
    }

    pub fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }

    fn call(&self, query: &str, variables: Value, timeout: Duration) -> Result<Response, Failure> {
        rest::request(
            &self.origin,
            "/graphql",
            &self.auth,
            None,
            Some(&json!({"query":query,"variables":variables})),
            timeout,
        )
    }

    fn inbound(&self, node: &Value, now: i64) -> Option<Inbound> {
        let sent_at = rest::timestamp(node["createdAt"].as_str()?)?;
        if !fresh(now, sent_at) {
            return None;
        }
        let text = node["body"].as_str()?.trim();
        if text.is_empty() {
            return None;
        }
        Some(Inbound {
            event: identifier(&node["id"])?.into(),
            thread: self.issue.clone(),
            sender: Some(Sender {
                id: self.author.clone(),
                bot: false,
            }),
            direct: false,
            text: node["body"].as_str()?.into(),
            sent_at,
        })
    }

    /// Verify the original HTTP request bytes and Linear-Signature before decoding.
    /// The listener must record the returned event key before confirming delivery.
    pub fn webhook(
        &self,
        secret: &[u8],
        body: &[u8],
        signature: &str,
        now: i64,
    ) -> Option<Inbound> {
        if body.len() > 8 << 20 || secret.is_empty() || !verify_hex(secret, body, signature) {
            return None;
        }
        let hook: Value = serde_json::from_slice(body).ok()?;
        let data = &hook["data"];
        if !fresh(now, hook["webhookTimestamp"].as_i64()? / 1000)
            || hook["type"] != "Comment"
            || hook["action"] != "create"
            || hook["organizationId"] != self.workspace
            || data["issueId"] != self.issue
            || self.team.as_ref().is_some_and(|id|data["teamId"]!=*id)
            || self.project.as_ref().is_some_and(|id|data["projectId"]!=*id)
            || hook["actor"]["type"] != "user"
            || hook["actor"]["id"] != self.author
            || data["userId"] != self.author
        {
            return None;
        }
        self.inbound(data, now)
    }

    /// The caller's durable acknowledgement is the only cursor between polls.
    /// Linear serves newest first. Never save an endCursor as a high water mark:
    /// a subsequent poll needs to see the new head of the issue.
    pub fn poll_at(
        &mut self,
        after: Option<i64>,
        wait: Duration,
        now: i64,
    ) -> Result<Vec<Update>, PollError> {
        self.activity_authorized()?;
        self.pending.retain(|u| {
            Some(u.id) > after && u.message.as_ref().is_some_and(|m| fresh(now, m.sent_at))
        });
        if !self.pending.is_empty() {
            return Ok(self.pending.clone());
        }
        let start = Instant::now();
        let budget = wait.clamp(Duration::from_secs(1), Duration::from_secs(30));
        let activity = self.created || self.moved;
        let mut comments = Pages::default();
        let mut history = Pages { done:!activity, ..Pages::default() };
        let mut messages = Vec::new();
        let mut events = HashSet::new();
        let mut viewer = None;
        let mut entered = i64::MIN;
        for index in 0..COMMENTS / PAGE {
            self.activity_authorized()?;
            let remaining = budget
                .checked_sub(start.elapsed())
                .ok_or(PollError::Unavailable)?;
            let mut vars = json!({"id":self.issue,"first":PAGE,"after":comments.after});
            if activity {
                vars["historyAfter"] = json!(history.after);
                vars["readHistory"] = json!(!history.done);
                vars["readComments"] = json!(!comments.done);
            }
            let response = self
                .call(if activity { READ_EVENTS } else { READ }, vars, remaining)
                .map_err(|_| PollError::Unavailable)?;
            if let Some(time) = retry(&response) {
                return Err(PollError::RateLimited(time));
            }
            if code(&response) == Some("AUTHENTICATION_ERROR") {
                return Err(PollError::Unauthorized);
            }
            if let Some(error) = response.poll_error() {
                return Err(error);
            }
            if !response.json["errors"].is_null() {
                return Err(PollError::Unavailable);
            }
            let data = &response.json["data"];
            if self.matches_scope(data) != Some(true) {
                return Err(PollError::Unauthorized);
            }
            let issue = &data["issue"];
            if activity {
                let user = identifier(&data["viewer"]["id"]).ok_or(PollError::Unauthorized)?;
                if viewer.as_deref().is_some_and(|prior| prior != user) {
                    return Err(PollError::Unauthorized);
                }
                viewer = Some(user.to_owned());
                // The current title and description may belong to an unrelated
                // later editor. Only the immutable creation fact is attributed.
                if index == 0 && self.created && issue["creator"]["id"] == self.author {
                    let at = issue["createdAt"].as_str().and_then(tick).ok_or(PollError::Unavailable)?;
                    if fresh(now, at.div_euclid(1_000_000)) {
                        let msg = self.issue_event(format!("issue_created:{}", self.issue),
                            format!("Linear issue {} was created.", self.issue), at);
                        events.insert(msg.event.clone());
                        messages.push((at, 0u8, msg));
                    }
                }
            }
            for node in comments.take(&issue["comments"])? {
                if node["user"]["id"] != self.author {
                    continue;
                }
                let Some(msg) = self.inbound(node, now) else {
                    continue;
                };
                let at = node["createdAt"].as_str().and_then(tick).ok_or(PollError::Unavailable)?;
                if activity && !event_id(&msg.event) { return Err(PollError::Unavailable); }
                if events.insert(msg.event.clone()) {
                    messages.push((at, 2, msg));
                }
            }
            for node in history.take(&issue["history"])? {
                // A move into a watched team or project must not expose past
                // activity. Consider every transition, even from another actor.
                let at = node["createdAt"].as_str().and_then(tick).ok_or(PollError::Unavailable)?;
                for (selected, from, to) in [
                    (&self.team, "fromTeam", "toTeam"),
                    (&self.project, "fromProject", "toProject"),
                ] {
                    if selected.is_some() {
                        let before = node.get(from).ok_or(PollError::Unavailable)?;
                        let after = node.get(to).ok_or(PollError::Unavailable)?;
                        if !before.is_null() || !after.is_null() { entered = entered.max(at); }
                    }
                }
                if fresh(now, at.div_euclid(1_000_000)) && let Some(msg) = self.move_event(node)
                    && events.insert(msg.event.clone()) {
                    messages.push((at, 1, msg));
                }
            }
            if comments.done && history.done { break; }
        }
        if !comments.done || !history.done { return Err(PollError::Unavailable); }
        self.activity_authorized()?;
        // Creation precedes history and comments at a tied timestamp. Keep
        // provider order inside each connection across page boundaries.
        messages.retain(|(tick, _, _)| *tick > entered);
        messages.reverse();
        messages.sort_by_key(|(tick, rank, _)| (*tick, *rank));
        let mut last = i64::MIN;
        for (tick, _, message) in messages {
            let id = tick.max(last + 1);
            last = id;
            if Some(id) > after {
                self.pending.push(Update {
                    id,
                    message: Some(message),
                });
            }
        }
        Ok(self.pending.clone())
    }
}

impl Provider for Linear {
    fn origin(&self) -> &'static str {
        "linear"
    }
    fn installation(&self) -> &str {
        &self.issue
    }
    fn last_send(&self) -> Option<&SendDetail> {
        self.detail.as_ref()
    }
    fn account(&self) -> &str {
        &self.workspace
    }
    fn poll(&mut self, after: Option<i64>, wait: Duration) -> Result<Vec<Update>, PollError> {
        self.poll_at(after, wait, rest::unix_time())
    }
    fn send(&mut self, thread: &str, text: &str) -> Sent {
        self.detail = None;
        if thread != self.issue || text.trim().is_empty() {
            return Sent::Refused;
        }
        if let Err(result) = self.check_send_scope() {
            return result;
        }
        let response = match self.call(
            WRITE,
            json!({"input":{"issueId":thread,"body":text}}),
            Duration::from_secs(30),
        ) {
            Ok(r) => r,
            Err(Failure::NotSent) => return Sent::NotSent,
            Err(Failure::Unknown) => return Sent::Unknown,
        };
        if !(200..300).contains(&response.status) && !(400..500).contains(&response.status) {
            return Sent::Unknown;
        }
        if let Some(time) = retry(&response) {
            self.detail = Some(SendDetail::RateLimited(time));
            return Sent::NotSent;
        }
        if (200..=499).contains(&response.status)
            && let Some(reason) = code(&response)
        {
            self.detail = Some(SendDetail::ProviderCode(reason));
            return Sent::Refused;
        }
        if matches!(response.status, 400 | 401 | 403 | 404 | 422) {
            self.detail = response.detail();
            return Sent::Refused;
        }
        if response.status != 200 || !response.json["errors"].is_null() {
            return Sent::Unknown;
        }
        let result = &response.json["data"]["commentCreate"];
        if result["success"] == false {
            self.detail = Some(SendDetail::ProviderCode("commentCreate.success=false"));
            return Sent::Refused;
        }
        match identifier(&result["comment"]["id"]) {
            Some(id)
                if result["success"] == true
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                    && !id.contains(&self.auth["Bearer ".len()..]) =>
            {
                Sent::Accepted(id.into())
            }
            _ => Sent::Unknown,
        }
    }
}
