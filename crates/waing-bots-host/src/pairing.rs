use crate::{
    Host, Result,
    groups::{db, owner},
    outbox::{Submission, sharing_on},
    turns::Audience,
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

/// Supplied by the authenticated pairing layer, never by a CLI payload.
pub(crate) struct Mobile<'a> {
    pub device: &'a str,
    pub delegated: bool,
}

pub fn own_phone(mobile: bool, delegated: bool, sharing: bool, device: &str) -> Option<&str> {
    (mobile && !delegated && sharing && !device.is_empty()).then_some(device)
}
#[derive(Debug, PartialEq, Eq)]
pub enum Target<'a> {
    Item(&'a str),
    Thread(&'a str),
    Home,
}

pub fn deep_link<'a>(item: Option<&'a str>, thread: Option<&'a str>) -> Target<'a> {
    item.map(Target::Item)
        .or_else(|| thread.map(Target::Thread))
        .unwrap_or(Target::Home)
}
/// A workspace view includes both viewedBy and viewsOwnerList.
pub fn share_computer(
    device: &str,
    share: bool,
    sharing: bool,
    parent: bool,
    view: bool,
) -> Option<&str> {
    (share && sharing && !parent && !view && !device.is_empty()).then_some(device)
}
/// Read only selected environments. None means unreachable, Some([]) means empty.
pub fn read_rosters<'a>(
    servers: &[&'a str],
    only: &[&str],
    mut read: impl FnMut(&'a str, bool) -> Option<Vec<String>>,
) -> Vec<(&'a str, Option<Vec<String>>)> {
    servers
        .iter()
        .filter(|id| only.contains(id))
        .map(|&id| (id, read(id, true)))
        .collect()
}
/// For a typed orchestration error. Transport failures stay Unknown.
pub fn remote_failure(code: &str, effects: Option<bool>) -> Submission {
    if effects == Some(false)
        || matches!(
            code,
            "bot_not_found" | "bot_chat_not_found" | "invalid_argument" | "request_mismatch"
        )
    {
        Submission::Refused
    } else {
        Submission::Unknown
    }
}
/// One agent the account's share list names now.
pub struct Share<'a> {
    pub id: &'a str,
    pub host_key: Option<&'a str>,
    /// Already accepted by this account, here or on another of its devices.
    pub ready: bool,
}
#[derive(Debug, PartialEq, Eq)]
pub enum ShareState {
    Unknown,
    Offered,
    Kept,
    Declined,
    /// No longer shared. Calls to it are answered here and never sent.
    Ended,
}
/// The host's answer to an end. Under the final-answer contract, Ended and NotKnown are both
/// final: no key for that phone public key exists afterwards, and none can be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Revoked {
    /// The host ended the key bound to the public key.
    Ended,
    /// No key was bound to it. The host refuses it for good all the same.
    NotKnown,
    /// Anything else, including no answer. Asked again by a later end_removed.
    Failed,
}
/// The host's answer to a provision.
#[derive(Debug, PartialEq, Eq)]
pub enum Answer<O> {
    /// The key bound to the share and public key, made if there was none, with its offer.
    Key(String, O),
    /// Final: the host will never bind a key to this share and public key (a tombstone).
    Refused,
    /// Anything else, including no answer.
    Failed,
}
/// A share's agent host, as this computer's live link reaches it, answering for this
/// computer's phones. The state machine and contract are in known-issues.md, WP8b. Bindings
/// and tombstones are per share (Orca's bot) and phone public key, for this computer.
pub trait PhoneHost {
    /// What the phone needs besides its key: the offer sealed to it.
    type Offer;
    /// The host gives final answers: while a key is bound to a share and phone public key,
    /// every provision for them returns that key; once the host ends that key, for any
    /// reason, it refuses them for good (a tombstone) and answers Refused; and it answers an
    /// end with Ended or NotKnown only once that tombstone is durable. A host that does not
    /// is refused with host_unsupported before anything is saved or asked.
    fn final_answers(&self) -> bool;
    /// The key bound to this share and phone public key, made if there is none.
    fn provision(&mut self, share: &str, public: &str) -> Answer<Self::Offer>;
    /// End the key bound to this share and phone public key, and refuse them for good.
    fn end(&mut self, share: &str, public: &str) -> Revoked;
}
// Binding states, as in the WP8b state machine.
const ASKING: &str = "asking";
const LIVE: &str = "live";
const ENDING: &str = "ending";
const ENDED: &str = "ended";
fn schema(t: &Transaction) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS shares(
 id TEXT PRIMARY KEY, state TEXT NOT NULL, host_key TEXT);
 -- One binding per share, host and phone public key. Rows are never deleted: an ended row
 -- records that the public key is retired.
 CREATE TABLE IF NOT EXISTS phone_bindings(
 share TEXT NOT NULL, host TEXT NOT NULL, public TEXT NOT NULL, phone TEXT NOT NULL,
 key TEXT, state TEXT NOT NULL, asked INTEGER NOT NULL, instance TEXT,
 PRIMARY KEY(share,host,public));
 CREATE INDEX IF NOT EXISTS phone_bindings_phone ON phone_bindings(share,phone,asked);
 -- Local phone ids unpaired here. Ids are not reused, so none gets a key again.
 CREATE TABLE IF NOT EXISTS forgotten_phones(phone TEXT PRIMARY KEY);",
    )
    .map_err(db)
}
/// T6 and T7 decide a binding whose request got no answer: live if its key is known, it is
/// the phone's newest request (the host holds that key or nothing) and sharing is on, as T2
/// would require; else ending. SQL constants are literals: the states are ASKING, LIVE,
/// ENDING and ENDED.
const NO_ANSWER: &str = "state=CASE WHEN key IS NOT NULL AND asked=(SELECT max(b.asked)
    FROM phone_bindings b WHERE b.share=phone_bindings.share AND b.phone=phone_bindings.phone)
    AND EXISTS(SELECT 1 FROM sharing WHERE enabled=1 AND signed_in=1)
    THEN 'live' ELSE 'ending' END,instance=NULL";
/// T2's rule wherever a binding goes live: the phone's older live or asking bindings on the
/// share end.
const SUPERSEDED: &str = "UPDATE phone_bindings SET state='ending',instance=NULL
    WHERE state IN ('live','asking') AND EXISTS(SELECT 1 FROM phone_bindings b
    WHERE b.share=phone_bindings.share AND b.phone=phone_bindings.phone
    AND b.state='live' AND b.asked>phone_bindings.asked)";
/// True once the owner signed out, until they sign in again.
fn signed_out(t: &Transaction) -> Result<bool> {
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM sharing WHERE id=1 AND NOT signed_in)",
        [],
        |r| r.get(0),
    )
    .map_err(db)
}
/// Schema, then T8 for a profile found signed out and T7 for requests of an earlier open.
fn prepare(t: &Transaction, instance: &str) -> Result<()> {
    schema(t)?;
    if signed_out(t)? {
        end_shares(t, &[])?;
    }
    t.execute(
        &format!(
            "UPDATE phone_bindings SET {NO_ANSWER} WHERE state='{ASKING}' AND instance IS NOT ?"
        ),
        [instance],
    )
    .and_then(|_| t.execute(SUPERSEDED, []))
    .map(drop)
    .map_err(db)
}
/// T6 for the request numbered `asked`, if it is still the binding's request.
fn no_answer(t: &Transaction, id: &str, host: &str, public: &str, asked: i64) -> Result<()> {
    t.execute(
        &format!(
            "UPDATE phone_bindings SET {NO_ANSWER}
            WHERE share=? AND host=? AND public=? AND asked=? AND state='{ASKING}'"
        ),
        params![id, host, public, asked],
    )
    .and_then(|_| t.execute(SUPERSEDED, []))
    .map(drop)
    .map_err(db)
}
/// T6r: a refusal is final, so the binding ends whatever request is out.
fn refused(t: &Transaction, id: &str, host: &str, public: &str) -> Result<()> {
    t.execute(
        &format!(
            "UPDATE phone_bindings SET state='{ENDING}',instance=NULL
            WHERE share=? AND host=? AND public=? AND state IN ('{LIVE}','{ASKING}')"
        ),
        [id, host, public],
    )
    .map(drop)
    .map_err(db)
}
/// End every kept or offered share the list does not name. Returns the kept ones.
fn end_shares(t: &Transaction, listed: &[Share]) -> Result<Vec<String>> {
    let known: Vec<(String, String)> = t
        .prepare("SELECT id,state FROM shares WHERE state IN ('kept','offered') ORDER BY id")
        .and_then(|mut q| {
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()
        })
        .map_err(db)?;
    let mut ended = vec![];
    for (id, state) in known {
        if listed.iter().any(|share| share.id == id) {
            continue;
        }
        t.execute(
            "UPDATE shares SET state='ended',host_key=NULL WHERE id=?",
            [&id],
        )
        .map_err(db)?;
        retire(t, "share", &id)?;
        if state == "kept" {
            ended.push(id);
        }
    }
    Ok(ended)
}
/// T8: no key of this share or phone may be used again.
fn retire(t: &Transaction, column: &str, value: &str) -> Result<()> {
    t.execute(
        &format!(
            "UPDATE phone_bindings SET state='{ENDING}',instance=NULL
            WHERE {column}=? AND state IN ('{LIVE}','{ASKING}')"
        ),
        [value],
    )
    .map(drop)
    .map_err(db)
}
/// Signing out retires every share and phone key in the same transaction (T8).
pub(crate) fn sign_out(t: &Transaction) -> Result<()> {
    schema(t)?;
    end_shares(t, &[]).map(drop)
}
/// A share's state and the host key pinned when it was first listed with one.
fn share(t: &Transaction, id: &str) -> Result<Option<(String, Option<String>)>> {
    schema(t)?;
    t.query_row("SELECT state,host_key FROM shares WHERE id=?", [id], |r| {
        Ok((r.get(0)?, r.get(1)?))
    })
    .optional()
    .map_err(db)
}
/// The share must be kept, and `host` must be the machine it was paired with.
fn check_host(t: &Transaction, id: &str, host: Option<&str>) -> Result<bool> {
    match share(t, id)? {
        Some((state, pinned)) if state == "kept" => match host {
            Some(host) if pinned.as_deref() != Some(host) => Err(crate::fault("wrong_host")),
            host => Ok(host.is_some()),
        },
        _ => Err(crate::fault("unknown_share")),
    }
}
/// Bindings an end_removed run in this process is asking about (T9), so no two runs ask
/// a host about one key. Released when dropped, also on a panic.
fn claims() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static CLAIMS: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    CLAIMS.get_or_init(Default::default)
}
struct Claim(String);
impl Claim {
    fn take(name: String) -> Result<Option<Claim>> {
        let mut held = claims().lock().map_err(|_| crate::fault("storage_error"))?;
        // Built only when inserted: dropping a Claim takes this lock.
        Ok(held.insert(name.clone()).then(|| Claim(name)))
    }
}
impl Drop for Claim {
    fn drop(&mut self) {
        if let Ok(mut held) = claims().lock() {
            held.remove(&self.0);
        }
    }
}
/// A request out to the host. Dropped before it was settled (an error or a panic), it
/// applies T6, or T6r if the host refused, so it is decided at once. If that write fails
/// too, the binding stays asking under this open until T7 at the next one, which treats it
/// as a lost answer; T8 and T2 still retire it meanwhile.
struct Out<'a> {
    host: &'a Host,
    binding: (&'a str, &'a str, &'a str),
    asked: i64,
    refused: bool,
    settled: bool,
}
impl Drop for Out<'_> {
    fn drop(&mut self) {
        if !self.settled {
            let (id, host, public) = self.binding;
            let _ = self.host.lifecycle(|t| match self.refused {
                true => refused(t, id, host, public),
                false => no_answer(t, id, host, public, self.asked),
            });
        }
    }
}
impl Host {
    fn check_mobile(&self, t: &Transaction, caller: &Mobile) -> Result<()> {
        crate::store::require_switch(t)?;
        if own_phone(true,caller.delegated,sharing_on(t)?,caller.device).is_none() {
            return Err(crate::fault("access_denied"));
        }
        prepare(t,&self.instance)?;
        let removed: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM forgotten_phones WHERE phone=?)",
            [caller.device], |r| r.get(0)).map_err(db)?;
        if removed { return Err(crate::fault("access_denied")); }
        Ok(())
    }

    /// Only accepted shares and invitations are visible to the phone. No
    /// computer credentials, remote host keys or siblings' devices leave it.
    pub(crate) fn mobile_shares(&self, caller: &Mobile) -> Result<Value> {
        self.lifecycle(|t| {
            self.check_mobile(t,caller)?;
            offers(t)
        })
    }

    pub(crate) fn mobile_answer(&self, caller: &Mobile, id: &str, accept: bool) -> Result<bool> {
        self.lifecycle(|t| {
            self.check_mobile(t,caller)?;
            answer(t,id,accept)
        })
    }

    pub(crate) fn mobile_provision<L: PhoneHost>(&self, caller: &Mobile, id: &str,
        public: &str, reached: &str, link: &mut L) -> Result<(String,L::Offer)>
    {
        self.lifecycle(|t| self.check_mobile(t,caller))?;
        // grant_phone checks the pinned host and rechecks the phone and
        // share before committing any live key. No I/O inside a transaction.
        self.grant_phone(&Audience::Owner,id,caller.device,public,Some(reached),link)
    }

    pub(crate) fn device_shares(&self, a: &Audience) -> Result<Value> {
        owner(a)?;
        self.lifecycle(|t| {
            prepare(t,&self.instance)?;
            let mut result = if sharing_on(t)? {
                offers(t)?
            } else { json!({"requests":[],"shares":[]}) };
            let ending: i64 = t.query_row(
                "SELECT count(*) FROM phone_bindings WHERE state='ending'", [], |r| r.get(0)).map_err(db)?;
            let phones: Vec<String> = t.prepare(
                "SELECT DISTINCT phone FROM phone_bindings WHERE state IN ('live','asking') ORDER BY phone")
                .and_then(|mut q| q.query_map([],|r| r.get(0))?.collect()).map_err(db)?;
            result["pendingRevocations"] = json!(ending);
            result["phones"] = json!(phones);
            Ok(result)
        })
    }

    pub(crate) fn device_answer(&self, a: &Audience, id: &str, accept: bool) -> Result<bool> {
        owner(a)?;
        self.lifecycle(|t| {
            prepare(t,&self.instance)?;
            crate::store::require_switch(t)?;
            if !sharing_on(t)? { return Err(crate::fault("access_denied")); }
            answer(t,id,accept)
        })
    }

    /// Local revocation is final before the first attempt to reach a host.
    /// Do not let an arbitrary owner-provided string retire a future pairing.
    pub(crate) fn device_forget(&self, a: &Audience, phone: &str) -> Result<bool> {
        owner(a)?;
        self.lifecycle(|t| {
            prepare(t,&self.instance)?;
            let removed = t.execute("INSERT OR IGNORE INTO forgotten_phones
                SELECT phone FROM phone_bindings WHERE phone=? LIMIT 1", [phone]).map_err(db)?;
            if removed > 0 { retire(t,"phone",phone)?; }
            Ok(removed>0)
        })
    }

    /// Apply the share list the account's service answered with. Not for a failed
    /// read, which keeps everything, nor while signed out (`signed_out`). Returns the kept
    /// shares it no longer names.
    pub fn apply_shares(&self, a: &Audience, listed: &[Share]) -> Result<Vec<String>> {
        owner(a)?;
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            // A list read while signed out is stale (T8): refused, so it is read again after
            // signing in.
            if signed_out(t)? {
                return Err(crate::fault("signed_out"));
            }
            let ended = end_shares(t, listed)?;
            for share in listed {
                // A decline stands whatever is listed. The first key listed is pinned.
                t.execute(
                    "INSERT INTO shares VALUES(?1,CASE WHEN ?3 THEN 'kept' ELSE 'offered' END,?2)
                    ON CONFLICT(id) DO UPDATE SET
                    state=CASE WHEN state='kept' THEN state ELSE excluded.state END,
                    host_key=coalesce(host_key,excluded.host_key)
                    WHERE state!='declined'",
                    params![
                        share.id,
                        share.host_key.filter(|key| !key.trim().is_empty()),
                        share.ready
                    ],
                )
                .map_err(db)?;
            }
            Ok(ended)
        })
    }
    pub fn share_state(&self, id: &str) -> Result<ShareState> {
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            Ok(match share(t, id)?.as_ref().map(|(state, _)| &state[..]) {
                Some("offered") => ShareState::Offered,
                Some("kept") => ShareState::Kept,
                Some("declined") => ShareState::Declined,
                Some("ended") => ShareState::Ended,
                _ => ShareState::Unknown,
            })
        })
    }
    /// False unless the share waits for an answer now.
    pub fn accept_share(&self, a: &Audience, id: &str) -> Result<bool> {
        self.answer_share(a, id, "kept")
    }
    /// Kept for good, so the share is never offered here again.
    pub fn decline_share(&self, a: &Audience, id: &str) -> Result<bool> {
        self.answer_share(a, id, "declined")
    }
    fn answer_share(&self, a: &Audience, id: &str, state: &str) -> Result<bool> {
        owner(a)?;
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            t.execute(
                "UPDATE shares SET state=? WHERE id=? AND state='offered'",
                [state, id],
            )
            .map(|n| n > 0)
            .map_err(db)
        })
    }
    /// Get a phone its own key to a shared agent (T1, then T2 to T6). `public` is the phone's
    /// device public key; `host` is the key of the machine the live link reached, or None
    /// while it is away. The binding is saved before the host is asked, and the host is asked
    /// outside the local lock. The key and offer are returned only on success; on any error
    /// the offer is dropped.
    ///
    /// Only the phone's newest request keeps its key. A public key whose key is ending or
    /// ended is refused with phone_removed without asking the host: the phone pairs again
    /// with a new device key. A phone id forgotten here is refused with phone_removed too:
    /// the phone pairs again under a new id. phone_paired_again: this public key belongs to another local
    /// pairing of the same phone; forget_phone that pairing, then pair with a new device key.
    pub fn grant_phone<L: PhoneHost>(
        &self,
        a: &Audience,
        id: &str,
        phone: &str,
        public: &str,
        host: Option<&str>,
        link: &mut L,
    ) -> Result<(String, L::Offer)> {
        owner(a)?;
        if !link.final_answers() {
            return Err(crate::fault("host_unsupported"));
        }
        if public.trim().is_empty() {
            return Err(crate::fault("invalid_argument"));
        }
        let asked = self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            if !sharing_on(t)? {
                return Err(crate::fault("denied"));
            }
            if !check_host(t, id, host)? {
                return Err(crate::fault("host_offline"));
            }
            let forgotten = t
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM forgotten_phones WHERE phone=?)",
                    [phone],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?;
            if forgotten {
                return Err(crate::fault("phone_removed"));
            }
            let host = host.unwrap_or_default();
            let bound: Option<(String, String)> = t
                .query_row(
                    "SELECT phone,state FROM phone_bindings WHERE share=? AND host=? AND public=?",
                    [id, host, public],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()
                .map_err(db)?;
            match bound {
                Some((_, state)) if state == ENDING || state == ENDED => {
                    return Err(crate::fault("phone_removed"));
                }
                Some((owner, _)) if owner != phone => {
                    return Err(crate::fault("phone_paired_again"));
                }
                _ => {}
            }
            t.query_row(
                &format!(
                    "INSERT INTO phone_bindings(share,host,public,phone,state,asked,instance)
                    VALUES(?1,?2,?3,?4,'{ASKING}',
                    (SELECT coalesce(max(asked),0)+1 FROM phone_bindings),?5)
                    ON CONFLICT(share,host,public) DO UPDATE SET
                    state='{ASKING}',asked=excluded.asked,instance=excluded.instance
                    RETURNING asked"
                ),
                params![id, host, public, phone, self.instance],
                |r| r.get::<_, i64>(0),
            )
            .map_err(db)
        })?;
        let pinned = host.unwrap_or_default();
        let mut out = Out {
            host: self,
            binding: (id, pinned, public),
            asked,
            refused: false,
            settled: false,
        };
        let answer = match link.provision(id, public) {
            Answer::Key(key, _) if key.trim().is_empty() => Answer::Failed,
            answer => answer,
        };
        out.refused = matches!(answer, Answer::Refused);
        let heard = match &answer {
            Answer::Key(key, _) => Heard::Key(key),
            Answer::Refused => Heard::Refused,
            Answer::Failed => Heard::Failed,
        };
        #[cfg(test)]
        if tests::SETTLE_FAILS.take() {
            return Err(crate::fault("storage_error"));
        }
        let settled = self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            settle(t, id, phone, public, pinned, asked, heard)
        })?;
        out.settled = true;
        match (settled, answer) {
            (Ok(()), Answer::Key(key, offer)) => Ok((key, offer)),
            (Err(code), _) => Err(crate::fault(code)),
            (Ok(()), _) => Err(crate::fault("phone_refused")),
        }
    }
    /// Phone, key and whether the key may no longer be used, for each key saved here that
    /// is not ended.
    pub fn phone_keys(&self, id: &str) -> Result<Vec<(String, String, bool)>> {
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            t.prepare(&format!(
                "SELECT phone,key,state='{ENDING}' FROM phone_bindings
                WHERE share=? AND key IS NOT NULL AND state!='{ENDED}' ORDER BY rowid"
            ))
            .and_then(|mut q| {
                q.query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                    .collect()
            })
            .map_err(db)
        })
    }
    /// Each share and host with keys still to end, listed or not, so a caller can run
    /// end_removed for a share that is gone or has moved.
    pub fn owed(&self) -> Result<Vec<(String, String)>> {
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            t.prepare(&format!(
                "SELECT DISTINCT share,host FROM phone_bindings WHERE state='{ENDING}'
                ORDER BY 1,2"
            ))
            .and_then(|mut q| q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?.collect())
            .map_err(db)
        })
    }
    /// The phone was unpaired here: none of its keys may be used again (T8), and it gets
    /// no new one (T1).
    pub fn forget_phone(&self, a: &Audience, phone: &str) -> Result<()> {
        owner(a)?;
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            t.execute("INSERT OR IGNORE INTO forgotten_phones VALUES(?)", [phone])
                .map_err(db)?;
            retire(t, "phone", phone)
        })
    }
    /// T9: ask the reached host to end every ending binding of the share it holds, also once
    /// the share is gone or has moved. `host` is the key of the machine the live link reached.
    /// Returns how many of the share's bindings still wait, on any host.
    pub fn end_removed<L: PhoneHost>(
        &self,
        id: &str,
        host: Option<&str>,
        link: &mut L,
    ) -> Result<usize> {
        if !link.final_answers() {
            return Err(crate::fault("host_unsupported"));
        }
        let ending = |t: &Transaction, public: Option<&str>| {
            t.prepare(&format!(
                "SELECT public FROM phone_bindings WHERE share=?1 AND host IS ?2
                AND (?3 IS NULL OR public=?3) AND state='{ENDING}' ORDER BY rowid"
            ))
            .and_then(|mut q| {
                q.query_map(params![id, host, public], |r| r.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()
            })
            .map_err(db)
        };
        let waiting = self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            ending(t, None)
        })?;
        #[cfg(test)]
        tests::AFTER_READ.with(|hook| hook.take().map(|hook| hook()));
        for public in waiting {
            let name = serde_json::json!([self.instance, id, host, public]).to_string();
            let Some(_claim) = Claim::take(name)? else {
                continue;
            };
            // Read again under the claim: another run may have ended it meanwhile.
            if self.lifecycle(|t| ending(t, Some(&public)))?.is_empty() {
                continue;
            }
            if link.end(id, &public) == Revoked::Failed {
                continue;
            }
            self.lifecycle(|t| {
                t.execute(
                    &format!(
                        "UPDATE phone_bindings SET state='{ENDED}'
                        WHERE share=? AND host IS ? AND public=? AND state='{ENDING}'"
                    ),
                    params![id, host, public],
                )
                .map(drop)
                .map_err(db)
            })?;
        }
        self.lifecycle(|t| {
            prepare(t, &self.instance)?;
            t.query_row(
                &format!("SELECT count(*) FROM phone_bindings WHERE share=? AND state='{ENDING}'"),
                [id],
                |r| r.get::<_, i64>(0),
            )
            .map(|n| n as usize)
            .map_err(db)
        })
    }
}
/// What settle heard from the host, without the offer.
enum Heard<'a> {
    Key(&'a str),
    Refused,
    Failed,
}
/// T2 to T6: save what the host answered the request numbered `asked`, also when the phone
/// will not get it.
fn settle(
    t: &Transaction,
    id: &str,
    phone: &str,
    public: &str,
    host: &str,
    asked: i64,
    heard: Heard,
) -> Result<std::result::Result<(), &'static str>> {
    let key = match heard {
        Heard::Key(key) => key,
        Heard::Failed => {
            no_answer(t, id, host, public, asked)?;
            return Ok(Err("phone_refused"));
        }
        Heard::Refused => {
            refused(t, id, host, public)?;
            return Ok(Err("phone_refused"));
        }
    };
    let (state, current, known): (String, i64, Option<String>) = t
        .query_row(
            "SELECT state,asked,key FROM phone_bindings WHERE share=? AND host=? AND public=?",
            [id, host, public],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .map_err(db)?;
    let set = |state: &str| {
        t.execute(
            &format!(
                "UPDATE phone_bindings SET state=?,instance=NULL
                WHERE share=? AND host=? AND public=? AND state='{ASKING}'"
            ),
            params![state, id, host, public],
        )
        .map(drop)
        .map_err(db)
    };
    // T5: the host bound this key to another public key of this share, or a different key to
    // this one. Bindings are per share, so another share's key ids are its own.
    let elsewhere = t
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM phone_bindings WHERE share=? AND host=? AND key=?
            AND public!=?)",
            [id, host, key, public],
            |r| r.get::<_, bool>(0),
        )
        .map_err(db)?;
    if elsewhere || known.as_deref().is_some_and(|known| known != key) {
        set(ENDING)?;
        return Ok(Err("phone_refused"));
    }
    t.execute(
        "UPDATE phone_bindings SET key=? WHERE share=? AND host=? AND public=?",
        [key, id, host, public],
    )
    .map_err(db)?;
    // T3: an older request of this public key. The newer one settles the binding.
    if state == ASKING && current != asked {
        return Ok(Err("phone_removed"));
    }
    let newest = t
        .query_row(
            "SELECT max(asked) FROM phone_bindings WHERE share=? AND phone=?",
            [id, phone],
            |r| r.get::<_, i64>(0),
        )
        .map_err(db)?
        == asked;
    // T4, the reason first. An ending or ended binding stays as it is.
    let kept = match check_host(t, id, Some(host)) {
        Ok(kept) => kept,
        Err(fault) if matches!(fault.code, "wrong_host" | "unknown_share") => false,
        Err(fault) => return Err(fault),
    };
    let refused = if !kept {
        Some("unknown_share")
    } else if !sharing_on(t)? {
        Some("denied")
    } else if state != ASKING || !newest {
        Some("phone_removed")
    } else {
        None
    };
    if let Some(code) = refused {
        set(ENDING)?;
        return Ok(Err(code));
    }
    // T2.
    set(LIVE)?;
    t.execute(
        &format!(
            "UPDATE phone_bindings SET state='{ENDING}',instance=NULL
            WHERE share=? AND phone=? AND NOT (host=? AND public=?)
            AND state IN ('{LIVE}','{ASKING}')"
        ),
        [id, phone, host, public],
    )
    .map_err(db)?;
    Ok(Ok(()))
}
/// One paired server's answer to read_rosters. `pairing` names the pairing it was read
/// under, so another server paired later under the same id inherits nothing.
pub struct Roster<'a> {
    pub server: &'a str,
    pub pairing: &'a str,
    pub bots: Option<Vec<String>>,
}
fn answer(t: &Transaction, id: &str, accept: bool) -> Result<bool> {
    t.execute("UPDATE shares SET state=? WHERE id=? AND state='offered'",
        [if accept { "kept" } else { "declined" },id]).map(|n| n==1).map_err(db)
}

fn offers(t: &Transaction) -> Result<Value> {
    let list = |state: &str| -> Result<Vec<Value>> {
        t.prepare("SELECT id FROM shares WHERE state=? ORDER BY id")
            .and_then(|mut q| q.query_map([state],|r| Ok(json!({"shareId":r.get::<_,String>(0)?})))?
                .collect()).map_err(db)
    };
    Ok(json!({"requests":list("offered")?,"shares":list("kept")?}))
}

fn roster_schema(t: &Transaction) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS rosters(
 server TEXT PRIMARY KEY, pairing TEXT NOT NULL, bots TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS roster_targets(
 server TEXT PRIMARY KEY, pairing TEXT NOT NULL, reached TEXT);",
    )
    .map_err(db)
}
impl Host {
    /// Keep each answer for while its server is away, across restarts. `complete` means
    /// every paired server was asked, so one not listed is unpaired. An empty listing
    /// may be a failed one and removes nothing.
    pub fn remember_rosters(&self, read: &[Roster], complete: bool) -> Result<()> {
        self.lifecycle(|t| {
            roster_schema(t)?;
            if complete && !read.is_empty() {
                let listed: Vec<_> = read.iter().map(|roster| roster.server).collect();
                t.execute(
                    "DELETE FROM rosters WHERE server NOT IN (SELECT value FROM json_each(?))",
                    [serde_json::json!(listed).to_string()],
                )
                .map_err(db)?;
                t.execute("DELETE FROM roster_targets WHERE server NOT IN (SELECT value FROM json_each(?))",
                    [json!(listed).to_string()]).map_err(db)?;
            }
            for roster in read {
                t.execute("INSERT OR REPLACE INTO roster_targets VALUES(?,?,?)",
                    params![roster.server,roster.pairing,roster.bots.as_ref().map(|_| &self.instance)])
                    .map_err(db)?;
                if let Some(bots) = &roster.bots {
                    t.execute(
                        "INSERT OR REPLACE INTO rosters VALUES(?,?,?)",
                        params![
                            roster.server,
                            roster.pairing,
                            serde_json::json!(bots).to_string()
                        ],
                    )
                    .map_err(db)?;
                }
            }
            Ok(())
        })
    }
    /// A matching server name is insufficient. Only show an answer from
    /// the current pairing and mark cached replies offline after restart.
    pub(crate) fn device_rosters(&self, a: &Audience, selected: Option<&str>) -> Result<Value> {
        owner(a)?;
        self.lifecycle(|t| {
            crate::store::require_switch(t)?;
            roster_schema(t)?;
            let rows: Vec<(String,bool,Option<String>)> = t.prepare(
                "SELECT m.server,m.reached IS NOT ?1,r.bots FROM roster_targets m
                 LEFT JOIN rosters r ON r.server=m.server AND r.pairing=m.pairing
                 WHERE (?2 IS NULL OR m.server=?2) ORDER BY m.server")
                .and_then(|mut q| q.query_map(params![self.instance,selected], |r|
                    Ok((r.get(0)?,r.get(1)?,r.get(2)?)))?.collect()).map_err(db)?;
            let mut servers = Vec::new();
            for (server,unreachable,stored) in rows {
                let bots: Option<Vec<String>> = stored.as_deref().map(serde_json::from_str)
                    .transpose().map_err(|_| crate::fault("storage_error"))?;
                servers.push(json!({"environmentId":server,"unreachable":unreachable,"bots":bots}));
            }
            Ok(json!({"servers":servers}))
        })
    }
    /// What the server last answered under this pairing.
    pub fn known_roster(&self, server: &str, pairing: &str) -> Result<Option<Vec<String>>> {
        self.lifecycle(|t| {
            roster_schema(t)?;
            t.query_row(
                "SELECT bots FROM rosters WHERE server=? AND pairing=?",
                [server, pairing],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .map_err(db)?
            .map(|bots| serde_json::from_str(&bots).map_err(|_| crate::fault("storage_error")))
            .transpose()
        })
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Audience::Owner;

    thread_local! {
        /// Makes the next settle in grant_phone on this thread fail, as a storage fault would.
        pub(super) static SETTLE_FAILS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
        /// Runs once in end_removed on this thread, after it read what to end.
        pub(super) static AFTER_READ: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }
    /// A host keeping the contract that makes `key` for any public key and counts its ends.
    struct Fixed<'a>(&'a str, &'a std::cell::Cell<u32>);
    impl PhoneHost for Fixed<'_> {
        type Offer = ();
        fn final_answers(&self) -> bool {
            true
        }
        fn provision(&mut self, _: &str, _: &str) -> Answer<()> {
            Answer::Key(self.0.into(), ())
        }
        fn end(&mut self, _: &str, _: &str) -> Revoked {
            self.1.set(self.1.get() + 1);
            Revoked::Ended
        }
    }
    fn kept() -> (tempfile::TempDir, Host) {
        let d = crate::test_profile();
        let h = crate::open(d.path()).unwrap();
        h.sharing(&Owner, true, true).unwrap();
        let listed = Share {
            id: "s",
            host_key: Some("host"),
            ready: true,
        };
        h.apply_shares(&Owner, &[listed]).unwrap();
        (d, h)
    }

    /// P2 (T8). An older build recorded a sign-out without retiring the keys. The next start,
    /// still signed out, retires them before anything else is read.
    #[test]
    fn start_while_signed_out_retires_what_an_older_build_left() {
        let (d, h) = kept();
        let ends = std::cell::Cell::new(0);
        h.grant_phone(
            &Owner,
            "s",
            "phone",
            "P",
            Some("host"),
            &mut Fixed("k1", &ends),
        )
        .unwrap();
        h.lifecycle(|t| {
            t.execute("UPDATE sharing SET signed_in=0", [])
                .map(drop)
                .map_err(db)
        })
        .unwrap();
        drop(h);
        let h = crate::open(d.path()).unwrap();
        assert_eq!(h.share_state("s").unwrap(), ShareState::Ended);
        assert_eq!(
            h.phone_keys("s").unwrap(),
            [("phone".into(), "k1".into(), true)]
        );
    }

    /// W8-K2 (T8). A share list applied while signed out is stale: it is refused, so the caller
    /// reads it again after signing in, and signing in does not make its shares kept.
    #[test]
    fn share_list_applied_while_signed_out_is_refused() {
        let (_d, h) = kept();
        h.sharing(&Owner, false, true).unwrap();
        let listed = Share {
            id: "s",
            host_key: Some("host"),
            ready: true,
        };
        let applied = h.apply_shares(&Owner, &[listed]);
        assert_eq!(applied.err().map(|e| e.code), Some("signed_out"));
        h.sharing(&Owner, true, true).unwrap();
        assert_eq!(h.share_state("s").unwrap(), ShareState::Ended);
    }

    /// P7 (T9). A run that read a binding before another run ended it does not ask again.
    #[test]
    fn run_that_read_a_key_another_run_ended_does_not_ask_again() {
        let (_d, h) = kept();
        let unused = std::cell::Cell::new(0);
        h.grant_phone(
            &Owner,
            "s",
            "phone",
            "P",
            Some("host"),
            &mut Fixed("k1", &unused),
        )
        .unwrap();
        h.forget_phone(&Owner, "phone").unwrap();
        let asked = std::rc::Rc::new(std::cell::Cell::new(0));
        let (other, count) = (h.clone(), asked.clone());
        AFTER_READ.set(Some(Box::new(move || {
            let left = other.end_removed("s", Some("host"), &mut Fixed("k1", &count));
            assert_eq!(left.unwrap(), 0);
        })));
        let left = h.end_removed("s", Some("host"), &mut Fixed("k1", &asked));
        assert_eq!((left.unwrap(), asked.get()), (0, 1));
    }

    /// R8b2-1 (T6r through the drop guard). The host refused, then the settle write failed:
    /// the guard still ends the binding, so a key the host ended is not recorded live again.
    #[test]
    fn refusal_whose_settle_failed_still_ends_the_binding() {
        struct Refuses;
        impl PhoneHost for Refuses {
            type Offer = ();
            fn final_answers(&self) -> bool {
                true
            }
            fn provision(&mut self, _: &str, _: &str) -> Answer<()> {
                Answer::Refused
            }
            fn end(&mut self, _: &str, public: &str) -> Revoked {
                panic!("asked to end {public}")
            }
        }
        let (_d, h) = kept();
        let unused = std::cell::Cell::new(0);
        h.grant_phone(
            &Owner,
            "s",
            "phone",
            "P",
            Some("host"),
            &mut Fixed("k1", &unused),
        )
        .unwrap();
        SETTLE_FAILS.set(true);
        let got = h.grant_phone(&Owner, "s", "phone", "P", Some("host"), &mut Refuses);
        assert_eq!(got.err().map(|e| e.code), Some("storage_error"));
        assert_eq!(
            h.phone_keys("s").unwrap(),
            [("phone".into(), "k1".into(), true)]
        );
    }
}

pub mod roster;
pub mod links;
