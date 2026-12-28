use super::*;
use waing_bots_wire::google_owner::Action;
use waing_host::google_account::AccountLease;

fn check_id(id: &str) -> Result<()> {
    identifier(&json!(id)).map(drop)
}

pub(super) struct Rule {
    bot: String,
    home: String,
    pub(super) account: String,
    sender: String,
    since: i64,
    state: String,
    revision: i64,
    generation: i64,
    checked: i64,
    attempts: i64,
    next: i64,
}
impl Rule {
    pub(super) fn read(t: &rusqlite::Connection, id: &str) -> Result<Self> {
        check_id(id)?;
        t.query_row(
            "SELECT bot,home,account,sender,since,state,revision,generation,checked,attempts,next
            FROM inbox_rules WHERE id=?",
            [id],
            |r| {
                Ok(Self {
                    bot: r.get(0)?,
                    home: r.get(1)?,
                    account: r.get(2)?,
                    sender: r.get(3)?,
                    since: r.get(4)?,
                    state: r.get(5)?,
                    revision: r.get(6)?,
                    generation: r.get(7)?,
                    checked: r.get(8)?,
                    attempts: r.get(9)?,
                    next: r.get(10)?,
                })
            },
        )
        .optional()
        .map_err(db)?
        .ok_or_else(invalid)
    }
}

impl State {
    fn lease(
        &self,
        t: &Transaction<'_>,
        bot: &str,
        account: &str,
        exact: Option<&str>,
    ) -> Result<(i64, i64, AccountLease)> {
        let (generation, access) = poll::source_binding(t, bot, account, "gmail")?;
        if !askers(t, bot)?.is_empty()
            || !self
                .sessions
                .get(account)
                .is_some_and(|s| s.generation == generation && Instant::now() < s.expires)
        {
            return Err(sign_in());
        }
        let lease = self
            .accounts
            .select(
                account,
                match exact {
                    Some(rule)=>Consumer::Watch{rule:rule.into(), revision:access as u64},
                    None=>Consumer::Bot{id:bot.into(),revision:access as u64},
                },
                WATCH,
            )
            .map_err(|_| sign_in())?;
        Ok((generation, access, lease))
    }

    pub(super) fn create(
        &self,
        h: &Host,
        bot: &str,
        account: &str,
        sender: &str,
        request: &str,
    ) -> Result<Value> {
        check_id(request)?;
        let key = sha256(
            waing_bots_wire::canonical(&json!(["gmail-watch", h.roster_id, request])).as_bytes(),
        );
        let watch = &key[..32];
        h.lifecycle(|t|{
            items::tables(t)?;
            poll::tables(t)?;
            let (generation,access,_)=self.lease(t,bot,account,None)?;
            let home=crate::chats::owner_home(t,bot)?.ok_or_else(||fault("chat_missing"))?;
            t.execute("INSERT OR IGNORE INTO inbox_rules VALUES(?,?,?,?,?,?,1,?,'disabled',0,0,0,?,?)",
                params![watch,bot,home,account,sender,now(),h.instance,access,generation]).map_err(db)?;
            let rule=Rule::read(t,watch)?;
            if rule.bot!=bot || rule.home!=home || rule.account!=account || rule.sender!=sender {
                return Err(fault("operation_conflict"));
            }
            let overlap=t.prepare("SELECT 1 FROM inbox_rules WHERE id<>? AND account=? AND sender=? AND state<>'removed'")
                .and_then(|mut q|q.exists(params![watch,account,sender])).map_err(db)?;
            Ok(json!({"watch":watch,"state":rule.state,"overlap":overlap}))
        })
    }

    pub(super) fn active_watch(&self, h: &Host, t: &Transaction<'_>, id: &str, r: &Rule) -> Result<bool> {
        if r.state != "watching" || !self.active.get(id).is_some_and(|(a,_)| a == &r.account)
            || crate::chats::owner_home(t, &r.bot)?.as_deref() != Some(&r.home) {
            return Ok(false);
        }
        // Validate the same account, Bot policy and live consumer as enable.
        // Selecting a lease only observes an existing approval.
        let Ok((generation, access, _)) = self.lease(t, &r.bot, &r.account,None).or_else(|_|self.lease(t,&r.bot,&r.account,Some(id))) else {
            return Ok(false);
        };
        t.prepare("SELECT 1 FROM inbox_rules WHERE id=? AND owner=? AND generation=? AND access=?")
            .and_then(|mut q| q.exists(params![id, h.instance, generation, access])).map_err(db)
    }

    pub(super) fn watch_status(
        &self,
        h: &Host,
        t: &Transaction<'_>,
        id: &str,
        r: &Rule,
        signed: bool,
        at: Instant,
    ) -> Result<Value> {
        let active = signed && self.active_watch(h,t,id,r)?;
        let provider_deadline = poll::observe_retry(h, t, &r.account, at)?;
        let next = r.next.max(provider_deadline);
        let seeded_at: Option<i64> = t.query_row("SELECT max(at) FROM inbox_recovery WHERE rule=? AND kind IN ('enable','continue','baseline')",
            [id], |r| r.get(0)).map_err(db)?;
        let observed = now();
        let waiting = seeded_at.map(|start| observed.saturating_sub(start).max(0));
        let age = (r.checked > 0).then(|| observed.saturating_sub(r.checked).max(0));
        let state = match r.state.as_str() {
            "watching" | "needs_approval" if !signed => "needs_sign_in",
            "watching" if !active => "needs_approval",
            "watching" if provider_deadline > 0 || r.attempts > 0 => "backoff",
            "watching" if age.or(waiting).is_some_and(|a| a >= 120) => "delayed",
            "watching" if age.is_none() => "seeding",
            other => other,
        };
        let (count, events): (i64, i64) = t
            .query_row(
                "SELECT count(*),coalesce(sum(events),0) FROM inbox_items WHERE rule=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db)?;
        let (missed, last_missed): (i64, Option<i64>) = t
            .query_row(
                "SELECT count(*),max(h.latest)/1000 FROM inbox_actions a
                 LEFT JOIN histories h ON h.id=a.run AND h.rule=a.rule
                 WHERE a.rule=? AND a.disposition='missed'",
                [id],
                |r| Ok((r.get(0)?,r.get(1)?)),
            )
            .map_err(db)?;
        let gaps: i64 = t
            .query_row(
                "SELECT count(*) FROM inbox_recovery WHERE rule=? AND kind='baseline'",
                [id],
                |r| r.get(0),
            )
            .map_err(db)?;
        Ok(
            json!({"watch":id,"watchState":state,"unattended":unattended(t,id)?,"lastSuccessAge":age,"nextCheck":next,
            "coverage":if state=="gap"{"gap"}else if age.is_some(){"checkpoint"}else{"unseeded"},
            "ageSeconds":age.or(waiting),"resets":gaps,"items":count,"events":events,"missed":missed,
            "lastMissedAt":last_missed,"missedReason":(missed>0).then_some("missedGraceWindow"),"next":match state{
                "backoff"=>"wait_for_retry","seeding"=>"wait_for_checkpoint",
                "disabled"=>"enable","needs_sign_in"=>"connect","gap"|"paused"=>"review_gap",
                "needs_approval"=>"reconcile","delayed"=>"inspect_service",_=>"none"}}),
        )
    }

    pub(super) fn control(
        &mut self,
        h: &Host,
        approvals: &Approvals,
        action: Action,
        id: &str,
    ) -> Result<Value> {
        self.bind_watch(h,approvals,action,id,false)
    }

    pub(super) fn bind_watch(&mut self,h:&Host,approvals:&Approvals,action:Action,id:&str,restore:bool)->Result<Value>{
        let persist=restore || matches!(action,Action::EnableUnattended|Action::ContinueUnattended);
        let action=match action {
            Action::EnableUnattended=>Action::Enable,
            Action::ContinueUnattended=>Action::Continue,
            a=>a
        };
        check_id(id)?;
        if action == Action::Status {
            return self.status_for(h, approvals, id);
        }
        if matches!(action, Action::Remove | Action::Pause) {
            let state = if action == Action::Pause {
                "paused"
            } else {
                "removed"
            };
            h.lifecycle(|t| {
                let rule = Rule::read(t, id)?;
                if rule.state == "removed" && action == Action::Pause {
                    return Err(stale());
                }
                renewal::tables(t)?;
                t.execute("DELETE FROM inbox_unattended WHERE rule=?",[id]).map_err(db)?;
                if rule.state != state {
                    t.execute("INSERT INTO inbox_recovery VALUES(?,?,?,?,?)",
                        params![id,now(),rule.generation,rule.generation,state]).map_err(db)?;
                }
                t.execute(
                    "UPDATE inbox_rules SET state=? WHERE id=?",
                    params![state, id],
                )
                .map(drop)
                .map_err(db)
            })?;
            self.active.remove(id);
            return self.status_for(h, approvals, id);
        }
        let (r, generation, access, lease, rev) = h.lifecycle(|t| {
            let r = Rule::read(t, id)?;
            renewal::tables(t)?;
            let pin=poll::source_binding(t,&r.bot,&r.account,"gmail")?;
            if persist && !renewal::saved(t,&r.account,pin.0)? {return Err(sign_in())}
            if restore {
                if r.state!="watching" || !unattended(t,id)? || r.generation!=pin.0 ||
                    !askers(t,&r.bot)?.is_empty() {return Err(stale())}
                self.accounts.allow(&r.account,pin.0 as u64,Consumer::Watch{rule:id.into(),revision:pin.1 as u64}).map_err(|_|sign_in())?;
            }
            let (generation, access, lease) = self.lease(t, &r.bot, &r.account,restore.then_some(id))?;
            if crate::chats::owner_home(t, &r.bot)?.as_deref() != Some(&r.home) {
                return Err(stale());
            }
            match (action, r.state.as_str()) {
                (Action::Enable, "disabled") => {}
                (Action::Continue, "watching" | "needs_approval") => {}
                (Action::Baseline, "gap" | "paused" | "needs_approval") => {}
                (_, "gap") => return Err(fault("google_history_gap")),
                _ => return Err(stale()),
            }
            let exists = t
                .prepare("SELECT 1 FROM sqlite_schema WHERE name='event_watch_generations'")
                .and_then(|mut q| q.exists([]))
                .map_err(db)?
                && t.prepare("SELECT 1 FROM event_watch_generations WHERE rule=?")
                    .and_then(|mut q| q.exists([id]))
                    .map_err(db)?;
            if !exists {
                if r.checked > 0 {
                    return Err(stale());
                }
                crate::schedules::inbox_schedule(t, id, r.since * 1000)?;
            }
            let rev = crate::schedules::trigger_snapshot(t, id, &r.bot)?.2;
            if rev != r.revision {
                return Err(stale());
            }
            Ok((r, generation, access, lease, rev))
        })?;
        if self.active.contains_key(id) && r.state == "watching" && h.lifecycle(|t|unattended(t,id))? == persist {
            return self.status_for(h, approvals, id);
        }
        self.active.remove(id);
        let ready = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = ready.clone();
        let key = id.to_owned();
        let host = h.clone();
        let handle = approvals.watch_bound(
            h,
            &r.bot,
            id,
            rev as u64,
            &r.account,
            poll::GoogleTrigger::Gmail {
                since_seconds: r.since,
                senders: &[&r.sender],
            },
            move || gate.load(std::sync::atomic::Ordering::Acquire) && lease.check().is_ok(),
            move |result| {
                if let Err(error) = result {
                    let _ = failure(&host, &key, generation, error.code);
                }
            },
        )?;
        h.lifecycle(|t|{
            let current=Rule::read(t,id)?;
            if current.state!=r.state || current.generation!=r.generation || current.checked!=r.checked
                || poll::source_binding(t,&r.bot,&r.account,"gmail")? !=(generation,access){return Err(stale())}
            if current.bot!=r.bot || current.account!=r.account || current.sender!=r.sender ||
                current.home!=r.home || current.since!=r.since || current.revision!=rev ||
                crate::chats::owner_home(t,&r.bot)?.as_deref()!=Some(&r.home) ||
                !askers(t,&r.bot)?.is_empty() || crate::schedules::trigger_snapshot(t,id,&r.bot)?.2!=rev ||
                (restore && !unattended(t,id)?) || (persist && !renewal::saved(t,&r.account,generation)?) {return Err(stale())}
            let baseline=action==Action::Baseline;
            let key=poll::watch_key(&r.bot,id,&r.account);
            if baseline {
                t.execute("DELETE FROM google_checkpoints WHERE binding=?",[&key]).map_err(db)?;
            } else if r.checked>0 && !t.prepare("SELECT 1 FROM google_checkpoints WHERE binding=? AND checked=? AND cursor IS NOT NULL")
                .and_then(|mut q|q.exists(params![key,r.checked])).map_err(db)? {return Err(stale())}
            t.execute("INSERT INTO inbox_recovery VALUES(?,?,?,?,?)",params![id,now(),r.generation,generation,
                if baseline{"baseline"}else if action==Action::Continue{"continue"}else{"enable"}]).map_err(db)?;
            t.execute("UPDATE inbox_rules SET generation=?,access=?,owner=?,state='watching',
                checked=CASE WHEN ? THEN 0 ELSE checked END WHERE id=?",
                params![generation,access,h.instance,baseline,id]).map_err(db)?;
            t.execute("DELETE FROM inbox_unattended WHERE rule=?",[id]).map_err(db)?;
            if persist {
                t.execute("INSERT INTO inbox_unattended SELECT id,account,generation,bot,home,sender,since,revision,access FROM inbox_rules WHERE id=?",[id]).map_err(db)?;
            }
            Ok(())
        })?;
        self.active.insert(id.to_owned(), (r.account, handle));
        ready.store(true, std::sync::atomic::Ordering::Release);
        self.status_for(h, approvals, id)
    }
}

fn unattended(t:&Transaction<'_>,id:&str)->Result<bool>{
    if !crate::store::has_table(t,"inbox_unattended")? {return Ok(false)}
    t.prepare("SELECT 1 FROM inbox_unattended u JOIN inbox_rules r
        ON r.id=u.rule AND r.state='watching' AND r.account=u.account AND r.generation=u.generation
        AND r.bot=u.bot AND r.home=u.home AND r.sender=u.sender AND r.since=u.since
        AND r.revision=u.revision AND r.access=u.access JOIN google_access a ON a.bot=r.bot
        AND a.revision=u.access AND a.enabled=1 WHERE u.rule=?")
        .and_then(|mut q|q.exists([id])).map_err(db)
}

fn failure(h: &Host, id: &str, generation: i64, code: &str) -> Result<()> {
    h.lifecycle(|t|{
        if code=="renewal_pending" {return Ok(())}
        if code == "google_poll_failed" {
            let account = Rule::read(t,id)?.account;
            if poll::gmail_retry_at(h,t,&account)? > 0 { return Ok(()); }
        }
        let state=match code {
            "google_history_gap"=>"gap",
            "google_poll_failed"|"host_busy"=>"watching",
            _=>"needs_approval"
        };
        t.execute("UPDATE inbox_rules SET state=?,attempts=min(6,attempts+1),next=max(next,?+min(1800,60<<attempts))
            WHERE id=? AND generation=? AND owner=? AND state='watching'",
            params![state,now(),id,generation,h.instance]).map(drop).map_err(db)
    })
}
