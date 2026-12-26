//! Row 02 sharing with people: who a bot is shared with, by account or invited email, gated
//! by the account's live team-sharing flag; revocation; and each person's own Home.
//!
//! Ported from Orca 3036a454: `src/shared/bots/bot-team-shares.ts` (the share list and its
//! pure edits), `src/main/runtime/rpc/methods/bots-team-shares.ts` (owner only, never a
//! teammate, only while sharing is on), `src/main/bots/team-share/bot-share-access.ts`
//! (`botSharedWithAccount`, `removeBotShare`, `botShareListedBots`) and
//! `src/main/bots/team-share/team-sharing-switch.ts` (off before sign-in, signed out or without
//! the flag; kept shares stay as they are).
//!
//! The flag is the `sharing` row the owner's account session sets through
//! [`Host::sharing`](crate::Host::sharing). Every access decision reads the share list and the
//! flag at the moment of use, so a removed share or a flag turned off ends access at once and
//! after any restart. A package copy is separate: importing one never grants access.

use crate::groups::{db, owner};
use crate::{Host, Result, fault, turns::Audience};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

pub mod access;
pub mod invitations;
pub mod account;

/// One bot is shared with at most this many people (Orca `BOT_MAX_SHARES`).
pub const MAX_SHARES: usize = 50;

const DDL: &str = "
    CREATE TABLE IF NOT EXISTS sharing(id INTEGER PRIMARY KEY,signed_in INTEGER,
        enabled INTEGER);
    CREATE TABLE IF NOT EXISTS bot_shares(share_id TEXT PRIMARY KEY,bot TEXT NOT NULL,
        kind TEXT NOT NULL,email TEXT NOT NULL,account TEXT,name TEXT,added_at INTEGER NOT NULL,
        accepted_at INTEGER,declined_at INTEGER,home TEXT);
    CREATE TABLE IF NOT EXISTS owner_homes(bot TEXT PRIMARY KEY,session TEXT NOT NULL);
    CREATE TABLE IF NOT EXISTS used_homes(session TEXT PRIMARY KEY);";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShareKind {
    /// An email not yet signed in as an account.
    Invite,
    /// An Orca account; usable until declined.
    Account,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Share {
    pub share_id: String,
    pub kind: ShareKind,
    pub email: String,
    pub account: Option<String>,
    pub name: Option<String>,
    pub added_at: i64,
    pub accepted_at: Option<i64>,
    pub declined_at: Option<i64>,
}

/// What a teammate's own connection lists for the shared bot: its name and their own Home.
/// Never the owner's Home, the share list, anyone's email or another teammate's Home.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SharedView {
    pub bot: String,
    pub name: String,
    pub home: Option<String>,
}

/// An email as a share stores and compares it (Orca `normalizeShareEmail`).
fn normalize(email: &str) -> String {
    email.trim().to_lowercase()
}

fn valid_email(email: &str) -> bool {
    let Some((local, domain)) = email.split_once('@') else {
        return false;
    };
    email.len() <= 254
        && !local.is_empty()
        && !domain.contains('@')
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
        && !email.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn sharing_on(t: &Connection) -> Result<bool> {
    t.query_row(
        "SELECT EXISTS(SELECT 1 FROM sharing WHERE enabled=1 AND signed_in=1)",
        [],
        |r| r.get(0),
    )
    .map_err(db)
}

/// The owner, while team sharing is on (Orca `sharerOnly`): never an agent or a teammate.
fn sharer(t: &Transaction, a: &Audience) -> Result<()> {
    owner(a)?;
    if !sharing_on(t)? {
        return Err(fault("sharing_off"));
    }
    Ok(())
}

fn bot_name(t: &Transaction, bot: &str) -> Result<String> {
    t.query_row("SELECT name FROM bots WHERE id=?", [bot], |r| r.get(0))
        .optional()
        .map_err(db)?
        .ok_or_else(|| fault("bot_missing"))
}

fn share(r: &rusqlite::Row) -> rusqlite::Result<Share> {
    Ok(Share {
        share_id: r.get(0)?,
        kind: if r.get::<_, String>(1)? == "account" {
            ShareKind::Account
        } else {
            ShareKind::Invite
        },
        email: r.get(2)?,
        account: r.get(3)?,
        name: r.get(4)?,
        added_at: r.get(5)?,
        accepted_at: r.get(6)?,
        declined_at: r.get(7)?,
    })
}

const COLUMNS: &str = "share_id,kind,email,account,name,added_at,accepted_at,declined_at";

fn listed(t: &Transaction, bot: &str) -> Result<Vec<Share>> {
    let mut query = t
        .prepare(&format!(
            "SELECT {COLUMNS} FROM bot_shares WHERE bot=? ORDER BY added_at,rowid"
        ))
        .map_err(db)?;
    query
        .query_map([bot], share)
        .map_err(db)?
        .collect::<rusqlite::Result<_>>()
        .map_err(db)
}

fn find(t: &Transaction, bot: &str, share_id: &str) -> Result<Option<Share>> {
    t.query_row(
        &format!("SELECT {COLUMNS} FROM bot_shares WHERE bot=? AND share_id=?"),
        [bot, share_id],
        share,
    )
    .optional()
    .map_err(db)
}

fn new_id(t: &Transaction) -> Result<String> {
    t.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
        .map_err(db)
}

/// Whether the account may reach the bot now: sharing is on, the bot still exists and the
/// account holds a share of it that it has not declined (Orca `botSharedWithAccount` and
/// `botShareUsable`).
fn usable(t: &Connection, bot: &str, account: &str) -> Result<bool> {
    Ok(sharing_on(t)?
        && t.query_row(
            "SELECT EXISTS(SELECT 1 FROM bot_shares WHERE bot=? AND kind='account'
                AND account=? AND declined_at IS NULL AND bot IN (SELECT id FROM bots))",
            [bot, account],
            |r| r.get(0),
        )
        .map_err(db)?)
}

/// Claims `session` as a Home for good: a session that was ever anyone's Home, on any bot,
/// even one since removed or renewed, is never handed to anyone again.
fn claim_home(t: &Transaction, session: &str) -> Result<()> {
    let claimed = t
        .execute("INSERT OR IGNORE INTO used_homes VALUES(?)", [session])
        .map_err(db)?;
    if claimed != 1 {
        return Err(fault("home_taken"));
    }
    Ok(())
}

/// The one share check (known issue B02-17): whether `account` may reach `bot` now. For every
/// caller that admits or serves a teammate: ingress, the outbox, the supervisor and the paired
/// transport. It runs on the caller's connection or open transaction, opens none and writes
/// nothing, so it is safe inside a read.
///
/// True only while team sharing is on, the bot is in the roster and the account holds a share
/// of it that it has not declined (Orca `teamSharingOn() && botSharedWithAccount()`,
/// `runtime-rpc-binary-routing.ts:189`). A removal deletes the share and a decline stamps it,
/// each in one commit, so the answer is false from that commit on and after any restart.
pub fn shared(t: &Connection, bot: &str, account: &str) -> Result<bool> {
    // The share tables are made together, on the first share. Without them nothing is shared.
    let made: bool = t
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='bot_shares')",
            [],
            |r| r.get(0),
        )
        .map_err(db)?;
    Ok(made && usable(t, bot, account)?)
}

fn remove_share(t: &Transaction, a: &Audience, bot: &str, id: &str) -> Result<Option<Share>> {
    sharer(t, a)?;
    let found = find(t, bot, id)?;
    if let Some(row) = &found {
        if row.kind == ShareKind::Account {
            let account = row.account.as_deref().ok_or_else(|| fault("storage_error"))?;
            crate::share_devices::remove_grant(t, bot, account)?;
        }
        t.execute("DELETE FROM bot_shares WHERE bot=? AND share_id=?", [bot, id])
            .map_err(db)?;
    }
    Ok(found)
}

fn teammate(a: &Audience) -> Result<&str> {
    match a {
        Audience::Teammate(account) if !account.is_empty() => Ok(account),
        _ => Err(fault("denied")),
    }
}

impl Host {
    /// Orca `bots.teamShares.add`: an invite for each email not on the list yet. All or
    /// nothing: past the limit, none is added. Adding the same people again adds no one.
    pub fn share_add(
        &self,
        a: &Audience,
        bot: &str,
        emails: &[&str],
        now: i64,
    ) -> Result<Vec<Share>> {
        self.with_tables(DDL, |t| {
            sharer(t, a)?;
            crate::store::require_enabled(t, bot)?;
            let emails: Vec<String> = emails.iter().map(|e| normalize(e)).collect();
            if emails.iter().any(|e| !valid_email(e)) {
                return Err(fault("invalid_email"));
            }
            let mut count = listed(t, bot)?.len();
            let mut added = Vec::new();
            for email in emails {
                let present: bool = t
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM bot_shares WHERE bot=? AND email=?)",
                        [bot, &email],
                        |r| r.get(0),
                    )
                    .map_err(db)?;
                if present {
                    continue;
                }
                if count >= MAX_SHARES {
                    return Err(fault("shares_full"));
                }
                let share_id = new_id(t)?;
                t.execute(
                    "INSERT INTO bot_shares(share_id,bot,kind,email,added_at) VALUES(?,?,'invite',?,?)",
                    params![share_id, bot, email, now],
                )
                .map_err(db)?;
                count += 1;
                added.push(find(t, bot, &share_id)?.ok_or_else(|| fault("storage_error"))?);
            }
            Ok(added)
        })
    }

    /// The share list, for its owner. While sharing is off it lists nothing, and what is
    /// stored stays as it was until sharing is back.
    pub fn shares(&self, a: &Audience, bot: &str) -> Result<Vec<Share>> {
        owner(a)?;
        self.with_tables(DDL, |t| {
            if !sharing_on(t)? {
                return Ok(Vec::new());
            }
            listed(t, bot)
        })
    }

    /// Orca `withBotShareResolved`: the cloud reports an invite signed in as an account. Applied
    /// only to the share still there for that email; an account already on the list keeps its
    /// own share and the invite goes. Returns whether it applied.
    pub fn share_resolve(
        &self,
        bot: &str,
        share_id: &str,
        email: &str,
        account: &str,
        name: Option<&str>,
    ) -> Result<bool> {
        if account.is_empty() || account.len() > 128 {
            return Err(fault("invalid_request"));
        }
        self.with_tables(DDL, |t| {
            if !sharing_on(t)? {
                return Err(fault("sharing_off"));
            }
            let Some(found) = find(t, bot, share_id)? else {
                return Ok(false);
            };
            if found.kind == ShareKind::Account {
                if found.account.as_deref() != Some(account) {
                    return Ok(false);
                }
                if let Some(name) = name {
                    t.execute(
                        "UPDATE bot_shares SET name=? WHERE share_id=?",
                        [name, share_id],
                    )
                    .map_err(db)?;
                }
                return Ok(true);
            }
            if found.email != normalize(email) {
                return Ok(false);
            }
            let held: bool = t
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM bot_shares WHERE bot=? AND kind='account' AND account=?)",
                    [bot, account],
                    |r| r.get(0),
                )
                .map_err(db)?;
            if held {
                t.execute("DELETE FROM bot_shares WHERE share_id=?", [share_id])
                    .map_err(db)?;
            } else {
                // A new account row must not inherit devices from a share
                // removed before revocation and removal became atomic.
                crate::share_devices::remove_grant(t, bot, account)?;
                t.execute(
                    "UPDATE bot_shares SET kind='account',account=?,name=? WHERE share_id=?",
                    params![account, name, share_id],
                )
                .map_err(db)?;
            }
            Ok(true)
        })
    }

    /// Orca `withBotShareAnswer`: the teammate accepts or declines. The first answer stands, and
    /// a declined share is never usable again under its id.
    pub fn share_answer(
        &self,
        bot: &str,
        share_id: &str,
        account: &str,
        accepted: bool,
        now: i64,
    ) -> Result<()> {
        self.with_tables(DDL, |t| {
            if !sharing_on(t)? {
                return Err(fault("sharing_off"));
            }
            let column = if accepted {
                "accepted_at"
            } else {
                "declined_at"
            };
            let changed = t.execute(
                &format!(
                    "UPDATE bot_shares SET {column}=? WHERE bot=? AND share_id=? AND kind='account'
                    AND account=? AND accepted_at IS NULL AND declined_at IS NULL"
                ),
                params![now, bot, share_id, account],
            ).map_err(db)?;
            if changed == 1 && !accepted {
                crate::share_devices::remove_grant(t, bot, account)?;
            }
            Ok(())
        })
    }

    /// Orca `removeBotShare`: access and devices end in one commit. Return the
    /// removed account so callers can pause its automations on this bot.
    pub fn share_remove(&self, a: &Audience, bot: &str, share_id: &str) -> Result<Option<String>> {
        self.with_tables(DDL, |t| {
            Ok(remove_share(t, a, bot, share_id)?
                .filter(|s| s.kind == ShareKind::Account).and_then(|s| s.account))
        })
    }

    /// A local removal takes its account exclusively from the selected share row.
    pub(crate) fn share_remove_and_revoke(
        &self, a: &Audience, bot: &str, share_id: &str,
    ) -> Result<bool> {
        self.with_tables(DDL, |t| Ok(remove_share(t, a, bot, share_id)?.is_some()))
    }

    /// Orca `bots.teamShares.resend`: a declined account is asked again under a new share id,
    /// so its old one is never offered again. An invite keeps its id (its email goes out again).
    pub fn share_renew(&self, a: &Audience, bot: &str, share_id: &str, now: i64) -> Result<String> {
        self.renew(a, bot, share_id, now, None)
    }

    /// A delayed invite resend must not reopen an account that resolved and
    /// declined under the same ID after the owner read the list.
    pub(crate) fn share_resend(
        &self, a: &Audience, bot: &str, share_id: &str, now: i64, expected: ShareKind,
    ) -> Result<String> {
        self.renew(a, bot, share_id, now, Some(expected))
    }

    fn renew(
        &self, a: &Audience, bot: &str, share_id: &str, now: i64, expected: Option<ShareKind>,
    ) -> Result<String> {
        self.with_tables(DDL, |t| {
            sharer(t, a)?;
            crate::store::require_enabled(t, bot)?;
            let found = find(t, bot, share_id)?.ok_or_else(|| fault("share_missing"))?;
            if expected.is_some_and(|kind| kind != found.kind) {
                return Err(fault("share_missing"));
            }
            match (&found.kind, found.declined_at) {
                (ShareKind::Invite, _) => Ok(found.share_id),
                (ShareKind::Account, Some(_)) => {
                    let account = found.account.as_deref().ok_or_else(|| fault("storage_error"))?;
                    crate::share_devices::remove_grant(t, bot, account)?;
                    let renewed = new_id(t)?;
                    t.execute(
                        "UPDATE bot_shares SET share_id=?,added_at=?,accepted_at=NULL,
                        declined_at=NULL,home=NULL WHERE share_id=?",
                        params![renewed, now, share_id],
                    )
                    .map_err(db)?;
                    Ok(renewed)
                }
                (ShareKind::Account, None) => Err(fault("share_missing")),
            }
        })
    }

    /// The access decision every teammate call stands on.
    pub fn shared_with(&self, bot: &str, account: &str) -> Result<bool> {
        self.with_tables(DDL, |t| usable(t, bot, account))
    }

    /// Each person's own Home on the bot (Orca `botHome`): the owner's, or the teammate's own,
    /// made with `session` the first time and found again after. A teammate's first open counts
    /// as accepting the share, at `now`. A session that is already someone's Home is refused
    /// (`home_taken`), so nobody reaches another person's Home.
    pub fn open_home(&self, a: &Audience, bot: &str, session: &str, now: i64) -> Result<String> {
        if session.is_empty() || session.len() > 128 {
            return Err(fault("invalid_request"));
        }
        self.with_tables(DDL, |t| {
            if *a == Audience::Owner {
                bot_name(t, bot)?;
                let home: Option<String> = t
                    .query_row("SELECT session FROM owner_homes WHERE bot=?", [bot], |r| {
                        r.get(0)
                    })
                    .optional()
                    .map_err(db)?;
                if let Some(home) = home {
                    return Ok(home);
                }
                claim_home(t, session)?;
                t.execute("INSERT INTO owner_homes VALUES(?,?)", [bot, session])
                    .map_err(db)?;
                return Ok(session.to_owned());
            }
            let account = teammate(a)?;
            if !usable(t, bot, account)? {
                return Err(fault("denied"));
            }
            let mine = "bot=?1 AND kind='account' AND account=?2 AND declined_at IS NULL";
            let home: Option<String> = t
                .query_row(
                    &format!("SELECT home FROM bot_shares WHERE {mine}"),
                    [bot, account],
                    |r| r.get(0),
                )
                .map_err(db)?;
            let home = match home {
                Some(home) => home,
                None => {
                    claim_home(t, session)?;
                    session.to_owned()
                }
            };
            t.execute(
                &format!(
                    "UPDATE bot_shares SET home=?3,accepted_at=coalesce(accepted_at,?4) WHERE {mine}"
                ),
                params![bot, account, home, now],
            )
            .map_err(db)?;
            Ok(home)
        })
    }

    /// Orca `botShareListedBots`, narrowed: the shared bot as one teammate's connection lists
    /// it, with only their own Home.
    pub fn shared_view(&self, a: &Audience, bot: &str) -> Result<SharedView> {
        let account = teammate(a)?;
        self.with_tables(DDL, |t| {
            if !usable(t, bot, account)? {
                return Err(fault("denied"));
            }
            let home = t
                .query_row(
                    "SELECT home FROM bot_shares WHERE bot=? AND kind='account' AND account=?
                    AND declined_at IS NULL",
                    [bot, account],
                    |r| r.get(0),
                )
                .map_err(db)?;
            Ok(SharedView {
                bot: bot.into(),
                name: bot_name(t, bot)?,
                home,
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Audience::Owner;
    use serde_json::json;

    fn bot(h: &Host, name: &str) -> String {
        let view = h
            .roster_change(
                "local",
                json!({"action":"bots.create","target":"local",
                    "operation_id":format!("create-{name}"),"name":name}),
            )
            .unwrap();
        view["bot"]["id"].as_str().unwrap().to_owned()
    }

    /// Asks inside a transaction the caller already holds, as ingress and the outbox do.
    fn asked(h: &Host, bot: &str, account: &str) -> bool {
        let mut conn = h.connection().unwrap();
        let t = conn.transaction().unwrap();
        let answer = shared(&t, bot, account).unwrap();
        t.commit().unwrap();
        answer
    }

    #[test]
    fn the_one_share_check_follows_the_share_list_inside_a_callers_transaction() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let ivy = bot(&h, "Ivy");
        let tables = |h: &Host| -> i64 {
            h.connection()
                .unwrap()
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name IN
                        ('bot_shares','owner_homes','used_homes')",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        // Before row 02 has made a table: not shared, no error, and nothing written, with
        // sharing off and with it on.
        assert!(!asked(&h, &ivy, "acct-alice"));
        h.sharing(&Owner, true, true).unwrap();
        assert!(!asked(&h, &ivy, "acct-alice"));
        assert_eq!(tables(&h), 0, "the check made a table");
        let invited = h
            .share_add(&Owner, &ivy, &["alice@example.com", "bob@example.com"], 100)
            .unwrap();
        // An invite is an email, not an account: it grants nothing, even one that somehow
        // carries an account.
        assert!(!asked(&h, &ivy, "acct-alice"));
        h.connection()
            .unwrap()
            .execute(
                "INSERT INTO bot_shares(share_id,bot,kind,email,account,added_at)
                    VALUES('odd',?,'invite','dan@example.com','acct-dan',100)",
                [&ivy],
            )
            .unwrap();
        assert!(!asked(&h, &ivy, "acct-dan"));
        for (share, account) in invited.iter().zip(["acct-alice", "acct-bob"]) {
            assert!(
                h.share_resolve(&ivy, &share.share_id, &share.email, account, None)
                    .unwrap()
            );
        }
        // Usable from the moment it resolves, as Orca's botShareUsable: until declined.
        assert!(asked(&h, &ivy, "acct-alice"));
        assert!(asked(&h, &ivy, "acct-bob"));
        assert!(!asked(&h, &ivy, "acct-carol"));
        assert!(!asked(&h, "another-bot", "acct-alice"));
        // Off for everyone while team sharing is off; the rows stay for when it is back.
        h.sharing(&Owner, true, false).unwrap();
        assert!(!asked(&h, &ivy, "acct-alice"));
        // Signed out with the flag still set is off too.
        h.sharing(&Owner, false, true).unwrap();
        assert!(!asked(&h, &ivy, "acct-alice"));
        h.sharing(&Owner, true, true).unwrap();
        assert!(asked(&h, &ivy, "acct-alice"));
        // A decline ends it.
        h.share_answer(&ivy, &invited[1].share_id, "acct-bob", false, 150)
            .unwrap();
        assert!(!asked(&h, &ivy, "acct-bob"));
        // A removal ends it, and it stays ended after a restart.
        h.share_remove(&Owner, &ivy, &invited[0].share_id).unwrap();
        assert!(!asked(&h, &ivy, "acct-alice"));
        drop(h);
        let h = crate::open(dir.path()).unwrap();
        assert!(!asked(&h, &ivy, "acct-alice"));
        assert!(!asked(&h, &ivy, "acct-bob"));
        // Shared again and resolved again: usable again, under a new share.
        let again = h
            .share_add(&Owner, &ivy, &["alice@example.com"], 200)
            .unwrap();
        assert_ne!(again[0].share_id, invited[0].share_id);
        h.share_resolve(
            &ivy,
            &again[0].share_id,
            "alice@example.com",
            "acct-alice",
            None,
        )
        .unwrap();
        assert!(asked(&h, &ivy, "acct-alice"));
        // A deleted bot is shared with no one.
        h.roster_change(
            &ivy,
            json!({"action":"bots.delete","target":ivy,"operation_id":"delete-ivy","delete_folder":true}),
        )
        .unwrap();
        assert!(!asked(&h, &ivy, "acct-alice"));
    }
}
