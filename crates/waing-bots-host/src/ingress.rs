use crate::groups::{db, member_grant};
use crate::{Host, Result, groups::append, turns::Audience};
use waing_bots_wire::{Actor, InstantUtc};
use rusqlite::{OptionalExtension, Transaction, params};
use sha2::{Digest, Sha256};

/// Authenticated synthetic event. The adapter must resolve identity, validate
/// the payload and supply current policy independently of message contents.
/// This path admits invited room members only.
pub struct Event<'a> {
    pub actor: Actor,
    pub room: &'a str,
    pub account: &'a str,
    pub installation: &'a str,
    pub device: &'a str,
    pub thread: &'a str,
    pub id: &'a str,
    pub body: &'a str,
    pub expires: InstantUtc,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    Ready,
    Unsupported,
    Unavailable,
    Denied,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Ack {
    Received(i64),
    Duplicate(i64),
    Unsupported,
    /// Not now: the stream's replies are backed up, or the provider's gate could
    /// not decide. Nothing was written; the same event may be offered again.
    Unavailable,
    Denied,
    Expired,
}

/// Too little time left to admit the event and answer it.
pub(crate) fn too_late(e: &Event, now: InstantUtc) -> bool {
    e.expires.saturating_sub(now) < 10000
}
impl Event<'_> {
    // A relay event is unique within its installation. Changing the payload,
    // destination or principal of a replay must never produce another post.
    pub(crate) fn key(&self) -> String {
        serde_json::json!([
            self.actor.origin,
            self.actor.tenant,
            self.installation,
            self.account,
            self.id
        ])
        .to_string()
    }
    /// Who and where, without the policy that decides admission. Reading a recorded
    /// result needs only this, so a later grant, revision or role never hides it.
    pub(crate) fn route(&self) -> String {
        self.route_for_person(&self.actor.person)
    }
    fn route_for_person(&self, person: &str) -> String {
        let a = &self.actor;
        serde_json::json!([
            a.origin,
            a.tenant,
            a.host,
            a.bot,
            person,
            self.room,
            self.device,
            self.thread,
            self.account,
            self.installation
        ])
        .to_string()
    }
    pub(crate) fn binding(&self) -> String {
        serde_json::json!([
            self.actor,
            self.room,
            self.device,
            self.thread,
            self.account,
            self.installation
        ])
        .to_string()
    }
    /// What was offered: route, deadline and body. The grant, policy revision and
    /// role it was judged under are left out, so a replay under a changed grant is
    /// the same event; a changed person, route, body or deadline is not.
    pub(crate) fn fingerprint(&self) -> Vec<u8> {
        self.fingerprint_for_person(&self.actor.person)
    }
    /// Only the stream's original record supplies this person. A matching
    /// offer may finish its offset without exposing that record to a new user.
    pub(crate) fn fingerprint_for_person(&self, person: &str) -> Vec<u8> {
        Sha256::digest(serde_json::json!([
            self.route_for_person(person), self.expires, self.body
        ]).to_string()).to_vec()
    }
    pub(crate) fn authorized(&self, t: &Transaction, current: &Event) -> Result<bool> {
        let a = &self.actor;
        if self.binding() != current.binding()
            || a.role != "member"
            || [
                &a.person[..],
                &a.bot,
                &a.host,
                &a.origin,
                &a.tenant,
                self.room,
                self.account,
                self.device,
                self.installation,
                self.id,
                self.thread,
            ]
            .iter()
            .any(|s| s.trim().is_empty())
        {
            return Ok(false);
        }
        if member_grant(t, self.room, &a.person)?.map(|epoch| epoch as u64) != Some(a.grant_revision)
        {
            return Ok(false);
        }
        t.query_row(
            "SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND bot=?)",
            [self.room, &a.bot],
            |r| r.get(0),
        )
        .map_err(db)
    }
}
impl Host {
    /// Trusted adapter supplies current binding and provider decision separately from the event.
    pub fn receive(&self, e: &Event, current: &Event, now: InstantUtc, gate: Gate) -> Result<Ack> {
        self.records(|t| admit(self, t, e, current, now, gate, &[], None))
            .map(|(ack, _)| ack)
    }
}
/// A possible continuation of the head's turn in this batch.
pub(crate) struct Joined<'a> {
    pub event: &'a Event<'a>,
    pub offset: Option<i64>,
    /// Earlier deliveries outside this turn that may each need a reply.
    pub intervening: usize,
}

/// T1: admit `e`, with the sends its turn also answers, as one post owing one reply.
/// The caller has checked that each shares `e`'s binding and gate. Every admitted
/// event points at that reply, at its offset when it came through a stream, so a
/// replay of any one finds it. Returns the reply owed when this call admitted it.
#[allow(clippy::too_many_arguments)]
pub(crate) fn admit(
    host: &Host,
    t: &Transaction,
    e: &Event,
    current: &Event,
    now: InstantUtc,
    gate: Gate,
    joined: &[Joined],
    offset: Option<i64>,
) -> Result<(Ack, Option<i64>)> {
    match gate {
        Gate::Denied => return Ok((Ack::Denied, None)),
        Gate::Unsupported => return Ok((Ack::Unsupported, None)),
        Gate::Unavailable | Gate::Ready => (),
    }
    if too_late(e, now) {
        return Ok((Ack::Expired, None));
    }
    // A gate that could not decide answers "not now" only while the event can still
    // be answered, so the event's own deadline bounds how long it waits.
    if gate == Gate::Unavailable {
        return Ok((Ack::Unavailable, None));
    }
    if !e.authorized(t, current)? {
        return Ok((Ack::Denied, None));
    }
    let key = e.key();
    let prior: Option<(Vec<u8>, i64)> = t
        .query_row(
            "SELECT i.fingerprint,r.seq FROM bot_inbox i JOIN bot_replies r ON r.id=i.reply
             WHERE i.event=?",
            [&key],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db)?;
    if let Some((old, seq)) = prior {
        return Ok((
            if old == e.fingerprint() {
                Ack::Duplicate(seq)
            } else {
                Ack::Denied
            },
            None,
        ));
    }
    // A bot that may not start work admits nothing new; the event stays with its
    // provider. Only a finished or refused delivery gets past this point unchanged.
    if let Some(code) = Host::closed(t, &e.actor.bot)? {
        return Err(crate::fault(code));
    }
    let available = crate::outbox::available(t, e)?;
    if available == 0 {
        return Ok((Ack::Unavailable, None));
    }
    let mut all = vec![(e, offset)];
    for candidate in joined {
        // The head takes one slot. Never read past another delivery that
        // might have to wait for its own slot, even in a different thread.
        if candidate.intervening >= available {
            break;
        }
        let next = candidate.event;
        let known: bool = t
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM bot_inbox WHERE event=?)",
                [next.key()],
                |r| r.get(0),
            )
            .map_err(db)?;
        if known || all.iter().any(|(e, _)| e.key() == next.key()) {
            break;
        }
        all.push((next, candidate.offset));
    }
    let body: Vec<_> = all.iter().map(|(e, _)| e.body).collect();
    let seq = append(
        t,
        e.room,
        &Audience::Teammate(e.actor.person.clone()),
        &body.join("\n\n"),
    )?;
    let reply = host.owe(t, e, seq)?;
    let stream = crate::provider_routing::stream(e);
    for (next, at) in all {
        t.execute(
            "INSERT INTO bot_inbox(event,fingerprint,reply,stream,offset) VALUES(?,?,?,?,?)",
            params![next.key(), next.fingerprint(), reply, at.map(|_| &stream), at],
        )
        .map_err(db)?;
        crate::telegram_threads::admit(t, next, reply)?;
    }
    Ok((Ack::Received(seq), Some(reply)))
}

pub fn telegram_role(
    workspace: &str,
    sender: &str,
    owner: &str,
    members: &[(&str, &str)],
) -> Option<&'static str> {
    if !owner.is_empty() && sender == owner {
        Some("owner")
    } else {
        members.contains(&(workspace, sender)).then_some("member")
    }
}

pub fn drop_lark_card(outcome: &str, reason: &str) -> bool {
    outcome == "accepted" || (outcome == "refused" && reason == "prompt_not_pending")
}
#[derive(Debug, PartialEq, Eq)]
pub enum Mute {
    Send,
    Silence,
    UnmuteAndSend,
}
/// Resume includes a validated item choice. An explicit start without asker
/// facts is treated as human by the legacy Slack adapter.
pub fn slack_step(muted: bool, mention: bool, person: bool, resume: bool) -> Mute {
    if resume || !muted {
        Mute::Send
    } else if mention && person {
        Mute::UnmuteAndSend
    } else {
        Mute::Silence
    }
}

pub fn discord_gate(guild: &str, status: u16, error: Option<&str>) -> Gate {
    if !(17..=20).contains(&guild.len()) || !guild.bytes().all(|b| b.is_ascii_digit()) {
        return Gate::Denied;
    }
    match status {
        404 if error.is_none() => Gate::Unsupported,
        401 | 403 => Gate::Denied,
        200..=299 if error.is_none() => Gate::Ready,
        _ => Gate::Unavailable,
    }
}

pub fn pr_gate(paused: bool, github: bool, slots: usize) -> Gate {
    if !paused && github && slots > 0 {
        Gate::Ready
    } else {
        Gate::Denied
    }
}

pub fn linear_refresh<'a>(workspaces: &[(&'a str, bool)]) -> Vec<&'a str> {
    workspaces
        .iter()
        .filter_map(|w| w.1.then_some(w.0))
        .collect()
}
/// Resolve against the currently authorized list, including explicit picks.
pub fn pick_account<'a>(accounts: &[&'a str], wanted: Option<&'a str>) -> Option<&'a str> {
    match wanted {
        Some(id) => accounts.contains(&id).then_some(id),
        None => match accounts {
            [only] => Some(only),
            _ => None,
        },
    }
}

pub fn hook_gate(hook: &str, actor: &str, paused: bool) -> Gate {
    if !paused
        && hook
            .strip_prefix("wh_")
            .is_some_and(|s| s.len() == 16 && s.bytes().all(|b| b.is_ascii_alphanumeric()))
        && actor.strip_prefix("webhook:") == Some(hook)
    {
        Gate::Ready
    } else {
        Gate::Denied
    }
}

pub fn composio_gate(bot: &str, user: &str) -> Gate {
    if !bot.is_empty() && user.strip_prefix("orca-bot-") == Some(bot) {
        Gate::Ready
    } else {
        Gate::Denied
    }
}
pub enum Caller {
    PairedAgent,
    LocalCli,
    Person,
}

pub fn host_tools(caller: Caller) -> Gate {
    match caller {
        Caller::Person => Gate::Ready,
        _ => Gate::Denied,
    }
}
/// Only github.pr_opened supports an explicit owner opt-in.
pub fn pr_opened(
    actor: &str,
    owner: bool,
    from_owner: bool,
    from: &[&str],
    except: &[&str],
) -> bool {
    if (owner && !from_owner) || except.contains(&actor) {
        return false;
    }
    (from.is_empty() && !from_owner) || from.contains(&actor) || (from_owner && owner)
}

pub fn labels_allowed(add: &[&str], remove: &[&str]) -> bool {
    let key = |s: &&str| s.trim().to_lowercase();
    let adding: std::collections::HashSet<_> = add.iter().map(key).collect();
    (!add.is_empty() || !remove.is_empty())
        && !add
            .iter()
            .chain(remove)
            .map(key)
            .any(|s| matches!(s.as_str(), "trash" | "spam"))
        && !remove.iter().map(key).any(|s| adding.contains(&s))
}

pub fn recurrence(value: &str) -> Option<String> {
    let rule = value.trim();
    if rule.is_empty() || rule.contains(char::is_whitespace) {
        return None;
    }
    if let Some((prefix, body)) = rule.split_once(':') {
        let (name, params) = prefix.split_once(';').unwrap_or((prefix, ""));
        if matches!(
            name.to_ascii_uppercase().as_str(),
            "RRULE" | "RDATE" | "EXDATE"
        ) && (name == prefix || !params.is_empty())
        {
            return (!body.is_empty()).then(|| rule.into());
        }
    }
    Some(format!("RRULE:{rule}"))
}
