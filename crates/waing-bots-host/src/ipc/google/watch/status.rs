//! Owner-only observations. No status query starts work, changes a grant,
//! initializes a schema, or completes an interrupted operation.
use super::*;
use crate::store::has_table;
use rusqlite::Connection;
use std::collections::BTreeSet;
use crate::groups::db as db_error;

enum Scope<'a> {
    Profile,
    Watch(&'a str),
    Item(&'a str),
}

impl State {
    pub(super) fn status(&self, h: &Host, approvals: &Approvals) -> Result<Value> {
        self.observe(h, approvals, Scope::Profile)
    }

    pub(super) fn activity(&self, h: &Host, approvals: &Approvals, item: &str) -> Result<Value> {
        identifier(&json!(item))?;
        self.observe(h, approvals, Scope::Item(item))
    }

    pub(super) fn status_for(&self, h: &Host, approvals: &Approvals, watch: &str) -> Result<Value> {
        self.observe(h, approvals, Scope::Watch(watch))
    }

    fn observe(&self, h: &Host, approvals: &Approvals, scope: Scope<'_>) -> Result<Value> {
        let transport = h.google_sessions.lock().map_err(|_| storage())?;
        let connection = h.status_connection()?;
        let tx = connection.unchecked_transaction().map_err(db_error)?;
        let at = Instant::now();
        let signed = |address: &str| self.signed(&tx,address)
            && transport.get(address).is_some_and(|(generation,_)|
                self.sessions.get(address).is_some_and(|s| s.generation == *generation));
        let has_renewal=has_table(&tx,"inbox_renewal")?;
        let account = |address: &str| {
            let renewal=has_renewal.then(||tx.query_row(
                "SELECT rejected,retry FROM inbox_renewal WHERE account=?",[address],
                |r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?))).ok()).flatten();
            let session = self.sessions.get(address);
            let connected = signed(address);
            let state = if self.pending.as_ref().is_some_and(|(_,a)| a == address) {
                "awaiting_consent"
            } else if self.failed.as_deref() == Some(address) {
                "sign_in_failed"
            } else if renewal.is_some_and(|(_,retry)|retry>now()) && !connected {
                "renewal_held"
            } else if renewal.is_some() && !connected {
                "renewing"
            } else if connected {
                "connected"
            } else {
                "needs_sign_in"
            };
            let age = session.filter(|_| connected).map(|s| at.saturating_duration_since(s.attached).as_secs());
            let expires = session.filter(|_| connected).map(|s| s.expires.saturating_duration_since(at).as_secs());
            let digest = sha256(waing_bots_wire::canonical(&json!(["account-status",h.roster_id,address])).as_bytes());
            json!({"id":&digest[..32],"state":state,"remembered":renewal.is_some(),
                "renewalRetry":renewal.map(|(_,retry)|retry).filter(|retry|*retry>0),"ageSeconds":age,"expiresIn":expires,
                "next":account_action(state)})
        };
        let mut result = match scope {
            Scope::Profile => {
                let mut addresses = BTreeSet::new();
                if has_table(&tx,"google_accounts")? {
                    let mut statement = tx.prepare("SELECT email FROM google_accounts").map_err(db_error)?;
                    for row in statement.query_map([], |row| row.get::<_,String>(0)).map_err(db_error)? {
                        addresses.insert(row.map_err(db_error)?);
                    }
                }
                addresses.extend(self.sessions.keys().cloned());
                if let Some((_,address)) = &self.pending { addresses.insert(address.clone()); }
                if let Some(address) = &self.failed { addresses.insert(address.clone()); }
                let state = if self.pending.is_some() { "awaiting_consent" }
                    else if self.failed.is_some() { "sign_in_failed" }
                    else if self.sessions.keys().any(|a| signed(a)) { "connected" }
                    else if has_renewal && tx.query_row("SELECT EXISTS(SELECT 1 FROM inbox_renewal WHERE retry>?)",[now()],|r|r.get::<_,bool>(0)).map_err(db_error)? { "renewal_held" }
                    else if has_renewal && tx.query_row("SELECT EXISTS(SELECT 1 FROM inbox_renewal)",[],|r|r.get::<_,bool>(0)).map_err(db_error)? { "renewing" }
                    else { "needs_sign_in" };
                let mut watches = 0;
                for (id,(address,_)) in &self.active {
                    if signed(address) && self.active_watch(h,&tx,id,&rules::Rule::read(&tx,id)?)? { watches += 1; }
                }
                let accounts: Vec<_> = addresses.iter().take(16).map(|a| account(a)).collect();
                json!({"host":"ready","account":state,"accounts":accounts,"accountCount":addresses.len(),
                    "watches":watches,"next":account_action(state)})
            }
            Scope::Watch(id) => {
                let rule = rules::Rule::read(&tx,id)?;
                let mut status = self.watch_status(h,&tx,id,&rule,signed(&rule.account),at)?;
                let detail=account(&rule.account);
                if status["watchState"]=="needs_sign_in" && matches!(detail["state"].as_str(),Some("renewing"|"renewal_held")){
                    status["watchState"]=detail["state"].clone();
                    status["next"]=detail["next"].clone();
                }
                status["accountStatus"] = detail;
                status
            }
            Scope::Item(item) => {
                let (watch,run,events,address) = tx.query_row(
                    "SELECT i.rule,i.run,i.events,r.account FROM inbox_items i
                     JOIN inbox_rules r ON r.id=i.rule WHERE i.item=?",
                    [item],|r| Ok((r.get::<_,String>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?,r.get::<_,String>(3)?))
                ).optional().map_err(db_error)?.ok_or_else(invalid)?;
                identifier(&json!(watch))?;
                json!({"watch":watch,"run":run,"events":events,"item":item,"receipt":"committed",
                    "accountStatus":account(&address)})
            }
        };
        let watch = result["watch"].as_str();
        let item = result["item"].as_str();
        let is_profile = watch.is_none();
        let is_item = item.is_some();
        let queue = approvals.watches.queue_status(h,watch,at)?;
        let (worker,delivery) = item_states(h,&tx,watch,item,&signed)?;
        result["queue"] = queue;
        result["worker"] = json!(worker);
        result["delivery"] = json!(delivery);
        // Only separately approved scheduled work may have a model grant.
        // A Gmail watch is never itself a scheduled model turn.
        let grants = crate::ipc::ScheduleAuthority::grants(approvals);
        result["model"] = json!("unapproved");
        if is_profile {
            result["serviceGrants"] = json!(grants);
            result["serviceModel"] = json!(if grants > 0 { "approved" } else { "unapproved" });
        }
        if delivery == "unknown" || worker == "reconcile" {
            result["next"] = json!("reconcile");
        } else if delivery == "needs_review" || worker == "needs_review" {
            result["next"] = json!("review");
        } else if is_item {
            result["next"] = json!(match worker {
                "reserved" => "inspect_work",
                "accepted" | "settled" => "review_result",
                _ => "review_item",
            });
        }
        Ok(result)
    }
}

fn account_action(state: &str) -> &'static str {
    match state {
        "renewing" => "wait_for_renewal",
        "renewal_held" => "check_credential_store_or_network",
        "connected" => "none",
        "awaiting_consent" => "complete_consent",
        _ => "connect",
    }
}

fn item_states(h: &Host, db: &Connection, watch: Option<&str>, item: Option<&str>,
    signed: &impl Fn(&str) -> bool) -> Result<(&'static str,&'static str)> {
    let mut worker = "unassigned";
    let mut delivery = "unapproved";
    if !has_table(db,"inbox_items")? { return Ok((worker,delivery)); }
    let has_work = has_table(db,"work")?;
    let supervised = has_table(db,"supervised_items")?;
    let outbox = has_table(db,"gmail_outbox")?;
    let mut q = db.prepare("SELECT i.item,i.events,r.bot,r.account,r.home FROM inbox_items i
        JOIN inbox_rules r ON r.id=i.rule WHERE (?1 IS NULL OR i.rule=?1) AND (?2 IS NULL OR i.item=?2)")
        .map_err(db_error)?;
    let mut rows = q.query(params![watch,item]).map_err(db_error)?;
    while let Some(row) = rows.next().map_err(db_error)? {
        let id:String = row.get(0).map_err(db_error)?;
        let events:i64 = row.get(1).map_err(db_error)?;
        let bot:String = row.get(2).map_err(db_error)?;
        let account:String = row.get(3).map_err(db_error)?;
        let home:String = row.get(4).map_err(db_error)?;
        if has_work {
            let state = work_state(db,&id,&bot,&home,events,supervised)?;
            worker = merge(worker,state,"unassigned");
        }
        if outbox {
            let state = delivery_state(h,db,&id,&bot,events,signed(&account))?;
            delivery = merge(delivery,state,"unapproved");
        }
    }
    Ok((worker,delivery))
}

fn merge(a:&'static str,b:&'static str,idle:&str) -> &'static str {
    if a == b || b == idle { return a; }
    if a == idle { return b; }
    for priority in ["unknown","reconcile","needs_review"] {
        if a == priority || b == priority { return priority; }
    }
    "mixed"
}

fn work_state(db:&Connection,item:&str,bot:&str,home:&str,events:i64,supervised:bool) -> Result<&'static str> {
    let latest = db.query_row("SELECT id,gen,report IS NOT NULL FROM work WHERE item=? ORDER BY gen DESC LIMIT 1",
        [item],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,bool>(2)?)))
        .optional().map_err(db_error)?;
    let Some((work,generation,settled)) = latest else { return Ok("unassigned"); };
    if !supervised { return Ok(if settled {"settled"} else {"needs_review"}); }
    let valid = db.prepare("SELECT 1 FROM work_origin o JOIN work_items i ON i.id=?1
        WHERE o.work=?2 AND o.generation=?3 AND o.bot=?4 AND o.chat=?5
        AND i.room=o.chat AND i.rev+1=o.generation AND i.human=0 AND i.status<4")
        .and_then(|mut q|q.exists(params![item,work,generation,bot,home])).map_err(db_error)?;
    if !valid { return Ok("needs_review"); }
    let assignment = db.query_row("SELECT s.attempt IS NOT NULL, s.report IS NOT NULL,
        s.report IS w.report, i.events=?2 AND s.bot=?3 AND s.generation=?4 AND s.item=?5 AND s.chat=?6
        FROM supervised_items s JOIN work w ON w.id=s.work
        LEFT JOIN supervised_inputs i ON i.op=s.op AND i.bot=s.bot WHERE s.work=?1",
        params![work,events,bot,generation,item,home],|r|Ok((r.get::<_,bool>(0)?,r.get::<_,bool>(1)?,
            r.get::<_,bool>(2)?,r.get::<_,Option<bool>>(3)?.unwrap_or(false))))
        .optional().map_err(db_error)?;
    Ok(match assignment {
        None if settled => "settled",
        None => "reserved",
        Some((true,true,true,true)) => "accepted",
        Some((true,false,true,true)) => "reserved",
        Some((false,false,true,true)) => "reconcile",
        _ => "needs_review",
    })
}

fn delivery_state(h:&Host,db:&Connection,item:&str,bot:&str,events:i64,signed:bool) -> Result<&'static str> {
    let mut q = db.prepare("SELECT o.state, o.receipt IS NOT NULL, o.expires, o.instance, o.events,
        o.bot=?2 AND o.generation=a.generation AND a.scopes IS NOT NULL AND r.state<>'removed'
        AND w.room=r.home AND w.status<4
        FROM gmail_outbox o JOIN inbox_items i ON i.item=o.item JOIN inbox_rules r ON r.id=i.rule
        LEFT JOIN google_accounts a ON a.email=r.account JOIN work_items w ON w.id=i.item
        WHERE o.item=?1 AND o.state<>'cancelled'").map_err(db_error)?;
    let mut rows = q.query(params![item,bot]).map_err(db_error)?;
    let mut state = "unapproved";
    while let Some(row) = rows.next().map_err(db_error)? {
        let value:String = row.get(0).map_err(db_error)?;
        let receipt:bool = row.get(1).map_err(db_error)?;
        let expires:i64 = row.get(2).map_err(db_error)?;
        let instance:String = row.get(3).map_err(db_error)?;
        let revision:i64 = row.get(4).map_err(db_error)?;
        let current = row.get::<_,Option<bool>>(5).map_err(db_error)?.unwrap_or(false);
        let next = match value.as_str() {
            "dispatching" | "unknown" => "unknown",
            "accepted" if receipt && events == revision => "accepted",
            "reserved" if signed && current && instance==h.instance && events==revision
                && expires>crate::imports::now_ms() => "reserved",
            _ => "needs_review",
        };
        state=merge(state,next,"unapproved");
    }
    Ok(state)
}
