//! Process-local unattended grants. A clock never creates grants, discovers
//! credentials, or transfers one host's consent to a replacement listener.
use super::ScheduleAuthority;
use crate::{Host,Result,fault,groups::db,memory::background,
    schedules::{ScheduleConsent,ScheduleRuntime}};
use serde_json::Value;
use std::{collections::HashMap,sync::{Arc,Mutex,Weak}};
use waing_host::openai::OpenAi;

type Factory=Arc<dyn Fn()->Result<OpenAi>+Send+Sync>;
type Listener=Box<dyn Fn(Completion)+Send+Sync>;

pub enum Completion {
    Schedule(i64,Result<Value>),
    Memory(String,Result<Value>),
}

struct Entry<C> {
    instance:String,
    consent:C,
    factory:Factory,
    live:Arc<Mutex<bool>>,
    due:i64,
}

/// Keep the returned grant only while the owner permits unattended work.
/// Withdrawal prevents future client creation. It cannot undo an admitted turn.
#[must_use]
pub struct Grant<C>(Arc<Entry<C>>);
impl<C> Drop for Grant<C> {
    fn drop(&mut self) {
        if let Ok(mut live) = self.0.live.lock() { *live = false; }
    }
}
impl<C> Entry<C> {
    fn live(&self) -> bool {
        self.live.lock().is_ok_and(|live| *live)
    }

    fn client(&self)->Result<OpenAi> {
        if !self.live() {return Err(fault("admission_refused"));}
        let client=(self.factory)()?;
        if !self.live() {return Err(fault("admission_refused"));}
        Ok(client)
    }
}

type Grants<C>=Mutex<HashMap<(String,String),Weak<Entry<C>>>>;
pub struct Approvals {
    schedules:Grants<ScheduleConsent>,
    memory:Grants<background::Consent>,
    notify:Listener,
    #[cfg(feature="google")]
    pub(super) watches:super::google::poll::Watches,
}

fn register<C>(table:&Grants<C>,host:&Host,id:String,consent:C,due:i64,factory:Factory)->Result<Grant<C>> {
    let key=(host.instance.clone(),id);
    let mut grants=table.lock().map_err(|_|fault("storage_error"))?;
    grants.retain(|_,weak|weak.strong_count()!=0);
    if grants.contains_key(&key) {return Err(fault("operation_conflict"));}
    if grants.len()>=256 {return Err(fault("host_busy"));}
    let entry=Arc::new(Entry {instance:host.instance.clone(),consent,due,factory,live:Arc::new(Mutex::new(true))});
    grants.insert(key,Arc::downgrade(&entry));
    Ok(Grant(entry))
}

fn validate_route(provider:&str,model:&str)->Result<()> {
    if [provider,model].iter().any(|v| v.trim().is_empty() || v.len()>256) {
        return Err(fault("invalid_request"));
    }
    Ok(())
}

impl Approvals {
    /// Retain the owner's grants for exactly this listener. The initializer
    /// may return a tuple of grants or a revocable owner-managed collection.
    /// Recovery precedes initialization and a failed setup publishes no endpoint.
    pub fn serve<G>(self,root:&std::path::Path,
        initialize:impl FnOnce(&Host,&Self)->Result<G>)->Result<()> {
        let approvals=Arc::new(self);
        let mut retained=None;
        let result=super::serve_embedded(root,Some(approvals.clone()),|host| {
            retained=Some(initialize(host,&approvals)?);
            Ok(())
        });
        drop(retained);
        result
    }

    /// An embedding owner may retain explicit grants for a managed lifetime.
    /// Restart creates a fresh authority and must obtain approvals again.
    pub fn serve_managed<G>(self, root: &std::path::Path,
        initialize: impl FnOnce(&Host, &Self) -> Result<G>) -> Result<()> {
        let approvals = Arc::new(self);
        let mut retained = None;
        let result = super::listen_with(root, super::Mode::Managed, Some(approvals.clone()), |host| {
            retained = Some(initialize(host, &approvals)?);
            Ok(())
        });
        drop(retained);
        result
    }

    pub fn new(notify:impl Fn(Completion)+Send+Sync+'static)->Self {
        Self {schedules:Mutex::default(),memory:Mutex::default(),notify:Box::new(notify),
            #[cfg(feature="google")]
            watches:Default::default()}
    }

    pub fn schedule(&self,host:&Host,consent:ScheduleConsent,
        factory:impl Fn()->Result<OpenAi>+Send+Sync+'static)->Result<Grant<ScheduleConsent>> {
        validate_route(&consent.provider,&consent.model)?;
        host.check_bot_start(&consent.bot)?;
        register(&self.schedules,host,consent.rule.clone(),consent,0,Arc::new(factory))
    }

    pub fn memory_once(&self,host:&Host,consent:background::Consent,due_ms:i64,
        factory:impl Fn()->Result<OpenAi>+Send+Sync+'static)->Result<Grant<background::Consent>> {
        if due_ms<0 {return Err(fault("invalid_request"));}
        validate_route(&consent.provider,&consent.model)?;
        host.check_bot_start(&consent.bot)?;
        register(&self.memory,host,consent.operation.clone(),consent,due_ms,Arc::new(factory))
    }
}

impl ScheduleAuthority for Approvals {
    fn grants(&self) -> usize {
        fn count<C>(grants: &Grants<C>) -> usize {
            grants.lock().map_or(0, |table| table.values().filter_map(Weak::upgrade)
                .filter(|entry| entry.live()).count())
        }
        count(&self.schedules) + count(&self.memory)
    }

    #[cfg(feature="google")]
    fn poll_sources(&self,host:&Host,now:i64) {self.watches.tick(host,now);}
    #[cfg(feature="google")]
    fn schedule_sources(&self,host:&Host,tick:Option<i64>)->bool {
        self.watches.schedule(host,tick);
        true
    }

    fn approved(&self,host:&Host,run:i64)->Option<(ScheduleConsent,ScheduleRuntime)> {
        let rule=host.lifecycle(|t|t.query_row(
            "SELECT rule FROM owner_schedule_runs WHERE run=? AND kind='scheduled'",
            [run],|row|row.get::<_,String>(0)).map_err(db)).ok()?;
        let entry=self.schedules.lock().ok()?.get(&(host.instance.clone(),rule))?.upgrade()?;
        let consent=entry.consent.clone();
        let live = entry.live.clone();
        let runtime=ScheduleRuntime::new(consent.provider.clone(),consent.model.clone(),
            move||entry.client()).ok()?.with_grant(live);
        Some((consent,runtime))
    }

    fn settled(&self,run:i64,result:Result<Value>) {(self.notify)(Completion::Schedule(run,result));}

    fn approved_memory(&self,host:&Host,now_ms:i64)->Option<(background::Consent,background::Runtime)> {
        let mut table=self.memory.lock().ok()?;
        let (key,entry)=table.iter().filter_map(|(key,w)|Some((key.clone(),w.upgrade()?)))
            .filter(|(_,e)|e.instance==host.instance && e.due<=now_ms && e.live())
            .min_by_key(|(key,e)|(e.due,key.clone()))?;
        let consent=entry.consent.clone();
        let runtime=background::Runtime::new(consent.provider.clone(),consent.model.clone(),
            move||entry.client()).ok()?;
        table.remove(&key);
        Some((consent,runtime))
    }

    fn memory_settled(&self,op:&str,result:Result<Value>) {
        (self.notify)(Completion::Memory(op.to_owned(),result));
    }
}
