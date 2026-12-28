//! Each Telegram request consumes just one prefix. Store its receipt and the
//! remaining suffix atomically. No automatic retry after an uncertain write.
use super::*;

fn continued(t:&Transaction,r:&Record) -> Result<bool> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS bot_telegram_parts(
        reply INTEGER NOT NULL,receipt TEXT NOT NULL,PRIMARY KEY(reply,receipt));
        CREATE TABLE IF NOT EXISTS bot_telegram_dispatch(
        reply INTEGER PRIMARY KEY,has_tail INTEGER NOT NULL)").map_err(db)?;
    t.query_row("SELECT EXISTS(SELECT 1 FROM bot_telegram_parts WHERE reply=?)",
        [r.id],|v|v.get(0)).map_err(db)
}

/// Commit this flag together with the sending claim. Expiry intentionally
/// erases the body, but a late receipt still needs to distinguish a prefix.
pub(super) fn prepare(t:&Transaction,r:&Record) -> Result<bool> {
    let prior=continued(t,r)?;
    let has_tail=r.text.as_deref().is_some_and(|s|!waing_bots_transport::telegram::split_message(s).1.is_empty());
    t.execute("INSERT INTO bot_telegram_dispatch(reply,has_tail) VALUES(?,?)
        ON CONFLICT(reply) DO UPDATE SET has_tail=excluded.has_tail",
        params![r.id,has_tail]).map_err(db)?;
    Ok(prior)
}

pub(super) fn confirm(t:&Transaction,r:&Record,receipt:&str) -> Result<Reply> {
    if !matches!(r.state.as_str(),"sending"|"unknown") || receipt.trim().is_empty() {
        return Ok(Reply::Denied);
    }
    let continued=continued(t,r)?;
    let tail=r.text.as_deref().map(|text|waing_bots_transport::telegram::split_message(text).1);
    let dispatch:Option<bool>=t.query_row("SELECT has_tail FROM bot_telegram_dispatch WHERE reply=?",
        [r.id],|v|v.get(0)).optional().map_err(db)?;
    // Legacy dispatches can only be reconstructed while the body still exists.
    let has_tail=match (dispatch,tail) {
        (Some(saved),Some(rest)) if saved != !rest.is_empty()=>return Ok(Reply::Denied),
        (Some(saved),_)=>saved,
        (None,Some(rest))=>!rest.is_empty(),
        (None,None)=>return Ok(Reply::Denied),
    };
    if continued || has_tail {
        let chat=r.thread.split(['#','/']).next().unwrap_or_default();
        let valid=receipt.split_once(':').is_some_and(|(c,id)|c==chat
            && id.parse::<i64>().is_ok_and(|n|n>0));
        if !valid || t.execute("INSERT OR IGNORE INTO bot_telegram_parts(reply,receipt) VALUES(?,?)",
            params![r.id,receipt]).map_err(db)?==0 {return Ok(Reply::Denied);}
    }
    if !has_tail {
        settle(t,r.id,&["sending","unknown"],"delivered",Some(receipt),None)?;
    } else {
        crate::telegram_threads::delivered(t,r.id,receipt)?;
        if let Some(run)=r.run && crate::schedules::stopped(t,run)? {
            settle(t,r.id,&["sending","unknown"],"failed",None,Some("stopped"))?;
        } else if let Some(tail)=tail {
            t.execute("UPDATE bot_replies SET state='held',text=?,owner=NULL,retry_at=NULL,
                reason=NULL WHERE id=? AND state IN ('sending','unknown')",params![tail,r.id]).map_err(db)?;
        } else {
            settle(t,r.id,&["sending","unknown"],"expired",None,Some("deadline"))?;
        }
    }
    read(t,r.id)
}
