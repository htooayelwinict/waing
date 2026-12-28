//! Local GitHub and Linear watches. Subscription identity stays independent
//! of the people permitted to comment. A revoked watch never auto-relinks.
use crate::{Host,Result,fault,groups::{db,secret_like},store::require_enabled};
use rusqlite::{Connection,OptionalExtension,params};
use serde_json::{Value,json};

fn invalid()->waing_bots_wire::Fault {fault("invalid_request")}
fn denied()->waing_bots_wire::Fault {fault("access_denied")}
fn token(v:&Value)->Result<&str> {
    v.as_str().filter(|s|!s.is_empty() && s.len()<=256 && !secret_like(s)
        && s.bytes().all(|b|b.is_ascii_alphanumeric() || b"._-/".contains(&b))).ok_or_else(invalid)
}
fn numeric(v:&Value)->Result<String>{
    let n=v.as_u64().or_else(||v.as_str()?.parse().ok()).filter(|n|*n>0).ok_or_else(invalid)?;
    if v.as_str().is_some_and(|s|s!=n.to_string()) {return Err(invalid());}
    Ok(n.to_string())
}
fn schema(t:&Connection)->Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS tracker_watches(
        bot TEXT NOT NULL,kind TEXT NOT NULL,account TEXT NOT NULL,installation TEXT NOT NULL,
        principal TEXT,target TEXT NOT NULL,team TEXT,project TEXT,active INTEGER NOT NULL,
        PRIMARY KEY(bot,kind,account,installation));
        CREATE TABLE IF NOT EXISTS tracker_principals(
        bot TEXT NOT NULL,kind TEXT NOT NULL,account TEXT NOT NULL,installation TEXT NOT NULL,
        actor TEXT NOT NULL,PRIMARY KEY(bot,kind,account,installation,actor));
        CREATE TABLE IF NOT EXISTS tracker_defaults(
        kind TEXT NOT NULL,principal TEXT NOT NULL,bot TEXT NOT NULL,PRIMARY KEY(kind,principal));").map_err(db)
}

pub(crate) fn configure(h:&Host,bot:&str,p:&Value,people:&[(String,String)])->Result<()> {
    let kind=token(&p["kind"])?;
    let (account,installation,principal,target,team,project)=match kind {
        "github"=>(numeric(&p["repo_id"])?,"long-poll",p.get("user_id").map(numeric).transpose()?,
            token(&p["repo"])?,None,None),
        "linear"=>{
            let workspace=token(&p["workspace"])?;
            (workspace.to_string(),token(&p["issue"])?,Some(workspace.to_string()),token(&p["issue"])?,
                p.get("team_id").map(token).transpose()?,p.get("project_id").map(token).transpose()?)
        }
        _=>return Err(invalid()),
    };
    h.lifecycle(|t|{
        schema(t)?;
        t.execute("INSERT OR IGNORE INTO tracker_watches VALUES(?,?,?,?,?,?,?,?,1)",
            params![bot,kind,account,installation,principal,target,team,project]).map_err(db)?;
        let ok:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM tracker_watches WHERE bot=?
            AND kind=? AND account=? AND installation=? AND principal IS ? AND target=?
            AND team IS ? AND project IS ? AND active=1)",
            params![bot,kind,account,installation,principal,target,team,project],|r|r.get(0)).map_err(db)?;
        if !ok {return Err(denied());}
        t.execute("DELETE FROM tracker_principals WHERE bot=? AND kind=? AND account=? AND installation=?",
            params![bot,kind,account,installation]).map_err(db)?;
        for (actor,_) in people {
            if kind=="linear" && p["author"]!=*actor {continue;}
            token(&json!(actor))?;
            t.execute("INSERT INTO tracker_principals VALUES(?,?,?,?,?)",
                params![bot,kind,account,installation,actor]).map_err(db)?;
        }
        Ok(())
    })
}

fn active(t:&Connection,bot:&str,kind:&str,installation:&str,account:&str)->Result<Option<bool>> {
    if !crate::store::has_table(t,"tracker_watches")? {return Ok(None);}
    t.query_row("SELECT active FROM tracker_watches WHERE bot=? AND kind=?
        AND account=? AND installation=?",[bot,kind,account,installation],|r|r.get(0)).optional().map_err(db)
}

pub(crate) fn require(h:&Host,bot:&str,kind:&str,installation:&str,account:&str)->Result<()> {
    let t=h.connection()?;
    // Existing embedded providers without an owner registry keep their original policy.
    if active(&t,bot,kind,installation,account)?==Some(false) {return Err(denied());}
    Ok(())
}

/// The provider reads the remote scope without holding a database lock. At the
/// write boundary the configured watch must still exist and allow replies.
pub(crate) fn send_guard(h:&Host,bot:&str,p:&dyn waing_bots_transport::Provider)->impl Fn()->bool + use<> {
    let h=h.clone();
    let bot=bot.to_owned();
    let kind=p.origin();
    let installation=p.installation().to_owned();
    let account=p.account().to_owned();
    move || {
        let Ok(t)=h.connection() else {return false;};
        crate::store::require_dispatch(&t,&bot).is_ok()
            && matches!(active(&t,&bot,kind,&installation,&account),Ok(Some(true)))
    }
}

pub(super) fn handle(h:&Host,panel:&Value)->Result<Value>{
    let bot=panel["bot"].as_str().ok_or_else(invalid)?;
    let kind=panel["panel"].as_str().ok_or_else(invalid)?;
    let github=kind=="github";
    let q=&panel["request"];
    let action=q["action"].as_str().ok_or_else(invalid)?;
    let target=if github {"userId"} else {"workspaceId"};
    let fields:&[&str]=match action {
        "state"=>&[],
        "users" if github=>&["query"],
        "members" if !github=>&["workspaceId","query"],
        "setDefaultBot"=>&[target,"defaultBotId","clear"],
        "unlink" if github && q.get("repoId").is_some()=>&["repoId"],
        "unlink"=>&[target],
        _=>return Err(invalid()),
    };
    if q.as_object().ok_or_else(invalid)?.keys().any(|k|k!="action"&&!fields.contains(&k.as_str())) {
        return Err(invalid());
    }
    let clear=match q.get("clear") {
        None=>q.get("defaultBotId").is_some_and(Value::is_null),
        Some(Value::Bool(b)) if q.get("defaultBotId").is_none()=>*b,
        _=>return Err(invalid()),
    };
    let data=h.lifecycle(|t|{
        if action!="unlink"{require_enabled(t,bot)?;}
        schema(t)?;
        if action=="state" {
            let mut stmt=t.prepare("SELECT w.account,w.installation,w.principal,w.target,w.team,w.project,
                d.bot IS NOT NULL FROM tracker_watches w LEFT JOIN tracker_defaults d ON d.kind=w.kind
                AND d.principal=w.principal AND d.bot=w.bot WHERE w.bot=? AND w.kind=? AND active=1
                ORDER BY w.account,w.installation LIMIT 101").map_err(db)?;
            let mut rows=stmt.query_map([bot,kind],|r|Ok(json!({"account":r.get::<_,String>(0)?,
                "installation":r.get::<_,String>(1)?,"principal":r.get::<_,Option<String>>(2)?,
                "target":r.get::<_,String>(3)?,"teamId":r.get::<_,Option<String>>(4)?,
                "projectId":r.get::<_,Option<String>>(5)?,"default":r.get::<_,bool>(6)?}))).map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
            let more=rows.len()>100;
            rows.truncate(100);
            return Ok(json!({"watches":rows,"more":more}));
        }
        if matches!(action,"users"|"members"){
            let workspace=if github {None} else {Some(token(&q["workspaceId"])?)};
            let query=q.get("query").map_or(Some(""),Value::as_str).filter(|s|s.len()<=128).ok_or_else(invalid)?;
            let mut stmt=t.prepare("SELECT DISTINCT actor FROM tracker_principals JOIN tracker_watches
                USING(bot,kind,account,installation) WHERE bot=?1 AND kind=?2 AND active=1
                AND (?3 IS NULL OR account=?3) AND instr(lower(actor),lower(?4))>0 ORDER BY actor LIMIT 100").map_err(db)?;
            let actors=stmt.query_map(params![bot,kind,workspace,query],|r|r.get::<_,String>(0)).map_err(db)?
                .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
            return Ok(json!({"actors":actors}));
        }
        if let Some(repo)=q.get("repoId") {
            // Only legacy watches lack a linked user. A numeric repository
            // identity and the same numeric user identity are independent.
            let account=numeric(repo)?;
            let changed=t.execute("UPDATE tracker_watches SET active=0 WHERE bot=? AND kind='github'
                AND account=? AND installation='long-poll' AND principal IS NULL AND active=1",
                params![bot,account]).map_err(db)?;
            if changed!=1 {return Err(denied());}
            t.execute("DELETE FROM tracker_principals WHERE bot=? AND kind='github'
                AND account=? AND installation='long-poll'",params![bot,account]).map_err(db)?;
            return Ok(json!({"ok":true,"scope":"local"}));
        }
        let principal=if github {numeric(&q[target])?} else {token(&q[target])?.to_owned()};
        let known:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM tracker_watches WHERE bot=? AND kind=?
            AND principal=? AND active=1)",params![bot,kind,principal],|r|r.get(0)).map_err(db)?;
        if !known {return Err(denied());}
        if action=="unlink" || clear {
            t.execute("DELETE FROM tracker_defaults WHERE kind=? AND principal=? AND bot=?",
                params![kind,principal,bot]).map_err(db)?;
            if action=="unlink" {
                t.execute("DELETE FROM tracker_principals AS a WHERE a.bot=?1 AND a.kind=?2 AND EXISTS(
                    SELECT 1 FROM tracker_watches w WHERE w.bot=a.bot AND w.kind=a.kind
                    AND w.account=a.account AND w.installation=a.installation AND w.principal=?3)",
                    params![bot,kind,principal]).map_err(db)?;
                t.execute("UPDATE tracker_watches SET active=0 WHERE bot=? AND kind=? AND principal=?",
                    params![bot,kind,principal]).map_err(db)?;
            }
        } else {
            if q.get("defaultBotId").is_some_and(|v|v!=bot) {return Err(denied());}
            t.execute("INSERT OR REPLACE INTO tracker_defaults VALUES(?,?,?)",
                params![kind,principal,bot]).map_err(db)?;
        }
        Ok(json!({"ok":true,"scope":"local"}))
    })?;
    Ok(json!({"panel":kind,"data":data}))
}
