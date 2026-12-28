//! Slack actions are bound to an admitted human message. Only the private
//! foreground host receives provider credentials, never the owner panel.
use super::*;
use crate::{Host, groups::{db,member_grant,secret_like}, ingress::Event, store::require_enabled};
use waing_bots_transport::Sent;
use rusqlite::{Transaction,OptionalExtension,params};
use serde_json::json;

pub(crate) mod scheduled;
#[cfg(test)]
mod tests;

fn denied()->waing_bots_wire::Fault { fault("access_denied") }

fn schema(t:&Transaction)->Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS slack_message_sources(
        bot TEXT NOT NULL,team TEXT NOT NULL,app TEXT NOT NULL,event_id TEXT NOT NULL,
        source TEXT UNIQUE NOT NULL,actor TEXT NOT NULL,account TEXT NOT NULL,files TEXT NOT NULL,
        PRIMARY KEY(bot,team,app,event_id));
        CREATE TABLE IF NOT EXISTS slack_reaction_ops(
        operation TEXT PRIMARY KEY,digest TEXT NOT NULL,state TEXT NOT NULL);").map_err(db)
}

pub(crate) struct Source {
    key:String, actor:String, files:Value,
}
impl Source {
    pub(crate) fn new(e:&Event,actor:&str,files:&[slack::FileMetadata])->Self {
        let entries=files.iter().take(20).filter(|f|{
            f.id.starts_with('F') && (2..=64).contains(&f.id.len())
                && f.id.bytes().all(|b|b.is_ascii_uppercase()||b.is_ascii_digit())
                && (1..=1024).contains(&f.name.encode_utf16().count()) && !secret_like(&f.name)
                && !f.name.contains(['/', '\\', ':']) && !f.name.chars().any(char::is_control)
                && f.media_type.as_deref().is_none_or(|m|m.len()<=128 && !secret_like(m)
                    && m.bytes().all(|b|b.is_ascii_alphanumeric()||b"/.+_-".contains(&b)))
        }).map(|f|json!({"id":f.id,"name":f.name,"mediaType":f.media_type,"size":f.size})).collect();
        Self{key:e.key(),actor:actor.into(),files:Value::Array(entries)}
    }

    pub(crate) fn record(&self,t:&Transaction,e:&Event)->Result<()> {
        let (team,user)=e.account.split_once(':').ok_or_else(denied)?;
        if self.key!=e.key() || e.actor.origin!="slack" || e.actor.tenant!=e.account {
            return Err(denied());
        }
        schema(t)?;
        t.execute("INSERT OR IGNORE INTO slack_message_sources VALUES(?,?,?,?,?,?,?,?)",
            params![e.actor.bot,team,e.installation,e.id,self.key,self.actor,user,self.files.to_string()]).map_err(db)?;
        let s=lookup(t,&e.actor.bot,team,e.installation,e.id)?;
        if s.actor!=self.actor || s.person!=e.actor.person || s.room!=e.room || s.thread!=e.thread
            || s.account!=user || s.epoch as u64!=e.actor.grant_revision || s.files!=self.files {
            return Err(denied());
        }
        Ok(())
    }
}

#[derive(PartialEq)]
struct Scope {
    bot:String, team:String, app:String, event:String, actor:String, account:String,
    person:String, room:String, thread:String, epoch:i64, files:Value,
}

fn lookup(t:&Transaction,bot:&str,team:&str,app:&str,event:&str)->Result<Scope>{
    require_enabled(t,bot)?;
    if !crate::outbox::sharing_on(t)? || !crate::store::has_table(t,"slack_message_sources")? {
        return Err(denied());
    }
    let (actor,account,person,room,thread,epoch,raw):(String,String,String,String,String,i64,String)=
        t.query_row("SELECT s.actor,s.account,r.person,r.room,r.thread,r.grant_revision,s.files
            FROM slack_message_sources s
            JOIN slack_installations i USING(bot,team,app,account)
            JOIN slack_actors a ON a.bot=s.bot AND a.team=s.team AND a.app=s.app AND a.actor=s.actor
            JOIN bot_inbox b ON b.event=s.source
            JOIN bot_replies r ON r.id=b.reply AND r.source=s.source AND r.bot=s.bot AND r.person=a.person
            JOIN rooms m ON m.id=r.room AND m.bot=s.bot
            JOIN posts p ON p.room=r.room AND p.seq=r.seq AND p.withdrawn=0 AND p.actor=r.person AND p.seq>m.cutoff
            WHERE s.bot=? AND s.team=? AND s.app=? AND s.event_id=? AND i.active=1",
            [bot,team,app,event],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get(6)?)))
            .optional().map_err(db)?.ok_or_else(denied)?;
    let parts:Vec<_>=thread.split(':').collect();
    let [workspace,channel,_,user]=parts.as_slice() else{return Err(denied())};
    let prefix=format!("slack:{team}:{channel}:");
    if *workspace!=team || *user!=account || !event.strip_prefix(&prefix).is_some_and(|ts|
        ts.split_once('.').is_some_and(|(s,f)|!s.is_empty() && f.len()==6
            && s.bytes().chain(f.bytes()).all(|b|b.is_ascii_digit())))
        || member_grant(t,&room,&person)?!=Some(epoch) {return Err(denied());}
    Ok(Scope{bot:bot.into(),team:team.into(),app:app.into(),event:event.into(),actor,account,
        person,room,thread,epoch,files:serde_json::from_str(&raw).map_err(|_|denied())?})
}

fn resolve(h:&Host,bot:&str,q:&Value)->Result<Scope>{
    h.lifecycle(|t|lookup(t,bot,text(q,"teamId")?,text(q,"appId")?,text(q,"eventId")?))
}

pub(crate) fn files(h:&Host,bot:&str,q:&Value)->Result<Value>{
    let s=resolve(h,bot,q)?;
    Ok(json!({"teamId":s.team,"appId":s.app,"eventId":s.event,"files":s.files}))
}

/// Keep the owner's picker scoped to the same current grants as file access.
pub(crate) fn recent(t:&Transaction,bot:&str,team:&str,app:&str)->Result<Vec<String>> {
    if !crate::store::has_table(t,"slack_message_sources")? {return Ok(vec![]);}
    if !crate::outbox::sharing_on(t)? {return Ok(vec![]);}
    require_enabled(t,bot)?;
    let mut query=t.prepare("SELECT s.event_id FROM slack_message_sources s
        JOIN slack_installations i USING(bot,team,app,account)
        JOIN slack_actors a ON a.bot=s.bot AND a.team=s.team AND a.app=s.app AND a.actor=s.actor
        JOIN bot_inbox b ON b.event=s.source
        JOIN bot_replies r ON r.id=b.reply AND r.source=s.source AND r.bot=s.bot AND r.person=a.person
        JOIN rooms m ON m.id=r.room AND m.bot=s.bot
        JOIN members n ON n.room=r.room AND n.actor=r.person AND n.epoch=r.grant_revision AND n.active=1
        JOIN posts p ON p.room=r.room AND p.seq=r.seq AND p.withdrawn=0 AND p.actor=r.person AND p.seq>m.cutoff
        WHERE s.bot=? AND s.team=? AND s.app=? AND i.active=1 ORDER BY s.rowid DESC LIMIT 100").map_err(db)?;
    query.query_map([bot,team,app],|r|r.get(0)).map_err(db)?
        .collect::<rusqlite::Result<Vec<String>>>().map_err(db)
}

pub(crate) fn prune(t:&rusqlite::Connection,bot:&str,team:&str)->Result<()> {
    if !crate::store::has_table(t,"slack_message_sources")? {return Ok(());}
    t.execute("DELETE FROM slack_message_sources AS s WHERE bot=? AND team=?
        AND NOT EXISTS (SELECT 1 FROM slack_actors a JOIN bot_replies r ON r.source=s.source
            WHERE a.bot=s.bot AND a.team=s.team AND a.app=s.app AND a.actor=s.actor AND a.person=r.person)",
        [bot,team]).map_err(db)?;
    Ok(())
}

pub(crate) fn may_send(t:&Transaction,source:&str)->Result<bool>{
    if !source.starts_with("[\"slack\",") || !crate::store::has_table(t,"slack_installations")? {
        return Ok(true);
    }
    if !crate::store::has_table(t,"slack_message_sources")? {return Ok(false);}
    let key:Option<(String,String,String,String)>=t.query_row(
        "SELECT bot,team,app,event_id FROM slack_message_sources WHERE source=?",[source],
        |r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).optional().map_err(db)?;
    let Some((bot,team,app,event))=key else{return Ok(false)};
    match lookup(t,&bot,&team,&app,&event) {
        Ok(_)=>Ok(true),
        Err(e) if e.code=="access_denied"=>Ok(false),
        Err(e)=>Err(e),
    }
}

fn active_turn(h:&Host,s:&Scope,at:i64)->Result<bool>{
    current_turn(h,s,at,"answering",None)
}

fn current_turn(h:&Host,s:&Scope,at:i64,state:&str,seq:Option<i64>)->Result<bool>{
    h.lifecycle(|t|{
        if lookup(t,&s.bot,&s.team,&s.app,&s.event)?!=*s {return Ok(false);}
        t.query_row("SELECT EXISTS(SELECT 1 FROM slack_message_sources s
            JOIN bot_replies r ON r.source=s.source
            WHERE s.bot=? AND s.team=? AND s.app=? AND s.event_id=?
            AND r.owner=? AND r.state=? AND r.expires>? AND (? IS NULL OR r.seq=?)
            AND NOT EXISTS(SELECT 1 FROM bot_replies newer WHERE newer.stream=r.stream
                AND newer.room=r.room AND newer.thread=r.thread AND newer.id>r.id))",
            params![s.bot,s.team,s.app,s.event,h.instance,state,at,seq,seq],|r|r.get(0)).map_err(db)
    })
}

pub(crate) const SEARCH_UNAVAILABLE:&str="Slack search unavailable for this request.";

// Held only by the running Socket Mode bridge. No user grant is persisted.
pub(crate) struct Search {
    actor:String,
    token:String,
    // A single current result per grant. Only the fallback enters the durable outbox.
    pending:Option<(Scope,String)>,
}

impl Search {
    pub(super) fn configured(p:&Value,app:&str,team:&str,people:&[&str])->Result<Option<Self>>{
        let Some(g)=p.get("search_grant") else{return Ok(None)};
        let actor=text(g,"actor")?;
        let token=text(g,"user_token")?;
        if g.as_object().is_none_or(|o|o.len()!=4) || g["appId"]!=app || g["teamId"]!=team
            || !people.contains(&actor) || slack::SearchGrant::new(app,team,actor,token).is_none(){
            return Err(denied());
        }
        Ok(Some(Self{actor:actor.into(),token:token.into(),pending:None}))
    }

    pub(crate) fn excerpt(&self,h:&Host,room:&str,seq:i64,at:i64)->Option<&str>{
        let (scope,text)=self.pending.as_ref()?;
        if scope.actor!=self.actor || scope.room!=room
            || !current_turn(h,scope,at,"sending",Some(seq)).unwrap_or(false){return None;}
        Some(text)
    }

    pub(crate) fn answer(&mut self,client:&mut slack::Slack,h:&Host,e:&Event,query:&str)->Result<()>{
        // Replace the last result only after successful authorization and lookup.
        let team=e.account.split_once(':').ok_or_else(denied)?.0;
        let s=h.lifecycle(|t|lookup(t,&e.actor.bot,team,e.installation,e.id))?;
        if s.actor!=self.actor || s.thread!=e.thread || !s.thread.split(':').nth(1).is_some_and(|c|c.starts_with('D'))
            || secret_like(query) {return Err(denied());}
        let grant=slack::SearchGrant::new(&s.app,team,&s.actor,&self.token).ok_or_else(denied)?;
        let allowed=||active_turn(h,&s,now()).unwrap_or(false);
        let hits=client.search(&s.actor,query,5,Some(&grant),allowed).map_err(|error|match error{
            waing_bots_transport::PollError::Unauthorized=>denied(),
            _=>fault("provider_unavailable"),
        })?;
        if !allowed(){return Err(denied());}
        let mut answer=String::new();
        for hit in hits.into_iter().filter(|hit|!secret_like(&hit.text)) {
            let excerpt:String=hit.text.chars().take(400).collect();
            let safe=excerpt.replace('&',"&amp;").replace('<',"&lt;").replace('>',"&gt;");
            answer.push_str(&format!("{} · {} · {}\n{}\n",hit.channel,hit.ts,hit.author,safe));
        }
        if answer.is_empty(){answer.push_str("No matching public Slack messages.");}
        self.pending=Some((s,answer));
        Ok(())
    }
}

fn reaction(h:&Host,s:&Scope,op:&str,emoji:&str,remove:bool,send:impl FnOnce()->Sent)->Result<Value>{
    if !(1..=100).contains(&emoji.len()) || !emoji.bytes().all(|b|b.is_ascii_alphanumeric()||b"_+-".contains(&b)){
        return Err(invalid());
    }
    message_change(h,s,op,Some(emoji),remove,send)
}

fn pin(h:&Host,s:&Scope,op:&str,remove:bool,send:impl FnOnce()->Sent)->Result<Value>{
    message_change(h,s,op,None,remove,send)
}

fn message_change(h:&Host,s:&Scope,op:&str,emoji:Option<&str>,remove:bool,send:impl FnOnce()->Sent)->Result<Value>{
    if op.len()!=32 || !op.bytes().all(|b|b.is_ascii_hexdigit()){return Err(invalid());}
    // A string preserves existing reaction identities. Null is reserved for pins.
    let digest=crate::imports::sha256(waing_bots_wire::canonical(&json!([s.bot,s.team,s.app,s.event,
        s.actor,s.account,s.room,s.epoch,s.person,s.thread,emoji,remove])).as_bytes());
    let previous=h.lifecycle(|t|{
        if lookup(t,&s.bot,&s.team,&s.app,&s.event)?!=*s {return Err(denied());}
        // Crash after this point leaves an ambiguous operation, never a retry ticket.
        if t.execute("INSERT OR IGNORE INTO slack_reaction_ops VALUES(?,?,'unknown')",[op,&digest]).map_err(db)?==1 {
            return Ok(None);
        }
        t.query_row("SELECT state FROM slack_reaction_ops WHERE operation=? AND digest=?",
            [op,&digest],|r|r.get::<_,String>(0)).optional().map_err(db)?
            .map(Some).ok_or_else(||fault("operation_conflict"))
    })?;
    if let Some(state)=previous {return Ok(json!({"operationId":op,"state":state}));}
    let state=match send(){
        Sent::Accepted(_)=>"accepted",Sent::Refused=>"refused",Sent::Unknown=>"unknown",Sent::NotSent=>"not_sent",
    };
    h.lifecycle(|t|{
        t.execute("UPDATE slack_reaction_ops SET state=? WHERE operation=? AND digest=?",
            [state,op,&digest]).map_err(db)?;
        Ok(())
    })?;
    Ok(json!({"operationId":op,"state":state}))
}

pub fn serve(root:&Path)->Result<()> {
    if std::env::var_os("WAING_BOT_CHANNEL").is_some(){return Err(denied());}
    let mut input=vec![];
    std::io::stdin().lock().take(65537).read_to_end(&mut input).map_err(|_|invalid())?;
    if input.len()>65536 {return Err(invalid());}
    let q=crate::ipc::webhooks::local::object(&input,false)?;
    let h=crate::open(root)?;
    if text(&q,"roster")?!=h.roster_id {return Err(denied());}
    let bot=text(&q,"bot")?;
    let s=resolve(&h,bot,&q)?;
    let allowed=||resolve(&h,bot,&q).is_ok_and(|current|current==s);
    if q["action"]=="scheduled" && q.as_object().is_some_and(|o|o.len()==6+usize::from(o.contains_key("after"))){
        let after=q.get("after").map_or(Some(0),Value::as_i64).filter(|v|*v>=0).ok_or_else(invalid)?;
        println!("{}",scheduled::list(&h,&s,after)?);
        return Ok(());
    }
    let p=&q["provider"];
    if p.as_object().is_none_or(|o|o.len()!=2){return Err(invalid());}
    let mut client=slack::Slack::new(text(p,"app_token")?,text(p,"token")?,&s.app,&s.team,
        &s.account,&[&s.actor],slack::OFFICIAL).ok_or_else(invalid)?;
    let result=match text(&q,"action")? {
        "schedule" if q.as_object().is_some_and(|o|o.len()==10)=>{
            let body=text(&q,"text")?;
            let at=q["postAt"].as_i64().ok_or_else(invalid)?;
            let ts=s.event.rsplit(':').next().ok_or_else(invalid)?;
            scheduled::change(&h,&s,text(&q,"operationId")?,scheduled::Change::Post(body,at),
                ||client.schedule(&s.thread,ts,body,at,allowed))?
        }
        "cancelScheduled" if q.as_object().is_some_and(|o|o.len()==9)=>{
            let id=text(&q,"scheduledId")?;
            let ts=s.event.rsplit(':').next().ok_or_else(invalid)?;
            scheduled::change(&h,&s,text(&q,"operationId")?,scheduled::Change::Cancel(id),
                ||client.cancel_scheduled(&s.thread,ts,id,allowed))?
        }
        "pin" if q.as_object().is_some_and(|o|o.len()==9)=>{
            let remove=q["remove"].as_bool().ok_or_else(invalid)?;
            let ts=s.event.rsplit(':').next().ok_or_else(invalid)?;
            pin(&h,&s,text(&q,"operationId")?,remove,||client.pin(&s.thread,ts,remove,allowed))?
        }
        "reaction" if q.as_object().is_some_and(|o|o.len()==10)=>{
            let emoji=text(&q,"emoji")?;
            let remove=q["remove"].as_bool().ok_or_else(invalid)?;
            let ts=s.event.rsplit(':').next().ok_or_else(invalid)?;
            reaction(&h,&s,text(&q,"operationId")?,emoji,remove,
                ||client.react(&s.thread,ts,emoji,remove,allowed))?
        }
        _=>return Err(invalid()),
    };
    if !allowed(){return Err(denied());}
    println!("{result}");
    Ok(())
}
