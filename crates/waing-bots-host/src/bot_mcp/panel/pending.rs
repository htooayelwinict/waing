//! Opaque references to work offered or started by a trusted host adapter.
//! These live on the same connection as the underlying attempts and waiters.
use super::*;

fn handles(t:&Connection)->Result<()> {
    t.execute_batch("CREATE TEMP TABLE IF NOT EXISTS mcp_owner_handles(
        token TEXT PRIMARY KEY,kind TEXT NOT NULL,bot TEXT NOT NULL,session TEXT NOT NULL,
        stamp TEXT NOT NULL,slot INTEGER NOT NULL,anchor INTEGER NOT NULL,expiry INTEGER NOT NULL,
        UNIQUE(kind,slot));
        DELETE FROM mcp_owner_handles WHERE expiry<=unixepoch();
        CREATE TEMP TABLE IF NOT EXISTS mcp_sign_in_offers(
        id INTEGER PRIMARY KEY AUTOINCREMENT,stamp TEXT NOT NULL,server INTEGER NOT NULL,
        flow INTEGER UNIQUE,expiry INTEGER NOT NULL,UNIQUE(stamp,server));
        DELETE FROM mcp_sign_in_offers WHERE expiry<=unixepoch() OR (flow IS NOT NULL
            AND NOT EXISTS(SELECT 1 FROM mcp_flows f WHERE f.id=flow AND f.state='starting'));").map_err(db)
}

fn register(t:&Connection,launch:&Launch,kind:&str,slot:i64,anchor:i64,expiry:i64)->Result<String>{
    handles(t)?;
    let stamp=fingerprint(launch);
    t.execute("INSERT OR IGNORE INTO mcp_owner_handles
        VALUES(lower(hex(randomblob(16))),?,?,?,?,?,?,?)",
        params![kind,launch.scope.bot,launch.scope.session,stamp,slot,anchor,expiry]).map_err(db)?;
    t.query_row("SELECT token FROM mcp_owner_handles WHERE kind=? AND slot=? AND stamp=? AND expiry>unixepoch()",
        params![kind,slot,stamp],|r|r.get(0)).optional().map_err(db)?.ok_or_else(denied)
}

fn lookup(t:&Connection,scope:&Scope,kind:&str,key:&Value)->Result<(i64,i64,String)> {
    let token=key.as_str().filter(|v|v.len()==32).ok_or_else(bad)?;
    handles(t)?;
    t.query_row("SELECT slot,anchor,stamp FROM mcp_owner_handles
        WHERE token=? AND kind=? AND bot=? AND session=? AND expiry>unixepoch()",
        params![token,kind,scope.bot,scope.session],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?)))
        .optional().map_err(db)?.ok_or_else(denied)
}

fn remote_names(launch:&Launch)->HashSet<String> {
    launch.servers().iter().filter(|e|e.transport==Transport::Http)
        .map(|e|e.name.clone()).collect()
}

/// A trusted host adapter with an owned OAuth registration can accept a
/// single start for this exact launch. No provider data crosses the panel.
pub struct SignInOffer<'a> {
    host:&'a Host,
    scope:&'a Scope,
    id:i64,
}

impl<'a> BotMcp<'a> {
    /// Register only while a provider can actually handle this sign-in.
    /// Nothing in the catalog or CLI automatically opts a server in.
    pub fn offer_sign_in(&self,launch:&Launch,e:&Entry)->Result<SignInOffer<'a>> {
        self.writable()?;
        if e.transport!=Transport::Http || !launch.servers().contains(e) {return Err(denied());}
        let Endpoint::Http(url)=self.connect(launch,&e.name)? else {return Err(denied());};
        let target=authority(&url)?;
        if !url.starts_with("https://") || !domain(target)
            || target.eq_ignore_ascii_case("mcp.context7.com")
            || target.eq_ignore_ascii_case("backend.composio.dev") {return Err(denied());}
        let id=self.tx(|t|{
            if self.snapshot(t,&launch.agent)?!=*launch {return Err(denied());}
            handles(t)?;
            t.query_row("INSERT INTO mcp_sign_in_offers(stamp,server,expiry)
                VALUES(?,?,unixepoch()+600) ON CONFLICT(stamp,server) DO NOTHING RETURNING id",
                params![fingerprint(launch),e.id],|r|r.get(0)).optional().map_err(db)?
                .ok_or_else(||fault("session_busy"))
        })?;
        Ok(SignInOffer{host:self.host,scope:self.scope,id})
    }
}

impl SignInOffer<'_> {
    /// None means the owner has not requested sign-in. Only the holder can
    /// take the provider-side attempt. The adapter still owns ready/finish.
    pub fn claim(&self)->Result<Option<Attempt>> {
        let m=BotMcp{host:self.host,scope:self.scope,read_only:false};
        m.tx(|t|{
            let (stamp,server,flow):(String,i64,Option<i64>)=t.query_row(
                "SELECT stamp,server,flow FROM mcp_sign_in_offers WHERE id=? AND expiry>unixepoch()",
                [self.id],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)?.ok_or_else(denied)?;
            if fingerprint(&m.snapshot(t,&m.chat_agent(t)?)?)!=stamp {return Err(denied());}
            let Some(id)=flow else {return Ok(None);};
            let attempt=Attempt{instance:self.host.instance.clone(),scope:self.scope.clone(),id};
            if m.attempt(t,&attempt)?!=(SignIn::Starting,server) {return Err(denied());}
            t.execute("DELETE FROM mcp_sign_in_offers WHERE id=?",[self.id]).map_err(db)?;
            Ok(Some(attempt))
        })
    }
}

impl Drop for SignInOffer<'_> {
    fn drop(&mut self) {
        // Retiring a chat may already make normal scope reads impossible.
        // Withdraw only this offer and fail an unclaimed request atomically.
        let Ok(mut connection)=self.host.connection() else {return;};
        let Ok(t)=connection.transaction() else {return;};
        if t.execute("UPDATE mcp_flows SET state='failed' WHERE state='starting'
            AND id=(SELECT flow FROM mcp_sign_in_offers WHERE id=?)",[self.id]).is_ok()
            && t.execute("DELETE FROM mcp_sign_in_offers WHERE id=?",[self.id]).is_ok() {
            let _=t.commit();
        }
    }
}

pub(super) fn start(m:&BotMcp<'_>,agent:&str,catalog:Catalog,q:&Value)->Result<Value> {
    m.writable()?;
    m.tx(|t|{
        let launch=m.snapshot(t,agent)?;
        let e=entry(launch.servers(),q).map_err(|_|fault("connector_unavailable"))?;
        if e.catalog!=catalog {return Err(denied());}
        handles(t)?;
        let slot:i64=t.query_row("SELECT id FROM mcp_sign_in_offers
            WHERE stamp=? AND server=? AND flow IS NULL AND expiry>unixepoch()",
            params![fingerprint(&launch),e.id],|r|r.get(0)).optional().map_err(db)?
            .ok_or_else(||fault("connector_unavailable"))?;
        let a=m.begin_sign_in(t,e,&launch)?;
        let expiry=t.query_row("UPDATE mcp_sign_in_offers SET flow=?1,
            expiry=(SELECT expiry FROM mcp_flows WHERE id=?1)
            WHERE id=?2 AND flow IS NULL AND expiry>unixepoch() RETURNING expiry",
            params![a.id,slot],|r|r.get(0)).optional().map_err(db)?.ok_or_else(denied)?;
        let token=register(t,&launch,"signIn",a.id,e.id,expiry)?;
        Ok(json!({"attempt":token,"state":"starting"}))
    })
}

impl BotMcp<'_> {
    /// Publish only an ongoing provider attempt for the current owner chat.
    pub fn owner_sign_in_handle(&self,a:&Attempt)->Result<String> {
        self.writable()?;
        self.tx(|t|{
            let (state,server)=self.attempt(t,a)?;
            let launch=self.snapshot(t,&self.chat_agent(t)?)?;
            if !matches!(state,SignIn::Starting|SignIn::Waiting)
                || !launch.servers().iter().any(|e|e.id==server && e.transport==Transport::Http) {
                return Err(denied());
            }
            let expiry=t.query_row("SELECT expiry FROM mcp_flows WHERE id=?",[a.id],|r|r.get(0)).map_err(db)?;
            register(t,&launch,"signIn",a.id,server,expiry)
        })
    }

    /// Publish one waiter. Cancelling it leaves other waiters intact.
    pub fn owner_problem_handle(&self,check:&Check)->Result<String> {
        self.writable()?;
        self.check_owner(check)?;
        self.tx(|t|{
            if self.snapshot(t,&check.launch.agent)?!=check.launch
                || check.allowed!=remote_names(&check.launch) {return Err(denied());}
            let expiry=t.query_row("SELECT expiry FROM mcp_waiters WHERE id=? AND run=?
                AND result IS NULL AND expiry>unixepoch()",params![check.id,check.run],|r|r.get(0))
                .optional().map_err(db)?.ok_or_else(denied)?;
            register(t,&check.launch,"problems",check.id,check.run,expiry)
        })
    }
}

pub(super) fn sign_in(m:&BotMcp<'_>,agent:&str,action:&str,key:&Value,catalog:Option<Catalog>)->Result<Value>{
    m.writable()?;
    m.tx(|t|{
        let (id,server,stamp)=lookup(t,m.scope,"signIn",key)?;
        let a=Attempt{instance:m.host.instance.clone(),scope:m.scope.clone(),id};
        let (mut state,actual)=m.attempt(t,&a)?;
        if actual!=server {return Err(denied());}
        let mut launch=m.snapshot(t,agent)?;
        let target=launch.servers.iter_mut().find(|e|e.id==server && e.transport==Transport::Http)
            .ok_or_else(denied)?;
        if catalog.is_some_and(|expected|target.catalog!=expected) {return Err(denied());}
        // Trusted completion advances just the signed-in server by one.
        // Compare with the original snapshot including all other generations.
        if state==SignIn::Done {
            target.generation=target.generation.checked_sub(1).ok_or_else(denied)?;
        }
        if fingerprint(&launch)!=stamp {return Err(denied());}
        if matches!(action,"signIn.finish"|"finishSignIn") && state!=SignIn::Done {
            return Err(fault("connector_unavailable"));
        }
        if action=="signIn.cancel" && matches!(state,SignIn::Starting|SignIn::Waiting) {
            t.execute("UPDATE mcp_flows SET state='failed' WHERE id=? AND state IN ('starting','waiting')",
                [id]).map_err(db)?;
            state=SignIn::Failed;
        }
        let label=match state {
            SignIn::Starting=>"starting",SignIn::Waiting=>"waiting",
            SignIn::Done=>"done",SignIn::Failed=>"failed",
        };
        Ok(json!({"state":label}))
    })
}

pub(super) fn problems(m:&BotMcp<'_>,agent:&str,action:&str,key:&Value)->Result<Value>{
    m.writable()?;
    m.tx(|t|{
        let (id,run,stamp)=lookup(t,m.scope,"problems",key)?;
        let launch=m.snapshot(t,agent)?;
        if fingerprint(&launch)!=stamp {return Err(denied());}
        let raw:Option<String>=t.query_row("SELECT result FROM mcp_waiters
            WHERE id=? AND run=? AND expiry>unixepoch()",params![id,run],|r|r.get(0))
            .optional().map_err(db)?.ok_or_else(||fault("check_ended"))?;
        if action=="cancelProblems" {
            let removed=t.execute("DELETE FROM mcp_waiters WHERE id=? AND result IS NULL",[id]).map_err(db)?;
            let last=removed==1 && !t.prepare("SELECT 1 FROM mcp_waiters WHERE run=?")
                .and_then(|mut q|q.exists([run])).map_err(db)?;
            return Ok(json!({"stopRequested":last}));
        }
        let failed:Vec<String>=raw.as_deref().map(serde_json::from_str)
            .transpose().map_err(|_|bad())?.unwrap_or_default();
        let allowed=remote_names(&launch);
        if failed.iter().any(|n|!allowed.contains(n)) {return Err(denied());}
        Ok(json!({"source":"remote","pending":raw.is_none(),"problems":failed}))
    })
}
