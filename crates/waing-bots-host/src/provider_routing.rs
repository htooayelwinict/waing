//! Offline routing of authenticated member text. The synthetic adapter resolves
//! identities, app membership, thread bindings, pause state and provider facts.
//! No provider credentials or network transport belong here.
use crate::groups::db;
use crate::ingress::{Joined, Mute, admit, slack_step};
use crate::{
    Host, Result,
    ingress::{Ack, Event, Gate, too_late},
    outbox::{Reply, Submission, read, record_of},
};
use rusqlite::{OptionalExtension, params};
use serde_json::json;

/// Telegram and Lark variants without a Dm suffix represent group messages.
/// Slack mute state belongs to the adapter for the bound thread.

#[derive(Clone, Copy, Debug)]
pub enum Message<'a> {
    /// The transport has checked the repository or issue and the human author.
    GitHub,
    Linear,
    TelegramDm {
        age_secs: u64,
        bot: bool,
    },
    LarkDm {
        app: &'a str,
        sender: &'a str,
        bot: &'a str,
    },
    Telegram {
        addressed: bool,
        bound: bool,
        age_secs: u64,
        bot: bool,
    },
    Lark {
        app: &'a str,
        mentioned: bool,
        bound: bool,
        user: bool,
    },
    Slack {
        muted: bool,
        mentioned: bool,
        app: bool,
        via: bool,
        resume: bool,
    },
    /// The adapter's own provider decision, as `Host::receive` takes it: for a
    /// provider whose gate needs a lookup that can fail for now, such as
    /// `ingress::discord_gate`. An empty body is still refused.
    Decided(Gate),
}
#[derive(Clone, Copy)]
pub struct Delivery<'a> {
    /// Exactly as first offered, also on a replay. A changed event is a conflict.
    pub event: &'a Event<'a>,
    /// The same route with the grant, revision and role that hold now.
    pub current: &'a Event<'a>,
    /// Read from saved state. Save a thread's unmute before handing over the mention
    /// that lifts it, so a restart does not silence the messages behind it.
    pub message: Message<'a>,
    pub offset: i64,
    pub now: i64,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Done(Ack, Option<Reply>),
    Deferred,
    /// The stream cannot take the event now: its replies are backed up, or the
    /// provider's gate could not decide. Nothing was written, the cursor did not
    /// move and the provider was not told. Offer the same event again later.
    Unavailable,
    Stale,
    Conflict,
}
impl Message<'_> {
    fn needs_thread_check(self, e: &Event) -> bool {
        matches!(self, Self::Telegram { bound: true, .. }) && e.thread.starts_with('-')
    }
    fn unmutes(self, e: &Event) -> bool {
        matches!(
            self,
            Self::Slack {
                muted: true,
                resume: false,
                ..
            }
        ) && self.gate(e) == Gate::Ready
    }
    fn gate(self, e: &Event) -> Gate {
        if let Self::Decided(gate) = self {
            return if gate == Gate::Ready && e.body.trim().is_empty() {
                Gate::Denied
            } else {
                gate
            };
        }
        let allowed = match (e.actor.origin.as_str(), self) {
            ("github", Self::GitHub) | ("linear", Self::Linear) => true,
            ("telegram", Self::TelegramDm { age_secs, bot }) => {
                !bot && age_secs <= 86_400 && e.body.trim() != "/start"
            }
            ("lark", Self::LarkDm { app, sender, bot }) => {
                app == e.installation && sender != bot && sender == e.actor.person
            }
            (
                "telegram",
                Self::Telegram {
                    addressed,
                    bound,
                    age_secs,
                    bot,
                },
            ) => !bot && age_secs <= 1_800 && (addressed || bound),
            (
                "lark",
                Self::Lark {
                    app,
                    mentioned,
                    bound,
                    user,
                },
            ) => user && app == e.installation && (mentioned || bound),
            (
                "slack",
                Self::Slack {
                    muted,
                    mentioned,
                    app,
                    via,
                    resume,
                },
            ) => slack_step(muted, mentioned, !app && !via, resume) != Mute::Silence,
            _ => false,
        };
        if allowed && !e.body.trim().is_empty() {
            Gate::Ready
        } else {
            Gate::Denied
        }
    }
}
fn same_thread(a: &Event, b: &Event) -> bool {
    (a.room, a.thread) == (b.room, b.thread)
}
/// Sends right behind `head` in its thread that its turn also answers, with their
/// offsets. Anything else in the thread ends the run, except a late send, which is
/// refused on its own.
fn joining<'a>(head: &Delivery, rest: &[Delivery<'a>]) -> Vec<Joined<'a>> {
    let resumes = |m| matches!(m, Message::Slack { resume: true, .. });
    let mut later = vec![];
    if resumes(head.message) || matches!(head.message, Message::GitHub | Message::Linear) {
        return later;
    }
    for (index, d) in rest.iter().enumerate() {
        let e = d.event;
        // An undecided gate blocks the entire stream, including lookahead
        // from a different thread. A late event will be refused on its own.
        let gate = d.message.gate(e);
        if gate == Gate::Unavailable && !too_late(e, d.now) {
            break;
        }
        if !same_thread(e, head.event) {
            continue;
        }
        if d.message.needs_thread_check(e)
            || e.binding() != head.event.binding()
            || e.binding() != d.current.binding()
            || resumes(d.message)
            || gate != Gate::Ready
        {
            break;
        }
        if !too_late(e, head.now) {
            later.push(Joined {
                event: e,
                offset: Some(d.offset),
                intervening: index - later.len(),
            });
        }
    }
    later
}
pub(crate) fn stream(e: &Event) -> String {
    let a = &e.actor;
    json!([
        a.origin,
        a.tenant,
        a.host,
        a.bot,
        e.account,
        e.installation,
        e.device
    ])
    .to_string()
}

/// How a stream's offsets advance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Order {
    /// Relay sequence numbers: each offset follows the last, and a gap waits.
    Contiguous,
    /// Provider positions such as Telegram update ids: the provider offers
    /// everything after the acknowledged one, so a gap is normal.
    Increasing,
}
/// One delivery's work once its event is admitted.
enum Work<'f> {
    /// The callback may send: the intent is saved before it runs.
    Handoff(&'f mut dyn FnMut(&Event) -> Submission),
    /// The callback runs the turn on the admitted text and returns the answer,
    /// which is held for drain_replies.
    Turn(&'f mut dyn FnMut(&Event, &str) -> Option<String>),
}
/// What the admission transaction found.
enum Found {
    Stale,
    Deferred,
    Conflict,
    /// Not now: nothing was written and the cursor stays.
    Unavailable,
    /// Already recorded: report it, acknowledge it again, run nothing.
    Recorded(Ack, Reply),
    /// Finished here: admitted (with the reply it owes) or refused at the gate.
    Fresh(Ack, Option<i64>),
}
/// A stream's lease. Its cursor and the reply records live in the host database,
/// and admission, record and cursor commit together, so a provider acknowledgement
/// that follows the commit can never get ahead of them.
pub struct Poll<'a> {
    host: &'a Host,
    key: String,
    epoch: i64,
    order: Order,
    pub(crate) slack_sources: std::collections::HashMap<i64,crate::provider_host::slack_actions::Source>,
}
impl<'a> Poll<'a> {
    /// Take the stream's lease when the last holder's deadline has passed.
    pub fn claim(
        host: &'a Host,
        e: &Event,
        order: Order,
        now: i64,
        until: i64,
    ) -> Result<Option<Self>> {
        if until <= now {
            return Ok(None);
        }
        Self::lease(host, e, order, now, until, false)
    }
    /// Take the stream's lease whatever its deadline, fencing any older holder. The
    /// open Host holds its directory's exclusive lock, so no other process polls it.
    pub fn take(host: &'a Host, e: &Event, order: Order, now: i64, until: i64) -> Result<Self> {
        Self::lease(host, e, order, now, until.max(now.saturating_add(1)), true)?
            .ok_or_else(|| crate::fault("storage_error"))
    }
    fn lease(
        host: &'a Host,
        e: &Event,
        order: Order,
        now: i64,
        until: i64,
        force: bool,
    ) -> Result<Option<Self>> {
        let key = stream(e);
        let epoch = host.records(|t| {
            t.query_row(
                "INSERT INTO bot_streams(stream,epoch,deadline) VALUES(?1,1,?2)
                 ON CONFLICT(stream) DO UPDATE SET epoch=epoch+1,deadline=?2
                 WHERE deadline<=?3 OR ?4 RETURNING epoch",
                params![key, until, now, force],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)
        })?;
        Ok(epoch.map(|epoch| Self {
            host,
            key,
            epoch,
            order,
            slack_sources: Default::default(),
        }))
    }
    pub fn cursor(&self) -> Result<i64> {
        self.host.records(|t| {
            t.query_row(
                "SELECT cursor FROM bot_streams WHERE stream=? AND epoch=?",
                params![self.key, self.epoch],
                |r| r.get(0),
            )
            .map_err(db)
        })
    }
    /// The last offset finished here, if any: what a provider that is acknowledged
    /// by its next poll is told.
    pub fn acknowledged(&self) -> Result<Option<i64>> {
        Ok(self.cursor()?.checked_sub(1).filter(|o| *o >= 0))
    }
    /// Deliver one event with a hand-off that may send.
    pub fn deliver(&mut self, d: Delivery, handoff: impl FnOnce() -> Submission) -> Result<Step> {
        self.with_ack(d, handoff, |_| ())
    }
    /// As deliver, telling the provider on receipt once the record and the cursor
    /// are saved (Received), and again once the reply's outcome is saved (Done). A
    /// lost acknowledgement makes the provider offer it again, which is answered from
    /// the record. Both callbacks run outside every transaction.
    pub fn with_ack(
        &mut self,
        d: Delivery,
        handoff: impl FnOnce() -> Submission,
        mut ack: impl FnMut(Confirmation<'_>),
    ) -> Result<Step> {
        // A delivery hands off at most once.
        let mut once = Some(handoff);
        let mut handoff = |_: &Event| once.take().map_or(Submission::Unknown, |f| f());
        self.pick_up(d, &[], Work::Handoff(&mut handoff), &mut ack)
    }
    /// One poll's answer, in offset order, with hand-offs that may send. See run.
    pub fn deliver_all(
        &mut self,
        batch: &[Delivery],
        mut handoff: impl FnMut(&Event) -> Submission,
    ) -> (Vec<Step>, Option<waing_bots_wire::Fault>) {
        self.run(batch, Work::Handoff(&mut handoff), &mut |_, _| ())
    }
    /// One poll's answer, in offset order, running one turn per admitted send and
    /// holding its answer for drain_replies. `ack` hears each delivery's
    /// confirmations, all after the commits they report.
    pub fn answer_all(
        &mut self,
        batch: &[Delivery],
        mut turn: impl FnMut(&Event, &str) -> Option<String>,
        mut ack: impl FnMut(&Delivery, Confirmation<'_>),
    ) -> (Vec<Step>, Option<waing_bots_wire::Fault>) {
        self.run(batch, Work::Turn(&mut turn), &mut ack)
    }
    /// Sends of one person that waited together in a thread run as a single turn
    /// with a single reply, and each reports that turn's result. A mention admitted
    /// here unmutes its thread for everything behind it; a replay never does, since
    /// the saved mute state in each delivery decides. Offsets below the cursor are
    /// finished: each the stream can answer is confirmed again, for a provider that
    /// lost the first acknowledgement. A conflict or lost lease stops the batch, including
    /// below the cursor. Stops at the first
    /// delivery the stream did not move past, such as one it cannot take now
    /// (Unavailable): nothing behind it is offered to the host before it. An error
    /// comes with the steps finished before it.
    fn run(
        &mut self,
        batch: &[Delivery],
        mut work: Work<'_>,
        ack: &mut dyn FnMut(&Delivery, Confirmation<'_>),
    ) -> (Vec<Step>, Option<waing_bots_wire::Fault>) {
        let mut steps = vec![];
        let cursor = match self.cursor() {
            Ok(cursor) => cursor,
            Err(fault) => return (steps, Some(fault)),
        };
        let (finished, mut waiting): (Vec<Delivery>, Vec<Delivery>) =
            batch.iter().partition(|d| d.offset < cursor);
        for d in finished {
            // Below the cursor pick_up only reads and confirms; no work can start.
            let this = match &mut work {
                Work::Handoff(f) => Work::Handoff(&mut **f),
                Work::Turn(f) => Work::Turn(&mut **f),
            };
            match self.pick_up(d, &[], this, &mut |c| ack(&d, c)) {
                Ok(Step::Done(..)) => {}
                Ok(blocked) => {
                    steps.push(blocked);
                    return (steps, None);
                }
                Err(fault) => return (steps, Some(fault)),
            }
        }
        while !waiting.is_empty() {
            let d = waiting.remove(0);
            // The batch was read before this mention lifted the thread's mute.
            let mut unmuted = waiting.clone();
            if d.message.unmutes(d.event) {
                for next in &mut unmuted {
                    if let Message::Slack { muted, .. } = &mut next.message {
                        *muted &= !same_thread(next.event, d.event);
                    }
                }
            }
            // Nothing past a missing offset may reach the host before what is missing.
            let mut prev = d.offset;
            let unbroken = unmuted
                .iter()
                .take_while(|next| {
                    let follows = match self.order {
                        Order::Contiguous => prev.checked_add(1) == Some(next.offset),
                        Order::Increasing => next.offset > prev,
                    };
                    prev = next.offset;
                    follows
                })
                .count();
            let later = joining(&d, &unmuted[..unbroken]);
            let this = match &mut work {
                Work::Handoff(f) => Work::Handoff(&mut **f),
                Work::Turn(f) => Work::Turn(&mut **f),
            };
            let step = match self.pick_up(d, &later, this, &mut |c| ack(&d, c)) {
                Ok(step) => step,
                Err(fault) => return (steps, Some(fault)),
            };
            let moved = if matches!(step, Step::Done(..)) {
                match self.cursor() {
                    Ok(position) => Some(position) == d.offset.checked_add(1),
                    Err(fault) => {
                        steps.push(step);
                        return (steps, Some(fault));
                    }
                }
            } else { false };
            if matches!(step, Step::Done(Ack::Received(_), _)) {
                waiting = unmuted;
            }
            steps.push(step);
            if !moved {
                break;
            }
        }
        (steps, None)
    }
    fn pick_up(
        &mut self,
        d: Delivery,
        later: &[Joined],
        work: Work<'_>,
        ack: &mut dyn FnMut(Confirmation<'_>),
    ) -> Result<Step> {
        let e = d.event;
        if stream(e) != self.key {
            return Ok(Step::Stale);
        }
        let host = self.host;
        let found = host.records(|t| {
            let Some(cursor) = t
                .query_row(
                    "SELECT cursor FROM bot_streams WHERE stream=? AND epoch=? AND deadline>?",
                    params![self.key, self.epoch, d.now],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
                .map_err(db)?
            else {
                return Ok(Found::Stale);
            };
            let next = match self.order {
                Order::Contiguous => d.offset == cursor,
                Order::Increasing => d.offset >= cursor,
            };
            if d.offset > cursor && !next {
                return Ok(Found::Deferred);
            }
            let advance = || {
                t.execute(
                    "UPDATE bot_streams SET cursor=? WHERE stream=?",
                    params![d.offset.saturating_add(1), self.key],
                )
                .map(drop)
                .map_err(db)
            };
            // An event already admitted at this offset: the record answers it.
            let at: Option<(String, Vec<u8>, i64, i64, Option<String>)> = t
                .query_row(
                    "SELECT i.event,i.fingerprint,r.id,r.seq,r.person FROM bot_inbox i
                     JOIN bot_replies r ON r.id=i.reply WHERE i.stream=? AND i.offset=?",
                    params![self.key, d.offset],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()
                .map_err(db)?;
            if let Some((key, fingerprint, id, seq, person)) = at {
                if key != e.key() { return Ok(Found::Conflict); }
                if fingerprint != e.fingerprint() {
                    // A joined offset may already be admitted when the host dies
                    // during the head turn. A changed local mapping cannot inherit
                    // the old principal's result. All other bytes must still match.
                    if person.as_deref().is_none_or(|p| p == e.actor.person
                        || e.fingerprint_for_person(p) != fingerprint) {
                        return Ok(Found::Conflict);
                    }
                    if next { advance()?; }
                    return Ok(Found::Fresh(Ack::Denied, None));
                }
                if next {
                    advance()?;
                }
                // Only the route that admitted the event may read its result.
                if e.route() != d.current.route() {
                    return Ok(Found::Fresh(Ack::Denied, None));
                }
                return Ok(Found::Recorded(Ack::Duplicate(seq), read(t, id)?));
            }
            if !next {
                // Below the cursor with nothing admitted at this offset: the stream is
                // past it. An event admitted elsewhere reads its record. Anything else
                // admits nothing now: it was refused when it was offered, or, on a
                // stream whose offsets only grow, it can no longer be new.
                return Ok(match record_of(t, e)? {
                    Some(r) if e.route() == d.current.route() => {
                        Found::Recorded(Ack::Duplicate(r.seq), read(t, r.id)?)
                    }
                    _ => Found::Fresh(Ack::Denied, None),
                });
            }
            // Bridge lookup selects the destination. Only this transaction can
            // decide if a continuation still has a live, retained binding.
            let mut message=d.message;
            let managed=matches!(message,Message::Slack {..}) && e.actor.origin=="slack"
                && crate::store::has_table(t,"slack_installations")?;
            if let Message::Slack{ref mut muted,..}=message && managed {
                *muted=crate::ipc::slack::current_mute(t,e)?;
            }
            let mut gate = message.gate(e);
            if gate == Gate::Ready && d.message.needs_thread_check(e)
                && crate::telegram_threads::lookup(t, e, e.thread, None)?.is_none()
            {
                gate = Gate::Denied;
            }
            // Each managed Slack envelope has its own files and action targets.
            let later=if managed { &[][..] } else { later };
            let (got, owed) = admit(host, t, e, d.current, d.now, gate, later, Some(d.offset))?;
            if managed && matches!(got,Ack::Received(_)) {
                if let Some(source)=self.slack_sources.get(&d.offset) {
                    source.record(t,e)?;
                    crate::ipc::slack::mirror::opened(t,e)?;
                }
                if message.unmutes(e) {crate::ipc::slack::unmute(t,e)?;}
            }
            if got == Ack::Unavailable {
                // Not a refusal, so not finished: the event stays with its provider,
                // and so does everything behind it on this stream.
                return Ok(Found::Unavailable);
            }
            advance()?;
            if let Ack::Duplicate(_) = got {
                // Admitted earlier at another offset or by a plain receive.
                let id: i64 = t
                    .query_row("SELECT reply FROM bot_inbox WHERE event=?", [e.key()], |r| {
                        r.get(0)
                    })
                    .map_err(db)?;
                return Ok(Found::Recorded(got, read(t, id)?));
            }
            Ok(Found::Fresh(got, owed))
        })?;
        let step = match found {
            Found::Stale => return Ok(Step::Stale),
            Found::Deferred => return Ok(Step::Deferred),
            Found::Conflict => return Ok(Step::Conflict),
            Found::Unavailable => return Ok(Step::Unavailable),
            Found::Recorded(got, reply) => {
                ack(Confirmation::Received(&got));
                Step::Done(got, Some(reply))
            }
            Found::Fresh(got @ Ack::Received(_), Some(_)) => {
                ack(Confirmation::Received(&got));
                let reply = match work {
                    Work::Handoff(f) => host.submit(e, d.current, d.now, || f(e))?,
                    Work::Turn(f) => host.answer(e, d.current, d.now, |text| f(e, text))?,
                };
                Step::Done(got, Some(reply))
            }
            Found::Fresh(got, _) => Step::Done(got, None),
        };
        ack(Confirmation::Done(&step));
        Ok(step)
    }
}
pub enum Confirmation<'a> {
    Received(&'a Ack),
    Done(&'a Step),
}
