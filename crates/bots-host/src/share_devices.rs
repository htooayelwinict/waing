//! The host side of phone sharing: the bot owner's computer provisions and ends the keys of
//! its teammates' phones under the final-answer contract (`pairing::PhoneHost`). Orca keeps
//! this in its desktop runtime (`bot-share-phone.ts`, `bot-share-offer.ts`,
//! `runtime-rpc-bot-share-devices.ts`). The state table is in known-issues.md, WP8c (H1 to H9).
//!
//! Only the authenticated host link supplies the teammate computer's identity.
//! The local owner panel can list and retire phones but cannot create a caller.
use crate::{
    Host, Result,
    groups::{db, owner},
    pairing::Revoked,
    turns::Audience,
};
use rusqlite::{OptionalExtension, Transaction, params};

/// What this peer declares to a teammate's computer. `pairing::PhoneHost::final_answers` is
/// true only for a peer that lists the first.
pub const CAPABILITIES: &[&str] = &["bot-share-phone-final-answers"];

/// The answer to a provision or an admission.
#[derive(Debug, PartialEq, Eq)]
pub enum Grant {
    /// The device id bound to the public key, made if there was none.
    Key(String),
    /// For a provision, final: no key will ever be bound here for this caller and public key.
    /// For an admission, not final: the bot is not shared with that account now, and a later
    /// grant admits the computer (an empty key is never admitted).
    Refused,
}

/// A teammate's computer (`parent` None) or a phone provisioned under one.
#[derive(Debug, PartialEq, Eq)]
pub struct ShareDevice {
    pub device: String,
    pub bot: String,
    pub account: String,
    pub parent: Option<String>,
    pub public: String,
}

/// An authenticated bot-share connection. Child keys and workspace views
/// cannot ask for another device key, even with a valid parent identifier.
pub(crate) struct Computer<'a> {
    pub device: &'a str,
    pub child: bool,
    pub workspace_view: bool,
}

fn computer(t: &Transaction, source: &Computer) -> Result<()> {
    crate::store::require_switch(t)?;
    if crate::pairing::share_computer(source.device,true,crate::outbox::sharing_on(t)?,
        source.child,source.workspace_view).is_none()
    {
        return Err(crate::fault("access_denied"));
    }
    let parent: Option<(String,String)> = t.query_row(
        "SELECT d.bot,d.account FROM share_devices d JOIN share_grants g
         ON g.bot=d.bot AND g.account=d.account WHERE d.device=? AND d.parent=''",
        [source.device], |r| Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
    let (bot,account) = parent.ok_or_else(|| crate::fault("access_denied"))?;
    if !crate::sharing::shared(t,&bot,&account)? {
        return Err(crate::fault("access_denied"));
    }
    Ok(())
}

fn schema(t: &Transaction) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS share_grants(
 bot TEXT NOT NULL, account TEXT NOT NULL, share_id TEXT NOT NULL UNIQUE,
 PRIMARY KEY(bot,account));
 -- parent is '' for a teammate's computer, else the computer's device id.
 CREATE TABLE IF NOT EXISTS share_devices(
 device TEXT PRIMARY KEY, bot TEXT NOT NULL, account TEXT NOT NULL,
 parent TEXT NOT NULL, public TEXT NOT NULL, UNIQUE(bot,account,parent,public));
 -- A phone public key that never gets a key under that computer again.
 CREATE TABLE IF NOT EXISTS share_tombstones(
 parent TEXT NOT NULL, public TEXT NOT NULL, PRIMARY KEY(parent,public));",
    )
    .map_err(db)
}

/// Keep device retirement in the owner's share-removal transaction.
pub(crate) fn remove_grant(t: &Transaction, bot: &str, account: &str) -> Result<usize> {
    schema(t)?;
    t.execute(
        "DELETE FROM share_tombstones WHERE parent IN (SELECT device FROM share_devices
         WHERE bot=? AND account=? AND parent='')",
        [bot, account],
    ).map_err(db)?;
    let ended = t.execute(
        "DELETE FROM share_devices WHERE bot=? AND account=?",
        [bot, account],
    ).map_err(db)?;
    t.execute(
        "DELETE FROM share_grants WHERE bot=? AND account=?",
        [bot, account],
    ).map_err(db)?;
    Ok(ended)
}

/// The bot and account whose standing grant has this share id, if `parent` is one of their
/// teammate computers. Share and device ids are random and never reused.
fn caller(t: &Transaction, parent: &str, share: &str) -> Result<Option<(String, String)>> {
    t.query_row(
        "SELECT d.bot,d.account FROM share_devices d JOIN share_grants g
        ON g.bot=d.bot AND g.account=d.account
        WHERE d.device=? AND d.parent='' AND g.share_id=?",
        [parent, share],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()
    .map_err(db)
}

/// H4 and H5: remove the caller's phone with this public key, if any, and tombstone it.
fn end_phone(t: &Transaction, parent: &str, public: &str) -> Result<Revoked> {
    let removed = t
        .execute(
            "DELETE FROM share_devices WHERE parent=? AND public=? AND parent!=''",
            [parent, public],
        )
        .map_err(db)?;
    t.execute(
        "INSERT OR IGNORE INTO share_tombstones VALUES(?,?)",
        [parent, public],
    )
    .map_err(db)?;
    Ok(if removed > 0 {
        Revoked::Ended
    } else {
        Revoked::NotKnown
    })
}

impl Host {
    pub(crate) fn device_list(&self, a: &Audience, bot: &str) -> Result<Vec<serde_json::Value>> {
        owner(a)?;
        self.lifecycle(|t| {
            schema(t)?;
            if !crate::outbox::sharing_on(t)? { return Ok(vec![]); }
            t.prepare("SELECT device,account,nullif(parent,'') FROM share_devices WHERE bot=?
                       ORDER BY account,parent,device")
                .and_then(|mut q| q.query_map([bot], |r| Ok(serde_json::json!({
                    "deviceId":r.get::<_,String>(0)?,"accountId":r.get::<_,String>(1)?,
                    "parentId":r.get::<_,Option<String>>(2)?
                })))?.collect()).map_err(db)
        })
    }

    pub(crate) fn device_revoke(&self, a: &Audience, bot: &str, device: &str) -> Result<bool> {
        owner(a)?;
        self.lifecycle(|t| {
            schema(t)?;
            let phone: Option<(String,String)> = t.query_row(
                "SELECT parent,public FROM share_devices WHERE bot=? AND device=? AND parent!=''",
                [bot,device], |r| Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
            let Some((parent,public)) = phone else { return Ok(false); };
            Ok(end_phone(t,&parent,&public)?==Revoked::Ended)
        })
    }

    /// H8: share the bot with the account. Returns the share id the teammate's computer lists;
    /// a standing grant keeps its id.
    pub fn grant_bot_share(&self, a: &Audience, bot: &str, account: &str) -> Result<String> {
        owner(a)?;
        self.lifecycle(|t| {
            schema(t)?;
            t.execute(
                "INSERT OR IGNORE INTO share_grants
                VALUES(?,?,'share-'||lower(hex(randomblob(16))))",
                [bot, account],
            )
            .map_err(db)?;
            t.query_row(
                "SELECT share_id FROM share_grants WHERE bot=? AND account=?",
                [bot, account],
                |r| r.get(0),
            )
            .map_err(db)
        })
    }

    /// H7: stop sharing the bot with the account. Every device of that bot and account ends
    /// in the same transaction. Its computers' device ids are never used again, so nothing is
    /// provisioned under them again and their tombstones go too. Returns how many devices ended.
    pub fn remove_bot_share(&self, a: &Audience, bot: &str, account: &str) -> Result<usize> {
        owner(a)?;
        self.lifecycle(|t| remove_grant(t, bot, account))
    }

    /// H9: the teammate's computer with this public key, found or added while the grant
    /// stands. Its device id is the `parent` of its phones.
    pub fn admit_share_computer(&self, bot: &str, account: &str, public: &str) -> Result<Grant> {
        self.lifecycle(|t| {
            schema(t)?;
            let granted = t
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM share_grants WHERE bot=? AND account=?)",
                    [bot, account],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?;
            if !granted || public.trim().is_empty() {
                return Ok(Grant::Refused);
            }
            t.execute(
                "INSERT OR IGNORE INTO share_devices
                VALUES('device-'||lower(hex(randomblob(16))),?,?,'',?)",
                [bot, account, public],
            )
            .map_err(db)?;
            t.query_row(
                "SELECT device FROM share_devices
                WHERE bot=? AND account=? AND parent='' AND public=?",
                [bot, account, public],
                |r| r.get(0),
            )
            .map(Grant::Key)
            .map_err(db)
        })
    }

    /// H1 to H3: the key of the caller's phone with this public key under `share`, made if
    /// there is none. Committed before it is returned, so a repeat after a lost answer gets
    /// the same answer.
    pub fn provision_share_phone(&self, parent: &str, share: &str, public: &str) -> Result<Grant> {
        self.provision_for(parent,share,public,None)
    }

    pub(crate) fn paired_provision(&self, source: &Computer, share: &str, public: &str) -> Result<Grant> {
        self.provision_for(source.device,share,public,Some(source))
    }

    fn provision_for(&self, parent: &str, share: &str, public: &str, source: Option<&Computer>) -> Result<Grant> {
        self.lifecycle(|t| {
            schema(t)?;
            if let Some(source) = source { computer(t,source)?; }
            // The caller must be a teammate's computer whose grant stands under this share id.
            let computer = caller(t, parent, share)?;
            let tombstoned = t
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM share_tombstones WHERE parent=? AND public=?)",
                    [parent, public],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?;
            let Some((bot, account)) = computer.filter(|_| !tombstoned) else {
                return Ok(Grant::Refused);
            };
            if public.trim().is_empty() {
                return Ok(Grant::Refused);
            }
            t.execute(
                "INSERT OR IGNORE INTO share_devices
                VALUES('device-'||lower(hex(randomblob(16))),?,?,?,?)",
                params![bot, account, parent, public],
            )
            .map_err(db)?;
            t.query_row(
                "SELECT device FROM share_devices
                WHERE bot=? AND account=? AND parent=? AND public=?",
                params![bot, account, parent, public],
                |r| r.get(0),
            )
            .map(Grant::Key)
            .map_err(db)
        })
    }

    /// H4, H5: end the caller's phone with this public key under `share` and refuse that key
    /// there for good. Ended or NotKnown is final once returned, so it is returned only when
    /// it is true for the share: a share id no longer granted held its phones under computers
    /// that H7 removed. A share granted to someone else is `wrong_share`, never an answer.
    pub fn end_share_phone(&self, parent: &str, share: &str, public: &str) -> Result<Revoked> {
        self.lifecycle(|t| {
            schema(t)?;
            if caller(t, parent, share)?.is_some() {
                return end_phone(t, parent, public);
            }
            let granted = t
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM share_grants WHERE share_id=?)",
                    [share],
                    |r| r.get::<_, bool>(0),
                )
                .map_err(db)?;
            match granted {
                true => Err(crate::fault("wrong_share")),
                false => Ok(Revoked::NotKnown),
            }
        })
    }

    /// H6: end the caller's own phone by device id (Orca `revokeBotSharePhone`), with the same
    /// tombstone. Another computer's phone, or an unknown id, is NotKnown and changes nothing.
    pub fn revoke_share_phone(&self, parent: &str, device: &str) -> Result<Revoked> {
        self.revoke_for(parent,device,None)
    }

    pub(crate) fn paired_revoke(&self, source: &Computer, device: &str) -> Result<Revoked> {
        self.revoke_for(source.device,device,Some(source))
    }

    fn revoke_for(&self, parent: &str, device: &str, source: Option<&Computer>) -> Result<Revoked> {
        self.lifecycle(|t| {
            schema(t)?;
            if let Some(source) = source { computer(t,source)?; }
            let public: Option<String> = t
                .query_row(
                    "SELECT public FROM share_devices WHERE device=? AND parent=? AND parent!=''",
                    [device, parent],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            match public {
                Some(public) => end_phone(t, parent, &public),
                None => Ok(Revoked::NotKnown),
            }
        })
    }

    /// Every teammate computer and phone the bot's shares hold now. For the owner only.
    pub fn share_devices(&self, a: &Audience) -> Result<Vec<ShareDevice>> {
        owner(a)?;
        self.lifecycle(|t| {
            schema(t)?;
            t.prepare("SELECT device,bot,account,parent,public FROM share_devices ORDER BY rowid")
                .and_then(|mut q| {
                    q.query_map([], |r| {
                        let parent: String = r.get(3)?;
                        Ok(ShareDevice {
                            device: r.get(0)?,
                            bot: r.get(1)?,
                            account: r.get(2)?,
                            parent: (!parent.is_empty()).then_some(parent),
                            public: r.get(4)?,
                        })
                    })?
                    .collect()
                })
                .map_err(db)
        })
    }
}
