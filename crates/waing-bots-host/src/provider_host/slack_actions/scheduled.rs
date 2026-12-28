//! Slack owns delivery after acceptance. Only an exact, locally recorded
//! schedule can be cancelled. No message content is retained here.
use super::*;

#[derive(Clone,Copy)]
pub(super) enum Change<'a>{Post(&'a str,i64),Cancel(&'a str)}

fn scope(s:&Scope)->String{
    crate::imports::sha256(waing_bots_wire::canonical(&json!([s.bot,s.team,s.app,s.account,s.actor,
        s.room,s.thread,s.person,s.epoch,s.event])).as_bytes())
}

fn ready(t:&Transaction,s:&Scope)->Result<()>{
    if lookup(t,&s.bot,&s.team,&s.app,&s.event)?!=*s{return Err(denied());}
    t.execute_batch("CREATE TABLE IF NOT EXISTS slack_scheduled_ops(
        operation TEXT PRIMARY KEY,scope TEXT NOT NULL,scheduled TEXT,post_at INTEGER,cancel_op TEXT,
        UNIQUE(scope,scheduled,post_at));
        CREATE TABLE IF NOT EXISTS slack_scheduled_sources(
        scope TEXT PRIMARY KEY,bot TEXT,team TEXT,app TEXT);").map_err(db)
}

pub(crate) fn outstanding(t:&Transaction,bot:&str,team:&str,app:&str)->Result<i64>{
    if !crate::store::has_table(t,"slack_scheduled_sources")?{return Ok(0);}
    t.query_row("SELECT count(*) FROM slack_scheduled_sources s JOIN slack_scheduled_ops p USING(scope)
        JOIN slack_reaction_ops a ON a.operation=p.operation LEFT JOIN slack_reaction_ops c ON c.operation=p.cancel_op
        WHERE s.bot=? AND s.team=? AND s.app=? AND p.post_at>unixepoch()
        AND a.state IN ('accepted','unknown') AND (c.state IS NULL OR c.state<>'accepted')",
        [bot,team,app],|r|r.get(0)).map_err(db)
}

pub(super) fn list(h:&Host,s:&Scope,after:i64)->Result<Value>{
    h.lifecycle(|t|{
        ready(t,s)?;
        let mut posts=t.prepare("SELECT p.scheduled,p.post_at,c.state,p.rowid FROM slack_scheduled_ops p
            JOIN slack_reaction_ops a ON a.operation=p.operation
            LEFT JOIN slack_reaction_ops c ON c.operation=p.cancel_op
            WHERE p.scope=? AND p.post_at>unixepoch() AND a.state='accepted'
            AND (c.state IS NULL OR c.state<>'accepted') AND p.rowid>? ORDER BY p.rowid LIMIT 101")
            .and_then(|mut stmt|stmt.query_map(params![scope(s),after],|r|Ok(json!({"cursor":r.get::<_,i64>(3)?,"scheduledId":r.get::<_,String>(0)?,
                "postAt":r.get::<_,i64>(1)?,"cancellation":r.get::<_,Option<String>>(2)?})))?
                .collect::<rusqlite::Result<Vec<_>>>()).map_err(db)?;
        let more=posts.len()>100;
        posts.truncate(100);
        Ok(json!({"posts":posts,"more":more,"source":"local"}))
    })
}

pub(super) fn change(h:&Host,s:&Scope,op:&str,action:Change<'_>,send:impl FnOnce()->Sent)->Result<Value>{
    if op.len()!=32 || !op.bytes().all(|b|b.is_ascii_hexdigit()){return Err(invalid());}
    let scope=scope(s);
    let request=match action{
        Change::Post(body,at) if !body.trim().is_empty() && body.chars().count()<=40000
            && !secret_like(body)=>json!(["schedule",scope,body,at]),
        Change::Cancel(id) if !id.is_empty() && id.len()<=64=>json!(["cancel",scope,id]),
        _=>return Err(invalid()),
    };
    let digest=crate::imports::sha256(waing_bots_wire::canonical(&request).as_bytes());
    let answer=|state:&str,id:Option<&str>|json!({"operationId":op,"state":state,"scheduledId":id});
    let replay=h.lifecycle(|t|{
        ready(t,s)?;
        if t.execute("INSERT OR IGNORE INTO slack_reaction_ops VALUES(?,?,'unknown')",[op,&digest]).map_err(db)?==0{
            return t.query_row("SELECT a.state,p.scheduled FROM slack_reaction_ops a
                JOIN slack_scheduled_ops p USING(operation) WHERE operation=? AND a.digest=?",
                [op,&digest],|r|Ok(answer(&r.get::<_,String>(0)?,r.get::<_,Option<String>>(1)?.as_deref())))
                .optional().map_err(db)?.map(Some).ok_or_else(||fault("operation_conflict"));
        }
        match action{
            Change::Post(_,at)=>{
                t.execute("INSERT OR IGNORE INTO slack_scheduled_sources VALUES(?,?,?,?)",
                    params![scope,s.bot,s.team,s.app]).map_err(db)?;
                let current=now()/1000;
                if at<=current || at>current+120*86400{return Err(invalid());}
                t.execute("INSERT INTO slack_scheduled_ops(operation,scope,post_at) VALUES(?,?,?)",
                    params![op,scope,at]).map_err(db)?;
            }
            Change::Cancel(id)=>{
                if t.execute("UPDATE slack_scheduled_ops SET cancel_op=? WHERE scope=? AND scheduled=?
                    AND post_at>unixepoch() AND (cancel_op IS NULL OR cancel_op IN
                        (SELECT operation FROM slack_reaction_ops WHERE state IN ('not_sent','refused')))",
                    params![op,scope,id]).map_err(db)?!=1{return Err(denied());}
                t.execute("INSERT INTO slack_scheduled_ops(operation,scope,scheduled) VALUES(?,?,?)",
                    params![op,scope,id]).map_err(db)?;
            }
        }
        Ok(None)
    })?;
    if let Some(saved)=replay{return Ok(saved);}
    let (state,id)=match send(){
        Sent::Accepted(id)=>("accepted",Some(id)),Sent::Unknown=>("unknown",None),
        Sent::NotSent=>("not_sent",None),Sent::Refused=>("refused",None),
    };
    h.lifecycle(|t|{
        t.execute("UPDATE slack_reaction_ops SET state=? WHERE operation=? AND digest=?",
            [state,op,&digest]).map_err(db)?;
        if matches!(action,Change::Post(..)){
            t.execute("UPDATE slack_scheduled_ops SET scheduled=? WHERE operation=?",params![id,op]).map_err(db)?;
        }
        Ok(answer(state,match action{Change::Post(..)=>id.as_deref(),Change::Cancel(id)=>Some(id)}))
    })
}
