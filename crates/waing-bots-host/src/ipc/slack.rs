//! Direct Socket Mode. The private host config supplies installation facts.
//! These owner actions never accept a grant, token, user identity or posting key.
use crate::{Host,Result,fault,groups::{db,secret_like},store::require_enabled};
use rusqlite::{Connection,OptionalExtension,params};
use serde_json::{Value,json};

pub(crate) mod mirror;

fn denied()->waing_bots_wire::Fault { fault("access_denied") }
fn invalid()->waing_bots_wire::Fault { fault("invalid_request") }
fn public_id(s:&str,prefix:&str)->bool {
    (2..=64).contains(&s.len()) && prefix.as_bytes().contains(&s.as_bytes()[0])
        && s.bytes().all(|c|c.is_ascii_digit()||c.is_ascii_uppercase())
}
fn field<'a>(q:&'a Value,key:&str,prefix:&str)->Result<&'a str> {
    q[key].as_str().filter(|s|public_id(s,prefix)).ok_or_else(invalid)
}
fn schema(t:&Connection)->Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS slack_installations(
        bot TEXT NOT NULL, team TEXT NOT NULL, app TEXT NOT NULL, account TEXT NOT NULL,
        active INTEGER NOT NULL, PRIMARY KEY(team,app), UNIQUE(bot,team), UNIQUE(team,account));
        CREATE TABLE IF NOT EXISTS slack_actors(
        bot TEXT NOT NULL,team TEXT NOT NULL,app TEXT NOT NULL,actor TEXT NOT NULL,person TEXT NOT NULL,
        PRIMARY KEY(team,app,actor));
        CREATE TABLE IF NOT EXISTS slack_muted(
        bot TEXT NOT NULL,team TEXT NOT NULL,app TEXT NOT NULL,thread TEXT NOT NULL,
        PRIMARY KEY(bot,team,app,thread));").map_err(db)?;
    mirror::schema(t)
}

pub(crate) fn configure(host:&Host,bot:&str,p:&Value,people:&[(String,String)])->Result<()> {
    let team=field(p,"team_id","T")?;
    let app=field(p,"app_id","A")?;
    let account=field(p,"bot_id","UW")?;
    if people.is_empty() || people.iter().any(|(actor,person)| !public_id(actor,"UW")
        || actor==account || person.trim().is_empty() || person.len()>256 || secret_like(person)) {
        return Err(invalid());
    }
    host.lifecycle(|t|{
        require_enabled(t,bot)?;
        schema(t)?;
        t.execute("INSERT OR IGNORE INTO slack_installations VALUES(?,?,?,?,1)",
            params![bot,team,app,account]).map_err(db)?;
        active(t,bot,team,app,account)?;
        t.execute("DELETE FROM slack_actors WHERE bot=? AND team=? AND app=?",[bot,team,app]).map_err(db)?;
        for (actor,person) in people {
            t.execute("INSERT INTO slack_actors VALUES(?,?,?,?,?)",
                params![bot,team,app,actor,person]).map_err(db)?;
        }
        crate::provider_host::slack_actions::prune(t,bot,team)?;
        mirror::prune(t,bot,team)
    })
}

fn active(t:&Connection,bot:&str,team:&str,app:&str,account:&str)->Result<()> {
    let ok:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM slack_installations
        WHERE bot=? AND team=? AND app=? AND account=? AND active=1)",
        [bot,team,app,account],|r|r.get(0)).map_err(db)?;
    ok.then_some(()).ok_or_else(denied)
}
pub(crate) fn require(host:&Host,bot:&str,app:&str,account:&str)->Result<()> {
    let (team,user)=account.split_once(':').ok_or_else(denied)?;
    host.lifecycle(|t|{
        require_enabled(t,bot)?;
        active(t,bot,team,app,user)
    })
}
fn destination(thread:&str)->Result<(&str,&str)> {
    let mut fields=thread.split(':');
    let (Some(team),Some(channel),Some(root),Some(account),None)=
        (fields.next(),fields.next(),fields.next(),fields.next(),fields.next()) else {return Err(invalid());};
    let timestamp=root.split_once('.').is_some_and(|(s,u)|(1..=12).contains(&s.len()) && u.len()==6
        && s.bytes().chain(u.bytes()).all(|b|b.is_ascii_digit()));
    if !public_id(team,"T") || !public_id(channel,"CDG") || !public_id(account,"UW")
        || !(timestamp || channel.starts_with('D') && root==channel) {return Err(invalid());}
    Ok((team,account))
}
pub(crate) fn muted(host:&Host,bot:&str,app:&str,thread:&str)->Result<bool> {
    let (team,user)=destination(thread)?;
    host.lifecycle(|t|muted_in(t,bot,team,app,user,thread))
}
fn muted_in(t:&Connection,bot:&str,team:&str,app:&str,user:&str,thread:&str)->Result<bool>{
    active(t,bot,team,app,user)?;
    t.query_row("SELECT EXISTS(SELECT 1 FROM slack_muted WHERE bot=? AND team=? AND app=? AND thread=?)",
        [bot,team,app,thread],|r|r.get(0)).map_err(db)
}
pub(crate) fn current_mute(t:&Connection,e:&crate::ingress::Event)->Result<bool>{
    let (team,user)=destination(e.thread)?;
    if e.account!=format!("{team}:{user}") {return Err(denied());}
    muted_in(t,&e.actor.bot,team,e.installation,user,e.thread)
}

pub(crate) fn unmute(t:&Connection,e:&crate::ingress::Event)->Result<()> {
    let (team,account)=destination(e.thread)?;
    active(t,&e.actor.bot,team,e.installation,account)?;
    t.execute("DELETE FROM slack_muted WHERE bot=? AND team=? AND app=? AND thread=?",
        [e.actor.bot.as_str(),team,e.installation,e.thread]).map_err(db)?;
    Ok(())
}

pub(super) fn handle(host:&Host,panel:&Value)->Result<Value> {
    let bot=panel["bot"].as_str().ok_or_else(invalid)?;
    let q=&panel["request"];
    let action=q["action"].as_str().ok_or_else(invalid)?;
    if action=="summary" && q.as_object().is_some_and(|m|m.len()==1){
        let count:i64=host.lifecycle(|t|{
            require_enabled(t,bot)?;
            schema(t)?;
            t.query_row("SELECT count(*) FROM slack_installations WHERE bot=? AND active=1",
                [bot],|r|r.get(0)).map_err(db)
        })?;
        return Ok(json!({"panel":"slack","data":{"installations":count}}));
    }
    let fields:&[&str]=match action {
        "state" | "forgetGrant" => &[],
        "members"=>&["query"],
        "files"=>&["appId","eventId"],
        "mirror.set"=>&["sessionId","on"],
        "mirror.status"=>&["sessionId"],
        "mirror.post"=>&["sessionId","itemId","operation"],
        "remove"=>&["appId"],
        "mute"=>&["thread","muted"],
        "saveGrant"|"setUpApp"|"setUpAppForAccount"|"handOff"|"adoptApp"|"setPostAs" => {
            return Err(fault("managed_account_required"));
        }
        _=>return Err(invalid()),
    };
    if q.as_object().ok_or_else(invalid)?.keys().any(|k| k!="action" && k!="teamId"
        && !fields.contains(&k.as_str())) {return Err(invalid());}
    let team=field(q,"teamId","T")?;
    if action=="files" || action.starts_with("mirror.") {
        let data=if action=="files" {
            crate::provider_host::slack_actions::files(host,bot,q)?
        } else {
            // Socket Mode has no managed service to post under the owner's identity.
            mirror::control(host,bot,q,None)?
        };
        return Ok(json!({"panel":"slack","data":data}));
    }
    let data=host.lifecycle(|t|{
        if !matches!(action,"remove"|"forgetGrant") { require_enabled(t,bot)?; }
        schema(t)?;
        let installation:Option<(String,String,bool)>=t.query_row(
            "SELECT app,account,active FROM slack_installations WHERE bot=? AND team=?",
            [bot,team],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?;
        let Some((app,account,enabled))=installation else {
            if action=="state" {return Ok(json!({"teamId":team,"connected":false}));}
            return Err(denied());
        };
        match action {
            "state"=>Ok(json!({"teamId":team,"appId":app,"botUserId":account,"connected":false,"configured":enabled,
                "pendingAtSlack":crate::provider_host::slack_actions::scheduled::outstanding(t,bot,team,&app)?,
                "mode":"direct","postAs":"bot","sessions":mirror::sessions(t,bot,team)?,
                "eventIds":crate::provider_host::slack_actions::recent(t,bot,team,&app)?})),
            "members" if enabled=>{
                let query=q.get("query").map_or(Some(""),Value::as_str).filter(|s|s.len()<=64)
                    .ok_or_else(invalid)?;
                let mut stmt=t.prepare("SELECT actor FROM slack_actors WHERE bot=? AND team=? AND app=?
                    AND instr(actor,upper(?))>0 ORDER BY actor LIMIT 100").map_err(db)?;
                let actors=stmt.query_map(params![bot,team,app,query],|r|r.get::<_,String>(0))
                    .map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
                Ok(json!({"teamId":team,"members":actors}))
            }
            "remove"|"forgetGrant"=>{
                if action=="remove" && q["appId"]!=app {return Err(denied());}
                t.execute("UPDATE slack_installations SET active=0 WHERE bot=? AND team=?",[bot,team]).map_err(db)?;
                t.execute("DELETE FROM slack_actors WHERE bot=? AND team=?",[bot,team]).map_err(db)?;
                t.execute("DELETE FROM slack_muted WHERE bot=? AND team=?",[bot,team]).map_err(db)?;
                crate::provider_host::slack_actions::prune(t,bot,team)?;
                mirror::prune(t,bot,team)?;
                Ok(json!({"teamId":team,"connected":false,"scope":"local",
                    "pendingAtSlack":crate::provider_host::slack_actions::scheduled::outstanding(t,bot,team,&app)?}))
            }
            "mute" if enabled=>{
                let thread=q["thread"].as_str().ok_or_else(invalid)?;
                let muted=q["muted"].as_bool().ok_or_else(invalid)?;
                if destination(thread)?!=(team,account.as_str()) {return Err(denied());}
                let sql=if muted {"INSERT OR IGNORE INTO slack_muted VALUES(?,?,?,?)"}
                    else {"DELETE FROM slack_muted WHERE bot=? AND team=? AND app=? AND thread=?"};
                t.execute(sql,params![bot,team,app,thread]).map_err(db)?;
                Ok(json!({"teamId":team,"muted":muted}))
            }
            _=>Err(denied()),
        }
    })?;
    Ok(json!({"panel":"slack","data":data}))
}
