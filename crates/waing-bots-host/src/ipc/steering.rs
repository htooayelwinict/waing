//! Owner steering is offered to one live panel turn. The handler that owns
//! the signed runner exchange dispatches it between normal observations.
//! Only the operation digest and disposition survive a disconnect.
use crate::{Host,Result,fault,groups::db,supervisor::{Attempt,Supervisor}};
use rusqlite::{OptionalExtension,params};
use serde_json::{Value,json};
use std::{collections::HashMap,sync::mpsc,time::{Instant,Duration}};

type Key=(String,String,String);
pub(crate) type Routes=HashMap<Key,mpsc::SyncSender<Command>>;
pub(crate) struct Command {
    id:String,
    text:String,
    digest:String,
    deadline:Instant,
    reply:mpsc::Sender<Result<bool>>,
}

const TABLE:&str="CREATE TABLE IF NOT EXISTS owner_steering(
    bot TEXT, session TEXT, operation TEXT, digest TEXT NOT NULL, accepted INTEGER,
    PRIMARY KEY(bot,session,operation));
    CREATE TRIGGER IF NOT EXISTS remove_steering AFTER DELETE ON bots BEGIN
        DELETE FROM owner_steering WHERE bot=OLD.id;
    END;";

fn known(host:&Host,key:&Key,id:&str,digest:&str,reserve:bool)->Result<Option<bool>> {
    host.with_tables(TABLE,|t| {
        crate::store::require_enabled(t,&key.0)?;
        crate::chats::owner_home(t,&key.0)?;
        t.execute_batch(ROUTING).map_err(db)?;
        let conflict:bool=t.query_row("SELECT EXISTS(
            SELECT 1 FROM owner_follow_routes WHERE bot=?1 AND operation=?2 AND (queue OR digest!=?3)
            UNION ALL SELECT 1 FROM owner_steering WHERE bot=?1 AND operation=?2 AND session!=?4
            UNION ALL SELECT 1 FROM bot_chat_messages WHERE bot=?1 AND viewer='owner' AND id=?2)",
            params![key.0,id,digest,key.1],|r|r.get(0)).map_err(db)?;
        if conflict {return Err(fault("operation_conflict"));}
        let found:Option<(String,Option<bool>)>=t.query_row(
            "SELECT digest,accepted FROM owner_steering WHERE bot=? AND session=? AND operation=?",
            params![key.0,key.1,id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
        if let Some((saved,accepted))=found {
            if saved!=digest {return Err(fault("operation_conflict"));}
            return accepted.map(Some).ok_or_else(||fault("recovery_required"));
        }
        if reserve {
            let active:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats c
                JOIN bot_chat_messages m ON m.session=c.id AND m.bot=c.bot AND m.viewer=c.viewer
                WHERE c.bot=? AND c.id=? AND c.viewer='owner' AND c.visible AND NOT c.retired
                AND NOT c.background AND NOT c.linked AND c.agent=? AND m.id=? AND m.state='claimed')",
                params![key.0,key.1,crate::session_adapter::EXECUTOR,key.2],|r|r.get(0)).map_err(db)?;
            if !active { return Err(fault("turn_missing")); }
            t.execute("INSERT INTO owner_steering VALUES(?,?,?,?,NULL)",
                params![key.0,key.1,id,digest]).map_err(db)?;
        }
        Ok(None)
    })
}

pub(super) fn send(host:&Host,bot:&str,session:&str,turn:&str,id:&str,text:&str)->Result<Value> {
    let key=(bot.to_owned(),session.to_owned(),turn.to_owned());
    let digest=follow_digest(bot,session,turn,id,text);
    let accepted=if let Some(ok)=known(host,&key,id,&digest,false)? { ok } else {
        let (reply,rx)=mpsc::channel();
        let route=host.steering.lock().map_err(|_|fault("storage_error"))?
            .get(&key).cloned().ok_or_else(||fault("turn_missing"))?;
        route.try_send(Command { id:id.into(),text:text.into(),digest,
            deadline:Instant::now()+Duration::from_secs(5),reply })
            .map_err(|_|fault("session_busy"))?;
        rx.recv_timeout(Duration::from_secs(6)).map_err(|_|fault("recovery_required"))??
    };
    if !accepted {return Err(fault("turn_missing"));}
    Ok(json!({"id":session,"turnId":turn,"op":id,"accepted":true}))
}

pub(super) struct Active<'a> {
    host:&'a Host,
    key:Key,
    inbox:mpsc::Receiver<Command>,
}

impl<'a> Active<'a> {
    pub(super) fn open(host:&'a Host,bot:&str,session:&str,turn:&str)->Result<Self> {
        let key=(bot.to_owned(),session.to_owned(),turn.to_owned());
        let (tx,inbox)=mpsc::sync_channel(8);
        let mut routes=host.steering.lock().map_err(|_|fault("storage_error"))?;
        if routes.contains_key(&key) {return Err(fault("session_busy"));}
        routes.insert(key.clone(),tx);
        Ok(Self {host,key,inbox})
    }

    pub(super) fn forward(&self,s:&Supervisor,a:&Attempt) {
        let Ok(command)=self.inbox.try_recv() else {return};
        let result=self.admit(s,a,&command);
        let _=command.reply.send(result);
    }

    fn admit(&self,s:&Supervisor,a:&Attempt,c:&Command)->Result<bool> {
        if Instant::now()>=c.deadline || a.session!=self.key.1 {return Err(fault("turn_missing"));}
        if let Some(saved)=known(self.host,&self.key,&c.id,&c.digest,true)? {return Ok(saved);}
        let request=json!({"method":"owner_steer","actor":super::owner(&self.key.0),"operation_id":self.key.2,"steer_id":c.id,"text":c.text});
        let (reply,_,_)=s.bounded_exchange(a,request,None,None)?;
        let accepted=reply["accepted"].as_bool().ok_or_else(||fault("recovery_required"))?;
        let changed=self.host.connection()?.execute("UPDATE owner_steering SET accepted=?
            WHERE bot=? AND session=? AND operation=? AND digest=? AND accepted IS NULL",
            params![accepted,self.key.0,self.key.1,c.id,c.digest]).map_err(db)?;
        if changed!=1 {return Err(fault("recovery_required"));}
        Ok(accepted)
    }
}
impl Drop for Active<'_> {
    fn drop(&mut self) {
        if let Ok(mut routes)=self.host.steering.lock() {routes.remove(&self.key);}
    }
}

// The preference belongs to the local owner profile. Pin the chosen route
// before dispatch. A changed preference or a vanished runner cannot turn a
// previously offered steer into a second queued copy.
const ROUTING:&str="
    CREATE TABLE IF NOT EXISTS owner_follow_settings(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), queue INTEGER NOT NULL);
    INSERT OR IGNORE INTO owner_follow_settings VALUES(1,0);
    CREATE TABLE IF NOT EXISTS owner_follow_routes(
        bot TEXT, operation TEXT, digest TEXT NOT NULL, queue INTEGER NOT NULL,
        PRIMARY KEY(bot,operation));
    CREATE TRIGGER IF NOT EXISTS remove_follow_routes AFTER DELETE ON bots BEGIN
        DELETE FROM owner_follow_routes WHERE bot=OLD.id;
    END;";

fn follow_digest(bot:&str,session:&str,turn:&str,id:&str,text:&str)->String {
    crate::imports::sha256(waing_bots_wire::canonical(&json!([bot,session,turn,id,text])).as_bytes())
}

/// Called inside the message insertion transaction. An explicit queue has no
/// turn binding and cannot take over an automatic or uncertain dispatch.
pub(crate) fn allow_queue(t:&rusqlite::Connection,bot:&str,session:&str,id:&str,text:&str,
    turn:Option<&str>)->Result<()> {
    t.execute_batch(TABLE).map_err(db)?;
    t.execute_batch(ROUTING).map_err(db)?;
    let sent:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM owner_steering WHERE bot=? AND operation=?)",
        [bot,id],|r|r.get(0)).map_err(db)?;
    if sent {return Err(fault("operation_conflict"));}
    let route:Option<(String,bool)>=t.query_row("SELECT digest,queue FROM owner_follow_routes
        WHERE bot=? AND operation=?",[bot,id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
    match (route,turn) {
        (None,None)=>Ok(()),
        (Some((digest,true)),Some(turn)) if digest==follow_digest(bot,session,turn,id,text)=>Ok(()),
        _=>Err(fault("operation_conflict")),
    }
}

pub(super) fn preference(host:&Host,bot:&str,mode:Option<&Value>)->Result<Value> {
    host.with_tables(ROUTING,|t| {
        crate::store::require_enabled(t,bot)?;
        if let Some(mode)=mode {
            let queue=match mode.as_str() {
                Some("queue")=>true,Some("steer")=>false,_=>return Err(fault("invalid_request")),
            };
            t.execute("UPDATE owner_follow_settings SET queue=? WHERE singleton=1",[queue]).map_err(db)?;
        }
        let queue:bool=t.query_row("SELECT queue FROM owner_follow_settings WHERE singleton=1",[],|r|r.get(0)).map_err(db)?;
        Ok(json!({"mode":if queue {"queue"} else {"steer"}}))
    })
}

pub(super) fn follow(host:&Host,bot:&str,session:&str,turn:&str,id:&str,text:&str)->Result<Value> {
    use crate::session_adapter::{FollowUp,follow_up};
    let key=(bot.to_owned(),session.to_owned(),turn.to_owned());
    let digest=follow_digest(bot,session,turn,id,text);
    let available=text.len()<=16384 && host.steering.lock().map_err(|_|fault("storage_error"))?.contains_key(&key);
    let queue=host.with_tables(ROUTING,|t|{
        crate::store::require_enabled(t,bot)?;
        let prior:Option<(String,bool)>=t.query_row("SELECT digest,queue FROM owner_follow_routes
            WHERE bot=? AND operation=?",[bot,id],|r|Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
        if let Some((saved,route))=prior {
            if saved!=digest {return Err(fault("operation_conflict"));}
            return Ok(route);
        }
        crate::chats::owner_home(t,bot)?;
        t.execute_batch(TABLE).map_err(db)?;
        let used:bool=t.query_row("SELECT EXISTS(
            SELECT 1 FROM owner_steering WHERE bot=?1 AND operation=?2
            UNION ALL SELECT 1 FROM bot_chat_messages WHERE bot=?1 AND viewer='owner' AND id=?2)",
            [bot,id],|r|r.get(0)).map_err(db)?;
        if used {return Err(fault("operation_conflict"));}
        let active:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chat_messages
            WHERE bot=? AND viewer='owner' AND session=? AND id=? AND state='claimed')",
            [bot,session,turn],|r|r.get(0)).map_err(db)?;
        if !active {return Err(fault("stale_revision"));}
        let pref:bool=t.query_row("SELECT queue FROM owner_follow_settings WHERE singleton=1",[],|r|r.get(0)).map_err(db)?;
        let route=follow_up(pref,available)==FollowUp::Queue;
        t.execute("INSERT INTO owner_follow_routes VALUES(?,?,?,?)",params![bot,id,digest,route]).map_err(db)?;
        Ok(route)
    })?;
    if queue {
        host.chats(bot,crate::turns::Audience::Owner).queue_for_turn(session,id,text,turn)?;
    } else {
        send(host,bot,session,turn,id,text)?;
    }
    Ok(json!({"id":session,"turnId":turn,"op":id,"mode":if queue {"queue"} else {"steer"}}))
}
