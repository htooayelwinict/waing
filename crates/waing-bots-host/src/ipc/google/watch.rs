//! The managed service owns all volatile grants. A saved rule is inert
//! until its authenticated owner explicitly binds it to a live account.
use super::*;
use crate::ipc::authority::Approvals;
use std::{
    collections::HashMap,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use waing_bots_transport::google::workspace::WorkspaceSession;
use waing_connectors::google::{
    account::{InboxGrant, WATCH},
    client::DesktopClient,
};
use waing_host::google_account::Consumer;

#[cfg(feature = "google-code")]
mod code;
mod login;
mod rules;
mod vault;
mod renewal;
mod status;

fn sign_in() -> waing_bots_wire::Fault {
    fault("needs_sign_in")
}
fn now() -> i64 {
    crate::imports::now_ms() / 1000
}
fn id() -> Result<String> {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| storage())?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

use waing_bots_wire::google_owner::Request;
use waing_host::google_account::AccountManager;

#[derive(Default)]
pub(in crate::ipc) struct Owner(Arc<Mutex<State>>);
#[derive(Default)]
struct State {
    stopped: bool,
    renewal: renewal::Worker,
    setup: Option<(String, Arc<DesktopClient>)>,
    pending: Option<(String, String)>,
    failed: Option<String>,
    sessions: HashMap<String, Session>,
    active: HashMap<String, (String, poll::GoogleWatch)>,
    accounts: AccountManager,
}

struct Session {
    generation: i64,
    rotation: u64,
    attached: Instant,
    expires: Instant,
}

impl Owner {
    pub(in crate::ipc) fn drain(&self) -> Result<()> {
        let mut s = self.0.lock().map_err(|_| storage())?;
        s.stopped = true;
        s.pending = None;
        s.setup = None;
        for (address, session) in &s.sessions {
            let _ = s.accounts.revoke(address, session.generation as u64);
        }
        s.active.clear();
        Ok(())
    }

    pub(in crate::ipc) fn handle(
        &self,
        h: &Host,
        approvals: &Approvals,
        request: Request,
    ) -> Result<Value> {
        let mut s = self.0.lock().map_err(|_| storage())?;
        if s.stopped {
            return Err(fault("host_busy"));
        }
        if !matches!(&request, Request::Status | Request::Activity { .. }
            | Request::Watch { action: waing_bots_wire::google_owner::Action::Status, .. }) {
            s.retire_inactive(h)?;
        }
        match request {
            Request::Setup { file, project } => s.setup(&file, &project),
            Request::Connect { account, setup } => {
                login::begin(&self.0, &mut s, h, &email(&account)?, &setup, false)
            }
            Request::Remember { account, setup } => {
                login::begin(&self.0, &mut s, h, &email(&account)?, &setup, true)
            }
            Request::Disconnect { account } => s.disconnect(h, &email(&account)?),
            Request::Allow { account, bot } => s.allow(h, &email(&account)?, &bot),
            #[cfg(feature = "google-code")]
            Request::Search { account, query } => {
                let account = email(&account)?;
                let generation = s.sessions.get(&account).ok_or_else(sign_in)?.generation;
                let manager = s.accounts.clone();
                drop(s);
                code::search(h, &manager, &account, generation, &query)
            }
            #[cfg(not(feature = "google-code"))]
            Request::Search { .. } => Err(held()),
            Request::Status => s.status(h, approvals),
            Request::Create {
                bot,
                account,
                sender,
                request,
            } => s.create(h, &bot, &email(&account)?, &email(&sender)?, &request),
            Request::Watch { action, watch } => s.control(h, approvals, action, &watch),
            Request::Activity { item } => s.activity(h, approvals, &item),
        }
    }
}

impl State {
    fn signed(&self, t: &rusqlite::Connection, address: &str) -> bool {
        self.sessions.get(address).is_some_and(|session| {
            session.expires > Instant::now()
                && self.accounts.is_current(address, session.generation as u64)
                && t.query_row("SELECT generation FROM google_accounts WHERE email=? AND scopes IS NOT NULL",
                    [address], |r| r.get::<_, i64>(0)).ok() == Some(session.generation)
        })
    }

    fn retire_inactive(&mut self, h: &Host) -> Result<()> {
        if self.active.is_empty() {
            return Ok(());
        }
        let t = h.connection()?;
        let mut active = t.prepare("SELECT 1 FROM inbox_rules WHERE id=? AND owner=? AND state='watching'").map_err(db)?;
        let mut retired = Vec::new();
        for (id, (address, _)) in &self.active {
            let renewable=self.sessions.get(address).is_some_and(|s|
                t.query_row("SELECT 1 FROM inbox_renewal WHERE account=? AND generation=?",
                    params![address,s.generation],|_|Ok(())).is_ok());
            if !(self.signed(&t, address) || renewable) || !active.exists(params![id, h.instance]).map_err(db)? {
                retired.push(id.clone());
            }
        }
        for id in retired {
            self.active.remove(&id);
        }
        Ok(())
    }

    fn setup(&mut self, file: &str, project: &str) -> Result<Value> {
        use std::{
            fs::OpenOptions,
            io::Read,
            os::unix::fs::{MetadataExt, OpenOptionsExt},
        };
        if !std::path::Path::new(file).is_absolute() || self.pending.is_some() {
            return Err(invalid());
        }
        let f = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
            .open(file)
            .map_err(|_| invalid())?;
        let m = f.metadata().map_err(|_| invalid())?;
        if !m.is_file()
            || m.mode() & 0o077 != 0
            || m.nlink() != 1
            || m.uid() != nix::unistd::geteuid().as_raw()
        {
            return Err(invalid());
        }
        let mut bytes = vec![];
        f.take(65537)
            .read_to_end(&mut bytes)
            .map_err(|_| invalid())?;
        let client = DesktopClient::import(&bytes).map_err(|_| invalid())?;
        if client.project() != Some(project) {
            return Err(fault("google_project_mismatch"));
        }
        let setup = id()?;
        self.setup = Some((setup.clone(), Arc::new(client)));
        Ok(
            json!({"setup":setup,"purpose":"inbox-read","scopes":["openid","email","gmail.readonly"]}),
        )
    }

    fn publish(
        &mut self,
        h: &Host,
        grant: InboxGrant,
        client: &str,
        until: Instant,
        epoch: Option<i64>,
        slot: Option<&str>,
    ) -> Result<i64> {
        let address = grant.email();
        if until <= Instant::now() || self.stopped {
            return Err(stale());
        }
        let identity =
            sha256(waing_bots_wire::canonical(&json!([client, grant.subject()])).as_bytes());
        let generation=h.lifecycle(|t|{
            if let Some(e)=epoch && t.query_row("SELECT revision FROM google_epoch WHERE singleton=1",[],|r|r.get::<_,i64>(0)).map_err(db)?!=e{return Err(stale())}
            schema(t)?;
            renewal::tables(t)?;
            t.execute("INSERT OR IGNORE INTO inbox_identity VALUES(?,?)",params![address,identity]).map_err(db)?;
            if !t.prepare("SELECT 1 FROM inbox_identity WHERE account=? AND identity=?")
                .and_then(|mut q|q.exists(params![address,identity])).map_err(db)? {return Err(stale())}
            let generation=install(t,address,grant.scopes())?;
            if let Some(slot)=slot {renewal::remember(t,address,generation,slot)?;}
            Ok(generation)
        })?;
        self.accounts
            .attach(grant.clone(), client, generation as u64, until)
            .map_err(|_| stale())?;
        self.sessions.insert(address.into(), Session { generation, rotation:0, attached: Instant::now(), expires: until });
        self.active.retain(|_, (a, _)| a != address);
        Ok(generation)
    }

    fn allow(&mut self, h: &Host, address: &str, bot: &str) -> Result<Value> {
        let session = self.sessions.get(address).ok_or_else(sign_in)?;
        let generation = session.generation;
        if session.expires <= Instant::now() {
            return Err(sign_in());
        }
        let revision = h.lifecycle(|t| {
            if grant(t, address)?.0 != generation || !askers(t, bot)?.is_empty() {
                return Err(stale());
            }
            let policy = access(t, bot)?;
            if policy.enabled && !policy.permits(address) {
                return Err(fault("operation_conflict"));
            }
            if !policy.enabled {
                set(
                    t,
                    bot,
                    &json!({"on":true,"accounts":[address],"confirmedAskers":[]}),
                )?;
            }
            Ok(access(t, bot)?.revision as u64)
        })?;
        let consumer = Consumer::Bot {
            id: bot.to_owned(),
            revision,
        };
        if self
            .accounts
            .select(address, consumer.clone(), WATCH)
            .is_err()
        {
            self.accounts
                .allow(address, generation as u64, consumer)
                .map_err(|_| sign_in())?;
        }
        Ok(json!({"allowed":true,"purpose":"inbox-read","revision":revision}))
    }

    fn disconnect(&mut self, h: &Host, address: &str) -> Result<Value> {
        if self.pending.as_ref().is_some_and(|(_, a)| a == address) {
            self.pending = None
        }
        let saved=h.lifecycle(|t|{
            schema(t)?;
            if !crate::store::has_table(t,"inbox_renewal")? {return Ok(None)}
            t.query_row("SELECT generation FROM inbox_renewal WHERE account=?",[address],|r|r.get::<_,i64>(0)).optional().map_err(db)
        })?;
        let Some(generation) = saved.or_else(||self.sessions.get(address).map(|s| s.generation)) else {
            return Ok(json!({"connected":false}));
        };
        let mut sessions = h.google_sessions.lock().map_err(|_| storage())?;
        h.lifecycle(|t| disconnect(t, address, Some(generation)))?;
        let _=self.accounts.revoke(address, generation as u64);
        self.active.retain(|_, (a, _)| a != address);
        self.sessions.remove(address);
        sessions.remove(address);
        Ok(json!({"connected":false}))
    }
}

#[cfg(test)]
impl Owner {
    pub(super) fn fixture(&self, h: &Host, address: &str) -> AccountManager {
        use waing_connectors::google::consent::{Flow, action_scopes};
        let mut s = self.0.lock().unwrap();
        let client = s.setup.as_ref().unwrap().1.clone();
        let (mut flow, p) = Flow::start_for_actions(client.id(), 41111, address, &[WATCH]).unwrap();
        let state = p
            .authorize_url
            .split("&state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let callback = format!("{}?code=fixture&state={state}", p.redirect_uri);
        let exchange = flow.callback(&p.flow_id, &callback).unwrap();
        assert!(flow.callback(&p.flow_id, &callback).is_err());
        let scopes = client
            .exchange_once(exchange, |_| action_scopes(&[WATCH]))
            .unwrap();
        let grant = InboxGrant::verify("fixture-subject", address, &scopes).unwrap();
        flow.publish_for_actions(&p.flow_id, Some(address), &scopes, || {
            s.publish(
                h,
                grant,
                client.id(),
                Instant::now() + Duration::from_secs(300),
                None, None,
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        s.accounts.clone()
    }
}
