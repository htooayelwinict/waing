//! An owner card queues a hidden answer behind a running chat. Only a
//! separately admitted owner session may take it. An uncertain submission
//! remains pending until its provider receipt can be reconciled.
use super::*;

fn tables(t:&Transaction<'_>)->Result<()> {
    schema(t)?;
    t.execute_batch("CREATE TABLE IF NOT EXISTS google_answers(
        bot TEXT NOT NULL,session TEXT NOT NULL,email TEXT NOT NULL,generation INTEGER NOT NULL,
        revision INTEGER NOT NULL,op TEXT PRIMARY KEY,state TEXT NOT NULL,
        UNIQUE(bot,session,email,generation,revision));
        CREATE TABLE IF NOT EXISTS google_answer_bindings(
            op TEXT PRIMARY KEY,binding TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS google_drop_binding AFTER DELETE ON google_answers BEGIN
            DELETE FROM google_answer_bindings WHERE op=OLD.op;
        END;
        CREATE TRIGGER IF NOT EXISTS google_clear_answers AFTER DELETE ON bots BEGIN
            DELETE FROM google_answers WHERE bot=OLD.id;
        END;
        CREATE TRIGGER IF NOT EXISTS google_retire_answers AFTER UPDATE OF generation ON google_accounts BEGIN
            DELETE FROM google_answers WHERE email=OLD.email AND state='queued';
        END;
        CREATE TRIGGER IF NOT EXISTS google_retire_access AFTER UPDATE OF revision ON google_access BEGIN
            DELETE FROM google_answers WHERE bot=OLD.bot AND state='queued';
        END;").map_err(db)
}

fn owner_chat(t:&Transaction<'_>,bot:&str,session:&str)->Result<()> {
    let allowed:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=? AND id=?
        AND viewer='owner' AND visible=1 AND retired=0 AND background=0 AND linked=0)",
        [bot,session],|row|row.get(0)).map_err(db)?;
    if allowed {Ok(())} else {Err(fault("chat_missing"))}
}

pub(super) fn queue(t:&Transaction<'_>,bot:&str,r:&Value)->Result<Value> {
    only(r,"account sessionId")?;
    tables(t)?;
    let address=account(&r["account"])?;
    let policy=access(t,bot)?;
    if !policy.permits(&address) {return Err(fault("google_account_denied"));}
    let (generation,_)=grant(t,&address)?;
    let home=crate::chats::owner_home(t,bot)?;
    let session=r.get("sessionId").map(identifier).transpose()?.or(home.as_deref())
        .ok_or_else(||fault("chat_missing"))?;
    owner_chat(t,bot,session)?;
    let op=sha256(waing_bots_wire::canonical(&json!(["google.bot.connected",bot,session,address,
        generation,policy.revision])).as_bytes());
    t.execute("INSERT OR IGNORE INTO google_answers VALUES(?,?,?,?,?,?,'queued')",
        params![bot,session,address,generation,policy.revision,op]).map_err(db)?;
    let state:String=t.query_row("SELECT state FROM google_answers WHERE op=?",[op],|row|row.get(0)).map_err(db)?;
    match state.as_str() {
        "queued"=>Ok(json!({"queued":true,"sent":false})),
        "done"=>Ok(json!({"queued":false,"sent":true})),
        _=>Err(fault("google_outcome_unknown")),
    }
}

impl Host {
    pub(crate) fn claim_google_answer(&self,bot:&str,session:&str,binding:&str)->Result<Option<(String,String)>> {
        self.lifecycle(|t| {
            tables(t)?;
            let policy=access(t,bot)?;
            owner_chat(t,bot,session)?;
            let next:Option<(String,String)>=t.query_row("SELECT a.op,a.email FROM google_answers a
                JOIN google_accounts g ON a.email=g.email AND a.generation=g.generation
                WHERE a.bot=? AND a.session=? AND a.revision=? AND a.state='queued'
                AND g.scopes IS NOT NULL ORDER BY a.rowid LIMIT 1",
                params![bot,session,policy.revision],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
            let Some((op,address))=next else {return Ok(None)};
            if !policy.permits(&address) {return Err(stale());}
            let line=match policy.selected(t)? {
                Some(d) if d==address=>format!("Connected Google account {address} (now the default)."),
                Some(d)=>format!("Connected Google account {address} (the default stays {d})."),
                None=>format!("Connected Google account {address}."),
            };
            if t.execute("UPDATE google_answers SET state='pending' WHERE op=? AND state='queued'",
                [&op]).map_err(db)?!=1 {return Err(stale());}
            t.execute("INSERT INTO google_answer_bindings VALUES(?,?)",params![op,binding]).map_err(db)?;
            Ok(Some((op,line)))
        })
    }

    pub(crate) fn pending_google_answer(&self,bot:&str,session:&str,binding:&str)->Result<Option<String>> {
        self.lifecycle(|t| {
            tables(t)?;
            owner_chat(t,bot,session)?;
            t.query_row("SELECT a.op FROM google_answers a JOIN google_answer_bindings b USING(op)
                WHERE a.bot=? AND a.session=? AND b.binding=? AND a.state='pending'
                ORDER BY a.rowid LIMIT 1",[bot,session,binding],|r|r.get(0)).optional().map_err(db)
        })
    }

    pub(crate) fn finish_google_answer(&self,bot:&str,session:&str,binding:&str,op:&str)->Result<()> {
        self.lifecycle(|t| {
            if t.execute("UPDATE google_answers SET state='done' WHERE bot=? AND session=? AND op=?
                AND state='pending' AND op IN (SELECT op FROM google_answer_bindings WHERE binding=?)",
                [bot,session,op,binding]).map_err(db)?!=1 {return Err(stale());}
            t.execute("DELETE FROM google_answer_bindings WHERE op=?",[op]).map_err(db)?;
            Ok(())
        })
    }
}
