//! Account events come from an authenticated embedding, never from owner JSON.
//! Bind each subscription to a unique allocation, even on same-account refresh.
use super::{*, invitations::InvitationMail};
use std::sync::{Arc,Mutex};
use crate::pairing::roster::PairedServers;
type Machines = Arc<dyn PairedServers + Send>;

pub(crate) struct Binding {
    machines: Mutex<Option<Machines>>,
    peers: Mutex<std::collections::HashMap<String,Peer>>,
    pub(super) mail: Option<Arc<dyn InvitationMail>>,
}

#[derive(Clone)]
pub struct TeamSession {
    host: Host,
    // Retained callbacks cannot keep a signed-out account transport alive.
    binding: std::sync::Weak<Binding>,
}

impl Host {
    /// Both identifiers come from the profile service. An absent capability
    /// keeps existing shares hidden until this session receives the flag.
    pub fn bind_team_session(&self, profile_owner: &str, signed_in_as: &str,
        enabled: bool, mail: Option<Arc<dyn InvitationMail>>) -> Result<TeamSession> {
        if profile_owner != signed_in_as || profile_owner.trim().is_empty()
            || profile_owner.len() > 128 || profile_owner.chars().any(char::is_control) {
            return Err(fault("denied"));
        }
        let mut slot=self.team_session.lock().map_err(|_|fault("storage_error"))?;
        let binding=Arc::new(Binding { mail, machines: Mutex::default(), peers: Mutex::default() });
        self.set_team_state(true,enabled)?;
        let old=slot.replace(binding.clone());
        drop(slot);
        drop(old);
        Ok(TeamSession { host:self.clone(), binding:Arc::downgrade(&binding) })
    }
}

impl TeamSession {
    /// Inventory can only be attached by the signed-in pairing service.
    pub fn attach_paired_servers(&self, source:Option<Arc<dyn PairedServers + Send>>) -> Result<()> {
        let old=self.current(|_,binding| {
            let mut machines=binding.machines.lock().map_err(|_|fault("storage_error"))?;
            Ok(std::mem::replace(&mut *machines,source))
        })?;
        drop(old);
        Ok(())
    }

    fn current<T>(&self, f:impl FnOnce(&Host,&Binding)->Result<T>) -> Result<T> {
        let slot=self.host.team_session.lock().map_err(|_|fault("storage_error"))?;
        let active=slot.as_ref().filter(|active|std::sync::Weak::ptr_eq(
            &Arc::downgrade(active),&self.binding)).ok_or_else(||fault("stale_revision"))?;
        f(&self.host,active)
    }

    pub fn capability_changed(&self,enabled:bool)->Result<()> {
        self.current(|host,_|host.set_team_state(true,enabled))
    }

    pub fn resolve(&self, bot:&str, share_id:&str, email:&str,
        account:&str, name:Option<&str>)->Result<bool> {
        if account.chars().any(char::is_control) || account.trim().is_empty()
            || name.is_some_and(|v|v.len()>512 || v.chars().any(char::is_control)) {
            return Err(fault("invalid_request"));
        }
        self.current(|host,_|host.share_resolve(bot,share_id,email,account,name))
    }

    pub fn answer(&self, bot:&str, share_id:&str, account:&str,
        accepted:bool, now:i64)->Result<()> {
        self.current(|host,_|host.share_answer(bot,share_id,account,accepted,now))
    }

    pub fn sign_out(&self)->Result<()> {
        let mut slot=self.host.team_session.lock().map_err(|_|fault("storage_error"))?;
        if !slot.as_ref().is_some_and(|active|std::sync::Weak::ptr_eq(&Arc::downgrade(active),&self.binding)) {
            return Err(fault("stale_revision"));
        }
        self.host.set_team_state(false,false)?;
        let retired=slot.take();
        drop(slot);
        drop(retired);
        Ok(())
    }
}

impl Host {
    pub(crate) fn refresh_owner_machines(&self,bot:&str,selected:Option<&str>) -> Result<serde_json::Value> {
        let binding=self.team_session.lock().map_err(|_|fault("storage_error"))?
            .clone().ok_or_else(||fault("pairing_required"))?;
        let session=TeamSession { host:self.clone(),binding:Arc::downgrade(&binding) };
        let machines=binding.machines.lock().map_err(|_|fault("storage_error"))?
            .clone().ok_or_else(||fault("pairing_required"))?;
        let ids=selected.map(|id|[id]);
        let rows=self.read_paired_rosters(&Audience::Owner,machines.as_ref(),
            ids.as_ref().map(|ids|ids.as_slice()), |read,complete| {
                session.current(|host,active| {
                    let sources=active.machines.lock().map_err(|_|fault("storage_error"))?;
                    if !sources.as_ref().is_some_and(|active|Arc::ptr_eq(active,&machines)) {
                        return Err(fault("stale_revision"));
                    }
                    host.lifecycle(|t|crate::store::require_enabled(t,bot))?;
                    host.remember_rosters(read,complete)
                })
            })?;
        session.current(|host,active| {
            let sources=active.machines.lock().map_err(|_|fault("storage_error"))?;
            if !sources.as_ref().is_some_and(|source|Arc::ptr_eq(source,&machines)) {
                return Err(fault("stale_revision"));
            }
            if rows.is_empty() { return Ok(serde_json::json!({"servers":[]})); }
            host.device_rosters(&Audience::Owner,selected)
        })
    }
}

use crate::proposals::{OfferReceipt, RemoteCreate, Reservation, paired::OfferPeer};

struct Peer {
    nonce:String,
    route:std::sync::Weak<dyn OfferPeer>,
}

impl TeamSession {
    /// The pairing service owns the strong reference and authenticates the
    /// remote installation for every exchange. Replacing a registration
    /// invalidates earlier reviews even when the destination ID is unchanged.
    pub fn attach_offer_peer(&self,route:Arc<dyn OfferPeer>)->Result<()> {
        let destination=route.installation()?;
        if !crate::imports::url_safe_id(&destination,128) || destination==self.host.installation_id()? {
            return Err(fault("offer_other_host"));
        }
        self.current(|h,binding| {
            let nonce=h.lifecycle(|t| {sharer(t,&Audience::Owner)?; new_id(t)})?;
            let mut peers=binding.peers.lock().map_err(|_|fault("storage_error"))?;
            peers.retain(|_,p|p.route.strong_count()>0);
            if peers.len()>=128 && !peers.contains_key(&destination) {return Err(fault("host_busy"));}
            peers.insert(destination,Peer{nonce,route:Arc::downgrade(&route)});
            Ok(())
        })
    }

    pub fn detach_offer_peer(&self,destination:&str)->Result<()> {
        self.current(|_,binding|{
            binding.peers.lock().map_err(|_|fault("storage_error"))?.remove(destination);
            Ok(())
        })
    }
}

pub(crate) struct LivePeer {
    owner:TeamSession,
    destination:String,
    pub(crate) nonce:String,
}

impl Host {
    pub(crate) fn offer_peer(&self,destination:&str)->Result<LivePeer> {
        let binding=self.team_session.lock().map_err(|_|fault("storage_error"))?
            .clone().ok_or_else(||fault("pairing_required"))?;
        let nonce=binding.peers.lock().map_err(|_|fault("storage_error"))?
            .get(destination).ok_or_else(||fault("pairing_required"))?.nonce.clone();
        Ok(LivePeer{owner:TeamSession{host:self.clone(),binding:Arc::downgrade(&binding)},destination:destination.into(),nonce})
    }
}

impl LivePeer {
    fn route(&self)->Result<Arc<dyn OfferPeer>> {
        self.owner.current(|h,binding| {
            h.lifecycle(|t|sharer(t,&Audience::Owner))?;
            binding.peers.lock().map_err(|_|fault("storage_error"))?
                .get(&self.destination).filter(|p|p.nonce==self.nonce)
                .and_then(|p|p.route.upgrade()).ok_or_else(||fault("pairing_required"))
        })
    }
}

impl OfferPeer for LivePeer {
    fn installation(&self)->Result<String> {
        let id=self.route()?.installation()?;
        if id!=self.destination {return Err(fault("offer_other_host"));}
        Ok(id)
    }
    fn create(&self,r:&Reservation,d:&RemoteCreate<'_>)->Result<OfferReceipt> {
        if r.destination!=self.destination {return Err(fault("offer_other_host"));}
        self.route()?.create(r,d)
    }
    fn lookup(&self,r:&Reservation)->Result<Option<OfferReceipt>> {
        if r.destination!=self.destination {return Err(fault("offer_other_host"));}
        self.route()?.lookup(r)
    }
    fn abandon(&self,r:&Reservation)->Result<OfferReceipt> {
        if r.destination!=self.destination {return Err(fault("offer_other_host"));}
        self.route()?.abandon(r)
    }
}
