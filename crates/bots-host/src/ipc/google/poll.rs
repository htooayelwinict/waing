//! Read-only automation source. The trusted scheduler supplies an immutable
//! rule revision, a fresh private client and a transactional admission callback.
//! No timer, provider or agent is started by the owner panel.
use super::*;
use bots_transport::{Provider, Update, google::Google};

pub(super) struct Rule<'a> {
    pub bot: &'a str,
    pub id: &'a str,
    pub source: &'a str,
    pub account: &'a str,
}

fn tables(t: &Transaction<'_>) -> Result<()> {
    schema(t)?;
    t.execute_batch("CREATE TABLE IF NOT EXISTS google_checkpoints(
        binding TEXT PRIMARY KEY,through INTEGER NOT NULL,cursor TEXT,checked INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS google_events(
        binding TEXT,event TEXT,PRIMARY KEY(binding,event));").map_err(db)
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
    let key = sha256(bots_wire::canonical(&json!([rule.bot,rule.id,rule.source,address])).as_bytes());
    h.with_recovery(&format!("google-poll:{key}"), || {
        let (grant,binding,checkpoint) = h.lifecycle(|t| {
            tables(t)?;
            current(t)?;
            let grant = bind(t,rule.bot,&address,rule.source)?;
            let binding = format!("{key}:{}:{}",grant.0,grant.1);
            let prior: Option<(i64,Option<String>,i64)> = t.query_row(
                "SELECT through,cursor,checked FROM google_checkpoints WHERE binding=?",
                [&binding], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
            ).optional().map_err(db)?;
            Ok((grant,binding,prior))
        })?;
        if checkpoint.as_ref().is_some_and(|(_,_,last)| now < last.saturating_add(60)) {
            return Ok(0);
        }
        let (mut after,cursor,_) = checkpoint.unwrap_or_default();
        let (updates,next) = fetch(after,cursor.as_deref())?;
        h.lifecycle(|t| {
            current(t)?;
            if bind(t,rule.bot,&address,rule.source)? != grant { return Err(stale()); }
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
        use crate::schedules::Event;
        if rule.trim().is_empty() || revision==0 || now_seconds<0 { return Err(invalid()); }
        let now=now_seconds.checked_mul(1000).ok_or_else(invalid)?;
        let address=email(address)?;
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
            let pin=bind(t,bot,&address,source)?;
            if pin.0!=generation { return Err(stale()); }
            require_enabled(t,bot)?;
            Ok((pin,crate::schedules::trigger_snapshot(t,rule,bot)?))
        })?;
        if !approved(pin,snapshot) {return Err(stale());}
        // A fresh watch must not replay an already admitted event. Preserve
        // the old checkpoint key and fence only the in-flight authorization.
        let identity=sha256(bots_wire::canonical(&json!([rule,revision,definition,
            [snapshot.0,snapshot.1]])).as_bytes());
        let input=Rule { bot,id:&identity,source,account:&address };
        let mut admitted=Vec::new();
        let bucket=sha256(bots_wire::canonical(&json!([address,source,generation])).as_bytes());
        let current=|t:&Transaction<'_>| {
            require_enabled(t,bot)?;
            if !approved(pin,snapshot) || bind(t,bot,&address,source)?!=pin ||
                crate::schedules::trigger_snapshot(t,rule,bot)? != snapshot { return Err(stale()); }
            Ok(())
        };
        self.with_recovery(&format!("google-source:{bucket}"),|| {
        if self.google_poll_delays.lock().map_err(|_|storage())?.get(&bucket)
            .is_some_and(|(_,until)|now_seconds<*until) { return Ok(()); }
        checked_tick(self,&input,now_seconds,|after,cursor| {
            let live=|| {
                self.lifecycle(|t|current(t))?;
                let sessions=self.google_sessions.lock().map_err(|_|storage())?;
                if !sessions.get(&address).is_some_and(|(g,s)|*g==generation && std::sync::Arc::ptr_eq(s,&session)) {
                    return Err(stale());
                }
                Ok(())
            };
            live()?;
            if let Some(cursor)=cursor { client=client.with_cursor(cursor).ok_or_else(stale)?; }
            let response=client.poll_at(Some(after),now_seconds);
            live()?;
            let mut delays=self.google_poll_delays.lock().map_err(|_|storage())?;
            let updates=match response {
                Ok(batch)=>{ delays.remove(&bucket); batch }
                Err(error)=>{
                    let base:i64=if matches!(error,bots_transport::PollError::RateLimited(_)) {60} else {300};
                    let failures=delays.get(&bucket).map_or(0,|(n,_)|*n);
                    let wait=(base << failures.min(5)).min(1800);
                    delays.retain(|_,(_,until)|now_seconds.saturating_sub(*until)<1800);
                    delays.insert(bucket.clone(),(failures.saturating_add(1),now_seconds.saturating_add(wait)));
                    return Err(fault("google_poll_failed"));
                }
            };
            let through=updates.last().map_or(after,|u|u.id);
            Ok((updates,client.cursor_after(through).map(str::to_owned)))
        },current,|t,update| {
            if bind(t,bot,&address,source)?!=pin { return Err(stale()); }
            let message=update.message.as_ref().ok_or_else(invalid)?;
            let fingerprint=|part:&str| sha256(bots_wire::canonical(&json!([bot,source,address,part])).as_bytes());
            let key=fingerprint(&message.event);
            let subject=(!message.thread.is_empty()).then(|| fingerprint(&message.thread));
            let at=message.sent_at.checked_mul(1000).ok_or_else(invalid)?;
            admitted.push(self.admit_event_in(t,Event { rule,key:&key,subject:subject.as_deref(),at },now)?);
            Ok(())
        })?;
        Ok(())
        })?;
        Ok(admitted)
    }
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
    #[derive(Default)]
    pub(in crate::ipc) struct Watches(Mutex<std::collections::BTreeMap<(String,String),(Weak<()>,Task)>>);

    impl Watches {
        pub(in crate::ipc) fn tick(&self,h:&Host,now:i64) {
            let tasks=match self.0.lock() {
                Ok(mut rows)=>{
                    rows.retain(|_,(live,_)|live.strong_count()>0);
                    rows.iter().filter(|((owner,_),_)|owner==&h.instance)
                        .map(|(_,(_,task))|task.clone()).collect::<Vec<_>>()
                }
                Err(_)=>return,
            };
            for task in tasks {task(h,now);}
        }
    }

    impl Approvals {
        /// Enroll a specific, already signed-in event rule. The callback
        /// observes committed admissions only. It supplies no model grant.
        pub fn watch_google(&self,host:&Host,bot:&str,rule:&str,revision:u64,
            address:&str,trigger:GoogleTrigger<'_>,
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
                let pin=bind(t,bot,&address,service)?;
                if generation!=pin.0 {return Err(stale());}
                Ok((pin,crate::schedules::trigger_snapshot(t,rule,bot)?))
            })?;
            let grant=GoogleWatch(Arc::new(()));
            let live=Arc::downgrade(&grant.0);
            let current=live.clone();
            let key=(host.instance.clone(),rule.to_owned());
            let (bot,rule)=(bot.to_owned(),rule.to_owned());
            let filters=filters.iter().map(|s|s.to_string()).collect::<Vec<_>>();
            let task:Task=Arc::new(move|h,now|{
                if current.strong_count()==0 {return;}
                let refs=filters.iter().map(String::as_str).collect::<Vec<_>>();
                let trigger=match &calendar {
                    None=>GoogleTrigger::Gmail{since_seconds:since,senders:&refs},
                    Some(calendar)=>GoogleTrigger::Calendar{calendar,minutes,organizers:&refs},
                };
                let result=h.poll_while(&bot,&rule,revision,&address,trigger,now,
                    |p,s|p==pin && s==saved && current.strong_count()>0);
                if current.strong_count()>0 {notify(result);}
            });
            let mut rows=self.watches.0.lock().map_err(|_|storage())?;
            rows.retain(|_,(w,_)|w.strong_count()>0);
            if rows.contains_key(&key) {return Err(fault("operation_conflict"));}
            if rows.len()>=64 {return Err(fault("host_busy"));}
            rows.insert(key,(live,task));
            Ok(grant)
        }
    }
}
