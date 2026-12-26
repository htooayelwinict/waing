//! Owner review of connector access requests, following Orca 3036a454
//! bot-access-host.ts. A connector member is separate from a teammate share.
//! No request, decision or link opens a room or activates an inbound provider.
use super::{Audience, Host, Result, Transaction, bot_name, db, fault, owner, params};
use crate::store::require_switch;
use std::collections::HashSet;

const TABLES: &str = "
    CREATE TABLE IF NOT EXISTS access_workspaces(
        bot TEXT NOT NULL, source TEXT NOT NULL, workspace TEXT NOT NULL,
        PRIMARY KEY(bot,source,workspace));
    CREATE TABLE IF NOT EXISTS access_members(
        bot TEXT NOT NULL, source TEXT NOT NULL, workspace TEXT NOT NULL,
        person TEXT NOT NULL, name TEXT NOT NULL, avatar TEXT,
        PRIMARY KEY(bot,source,workspace,person));
    CREATE TABLE IF NOT EXISTS access_decisions(
        bot TEXT NOT NULL, request TEXT NOT NULL, granted INTEGER NOT NULL, device TEXT,
        PRIMARY KEY(bot,request));
    CREATE TRIGGER IF NOT EXISTS drop_bot_access AFTER DELETE ON bots BEGIN
        DELETE FROM access_workspaces WHERE bot=OLD.id;
        DELETE FROM access_members WHERE bot=OLD.id;
        DELETE FROM access_decisions WHERE bot=OLD.id;
    END;";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Source {
    Slack,
    Linear,
}
impl Source {
    fn name(self) -> &'static str {
        match self {
            Self::Slack => "slack",
            Self::Linear => "linear",
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Requester {
    pub id: String,
    pub name: String,
    pub handle: String,
    pub detail: String,
    pub avatar_url: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    pub id: String,
    pub bot: String,
    pub source: Source,
    pub workspace: String,
    pub workspace_name: String,
    pub requester: Requester,
    pub created_at: i64,
    pub expires_at: i64,
}

#[derive(Clone, Default)]
pub struct Batch {
    pub waiting: Vec<Request>,
    pub granted: Vec<Request>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Member {
    pub source: Source,
    pub workspace: String,
    pub id: String,
    pub name: String,
    pub avatar_url: Option<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    Grant,
    Decline,
}

#[derive(Debug, Eq, PartialEq)]
pub enum Review {
    Redeemed(Request),
    NotHere,
    NotOwner,
    Expired,
    Unsupported,
    Failed,
}

/// Supplied only by the host's authenticated account adapter. A successful
/// decision means the account accepted exactly that choice. The service owns
/// expiry and atomic token consumption across devices.
pub trait AccessCloud {
    fn requests(&mut self) -> Result<Batch>;
    fn decide(&mut self, request_id: &str, choice: Decision) -> Result<()>;
    fn redeem(&mut self, token: &str, local_bots: &[String]) -> Result<Request>;
}

fn identifier(s: &str) -> bool {
    !s.trim().is_empty() && s.encode_utf16().count() <= 128 && !s.chars().any(char::is_control)
}

fn avatar(s: &str) -> bool {
    let Some(url) = s.strip_prefix("https://") else { return false };
    let host = url.split(['/', '?', '#']).next().unwrap_or_default();
    s.len() <= 2048 && !s.chars().any(char::is_control)
        && host.split('.').all(|part| !part.is_empty()
            && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'))
        && (host.ends_with(".slack-edge.com")
            || matches!(host, "avatars.githubusercontent.com" | "public.linear.app"))
}

fn validate(r: &mut Request) -> Result<()> {
    if !identifier(&r.id) || !identifier(&r.bot)
        || r.workspace.trim().is_empty() || r.requester.id.trim().is_empty()
    {
        return Err(fault("invalid_response"));
    }
    if r.requester.avatar_url.as_deref().is_some_and(|url| !avatar(url)) {
        r.requester.avatar_url = None;
    }
    Ok(())
}

enum State {
    Elsewhere,
    Listed,
    Full,
    Add,
}

fn state(t: &Transaction<'_>, r: &Request) -> Result<State> {
    let here: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM access_workspaces a JOIN bots b ON b.id=a.bot
         WHERE a.bot=? AND a.source=? AND a.workspace=?)",
        params![r.bot, r.source.name(), r.workspace], |row| row.get(0),
    ).map_err(db)?;
    if !here {
        return Ok(State::Elsewhere);
    }
    let (total, local, listed): (i64, i64, bool) = t.query_row(
        "SELECT count(*), count(*) FILTER (WHERE source=?2 AND workspace=?3),
                count(*) FILTER (WHERE source=?2 AND workspace=?3 AND person=?4)
         FROM access_members WHERE bot=?1",
        params![r.bot, r.source.name(), r.workspace, r.requester.id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    ).map_err(db)?;
    Ok(if listed {
        State::Listed
    } else if total >= 200 || (r.source == Source::Linear && local >= 50) {
        State::Full
    } else {
        State::Add
    })
}

impl Host {
    /// Replace the connected workspace IDs for one service from trusted host
    /// configuration. Disconnecting it preserves the saved people.
    pub fn access_workspaces(
        &self, who: &Audience, bot: &str, source: Source, ids: &[&str],
    ) -> Result<()> {
        owner(who)?;
        if ids.len() > 8 || ids.iter().any(|v| v.trim().is_empty())
            || ids.iter().collect::<HashSet<_>>().len() != ids.len()
        {
            return Err(fault("invalid_request"));
        }
        self.with_tables(TABLES, |t| {
            bot_name(t, bot)?;
            t.execute("DELETE FROM access_workspaces WHERE bot=? AND source=?",
                      params![bot, source.name()]).map_err(db)?;
            for workspace in ids {
                t.execute("INSERT INTO access_workspaces VALUES(?,?,?)",
                          params![bot, source.name(), workspace]).map_err(db)?;
            }
            Ok(())
        })
    }

    pub fn access_members(&self, who: &Audience, bot: &str) -> Result<Vec<Member>> {
        owner(who)?;
        self.with_tables(TABLES, |t| {
            bot_name(t, bot)?;
            let mut query = t.prepare(
                "SELECT source,workspace,person,name,avatar FROM access_members
                 WHERE bot=? ORDER BY rowid",
            ).map_err(db)?;
            query.query_map([bot], |row| {
                let source = match row.get::<_, String>(0)?.as_str() {
                    "slack" => Source::Slack,
                    "linear" => Source::Linear,
                    _ => return Err(rusqlite::Error::InvalidQuery),
                };
                Ok(Member { source, workspace: row.get(1)?, id: row.get(2)?,
                    name: row.get(3)?, avatar_url: row.get(4)? })
            }).map_err(db)?.collect::<rusqlite::Result<_>>().map_err(db)
        })
    }

    fn local_requests(&self, cloud: &mut dyn AccessCloud) -> Result<Batch> {
        let mut batch = cloud.requests()?;
        if batch.waiting.len() > 200 || batch.granted.len() > 200 {
            return Err(fault("invalid_response"));
        }
        let mut ids = HashSet::new();
        for r in batch.waiting.iter_mut().chain(&mut batch.granted) {
            validate(r)?;
            if !ids.insert(r.id.clone()) {
                return Err(fault("invalid_response"));
            }
        }
        self.with_tables(TABLES, |t| {
            require_switch(t)?;
            let mut local = Batch::default();
            for (requests, out) in [(batch.waiting, &mut local.waiting), (batch.granted, &mut local.granted)] {
                for r in requests {
                    if !matches!(state(t, &r)?, State::Elsewhere) {
                        out.push(r);
                    }
                }
            }
            Ok(local)
        })
    }

    fn add_granted(&self, request: &Request) -> Result<()> {
        self.with_tables(TABLES, |t| {
            require_switch(t)?;
            match state(t, request)? {
                State::Listed => return Ok(()),
                State::Add => (),
                _ => return Err(fault("granted_not_added")),
            }
            let p = &request.requester;
            let name = [&p.name, &p.handle, &p.id].into_iter().find(|s| !s.is_empty()).unwrap();
            t.execute("INSERT INTO access_members VALUES(?,?,?,?,?,?)",
                      params![request.bot, request.source.name(), request.workspace,
                              p.id, name, p.avatar_url]).map_err(db)?;
            Ok(())
        }).map_err(|_| fault("granted_not_added"))
    }

    pub fn access_list(&self, who: &Audience, cloud: &mut dyn AccessCloud) -> Result<Vec<Request>> {
        owner(who)?;
        match require_switch(&*self.connection()?) {
            Err(e) if e.code == "bots_disabled" => return Ok(vec![]),
            other => other?,
        }
        let batch = self.local_requests(cloud)?;
        // An unavailable local edit is retried on the next authoritative read.
        for grant in batch.granted {
            let _ = self.add_granted(&grant);
        }
        Ok(batch.waiting)
    }

    /// Only the trusted host supplies the audience and optional paired-device
    /// audit ID. Requester identity always comes from a fresh cloud read.
    pub fn access_decide(
        &self, who: &Audience, cloud: &mut dyn AccessCloud, id: &str,
        choice: Decision, device: Option<&str>,
    ) -> Result<()> {
        owner(who)?;
        require_switch(&*self.connection()?)?;
        if !identifier(id) || device.is_some_and(|d| !identifier(d)) {
            return Err(fault("invalid_request"));
        }
        // A known teammate computer or one of its delegated phones cannot
        // answer under the owner's account. The device ID grants no authority.
        if let Some(device) = device
            && self.share_devices(who)?.iter().any(|d| d.device == device)
        {
            return Err(fault("denied"));
        }
        let batch = self.local_requests(cloud)?;
        let Some(request) = batch.waiting.iter().find(|r| r.id == id) else {
            if choice == Decision::Grant && let Some(r) = batch.granted.iter().find(|r| r.id == id) {
                return self.add_granted(r);
            }
            return Err(fault("expired"));
        };
        self.with_tables(TABLES, |t| {
            require_switch(t)?;
            match state(t, request)? {
                State::Elsewhere => Err(fault("not_this_host")),
                State::Full if choice == Decision::Grant => Err(fault("full")),
                _ => Ok(()),
            }
        })?;
        // No database guard crosses the cloud call. A lost race to Decline
        // or an ambiguous response cannot authorize an optimistic local add.
        cloud.decide(id, choice)?;
        self.with_tables(TABLES, |t| {
            bot_name(t, &request.bot)?;
            t.execute("INSERT OR IGNORE INTO access_decisions VALUES(?,?,?,?)",
                      params![request.bot, id, choice == Decision::Grant, device]).map_err(db)?;
            Ok(())
        }).map_err(|e| if choice == Decision::Grant { fault("granted_not_added") } else { e })?;
        if choice == Decision::Grant {
            self.add_granted(request)?;
        }
        Ok(())
    }

    /// Reviewing a link never answers the request. Only the cloud sees the
    /// single-use token and only after this host has a matching local bot.
    pub fn access_redeem(
        &self, who: &Audience, cloud: Option<&mut dyn AccessCloud>,
        token: &str, bot: Option<&str>,
    ) -> Result<Review> {
        owner(who)?;
        require_switch(&*self.connection()?)?;
        if token.len() != 43 || !token.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            || bot.is_some_and(|v| !identifier(v))
        {
            return Err(fault("invalid_request"));
        }
        let bots: Vec<_> = self.roster(who)?.into_iter().map(|(id, _)| id).collect();
        if bots.is_empty() || bot.is_some_and(|b| !bots.iter().any(|id| id == b)) {
            return Ok(Review::NotHere);
        }
        let Some(cloud) = cloud else { return Ok(Review::Unsupported) };
        Ok(match cloud.redeem(token, &bots) {
            Ok(mut r) => {
                if validate(&mut r).is_err() || !bots.contains(&r.bot)
                    || bot.is_some_and(|id| id != r.bot)
                {
                    Review::Failed
                } else {
                    Review::Redeemed(r)
                }
            }
            Err(e) => match e.code {
                "not_owner" => Review::NotOwner,
                "not_here" => Review::NotHere,
                "expired" => Review::Expired,
                "signed_out" => Review::Unsupported,
                _ => Review::Failed,
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Audience::{Other, Owner, Teammate};
    use serde_json::json;

    #[derive(Default)]
    struct Cloud<'a> {
        batch: Batch,
        reads: usize,
        answers: Vec<Decision>,
        fail: bool,
        during_ack: Option<Box<dyn FnOnce() + 'a>>,
        redemptions: usize,
    }
    impl AccessCloud for Cloud<'_> {
        fn requests(&mut self) -> Result<Batch> {
            self.reads += 1;
            Ok(self.batch.clone())
        }

        fn decide(&mut self, id: &str, choice: Decision) -> Result<()> {
            self.answers.push(choice);
            if let Some(change) = self.during_ack.take() {
                change();
            }
            if self.fail {
                return Err(fault("expired"));
            }
            let pos = self.batch.waiting.iter().position(|r| r.id == id).unwrap();
            let request = self.batch.waiting.remove(pos);
            if choice == Decision::Grant {
                self.batch.granted.push(request);
            }
            Ok(())
        }

        fn redeem(&mut self, _: &str, bots: &[String]) -> Result<Request> {
            let request = &self.batch.waiting[0];
            if !bots.contains(&request.bot) {
                return Err(fault("not_here"));
            }
            self.redemptions += 1;
            if self.redemptions > 1 {
                return Err(fault("expired"));
            }
            Ok(request.clone())
        }
    }

    fn seed(h: &Host) -> Request {
        let view = h.roster_change("local", json!({"action":"bots.create","target":"local",
            "operation_id":"create-access","name":"Ivy"})).unwrap();
        let bot = view["bot"]["id"].as_str().unwrap().to_owned();
        h.access_workspaces(&Owner, &bot, Source::Slack, &["team"]).unwrap();
        Request {
            id: "grant".into(), bot, source: Source::Slack,
            workspace: "team".into(), workspace_name: "Team".into(),
            requester: Requester { id: "person".into(), name: String::new(),
                handle: "alias".into(), detail: "Person".into(), avatar_url: None },
            created_at: 1, expires_at: 100,
        }
    }

    #[test]
    fn decide_rereads_and_waits_for_the_cloud_then_recovers_only_the_add() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let req = seed(&h);
        let members = || h.access_members(&Owner, &req.bot).unwrap();
        let mut cloud = Cloud::default();
        cloud.batch.waiting.push(req.clone());
        for who in [Other, Teammate("owner".into())] {
            assert!(h.access_list(&who, &mut cloud).is_err());
            assert!(h.access_decide(&who, &mut cloud, &req.id, Decision::Grant, None).is_err());
        }
        assert_eq!(cloud.reads, 0);
        cloud.fail = true;
        assert_eq!(h.access_decide(&Owner, &mut cloud, &req.id, Decision::Grant, None)
            .unwrap_err().code, "expired");
        assert!(members().is_empty());
        cloud.fail = false;
        cloud.during_ack = Some(Box::new(|| {
            assert!(members().is_empty());
            h.access_workspaces(&Owner, &req.bot, Source::Slack, &[]).unwrap();
        }));
        assert_eq!(h.access_decide(&Owner, &mut cloud, &req.id, Decision::Grant, None)
            .unwrap_err().code, "granted_not_added");
        assert!(members().is_empty());
        assert!(h.access_list(&Owner, &mut cloud).unwrap().is_empty());
        assert!(members().is_empty());
        h.access_workspaces(&Owner, &req.bot, Source::Slack, &["team"]).unwrap();
        let batch = cloud.batch.clone();
        drop(cloud);
        drop(h);
        let h = crate::open(dir.path()).unwrap();
        let mut cloud = Cloud { batch, ..Default::default() };
        assert!(h.access_list(&Owner, &mut cloud).unwrap().is_empty());
        h.access_decide(&Owner, &mut cloud, &req.id, Decision::Grant, None).unwrap();
        assert_eq!(h.access_decide(&Owner, &mut cloud, &req.id, Decision::Decline, None)
            .unwrap_err().code, "expired");
        assert!(cloud.answers.is_empty());
        let saved = h.access_members(&Owner, &req.bot).unwrap();
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "alias");
        assert!(!h.shared_with(&req.bot, &req.requester.id).unwrap());
    }

    #[test]
    fn same_person_is_scoped_by_service_and_workspace_and_capacity_precedes_ack() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let req = seed(&h);
        let mut linear = req.clone();
        linear.id = "linear".into();
        linear.source = Source::Linear;
        let mut cloud = Cloud::default();
        cloud.batch.waiting = vec![req.clone(), linear.clone()];
        assert_eq!(h.access_list(&Owner, &mut cloud).unwrap(), [req.clone()]);
        h.access_workspaces(&Owner, &req.bot, Source::Linear, &["team"]).unwrap();
        for r in [&req, &linear] {
            h.access_decide(&Owner, &mut cloud, &r.id, Decision::Grant, None).unwrap();
        }
        assert_eq!(h.access_members(&Owner, &req.bot).unwrap().len(), 2);
        cloud.batch.granted.clear();
        for i in 1..50 {
            let mut next = linear.clone();
            next.id = format!("granted-{i}");
            next.requester.id = format!("user-{i}");
            cloud.batch.granted.push(next);
        }
        h.access_list(&Owner, &mut cloud).unwrap();
        let mut full = linear.clone();
        full.id = "extra".into();
        full.requester.id = "extra".into();
        cloud.batch.waiting.push(full);
        assert_eq!(h.access_decide(&Owner, &mut cloud, "extra", Decision::Grant, None)
            .unwrap_err().code, "full");
        assert_eq!(cloud.answers.len(), 2);
        h.access_decide(&Owner, &mut cloud, "extra", Decision::Decline, None).unwrap();
        assert_eq!(h.access_members(&Owner, &req.bot).unwrap().len(), 51);
    }

    #[test]
    fn delegated_device_cannot_supply_an_owner_answer() {
        use crate::share_devices::Grant;
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let req = seed(&h);
        let share = h.grant_bot_share(&Owner, &req.bot, "colleague").unwrap();
        let Grant::Key(parent) = h.admit_share_computer(&req.bot, "colleague", "computer").unwrap()
            else { panic!("missing test computer") };
        let Grant::Key(phone) = h.provision_share_phone(&parent, &share, "phone").unwrap()
            else { panic!("missing test phone") };
        let mut cloud = Cloud::default();
        cloud.batch.waiting.push(req.clone());
        for id in [&parent, &phone] {
            assert_eq!(h.access_decide(&Owner, &mut cloud, &req.id, Decision::Grant, Some(id))
                .unwrap_err().code, "denied");
        }
        assert_eq!(cloud.reads, 0);
        h.access_decide(&Owner, &mut cloud, &req.id, Decision::Decline, Some("owner-device")).unwrap();
        let device: String = h.connection().unwrap().query_row(
            "SELECT device FROM access_decisions WHERE bot=? AND granted=0", [&req.bot], |r| r.get(0),
        ).unwrap();
        assert_eq!(device, "owner-device");
        assert!(h.access_members(&Owner, &req.bot).unwrap().is_empty());
    }

    #[test]
    fn disabled_and_ambiguous_lists_cannot_recover_a_grant() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let req = seed(&h);
        let mut cloud = Cloud::default();
        cloud.batch.granted.push(req.clone());
        h.set_team_blocked(true).unwrap();
        assert!(h.access_list(&Owner, &mut cloud).unwrap().is_empty());
        assert_eq!(cloud.reads, 0);
        h.set_team_blocked(false).unwrap();
        cloud.batch.waiting.push(req.clone());
        assert!(h.access_list(&Owner, &mut cloud).is_err());
        assert!(h.access_members(&Owner, &req.bot).unwrap().is_empty());
    }

    #[test]
    fn review_is_single_use_and_never_grants_or_spends_a_wrong_host_link() {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let req = seed(&h);
        let mut cloud = Cloud::default();
        cloud.batch.waiting.push(req.clone());
        let token = "a".repeat(43);
        assert!(h.access_redeem(&Other, Some(&mut cloud), &token, None).is_err());
        assert!(h.access_redeem(&Owner, Some(&mut cloud), "bad", None).is_err());
        assert_eq!(h.access_redeem(&Owner, None, &token, None).unwrap(), Review::Unsupported);
        assert_eq!(h.access_redeem(&Owner, Some(&mut cloud), &token, Some("other")).unwrap(),
                   Review::NotHere);
        assert_eq!(cloud.redemptions, 0);
        assert_eq!(h.access_redeem(&Owner, Some(&mut cloud), &token, Some(&req.bot)).unwrap(),
                   Review::Redeemed(req.clone()));
        assert_eq!(h.access_redeem(&Owner, Some(&mut cloud), &token, None).unwrap(), Review::Expired);
        assert!(h.access_members(&Owner, &req.bot).unwrap().is_empty());
        assert!(cloud.answers.is_empty());
    }
}
