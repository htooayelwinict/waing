use super::*;

fn call_id(hook: &str, source: &str, event: &str) -> String {
    let id = sha256(waing_bots_wire::canonical(&json!([hook,source,event])).as_bytes());
    format!("call_{}",&id[..20])
}

fn bounded(v: &Value) -> bool {
    let mut stack = vec![(v,1)];
    let mut count = 1;
    while let Some((node,depth)) = stack.pop() {
        match node {
            Value::Array(items) => {
                count += items.len();
                if depth>128 || count>100_000 { return false; }
                stack.extend(items.iter().map(|v| (v,depth+1)));
            }
            Value::Object(map) => {
                count += map.len();
                if depth>128 || count>100_000 { return false; }
                stack.extend(map.values().map(|v| (v,depth+1)));
            }
            _ => {}
        }
    }
    true
}

fn active(t: &Transaction<'_>, h: &Hook, id: &str) -> Result<()> {
    if !matches!(hook_gate(id,&format!("webhook:{id}"),h.paused),Gate::Ready)
        || !owner::webhook_rule(t,&h.bot,&h.rule)? {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn available(t:&Transaction<'_>,bot:&str,hook:&str) -> Result<()> {
    schema(t)?;
    active(t,&load(t,Some(bot),hook)?,hook)
}

/// The Composio adapter authenticates and authorizes the trigger first. Its
/// host-owned installation and event identity never come from the body.
pub(crate) fn composio_event(t:&Transaction<'_>,bot:&str,hook:&str,identity:&str,
                            payload:&Value,now:i64) -> Result<Value> {
    schema(t)?;
    let h = load(t,Some(bot),hook)?;
    if identity.trim().is_empty() || identity.len()>4096 || !bounded(payload) {
        return Err(invalid());
    }
    let raw = waing_bots_wire::canonical(payload);
    if raw.len()>waing_bots_wire::MAX_BODY { return Err(invalid()); }
    let id = call_id(hook,"composio",identity);
    let digest = sha256(raw.as_bytes());
    let saved:Option<(String,String,Option<i64>)> = t.query_row(
        "SELECT digest,state,run FROM bot_webhook_calls WHERE hook=? AND id=?",params![hook,id],
        |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?;
    if let Some((previous,state,run)) = saved {
        if previous!=digest { return Err(conflict()); }
        return Ok(json!({"callId":id,"state":state,"runId":run}));
    }
    active(t,&h,hook)?;
    let view = json!({"body":payload,"headers":{}});
    let matched = filters::matches(&h.filters,&view);
    let subject = filters::subject(&h.filters,&view).map(|s| sha256(s.as_bytes()));
    let state = if matched { "queued" } else { "ignored" };
    t.execute("INSERT INTO bot_webhook_calls(hook,id,digest,received,state,sample,matched,subject)
        VALUES(?,?,?,?,?,0,?,?)",params![hook,id,digest,now,state,matched,subject]).map_err(db)?;
    let run = if matched { Some(reserve(t,&h,hook,&id,now)?) } else { None };
    Ok(json!({"callId":id,"state":if matched {"delivered"} else {"ignored"},"runId":run}))
}

impl Webhooks<'_> {
    /// A consumed wait may still owe the sender a receipt. The normal call
    /// path checks the digest and current account grant before returning it.
    pub(crate) fn has_composio_receipt(t:&Transaction<'_>,hook:&str,identity:&str) -> Result<bool> {
        let id = call_id(hook,"composio",identity);
        t.query_row("SELECT EXISTS(SELECT 1 FROM bot_webhook_calls WHERE hook=? AND id=?)",
            params![hook,id],|r|r.get(0)).map_err(db)
    }

    /// The trusted listener rejects duplicate headers before supplying the
    /// original bytes. Neither JSON fields nor headers choose the automation.
    pub fn receive(&self,hook:&str,key:&str,input:Incoming<'_>) -> Result<String> {
        self.receive_at(hook,key,input,now_ms())
    }

    pub(super) fn receive_at(&self,hook:&str,key:&str,input:Incoming<'_>,now:i64) -> Result<String> {
        self.host.lifecycle(|t|self.admit_in(t,hook,key,input,now,&json!({})))
    }

    pub(super) fn accept(&self,hook:&str,key:&str,input:Incoming<'_>,headers:&Value)->Result<Value>{
        let now=now_ms();
        self.host.lifecycle(|t|{
            let id=self.admit_in(t,hook,key,input,now,headers)?;
            let ignored=t.query_row("SELECT state='ignored' FROM bot_webhook_calls WHERE hook=? AND id=?",
                [hook,id.as_str()],|r|r.get::<_,bool>(0)).map_err(db)?;
            if ignored{return Ok(json!({"callId":id,"ignored":true}));}
            let h=load(t,None,hook)?;
            let run=reserve(t,&h,hook,&id,now)?;
            Ok(json!({"callId":id,"runId":run}))
        })
    }

    fn admit_in(&self,t:&Transaction,hook:&str,key:&str,input:Incoming<'_>,now:i64,headers:&Value)->Result<String>{
        if key.is_empty() || key.len()>1024 { return Err(denied()); }
            let h = load(t,None,hook)?;
            let previous = h.previous.as_ref().filter(|_|h.expires.is_some_and(|until|now<until));
            let current = self.vault.authenticates(&h.access,key)?;
            if !current {
                let old = previous.ok_or_else(denied)?;
                if !self.vault.authenticates(old,key)? { return Err(denied()); }
            }
            let (event,bytes) = match (input,&h.signer) {
                (Incoming::Standard(s),Some(slot)) => {
                    s.authenticated_body(&self.vault.read(slot)?,now/1000).ok_or_else(denied)?;
                    (s.id,s.body)
                }
                (Incoming::KeyOnly(id,body),None) if body.len()<=1<<20 => {
                    operation(id)?;
                    (id,body)
                }
                _ => return Err(denied()),
            };
            let id = call_id(hook,"event",event);
            let value=envelope::body(headers,bytes)?;
            let digest=if headers.as_object().is_some_and(|h|h.is_empty()) {sha256(bytes)}
                else {sha256(waing_bots_wire::canonical(&json!([sha256(bytes),headers])).as_bytes())};
            let old: Option<String> = t.query_row(
                "SELECT digest FROM bot_webhook_calls WHERE hook=? AND id=?",params![hook,id],
                |r| r.get(0)).optional().map_err(db)?;
            if let Some(saved) = old {
                return if saved==digest { Ok(id) } else { Err(conflict()) };
            }
            active(t,&h,hook)?;
            if !bounded(&value) { return Err(invalid()); }
            // Headers bearing authorization and signatures are never included.
            let view = json!({"body":value,"headers":headers});
            let matched = filters::matches(&h.filters,&view);
            let subject = filters::subject(&h.filters,&view).map(|s| sha256(s.as_bytes()));
            let raw = waing_bots_wire::canonical(&view);
            let mut retain = matched && raw.len()<=8192 && safe(&raw);
            for slot in [Some(&h.access),previous,h.signer.as_ref()].into_iter().flatten() {
                if retain && raw.contains(self.vault.read(slot)?.as_str()) { retain=false; }
            }
            // A custom vault may use non-hex keys. If an expired key is
            // unavailable, withhold the optional text and keep the receipt.
            if retain && previous.is_none() && let Some(retired)=&h.previous {
                retain=self.vault.read(retired).is_ok_and(|key|!raw.contains(key.as_str()));
            }
            let state = if matched { "queued" } else { "ignored" };
            t.execute("INSERT INTO bot_webhook_calls(hook,id,digest,received,state,sample,matched,view,subject)
                VALUES(?,?,?,?,?,0,?,?,?)",params![hook,id,digest,now,state,matched,retain.then_some(raw),subject])
                .map_err(db)?;
            Ok(id)
    }

    /// Commit the scheduler's reservation and our receipt in one writer.
    /// A retry reads the reservation even if it consumed a one-shot rule.
    pub fn dispatch(&self,hook:&str,id:&str) -> Result<i64> {
        self.host.lifecycle(|t| {
            let h = load(t,None,hook)?;
            reserve(t,&h,hook,id,now_ms())
        })
    }

    pub fn pending(&self,hook:&str) -> Result<Vec<String>> {
        self.host.lifecycle(|t| {
            let h = load(t,None,hook)?;
            active(t,&h,hook)?;
            let mut q = t.prepare("SELECT id FROM bot_webhook_calls WHERE hook=? AND state='queued'
                ORDER BY received,rowid LIMIT 100").map_err(db)?;
            q.query_map([hook],|r| r.get(0)).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)
        })
    }
}

fn reserve(t:&Transaction<'_>, h:&Hook, hook:&str, id:&str, now:i64) -> Result<i64> {
    let (state,run,subject): (String,Option<i64>,Option<String>) = t.query_row(
        "SELECT state,run,subject FROM bot_webhook_calls WHERE hook=? AND id=?",
        [hook,id],|r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?.ok_or_else(missing)?;
    if let Some(run) = run { return Ok(run); }
    if state!="queued" { return Err(denied()); }
    active(t,h,hook)?;
    let full: bool = t.query_row("SELECT count(DISTINCT c.run)>=300
            OR count(DISTINCT CASE WHEN c.hook=? THEN c.run END)>=200 FROM bot_webhook_calls c
            JOIN owner_schedule_runs r ON c.run=r.run WHERE r.created>?",params![hook,now.saturating_sub(3_600_000)],
            |r| r.get(0)).map_err(db)?;
    if full { return Err(fault("queue_full")); }
    let run = owner::webhook_trigger(t,&h.bot,&h.rule,id,subject.as_deref(),now)?;
    let changed = t.execute("UPDATE bot_webhook_calls SET state='delivered',run=?
        WHERE hook=? AND id=? AND run IS NULL AND state='queued'",params![run,hook,id]).map_err(db)?;
    if changed!=1 { return Err(conflict()); }
    Ok(run)
}

pub(super) fn sample(t:&Transaction<'_>,h:&Hook,hook:&str,op:&str) -> Result<Value> {
    operation(op)?;
    let id = call_id(hook,"sample",op);
    let now = now_ms();
    t.execute("INSERT INTO bot_webhook_calls(hook,id,digest,received,state,sample,matched)
        VALUES(?,?,?,?,'queued',1,1) ON CONFLICT(hook,id) DO NOTHING",
        params![hook,id,sha256(op.as_bytes()),now]).map_err(db)?;
    reserve(t,h,hook,&id,now)?;
    Ok(json!({"callId":id}))
}
