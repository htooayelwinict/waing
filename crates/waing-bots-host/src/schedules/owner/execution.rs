//! One provider-bound command may submit one reserved owner-chat run. The
//! clock and webhook paths cannot call this code. A prior dispatch claim
//! permits signed readback only, even when no receipt has been recovered.
use super::{Host,Result,Transaction,Value,db,fault,invalid,json,number,params,tables,text};
use crate::{RecoveryState,ipc,session_adapter::EXECUTOR,store::{has_table,require_enabled},
    supervisor::{Attempt,Supervisor},turns::{Audience,Card}};
use rusqlite::OptionalExtension;
use std::{path::Path,process::Child,time::{Duration,Instant}};

#[cfg(test)]
mod tests;

fn recovery()->waing_bots_wire::Fault {fault("recovery_required")}
fn refused()->waing_bots_wire::Fault {fault("admission_refused")}

pub(super) fn generation(t:&Transaction,session:&str)->Result<Option<i64>> {
    if !has_table(t,"engine_attempts")? {return Ok(None);}
    t.query_row("SELECT generation FROM engine_attempts WHERE session=?",[session],|r|r.get(0))
        .optional().map_err(db)
}

struct Request<'a> {
    bot:&'a str, session:&'a str, rule:&'a str, run:i64, revision:i64,
}

#[derive(PartialEq)]
struct Plan {
    generation:i64, op:String, prompt:String, binding:String, prior:bool,
}

impl<'a> Request<'a> {
    fn parse(h:&Host,q:&'a Value)->Result<Self> {
        if q.as_object().is_none_or(|m|m.len()!=7) || q["panel"]!="schedule-run" || q["roster"]!=h.roster_id {
            return Err(invalid());
        }
        let id=|k:&str|q[k].as_str().filter(|s|s.len()==32 && s.bytes().all(|c|
            c.is_ascii_hexdigit() && !c.is_ascii_uppercase())).ok_or_else(invalid);
        Ok(Self{bot:id("botId")?,session:id("sessionId")?,rule:id("automationId")?,
            run:number(&q["runId"])?,revision:q["revision"].as_i64().filter(|r|*r>0).ok_or_else(invalid)?})
    }

    fn plan(&self,t:&Transaction,s:&Supervisor)->Result<Plan> {
        require_enabled(t,self.bot)?;
        tables(t)?;
        let (snapshot,definition,consumed,prior):(String,String,bool,Option<String>)=t.query_row(
            "SELECT r.snapshot,o.definition,o.consumed,x.binding FROM owner_schedule_runs r
             JOIN owner_schedules o ON o.bot=r.bot AND o.id=r.rule
             JOIN histories h ON h.id=r.run AND h.rule=r.rule AND h.seq IS NULL
             JOIN bot_chats c ON c.bot=r.bot AND c.id=r.session AND c.viewer='owner'
                 AND c.visible AND NOT c.background AND NOT c.retired AND NOT c.linked
             LEFT JOIN owner_schedule_execution x ON x.run=r.run
             WHERE r.bot=? AND r.rule=? AND r.run=? AND r.session=? AND c.agent=?",
            params![self.bot,self.rule,self.run,self.session,EXECUTOR],
            |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(db)?
            .ok_or_else(refused)?;
        let pinned:Value=serde_json::from_str(&snapshot).map_err(|_|recovery())?;
        let current:Value=serde_json::from_str(&definition).map_err(|_|recovery())?;
        let chat=&pinned["bot"];
        let row=super::run(t,self.bot,Some(self.rule),self.run)?;
        if pinned["id"]!=self.rule || pinned["agentId"]!=EXECUTOR || chat["botId"]!=self.bot
            || chat["runsIn"]!="chat" || chat["resultsTo"]!="chat" || chat["letBotReact"]==true
            || chat.get("chat").is_some_and(|c|c["sessionId"]!=self.session)
            || pinned["enabled"]!=true || (consumed && row["trigger"]=="manual") {
            return Err(refused());
        }
        // Edits invalidate any unspent approval. An already claimed run
        // can only read back its original operation, never use the edits.
        if pinned["revision"]!=self.revision || (prior.is_none() &&
            (current["revision"]!=self.revision || current["enabled"]!=true
                || current["bot"]!=*chat || current["prompt"]!=pinned["prompt"])) {
            return Err(fault("stale_revision"));
        }
        let expected=pinned["chatGeneration"].as_i64().filter(|n|*n>0).ok_or_else(recovery)?;
        if generation(t,self.session)?.unwrap_or(1)!=expected {return Err(fault("chat_replaced"));}
        let op=format!("schedule-{}-{}",self.rule,self.run);
        let prompt=waing_bots_wire::canonical(&json!({"automationId":self.rule,"runId":row["id"],
            "trigger":row["trigger"],"prompt":text(&pinned["prompt"],8192)?}));
        let binding=crate::imports::sha256(waing_bots_wire::canonical(&json!([
            s.host.roster_id,self.bot,self.session,op,s.implementation(),pinned,row["trigger"]
        ])).as_bytes());
        if prior.as_ref().is_some_and(|saved|*saved!=binding) {return Err(fault("operation_conflict"));}
        if prior.is_none() && row["status"]!="pending" {return Err(refused());}
        Ok(Plan{generation:expected,op,prompt,binding,prior:prior.is_some()})
    }

    fn claim(&self,t:&Transaction,p:&Plan)->Result<()> {
        if p.prior || t.execute("INSERT OR IGNORE INTO owner_schedule_execution(run,binding)
            SELECT id,? FROM histories WHERE id=? AND rule=? AND canceled=0 AND seq IS NULL
            AND NOT EXISTS(SELECT 1 FROM run_results WHERE run=histories.id)",
            params![p.binding,self.run,self.rule]).map_err(db)?!=1 {return Err(recovery());}
        Ok(())
    }

    fn verify_claim(&self,t:&Transaction,s:&Supervisor,p:&Plan)->Result<()> {
        let current=self.plan(t,s)?;
        if !current.prior || current.binding!=p.binding {return Err(recovery());}
        Ok(())
    }

    fn record_refusal(&self,s:&Supervisor,p:&Plan)->Result<()> {
        s.host.lifecycle(|t|{
            self.verify_claim(t,s,p)?;
            super::super::settle(t,self.run,"dispatch_failed",Some("admissionRefused"))?;
            Ok(())
        })
    }

    fn publish(&self,s:&Supervisor,a:&Attempt,p:&Plan,raw:&str)->Result<Value> {
        let (key,_)=s.credentials(a)?;
        let receipt=s.receipt_for_event(a,&p.op,&key)?;
        if receipt["status"]!="accepted" {return Err(recovery());}
        let reply=ipc::chat::reply(raw).ok();
        let (state,error)=if reply.is_some(){("completed",None)}
            else {("dispatch_failed",Some("providerError"))};
        let host=&s.host;
        // History cancellation ends its watch. It never stops a running
        // agent or discards the answer belonging to the original chat.
        host.lifecycle(|t|self.verify_claim(t,s,p))?;
        let chats=host.chats(self.bot,Audience::Owner);
        chats.finish(self.session,&p.op,&json!({"panel_reply":reply}).to_string())?;
        host.lifecycle(|t|{
            self.verify_claim(t,s,p)?;
            super::super::settle(t,self.run,state,error)?;
            let row=super::run(t,self.bot,Some(self.rule),self.run)?;
            if row["error"]!="runCancelled" && (row["status"]!=state || row["error"]!=json!(error)) {
                return Err(recovery());
            }
            Ok(json!({"run":row,"cursor":receipt["cursor"]}))
        })
    }
}

struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _=self.0.kill();
        let _=self.0.wait();
    }
}

// Reconciliation can otherwise drain unrelated intents. A schedule may
// observe an acknowledged admission, never send an unknown one again.
fn no_pending(host:&Host,a:&Attempt)->Result<()> {
    let pending:bool=host.connection()?.query_row("SELECT EXISTS(SELECT 1 FROM engine_intents
        WHERE session=? AND generation=? AND receipt IS NULL AND refusal IS NULL)",
        params![a.session,a.generation],|r|r.get(0)).map_err(db)?;
    if pending {return Err(recovery());}
    Ok(())
}

pub(crate) fn execute(s:&Supervisor,q:&Value,runner:&Path)->Result<Value> {
    execute_bound(s, q, runner, None)
}

pub(super) fn execute_bound(
    s: &Supervisor, q: &Value, runner: &Path,
    approval: Option<(&super::runtime::Runtime, &waing_host::orchestration::scheduling::Reservation<'_>)>,
) -> Result<Value> {
    let host=&s.host;
    let request=Request::parse(host,q)?;
    let bot=request.bot;
    let session=request.session;
    let actor=ipc::owner(bot);
    host.with_recovery(&format!("panel:{session}"),||{
        host.check_bot_start(bot)?;
        if host.configured_bot_launch(bot)?.is_some_and(|l|l.agent!=EXECUTOR) {
            return Err(fault("unsupported_agent"));
        }
        let (p,exists)=host.lifecycle(|t|Ok((request.plan(t,s)?,generation(t,session)?.is_some())))?;
        let chats=host.chats(bot,Audience::Owner);
        let messages=chats.messages(session)?;
        let card=messages.iter().find(|m|m.id==p.op);
        if p.prior {
            let previous=card.ok_or_else(recovery)?;
            if previous.body["sender"]!="schedule" || previous.body["text"]!=p.prompt {
                return Err(fault("operation_conflict"));
            }
            if !exists || !matches!(previous.state.as_str(),"claimed"|"terminal"|"refused") {return Err(recovery());}
        } else if card.is_some() || messages.iter().any(|m|matches!(m.state.as_str(),"claimed"|"queued")) {
            return Err(fault("session_busy"));
        }
        let mut child=None;
        let a=if exists {
            s.attach(session)?
        } else {
            if p.prior || !messages.is_empty() {return Err(recovery());}
            let (a,launched)=s.launch_chat(runner,&actor,session)?;
            child=Some(Runner(launched));
            a
        };
        if a.generation!=p.generation {return Err(fault("chat_replaced"));}
        let req=ipc::chat::request(host,&a,&actor,&p.op,&p.prompt)?;
        match s.recovery_state(&a,&actor,&req) {
            Ok(RecoveryState::Settled{..}|RecoveryState::Cancelled) if p.prior=>{
                let raw=s.settlement(&a,&p.op)?.ok_or_else(recovery)?;
                return request.publish(s,&a,&p,&raw);
            }
            Ok(RecoveryState::Running|RecoveryState::Accepted|RecoveryState::CancelRequested) if p.prior=>{}
            Ok(RecoveryState::Refused(_)) if p.prior=>{
                request.record_refusal(s,&p)?;
                return Err(refused());
            }
            Err(e) if e.code=="turn_missing" && !p.prior=>{
                no_pending(host,&a)?;
                if child.is_none() {
                    match s.recover_detached(&a,runner) {
                        Ok(launched)=>child=Some(Runner(launched)),
                        Err(e) if e.code=="session_busy"=>{}
                        Err(e)=>return Err(e),
                    }
                }
                #[cfg(test)]
                if let Some(revoke) = tests::BEFORE_ADMISSION.take() { revoke(); }
                host.with_recovery(&format!("owner-schedules:{bot}"),||{
                    // Revocation takes the same lease. It either wins before
                    // the claim or observes a turn already admitted to Core.
                    let _grant = approval.map(|(runtime, _)| runtime.admission()).transpose()?;
                    if approval.is_some_and(|(_, slot)| !slot.current()) { return Err(refused()); }
                    host.lifecycle(|t|{
                        if request.plan(t,s)?!=p {return Err(refused());}
                        request.claim(t,&p)
                    })?;
                    let card=Card{id:&p.op,text:&p.prompt,sender:"schedule",..Default::default()};
                    if !chats.enqueue(session,&card,false,false)? || chats.claim(session,&p.op)?.is_none() {
                        return Err(recovery());
                    }
                    if let Err(e)=s.admit(&a,&actor,&req) {
                        if matches!(s.recovery_state(&a,&actor,&req),Ok(RecoveryState::Refused(_))) {
                            request.record_refusal(s,&p)?;
                            return Err(refused());
                        }
                        return Err(e);
                    }
                    #[cfg(test)]
                    if tests::LOST_RESPONSE.replace(false) {return Err(recovery());}
                    Ok(())
                })?;
            }
            _=>return Err(recovery()),
        }
        let _child=child;
        let deadline=Instant::now()+Duration::from_secs(130);
        let mut changed=0;
        loop {
            no_pending(host,&a)?;
            // The signed cursor can advance between pages. Retry only
            // observation, never process creation or provider admission.
            match s.reconcile(&a) {
                Ok(_)=>{}
                Err(e) if e.code=="recovery_required" && changed<2=>{
                    changed+=1;
                    std::thread::sleep(Duration::from_millis(25));
                    continue;
                }
                Err(e)=>return Err(e),
            }
            if let Some(raw)=s.settlement(&a,&p.op)? {return request.publish(s,&a,&p,&raw);}
            if Instant::now()>=deadline {return Err(recovery());}
            std::thread::sleep(Duration::from_millis(100));
        }
    })
}
