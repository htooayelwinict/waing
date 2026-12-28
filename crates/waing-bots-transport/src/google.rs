//! Read-only Google automation sources. Poll once a minute per active rule.
//! The caller supplies a current OAuth access token, rechecks authorization at
//! dispatch and saves the opaque cursor per account and rule. These are neither
//! chat channels nor proof that the reported actor is a Waing room member.
pub mod services;
use crate::rest::{allowed, encode, request, timestamp, unix_time};
use crate::{Inbound, Origin, PollError, Provider, Sender, Sent, Update};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::time::Duration;

pub const GMAIL: Origin = Origin::Provider("gmail.googleapis.com");
pub const CALENDAR: Origin = Origin::Provider("www.googleapis.com");
const MAIL: &str = "/gmail/v1/users/me";
const PRIMARY: &str = "/calendar/v3/users/me/calendarList/primary";
type Result<T> = std::result::Result<T, PollError>;
use PollError::Unavailable;

enum Source {
    Gmail { since: i64 },
    Calendar { id: String, minutes: u16 },
}
struct Schedule {
    built: i64,
    upcoming: Vec<(i64, Inbound)>,
}
struct Batch {
    cursor: String,
    updates: Vec<Update>,
}
/// A checkpoint may advance only for a successful batch. A gap needs
/// an explicit owner decision even if the current mailbox is empty.
pub enum WatchBatch {
    Seeded,
    Changes(Vec<Update>),
    Gap,
}

pub struct Google {
    strict_history: bool,
    history_gap: bool,
    origin: Origin,
    authorization: String,
    account: String,
    senders: Vec<String>,
    source: Source,
    verified: bool,
    cursor: Option<String>,
    pending: Option<Batch>,
    schedule: Option<Schedule>,
    last_id: i64,
}

#[test]
fn pending_cursor_is_available_only_for_the_complete_admission_transaction() {
    let mut source = Google::gmail("a@example.org","fixture",Origin::Loopback(1),0,&["b@example.org"])
        .unwrap().with_cursor("old").unwrap();
    source.pending = Some(Batch { cursor:"next".into(), updates: vec![
        Update { id:4,message:None }, Update { id:5,message:None },
    ]});
    assert_eq!(source.cursor_after(4), Some("old"));
    assert_eq!(source.cursor_after(5), Some("next"));
    assert_eq!(source.cursor(), Some("old"));
}

impl Google {
    /// Only inbox mail Gmail received at or after the listener's start time (Unix seconds).
    pub fn gmail(
        account: &str,
        token: &str,
        origin: Origin,
        since: i64,
        senders: &[&str],
    ) -> Option<Self> {
        Self::new(account, token, origin, Source::Gmail { since }, senders)
    }
    /// Calendar ID (or "primary"), lead time and allowed organizer addresses.
    pub fn calendar(
        account: &str,
        token: &str,
        origin: Origin,
        id: &str,
        minutes: u16,
        organizers: &[&str],
    ) -> Option<Self> {
        if !valid_id(id) || !(1..=1440).contains(&minutes) {
            return None;
        }
        Self::new(
            account,
            token,
            origin,
            Source::Calendar {
                id: id.into(),
                minutes,
            },
            organizers,
        )
    }
    fn new(
        account: &str,
        token: &str,
        origin: Origin,
        source: Source,
        senders: &[&str],
    ) -> Option<Self> {
        let host = match source {
            Source::Gmail { .. } => "gmail.googleapis.com",
            Source::Calendar { .. } => "www.googleapis.com",
        };
        if !allowed(&origin, host)
            || account.is_empty()
            || token.is_empty()
            || !token.bytes().all(|b| b.is_ascii_graphic())
            || senders.is_empty()
        {
            return None;
        }
        Some(Self {
            origin,
            authorization: format!("Bearer {token}"),
            account: account.to_lowercase(),
            senders: senders.iter().map(|s| s.to_lowercase()).collect(),
            source,
            verified: false,
            strict_history: false,
            history_gap: false,
            cursor: None,
            pending: None,
            schedule: None,
            last_id: 0,
        })
    }
    /// Restore the last saved checkpoint before the first poll.
    pub fn with_cursor(mut self, cursor: &str) -> Option<Self> {
        if self.verified || !valid_id(cursor) {
            return None;
        }
        self.cursor = Some(cursor.to_owned());
        Some(self)
    }
    /// The history ID or sync token, advanced only after the whole batch is acknowledged.
    pub fn cursor(&self) -> Option<&str> {
        self.cursor.as_deref()
    }

    /// Candidate for an atomic commit with the corresponding admitted
    /// updates. This does not acknowledge anything or change the live poller.
    pub fn cursor_after(&self, through: i64) -> Option<&str> {
        match &self.pending {
            Some(batch) if batch.updates.iter().all(|u| u.id <= through) => Some(&batch.cursor),
            _ => self.cursor(),
        }
    }

    fn get(&self, path: &str, missing: u16, live: &dyn Fn() -> bool) -> Result<Option<Value>> {
        if !live() { return Err(PollError::Unauthorized); }
        let response = request(
            &self.origin,
            path,
            &self.authorization,
            None,
            None,
            Duration::from_secs(15),
        )
        .map_err(|_| Unavailable)?;
        if response.status == missing {
            return Ok(None);
        }
        if let Some(err) = response.poll_error() {
            return Err(err);
        }
        if !response.json.is_object() {
            return Err(Unavailable);
        }
        Ok(Some(response.json))
    }
    fn profile(&self, live: &dyn Fn() -> bool) -> Result<String> {
        let profile = self
            .get(&format!("{MAIL}/profile"), 0, live)?
            .ok_or(Unavailable)?;
        self.verify(&profile["emailAddress"])?;
        id(&profile["historyId"]).map(str::to_owned)
    }
    fn verify(&self, email: &Value) -> Result<()> {
        if !email
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(&self.account))
        {
            return Err(PollError::Unauthorized);
        }
        Ok(())
    }
    /// Tick on the host's clock. The host owns the timer and the durable update ID.
    pub fn poll_watch(&mut self, after: Option<i64>, now: i64) -> Result<WatchBatch> {
        self.poll_watch_while(after, now, &||true)
    }

    /// A watch can be withdrawn between any two provider requests.
    pub fn poll_watch_while(&mut self, after: Option<i64>, now: i64, live: &dyn Fn() -> bool) -> Result<WatchBatch> {
        let seed = self.cursor.is_none() && matches!(self.source, Source::Gmail { .. });
        self.strict_history = true;
        self.history_gap = false;
        let result = self.poll_checked(after, now, live);
        self.strict_history = false;
        if self.history_gap { return Ok(WatchBatch::Gap); }
        let rows = result?;
        Ok(if seed { WatchBatch::Seeded } else { WatchBatch::Changes(rows) })
    }

    pub fn poll_at(&mut self, after: Option<i64>, now: i64) -> Result<Vec<Update>> {
        self.poll_checked(after, now, &||true)
    }

    fn poll_checked(&mut self, after: Option<i64>, now: i64, live: &dyn Fn() -> bool) -> Result<Vec<Update>> {
        let after = after.unwrap_or(0);
        if let Some(mut pending) = self.pending.take() {
            let saved = pending.updates.iter().all(|u| u.id <= after);
            pending.updates.retain(|u| {
                if u.id <= after {
                    return false;
                }
                match self.source {
                    Source::Gmail { .. } => true,
                    Source::Calendar { minutes, .. } => u
                        .message
                        .as_ref()
                        .is_some_and(|m| now < m.sent_at + i64::from(minutes) * 60),
                }
            });
            if !pending.updates.is_empty() {
                let batch = pending.updates.clone();
                self.pending = Some(pending);
                return Ok(batch);
            }
            if saved {
                self.cursor = Some(pending.cursor);
            }
        }
        if !self.verified {
            match self.source {
                Source::Gmail { .. } => {
                    let latest = self.profile(live)?;
                    if self.cursor.is_none() {
                        self.verified = true;
                        self.cursor = Some(latest);
                        return Ok(vec![]);
                    }
                }
                Source::Calendar { .. } => {
                    self.verify(&self.get(PRIMARY, 0, live)?.ok_or(Unavailable)?["id"])?
                }
            }
            self.verified = true;
        }
        let (cursor, messages) = match &self.source {
            Source::Gmail { since } => self.gmail_changes(*since, now, live)?,
            Source::Calendar { id, minutes } => {
                // A failed refresh leaves the old snapshot unsafe, even if
                // Google's next incremental response reports no changes.
                let (cursor, schedule) = self
                    .calendar_changes(id, *minutes, now, live)
                    .inspect_err(|_| self.schedule = None)?;
                if let Some(schedule) = schedule {
                    self.schedule = Some(schedule);
                }
                let schedule = self.schedule.as_mut().ok_or(Unavailable)?;
                let mut due = Vec::new();
                schedule.upcoming.retain(|(start, m)| {
                    if now >= *start {
                        return false;
                    }
                    if now < m.sent_at {
                        return true;
                    }
                    due.push(m.clone());
                    false
                });
                (cursor, due)
            }
        };
        let after = after.max(self.last_id);
        let updates = messages
            .into_iter()
            .enumerate()
            .map(|(i, message)| {
                Ok(Update {
                    id: after.checked_add(i as i64 + 1).ok_or(Unavailable)?,
                    message: Some(message),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        if let Some(last) = updates.last() {
            self.last_id = last.id;
            self.pending = Some(Batch {
                cursor,
                updates: updates.clone(),
            });
        } else {
            self.cursor = Some(cursor);
        }
        Ok(updates)
    }

    fn gmail_changes(&mut self, since: i64, now: i64, live: &dyn Fn() -> bool) -> Result<(String, Vec<Inbound>)> {
        let cursor = self.cursor().ok_or(Unavailable)?;
        // A checkpoint within one large history record retains the preceding
        // Gmail ID. The hash verifies the already consumed prefix on resume.
        let (start, mut resume) = match cursor.split_once("~") {
            None => (cursor, None),
            Some((start, rest)) => {
                let (record, rest) = rest.split_once("~").ok_or(Unavailable)?;
                let (count, hash) = rest.split_once("~").ok_or(Unavailable)?;
                let count = count.parse::<usize>().map_err(|_|Unavailable)?;
                if !valid_id(start) || !valid_id(record) || count == 0 || hash.len()!=64 {
                    return Err(Unavailable);
                }
                (start, Some((record,count,hash)))
            }
        };
        let base = format!(
            "{MAIL}/history?startHistoryId={}&historyTypes=messageAdded&maxResults=500",
            encode(start)
        );
        let mut path = base.clone();
        let mut wanted = Vec::new();
        let mut completed = None;
        for page_index in 0..5 {
            let Some(page) = self.get(&path, 404, live)? else {
                if self.strict_history {
                    self.history_gap = true;
                    return Err(Unavailable);
                }
                if resume.is_some(){return Err(Unavailable)}
                return Ok((self.profile(live)?, vec![]));
            };
            let mut partial = false;
            'records: for entry in list(&page, "history")? {
                let record = entry.get("id").map(id).transpose()?;
                let additions = list(entry,"messagesAdded")?;
                let mut skip = 0;
                if let Some((expected,count,hash))=resume.take() {
                    if record!=Some(expected) || count>=additions.len() || history_prefix(&additions[..count])?!=hash {
                        return Err(Unavailable);
                    }
                    skip=count;
                }
                let before = wanted.len();
                for (index,added) in additions.iter().enumerate().skip(skip) {
                    let m = &added["message"];
                    let key = id(&m["id"])?;
                    if !ignored(m)? && !wanted.iter().any(|s| s == key) {
                        if wanted.len() == 50 {
                            if before==0 {
                                let record=record.filter(|v|!v.contains('~')).ok_or(Unavailable)?;
                                let prefix=history_prefix(&additions[..index])?;
                                let marker=format!("{start}~{record}~{index}~{prefix}");
                                if !valid_id(&marker){return Err(Unavailable)}
                                completed=Some(marker);
                            } else {
                                wanted.truncate(before);
                            }
                            partial=true;
                            break 'records;
                        }
                        wanted.push(key.to_owned());
                    }
                }
                completed = record.map(str::to_owned);
            }
            if resume.is_some() && page.get("nextPageToken").is_none(){return Err(Unavailable)}
            if !partial && let Some(next) = page.get("nextPageToken") {
                if page_index < 4 {
                    path = format!("{base}&pageToken={}", encode(id(next)?));
                    continue;
                }
                // Commit only a fully consumed record, never the mailbox
                // head from a page that still advertises more history.
                let advances = completed.as_deref().and_then(|v| v.parse::<u64>().ok())
                    .zip(start.parse::<u64>().ok()).is_some_and(|(last, first)| last > first);
                if resume.is_some() || !advances {
                    self.history_gap = self.strict_history;
                    return Err(Unavailable);
                }
                partial = true;
            }
            let checkpoint = if partial {
                completed.filter(|v| v != start).ok_or(Unavailable)?
            } else {
                id(&page["historyId"])?.to_owned()
            };
            let mut mail = Vec::new();
            for key in wanted {
                let path = format!(
                    "{MAIL}/messages/{}?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Authentication-Results",
                    encode(&key)
                );
                let Some(m) = self.get(&path, 404, live)? else {
                    continue;
                };
                if id(&m["id"])? != key {
                    return Err(Unavailable);
                }
                // History entries may omit labels. Check the current message
                // metadata so a filter that archives mail cannot trigger a Bot.
                if !ignored(&m)?
                    && list(&m,"labelIds")?.iter().any(|label|label=="INBOX")
                    && let Some(item) = self.mail(&m, &key, since, now)
                {
                    mail.push(item);
                }
            }
            mail.sort_by_key(|m| m.sent_at);
            return Ok((checkpoint, mail));
        }
        Err(Unavailable)
    }

    fn sender(&self, email: &str) -> Option<Sender> {
        self.senders
            .iter()
            .find(|s| s.eq_ignore_ascii_case(email) && s.contains('@'))
            .map(|id| Sender {
                id: id.clone(),
                bot: false,
            })
    }
    fn mail(&self, m: &Value, key: &str, since: i64, now: i64) -> Option<Inbound> {
        let sent_at = m["internalDate"].as_str()?.parse::<i64>().ok()? / 1000;
        if sent_at < since || sent_at > now.saturating_add(300) {
            return None;
        }
        let headers = m["payload"]["headers"].as_array()?;
        let named = |h: &Value, name: &str| {
            h["name"]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case(name))
        };
        let header = |name: &str| headers.iter().find(|h| named(h, name))?["value"].as_str();
        if headers.iter().filter(|h| named(h, "From")).count() != 1 {
            return None;
        }
        // Reject ambiguous lists, comments and malformed display names. Only
        // the mailbox inside the brackets can identify a named sender.
        let from = header("From")?.trim();
        if from.contains([',', '(', ')']) {
            return None;
        }
        let address = match from.split_once('<') {
            Some((label, addr)) if !label.contains('>') => addr.strip_suffix('>')?.trim(),
            None => from,
            _ => return None,
        };
        let sender = self.sender(address)?;
        // Only the first authentication header is Gmail's. Never combine a
        // domain from one method with the result from another.
        let auth = header("Authentication-Results")?.to_ascii_lowercase();
        let checks = auth.trim_start().strip_prefix("mx.google.com;")?;
        let domain = format!("header.from={}", sender.id.split_once('@')?.1);
        if !checks.split(';').any(|check| {
            let mut parts = check.split_ascii_whitespace();
            parts.next() == Some("dmarc=pass") && parts.any(|s| s == domain)
        }) {
            return None;
        }
        let subject = header("Subject")
            .filter(|s| !s.is_empty())
            .unwrap_or("(no subject)");
        let mut text = format!("Subject: {subject}");
        if let Some(s) = m["snippet"].as_str().filter(|s| !s.is_empty()) {
            text.push('\n');
            text.push_str(s);
        }
        let thread = id(&m["threadId"]).ok()?;
        (text.len() <= 16384).then(|| Inbound {
            event: format!("gmail:{}:{key}", self.account),
            thread: format!("gmail:{}:thread:{thread}", self.account),
            sender: Some(sender),
            direct: false,
            text,
            sent_at,
        })
    }

    fn calendar_changes(
        &self,
        calendar: &str,
        minutes: u16,
        now: i64,
        live: &dyn Fn() -> bool,
    ) -> Result<(String, Option<Schedule>)> {
        let base = format!("/calendar/v3/calendars/{}/events", encode(calendar));
        let mut token = self.cursor();
        let mut page_token = String::new();
        let mut changed = self
            .schedule
            .as_ref()
            .is_none_or(|s| now.saturating_sub(s.built) >= 1800);
        for _ in 0..40 {
            let mut path = format!(
                "{base}?fields=items(id),nextPageToken,nextSyncToken&maxResults=2500{page_token}"
            );
            if let Some(sync) = token {
                path.push_str(&format!("&syncToken={}", encode(sync)));
            }
            let Some(page) = self.get(&path, 410, live)? else {
                if token.is_none() {
                    return Err(Unavailable);
                }
                token = None;
                changed = true;
                page_token.clear();
                continue;
            };
            changed |= !list(&page, "items")?.is_empty();
            if let Some(next) = page.get("nextSyncToken") {
                let cursor = id(next)?.to_owned();
                if !changed {
                    return Ok((cursor, None));
                }
                return self
                    .schedule(&base, calendar, minutes, now, live)
                    .map(|s| (cursor, Some(s)));
            }
            page_token = format!("&pageToken={}", encode(id(&page["nextPageToken"])?));
        }
        Err(Unavailable)
    }

    fn schedule(&self, base: &str, calendar: &str, minutes: u16, now: i64, live: &dyn Fn() -> bool) -> Result<Schedule> {
        let from = encode(&utc(now)?);
        let until = encode(&utc(now.saturating_add(25 * 3600))?);
        let query = format!(
            "{base}?timeMin={from}&timeMax={until}&singleEvents=true&orderBy=startTime&maxResults=250"
        );
        let mut path = query.clone();
        let mut upcoming = Vec::new();
        for _ in 0..4 {
            let page = self.get(&path, 0, live)?.ok_or(Unavailable)?;
            let items = list(&page, "items")?;
            if items.len() > 250 {
                return Err(Unavailable);
            }
            for event in items {
                let Some(start) = event["start"]["dateTime"].as_str().and_then(timestamp) else {
                    continue;
                };
                if start <= now
                    || start > now + 25 * 3600
                    || event["status"] == "cancelled"
                    || list(event, "attendees")?
                        .iter()
                        .any(|a| a["self"] == true && a["responseStatus"] == "declined")
                {
                    continue;
                }
                let Some(sender) = event["organizer"]["email"]
                    .as_str()
                    .and_then(|s| self.sender(s))
                else {
                    continue;
                };
                let thread = format!("calendar:{calendar}:event:{}", id(&event["id"])?);
                let title = event["summary"].as_str().unwrap_or("(no title)");
                let text = format!("{title}\nStarts {}", utc(start)?);
                if text.len() > 16384 {
                    continue;
                }
                upcoming.push((
                    start,
                    Inbound {
                        event: format!("{thread}:{}:{}:{minutes}", self.account, start * 1000),
                        thread,
                        sender: Some(sender),
                        direct: false,
                        text,
                        sent_at: start - i64::from(minutes) * 60,
                    },
                ));
            }
            let Some(next) = page.get("nextPageToken") else {
                return Ok(Schedule {
                    built: now,
                    upcoming,
                });
            };
            path = format!("{query}&pageToken={}", encode(id(next)?));
        }
        Err(Unavailable)
    }
}

impl Provider for Google {
    fn origin(&self) -> &'static str {
        match self.source {
            Source::Gmail { .. } => "gmail",
            Source::Calendar { .. } => "calendar",
        }
    }
    fn account(&self) -> &str {
        &self.account
    }
    fn poll(&mut self, after: Option<i64>, _wait: Duration) -> Result<Vec<Update>> {
        self.poll_at(after, unix_time())
    }
    fn send(&mut self, _thread: &str, _text: &str) -> Sent {
        Sent::Refused
    }
}

fn history_prefix(entries:&[Value])->Result<String>{
    let mut digest=Sha256::new();
    for entry in entries {
        let key=id(&entry["message"]["id"])?;
        digest.update((key.len() as u64).to_be_bytes());
        digest.update(key.as_bytes());
    }
    Ok(format!("{:x}",digest.finalize()))
}

fn valid_id(s: &str) -> bool {
    (1..=2048).contains(&s.len()) && !matches!(s, "." | "..") && !s.chars().any(char::is_control)
}
fn id(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| valid_id(s)).ok_or(Unavailable)
}
fn list<'a>(v: &'a Value, name: &str) -> Result<&'a [Value]> {
    if !v.is_object() {
        return Err(Unavailable);
    }
    match v.get(name) {
        None => Ok(&[]),
        Some(Value::Array(items)) => Ok(items),
        _ => Err(Unavailable),
    }
}
fn ignored(m: &Value) -> Result<bool> {
    Ok(list(m, "labelIds")?.iter().any(|l| {
        matches!(
            l.as_str(),
            None | Some("SENT" | "DRAFT" | "SPAM" | "TRASH" | "CHAT")
        )
    }))
}

// Google requires RFC 3339 on timeMin and timeMax. Only modern, nonnegative
// Unix times with four-digit Gregorian years can describe a reminder.
fn utc(seconds: i64) -> Result<String> {
    if !(0..253402300800).contains(&seconds) {
        return Err(Unavailable);
    }
    let mut days = seconds / 86400;
    for year in 1970..=9999 {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let length = if leap { 366 } else { 365 };
        if days >= length {
            days -= length;
            continue;
        }
        let months = [
            31,
            28 + i64::from(leap),
            31,
            30,
            31,
            30,
            31,
            31,
            30,
            31,
            30,
            31,
        ];
        for (month, n) in months.into_iter().enumerate() {
            if days < n {
                return Ok(format!(
                    "{year}-{:02}-{:02}T{:02}:{:02}:{:02}Z",
                    month + 1,
                    days + 1,
                    seconds / 3600 % 24,
                    seconds / 60 % 60,
                    seconds % 60
                ));
            }
            days -= n;
        }
    }
    Err(Unavailable)
}

pub mod workspace;
