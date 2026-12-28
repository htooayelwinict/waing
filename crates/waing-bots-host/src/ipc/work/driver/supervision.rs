//! A Bot records intent first. The coordinator alone reserves and launches.
//! Retrying the same binding recovers the durable coordinator receipt.
use super::*;
use serde_json::json;
use waing_host::orchestration::{Reservation, RunOwner};

fn events(tx:&rusqlite::Transaction<'_>,item:&str)->Result<i64>{
    if !tx.prepare("SELECT 1 FROM sqlite_schema WHERE name='inbox_items' AND type='table'")
        .and_then(|mut q|q.exists([])).map_err(db)? {return Ok(0)}
    tx.query_row("SELECT events FROM inbox_items WHERE item=?",[item],|r|r.get(0))
        .optional().map(|v|v.unwrap_or(0)).map_err(db)
}

impl Driver<'_> {
    fn assignment(&self, tx: &rusqlite::Transaction<'_>) -> Result<()> {
        let p = &self.pinned;
        let now = target(tx, &p.bot, p.work, p.generation)?;
        let same = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM work_items WHERE id=? AND room=? AND rev+1=?)",
                params![p.item, p.chat, p.generation],
                |r| r.get::<_, bool>(0),
            )
            .map_err(db)?;
        if !same || !now.active || !p.same_binding(&now) {
            return Err(fault("stale_revision"));
        }
        Ok(())
    }

    pub fn handoff(
        &self,
        operation: &str,
        owner: &dyn RunOwner,
        task: &str,
        revision: i64,
        approve: impl FnOnce(&Value) -> bool,
    ) -> Result<Reservation> {
        id(&Value::from(operation))?;
        self.verify()?;
        let p = &self.pinned;
        let spec = owner
            .task_record(task)
            .map_err(|_| fault("work_unavailable"))?;
        if spec["revision"] != revision {
            return Err(fault("stale_revision"));
        }
        let input_revision=self.host.lifecycle(|tx|events(tx,&p.item))?;
        if input_revision>0 && spec["spec"]["role"]!="reader" {return Err(fault("access_denied"))}
        let mut intent = json!({"bot":p.bot,"item":p.item,"chat":p.chat,"work":p.work,
            "generation":p.generation,"workspace":p.workspace,"identity":self.identity,
            "run":owner.id(),"task":task,"revision":revision,"spec":spec["spec"],"operation":operation});
        if input_revision>0 {intent["events"]=json!(input_revision);}
        if !approve(&intent) {
            return Err(fault("access_denied"));
        }
        let digest = crate::imports::sha256(waing_bots_wire::canonical(&intent).as_bytes());
        self.host.with_recovery(&format!("launch:{}",p.bot),||{
            self.verify()?;
            self.host.lifecycle(|tx|{
                delegation::work_schema(tx)?;
                self.assignment(tx)?;
                if events(tx,&p.item)?!=input_revision {return Err(fault("stale_revision"))}
                tx.execute("INSERT OR IGNORE INTO supervised_inputs VALUES(?,?,?)",
                    params![p.bot,operation,input_revision]).map_err(db)?;
                tx.execute("INSERT OR IGNORE INTO supervised_items(bot,op,work,generation,item,chat,digest,run,task)
                    VALUES (?,?,?,?,?,?,?,?,?)",params![p.bot,operation,p.work,p.generation,p.item,p.chat,digest,owner.id(),task]).map_err(db)?;
                let same=tx.query_row("SELECT EXISTS(SELECT 1 FROM supervised_items WHERE bot=? AND op=? AND digest=?)",
                    params![p.bot,operation,digest],|r|r.get::<_,bool>(0)).map_err(db)?;
                if !same{return Err(fault("operation_conflict"))}
                Ok(())
            })?;
            let request=format!("item:{digest}");
            let r=match owner.reserve(task,&self.root,&request,&intent) {
                Ok(reservation)=>reservation,
                Err(error)=>{
                    // A definite refusal has no coordinator receipt. Leave
                    // uncertain operations pinned for reconciliation.
                    if !matches!(error,waing_host::orchestration::Error::Value(_)) &&
                        owner.receipt(&request)
                            .is_err_and(|e|e.reason()=="receipt_unavailable") {
                        self.host.lifecycle(|tx|{
                            tx.execute("DELETE FROM supervised_items WHERE bot=? AND op=? AND digest=? AND attempt IS NULL",
                                params![p.bot,operation,digest]).map_err(db)?;
                            tx.execute("DELETE FROM supervised_inputs WHERE bot=? AND op=? AND NOT EXISTS
                                (SELECT 1 FROM supervised_items WHERE bot=? AND op=?)",
                                params![p.bot,operation,p.bot,operation]).map_err(db)?;
                            Ok(())
                        })?;
                        return Err(fault("work_unavailable"))
                    }
                    return Err(fault("recovery_required"))
                }
            };
            self.host.lifecycle(|tx|{
                self.assignment(tx)?;
                if events(tx,&p.item)?!=input_revision {return Err(fault("recovery_required"))}
                let n=tx.execute("UPDATE supervised_items SET attempt=?1 WHERE bot=?2 AND op=?3 AND digest=?4
                    AND (attempt IS NULL OR attempt=?1)",params![r.attempt_id,p.bot,operation,digest]).map_err(db)?;
                if n!=1{return Err(fault("operation_conflict"))}
                Ok(r)
            })
        })
    }

    /// The board stores an accepted report reference. Its inbox stays separate.
    pub fn return_report(&self, operation: &str, owner: &dyn RunOwner, report: &str) -> Result<()> {
        let p = &self.pinned;
        let (task, attempt, digest) = owner
            .accepted_output(report)
            .map_err(|_| fault("work_unavailable"))?;
        let receipt =
            json!({"run":owner.id(),"task":task,"attempt":attempt,"report":report,"digest":digest})
                .to_string();
        self.host.lifecycle(|tx|{
            let prior=tx.query_row("SELECT report FROM supervised_items WHERE bot=? AND op=? AND work=? AND generation=? AND run=? AND task=? AND attempt=?",
                params![p.bot,operation,p.work,p.generation,owner.id(),task,attempt],|r|r.get::<_,Option<String>>(0)).optional().map_err(db)?
                .ok_or_else(||fault("operation_conflict"))?;
            if let Some(saved)=prior{
                return if saved==receipt{Ok(())}else{Err(fault("operation_conflict"))}
            }
            self.assignment(tx)?;
            let current=events(tx,&p.item)?;
            let saved=tx.query_row("SELECT events FROM supervised_inputs WHERE bot=? AND op=?",
                params![p.bot,operation],|r|r.get::<_,i64>(0)).optional().map_err(db)?.unwrap_or(0);
            if current!=saved {return Err(fault("stale_revision"))}
            if tx.execute("UPDATE work SET report=? WHERE id=? AND gen=? AND report IS NULL",params![receipt,p.work,p.generation]).map_err(db)?!=1{
                return Err(fault("stale_revision"))
            }
            tx.execute("UPDATE supervised_items SET report=? WHERE bot=? AND op=?",params![receipt,p.bot,operation]).map_err(db)?;
            Ok(())
        })
    }
}
