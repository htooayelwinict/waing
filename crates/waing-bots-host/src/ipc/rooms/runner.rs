//! A room operation owns one invisible managed runner per membership epoch.
//! Its only admission authority is the live room reservation in the host DB.
use super::*;
use crate::{ipc::{chat,owner}, supervisor::{Attempt,Supervisor}, RecoveryState};
use std::time::{Duration,Instant};
use waing_host::openai::OpenAi;

// An in-flight settlement can cross a signed page boundary. Re-read
// eligibility and the exact operation on every pass, outside admission.
fn observe_pages<T>(mut read: impl FnMut()->Result<T>)->Result<T> {
    for _ in 0..2 {
        match read() {
            Err(e) if e.code=="recovery_required"=>std::thread::sleep(Duration::from_millis(25)),
            other=>return other,
        }
    }
    read()
}

fn recovery() -> waing_bots_wire::Fault { fault("recovery_required") }

fn route(t:&Connection, bot:&str, session:&str, op:&str) -> Result<Route> {
    t.query_row("SELECT s.roster_id,g.anchor,g.id,r.id,m.message,m.seq,a.generation,a.epoch
        FROM owner_group_turns a JOIN owner_group_messages m USING(message)
        JOIN owner_group_rooms r ON r.id=m.room JOIN owner_groups g ON g.id=r.parent
        JOIN settings s ON s.id=1 WHERE a.bot=? AND a.session=? AND a.operation=?",
        params![bot,session,op],|r|Ok(Route{
            roster:r.get(0)?,anchor:r.get(1)?,group:r.get(2)?,room:r.get(3)?,
            message:r.get(4)?,sequence:r.get(5)?,generation:r.get(6)?,epoch:r.get(7)?,
            session:session.into(),bot:bot.into(),operation:op.into()
        })).optional().map_err(db)?.ok_or_else(denied)
}

pub(super) fn resolve(h:&Host,q:&Value)->Result<Route> {
    if q.as_object().is_none_or(|m|m.len()!=5) || q["panel"]!="room-run" || q["roster"]!=h.roster_id {
        return Err(invalid());
    }
    let (bot,session,op)=(key(&q["bot"])?,key(&q["session"])?,key(&q["op"])?);
    h.with_tables(TABLES,|t|{
        let r=route(t,bot,session,op)?;
        let p=reservation(t,&r)?;
        if p.state=="pending" { head(t,&r)?; }
        Ok(r)
    })
}

fn head(t:&Connection,r:&Route)->Result<()> {
    let earlier:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM owner_group_turns a
        JOIN owner_group_messages m USING(message) WHERE a.session=? AND m.seq<?
        AND a.state IN ('pending','uncertain','admitted','stopping'))",
        params![r.session,r.sequence],|row|row.get(0)).map_err(db)?;
    if earlier {return Err(fault("session_busy"));}
    Ok(())
}

pub(super) fn freeze(t:&Connection,r:&Route,model:&str)->Result<String>{
    let allowed:bool=t.query_row("SELECT NOT EXISTS(SELECT 1 FROM bot_launch WHERE bot=?
        AND (agent!=? OR (model IS NOT NULL AND model!=?)))",params![r.bot,EXECUTOR,model],
        |row|row.get(0)).map_err(db)?;
    if !allowed {return Err(denied());}
    prompt(t,r)
}

fn prompt(t:&Connection,r:&Route)->Result<String>{
    let (body,digest):(String,String)=t.query_row(
        "SELECT body,digest FROM owner_group_prompts WHERE operation=?",[&r.operation],
        |row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(db)?.ok_or_else(recovery)?;
    if r.digest(&body)!=digest {return Err(conflict());}
    Ok(body)
}

pub(super) fn same_completion(saved:Option<&str>,text:Option<&str>,proof:&str,reply:&str)->bool{
    saved==Some(proof) && text==Some(reply)
}

enum End { Waiting, Reply(String), Cancelled, Failed }
fn terminal(raw:Option<&str>)->End {
    let Some(raw)=raw else {return End::Waiting};
    if raw=="cancelled" || serde_json::from_str::<Value>(raw).is_ok_and(|v|v["cancelled"]==true){
        return End::Cancelled;
    }
    match chat::reply(raw) {
        Ok(s) if !s.trim().is_empty() && !groups::secret_like(&s) && s.len()<=waing_bots_wire::MAX_BODY=>End::Reply(s),
        _=>End::Failed,
    }
}

fn eligible(op:&str,pending:&str,dispatched:bool,stopping:bool)->bool{
    if pending==op {return dispatched || !stopping;}
    stopping && pending.strip_prefix("stop-")==Some(op)
}

/// Called again inside the supervisor transaction that marks the intent sent.
pub(crate) fn check(t:&Connection,session:&str,generation:i64,bot:&str,op:&str,text:&str,model:&str)->Result<()> {
    let r=route(t,bot,session,op)?;
    let p=reservation(t,&r)?;
    if generation!=r.generation || !matches!(p.state.as_str(),"pending"|"uncertain") || freeze(t,&r,model)?!=text {
        return Err(denied());
    }
    if p.state=="pending" {
        head(t,&r)?;
        // The supervisor commits this together with the exact signed intent.
        if t.execute("UPDATE owner_group_turns SET state='uncertain' WHERE operation=? AND state='pending'",
            [op]).map_err(db)?!=1 {return Err(conflict());}
    }
    Ok(())
}

fn lost_stop(state:&RecoveryState)->bool {
    matches!(state,RecoveryState::Refused("turn_active"|"turn_missing"))
}

fn remove_unsent(t:&Connection,session:&str,generation:i64,op:&str,nonce:Option<&str>)->Result<()> {
    let n=t.execute("DELETE FROM engine_intents WHERE session=? AND generation=? AND op=?
        AND dispatched=0 AND receipt IS NULL AND proof IS NULL AND refusal IS NULL
        AND dispatch_nonce IS ?",params![session,generation,op,nonce]).map_err(db)?;
    if n==1 {Ok(())} else {Err(recovery())}
}

struct Driver<'a> {
    s:&'a Supervisor,
    route:Route,
    attempt:Attempt,
}

impl Driver<'_> {
    fn observe(&self,r:&Route)->Result<Observation>{
        let s=self.s;
        let a=&self.attempt;
        let p=s.host.with_tables(TABLES,|t|reservation(t,r))?;
        if p.state=="pending" {
            let exists:bool=s.host.connection()?.query_row(
                "SELECT EXISTS(SELECT 1 FROM engine_intents WHERE session=? AND generation=? AND op=?)",
                params![r.session,r.generation,r.operation],|row|row.get(0)).map_err(db)?;
            if exists { return Err(recovery()); }
            return Ok(Observation::Absent);
        }
        let actor=owner(&r.bot);
        let body=prompt(&*s.host.connection()?,r)?;
        let request=chat::request(&s.host,a,&actor,&r.operation,&body)?;
        let stopping=p.state=="stopping";
        if p.state!="completed" {
        let pending={
            let conn=s.host.connection()?;
            let mut stmt=conn.prepare("SELECT op,dispatched,dispatch_nonce FROM engine_intents WHERE session=? AND generation=?
                AND receipt IS NULL AND refusal IS NULL LIMIT 3").map_err(db)?;
            stmt.query_map(params![r.session,r.generation],|row|Ok((row.get::<_,String>(0)?,row.get::<_,bool>(1)?,row.get::<_,Option<String>>(2)?)))
                .map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?
        };
        for (op,dispatched,nonce) in pending {
            if op==r.operation && !dispatched && stopping {
                // A reserved intent that never reached dispatch can be retired
                // only under its session lock and with the exact request proof.
                return s.host.with_recovery(&r.session,||{
                    if !matches!(s.recovery_state(a,&actor,&request)?,RecoveryState::Unsent) {
                        return Err(recovery());
                    }
                    s.host.with_tables(TABLES,|t|{
                        if reservation(t,r)?.state!="stopping" {return Err(conflict());}
                        remove_unsent(t,&r.session,r.generation,&r.operation,nonce.as_deref())?;
                        t.execute("UPDATE owner_group_turns SET state='stopped' WHERE operation=?",
                            [&r.operation]).map_err(db)?;
                        Ok(Observation::Unknown)
                    })
                });
            }
            if !eligible(&r.operation,&op,dispatched,stopping){return Ok(Observation::Unknown);}
            if !dispatched && op==r.operation &&
                !matches!(s.recovery_state(a,&actor,&request)?,RecoveryState::Unsent){
                return Err(recovery());
            }
            if op!=r.operation {
                let mut cancel=chat::request(&s.host,a,&actor,&op,"")?;
                cancel["method"]=json!("cancel");
                cancel["turn_id"]=json!(r.operation);
                s.recovery_state(a,&actor,&cancel)?;
            }
        }
        s.reconcile(a)?;
        }
        match s.recovery_state(a,&actor,&request) {
            Ok(RecoveryState::Accepted|RecoveryState::Running|RecoveryState::Settled{..}
                |RecoveryState::CancelRequested|RecoveryState::Cancelled)=>{},
            Ok(RecoveryState::Refused(_))=>return Ok(Observation::Failed{
                route:r.clone(),digest:p.turn.digest,receipt:None}),
            Ok(_)=>return Ok(Observation::Unknown),
            Err(e) if e.code=="turn_missing"=>return Ok(Observation::Unknown),
            Err(e)=>return Err(e),
        }
        let (key,_)=s.credentials(a)?;
        let receipt=s.receipt_for_event(a,&r.operation,&key)?;
        if receipt["status"]!="accepted" {return Err(recovery());}
        let receipt=waing_bots_wire::canonical(&receipt);
        let digest=p.turn.digest;
        let reply=match terminal(s.settlement(a,&r.operation)?.as_deref()) {
            End::Waiting=>None,
            End::Cancelled=>return Ok(Observation::Cancelled{route:r.clone(),digest,receipt}),
            End::Failed=>return Ok(Observation::Failed{route:r.clone(),digest,receipt:Some(receipt)}),
            End::Reply(text)=>Some(text),
        };
        Ok(Observation::Confirmed{route:r.clone(),digest,receipt,reply})
    }
}

impl GroupDispatch for Driver<'_>{
    fn transactional_claim(&self)->bool {true}
    fn authorize(&self)->Result<Grant>{
        let r=&self.route;
        self.s.host.with_tables(TABLES,|t|{
            reservation(t,r)?;
            if route(t,&r.bot,&r.session,&r.operation)?!=*r {return Err(denied());}
            Ok(Grant{route:r.clone(),approved:true,background:false})
        })
    }
    fn lookup(&mut self,r:&Route)->Result<Observation>{observe_pages(||self.observe(r))}
    fn admit(&mut self,turn:&Reservation)->Result<Observation>{
        let r=&turn.route;
        let actor=owner(&r.bot);
        let body=prompt(&*self.s.host.connection()?,r)?;
        let req=chat::request(&self.s.host,&self.attempt,&actor,&r.operation,&body)?;
        if let Err(e)=self.s.admit(&self.attempt,&actor,&req){
            if matches!(self.s.recovery_state(&self.attempt,&actor,&req),Ok(RecoveryState::Refused(_))){
                return Ok(Observation::Failed{route:r.clone(),digest:turn.digest.clone(),receipt:None});
            }
            return Err(e);
        }
        // Do not wait for the model under the room lock.
        let (key,_)=self.s.credentials(&self.attempt)?;
        let receipt=self.s.receipt_for_event(&self.attempt,&r.operation,&key)?;
        if receipt["status"]!="accepted" {return Err(recovery());}
        Ok(Observation::Confirmed{route:r.clone(),digest:turn.digest.clone(),
            receipt:waing_bots_wire::canonical(&receipt),reply:None})
    }
    fn cancel(&mut self,r:&Route)->Result<Observation>{
        let actor=owner(&r.bot);
        let op=format!("stop-{}",r.operation);
        let mut request=chat::request(&self.s.host,&self.attempt,&actor,&op,"")?;
        request["method"]=json!("cancel");
        request["turn_id"]=json!(r.operation);
        match self.s.recovery_state(&self.attempt,&actor,&request){
            Err(e) if e.code=="turn_missing"=>{
                if let Err(error)=self.s.admit(&self.attempt,&actor,&request) {
                    // A running or just-finished turn must settle under the
                    // original operation. A refused stop proves no cancellation.
                    if !self.s.recovery_state(&self.attempt,&actor,&request)
                        .is_ok_and(|state|lost_stop(&state)) {return Err(error);}
                }
            }
            Err(e)=>return Err(e),
            Ok(_)=>{}
        }
        observe_pages(||self.observe(r))
    }
}

pub(crate) fn run(h:&Host,q:&Value,client:OpenAi)->Result<Value>{
    let r=resolve(h,q)?;
    let model=client.binding().0.to_owned();
    let s=Supervisor::openai(h,client)?;
    h.with_recovery(&format!("panel:{}",r.session),||{
        let response=|state:&str,reply:Option<String>|json!({"panel":"room-run",
            "data":{"op":r.operation,"state":state,"reply":reply}});
        let saved=h.with_tables(TABLES,|t|reservation(t,&r))?;
        if matches!(saved.state.as_str(),"stopped"|"cancelled"|"failed") {
            return Ok(response(&saved.state,None));
        }
        // Initialize the managed chat tables. A group viewer is deliberately
        // outside both the owner's list and all account namespaces.
        h.chats(&r.bot,Owner).list(false)?;
        let (pending,exists)=h.with_tables(TABLES,|t|{
            let p=reservation(t,&r)?;
            if p.state=="pending" {head(t,&r)?;}
            if p.state!="stopping" {freeze(t,&r,&model)?;}
            let exists:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM engine_attempts WHERE session=?)",
                [&r.session],|row|row.get(0)).map_err(db)?;
            if !exists && p.state!="pending" {return Err(recovery());}
            if !exists {
                t.execute("INSERT INTO bot_chats(id,bot,viewer,agent,visible,background)
                    VALUES(?,?,'group',?,0,0) ON CONFLICT(id) DO NOTHING",
                    params![r.session,r.bot,EXECUTOR]).map_err(db)?;
            }
            let bound:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats WHERE
                id=? AND bot=? AND viewer='group' AND agent=? AND retired=0 AND visible=0 AND background=0)",
                params![r.session,r.bot,EXECUTOR],|row|row.get(0)).map_err(db)?;
            if !bound {return Err(denied());}
            Ok((p,exists))
        })?;
        let (a,_runner)=if exists {
            let a=s.attach(&r.session)?;
            if a.generation!=r.generation {return Err(recovery());}
            let runner=if pending.state=="completed" {None} else {chat::connect(&s,&a)?};
            (a,runner)
        } else {
            let (a,child)=s.launch_group(&chat::runner()?,&r.bot,&r.session)?;
            (a,Some(chat::Runner(child)))
        };
        let mut driver=Driver{s:&s,route:r.clone(),attempt:a};
        let deadline=Instant::now()+Duration::from_secs(130);
        loop {
            let reply=h.deliver_group(&mut driver)?;
            let state:String=h.connection()?.query_row(
                "SELECT state FROM owner_group_turns WHERE operation=?",[&r.operation],|row|row.get(0)).map_err(db)?;
            if reply.is_some() || !matches!(state.as_str(),"admitted"|"stopping") || Instant::now()>=deadline {
                return Ok(response(&state,reply));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn snapshot_retry_never_repeats_admission_or_other_errors() {
        let mut reads=0;
        assert_eq!(observe_pages(||{
            reads+=1;
            if reads<3 {Err(recovery())} else {Ok(7)}
        }).unwrap(),7);
        let mut refused=0;
        assert!(observe_pages(||{refused+=1;Err::<(),_>(denied())}).is_err());
        assert_eq!(refused,1);
    }

    #[test]
    fn only_the_two_signed_cancel_races_continue_observing() {
        assert!(lost_stop(&RecoveryState::Refused("turn_active")));
        assert!(lost_stop(&RecoveryState::Refused("turn_missing")));
        assert!(!lost_stop(&RecoveryState::Refused("access_denied")));
        assert!(!lost_stop(&RecoveryState::Uncertain));
    }

    #[test]
    fn a_proven_zero_byte_write_can_stop_only_with_the_same_nonce() {
        let t=Connection::open_in_memory().unwrap();
        t.execute_batch("CREATE TABLE engine_intents(session,generation,op,dispatched,receipt,proof,refusal,dispatch_nonce);
            INSERT INTO engine_intents VALUES('s',1,'o',0,NULL,NULL,NULL,'zero');").unwrap();
        assert!(remove_unsent(&t,"s",1,"o",None).is_err());
        assert!(remove_unsent(&t,"s",1,"o",Some("old")).is_err());
        remove_unsent(&t,"s",1,"o",Some("zero")).unwrap();
    }

    #[test]
    fn completed_replay_must_match_the_proven_result() {
        assert!(same_completion(Some("signed"),Some("answer"),"signed","answer"));
        assert!(!same_completion(Some("other"),Some("answer"),"signed","answer"));
        assert!(!same_completion(Some("signed"),Some("substituted"),"signed","answer"));
        assert!(!same_completion(None,None,"signed","answer"));
    }

    #[test]
    fn terminal_provider_error_is_not_an_inflight_turn() {
        assert!(matches!(terminal(Some("provider_failure")), End::Failed));
        assert!(matches!(terminal(Some("cancelled")), End::Cancelled));
        assert!(matches!(terminal(None), End::Waiting));
        assert!(matches!(terminal(Some(r#"{"panel_reply":"answer"}"#)),End::Reply(s) if s=="answer"));
    }

    #[test]
    fn recovery_only_observes_the_exact_turn_or_its_stop() {
        assert!(eligible("op","op",true,false));
        assert!(eligible("op","stop-op",true,true));
        assert!(!eligible("op","stop-foreign",true,true));
        assert!(!eligible("op","stop-op",true,false));
        assert!(!eligible("op","unknown",false,false));
        assert!(!eligible("op","op",false,true));
    }
}
