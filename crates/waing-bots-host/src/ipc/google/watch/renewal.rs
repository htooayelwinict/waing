//! The managed owner holds the exclusive profile directory lock. Refresh
//! outside IPC locks and serialize publication with the mailbox poll gate.
use super::*;
use waing_bots_transport::google::workspace::Failure;
use waing_bots_wire::google_owner::Action;

#[derive(Default)]
pub(super) struct Worker {
    next: Option<Instant>,
    job: Option<std::thread::JoinHandle<()>>,
    active: HashMap<String, std::thread::JoinHandle<()>>,
    cleanup: Option<std::thread::JoinHandle<()>>,
    turn: usize,
}

pub(super) fn tables(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS inbox_identity(account TEXT PRIMARY KEY,identity TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS inbox_renewal(
        account TEXT PRIMARY KEY,generation INTEGER NOT NULL,slot TEXT UNIQUE NOT NULL,
        rejected INTEGER NOT NULL DEFAULT 0,retry INTEGER NOT NULL DEFAULT 0);
        CREATE TABLE IF NOT EXISTS inbox_unattended(
        rule TEXT PRIMARY KEY,account TEXT,generation INTEGER,bot TEXT,home TEXT,sender TEXT,
        since INTEGER,revision INTEGER,access INTEGER);
        CREATE TABLE IF NOT EXISTS inbox_retired(slot TEXT PRIMARY KEY);
        CREATE TABLE IF NOT EXISTS inbox_staging(slot TEXT PRIMARY KEY,owner TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS inbox_published AFTER INSERT ON inbox_renewal BEGIN
            DELETE FROM inbox_staging WHERE slot=NEW.slot;
        END;
        CREATE TRIGGER IF NOT EXISTS inbox_rotated AFTER UPDATE OF slot ON inbox_renewal BEGIN
            DELETE FROM inbox_staging WHERE slot=NEW.slot;
        END;
        CREATE TRIGGER IF NOT EXISTS inbox_forget AFTER UPDATE OF generation ON google_accounts BEGIN
            INSERT OR IGNORE INTO inbox_retired SELECT slot FROM inbox_renewal WHERE account=OLD.email;
            DELETE FROM inbox_renewal WHERE account=OLD.email;
            DELETE FROM inbox_unattended WHERE account=OLD.email;
        END;").map_err(db)
}
pub(super) fn remember(
    t: &Transaction<'_>,
    address: &str,
    generation: i64,
    slot: &str,
) -> Result<()> {
    t.execute(
        "INSERT INTO inbox_renewal(account,generation,slot) VALUES(?,?,?)",
        params![address, generation, slot],
    )
    .map(drop)
    .map_err(db)
}
pub(super) fn saved(t: &Transaction<'_>, address: &str, generation: i64) -> Result<bool> {
    t.prepare("SELECT 1 FROM inbox_renewal WHERE account=? AND generation=?")
        .and_then(|mut q| q.exists(params![address, generation]))
        .map_err(db)
}

struct Ticket {
    account: String,
    generation: i64,
    slot: String,
    rejected: i64,
    identity: String,
}
impl Ticket {
    fn due(&self, s: &State) -> bool {
        self.rejected == 1
            || !s.sessions.get(&self.account).is_some_and(|v| {
                v.generation == self.generation
                    && v.expires
                        > Instant::now()
                            + Duration::from_secs(285)
                                .min(v.expires.saturating_duration_since(v.attached) / 2)
            })
    }

    fn current(&self, t: &Transaction<'_>) -> Result<bool> {
        t.prepare("SELECT 1 FROM inbox_renewal r JOIN google_accounts a ON a.email=r.account
            AND a.generation=r.generation AND a.scopes IS NOT NULL JOIN inbox_identity i ON i.account=r.account
            WHERE r.account=? AND r.generation=? AND r.slot=? AND r.rejected=? AND i.identity=?")
            .and_then(|mut q|q.exists(params![self.account,self.generation,self.slot,self.rejected,self.identity])).map_err(db)
    }

    fn matches(&self, client: &str, subject: &str) -> bool {
        sha256(waing_bots_wire::canonical(&json!([client, subject])).as_bytes()) == self.identity
    }

    fn exchange(&self, h: &Host) -> std::result::Result<Ready, Failure> {
        let saved = vault::load(h, &self.account, &self.slot).map_err(|_| Failure::Unavailable)?;
        if !self.matches(saved.client.id(), &saved.subject) {
            return Err(Failure::Denied);
        }
        if !h.lifecycle(|t| self.current(t)).unwrap_or(false) {
            return Err(Failure::Unavailable);
        }
        let start = Instant::now();
        let (transport, scopes, subject, ttl, refresh) =
            saved.client.refresh_inbox(&saved.refresh, |form| {
                WorkspaceSession::remembered_inbox(form, &self.account, Some(&saved.refresh))
            })?;
        let grant =
            InboxGrant::verify(&subject, &self.account, &scopes).map_err(|_| Failure::Denied)?;
        if subject != saved.subject || ttl <= 15 {
            return Err(Failure::Denied);
        }
        let slot = if refresh != saved.refresh {
            Some(
                vault::save(h, &self.account, &saved.client, &subject, &refresh)
                    .map_err(|_| Failure::Unavailable)?,
            )
        } else {
            None
        };
        Ok(Ready {
            transport,
            grant,
            client: saved.client.id().into(),
            expires: start + Duration::from_secs(ttl - 15),
            slot,
        })
    }
}
struct Ready {
    transport: WorkspaceSession,
    grant: InboxGrant,
    client: String,
    expires: Instant,
    slot: Option<String>,
}

impl State {
    fn commit_refresh(&mut self, h: &Host, ticket: &Ticket, ready: Ready) -> Result<()> {
        let address = &ticket.account;
        let generation = ticket.generation;
        if self.stopped
            || ready.expires <= Instant::now()
            || ready.grant.email() != address
            || !ticket.matches(&ready.client, ready.grant.subject())
        {
            return Err(stale());
        }
        let mut sessions = h.google_sessions.lock().map_err(|_| storage())?;
        h.lifecycle(|t|{
            if !ticket.current(t)? {return Err(stale())}
            if let Some(slot)=&ready.slot {
                t.execute("INSERT INTO inbox_retired VALUES(?)",[&ticket.slot]).map_err(db)?;
                t.execute("UPDATE inbox_renewal SET slot=? WHERE account=?",params![slot,address]).map_err(db)?;
            }
            t.execute("UPDATE inbox_renewal SET retry=0,rejected=CASE WHEN rejected=1 THEN 2 ELSE rejected END WHERE account=?",[address]).map_err(db)?;
            Ok(())
        })?;
        let rotation = if let Some(prior) = self
            .sessions
            .get(address)
            .filter(|s| s.generation == generation)
        {
            self.accounts
                .accept_rotation(
                    &ready.grant,
                    &ready.client,
                    generation as u64,
                    prior.rotation,
                    ready.expires,
                )
                .map_err(|_| stale())?
        } else {
            self.accounts
                .attach(ready.grant, &ready.client, generation as u64, ready.expires)
                .map_err(|_| stale())?;
            0
        };
        self.sessions.insert(
            address.clone(),
            Session {
                generation,
                rotation,
                attached: Instant::now(),
                expires: ready.expires,
            },
        );
        sessions.insert(address.clone(), (generation, Arc::new(ready.transport)));
        Ok(())
    }

    fn restore(&mut self, h: &Host, approvals: &Approvals, address: &str) -> Result<()> {
        if self.stopped {
            return Err(stale());
        }
        let ids = h.lifecycle(|t| {
            let mut q = t
                .prepare("SELECT rule FROM inbox_unattended WHERE account=?")
                .map_err(db)?;
            q.query_map([address], |r| r.get::<_, String>(0))
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)
        })?;
        for id in ids {
            if !self.active.contains_key(&id) {
                let _ = self.bind_watch(h, approvals, Action::Continue, &id, true);
            }
        }
        Ok(())
    }
}

impl Owner {
    pub(in crate::ipc) fn maintain(&self, h: &Host, approvals: Arc<Approvals>) {
        let Ok(mut s) = self.0.try_lock() else { return };
        if s.stopped
            || s.renewal.next.is_some_and(|n| n > Instant::now())
            || s.renewal.job.as_ref().is_some_and(|j| !j.is_finished())
        {
            return;
        }
        s.renewal.next = Some(Instant::now() + Duration::from_secs(10));
        let owner = Owner(self.0.clone());
        let host = h.clone();
        s.renewal.job = std::thread::Builder::new()
            .spawn(move || {
                let _ = owner.scan(&host, approvals);
            })
            .ok();
    }

    fn candidates(h: &Host) -> Result<Vec<Ticket>> {
        let dbh = h.connection()?;
        if !crate::store::has_table(&dbh, "inbox_renewal")? {
            return Ok(vec![]);
        }
        let tickets = dbh
            .prepare(
                "SELECT r.account,r.generation,r.slot,r.rejected,i.identity
            FROM inbox_renewal r JOIN inbox_identity i ON i.account=r.account
            WHERE r.retry<=? ORDER BY r.account",
            )
            .map_err(db)?
            .query_map([now()], |r| {
                Ok(Ticket {
                    account: r.get(0)?,
                    generation: r.get(1)?,
                    slot: r.get(2)?,
                    rejected: r.get(3)?,
                    identity: r.get(4)?,
                })
            })
            .map_err(db)?
            .collect::<rusqlite::Result<Vec<_>>>()
            .map_err(db)?;
        Ok(tickets)
    }

    fn scan(&self, h: &Host, approvals: Arc<Approvals>) -> Result<()> {
        let mut tickets = Self::candidates(h)?;
        let mut s = self.0.lock().map_err(|_| storage())?;
        if s.stopped {
            return Ok(());
        }
        let worker = &mut s.renewal;
        worker.active.retain(|_, job| !job.is_finished());
        if worker.cleanup.as_ref().is_none_or(|j| j.is_finished())
            && {
                let dbh = h.connection()?;
                crate::store::has_table(&dbh,"inbox_retired")? && dbh.query_row(
                    "SELECT EXISTS(SELECT 1 FROM inbox_retired) OR EXISTS(SELECT 1 FROM inbox_staging WHERE owner<>?)",
                    [&h.instance],|r|r.get::<_,bool>(0)).map_err(db)?
            }
        {
            let host = h.clone();
            worker.cleanup = std::thread::Builder::new()
                .spawn(move || {
                    let _ = Self::cleanup(&host);
                })
                .ok();
        }
        let n = tickets.len();
        if n > 0 {
            tickets.rotate_left(worker.turn % n);
            worker.turn = worker.turn.wrapping_add(1);
        }
        for ticket in tickets {
            if s.renewal.active.contains_key(&ticket.account) {
                continue;
            }
            if !ticket.due(&s) {
                s.restore(h, &approvals, &ticket.account)?;
                continue;
            }
            if s.renewal.active.len() >= 4 {
                continue;
            }
            let owner = Owner(self.0.clone());
            let host = h.clone();
            let approval = approvals.clone();
            let address = ticket.account.clone();
            if let Ok(job) = std::thread::Builder::new().spawn(move || {
                let _ = owner.refresh(&host, &approval, &ticket, || ticket.exchange(&host));
            }) {
                s.renewal.active.insert(address, job);
            }
        }
        Ok(())
    }

    fn cleanup(h: &Host) -> Result<()> {
        let retired = h.lifecycle(|t| {
            t.execute(
                "INSERT OR IGNORE INTO inbox_retired SELECT slot FROM inbox_staging WHERE owner<>?",
                [&h.instance],
            )
            .map_err(db)?;
            t.execute("DELETE FROM inbox_staging WHERE owner<>?", [&h.instance])
                .map_err(db)?;
            let mut q = t
                .prepare("SELECT slot FROM inbox_retired ORDER BY rowid LIMIT 8")
                .map_err(db)?;
            q.query_map([], |r| r.get::<_, String>(0))
                .map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>()
                .map_err(db)
        })?;
        for slot in retired {
            let removed = vault::remove(h, &slot).is_ok();
            h.lifecycle(|t|{
                let sql=if removed {"DELETE FROM inbox_retired WHERE slot=?"}
                    else {"UPDATE inbox_retired SET rowid=(SELECT max(rowid)+1 FROM inbox_retired) WHERE slot=?"};
                t.execute(sql,[&slot]).map(drop).map_err(db)
            })?;
        }
        Ok(())
    }

    fn refresh(
        &self,
        h: &Host,
        approvals: &Approvals,
        ticket: &Ticket,
        exchange: impl FnOnce() -> std::result::Result<Ready, Failure>,
    ) -> Result<()> {
        let address = &ticket.account;
        let generation = ticket.generation;
        let bucket =
            sha256(waing_bots_wire::canonical(&json!([address, "gmail", generation])).as_bytes());
        h.with_recovery(&format!("google-source:{bucket}"),||{
            if !h.lifecycle(|t|ticket.current(t))? {return Err(stale())}
            if self.0.lock().map_err(|_|storage())?.stopped {return Err(stale())}
            let result=exchange();
            let mut s=self.0.lock().map_err(|_|storage())?;
            match result {
                Ok(ready)=>{
                    let staged=ready.slot.clone();
                    if let Err(e)=s.commit_refresh(h,ticket,ready){
                        drop(s);
                        if let Some(slot)=staged {
                            vault::abandon(h,&slot)?;
                            h.lifecycle(|t|t.execute("INSERT OR IGNORE INTO inbox_retired SELECT ?1 WHERE NOT EXISTS(
                                SELECT 1 FROM inbox_renewal WHERE slot=?1)",[slot]).map(drop).map_err(db))?;
                        }
                        return Err(e)
                    }
                    s.restore(h,approvals,address)
                }
                Err(Failure::Unavailable)=>h.lifecycle(|t|{
                    if ticket.current(t)? {
                        t.execute("UPDATE inbox_renewal SET retry=? WHERE account=?",params![now()+60,address]).map_err(db)?;
                    }
                    Ok(())
                }),
                Err(_)=>{
                    let mut sessions=h.google_sessions.lock().map_err(|_|storage())?;
                    h.lifecycle(|t|{
                        if !ticket.current(t)? {return Err(stale())}
                        disconnect(t,address,Some(generation))
                    })?;
                    let _=s.accounts.revoke(address,generation as u64);
                    s.active.retain(|_,(a,_)|a!=address);
                    s.sessions.remove(address);
                    sessions.remove(address);
                    Ok(())
                }
            }
        })
    }
}

#[cfg(test)]
impl Owner {
    pub(in crate::ipc::google) fn remember_fixture(&self, h: &Host, account: &str) {
        h.lifecycle(|t| remember(t, account, 1, "fixture")).unwrap()
    }
    pub(in crate::ipc::google) fn restore_fixture(
        &self,
        h: &Host,
        approvals: &Approvals,
        account: &str,
    ) {
        let scopes = waing_connectors::google::consent::action_scopes(&[WATCH]).unwrap();
        let client = "test.apps.googleusercontent.com";
        let subject = "fixture-subject";
        let ticket = Self::candidates(h)
            .unwrap()
            .into_iter()
            .find(|t| t.account == account)
            .unwrap();
        assert!(ticket.due(&self.0.lock().unwrap()));
        self.refresh(h, approvals, &ticket, || {
            Ok(Ready {
                transport: WorkspaceSession::fixture(41111),
                grant: InboxGrant::verify(subject, account, &scopes).unwrap(),
                client: client.into(),
                expires: Instant::now() + Duration::from_secs(3600),
                slot: None,
            })
        })
        .unwrap()
    }
}

#[test]
fn temporary_hold_does_not_erase_grant_and_late_rotation_loses_to_disconnect() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let owner = Owner::default();
    let approvals = Approvals::new(|_| panic!("model"));
    let address = "one@example.org";
    let client = "test.apps.googleusercontent.com";
    let subject = "fixture-subject";
    let scopes = waing_connectors::google::consent::action_scopes(&[WATCH]).unwrap();
    let grant = InboxGrant::verify(subject, address, &scopes).unwrap();
    let expires = Instant::now() + Duration::from_secs(500);
    owner
        .0
        .lock()
        .unwrap()
        .publish(&h, grant.clone(), client, expires, None, Some("fixture"))
        .unwrap();
    let ticket = Ticket {
        account: address.into(),
        generation: 1,
        slot: "fixture".into(),
        rejected: 0,
        identity: sha256(waing_bots_wire::canonical(&json!([client, subject])).as_bytes()),
    };
    owner
        .refresh(&h, &approvals, &ticket, || Err(Failure::Unavailable))
        .unwrap();
    assert!(h.lifecycle(|t| ticket.current(t)).unwrap());
    assert!(
        h.connection()
            .unwrap()
            .query_row("SELECT retry FROM inbox_renewal", [], |r| r
                .get::<_, i64>(0))
            .unwrap()
            > now()
    );
    let result = owner.refresh(&h, &approvals, &ticket, || {
        owner
            .handle(
                &h,
                &approvals,
                Request::Disconnect {
                    account: address.into(),
                },
            )
            .unwrap();
        Ok(Ready {
            grant,
            client: client.into(),
            transport: WorkspaceSession::fixture(41111),
            expires,
            slot: Some("replacement".into()),
        })
    });
    assert!(result.is_err());
    assert!(h.google_sessions.lock().unwrap().is_empty());
    assert!(!h.lifecycle(|t| ticket.current(t)).unwrap());
    assert_eq!(
        h.connection()
            .unwrap()
            .query_row("SELECT count(*) FROM inbox_retired", [], |r| r
                .get::<_, i64>(0))
            .unwrap(),
        2
    );
}

#[test]
fn interrupted_first_save_is_cleaned_only_by_next_owner() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let client=DesktopClient::import(br#"{"installed":{"client_id":"test.apps.googleusercontent.com","client_secret":"fixture"}}"#).unwrap();
    let address = "one@example.org";
    let slot = vault::save(&h, address, &client, "subject", "fixture").unwrap();
    Owner::cleanup(&h).unwrap();
    assert!(vault::load(&h, address, &slot).is_ok());
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    assert!(Owner::candidates(&h).unwrap().is_empty());
    Owner::cleanup(&h).unwrap();
    assert!(vault::load(&h, address, &slot).is_err());
}

#[test]
fn renewal_window_respects_expiry_and_forced_rejection() {
    let mut s = State::default();
    let mut ticket = Ticket {
        account: "one@example.org".into(),
        generation: 1,
        slot: "fixture".into(),
        identity: "fixture".into(),
        rejected: 0,
    };
    assert!(ticket.due(&s));
    let now = Instant::now();
    let session = Session {
        generation: 1,
        rotation: 0,
        attached: now - Duration::from_secs(3000),
        expires: now + Duration::from_secs(300),
    };
    s.sessions.insert(ticket.account.clone(), session);
    assert!(!ticket.due(&s));
    ticket.rejected = 1;
    assert!(ticket.due(&s));
    ticket.rejected = 0;
    s.sessions.get_mut(&ticket.account).unwrap().expires = now + Duration::from_secs(285);
    assert!(ticket.due(&s));
}
