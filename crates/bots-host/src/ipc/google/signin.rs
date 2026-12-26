//! Private, caller-owned consent. A flow lives in its host process only.
//! Owner panel messages never carry the callback URL, code or access token.
use super::*;
use bots_transport::google::workspace::WorkspaceSession;
use waing_connectors::google::consent::{Flow,Prompt,Exchange,State};
use std::sync::{Arc,Mutex,Condvar};
use std::time::Duration;

pub struct GoogleSignIn {
    host: Host,
    bot: String,
    epoch: i64,
    revision: i64,
    flow: Mutex<Flow>,
    changed: Condvar,
}

fn epoch(t:&Transaction<'_>) -> Result<i64> {
    t.query_row("SELECT revision FROM google_epoch WHERE singleton=1",[],|row| row.get(0)).map_err(db)
}

impl Host {
    /// A trusted caller owns the loopback listener and supplies the registered
    /// client ID. Returning a prompt does not start a browser or authorize a Bot.
    pub fn begin_google_sign_in(&self, bot:&str, client:&str, port:u16, wanted:Option<&str>,
        choices:&[&str]) -> Result<(GoogleSignIn,Prompt)> {
        let address = wanted.map(email).transpose()?;
        let (epoch,revision,prior) = self.lifecycle(|t| {
            schema(t)?;
            let access = access(t,bot)?;
            let prior = if let Some(address)=&address {
                match grant(t,address) {
                    Ok((_,scopes)) => scopes,
                    Err(e) if e.code=="google_account_missing" => Vec::new(),
                    Err(e) => return Err(e),
                }
            } else { Vec::new() };
            Ok((epoch(t)?,access.revision,prior))
        })?;
        let (flow,prompt)=Flow::start(client,port,address.as_deref(),&prior,choices).map_err(|_| invalid())?;
        Ok((GoogleSignIn { host:self.clone(),bot:bot.to_owned(),epoch,revision,
            flow:Mutex::new(flow),changed:Condvar::new() },prompt))
    }
}

impl GoogleSignIn {
    fn current(&self,t:&Transaction<'_>) -> Result<()> {
        if epoch(t)?!=self.epoch || access(t,&self.bot)?.revision!=self.revision { return Err(stale()); }
        Ok(())
    }

    pub fn wait(&self, id:&str, after:u64, timeout:Duration) -> Result<(u64,State)> {
        let mut flow=self.flow.lock().map_err(|_| storage())?;
        let (rev,state)=flow.status(id).map_err(|_| invalid())?;
        if rev<=after && matches!(state,State::Waiting|State::Exchanging) {
            let (next,_)=self.changed.wait_timeout(flow,timeout.min(Duration::from_secs(15)))
                .map_err(|_| storage())?;
            flow=next;
        }
        flow.status(id).map_err(|_| invalid())
    }

    pub fn cancel(&self,id:&str) -> Result<()> {
        self.flow.lock().map_err(|_| storage())?.cancel(id).map_err(|_| invalid())?;
        self.changed.notify_all();
        Ok(())
    }

    pub fn callback(&self,id:&str,address:&str) -> Result<Exchange> {
        self.host.lifecycle(|t| self.current(t))?;
        let exchange=self.flow.lock().map_err(|_| storage())?.callback(id,address);
        self.changed.notify_all();
        exchange.map_err(|_| invalid())
    }

    pub fn fail(&self,id:&str) -> Result<()> {
        let mut flow=self.flow.lock().map_err(|_| storage())?;
        if flow.status(id).map_err(|_| invalid())?.1!=State::Exchanging { return Err(stale()); }
        let _=flow.finish(id,None);
        self.changed.notify_all();
        Ok(())
    }

    /// The trusted OAuth exchanger supplies the actual granted scopes.
    /// Confirm the token's account outside both the flow and SQLite locks.
    pub fn complete(&self,id:&str,address:&str,granted:&[String],token:&str) -> Result<()> {
        let address=email(address)?;
        if self.wait(id,0,Duration::ZERO)?.1!=State::Exchanging { return Err(stale()); }
        self.host.lifecycle(|t| self.current(t))?;
        let client=match WorkspaceSession::open(&address,token) {
            Ok(session)=>Arc::new(session),
            Err(_)=>{ self.fail(id)?; return Err(held()); }
        };
        let mut flow=self.flow.lock().map_err(|_| storage())?;
        let mut sessions=self.host.google_sessions.lock().map_err(|_| storage())?;
        let result=flow.publish(id,Some(&address),|| {
            self.host.lifecycle(|t| {
                self.current(t)?;
                install(t,&address,granted)
            }).map_err(|_| waing_connectors::google::Error::Denied)
        });
        self.changed.notify_all();
        let generation=result.map_err(|_| stale())?;
        sessions.insert(address,(generation,client));
        Ok(())
    }
}

impl Host {
    /// A private credential store can associate its account entry with this
    /// generation. Disconnection invalidates it even after a host restart.
    pub fn google_grant_generation(&self,address:&str) -> Result<i64> {
        let address=email(address)?;
        self.lifecycle(|t| {
            schema(t)?;
            grant(t,&address).map(|(generation,_)| generation)
        })
    }

    /// Restore a verified grant without changing its operation bindings or
    /// cursor namespace. Changes to scopes require fresh consent.
    pub fn resume_google_workspace(&self,address:&str,generation:i64,scopes:&[String],token:&str) -> Result<()> {
        let address=email(address)?;
        let known=services::requested_scopes(&[],&services::CHOICES).ok_or_else(invalid)?;
        let granted=known.into_iter().filter(|s| scopes.contains(s)).collect::<Vec<_>>();
        let current=|t:&Transaction<'_>| {
            schema(t)?;
            let (saved,permissions)=grant(t,&address)?;
            if saved!=generation || permissions!=granted { return Err(stale()); }
            Ok(())
        };
        self.lifecycle(current)?;
        let client=Arc::new(WorkspaceSession::open(&address,token).map_err(|_| held())?);
        let mut sessions=self.google_sessions.lock().map_err(|_| storage())?;
        self.lifecycle(current)?;
        sessions.insert(address,(generation,client));
        Ok(())
    }
}

impl GoogleSignIn {
    /// Opt in to status and cancellation for a single private sign-in.
    /// Give the owner only the flow ID. Retain the returned handle in the
    /// initiating host until the owner has read the terminal state.
    pub fn publish_controls(self, id:&str) -> Result<Arc<Self>> {
        if self.wait(id,0,Duration::ZERO)?.1 != State::Waiting { return Err(stale()); }
        self.host.lifecycle(|t|self.current(t))?;
        let owner=Arc::new(self);
        {
            let mut controls=owner.host.google_controls.lock().map_err(|_|storage())?;
            controls.retain(|_,v|v.strong_count()>0);
            if controls.len()>=32 { return Err(fault("host_busy")); }
            if controls.contains_key(id) { return Err(fault("operation_conflict")); }
            controls.insert(id.to_owned(),Arc::downgrade(&owner));
        }
        Ok(owner)
    }
}

pub(super) fn control(host:&Host,bot:&str,action:&str,r:&Value)->Result<Value> {
    let cancel=action=="google.signIn.cancel";
    only(r,if cancel {"flowId"} else {"flowId afterRevision"})?;
    let id=r["flowId"].as_str().filter(|s|s.len()==43 && s.bytes().all(|b|
        b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-'))).ok_or_else(invalid)?;
    let after=r.get("afterRevision").map(|n|n.as_u64().ok_or_else(invalid)).transpose()?.unwrap_or(0);
    let owner=host.google_controls.lock().map_err(|_|storage())?
        .get(id).and_then(|weak|weak.upgrade()).filter(|flow|flow.bot==bot).ok_or_else(held)?;
    host.lifecycle(|t|require_enabled(t,bot))?;
    if cancel { owner.cancel(id)?; }
    // Never hold the account map or a database transaction while waiting.
    let (revision,state)=owner.wait(id,after,Duration::from_millis(750))?;
    host.lifecycle(|t| {
        require_enabled(t,bot)?;
        if matches!(state,State::Waiting|State::Exchanging) { owner.current(t)?; }
        Ok(())
    })?;
    let label=match state {
        State::Waiting=>"waiting",State::Exchanging=>"exchanging",State::Connected=>"connected",
        State::Expired=>"expired",State::Cancelled=>"cancelled",State::Failed=>"failed",
    };
    Ok(json!({"revision":revision,"state":label}))
}

impl GoogleSignIn {
    /// Accept the private loopback response once. The trusted exchange
    /// supplies the verified address, actual scopes and ephemeral access
    /// token. Never include provider error bodies in an owner response.
    pub fn finish_with(&self,id:&str,callback:&str,
        exchange:impl FnOnce(Exchange)->Result<(String,Vec<String>,String)>)->Result<()> {
        let request=self.callback(id,callback)?;
        let result=(|| {
            self.host.lifecycle(|t|self.current(t))?;
            if self.wait(id,0,Duration::ZERO)?.1!=State::Exchanging {return Err(stale());}
            let (address,granted,token)=exchange(request).map_err(|_|held())?;
            self.complete(id,&address,&granted,&token)
        })();
        if result.is_err() {let _=self.fail(id);}
        result
    }
}
