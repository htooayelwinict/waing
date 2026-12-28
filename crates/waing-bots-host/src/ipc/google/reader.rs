//! Session-bound service calls. SQLite transactions never span network I/O.
use super::*;
use waing_bots_transport::google::workspace::{WorkspaceSession,Failure};
use std::sync::{Arc,Mutex};
use waing_connectors::google::{self, Error};
mod download;

pub(crate) fn chunk(host:&Host,bot:&str,r:&Value)->Result<Value> { download::chunk(host,bot,r) }

impl Host {
    /// Only a trusted OAuth completion handler can supply the access token and
    /// its granted scopes. A restart still needs a new authenticated session.
    pub fn attach_google_workspace(&self, address: &str, granted: &[String], token: &str) -> Result<()> {
        let address = email(address)?;
        let client = Arc::new(WorkspaceSession::open(&address,token).map_err(|_| held())?);
        let generation = self.install_google_grant(&address,granted)?;
        let mut sessions = self.google_sessions.lock().map_err(|_| storage())?;
        if sessions.get(&address).is_none_or(|(g,_)| *g < generation) {
            sessions.insert(address,(generation,client));
        }
        Ok(())
    }
}

struct Bound<'a> {
    host: &'a Host,
    bot: &'a str,
    email: &'a str,
    op: &'a str,
    pin: (i64,i64),
    service: &'static str,
    write: bool,
    started: Mutex<bool>,
    client: Arc<WorkspaceSession>,
}

impl Bound<'_> {
    fn authorize(&self, t: &Transaction<'_>, service: &str) -> Result<()> {
        if bind(t,self.bot,self.email,self.service)? != self.pin { return Err(stale()); }
        if service!=self.service && ( !matches!((self.service,service),
            ("docs","drive") | ("drive","docs") | ("drive","sheets") | ("sheets","drive"))
            || bind(t,self.bot,self.email,service)? != self.pin ) {
            return Err(fault("google_permission_required"));
        }
        Ok(())
    }

    // A refresh may replace the client without changing the durable grant.
    // Never acquire the session map inside a SQLite transaction.
    fn current_client(&self) -> Result<()> {
        let sessions = self.host.google_sessions.lock().map_err(|_| storage())?;
        if sessions.get(self.email).is_some_and(|(generation, client)|
            *generation == self.pin.0 && Arc::ptr_eq(client, &self.client)) {
            Ok(())
        } else { Err(stale()) }
    }

    fn call<T>(&self, service: &str, mutation: bool,
        send: impl FnOnce(&WorkspaceSession) -> std::result::Result<T,Failure>) -> google::Result<T> {
        self.current_client().map_err(|_| Error::Denied)?;
        if mutation && !self.write { return Err(Error::Denied); }
        {
            let mut started = self.started.lock().map_err(|_| Error::Denied)?;
            self.host.lifecycle(|t| {
                self.authorize(t,service)?;
                if mutation && !*started {
                    let n = t.execute("INSERT OR IGNORE INTO google_mutations VALUES(?,?,'pending')",
                        [self.bot,self.op]).map_err(db)?;
                    if n!=1 { return Err(fault("operation_conflict")); }
                }
                Ok(())
            }).map_err(|_| Error::Denied)?;
            *started |= mutation;
        }
        let slot = self.host.dispatch.reserve(&format!("google:{}:{}", self.bot, self.op))
            .map_err(|_| Error::Denied)?;
        if !slot.current() { return Err(Error::Denied); }
        let result = send(&self.client);
        self.current_client().map_err(|_| Error::Denied)?;
        self.host.lifecycle(|t| self.authorize(t,service)).map_err(|_| Error::Denied)?;
        result.map_err(|e| match e {
            Failure::Missing => Error::Missing,
            Failure::Denied => Error::Denied,
            Failure::Unavailable => Error::Unavailable,
            Failure::TooLarge => Error::TooLarge,
        })
    }
}

impl google::Workspace for Bound<'_> {
    fn request(&self, service:&'static str, method:&'static str, path:&str, body:Option<&Value>) -> google::Result<Value> {
        let read = method=="GET" || (service=="calendar" && method=="POST" && path=="/calendar/v3/freeBusy");
        self.call(service,!read,|api| api.request(service,method,path,body,None))
    }
    fn download(&self,service:&'static str,path:&str) -> google::Result<Vec<u8>> {
        self.call(service,false,|api| api.download(service,path,None))
    }
    fn drive_resource(&self,path:&str,key:&str) -> google::Result<Value> {
        self.call("drive",false,|api| api.request("drive","GET",path,None,Some(key)))
    }
    fn drive_download(&self,path:&str,key:&str) -> google::Result<Vec<u8>> {
        self.call("drive",false,|api| api.download("drive",path,Some(key)))
    }
    fn zone_offset_ms(&self,zone:&str,instant_ms:i64) -> google::Result<i64> {
        crate::schedules::zone_offset_ms(zone,instant_ms).ok_or(Error::Invalid)
    }
    fn upload(&self,path:&str,metadata:&Value,bytes:&[u8],mime:&str) -> google::Result<Value> {
        let mut random = [0u8;16];
        getrandom::fill(&mut random).map_err(|_| Error::Unavailable)?;
        let boundary = format!("{:032x}",u128::from_be_bytes(random));
        self.call("drive",true,|api| api.upload(path,metadata,bytes,mime,&boundary))
    }
}

pub(super) fn dispatch(host: &Host, bot: &str, action: &str, r: &Value, mut data: Value) -> Result<Value> {
    if action=="google.status" && r["check"] == true {
        let selected = data["defaultAccount"].as_str().ok_or_else(missing)?;
        let revision = data["revision"].as_i64().ok_or_else(stale)?;
        let readiness = host.google_readiness(bot,selected,revision)?;
        // Do not combine a previous default with freshly switched settings.
        host.lifecycle(|t| {
            require_enabled(t,bot)?;
            if status(t,bot)? != data { return Err(stale()); }
            Ok(())
        })?;
        data["readiness"] = readiness;
        return Ok(data);
    }
    if action=="google.disconnect" {
        let address = account(&data["disconnected"])?;
        let current = host.lifecycle(|t| t.query_row("SELECT generation FROM google_accounts WHERE email=?",
            [&address], |row| row.get::<_,i64>(0)).map_err(db))?;
        retire(host,&address,current-1)?;
        return Ok(data);
    }
    let Some(spec) = services::describe(action) else { return Ok(data); };
    let address = account(&data["account"])?;
    let Some((generation,client)) = host.google_sessions.lock().map_err(|_| storage())?.get(&address).cloned()
        else { return Ok(data); };
    let op = identifier(&r["operationId"])?;
    let pin = host.lifecycle(|t| {
        let state: Option<String> = t.query_row("SELECT state FROM google_mutations WHERE bot=? AND operation=?",
            [bot,op],|row| row.get(0)).optional().map_err(db)?;
        if let Some(state) = state {
            return Err(fault(if state=="done" { "operation_conflict" } else { "google_outcome_unknown" }));
        }
        t.query_row("SELECT generation,revision FROM google_requests WHERE bot=? AND operation=? AND email=?",
            [bot,op,&address], |row| Ok((row.get::<_,i64>(0)?,row.get::<_,i64>(1)?))).map_err(db)
    })?;
    if pin.0 != generation { return Err(stale()); }
    let api = Bound { host,bot,email:&address,pin,client,op,service:spec.service,write:spec.write,
        started:Mutex::new(false) };
    // Upserts read before writing. Exclude competing owner writes across
    // all aliases of a sheet, without holding the database during I/O.
    let _sheet_writer = if spec.write && spec.service == "sheets" {
        Some(host.google_sheet_writer.try_lock().map_err(|_| fault("host_busy"))?)
    } else { None };
    let reply = google::run(&api,&address,action,&r["params"]);
    api.current_client()?;
    let started = *api.started.lock().map_err(|_| storage())?;
    host.lifecycle(|t| {
        api.authorize(t,spec.service)?;
        if started && reply.is_ok() {
            t.execute("UPDATE google_mutations SET state='done' WHERE bot=? AND operation=?",
                [bot,op]).map_err(db)?;
        }
        Ok(())
    })?;
    let result = reply.map_err(|e| if started { fault("google_outcome_unknown") } else { match e {
        Error::Invalid => invalid(),
        Error::Denied => fault("google_permission_required"),
        Error::TooLarge => fault("response_too_large"),
        Error::Missing => fault("google_not_found"),
        _ => fault("google_unavailable"),
    }})?;
    let result = if matches!(action,"google.gmail.attachment"|"google.drive.download")
        && result.to_string().len() > waing_bots_wire::MAX_BODY-4096 {
        download::hold(host,bot,&address,pin,op,spec.service,api.client.clone(),result)?
    } else { result };
    data["result"] = result;
    data["state"] = json!("ready");
    if data.to_string().len() > waing_bots_wire::MAX_BODY-4096 { return Err(fault("response_too_large")); }
    Ok(data)
}

pub(super) fn sweep_downloads(host:&Host,now:std::time::Instant) {
    download::expire(host,now);
}

impl Host {
    /// Private, explicit probe for one approved account. Stored scopes alone
    /// never start a connection. The caller supplies the displayed revision.
    pub fn google_readiness(&self, bot: &str, address: &str, revision: i64) -> Result<Value> {
        use google::readiness::{classify, State};
        let address = email(address)?;
        let (generation, client) = self.google_sessions.lock().map_err(|_| storage())?
            .get(&address).cloned().ok_or_else(held)?;
        let current = || {
            let sessions = self.google_sessions.lock().map_err(|_| storage())?;
            if !sessions.get(&address).is_some_and(|(g,c)| *g == generation && Arc::ptr_eq(c,&client)) {
                return Err(stale());
            }
            self.lifecycle(|t| {
                require_enabled(t,bot)?;
                schema(t)?;
                let policy = access(t,bot)?;
                if !policy.enabled || !policy.permits(&address) || policy.revision != revision {
                    return Err(stale());
                }
                let (saved, scopes) = grant(t,&address)?;
                if saved != generation { return Err(stale()); }
                Ok(scopes)
            })
        };
        let mut states = Vec::new();
        for service in services::SERVICES {
            let scopes = current()?;
            let state = if services::ready(service,&scopes) {
                match client.readiness_probe(service) {
                    Ok((status, body)) => classify(service,status,&body),
                    Err(_) => State::Error,
                }
            } else { State::Permission };
            states.push(json!({"service":service,"state":state.label()}));
        }
        current()?;
        Ok(json!({"account":address,"revision":revision,"services":states}))
    }
}

fn retire(host:&Host,address:&str,generation:i64)->Result<()> {
    host.google_sessions.lock().map_err(|_|storage())?.retain(|email,(g,_)|
        email != address || *g > generation);
    host.google_downloads.lock().map_err(|_|storage())?.retain(|_,d|
        d.account != address || d.generation > generation);
    upload::retire(host,address,generation)
}

impl Host {
    /// Called only by the credential owner after explicit revoke consent.
    /// Local access is removed first. The callback must retire exactly this
    /// generation in its private store, never the account's newest token.
    /// A failed remote revocation cannot reactivate a local grant.
    pub fn revoke_google_grant(&self,address:&str,generation:i64,
        revoke:impl FnOnce(&str,i64)->Result<()>) -> Result<()> {
        let address=email(address)?;
        self.lifecycle(|t| {
            schema(t)?;
            disconnect(t,&address,Some(generation))
        })?;
        let cleanup=retire(self,&address,generation);
        revoke(&address,generation)?;
        cleanup
    }
}
