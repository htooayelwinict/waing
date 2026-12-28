//! Row 02 proposals: a new bot proposed before it exists, by another bot's offer card or by a
//! template, held until its owner confirms it, and made once however often it is confirmed.
//!
//! Ported from Orca 3036a454: `src/main/bots/bot-offer-creation.ts` (one bot per card on this
//! computer), `src/main/bots/bot-remote-offer-journal.ts` (the proposer's reservation for
//! another computer and its settlement), `src/main/bots/bot-remote-offer-creation.ts` (the
//! destination's journal) and `src/main/runtime/rpc/methods/bots-remote-offers.ts` (owner-only,
//! bound to this installation and to the reviewed details).
//!
//! A proposal makes no bot, no home and no record beyond itself until the owner confirms the
//! digest they reviewed. The owner relays a remote proposal's reservation and receipt between
//! the two computers; the paired transport that would carry them is row 20's.

use crate::groups::{db, owner};
use crate::imports::{
    AGENTS, Expected, Imported, MASCOTS, Making, applying, read_package, sha256, url_safe_id,
    valid_bot_name,
};
use crate::{Host, Result, fault, turns::Audience};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};

mod cards;
pub mod paired;

const DDL: &str = "
    CREATE TABLE IF NOT EXISTS bot_offers(proposer TEXT NOT NULL,offer TEXT NOT NULL,
        digest TEXT NOT NULL,body TEXT NOT NULL,expires INTEGER NOT NULL,
        state TEXT NOT NULL DEFAULT 'open',bot TEXT,PRIMARY KEY(proposer,offer));
    CREATE TABLE IF NOT EXISTS offer_sources(proposer TEXT NOT NULL,offer TEXT NOT NULL,
        reservation TEXT NOT NULL,result TEXT,result_bot TEXT,PRIMARY KEY(proposer,offer));
    CREATE TABLE IF NOT EXISTS offer_destinations(key TEXT PRIMARY KEY,reservation TEXT NOT NULL,
        state TEXT NOT NULL,bot TEXT);
    CREATE TABLE IF NOT EXISTS offer_installation(one INTEGER PRIMARY KEY CHECK(one=1),
        id TEXT NOT NULL);";

/// Open proposals one bot may hold at a time.
const MAX_OPEN_PER_PROPOSER: i64 = 32;
/// The furthest ahead a proposal may expire.
const MAX_LIFETIME_MS: i64 = 30 * 24 * 60 * 60 * 1000;

/// What the proposing bot or template asks for. The new bot's SOUL.md starts from it.
#[derive(Clone, Copy, Debug)]
pub struct Proposal<'a> {
    pub name: &'a str,
    /// One sentence: what the bot is for.
    pub purpose: &'a str,
    /// The agent the card asks for; absent, `claude`.
    pub agent: Option<&'a str>,
    pub mascot: Option<&'a str>,
    /// A built-in template's id: its package is applied when the owner confirms.
    pub template: Option<&'a str>,
    /// Unanswered by then, the proposal expires and makes nothing.
    pub expires: i64,
}

/// The details a remote proposal makes the bot with on the other computer.
#[derive(Clone, Copy, Debug)]
pub struct RemoteCreate<'a> {
    pub name: &'a str,
    pub agent: &'a str,
    pub purpose: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferView {
    /// `open`, `created`, `cancelled` or `expired`.
    pub state: &'static str,
    /// What the owner reviews and confirms.
    pub digest: String,
    pub name: String,
    pub purpose: String,
    pub agent: String,
    pub template: Option<String>,
    pub mascot: Option<String>,
    pub expires: i64,
    pub bot: Option<String>,
    /// Reserved for another computer, which then makes it.
    pub reserved_for: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reservation {
    pub proposer: String,
    pub offer: String,
    pub source: String,
    pub destination: String,
    pub attempt: String,
    pub digest: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OfferResult {
    Created(String),
    Deleted(String),
    Abandoned,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OfferReceipt {
    pub reservation: Reservation,
    pub result: OfferResult,
}

fn proposal_digest(p: &Proposal) -> String {
    sha256(
        waing_bots_wire::canonical(
            &json!({"name": p.name, "purpose": p.purpose, "agent": p.agent, "mascot": p.mascot,
            "template": p.template, "expires": p.expires}),
        )
        .as_bytes(),
    )
}

fn create_digest(c: &RemoteCreate) -> String {
    sha256(
        waing_bots_wire::canonical(&json!({"name": c.name, "agent": c.agent, "purpose": c.purpose}))
            .as_bytes(),
    )
}

fn check_create(c: &RemoteCreate) -> Result<()> {
    if !valid_bot_name(c.name)
        || !AGENTS.contains(&c.agent)
        || c.purpose.encode_utf16().count() > 1000
    {
        return Err(fault("invalid_request"));
    }
    Ok(())
}

fn reservation_json(r: &Reservation) -> String {
    json!([
        r.proposer,
        r.offer,
        r.source,
        r.destination,
        r.attempt,
        r.digest
    ])
    .to_string()
}

fn reservation_from(text: &str) -> Result<Reservation> {
    let parts: Vec<String> = serde_json::from_str(text).map_err(|_| fault("storage_error"))?;
    let [proposer, offer, source, destination, attempt, digest] =
        <[String; 6]>::try_from(parts).map_err(|_| fault("storage_error"))?;
    Ok(Reservation {
        proposer,
        offer,
        source,
        destination,
        attempt,
        digest,
    })
}

struct Row {
    digest: String,
    body: Value,
    expires: i64,
    state: String,
    bot: Option<String>,
}

fn row(t: &Transaction, proposer: &str, offer: &str) -> Result<Option<Row>> {
    let saved=t.query_row(
        "SELECT digest,body,expires,state,bot FROM bot_offers WHERE proposer=? AND offer=?",
        [proposer, offer],
        |r| {
            Ok(Row {
                digest: r.get(0)?,
                body: serde_json::from_str(&r.get::<_, String>(1)?).unwrap_or(Value::Null),
                expires: r.get(2)?,
                state: r.get(3)?,
                bot: r.get(4)?,
            })
        },
    )
    .optional()
    .map_err(db)?;
    if let Some(item)=&saved {
        let mut fields=item.body.clone();
        let body=fields.as_object_mut().ok_or_else(||fault("proposal_changed"))?;
        body.insert("expires".into(),json!(item.expires));
        if sha256(waing_bots_wire::canonical(&fields).as_bytes())!=item.digest {
            return Err(fault("proposal_changed"));
        }
    }
    Ok(saved)
}

fn source_row(
    t: &Transaction,
    proposer: &str,
    offer: &str,
) -> Result<Option<(Reservation, Option<OfferResult>)>> {
    let found: Option<(String, Option<String>, Option<String>)> = t
        .query_row(
            "SELECT reservation,result,result_bot FROM offer_sources WHERE proposer=? AND offer=?",
            [proposer, offer],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db)?;
    found
        .map(|(text, result, bot)| {
            let result = match (result.as_deref(), bot) {
                (Some("created"), Some(bot)) => Some(OfferResult::Created(bot)),
                (Some("deleted"), Some(bot)) => Some(OfferResult::Deleted(bot)),
                _ => None,
            };
            Ok((reservation_from(&text)?, result))
        })
        .transpose()
}

fn bot_in_roster(t: &Transaction, bot: &str) -> Result<bool> {
    t.query_row("SELECT EXISTS(SELECT 1 FROM bots WHERE id=?)", [bot], |r| {
        r.get(0)
    })
    .map_err(db)
}

fn state_name(state: &str) -> &'static str {
    match state {
        "created" => "created",
        "cancelled" => "cancelled",
        "expired" => "expired",
        _ => "open",
    }
}

/// A short fixed-length key for the make-once journal and its operation ids.
fn key(kind: &str, parts: &[&str]) -> String {
    format!("{kind}:{}", &sha256(parts.join("\0").as_bytes())[..32])
}

// Public callers supply their own timestamp. The live owner panel instead
// samples after acquiring the import lock and again before publication.
#[derive(Clone, Copy)]
enum Confirmation<'a> {
    At(i64),
    Local(&'a dyn Fn() -> i64),
}

impl Confirmation<'_> {
    fn now(self) -> i64 {
        match self {
            Self::At(at) => at,
            Self::Local(clock) => clock(),
        }
    }
}

impl Host {
    /// This installation, as a remote proposal names its source and destination: a random id
    /// of its own, kept with the roster, so nothing that binds local clients leaves the computer.
    pub fn installation_id(&self) -> Result<String> {
        self.with_tables(DDL, |t| {
            t.execute(
                "INSERT OR IGNORE INTO offer_installation VALUES(1,lower(hex(randomblob(16))))",
                [],
            )
            .map_err(db)?;
            t.query_row("SELECT id FROM offer_installation", [], |r| r.get(0))
                .map_err(db)
        })
    }

    /// Holds a proposal for the owner. The same card proposed again is the same proposal;
    /// other details under its id, or a card already answered, are refused.
    pub fn propose(&self, proposer: &str, offer: &str, p: &Proposal, now: i64) -> Result<String> {
        Self::validate_proposal(offer, p, now)?;
        self.with_tables(DDL, |t| Self::propose_in(t, proposer, offer, p, now))
    }

    fn validate_proposal(offer: &str, p: &Proposal, now: i64) -> Result<()> {
        if !url_safe_id(offer, 64)
            || !valid_bot_name(p.name)
            || p.purpose.encode_utf16().count() > 1000
            || p.agent.is_some_and(|a| !AGENTS.contains(&a))
            || p.mascot.is_some_and(|m| !MASCOTS.contains(&m))
            || p.template.is_some_and(|t| !url_safe_id(t, 64))
        {
            return Err(fault("invalid_request"));
        }
        if p.expires <= now {
            return Err(fault("offer_expired"));
        }
        if p.expires > now.saturating_add(MAX_LIFETIME_MS) {
            return Err(fault("invalid_request"));
        }
        Ok(())
    }

    fn propose_in(
        t: &Transaction, proposer: &str, offer: &str, p: &Proposal<'_>, now: i64,
    ) -> Result<String> {
        let digest = proposal_digest(p);
        if !bot_in_roster(t, proposer)? {
            return Err(fault("bot_missing"));
        }
        if let Some(existing) = row(t, proposer, offer)? {
            if existing.state != "open" {
                return Err(fault("offer_answered"));
            }
            if existing.digest != digest {
                return Err(fault("offer_conflict"));
            }
            return Ok(digest);
        }
        let open: i64 = t
            .query_row(
                "SELECT count(*) FROM bot_offers WHERE proposer=? AND state='open'
                AND expires>?",
                params![proposer, now],
                |r| r.get(0),
            )
            .map_err(db)?;
        if open >= MAX_OPEN_PER_PROPOSER {
            return Err(fault("offers_full"));
        }
        let body = json!({"name": p.name, "purpose": p.purpose, "agent": p.agent,
            "mascot": p.mascot, "template": p.template});
        t.execute(
            "INSERT INTO bot_offers(proposer,offer,digest,body,expires) VALUES(?,?,?,?,?)",
            params![proposer, offer, digest, body.to_string(), p.expires],
        )
        .map_err(db)?;
        Ok(digest)
    }

    pub fn offer(&self, a: &Audience, proposer: &str, offer: &str) -> Result<OfferView> {
        owner(a)?;
        self.with_tables(DDL, |t| {
            let found = row(t, proposer, offer)?.ok_or_else(|| fault("offer_missing"))?;
            let reserved = source_row(t, proposer, offer)?;
            Ok(OfferView {
                state: state_name(&found.state),
                digest: found.digest,
                name: found.body["name"].as_str().unwrap_or("").into(),
                purpose: found.body["purpose"].as_str().unwrap_or("").into(),
                agent: found.body["agent"].as_str().unwrap_or("claude").to_owned(),
                template: found.body["template"].as_str().map(str::to_owned),
                mascot: found.body["mascot"].as_str().map(str::to_owned),
                expires: found.expires,
                bot: found.bot,
                reserved_for: reserved.map(|(r, _)| r.destination),
            })
        })
    }

    /// The owner confirms the proposal they reviewed. One bot per card on this computer,
    /// however many times it is confirmed, across restarts. A template proposal needs its
    /// template's package (`package`, whose package id is the template id) and a plain one takes
    /// none. The card is marked created in the same commit that finishes the bot, and a failure
    /// leaves the card open and nothing made.
    pub fn confirm_offer(
        &self,
        a: &Audience,
        proposer: &str,
        offer: &str,
        reviewed: &str,
        package: Option<&[u8]>,
        now: i64,
    ) -> Result<Imported> {
        self.confirm_with_clock(a, proposer, offer, reviewed, package, Confirmation::At(now))
    }

    pub(crate) fn confirm_owner_offer(
        &self, a: &Audience, proposer: &str, offer: &str, reviewed: &str, package: Option<&[u8]>,
    ) -> Result<Imported> {
        self.confirm_with_clock(a, proposer, offer, reviewed, package,
            Confirmation::Local(&crate::imports::now_ms))
    }

    fn confirm_with_clock(
        &self, a: &Audience, proposer: &str, offer: &str, reviewed: &str, package: Option<&[u8]>,
        clock: Confirmation<'_>,
    ) -> Result<Imported> {
        owner(a)?;
        let local = matches!(clock, Confirmation::Local(_));
        let journal = key("offer", &[proposer, offer]);
        // A preview confirmation can predate a failed or competing creation.
        // Only the make-once row committed with this bot proves the bytes.
        let archive_binding = package.filter(|_| local).map(|bytes| {
            sha256(waing_bots_wire::canonical(&json!(["owner-template-v1", self.roster_id,
                proposer, offer, reviewed, sha256(bytes)])).as_bytes())
        });
        let package = package
            .map(|bytes| read_package(bytes, &Expected::default()))
            .transpose()?;
        let _one = applying();
        // A confirmation a crash interrupted is removed before the card is read.
        self.finish_unfinished(Some(&journal))?;
        enum Step {
            Made(Row),
            Expired,
            Make(Row),
        }
        let step = self.with_tables(DDL, |t| {
            if local { crate::store::require_enabled(t, proposer)?; }
            let found = row(t, proposer, offer)?.ok_or_else(|| fault("offer_missing"))?;
            if found.digest != reviewed {
                return Err(fault("proposal_changed"));
            }
            // Reserved for another computer, whatever it answered: never made or answered here.
            if source_row(t, proposer, offer)?.is_some() {
                return Err(fault("offer_reserved"));
            }
            match found.state.as_str() {
                "cancelled" => return Err(fault("offer_cancelled")),
                "expired" => return Err(fault("offer_expired")),
                "created" => {
                    if local && found.body["template"].is_string() {
                        let binding = archive_binding.as_deref().ok_or_else(|| fault("package_required"))?;
                        let verified: bool = t.query_row(
                            "SELECT EXISTS(SELECT 1 FROM bot_made WHERE key=? AND digest=?
                             AND bot=? AND state='done')",
                            params![journal, binding, found.bot], |r| r.get(0)).map_err(db)?;
                        if !verified { return Err(fault("proposal_changed")); }
                    }
                    return Ok(Step::Made(found));
                }
                _ => {}
            }
            if clock.now() >= found.expires {
                t.execute(
                    "UPDATE bot_offers SET state='expired' WHERE proposer=? AND offer=?",
                    [proposer, offer],
                )
                .map_err(db)?;
                return Ok(Step::Expired);
            }
            if !bot_in_roster(t, proposer)? {
                return Err(fault("bot_missing"));
            }
            Ok(Step::Make(found))
        })?;
        let found = match step {
            Step::Made(created) => {
                return Ok(Imported {
                    bot: created.bot.unwrap_or_default(),
                    name: created.body["name"].as_str().unwrap_or("").into(),
                    existing: true,
                });
            }
            Step::Expired => return Err(fault("offer_expired")),
            Step::Make(found) => found,
        };
        let name = found.body["name"].as_str().unwrap_or("").to_owned();
        match (found.body["template"].as_str(), &package) {
            (None, None) => {}
            (Some(_), None) => return Err(fault("package_required")),
            (Some(template), Some(package))
                if package.package_id() == template && package.name() == name => {}
            _ => return Err(fault("package_identity_mismatch")),
        }
        let mut setup = Map::new();
        for field in ["purpose", "mascot", "template"] {
            if !found.body[field].is_null() {
                setup.insert(field.into(), found.body[field].clone());
            }
        }
        setup.insert("proposedBy".into(), json!(proposer));
        let purpose = found.body["purpose"].as_str().unwrap_or("");
        let mark_created = |t: &Transaction, bot: &str| {
            if local {
                crate::store::require_enabled(t, proposer)?;
                if clock.now() >= found.expires { return Err(fault("offer_expired")); }
            }
            let changed = t
                .execute(
                    "UPDATE bot_offers SET state='created',bot=? WHERE proposer=? AND offer=?
                    AND state='open' AND digest=?",
                    params![bot, proposer, offer, reviewed],
                )
                .map_err(db)?;
            if changed != 1 {
                return Err(fault("offer_answered"));
            }
            Ok(())
        };
        let made = self.make_once(
            &journal,
            archive_binding.as_deref().unwrap_or(&found.digest),
            &Making {
                name: &name,
                agent: found.body["agent"].as_str().unwrap_or("claude"),
                package: package.as_ref(),
                tool_ids: &[],
                setup,
                soul: package
                    .is_none()
                    .then(|| format!("# {name}\n\n{purpose}\n")),
                finish: Some(&mark_created),
            },
        );
        // The failed publication rolls back with the bot. Mark the card
        // expired only after the import journal has undone its attempt.
        if local && made.as_ref().is_err_and(|e| e.code == "offer_expired") {
            self.with_tables(DDL, |t| {
                t.execute("UPDATE bot_offers SET state='expired' WHERE proposer=? AND offer=?
                    AND state='open' AND digest=?", params![proposer, offer, reviewed])
                    .map(drop).map_err(db)
            })?;
        }
        made
    }

    /// The owner turns the proposal down: it makes nothing, now or later.
    pub fn cancel_offer(&self, a: &Audience, proposer: &str, offer: &str) -> Result<()> {
        owner(a)?;
        let _one = applying();
        // A confirmation a crash interrupted made a bot nobody kept: it goes first.
        self.finish_unfinished(Some(&key("offer", &[proposer, offer])))?;
        self.with_tables(DDL, |t| {
            let found = row(t, proposer, offer)?.ok_or_else(|| fault("offer_missing"))?;
            match found.state.as_str() {
                "created" => return Err(fault("offer_answered")),
                "cancelled" | "expired" => return Ok(()),
                _ => {}
            }
            if source_row(t, proposer, offer)?.is_some() {
                return Err(fault("offer_reserved"));
            }
            t.execute(
                "UPDATE bot_offers SET state='cancelled' WHERE proposer=? AND offer=?",
                [proposer, offer],
            )
            .map(drop)
            .map_err(db)
        })
    }

    // ---- The proposer's side of a remote proposal ----

    /// Orca `reserveBotOffer`: reserves the card for another computer, with the details the
    /// owner approved. Repeated, it is the same reservation; this computer no longer makes it.
    pub fn reserve_offer(
        &self,
        a: &Audience,
        proposer: &str,
        offer: &str,
        destination: &str,
        create: &RemoteCreate,
        now: i64,
    ) -> Result<Reservation> {
        self.reserve_reviewed_offer(a,proposer,offer,destination,create,now,None)
    }

    fn reserve_reviewed_offer(&self,a:&Audience,proposer:&str,offer:&str,destination:&str,
        create:&RemoteCreate<'_>,now:i64,reviewed:Option<&str>)->Result<Reservation> {
        owner(a)?;
        check_create(create)?;
        let source = self.installation_id()?;
        if !url_safe_id(destination, 128) {
            return Err(fault("invalid_request"));
        }
        if destination == source {
            return Err(fault("offer_same_host"));
        }
        let digest = create_digest(create);
        let _one = applying();
        self.with_tables(DDL, |t| {
            if !bot_in_roster(t, proposer)? {
                return Err(fault("bot_missing"));
            }
            let found = row(t, proposer, offer)?.ok_or_else(|| fault("offer_missing"))?;
            if let Some(expected)=reviewed {
                crate::store::require_enabled(t,proposer)?;
                if found.digest!=expected { return Err(fault("proposal_changed")); }
                if source_row(t,proposer,offer)?.is_some() { return Err(fault("offer_reserved")); }
            }
            match found.state.as_str() {
                "created" => return Err(fault("offer_answered")),
                "cancelled" => return Err(fault("offer_cancelled")),
                "expired" => return Err(fault("offer_expired")),
                _ => {}
            }
            if let Some((existing, _)) = source_row(t, proposer, offer)? {
                if existing.destination != destination || existing.digest != digest {
                    return Err(fault("offer_reserved"));
                }
                return Ok(existing);
            }
            if now >= found.expires {
                return Err(fault("offer_expired"));
            }
            let attempt: String = t
                .query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
                .map_err(db)?;
            let reservation = Reservation {
                proposer: proposer.into(),
                offer: offer.into(),
                source: source.clone(),
                destination: destination.into(),
                attempt,
                digest: digest.clone(),
            };
            t.execute(
                "INSERT INTO offer_sources(proposer,offer,reservation) VALUES(?,?,?)",
                params![proposer, offer, reservation_json(&reservation)],
            )
            .map_err(db)?;
            Ok(reservation)
        })
    }

    pub fn offer_reservation(
        &self,
        a: &Audience,
        proposer: &str,
        offer: &str,
    ) -> Result<Option<Reservation>> {
        owner(a)?;
        self.with_tables(DDL, |t| {
            Ok(source_row(t, proposer, offer)?.map(|(reservation, _)| reservation))
        })
    }

    /// Orca `settleBotOffer`: records the other computer's answer. An abandoned reservation
    /// reopens the card here; a deletion stays settled, and a late "created" never reopens it.
    pub fn settle_offer(
        &self,
        a: &Audience,
        receipt: &OfferReceipt,
    ) -> Result<Option<OfferReceipt>> {
        owner(a)?;
        let r = &receipt.reservation;
        if r.source != self.installation_id()? {
            return Err(fault("offer_other_host"));
        }
        let _one = applying();
        self.with_tables(DDL, |t| {
            let current = source_row(t, &r.proposer, &r.offer)?;
            let Some((saved, result)) = current else {
                if receipt.result == OfferResult::Abandoned {
                    return Ok(None);
                }
                return Err(fault("offer_receipt_mismatch"));
            };
            if saved != *r {
                return Err(fault("offer_receipt_mismatch"));
            }
            let settled = |result: OfferResult| OfferReceipt {
                reservation: saved.clone(),
                result,
            };
            let (state, bot) = match &receipt.result {
                OfferResult::Abandoned => {
                    if result.is_some() {
                        return Err(fault("offer_answered"));
                    }
                    t.execute(
                        "DELETE FROM offer_sources WHERE proposer=? AND offer=?",
                        [&r.proposer, &r.offer],
                    )
                    .map_err(db)?;
                    return Ok(None);
                }
                OfferResult::Created(bot) => ("created", bot),
                OfferResult::Deleted(bot) => ("deleted", bot),
            };
            if let Some(previous) = &result {
                let (OfferResult::Created(was) | OfferResult::Deleted(was)) = previous else {
                    return Err(fault("storage_error"));
                };
                if was != bot {
                    return Err(fault("offer_receipt_mismatch"));
                }
                if matches!(previous, OfferResult::Deleted(_)) || *previous == receipt.result {
                    return Ok(Some(settled(previous.clone())));
                }
            }
            t.execute(
                "UPDATE offer_sources SET result=?,result_bot=? WHERE proposer=? AND offer=?",
                params![state, bot, r.proposer, r.offer],
            )
            .map_err(db)?;
            t.execute(
                "UPDATE bot_offers SET state='created',bot=? WHERE proposer=? AND offer=?",
                params![bot, r.proposer, r.offer],
            )
            .map_err(db)?;
            Ok(Some(settled(receipt.result.clone())))
        })
    }

    // ---- The destination's side ----

    fn destination(&self, r: &Reservation) -> Result<String> {
        if r.destination != self.installation_id()? || r.source == r.destination {
            return Err(fault("offer_other_host"));
        }
        Ok(key(
            "remote",
            &[&r.source, &r.proposer, &r.offer, &r.attempt],
        ))
    }

    /// The saved answer for a reservation: none while pending or unknown.
    fn receipt(&self, key: &str, r: &Reservation) -> Result<Option<(String, OfferReceipt)>> {
        self.with_tables(DDL, |t| {
            let found: Option<(String, String, Option<String>)> = t
                .query_row(
                    "SELECT reservation,state,bot FROM offer_destinations WHERE key=?",
                    [key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()
                .map_err(db)?;
            let Some((saved, state, bot)) = found else {
                return Ok(None);
            };
            if reservation_from(&saved)? != *r {
                return Err(fault("offer_receipt_mismatch"));
            }
            let result = match (state.as_str(), bot) {
                ("created", Some(bot)) if bot_in_roster(t, &bot)? => OfferResult::Created(bot),
                ("created", Some(bot)) => OfferResult::Deleted(bot),
                ("abandoned", _) => OfferResult::Abandoned,
                _ => return Ok(Some((state, receipt_of(r, OfferResult::Abandoned)))),
            };
            Ok(Some((state, receipt_of(r, result))))
        })
    }

    fn abandon_reserved(&self, key: &str, r: &Reservation) -> Result<OfferReceipt> {
        self.discard(key)?;
        self.with_tables(DDL, |t| {
            t.execute(
                "INSERT OR REPLACE INTO offer_destinations(key,reservation,state) VALUES(?,?,'abandoned')",
                params![key, reservation_json(r)],
            )
            .map(drop)
            .map_err(db)
        })?;
        Ok(receipt_of(r, OfferResult::Abandoned))
    }

    /// Orca `botRemoteOfferCreation.create`: makes the reserved bot here once. A repeated
    /// create (a lost reply) answers the same; one a crash left unfinished is abandoned, and
    /// one after an abandon or a deletion makes nothing.
    pub fn create_offered(
        &self,
        a: &Audience,
        r: &Reservation,
        create: &RemoteCreate,
    ) -> Result<OfferReceipt> {
        owner(a)?;
        let key = self.destination(r)?;
        check_create(create)?;
        if create_digest(create) != r.digest {
            return Err(fault("proposal_changed"));
        }
        let _one = applying();
        match self.receipt(&key, r)? {
            Some((state, _)) if state == "pending" => return self.abandon_reserved(&key, r),
            Some((_, settled)) => return Ok(settled),
            None => {}
        }
        self.with_tables(DDL, |t| {
            t.execute(
                "INSERT INTO offer_destinations(key,reservation,state) VALUES(?,?,'pending')",
                params![key, reservation_json(r)],
            )
            .map(drop)
            .map_err(db)
        })?;
        let mut setup = Map::new();
        setup.insert("purpose".into(), json!(create.purpose));
        setup.insert("proposedFrom".into(), json!(r.source));
        let mark_created = |t: &Transaction, bot: &str| {
            let changed = t
                .execute(
                    "UPDATE offer_destinations SET state='created',bot=? WHERE key=?
                    AND state='pending'",
                    params![bot, key],
                )
                .map_err(db)?;
            if changed != 1 {
                return Err(fault("offer_answered"));
            }
            Ok(())
        };
        let made = self.make_once(
            &key,
            &r.digest,
            &Making {
                name: create.name,
                agent: create.agent,
                package: None,
                tool_ids: &[],
                setup,
                soul: Some(format!("# {}\n\n{}\n", create.name, create.purpose)),
                finish: Some(&mark_created),
            },
        );
        let made = match made {
            Ok(made) => made,
            Err(error) => {
                self.abandon_reserved(&key, r)?;
                return Err(error);
            }
        };
        Ok(receipt_of(r, OfferResult::Created(made.bot)))
    }

    pub fn lookup_offered(&self, a: &Audience, r: &Reservation) -> Result<Option<OfferReceipt>> {
        owner(a)?;
        let key = self.destination(r)?;
        Ok(match self.receipt(&key, r)? {
            Some((state, _)) if state == "pending" => None,
            other => other.map(|(_, receipt)| receipt),
        })
    }

    /// Orca `botRemoteOfferCreation.abandon`: gives up a reservation that has no answer yet;
    /// whatever an unfinished create made is removed, and nothing is made later. A reservation
    /// already answered keeps its answer, which is returned (a created bot stays; the owner
    /// deletes it like any other bot).
    pub fn abandon_offered(&self, a: &Audience, r: &Reservation) -> Result<OfferReceipt> {
        owner(a)?;
        let key = self.destination(r)?;
        let _one = applying();
        match self.receipt(&key, r)? {
            Some((state, settled)) if state != "pending" => Ok(settled),
            _ => self.abandon_reserved(&key, r),
        }
    }
}

fn receipt_of(r: &Reservation, result: OfferResult) -> OfferReceipt {
    OfferReceipt {
        reservation: r.clone(),
        result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::imports::{CRASH_AT, FAIL_AT};
    use crate::turns::Audience::Owner;

    fn proposer(h: &Host) -> String {
        let made = h
            .make_once(
                "test:proposer",
                "d",
                &Making {
                    name: "Scout",
                    agent: "claude",
                    package: None,
                    tool_ids: &[],
                    setup: Map::new(),
                    soul: None,
                    finish: None,
                },
            )
            .unwrap();
        made.bot
    }

    const P: Proposal<'static> = Proposal {
        name: "Reader",
        purpose: "Reads",
        agent: None,
        mascot: None,
        template: None,
        expires: 1_000,
    };

    // WP9-1: both digests are pinned for a fixed input; the expected values
    // were computed from sorted, compact JSON.
    #[test]
    fn offer_and_reservation_digests_are_pinned() {
        assert_eq!(
            proposal_digest(&P),
            "e48e9d35456ae257b951eef63d917c345b193e7841f38a5e4ce84e55fd9d0857"
        );
        let create = RemoteCreate {
            name: "Reader",
            agent: "claude",
            purpose: "Reads",
        };
        assert_eq!(
            create_digest(&create),
            "3428eb957c03f6e000fef2109f70edaaed6490977731734241b6b308b8a55b7b"
        );
    }

    #[test]
    fn owner_reviews_the_effective_agent_and_exact_creation_fields() {
        let dir=crate::test_profile();
        let h=crate::open(dir.path()).unwrap();
        let by=proposer(&h);
        let digest=h.propose(&by,"review",&P,1).unwrap();
        let v=h.offer(&Owner,&by,"review").unwrap();
        assert_eq!(v.agent,"claude");
        assert_eq!((v.mascot,v.template,v.expires),(None,None,P.expires));
        h.connection().unwrap().execute("UPDATE bot_offers SET body=json_set(body,'$.agent','codex')
            WHERE proposer=? AND offer='review'",[&by]).unwrap();
        assert_eq!(h.offer(&Owner,&by,"review").unwrap_err().code,"proposal_changed");
        assert_eq!(h.confirm_offer(&Owner,&by,"review",&digest,None,2).unwrap_err().code,"proposal_changed");
    }

    #[test]
    fn local_confirmation_rechecks_policy_after_the_panel_read() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let by = proposer(&h);
        let digest = h.propose(&by, "local", &P, 1).unwrap();
        assert_eq!(h.offer(&Owner, &by, "local").unwrap().state, "open");
        h.roster_change(&by, json!({"action":"bots.update","target":by,
            "operation_id":"pause","paused":true})).unwrap();
        let confirm = || h.confirm_with_clock(&Owner, &by, "local", &digest, None,
            Confirmation::Local(&|| 2)).unwrap_err().code;
        assert_eq!(confirm(), "bot_paused");
        h.set_team_blocked(true).unwrap();
        assert_eq!(confirm(), "bots_disabled");
        assert_eq!(h.roster(&Owner).unwrap().len(), 1);
    }

    #[test]
    fn local_confirmation_checks_expiry_at_admission_and_at_publication() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let by = proposer(&h);
        let digest = h.propose(&by, "local", &P, 1).unwrap();
        let calls = std::cell::Cell::new(0);
        let now = || {
            let n = calls.get();
            calls.set(n + 1);
            if n == 0 { P.expires - 1 } else { P.expires }
        };
        let error = h.confirm_with_clock(&Owner, &by, "local", &digest, None,
            Confirmation::Local(&now)).unwrap_err();
        assert_eq!(error.code, "offer_expired");
        assert_eq!(calls.get(), 2);
        assert_eq!(h.offer(&Owner, &by, "local").unwrap().state, "expired");
        assert_eq!(h.roster(&Owner).unwrap().len(), 1);
        assert_eq!(homes(dir.path()), 1);
        // The public API keeps using the supplied fixture time.
        let digest = h.propose(&by, "fixture", &P, 1).unwrap();
        assert!(!h.confirm_offer(&Owner, &by, "fixture", &digest, None, 2).unwrap().existing);
    }

    fn homes(root: &std::path::Path) -> usize {
        std::fs::read_dir(root.join("bots/homes")).map_or(0, |e| e.count())
    }

    #[test]
    fn a_restart_at_any_point_of_a_confirmation_ends_with_exactly_one_bot() {
        for at in ["after_reserve", "after_create", "after_files"] {
            let dir = crate::test_profile();
            let h = crate::open(dir.path()).unwrap();
            let by = proposer(&h);
            let digest = h.propose(&by, "o", &P, 1).unwrap();
            CRASH_AT.set(Some(at));
            let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                h.confirm_offer(&Owner, &by, "o", &digest, None, 2)
            }));
            assert!(crashed.is_err(), "{at}");
            drop(h);
            let h = crate::open(dir.path()).unwrap();
            assert_eq!(h.offer(&Owner, &by, "o").unwrap().state, "open", "{at}");
            let made = h.confirm_offer(&Owner, &by, "o", &digest, None, 3).unwrap();
            let again = h.confirm_offer(&Owner, &by, "o", &digest, None, 4).unwrap();
            assert_eq!(made.bot, again.bot);
            assert_eq!(h.roster(&Owner).unwrap().len(), 2, "{at}");
            assert_eq!(homes(dir.path()), 2, "{at}");
        }
    }

    #[test]
    fn the_installation_id_sent_to_another_computer_is_not_the_roster_binding() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let id = h.installation_id().unwrap();
        assert_ne!(id, h.roster_id);
        assert_eq!(id.len(), 32);
        drop(h);
        assert_eq!(
            crate::open(dir.path()).unwrap().installation_id().unwrap(),
            id
        );
    }

    #[test]
    fn a_cancel_after_a_crashed_confirmation_keeps_no_bot() {
        for at in ["after_create", "after_files"] {
            let dir = crate::test_profile();
            let h = crate::open(dir.path()).unwrap();
            let by = proposer(&h);
            let digest = h.propose(&by, "o", &P, 1).unwrap();
            CRASH_AT.set(Some(at));
            let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                h.confirm_offer(&Owner, &by, "o", &digest, None, 2)
            }));
            assert!(crashed.is_err(), "{at}");
            drop(h);
            let h = crate::open(dir.path()).unwrap();
            h.cancel_offer(&Owner, &by, "o").unwrap();
            assert_eq!(h.offer(&Owner, &by, "o").unwrap().state, "cancelled");
            assert_eq!(h.roster(&Owner).unwrap().len(), 1, "{at}: a bot stayed");
            assert_eq!(homes(dir.path()), 1, "{at}");
        }
    }

    #[test]
    fn an_expiry_after_a_crashed_confirmation_keeps_no_bot() {
        for at in ["after_create", "after_files"] {
            let dir = crate::test_profile();
            let h = crate::open(dir.path()).unwrap();
            let by = proposer(&h);
            let digest = h.propose(&by, "o", &P, 1).unwrap();
            CRASH_AT.set(Some(at));
            let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                h.confirm_offer(&Owner, &by, "o", &digest, None, 2)
            }));
            assert!(crashed.is_err(), "{at}");
            drop(h);
            let h = crate::open(dir.path()).unwrap();
            let late = h.confirm_offer(&Owner, &by, "o", &digest, None, P.expires);
            assert_eq!(late.unwrap_err().code, "offer_expired", "{at}");
            assert_eq!(h.roster(&Owner).unwrap().len(), 1, "{at}: a bot stayed");
            assert_eq!(homes(dir.path()), 1, "{at}");
        }
    }

    #[test]
    fn a_failed_confirmation_reopens_the_card_and_keeps_nothing() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let by = proposer(&h);
        let digest = h.propose(&by, "o", &P, 1).unwrap();
        FAIL_AT.set(vec!["after_files"]);
        assert_eq!(
            h.confirm_offer(&Owner, &by, "o", &digest, None, 2)
                .unwrap_err()
                .code,
            "test_failure"
        );
        assert_eq!(h.offer(&Owner, &by, "o").unwrap().state, "open");
        assert_eq!(h.roster(&Owner).unwrap().len(), 1, "a partial bot stayed");
        assert_eq!(homes(dir.path()), 1);
        let made = h.confirm_offer(&Owner, &by, "o", &digest, None, 3).unwrap();
        assert!(!made.existing);
        assert_eq!(h.roster(&Owner).unwrap().len(), 2);
    }

    #[test]
    fn a_failed_remote_create_is_abandoned_with_nothing_kept() {
        let (sd, dd) = (crate::test_profile(), crate::test_profile());
        let source = crate::open(sd.path()).unwrap();
        let destination = crate::open(dd.path()).unwrap();
        let by = proposer(&source);
        source.propose(&by, "o", &P, 1).unwrap();
        let create = RemoteCreate {
            name: "Reader",
            agent: "codex",
            purpose: "Reads",
        };
        let r = source
            .reserve_offer(
                &Owner,
                &by,
                "o",
                &destination.installation_id().unwrap(),
                &create,
                2,
            )
            .unwrap();
        FAIL_AT.set(vec!["after_create"]);
        assert_eq!(
            destination
                .create_offered(&Owner, &r, &create)
                .unwrap_err()
                .code,
            "test_failure"
        );
        assert!(destination.roster(&Owner).unwrap().is_empty());
        assert_eq!(homes(dd.path()), 0);
        let answer = destination.lookup_offered(&Owner, &r).unwrap().unwrap();
        assert_eq!(answer.result, OfferResult::Abandoned);
        assert_eq!(source.settle_offer(&Owner, &answer).unwrap(), None);
    }

    #[test]
    fn a_remote_create_a_crash_left_pending_is_abandoned_with_nothing_kept() {
        let (sd, dd) = (crate::test_profile(), crate::test_profile());
        let source = crate::open(sd.path()).unwrap();
        let destination = crate::open(dd.path()).unwrap();
        let by = proposer(&source);
        source.propose(&by, "o", &P, 1).unwrap();
        let create = RemoteCreate {
            name: "Reader",
            agent: "codex",
            purpose: "Reads",
        };
        let r = source
            .reserve_offer(
                &Owner,
                &by,
                "o",
                &destination.installation_id().unwrap(),
                &create,
                2,
            )
            .unwrap();
        CRASH_AT.set(Some("after_files"));
        let crashed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            destination.create_offered(&Owner, &r, &create)
        }));
        assert!(crashed.is_err());
        drop(destination);
        let destination = crate::open(dd.path()).unwrap();
        assert_eq!(destination.lookup_offered(&Owner, &r).unwrap(), None);
        let answer = destination.create_offered(&Owner, &r, &create).unwrap();
        assert_eq!(answer.result, OfferResult::Abandoned);
        assert!(destination.roster(&Owner).unwrap().is_empty());
        assert_eq!(homes(dd.path()), 0);
        assert_eq!(source.settle_offer(&Owner, &answer).unwrap(), None);
    }
}
