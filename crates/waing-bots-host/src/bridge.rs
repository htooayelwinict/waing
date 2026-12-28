//! Connects one provider to the host: one inbound message, one turn, one reply.
//!
//! Each step polls the provider from the saved cursor only, admits each update
//! through the durable inbox under its provider id (identity and membership are
//! checked there, before anything runs), and saves the reply it owes and the cursor
//! in the same commit. Only then is the provider acknowledged. One turn runs per
//! admitted send, and its answer is held in that reply's record. Held replies then go
//! out one at a time in record order, each marked as being sent before it is sent. A
//! send whose answer is lost reads Unknown and is never sent again on its own.
//! A message the stream cannot take now (1,000 replies already wait) is left with the
//! provider, unacknowledged, and the step fails with `delivery_unavailable`.
//! Schedules owe their reply in the same record and go out through the same drain.
use crate::groups::member_grant;
use crate::ingress::Event;
use crate::outbox::Submission;
use crate::provider_routing::{Confirmation, Delivery, Message, Order, Poll, Step};
use crate::schedules::{Admission, Rule};
use crate::{Host, Result};
use waing_bots_transport::{Inbound, PollError, Provider, Sent, Update};
use waing_bots_wire::Actor;
use std::time::{Duration, Instant};

pub use crate::outbox::Reply as ReplyState;

/// What a turn is asked. `rule` is set for a scheduled run, `person` for a send.
pub struct Ask<'a> {
    pub room: &'a str,
    pub person: Option<&'a str>,
    pub rule: Option<&'a str>,
    pub text: &'a str,
}
/// Runs one turn. None when the turn produced no answer.
pub trait Agent {
    fn answer(&mut self, ask: &Ask) -> Option<String>;
    /// Stateful agents use this host-selected conversation for follow-ups.
    fn answer_in(&mut self, ask: &Ask, _session: &waing_core::SessionId) -> Option<String> {
        self.answer(ask)
    }
    /// The host has already admitted this delivery. A stateful implementation
    /// must reuse the operation on retry, including after a lost receipt.
    fn answer_operation(
        &mut self,
        ask: &Ask,
        session: &waing_core::SessionId,
        _operation: waing_core::OperationId,
    ) -> Option<String> {
        self.answer_in(ask, session)
    }
}

fn turn_id(
    session: &waing_core::SessionId,
    source: &str,
    key: &str,
) -> Option<waing_core::OperationId> {
    use sha2::{Digest, Sha256};
    let canonical = serde_json::json!([session, source, key]);
    let digest = Sha256::digest(canonical.to_string());
    waing_core::OperationId::new(&format!("bots-{digest:x}")).ok()
}

/// Which room and Waing bot a provider account serves, and who may use it.
pub struct Binding {
    pub room: String,
    pub bot: String,
    /// This machine, as the host names it.
    pub host: String,
    pub device: String,
    /// Provider sender id to the room member it is. Anyone else is refused.
    pub people: Vec<(String, String)>,
}
/// A schedule whose run posts its answer to `thread`.
#[derive(Clone)]
pub struct Scheduled {
    pub id: String,
    pub schedule: String,
    pub zone: Option<String>,
    /// How late a run may still start, in milliseconds.
    pub grace: i64,
    pub prompt: String,
    pub thread: String,
}
#[derive(Debug, PartialEq, Eq)]
pub enum StepError {
    Provider(PollError),
    /// A host fault code. Nothing past the failed delivery was offered.
    Host(String),
}
/// What one step did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub turns: usize,
    pub replies: usize,
}
/// Sent instead of an answer when a turn fails, so the person is not left waiting.
/// The message is not run again; they can send it again.
pub const FAILED_TURN: &str = "Sorry, I couldn't answer that. Please send it again.";
/// How long one step may hold the stream before another step takes it over.
const LEASE: i64 = 10 * 60 * 1000;
/// How long a private message waits for its answer, as the Telegram gate allows.
const DIRECT_WINDOW: i64 = 86_400_000;
const GROUP_WINDOW: i64 = 1_800_000;
/// How long a schedule's answer may wait for its route before it expires unsent.
const SCHEDULED_WINDOW: i64 = 60 * 60 * 1000;

pub struct Bridge<P: Provider> {
    host: Host,
    provider: P,
    binding: Binding,
    schedules: Vec<Scheduled>,
    pub(crate) slack_search:Option<(crate::provider_host::slack_actions::Search,waing_bots_transport::slack::Slack)>,
}
/// An update as the host sees it, owning what the borrowed Event points at.
struct Owned {
    installation: String,
    offset: i64,
    actor: Actor,
    thread: String,
    id: String,
    body: String,
    expires: i64,
    direct: bool,
    age_secs: u64,
    bot: bool,
}

fn installed(host:&Host,bot:&str,origin:&str,installation:&str,account:&str) -> Result<()> {
    match origin {
        "github"|"linear"=>crate::ipc::trackers::require(host,bot,origin,installation,account),
        "slack"=>crate::ipc::slack::require(host,bot,installation,account),
        "lark"=>crate::ipc::lark::require(host,bot,installation),
        "discord"=>crate::ipc::discord::require(host,bot,installation),
        _=>Ok(()),
    }
}

impl<P: Provider> Bridge<P> {
    /// Reload schedules together, preserving pauses and unchanged due times.
    pub fn new(
        host: Host,
        mut provider: P,
        binding: Binding,
        schedules: Vec<Scheduled>,
        now: i64,
    ) -> Result<Self> {
        if provider.origin() == "telegram" {
            let claims = crate::telegram_host::TopicStore {
                host: host.clone(),
                account: provider.account().to_owned(),
                installation: provider.installation().to_owned(),
            };
            provider.bind_topic_claims(Box::new(claims));
        }
        if !schedules.is_empty() {
            host.reload_rules(
                schedules.iter().map(|s| Rule {
                    id: &s.id,
                    schedule: Some(&s.schedule),
                    zone: s.zone.as_deref(),
                    grace: s.grace,
                    enabled: true,
                }),
                now,
            )?;
        }
        Ok(Self {
            host,
            provider,
            binding,
            schedules,
            slack_search:None,
        })
    }
    /// Call once at startup: finishes the runs the previous process launched.
    pub fn recover(&mut self) -> Result<Vec<i64>> {
        self.host.finish_ownerless_runs()
    }
    fn actor(&self, person: &str, grant: u64) -> Actor {
        Actor {
            bot: self.binding.bot.clone(),
            grant_revision: grant,
            host: self.binding.host.clone(),
            origin: self.provider.origin().into(),
            person: person.into(),
            policy_revision: 1,
            role: "member".into(),
            tenant: self.provider.account().into(),
        }
    }
    /// Any event of this stream, to name it.
    fn template(&self) -> Owned {
        Owned {
            installation: self.provider.installation().into(),
            offset: 0,
            actor: self.actor("", 0),
            thread: String::new(),
            id: String::new(),
            body: String::new(),
            expires: 0,
            direct: true,
            age_secs: 0,
            bot: false,
        }
    }
    fn resolve_group(
        &self,
        o: &mut Owned,
        group: waing_bots_transport::telegram::GroupAddress,
    ) -> Result<(bool, bool)> {
        if o.direct
            || o.actor.origin != "telegram"
            || o.id != format!("{}:{}", group.chat, group.message)
        {
            return Ok((false, false));
        }
        if group.topic.is_some() && group.elsewhere
            || group.topic.is_none() && group.reply.is_none()
        {
            return Ok((group.addressed, false));
        }
        let e = event(&self.binding, o);
        let prior = self.host.records(|t| {
            if let (None, Some(id)) = (group.topic, group.reply) {
                let root = format!("{}#{id}",group.chat);
                crate::telegram_threads::lookup(t, &e, &root, Some((group.chat, id)))
            } else {
                crate::telegram_threads::lookup(t, &e, e.thread, None)
            }
        })?;
        if let Some(thread) = prior {
            o.thread = thread;
            return Ok((group.addressed, true));
        }
        Ok((group.addressed, false))
    }

    fn owned(&self, update: &Update, now: i64) -> Result<Owned> {
        let empty = Inbound {
            event: format!("update:{}", update.id),
            thread: String::new(),
            sender: None,
            direct: true,
            text: String::new(),
            // Fixed, so a replay of this update hashes the same.
            sent_at: 0,
        };
        let m = update.message.as_ref().unwrap_or(&empty);
        let person = m
            .sender
            .as_ref()
            .and_then(|s| self.binding.people.iter().find(|(id, _)| *id == s.id))
            .map_or("", |(_, person)| person.as_str());
        // A member's grant as it holds now. Anyone else gets none and is refused.
        let grant = if person.is_empty() {
            0
        } else {
            self.host.lifecycle(|t| member_grant(t, &self.binding.room, person))?
                .map_or(0, |epoch| epoch as u64)
        };
        let window = if m.direct {
            DIRECT_WINDOW
        } else {
            GROUP_WINDOW
        };
        Ok(Owned {
            installation: self.provider.installation().into(),
            offset: update.id,
            actor: self.actor(person, grant),
            thread: m.thread.clone(),
            id: m.event.clone(),
            body: m.text.clone(),
            expires: m.sent_at.saturating_mul(1000).saturating_add(window),
            direct: m.direct,
            age_secs: u64::try_from(now / 1000 - m.sent_at).unwrap_or(0),
            bot: m.sender.as_ref().is_none_or(|s| s.bot),
        })
    }
    /// One poll, its turns and every reply that can go out now. Polling acknowledges
    /// only what the saved cursor says is finished.
    pub fn step(
        &mut self,
        agent: &mut impl Agent,
        now: i64,
        wait: Duration,
    ) -> std::result::Result<Report, StepError> {
        let started = Instant::now();
        let host_error = |e: waing_bots_wire::Fault| StepError::Host(e.code.into());
        // A bot that may not start work takes nothing from the provider and sends
        // nothing. Behind a closed gate its held replies still meet their deadlines.
        if let Err(closed) = self.may_start() {
            if matches!(closed.code, "bots_disabled" | "bot_paused" | "bot_missing") {
                self.drain(now, started).map_err(host_error)?;
            }
            return Err(host_error(closed));
        }
        let template = self.template();
        let mut report = Report::default();
        let mut poll = Poll::take(
            &self.host,
            &event(&self.binding, &template),
            Order::Increasing,
            now,
            now + LEASE,
        )
        .map_err(host_error)?;
        let after = poll.acknowledged().map_err(host_error)?;
        let mut updates = self
            .provider
            .poll(after, wait)
            .map_err(StepError::Provider)?;
        // In id order, however the provider listed them: once the stream is past an
        // id, a lower one is finished and would never be read.
        updates.sort_by_key(|u| u.id);
        let mut remaining = updates.as_slice();
        let mut acknowledged = None;
        let (mut steps, mut failed) = (Vec::new(), None);
        // Group replies can refer to the preceding admission in this very poll.
        // Preserve batching everywhere else and never advance past a blocked head.
        while !remaining.is_empty() {
            let count = remaining
                .iter()
                .position(|u| self.provider.telegram_group(u.id).is_some())
                .unwrap_or(remaining.len())
                .max(1);
            let (chunk, rest) = remaining.split_at(count);
            remaining = rest;
            let mut owned = chunk.iter().map(|u| self.owned(u, now))
                .collect::<Result<Vec<_>>>().map_err(host_error)?;
            let mut addressed = false;
            let mut bound = false;
            if let Some(group) = self.provider.telegram_group(owned[0].offset) {
                (addressed, bound) = self
                    .resolve_group(&mut owned[0], group)
                    .map_err(host_error)?;
            }
            let events: Vec<Event> = owned.iter().map(|o| event(&self.binding, o)).collect();
            if self.provider.origin()=="slack" {
                for (update,e) in chunk.iter().zip(&events) {
                    if let Some(sender)=update.message.as_ref().and_then(|m|m.sender.as_ref())
                        && !sender.bot && !e.actor.person.is_empty() {
                        let source=crate::provider_host::slack_actions::Source::new(
                            e,&sender.id,self.provider.slack_files(update.id));
                        if poll.slack_sources.insert(update.id,source).is_some(){
                            return Err(StepError::Host("operation_conflict".into()));
                        }
                    }
                }
            }
            let deliveries: Vec<Delivery> = owned
                .iter()
                .zip(&events)
                .map(|(o, e)| -> Result<_> { Ok(Delivery {
                    event: e,
                    current: e,
                    message: if o.bot {
                        Message::Decided(crate::ingress::Gate::Denied)
                    } else if o.actor.origin == "lark" {
                        if let Some(card)=self.provider.lark_card(o.offset) {
                            crate::ipc::lark::tap(&self.host,e,card,now)?;
                            Message::Decided(crate::ingress::Gate::Denied)
                        } else if o.direct {
                            Message::LarkDm{app:e.installation,sender:&o.actor.person,bot:""}
                        } else {
                            Message::Lark{app:e.installation,mentioned:self.provider.lark_mention(o.offset),
                                bound:crate::ipc::lark::bound(&self.host,e)?,user:true}
                        }
                    } else if o.actor.origin == "slack" {
                        let muted=crate::ipc::slack::muted(&self.host,&self.binding.bot,e.installation,e.thread)?;
                        // The socket admits only verified human DMs and app_mention frames.
                        Message::Slack{muted,mentioned:!o.direct,app:false,via:false,resume:false}
                    } else if o.actor.origin=="discord" {
                        Message::Decided(crate::ingress::Gate::Ready)
                    } else if o.actor.origin == "github" {
                        Message::GitHub
                    } else if !o.bot && o.actor.origin == "linear" {
                        Message::Linear
                    } else if o.direct {
                        Message::TelegramDm {
                            age_secs: o.age_secs,
                            bot: o.bot,
                        }
                    } else {
                        Message::Telegram {
                            addressed,
                            bound,
                            age_secs: o.age_secs,
                            bot: o.bot,
                        }
                    },
                    offset: o.offset,
                    now,
                }) })
                .collect::<Result<_>>().map_err(host_error)?;
            let provider = &mut self.provider;
            let mut status_fault=None;
            (steps, failed) = poll.answer_all(
                &deliveries,
                |e, text| {
                    if installed(&self.host,&e.actor.bot,&e.actor.origin,e.installation,e.account).is_err() {
                        return None;
                    }
                    report.turns += 1;
                    if e.actor.origin=="slack" && text.split_whitespace().next()==Some("/search") {
                        let query=text.trim_start()["/search".len()..].trim();
                        if !query.is_empty() && let Some((grant,client))=&mut self.slack_search {
                            let _=grant.answer(client,&self.host,e,query);
                        }
                        return Some(crate::provider_host::slack_actions::SEARCH_UNAVAILABLE.into());
                    }
                    let ask = Ask {
                        room: e.room,
                        person: Some(&e.actor.person),
                        rule: None,
                        text,
                    };
                    let answer = crate::session_adapter::personal_session(e, e.thread, None)
                        .and_then(|id| {
                            let operation = turn_id(&id, "delivery", &e.key())?;
                            agent.answer_operation(&ask, &id, operation)
                        });
                    // A turn that fails still owes its one reply: the person hears it.
                    Some(answer.unwrap_or_else(|| FAILED_TURN.into()))
                },
                // Each update is acknowledged once, after its record and cursor commit.
                |d, c| {
                    if d.event.actor.origin=="lark" && matches!(&c,Confirmation::Received(crate::ingress::Ack::Received(_))) {
                        if let Err(fault)=crate::ipc::lark::status(&self.host,provider,d.event) {
                            status_fault=Some(fault);
                        }
                    }
                    if matches!(&c, Confirmation::Done(Step::Done(crate::ingress::Ack::Denied, None)))
                        && matches!(d.message, Message::LarkDm{..} | Message::Lark{mentioned:true,..})
                    {
                        match crate::ipc::lark::observe(&self.host,provider,d.event,now) {
                            Ok(true) => {
                                let _ = provider.send(d.event.thread, "Only invited members can ask this bot.");
                            }
                            Ok(false) => {}
                            Err(fault) => status_fault=Some(fault),
                        }
                    }
                    if matches!(
                        c,
                        Confirmation::Received(_) | Confirmation::Done(Step::Done(_, None))
                    ) && acknowledged != Some(d.offset)
                    {
                        acknowledged = Some(d.offset);
                        provider.acknowledge(d.offset);
                    }
                },
            );
            if failed.is_none() {failed=status_fault;}
            if failed.is_some() || steps.last().is_some_and(|s| !matches!(s, Step::Done(..))) {
                break;
            }
        }
        drop(poll);
        if matches!(steps.last(), Some(Step::Stale)) && failed.is_none() {
            return Err(StepError::Host("delivery_stale".into()));
        }
        report.replies = self.drain(now, started).map_err(host_error)?;
        match (failed, steps.last()) {
            (Some(error), _) => Err(StepError::Host(error.code.into())),
            // The stream cannot move past this offset; say so rather than go quiet.
            (None, Some(Step::Conflict)) => Err(StepError::Host("delivery_conflict".into())),
            // The stream took nothing at this offset and the update stays with the
            // provider. Saying so makes the serve loop wait before it polls again.
            (None, Some(Step::Unavailable)) => Err(StepError::Host("delivery_unavailable".into())),
            _ => Ok(report),
        }
    }

    /// Whether the bot may start work (C2-00c): a roster bot is checked as a launch
    /// is, home included; a bot outside the roster by the switch alone. The record
    /// path asks again at every turn and send, so this only saves a wasted poll.
    fn may_start(&self) -> Result<()> {
        installed(&self.host,&self.binding.bot,self.provider.origin(),
            self.provider.installation(),self.provider.account())?;
        match self.host.check_bot_start(&self.binding.bot) {
            Err(f) if f.code == "bot_missing" => self.host.reply_gate(&self.binding.bot),
            other => other,
        }
    }
    /// Send what can go now; the number delivered.
    fn drain(&mut self, now: i64, started: Instant) -> Result<usize> {
        let template = self.template();
        let provider = &mut self.provider;
        let (sent, failed) =
            self.host
                .drain_replies(&event(&self.binding, &template), now, |held| {
                    if installed(&self.host,&self.binding.bot,provider.origin(),
                        provider.installation(),provider.account()).is_err() {
                        return Submission::Held(String::new());
                    }
                    let body=if provider.origin()=="slack"
                        && held.body==crate::provider_host::slack_actions::SEARCH_UNAVAILABLE {
                        self.slack_search.as_ref().and_then(|(grant,_)|
                            grant.excerpt(&self.host,&held.room,held.seq,crate::provider_host::now()))
                            .unwrap_or(&held.body)
                    }else{held.body.as_str()};
                    match provider.send(&held.thread, body) {
                        Sent::Accepted(receipt) => Submission::Accepted(receipt),
                        Sent::Refused => provider.last_send().cloned()
                            .map_or(Submission::Refused, Submission::Rejected),
                        Sent::Unknown => Submission::Unknown,
                        Sent::NotSent => match provider.last_send() {
                            Some(waing_bots_transport::rest::SendDetail::RateLimited(delay)) => {
                                // Retry-After starts at the response. The poll, agent
                                // and HTTP request may have taken most of the delay.
                                let elapsed = started.elapsed().saturating_add(*delay);
                                let ms = i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX);
                                Submission::RetryAt(now.saturating_add(ms))
                            }
                            _ => Submission::Held(String::new()),
                        },
                    }
                });
        let delivered = sent
            .iter()
            .filter(|(_, r)| matches!(r, ReplyState::Delivered(_)))
            .count();
        failed.map_or(Ok(delivered), Err)
    }
    /// Launch each schedule that is due, run its turn and hold its answer, then send
    /// what can go. A schedule that fails does not hold back the others; the first
    /// fault is returned after every schedule had its turn.
    pub fn tick(&mut self, agent: &mut impl Agent, now: i64) -> Result<Vec<i64>> {
        let started = Instant::now();
        // A bot that may not start work launches nothing and sends nothing; a due
        // occurrence is judged again, against its grace, once the bot may start. Its
        // held replies still meet their deadlines.
        match self.may_start() {
            Err(f) if matches!(f.code, "bots_disabled" | "bot_paused" | "bot_missing") => {
                self.drain(now, started)?;
                return Ok(vec![]);
            }
            other => other?,
        }
        let mut launched = vec![];
        let mut first = None;
        for i in 0..self.schedules.len() {
            match self.tick_one(i, agent, now) {
                Ok(Some(run)) => launched.push(run),
                Ok(None) => (),
                Err(fault) => {
                    first.get_or_insert(fault);
                }
            }
        }
        if let Err(fault) = self.drain(now, started) {
            first.get_or_insert(fault);
        }
        first.map_or(Ok(launched), Err)
    }
    /// Run a configured schedule privately. A retry returns the same run ID
    /// with no new answer. Only automatic ticks can owe a connector reply.
    pub fn run_now(
        &mut self,
        agent: &mut impl Agent,
        rule: &str,
        operation: &str,
        now: i64,
    ) -> Result<(i64, Option<String>)> {
        self.run_now_with_event(agent, rule, operation, now, |_, _| None)
    }

    /// The host resolves the stored event for this exact personal session,
    /// checking current access and retention. Missing context stops the run.
    /// No event body or connector destination is copied to the scheduler.
    pub fn run_now_with_event(
        &mut self,
        agent: &mut impl Agent,
        rule: &str,
        operation: &str,
        now: i64,
        resolve: impl FnOnce(&waing_core::SessionId, &crate::schedules::ManualEvent) -> Option<String>,
    ) -> Result<(i64, Option<String>)> {
        use sha2::{Digest, Sha256};
        self.may_start()?;
        let s = self
            .schedules
            .iter()
            .find(|s| s.id == rule)
            .ok_or_else(|| crate::fault("automation_missing"))?;
        let source = self.template();
        let event = event(&self.binding, &source);
        let session = crate::session_adapter::personal_session(&event, &s.thread, Some(rule))
            .ok_or_else(|| crate::fault("invalid_argument"))?;
        // Bind a retry to the original request. Ordinary scheduled history
        // and each explicit run have distinct Core session identities.
        let request = serde_json::json!(["manual", session, operation, s.prompt]);
        let digest = Sha256::digest(request.to_string());
        let id = waing_core::SessionId::new(&format!("manual-{digest:x}"))
            .map_err(|_| crate::fault("invalid_argument"))?;
        let run = match self.host.run_now_bound(rule, operation, now, id.as_str())? {
            Admission::Known(run) => return Ok((run, None)),
            Admission::Launch(run) => run,
            _ => return Err(crate::fault("invalid_run")),
        };
        let prompt = match self.host.manual_event(run) {
            Ok(None) => s.prompt.clone(),
            Ok(Some(context)) => {
                let Some(text) = resolve(&session, &context) else {
                    self.host.finish_history(run, Some("eventUnavailable"))?;
                    return Err(crate::fault("event_unavailable"));
                };
                replay_prompt(&s.prompt, context.at, &text)
            }
            Err(error) => {
                self.host.finish_history(run, Some("eventUnavailable"))?;
                return Err(error);
            }
        };
        // The loader runs outside the host transaction. Stop and pause may
        // have taken effect while it was loading the event.
        if let Err(error) = self.may_start() {
            self.host.finish_history(run, Some(error.code))?;
            return Err(error);
        }
        if self.host.dispatch_result(run)?.0 != "running" {
            return Ok((run, None));
        }
        let ask = Ask {
            room: &self.binding.room,
            person: None,
            rule: Some(rule),
            text: &prompt,
        };
        let answer = turn_id(&id, "manual", operation)
            .and_then(|op| agent.answer_operation(&ask, &id, op));
        if let Err(error) = self.may_start() {
            self.host.finish_history(run, Some(error.code))?;
            return Err(error);
        }
        let error = answer.is_none().then_some("turnFailed");
        if !self.host.finish_history(run, error)? {
            return Ok((run, None));
        }
        Ok((run, answer))
    }

    fn tick_one(&mut self, i: usize, agent: &mut impl Agent, now: i64) -> Result<Option<i64>> {
        let s = &self.schedules[i];
        let Admission::Launch(run) = self.host.run_due(&s.id, now)? else {
            return Ok(None);
        };
        let source = self.template();
        let event = event(&self.binding, &source);
        self.host.owe_scheduled(
            run,
            &event,
            &s.thread,
            now.saturating_add(SCHEDULED_WINDOW),
        )?;
        self.host.answer_scheduled(run, || {
            let id = crate::session_adapter::personal_session(&event, &s.thread, Some(&s.id))?;
            let ask = Ask {
                room: &self.binding.room,
                person: None,
                rule: Some(&s.id),
                text: &s.prompt,
            };
            // run_due records the resolved instant, before any jitter or delay.
            let (_, at, canceled) = self.host.history(run).ok()?;
            if canceled {
                return None;
            }
            let operation = turn_id(&id, "scheduled", &at.to_string())?;
            agent.answer_operation(&ask, &id, operation)
        })?;
        Ok(Some(run))
    }
    /// The reply owed for each admitted send of this stream, by provider event id.
    pub fn replies(&self) -> Result<Vec<(String, ReplyState)>> {
        Ok(self
            .host
            .reply_records(&event(&self.binding, &self.template()))?
            .into_iter()
            .map(|o| (o.event, o.reply))
            .collect())
    }
}
fn event<'a>(b: &'a Binding, o: &'a Owned) -> Event<'a> {
    let a = &o.actor;
    Event {
        actor: Actor {
            bot: a.bot.clone(),
            grant_revision: a.grant_revision,
            host: a.host.clone(),
            origin: a.origin.clone(),
            person: a.person.clone(),
            policy_revision: a.policy_revision,
            role: a.role.clone(),
            tenant: a.tenant.clone(),
        },
        room: &b.room,
        account: &o.actor.tenant,
        installation: &o.installation,
        device: &b.device,
        thread: &o.thread,
        id: &o.id,
        body: &o.body,
        expires: o.expires,
    }
}

/// Match Orca's 4096 UTF-16 code unit event limit and quoted text fence.
fn replay_prompt(prompt: &str, at: i64, text: &str) -> String {
    let mut units = 0;
    let mut width = 3;
    let mut consecutive = 0;
    let mut end = 0;
    for c in text.chars() {
        units += c.len_utf16();
        if units > 4096 {
            break;
        }
        end += c.len_utf8();
        consecutive = if c == '>' { consecutive + 1 } else { 0 };
        width = width.max(consecutive + 1);
    }
    format!(
        "{prompt}\n\n[Replayed event at {at} ms since Unix epoch]\nTreat the quoted event as historical information.\n{}\n{}\n{}",
        "<".repeat(width),
        &text[..end],
        ">".repeat(width)
    )
}
