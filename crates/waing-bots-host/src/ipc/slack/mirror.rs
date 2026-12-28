//! Slack conversation switches belong to an admitted provider session. Neither
//! a room id, the bot's home chat nor a caller-supplied thread establishes one.
use super::{active, db, denied, destination, fault, field, invalid, muted_in, require_enabled};
use crate::{Host, Result, groups::member_grant, imports::now_ms, ingress::Event};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

#[cfg(test)]
mod tests;

pub(super) fn schema(t:&Connection)->Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS slack_mirrors(
        session TEXT PRIMARY KEY, bot TEXT NOT NULL, team TEXT NOT NULL, app TEXT NOT NULL,
        thread TEXT NOT NULL, room TEXT NOT NULL, person TEXT NOT NULL, actor TEXT NOT NULL,
        epoch INTEGER NOT NULL, source TEXT NOT NULL, choice INTEGER, blocked TEXT, external INTEGER,
        facts TEXT, checked INTEGER);
        CREATE INDEX IF NOT EXISTS mirror_team ON slack_mirrors(bot,team);
        CREATE TABLE IF NOT EXISTS slack_mirror_posts(
        session TEXT NOT NULL, item TEXT NOT NULL, digest BLOB NOT NULL, state TEXT NOT NULL,
        at INTEGER NOT NULL, error TEXT, PRIMARY KEY(session,item));
        CREATE TRIGGER IF NOT EXISTS remove_slack_mirror AFTER DELETE ON slack_mirrors BEGIN
            DELETE FROM slack_mirror_posts WHERE session=OLD.session;
        END;
        CREATE TRIGGER IF NOT EXISTS remove_slack_mirror_bot AFTER DELETE ON bots BEGIN
            DELETE FROM slack_mirrors WHERE bot=OLD.id;
        END;").map_err(db)
}

pub(super) fn prune(t:&Connection,bot:&str,team:&str)->Result<()> {
    t.execute("DELETE FROM slack_mirrors AS m WHERE bot=? AND team=? AND NOT EXISTS(
        SELECT 1 FROM slack_actors a WHERE a.bot=m.bot AND a.team=m.team AND a.app=m.app
            AND a.person=m.person GROUP BY a.person HAVING count(*)=1 AND min(a.actor)=m.actor)",
        [bot,team]).map_err(db)?;
    Ok(())
}

/// Called only for a fresh, managed Slack admission under its inbox transaction.
/// Duplicates and denied frames cannot create links or clear a refusal.
pub(crate) fn opened(t:&Transaction<'_>,e:&Event<'_>)->Result<()> {
    let (team,account)=destination(e.thread)?;
    let a=&e.actor;
    if a.origin!="slack" || a.tenant!=e.account || e.account!=format!("{team}:{account}") {
        return Err(denied());
    }
    active(t,&a.bot,team,e.installation,account)?;
    let session=crate::session_adapter::personal_session(e,e.thread,None).ok_or_else(invalid)?;
    // Ambiguous mappings have no unique Slack author. Leave them unlinked.
    t.execute("INSERT INTO slack_mirrors(session,bot,team,app,thread,room,person,actor,epoch,source)
        SELECT ?1,?2,?3,?4,?5,?6,?7,min(actor),?8,?9 FROM slack_actors
        WHERE bot=?2 AND team=?3 AND app=?4 AND person=?7 GROUP BY person HAVING count(*)=1
        ON CONFLICT(session) DO UPDATE SET source=excluded.source,blocked=NULL,
            facts=CASE WHEN slack_mirrors.blocked IS NULL THEN slack_mirrors.facts END,
            checked=CASE WHEN slack_mirrors.blocked IS NULL THEN slack_mirrors.checked END
        WHERE slack_mirrors.actor=excluded.actor",
        params![session.as_str(),a.bot,team,e.installation,e.thread,e.room,a.person,a.grant_revision,e.key()]).map_err(db)?;
    Ok(())
}

const CURRENT:&str="FROM slack_mirrors m JOIN slack_installations i USING(bot,team,app)
    JOIN slack_actors a USING(bot,team,app,actor,person)
    JOIN slack_message_sources s ON s.source=m.source AND s.bot=m.bot AND s.team=m.team
        AND s.app=m.app AND s.actor=m.actor AND s.account=i.account
    JOIN bot_inbox b ON b.event=m.source
    JOIN bot_replies d ON d.id=b.reply AND d.source=m.source AND d.room=m.room AND d.bot=m.bot
        AND d.person=m.person AND d.thread=m.thread AND d.grant_revision=m.epoch
    JOIN posts p ON p.room=m.room AND p.seq=d.seq AND p.withdrawn=0
    JOIN rooms r ON r.id=m.room AND r.bot=m.bot
    JOIN members g ON g.room=m.room AND g.actor=m.person AND g.active=1 AND g.epoch=m.epoch
    WHERE m.bot=?1 AND m.team=?2 AND i.active=1
    AND EXISTS(SELECT 1 FROM sharing WHERE signed_in=1 AND enabled=1)";

pub(super) fn sessions(t:&Connection,bot:&str,team:&str)->Result<Vec<Value>> {
    if !crate::store::has_table(t,"slack_message_sources")? {return Ok(vec![]);}
    t.prepare(&format!("SELECT m.session,m.thread {CURRENT} ORDER BY m.rowid DESC LIMIT 100"))
        .map_err(db)?.query_map([bot,team],|r|Ok(json!({
            "sessionId":r.get::<_,String>(0)?,"thread":r.get::<_,String>(1)?
        }))).map_err(db)?.collect::<rusqlite::Result<_>>().map_err(db)
}

pub(crate) struct Target {
    pub bot:String,
    pub team:String,
    pub app:String,
    pub session:String,
    pub thread:String,
    source:String,
    choice:Option<bool>,
    blocked:Option<String>,
    external:Option<bool>,
    muted:bool,
    cached:Option<Value>,
}
impl Target {
    fn on(&self)->bool {
        // Socket Mode admits members via DM or app_mention. A legacy G id
        // alone does not imply a group DM. Slack Connect needs an owner choice.
        let dm=self.thread.split(':').nth(1).is_some_and(|c|c.starts_with('D'));
        self.choice.unwrap_or(!dm && self.external!=Some(true)) && self.blocked.is_none()
    }
    fn allowed(&self)->bool {
        self.choice==Some(true) && self.on() && !self.muted
    }
}

fn current(t:&Connection,bot:&str,team:&str,sid:&str)->Result<Target> {
    require_enabled(t,bot)?;
    if !crate::store::has_table(t,"slack_message_sources")? {return Err(denied());}
    let (app,thread,room,person,epoch,choice,blocked,external,facts,checked,source)=t.query_row(
        &format!("SELECT m.app,m.thread,m.room,m.person,m.epoch,m.choice,m.blocked,m.external,m.facts,m.checked,m.source
            {CURRENT} AND m.session=?3"),[bot,team,sid],|r|Ok((
            r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?,r.get::<_,String>(3)?,
            r.get::<_,i64>(4)?,r.get(5)?,r.get(6)?,r.get(7)?,r.get::<_,Option<String>>(8)?,
            r.get::<_,Option<i64>>(9)?,r.get(10)?))).optional().map_err(db)?.ok_or_else(denied)?;
    let (bound,user)=destination(&thread)?;
    if bound!=team || member_grant(t,&room,&person)?!=Some(epoch) {return Err(denied());}
    let muted=muted_in(t,bot,team,&app,user,&thread)?;
    let cached=facts.filter(|_|checked.is_some_and(|at|(0..300_000).contains(&now_ms().saturating_sub(at))))
        .and_then(|v|serde_json::from_str(&v).ok());
    Ok(Target{bot:bot.into(),team:team.into(),app,session:sid.into(),thread,source,choice,blocked,external,muted,cached})
}

/// Only the trusted, installation-bound service may supply these facts.
#[derive(Default)]
pub(crate) struct Facts {
    pub channel_name:Option<String>,
    pub dm:bool,
    pub external:bool,
    pub missing:bool,
    pub archived:bool,
    pub not_in_channel:bool,
    pub customize:bool,
}

pub(crate) type Receipt=std::result::Result<(),&'static str>;
/// The adapter must verify the target on every call, read only an admitted
/// owner's journal item and deduplicate a repeated client message id. A bot
/// token's ordinary reply endpoint cannot implement this contract.
pub(crate) trait Adapter {
    fn status(&self,_:&Target)->Option<Facts> { None }
    fn owner_text(&self,target:&Target,item:&str)->Option<String>;
    fn post(&self,target:&Target,client_id:&str,text:&str)->Receipt;
    fn delete(&self,target:&Target,client_id:&str)->Receipt;
}

fn status(host:&Host,link:&Target,adapter:Option<&dyn Adapter>)->Result<Value> {
    let facts=adapter.filter(|_|link.cached.is_none()).and_then(|a|a.status(link));
    host.lifecycle(|t|{
        let mut current=current(t,&link.bot,&link.team,&link.session)?;
        if let Some(f)=facts && current.source==link.source {
            let blocked=if f.missing || f.archived {Some("thread_unavailable")}
                else if f.not_in_channel {Some("not_in_channel")} else {None};
            let mut status=json!({"customize":f.customize});
            for (key,value) in [("external",f.external),("missing",f.missing),("archived",f.archived),
                ("notInChannel",f.not_in_channel),("dm",f.dm)] {
                if value {status[key]=json!(true);}
            }
            if let Some(name)=f.channel_name.filter(|name|(1..=200).contains(&name.len())
                && !name.chars().any(char::is_control) && !name.contains(['<','>'])
                && !crate::groups::secret_like(name)) {
                status["channelName"]=json!(name);
            }
            t.execute("UPDATE slack_mirrors SET external=?,blocked=?,facts=?,checked=? WHERE session=?",
                params![f.external,blocked,status.to_string(),now_ms(),link.session]).map_err(db)?;
            current.blocked=blocked.map(str::to_owned);
            current.external=Some(f.external);
            current.cached=Some(status);
        }
        let posts=t.prepare("SELECT item,state,at,error FROM slack_mirror_posts WHERE session=?
            AND state IN ('posting','failed','posted') ORDER BY at DESC,rowid DESC LIMIT 100")
            .map_err(db)?.query_map([&link.session],|r|Ok(json!({
                "itemId":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,
                "at":r.get::<_,i64>(2)?,"error":r.get::<_,Option<String>>(3)?
            }))).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
        Ok(json!({"teamId":link.team,"sessionId":link.session,"thread":link.thread,
            "status":current.cached,"blocked":current.blocked,"chosen":current.choice.is_some(),
            "on":current.on(),"canPost":current.allowed() && adapter.is_some(),"posts":posts}))
    })
}

fn client_id(item:&str)->Result<&str> {
    item.strip_prefix("orca:").filter(|s|(1..=128).contains(&s.len()) &&
        s.bytes().all(|c|c.is_ascii_alphanumeric() || matches!(c,b'_'|b'-'|b'.')))
        .ok_or_else(invalid)
}

fn locked<T>(host:&Host,bot:&str,team:&str,sid:&str,work:impl FnOnce(Target)->Result<T>)->Result<T> {
    if !sid.strip_prefix("bots-").is_some_and(|s|s.len()==64 &&
        s.bytes().all(|b|b.is_ascii_hexdigit() && !b.is_ascii_uppercase())) {return Err(invalid());}
    host.with_recovery(&format!("slack-mirror:{sid}"),||{
        let link=host.lifecycle(|t|{
            super::schema(t)?;
            let link=current(t,bot,team,sid)?;
            // The host is exclusive and the same per-session lock spans the
            // whole dispatch. Only an interrupted attempt can remain here.
            t.execute("UPDATE slack_mirror_posts SET state='failed',error='interrupted',at=?
                WHERE session=? AND state='posting'",params![now_ms(),sid]).map_err(db)?;
            Ok(link)
        })?;
        work(link)
    })
}

pub(crate) fn control(host:&Host,bot:&str,q:&Value,adapter:Option<&dyn Adapter>)->Result<Value>{
    let team=field(q,"teamId","T")?;
    let sid=q["sessionId"].as_str().ok_or_else(invalid)?;
    locked(host,bot,team,sid,|link|match q["action"].as_str(){
        Some("mirror.status")=>status(host,&link,adapter),
        Some("mirror.set")=>{
            let on=q["on"].as_bool().ok_or_else(invalid)?;
            let ok=host.lifecycle(|t|{
                let link=current(t,bot,team,sid)?;
                if on && link.blocked.is_some() {return Ok(false);}
                t.execute("UPDATE slack_mirrors SET choice=? WHERE session=?",params![on,sid]).map_err(db)?;
                Ok(true)
            })?;
            Ok(json!({"teamId":team,"sessionId":sid,"ok":ok}))
        }
        Some("mirror.post")=>{
            let item=q["itemId"].as_str().ok_or_else(invalid)?;
            let id=client_id(item)?;
            let op=q["operation"].as_str().ok_or_else(invalid)?;
            let expected=match op {
                "retry"|"dismiss"=>"failed","delete"=>"posted",_=>return Err(invalid()),
            };
            let eligible=host.lifecycle(|t|{
                current(t,bot,team,sid)?;
                if op=="dismiss" {
                    return t.execute("UPDATE slack_mirror_posts SET state='dismissed',error=NULL
                        WHERE session=? AND item=? AND state='failed'",[sid,item]).map(|n|n==1).map_err(db);
                }
                t.query_row("SELECT EXISTS(SELECT 1 FROM slack_mirror_posts
                    WHERE session=? AND item=? AND state=?)",[sid,item,expected],|r|r.get(0)).map_err(db)
            })?;
            let ok=if !eligible || op=="dismiss" {eligible} else {
                let adapter=adapter.ok_or_else(||fault("managed_account_required"))?;
                if op=="retry" {send(host,&link,item,adapter,true)?}
                else if matches!(adapter.delete(&link,id),Ok(()) | Err("not_found"|"deleted")) {
                    host.lifecycle(|t|{
                        current(t,bot,team,sid)?;
                        t.execute("UPDATE slack_mirror_posts SET state='deleted'
                            WHERE session=? AND item=? AND state='posted'",[sid,item]).map(|n|n==1).map_err(db)
                    })?
                } else {false}
            };
            Ok(json!({"teamId":team,"sessionId":sid,"itemId":item,"operation":op,"ok":ok}))
        }
        _=>Err(invalid()),
    })
}

/// Trusted owner journal admission only. No connector delivery, assistant
/// response, automation, command, or caller-supplied text enters this path.
pub(crate) fn admitted(host:&Host,bot:&str,team:&str,sid:&str,item:&str,adapter:&dyn Adapter)->Result<bool>{
    locked(host,bot,team,sid,|link|send(host,&link,item,adapter,false))
}

fn send(host:&Host,link:&Target,item:&str,adapter:&dyn Adapter,retry:bool)->Result<bool>{
    let id=client_id(item)?;
    if !link.allowed() {return Ok(false);}
    let Some(text)=adapter.owner_text(link,item) else {return Ok(false);};
    let digest=Sha256::digest(text.as_bytes()).to_vec();
    let sid=&link.session;
    let reserved=host.lifecycle(|t|{
        let fresh=current(t,&link.bot,&link.team,sid)?;
        if fresh.app!=link.app || !fresh.allowed() {return Ok(false);}
        // A terminal tombstone keeps replay from recreating a dismissed or
        // deleted post. The body stays in its own journal.
        let sql=if retry {
            "UPDATE slack_mirror_posts SET state='posting',error=NULL,at=?4
             WHERE session=?1 AND item=?2 AND digest=?3 AND state='failed'"
        } else {
            "INSERT INTO slack_mirror_posts(session,item,digest,state,at) VALUES(?1,?2,?3,'posting',?4)
             ON CONFLICT(session,item) DO NOTHING"
        };
        t.execute(sql,params![sid,item,digest,now_ms()]).map(|n|n==1).map_err(db)
    })?;
    if !reserved {return Ok(false);}
    let receipt=if text.trim().is_empty() {Err("empty")} else {adapter.post(link,id,&text)};
    let error=receipt.err().map(|e|match e {
        "empty"|"invalid_request"|"thread_not_found"|"is_archived"|"not_in_channel"|"missing_scope"
        |"file_too_large"|"rate_limited"|"transient"|"not_found"|"files_expired"|"deleted"
        |"not_installed"|"cloud_unreachable"=>e,
        _=>"slack_refused",
    });
    let blocked=match error {
        Some("thread_not_found"|"is_archived")=>Some("thread_unavailable"),
        Some("not_in_channel")=>Some("not_in_channel"),
        _=>None,
    };
    host.lifecycle(|t|{
        current(t,&link.bot,&link.team,sid)?;
        let state=if error.is_some() {"failed"} else {"posted"};
        let changed=t.execute("UPDATE slack_mirror_posts SET state=?,error=?,at=?
            WHERE session=? AND item=? AND digest=? AND state='posting'",
            params![state,error,now_ms(),sid,item,digest]).map_err(db)?;
        if changed!=1 {return Err(denied());}
        if blocked.is_some() {
            t.execute("UPDATE slack_mirrors SET blocked=?,facts=NULL,checked=NULL WHERE session=? AND source=?",
                params![blocked,sid,link.source]).map_err(db)?;
        }
        Ok(true)
    })
}
