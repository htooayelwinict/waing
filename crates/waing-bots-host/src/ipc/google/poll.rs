//! Read-only automation source. The trusted scheduler supplies an immutable
//! rule revision, a fresh private client and a transactional admission callback.
//! No timer, provider or agent is started by the owner panel.
use super::*;
use waing_bots_transport::{Provider, Update, google::Google};

// A provider hold belongs to this profile's mailbox. A fresh grant or an
// additional watch cannot shorten it. Wall time survives a restart, while
// elapsed time protects a running owner against a forward clock adjustment.
#[cfg(feature = "google")]
mod retry {
    use super::*;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn wall_time() -> Result<Duration> {
        SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| storage())
    }

    fn deadline(wall: Duration, wait: Duration) -> Result<i64> {
        let end = wall.checked_add(wait).ok_or_else(storage)?;
        let seconds = i64::try_from(end.as_secs()).map_err(|_| storage())?;
        seconds.checked_add(i64::from(end.subsec_nanos() != 0)).ok_or_else(storage)
    }

    pub(super) fn record(
        host: &Host,
        account: &str,
        wait: Duration,
    ) -> Result<()> {
        let received = Instant::now();
        let until = deadline(wall_time()?, wait)?;
        let floor = received.checked_add(wait).ok_or_else(storage)?;
        // Keep the live floor even if the profile cannot persist the hold.
        {
            let mut floors = host.gmail_retry_floors.lock().map_err(|_| storage())?;
            floors.entry(account.to_owned())
                .and_modify(|previous| *previous = (*previous).max(floor))
                .or_insert(floor);
        }
        host.lifecycle(|tx| {
            tx.execute("INSERT INTO gmail_retry_holds(account,deadline) VALUES(?,?)
                ON CONFLICT(account) DO UPDATE SET deadline=max(deadline,excluded.deadline)",
                params![account,until]).map_err(db)?;
            Ok(())
        })
    }

    pub(in crate::ipc::google) fn next(
        host: &Host,
        db: &rusqlite::Connection,
        account: &str,
    ) -> Result<i64> {
        next_at(host, db, account, wall_time()?, Instant::now(), true)
    }

    pub(in crate::ipc::google) fn observe(
        host: &Host,
        db: &rusqlite::Connection,
        account: &str,
        now: Instant,
    ) -> Result<i64> {
        next_at(host, db, account, wall_time()?, now, false)
    }

    fn next_at(
        host: &Host,
        db: &rusqlite::Connection,
        account: &str,
        wall: Duration,
        now: Instant,
        update: bool,
    ) -> Result<i64> {
        let persisted = if crate::store::has_table(db,"gmail_retry_holds")? {
            db.query_row("SELECT deadline FROM gmail_retry_holds WHERE account=?",
                [account], |row| row.get::<_,i64>(0)).optional().map_err(super::db)?.unwrap_or(0)
        } else { 0 };
        let mut floors = host.gmail_retry_floors.lock().map_err(|_| storage())?;
        let floor = match floors.get(account) {
            Some(floor) => *floor,
            None if persisted > 0 => {
                let remaining = Duration::from_secs(persisted as u64).saturating_sub(wall);
                if remaining.is_zero() { return Ok(0); }
                let floor = now.checked_add(remaining).ok_or_else(storage)?;
                if update { floors.insert(account.to_owned(), floor); }
                floor
            }
            None => return Ok(0),
        };
        let left = floor.saturating_duration_since(now);
        if left.is_zero() {
            if persisted <= wall.as_secs() as i64 {
                if update { floors.remove(account); }
                return Ok(0);
            }
            return Ok(persisted);
        }
        Ok(persisted.max(deadline(wall, left)?))
    }

    #[test]
    fn elapsed_time_and_restart_both_respect_the_provider_deadline() {
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        host.lifecycle(super::super::items::tables).unwrap();
        let account = "one@example.org";
        let origin = Instant::now();
        let conn = host.connection().unwrap();
        conn.execute("INSERT INTO gmail_retry_holds(account,deadline) VALUES(?,130)",[account]).unwrap();
        let check = |wall, elapsed| next_at(&host, &conn, account,
            Duration::from_secs(wall), origin+Duration::from_secs(elapsed), true).unwrap();
        assert_eq!(check(10,0),130);
        assert_eq!(check(129,119),130);
        assert_eq!(check(500,119),501);
        assert_eq!(check(130,120),0);
        assert_eq!(next_at(&host,&conn,"other@example.org",Duration::from_secs(10),origin,true).unwrap(),0);
        drop(conn);
        drop(host);
        let reopened = crate::open(dir.path()).unwrap();
        let db = reopened.connection().unwrap();
        assert_eq!(next_at(&reopened,&db,account,Duration::from_secs(129),origin,true).unwrap(),130);
        assert_eq!(next_at(&reopened,&db,account,Duration::from_secs(130),origin+Duration::from_secs(1),true).unwrap(),0);
    }

    #[test]
    fn shorter_response_cannot_replace_a_longer_persisted_hold() {
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        host.lifecycle(super::super::items::tables).unwrap();
        let account = "one@example.org";
        let later = deadline(wall_time().unwrap(),Duration::from_secs(300)).unwrap();
        host.connection().unwrap().execute(
            "INSERT INTO gmail_retry_holds(account,deadline) VALUES(?,?)",params![account,later]
        ).unwrap();
        record(&host,account,Duration::from_secs(60)).unwrap();
        assert_eq!(next(&host,&host.connection().unwrap(),account).unwrap(),later);
    }

    #[test]
    fn response_deadline_rounds_up_and_preserves_whole_seconds() {
        assert_eq!(deadline(Duration::from_secs(10), Duration::from_secs(120)).unwrap(),130);
        assert_eq!(deadline(Duration::from_millis(10_001), Duration::from_secs(120)).unwrap(),131);
    }
}

#[cfg(feature = "google")]
pub(super) use retry::next as gmail_retry_at;
#[cfg(feature="google")]
pub(super) use retry::observe as observe_retry;

pub(super) struct Rule<'a> {
    pub bot: &'a str,
    pub id: &'a str,
    pub source: &'a str,
    pub account: &'a str,
}

// Only polling accepts the isolated read-only scope. Never widen the
// full Workspace tool permission check or grant write access here.
pub(super) fn source_binding(t:&Transaction<'_>,bot:&str,address:&str,source:&str)->Result<(i64,i64)> {
    #[cfg(feature="google")]
    if source=="gmail" {
        let policy=access(t,bot)?;
        if !policy.enabled { return Err(fault("google_off")); }
        if !policy.permits(address) { return Err(fault("google_account_denied")); }
        let (generation,scopes)=grant(t,address)?;
        if waing_connectors::google::account::permits("google.gmail.watch",&scopes) {
            return Ok((generation,policy.revision));
        }
    }
    bind(t,bot,address,source)
}

pub(super) fn tables(t: &Transaction<'_>) -> Result<()> {
    schema(t)?;
    t.execute_batch("CREATE TABLE IF NOT EXISTS google_checkpoints(
        binding TEXT PRIMARY KEY,through INTEGER NOT NULL,cursor TEXT,checked INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS google_events(
        binding TEXT,event TEXT,PRIMARY KEY(binding,event));
        CREATE TABLE IF NOT EXISTS google_occurrences(
            rule TEXT NOT NULL, event TEXT NOT NULL, run INTEGER NOT NULL,
            bot TEXT NOT NULL, source TEXT NOT NULL, sender TEXT NOT NULL,
            destination TEXT NOT NULL, revision INTEGER NOT NULL,
            grant_generation INTEGER NOT NULL, access_revision INTEGER NOT NULL,
            owner_instance TEXT NOT NULL, PRIMARY KEY(rule,event));").map_err(db)
}

pub(super) fn watch_key(bot:&str,id:&str,address:&str)->String{
    format!("inbox:{}",sha256(waing_bots_wire::canonical(&json!([bot,id,"gmail",address])).as_bytes()))
}

#[cfg_attr(not(feature="google"),allow(unused_variables))]
fn checkpoint_key(t:&Transaction<'_>,host:&Host,rule:&Rule<'_>,pin:(i64,i64),key:&str)->Result<String> {
    #[cfg(feature="google")]
    {
        super::items::tables(t)?;
        if let Some(valid)=t.query_row("SELECT bot=? AND account=? AND owner=? AND state='watching'
            AND generation=? AND access=? FROM inbox_rules WHERE id=?",
            params![rule.bot,rule.account,host.instance,pin.0,pin.1,rule.id],|r|r.get::<_,bool>(0)).optional().map_err(db)? {
            if !valid || rule.source!="gmail" {return Err(stale())}
            if !askers(t,rule.bot)?.is_empty(){return Err(stale())}
            return Ok(watch_key(rule.bot,rule.id,rule.account));
        }
    }
    Ok(format!("{key}:{}:{}",pin.0,pin.1))
}

pub(super) fn tick(
    h: &Host, rule: &Rule<'_>, now: i64,
    fetch: impl FnOnce(i64,Option<&str>) -> Result<(Vec<Update>,Option<String>)>,
    admit: impl FnMut(&Transaction<'_>,&Update) -> Result<()>,
) -> Result<usize> {
    checked_tick(h,rule,now,fetch,|_|Ok(()),admit)
}

fn checked_tick(
    h:&Host, rule:&Rule<'_>, now:i64,
    fetch:impl FnOnce(i64,Option<&str>)->Result<(Vec<Update>,Option<String>)>,
    current:impl Fn(&Transaction<'_>)->Result<()>,
    mut admit:impl FnMut(&Transaction<'_>,&Update)->Result<()>,
)->Result<usize> {
    if !matches!(rule.source,"gmail"|"calendar") || rule.id.trim().is_empty() || now<0 {
        return Err(invalid());
    }
    let address = email(rule.account)?;
    let key = sha256(waing_bots_wire::canonical(&json!([rule.bot,rule.id,rule.source,address])).as_bytes());
    h.with_recovery(&format!("google-poll:{key}"), || {
        let (grant,binding,checkpoint) = h.lifecycle(|t| {
            tables(t)?;
            current(t)?;
            let grant = source_binding(t,rule.bot,&address,rule.source)?;
            let binding = checkpoint_key(t,h,rule,grant,&key)?;
            let prior: Option<(i64,Option<String>,i64)> = t.query_row(
                "SELECT through,cursor,checked FROM google_checkpoints WHERE binding=?",
                [&binding], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            ).optional().map_err(db)?;
            Ok((grant,binding,prior))
        })?;
        if checkpoint.as_ref().is_some_and(|(_,_,last)| now < last.saturating_add(60)) {
            return Ok(0);
        }
        let (mut after,cursor,_) = checkpoint.clone().unwrap_or_default();
        let (updates,next) = fetch(after,cursor.as_deref())?;
        h.lifecycle(|t| {
            current(t)?;
            if source_binding(t,rule.bot,&address,rule.source)? != grant { return Err(stale()); }
            if checkpoint_key(t,h,rule,grant,&key)? != binding {return Err(stale())}
            let prior=t.query_row("SELECT through,cursor,checked FROM google_checkpoints WHERE binding=?",
                [&binding],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?;
            if prior!=checkpoint {return Err(stale())}
            let mut count = 0;
            for update in &updates {
                if update.id<=after { return Err(stale()); }
                after = update.id;
                let Some(message) = &update.message else { continue; };
                if message.event.is_empty() { return Err(invalid()); }
                let event = sha256(message.event.as_bytes());
                if t.execute("INSERT OR IGNORE INTO google_events VALUES(?,?)",
                    params![binding,event]).map_err(db)?==1 {
                    admit(t,update)?;
                    count += 1;
                }
            }
            t.execute("INSERT OR REPLACE INTO google_checkpoints VALUES(?,?,?,?)",
                params![binding,after,next.or(cursor),now]).map_err(db)?;
            #[cfg(feature="google")]
            if binding.starts_with("inbox:") && crate::store::has_table(t,"inbox_renewal")? {
                t.execute("UPDATE inbox_renewal SET rejected=0 WHERE account=? AND generation=? AND rejected=2",
                    params![address,grant.0]).map_err(db)?;
            }
            #[cfg(feature="google")]
            if binding.starts_with("inbox:") {t.execute("UPDATE inbox_rules SET checked=?,attempts=0,next=? WHERE id=?",params![now,now+60,rule.id]).map_err(db)?;}
            Ok(count)
        })
    })
}

/// This adapter is intentionally unregistered while the transport hold stands.
/// The upstream driver publishes a cursor only after a whole batch is saved.
pub(super) fn poll(
    host: &Host, rule: &Rule<'_>, now: i64, client: Google,
    admit: impl FnMut(&Transaction<'_>,&Update) -> Result<()>,
) -> Result<usize> {
    if client.origin()!=rule.source || client.account()!=email(rule.account)? {
        return Err(fault("google_account_denied"));
    }
    tick(host,rule,now,|after,cursor| {
        let mut client = match cursor {
            Some(saved) => client.with_cursor(saved).ok_or_else(stale)?,
            None => client,
        };
        let updates = client.poll_at(Some(after),now).map_err(|_| fault("google_poll_failed"))?;
        let through = updates.last().map_or(after, |update| update.id);
        Ok((updates,client.cursor_after(through).map(str::to_owned)))
    },admit)
}

#[cfg(feature="google")]
pub(super) fn admit_update(
    host: &Host, t: &Transaction<'_>, input: &Rule<'_>, rule: &str,
    revision: u64, update: &Update, now: i64,
) -> Result<crate::schedules::Admission> {
    use crate::schedules::{Admission, Event};
    let Rule { bot, source, account: address, .. } = input;
    let message = update.message.as_ref().ok_or_else(invalid)?;
    let sender = message.sender.as_ref().filter(|s| !s.id.is_empty()).ok_or_else(invalid)?;
    let fingerprint = |part: &str| sha256(waing_bots_wire::canonical(
        &json!([bot, source, address, part])).as_bytes());
    let key = fingerprint(&message.event);
    let subject = (!message.thread.is_empty()).then(|| fingerprint(&message.thread));
    let at = message.sent_at.checked_mul(1000).ok_or_else(invalid)?;
    let (generation, access_revision) = source_binding(t, bot, address, source)?;
    let admission = host.admit_event_in(t, Event {
        rule, key: &key, subject: subject.as_deref(), at,
    }, now)?;
    // The audit row belongs to the original admission. A later grant cannot
    // rewrite the sender, destination or authority of an earlier occurrence.
    if let Admission::Launch(run) | Admission::Joined(run) | Admission::Missed(run) = admission {
        let revision = i64::try_from(revision).map_err(|_| invalid())?;
        t.execute(
            "INSERT INTO google_occurrences(rule,event,run,bot,source,sender,destination,
             revision,grant_generation,access_revision,owner_instance)
             VALUES(?,?,?,?,?,?,?,?,?,?,?)",
            params![rule,key,run,bot,source,fingerprint(&sender.id),fingerprint(address),
                    revision,generation,access_revision,host.instance],
        ).map_err(db)?;
    }
    super::items::record_action(t,rule,&key,&admission,update)?;
    Ok(admission)
}

/// Immutable inputs from the trusted scheduler. No owner panel action
/// starts a timer, authorizes a model call or enrolls a rule.
#[cfg(feature = "google")]
pub enum GoogleTrigger<'a> {
    Gmail { since_seconds:i64, senders:&'a [&'a str] },
    Calendar { calendar:&'a str, minutes:u16, organizers:&'a [&'a str] },
}

#[cfg(feature = "google")]
impl Host {
    /// A caller supplies the immutable revision of its approved schedule and
    /// receives decisions only after checkpoint and history commit together.
    pub fn poll_google_rule(&self,bot:&str,rule:&str,revision:u64,address:&str,
        trigger:GoogleTrigger<'_>,now_seconds:i64) -> Result<Vec<crate::schedules::Admission>> {
        self.poll_while(bot,rule,revision,address,trigger,now_seconds,|_,_|true)
    }

    fn poll_while(&self,bot:&str,rule:&str,revision:u64,address:&str,
        trigger:GoogleTrigger<'_>,now_seconds:i64,
        approved:impl Fn((i64,i64),(i64,i64,i64))->bool)->Result<Vec<crate::schedules::Admission>> {
        if rule.trim().is_empty() || revision==0 || revision>i64::MAX as u64 || now_seconds<0 { return Err(invalid()); }
        let now=now_seconds.checked_mul(1000).ok_or_else(invalid)?;
        let address=email(address)?;
        // Reject a known stale rule before looking up a provider session.
        // The in-flight transaction repeats this check under the live grant.
        self.lifecycle(|tx|{
            if tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='event_watch_generations')",[],|row|row.get::<_,bool>(0)).map_err(db)? {
                let saved=tx.query_row("SELECT generation FROM event_watch_generations WHERE rule=?",[rule],|row|row.get::<_,i64>(0)).optional().map_err(db)?;
                if saved.is_some_and(|generation|generation!=revision as i64){return Err(stale())}
            }
            Ok(())
        })?;
        let (generation,session)=self.google_sessions.lock().map_err(|_| storage())?
            .get(&address).cloned().ok_or_else(held)?;
        let (source,client,definition)=match trigger {
            GoogleTrigger::Gmail { since_seconds,senders } => {
                if since_seconds<0 || since_seconds>now_seconds { return Err(invalid()); }
                ("gmail",session.mail_source(&address,since_seconds,senders),
                    json!([since_seconds,senders]))
            }
            GoogleTrigger::Calendar { calendar,minutes,organizers } =>
                ("calendar",session.calendar_source(&address,calendar,minutes,organizers),
                    json!([calendar,minutes,organizers])),
        };
        let mut client=client.ok_or_else(invalid)?;
        let (pin,snapshot)=self.lifecycle(|t| {
            schema(t)?;
            let pin=source_binding(t,bot,&address,source)?;
            if pin.0!=generation { return Err(stale()); }
            require_enabled(t,bot)?;
            Ok((pin,crate::schedules::trigger_snapshot(t,rule,bot)?))
        })?;
        if snapshot.2 != revision as i64 || !approved(pin,snapshot) {return Err(stale());}
        // A fresh watch must not replay an already admitted event. Preserve
        // the old checkpoint key and fence only the in-flight authorization.
        let identity=sha256(waing_bots_wire::canonical(&json!([rule,revision,definition,
            [snapshot.0,snapshot.1]])).as_bytes());
        let enrolled=self.lifecycle(|t|{
            super::items::tables(t)?;
            t.prepare("SELECT 1 FROM inbox_rules WHERE id=?").and_then(|mut q|q.exists([rule])).map_err(db)
        })?;
        let input=Rule { bot,id:if enrolled {rule} else {&identity},source,account:&address };
        let mut admitted=Vec::new();
        let bucket=sha256(waing_bots_wire::canonical(&json!([address,source,generation])).as_bytes());
        let current=|t:&Transaction<'_>| {
            require_enabled(t,bot)?;
            if !approved(pin,snapshot) || source_binding(t,bot,&address,source)?!=pin ||
                crate::schedules::trigger_snapshot(t,rule,bot)? != snapshot { return Err(stale()); }
            Ok(())
        };
        let slot = self.dispatch.reserve(&format!("google-source:{bucket}")).map_err(|_| held())?;
        self.with_recovery(&format!("google-source:{bucket}"),|| {
        if source == "gmail" {
            // Rotation can finish after the snapshot and before this gate.
            // Defer that scan without revoking the watch or moving its cursor.
            if rotated(self,&address,generation,&session)? {return Ok(())}
            let conn = self.connection()?;
            if gmail_retry_at(self,&conn,&address)? > 0 { return Ok(()); }
            if enrolled && conn.query_row("SELECT next FROM inbox_rules WHERE id=?",
                [rule],|row|row.get::<_,i64>(0)).map_err(db)? > now_seconds {
                return Ok(());
            }
        }
        if self.google_poll_delays.lock().map_err(|_|storage())?.get(&bucket)
            .is_some_and(|failure|failure.transient_until.is_some_and(|at|now_seconds<at)) { return Ok(()); }
        checked_tick(self,&input,now_seconds,|after,cursor| {
            let live=|| {
                if !slot.current() { return Err(stale()); }
                self.lifecycle(|t|current(t))?;
                let sessions=self.google_sessions.lock().map_err(|_|storage())?;
                if !sessions.get(&address).is_some_and(|(g,s)|*g==generation && std::sync::Arc::ptr_eq(s,&session)) {
                    return Err(stale());
                }
                Ok(())
            };
            live()?;
            if let Some(cursor)=cursor { client=client.with_cursor(cursor).ok_or_else(stale)?; }
            // A local cancellation also surfaces as Unauthorized in the
            // transport. Only a provider rejection invalidates the session.
            let cancelled = std::cell::Cell::new(false);
            let response = client.poll_watch_while(Some(after), now_seconds, &|| {
                let allowed = live().is_ok();
                cancelled.set(!allowed);
                allowed
            });
            if source == "gmail" && !cancelled.get()
                && matches!(response, Err(waing_bots_transport::PollError::Unauthorized))
            {
                let mut sessions = self.google_sessions.lock().map_err(|_| storage())?;
                if sessions.get(&address).is_some_and(|(g,s)|
                    *g == generation && std::sync::Arc::ptr_eq(s,&session)) {
                    sessions.remove(&address);
                    let retry=self.lifecycle(|t|{
                        if crate::store::has_table(t,"inbox_renewal")? &&
                            t.execute("UPDATE inbox_renewal SET rejected=1,retry=0 WHERE account=? AND generation=? AND rejected=0",
                                params![address,generation]).map_err(db)?==1 {return Ok(true)}
                        disconnect(t,&address,Some(generation))?;
                        Ok(false)
                    })?;
                    if retry {return Err(fault("renewal_pending"))}
                }
                return Err(stale());
            }
            // A trusted provider delay applies even when this watch was
            // paused in flight. No updates pass through that exception.
            if source != "gmail" || !matches!(response, Err(waing_bots_transport::PollError::RateLimited(_))) {
                live()?;
            }
            let mut delays=self.google_poll_delays.lock().map_err(|_|storage())?;
            let updates=match response {
                Ok(waing_bots_transport::google::WatchBatch::Gap)=>return Err(fault("google_history_gap")),
                Ok(waing_bots_transport::google::WatchBatch::Seeded)=>{ delays.remove(&bucket); vec![] }
                Ok(waing_bots_transport::google::WatchBatch::Changes(batch))=>{ delays.remove(&bucket); batch }
                Err(error)=>{
                    let limited = source=="gmail" && matches!(error,waing_bots_transport::PollError::RateLimited(_));
                    let provider = match error {
                        waing_bots_transport::PollError::RateLimited(delay) =>
                            i64::try_from(delay.as_secs()).unwrap_or(i64::MAX),
                        _ => 0,
                    };
                    let failures=delays.get(&bucket).map_or(0,|failure|failure.count);
                    let wait=(60_i64 << failures.min(5)).min(1800).max(provider);
                    // Only transient failures use scan time. Keep the failure
                    // count for exponential backoff, but let the durable hold
                    // own Gmail's provider deadline across grant changes.
                    let until = now_seconds.saturating_add(wait);
                    let observed = std::time::Instant::now();
                    delays.retain(|_,failure| {
                        failure.transient_until.map_or_else(
                            || failure.observed.elapsed().as_secs() < 86400,
                            |at| now_seconds.saturating_sub(at) < 1800,
                        )
                    });
                    delays.insert(bucket.clone(),crate::store::PollFailure {
                        count: failures.saturating_add(1),
                        transient_until: (!limited).then_some(until),
                        observed,
                    });
                    drop(delays);
                    if limited {
                        retry::record(self,&address,std::time::Duration::from_secs(wait as u64))?;
                        live()?;
                        return Err(fault("google_poll_failed"));
                    }
                    if enrolled {
                        self.lifecycle(|t| {
                            current(t)?;
                            t.execute("UPDATE inbox_rules SET next=max(next,?) WHERE account=?
                                AND generation=? AND owner=? AND state='watching'",
                                params![until,address,generation,self.instance]).map(drop).map_err(db)
                        })?;
                    }
                    return Err(fault("google_poll_failed"));
                }
            };
            let through=updates.last().map_or(after,|u|u.id);
            Ok((updates,client.cursor_after(through).map(str::to_owned)))
        },current,|t,update| {
            if source_binding(t,bot,&address,source)?!=pin { return Err(stale()); }
            admitted.push(admit_update(self,t,&input,rule,revision,update,now)?);
            Ok(())
        })?;
        Ok(())
        })?;
        Ok(admitted)
    }
}

#[cfg(feature="google")]
fn rotated(h:&Host,address:&str,generation:i64,prior:&std::sync::Arc<waing_bots_transport::google::workspace::WorkspaceSession>)->Result<bool>{
    let sessions=h.google_sessions.lock().map_err(|_|storage())?;
    Ok(sessions.get(address).is_some_and(|(g,current)|*g==generation && !std::sync::Arc::ptr_eq(current,prior)))
}

#[cfg(all(test,feature="google"))]
#[test]
fn rotation_between_snapshot_and_gate_defers_only_same_generation(){
    use std::sync::Arc;
    use waing_bots_transport::google::workspace::WorkspaceSession;
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let address="one@example.org";
    let prior=Arc::new(WorkspaceSession::fixture(41111));
    h.google_sessions.lock().unwrap().insert(address.into(),(1,prior.clone()));
    assert!(!rotated(&h,address,1,&prior).unwrap());
    h.google_sessions.lock().unwrap().insert(address.into(),(1,Arc::new(WorkspaceSession::fixture(41111))));
    assert!(rotated(&h,address,1,&prior).unwrap());
    assert!(!rotated(&h,address,2,&prior).unwrap());
}

#[cfg(feature="google")]
pub use watch::GoogleWatch;
#[cfg(feature="google")]
pub(in crate::ipc) use watch::Watches;

#[cfg(feature="google")]
mod watch {
    use super::*;
    use std::sync::{Arc,Mutex,Weak};
    use crate::{ipc::authority::Approvals,schedules::Admission};

    /// The owner retains the only strong reference. Dropping it prevents
    /// another fetch or publication, including while a fetch is in flight.
    #[must_use]
    pub struct GoogleWatch(Arc<()>);
    type Task=Arc<dyn Fn(&Host,i64)+Send+Sync>;
    struct Pending {
        bucket: String,
        tasks: Vec<Task>,
        since: std::time::Instant,
    }
    #[derive(Default)]
    struct Queue {
        active: std::collections::HashMap<String,std::thread::JoinHandle<()>>,
        pending: std::collections::VecDeque<Pending>,
        epoch: i64,
    }

    #[derive(Default)]
    pub(in crate::ipc) struct Watches(
        Mutex<std::collections::BTreeMap<(String,String),(Weak<()>,String,Task)>>,
        std::sync::atomic::AtomicUsize,
        Mutex<Queue>,
    );

    #[test]
    fn stalled_account_does_not_block_another_mailbox() {
        use std::sync::mpsc;
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        let watches = Watches::default();
        let grant = Arc::new(());
        let (send, recv) = mpsc::channel();
        let recv = Mutex::new(recv);
        let slow: Task = Arc::new(move |_, _| {
            recv.lock().unwrap().recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        });
        let fast: Task = Arc::new(move |_, _| { send.send(()).unwrap(); });
        for (name, task) in [("a", slow), ("b", fast)] {
            watches.0.lock().unwrap().insert((host.instance.clone(), name.into()), (Arc::downgrade(&grant), name.to_string(), task));
        }
        watches.tick(&host, 0);
    }

    #[test]
    fn another_account_runs_on_the_next_tick_while_one_is_still_waiting() {
        use std::sync::mpsc;
        let dir=crate::test_profile();
        let host=Arc::new(crate::open(dir.path()).unwrap());
        let approvals=Arc::new(Approvals::new(|_|panic!("no model work")));
        let grant=Arc::new(());
        let (release, wait)=mpsc::channel();
        let wait=Mutex::new(wait);
        let (notify, done)=mpsc::channel();
        let slow: Task=Arc::new(move|_,_|{let _=wait.lock().unwrap().recv_timeout(std::time::Duration::from_secs(8));});
        let fast: Task=Arc::new(move|_,_|{notify.send(()).unwrap();});
        for (name,task) in [("a",slow),("b",fast)] {
            approvals.watches.0.lock().unwrap().insert((host.instance.clone(),name.into()),(Arc::downgrade(&grant),name.into(),task));
        }
        let mut clock=crate::ipc::schedules::Clock::new(&host);
        clock.install(approvals);
        clock.poll(&host);
        done.recv_timeout(std::time::Duration::from_secs(2)).unwrap();
        // A full interval passes between real scans. Let the short job
        // relinquish its slot before advancing the simulated clock.
        std::thread::sleep(std::time::Duration::from_millis(80));
        clock.advance_poll_interval();
        clock.poll(&host);
        let result=done.recv_timeout(std::time::Duration::from_secs(2));
        let _=release.send(());
        assert!(result.is_ok(),"second mailbox lost its next scan");
    }

    #[test]
    fn queue_status_counts_waiting_mailboxes_and_preserves_continuous_age() {
        use std::time::{Duration, Instant};
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        let watches = Watches::default();
        let grant = Arc::new(());
        let waiting = Arc::new(());
        let (release, wait) = std::sync::mpsc::channel();
        let wait = Arc::new(Mutex::new(wait));
        let task: Task = Arc::new(move |_,_| {
            let _ = wait.lock().unwrap().recv_timeout(Duration::from_secs(5));
        });
        let register = |rule:&str, bucket:&str, grant:&Arc<()>, task:Task| {
            watches.0.lock().unwrap().insert((host.instance.clone(),rule.into()),
                (Arc::downgrade(grant),bucket.into(),task));
        };
        for bucket in ["a","b","c","d"] {
            register(bucket,bucket,&grant,task.clone());
        }
        for rule in ["first","second"] {
            register(rule,"e",&waiting,Arc::new(|_,_|panic!("queued job started")));
        }
        watches.schedule(&host,Some(1));
        let first = watches.2.lock().unwrap().pending[0].since;
        let at = first + Duration::from_secs(12);
        let view = watches.queue_status(&host,None,at).unwrap();
        assert_eq!(view["depth"],1);
        assert_eq!(view["running"],4);
        assert_eq!(view["oldestWaitSeconds"],12);
        assert_eq!(watches.queue_status(&host,Some("first"),at).unwrap()["depth"],1);
        assert_eq!(watches.queue_status(&host,Some("a"),at).unwrap()["depth"],0);
        assert_eq!(watches.1.load(std::sync::atomic::Ordering::Relaxed),1);
        watches.schedule(&host,Some(61));
        assert_eq!(watches.2.lock().unwrap().pending[0].since,first);
        drop(waiting);
        assert_eq!(watches.queue_status(&host,None,at).unwrap()["depth"],0);
        let replacement=Arc::new(());
        register("first","e",&replacement,Arc::new(|_,_|panic!("queued job started")));
        assert_eq!(watches.queue_status(&host,None,at).unwrap()["depth"],0);
        watches.schedule(&host,Some(121));
        assert!(watches.2.lock().unwrap().pending[0].since>first);
        let jobs=std::mem::take(&mut watches.2.lock().unwrap().active);
        for _ in 0..jobs.len() { release.send(()).unwrap(); }
        for (_,job) in jobs { job.join().unwrap(); }
    }

    impl Watches {
        // Synchronous embedding and tests wait for a full scan. The service
        // clock only submits due work and reaps completed buckets.
        pub(in crate::ipc) fn tick(&self,h:&Host,now:i64) {
            let jobs=self.jobs(h);
            for chunk in jobs.chunks(4) {
                std::thread::scope(|scope| {
                    for (_,rules) in chunk {
                        scope.spawn(move || for task in rules { task(h,now); });
                    }
                });
            }
        }

        pub(in crate::ipc) fn schedule(&self,h:&Host,now:Option<i64>) {
            let Ok(mut queue)=self.2.lock() else {return};
            queue.active.retain(|_,job| !job.is_finished());
            if let Some(at)=now {
                queue.epoch=at;
                let mut jobs=self.jobs(h);
                jobs.retain(|(key,_)| !queue.active.contains_key(key));
                let now = std::time::Instant::now();
                queue.pending = jobs.into_iter().map(|(bucket,tasks)| {
                    // A replacement grant must not inherit the wait of an
                    // earlier watch for the same mailbox.
                    let since = queue.pending.iter().find(|old| old.bucket == bucket
                        && old.tasks.iter().any(|a| tasks.iter().any(|b| Arc::ptr_eq(a,b))))
                        .map_or(now, |old| old.since);
                    Pending { bucket, tasks, since }
                }).collect();
            }
            while queue.active.len()<4 {
                let Some(Pending { bucket, tasks, .. })=queue.pending.pop_front() else {break};
                let host=h.clone();
                let at=queue.epoch;
                if let Ok(job)=std::thread::Builder::new().spawn(move || {
                    for task in tasks { task(&host,at); }
                }) {
                    queue.active.insert(bucket,job);
                }
            }
        }

        /// Report only the live registrations in the current owner's queue.
        /// Never advance rotation, reap jobs or release a grant from status.
        pub(in crate::ipc::google) fn queue_status(
            &self, host: &Host, selected: Option<&str>, now: std::time::Instant,
        ) -> Result<Value> {
            let queue = self.2.lock().map_err(|_| storage())?;
            let rows = self.0.lock().map_err(|_| storage())?;
            let live = rows.iter().filter(|((owner,rule),(grant,_,_))|
                owner == &host.instance && selected.is_none_or(|id| rule == id)
                    && grant.strong_count() > 0).map(|(_,(_,bucket,task))| (bucket,task))
                .collect::<Vec<_>>();
            let running = queue.active.iter().filter(|(bucket,job)| !job.is_finished()
                && live.iter().any(|(key,_)| *key == *bucket)).count();
            let waiting = queue.pending.iter().filter(|pending| live.iter().any(|(key,task)|
                *key == &pending.bucket && pending.tasks.iter().any(|t| Arc::ptr_eq(t,task))));
            let depth = waiting.clone().count();
            let oldest = waiting.map(|p| now.saturating_duration_since(p.since).as_secs()).max();
            Ok(json!({"depth":depth,"running":running,"oldestWaitSeconds":oldest,
                "next":if depth > 0 {"wait_for_poll"} else {"none"}}))
        }

        fn jobs(&self,h:&Host)->Vec<(String,Vec<Task>)> {
            let mut buckets = std::collections::BTreeMap::<String, Vec<Task>>::new();
            let Ok(mut rows) = self.0.lock() else { return Vec::new() };
            rows.retain(|_,(live,_,_)| live.strong_count()>0);
            for ((owner,_),(_,bucket,task)) in rows.iter() {
                if owner == &h.instance {
                    buckets.entry(bucket.clone()).or_default().push(task.clone());
                }
            }
            let mut jobs:Vec<_>=buckets.into_iter().collect();
            if !jobs.is_empty() {
                let turn=self.1.fetch_add(1,std::sync::atomic::Ordering::Relaxed);
                let n=jobs.len();
                jobs.rotate_left(turn % n);
                for (_,rules) in &mut jobs {
                    let first=turn % rules.len();
                    rules.rotate_left(first);
                }
            }
            jobs
        }
    }

    impl Approvals {
        /// Enroll a specific, already signed-in event rule. The callback
        /// observes committed admissions only. It supplies no model grant.
        pub fn watch_google(&self,host:&Host,bot:&str,rule:&str,revision:u64,
            address:&str,trigger:GoogleTrigger<'_>,
            notify:impl Fn(Result<Vec<Admission>>)+Send+Sync+'static)->Result<GoogleWatch> {
            self.watch_bound(host,bot,rule,revision,address,trigger,||true,notify)
        }

        pub(in crate::ipc) fn watch_bound(&self,host:&Host,bot:&str,rule:&str,revision:u64,
            address:&str,trigger:GoogleTrigger<'_>,valid:impl Fn()->bool+Send+Sync+'static,
            notify:impl Fn(Result<Vec<Admission>>)+Send+Sync+'static)->Result<GoogleWatch> {
            if revision==0 || rule.trim().is_empty() || rule.len()>256 {return Err(invalid());}
            let address=email(address)?;
            let (generation,session)=host.google_sessions.lock().map_err(|_|storage())?
                .get(&address).cloned().ok_or_else(held)?;
            let (service,calendar,since,minutes,filters)=match trigger {
                GoogleTrigger::Gmail{since_seconds,senders}=>{
                    if since_seconds<0 || since_seconds>crate::imports::now_ms()/1000 {return Err(invalid());}
                    session.mail_source(&address,since_seconds,senders).ok_or_else(invalid)?;
                    ("gmail",None,since_seconds,0,senders)
                }
                GoogleTrigger::Calendar{calendar,minutes,organizers}=>{
                    session.calendar_source(&address,calendar,minutes,organizers).ok_or_else(invalid)?;
                    ("calendar",Some(calendar.to_owned()),0,minutes,organizers)
                }
            };
            let (pin,saved)=host.lifecycle(|t| {
                let pin=source_binding(t,bot,&address,service)?;
                if generation!=pin.0 {return Err(stale());}
                Ok((pin,crate::schedules::trigger_snapshot(t,rule,bot)?))
            })?;
            if saved.2 != revision as i64 {return Err(stale())}
            let grant=GoogleWatch(Arc::new(()));
            let live=Arc::downgrade(&grant.0);
            let current=live.clone();
            let key=(host.instance.clone(),rule.to_owned());
            let (bot,rule)=(bot.to_owned(),rule.to_owned());
            let filters=filters.iter().map(|s|s.to_string()).collect::<Vec<_>>();
            let bucket=sha256(waing_bots_wire::canonical(&json!([address,service,generation])).as_bytes());
            let task:Task=Arc::new(move|h,now|{
                if current.strong_count()==0 {return;}
                if service=="gmail" && (!valid() || !h.google_sessions.lock().is_ok_and(|s|s.contains_key(&address)))
                    && h.connection().is_ok_and(|t|t.query_row(
                        "SELECT 1 FROM inbox_renewal WHERE account=? AND generation=?",params![address,generation],|_|Ok(())).is_ok()) {
                    return
                }
                if !valid(){notify(Err(stale()));return}
                let due=h.lifecycle(|t|{
                    super::super::items::tables(t)?;
                    if service=="gmail" && gmail_retry_at(h,t,&address)? > 0 {return Ok(false)}
                    t.query_row("SELECT next<=? AND state='watching' FROM inbox_rules WHERE id=?",
                        params![now,rule],|r|r.get::<_,bool>(0)).optional().map(|v|v.unwrap_or(true)).map_err(db)
                });
                if !matches!(due,Ok(true)){return}
                let refs=filters.iter().map(String::as_str).collect::<Vec<_>>();
                let trigger=match &calendar {
                    None=>GoogleTrigger::Gmail{since_seconds:since,senders:&refs},
                    Some(calendar)=>GoogleTrigger::Calendar{calendar,minutes,organizers:&refs},
                };
                let result=h.poll_while(&bot,&rule,revision,&address,trigger,now,
                    |p,s|p==pin && s==saved && current.strong_count()>0 && valid());
                if current.strong_count()>0 && !matches!(&result,Err(e) if e.code=="session_busy") {notify(result);}
            });
            let mut rows=self.watches.0.lock().map_err(|_|storage())?;
            rows.retain(|_,(w,_,_)|w.strong_count()>0);
            if rows.contains_key(&key) {return Err(fault("operation_conflict"));}
            if rows.len()>=64 {return Err(fault("host_busy"));}
            rows.insert(key,(live,bucket,task));
            Ok(grant)
        }
    }
}
