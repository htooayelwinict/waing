//! Owner setup and sender ingress are private host calls. The panel can
//! inspect and manage a route but has no reference to its secret store.
use crate::{Host,Result,fault,groups::{db,secret_like},imports::{now_ms,sha256},
    ingress::{Gate,hook_gate},schedules::owner,store::require_enabled};
use waing_bots_transport::webhook::Signed;
use rusqlite::{OptionalExtension,Transaction,params};
use serde_json::{Value,json};

mod calls;
mod envelope;
pub mod local;
mod filters;
mod panel;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(super) fn test_sender_request(host: &Host, q: &Value) -> Result<Value> {
    local::request(host, false, q)
}

pub(super) use panel::handle;
pub(crate) use calls::{available,composio_event};
const DAY: i64 = 86_400_000;
fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn denied() -> waing_bots_wire::Fault { fault("access_denied") }
fn missing() -> waing_bots_wire::Fault { fault("webhook_not_found") }
fn conflict() -> waing_bots_wire::Fault { fault("operation_conflict") }

fn schema(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS bot_webhooks(
        hook TEXT PRIMARY KEY,bot TEXT NOT NULL,rule TEXT NOT NULL,filters TEXT NOT NULL,
        paused INTEGER NOT NULL DEFAULT 0,deleted INTEGER NOT NULL DEFAULT 0,
        generation INTEGER NOT NULL DEFAULT 1,access TEXT NOT NULL,previous TEXT,expires INTEGER,signer TEXT);
        CREATE UNIQUE INDEX IF NOT EXISTS webhook_rule ON bot_webhooks(rule) WHERE deleted=0;
        CREATE TABLE IF NOT EXISTS bot_webhook_files(
            slot TEXT PRIMARY KEY,bot TEXT NOT NULL,hook TEXT NOT NULL,identity TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS webhook_files_by_route ON bot_webhook_files(bot,hook);
        CREATE TABLE IF NOT EXISTS bot_webhook_calls(
        hook TEXT NOT NULL,id TEXT NOT NULL,digest TEXT NOT NULL,received INTEGER NOT NULL,
        state TEXT NOT NULL,sample INTEGER NOT NULL,matched INTEGER NOT NULL,view TEXT,
        subject TEXT,run INTEGER,PRIMARY KEY(hook,id));
        CREATE INDEX IF NOT EXISTS webhook_recent ON bot_webhook_calls(hook,received DESC);
        CREATE TABLE IF NOT EXISTS bot_webhook_changes(
        hook TEXT NOT NULL,operation TEXT NOT NULL,digest TEXT NOT NULL,result TEXT NOT NULL,
        PRIMARY KEY(hook,operation));").map_err(db)
}

fn safe(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    !s.as_bytes().windows(64).any(|run|run.iter().all(u8::is_ascii_hexdigit))
        && !secret_like(s) && !["://","whsec_","bearer ","authorization","password","private_key",
        "access_token","api_key","signing_key"].iter().any(|p| lower.contains(*p))
}

fn operation(s: &str) -> Result<()> {
    if s.trim().is_empty() || s.len()>256 || s.chars().any(char::is_control) { return Err(invalid()); }
    Ok(())
}

struct Hook {
    bot:String, rule:String, filters:Value, paused:bool, generation:i64,
    access:String, previous:Option<String>, expires:Option<i64>, signer:Option<String>,
}

fn load(t: &Transaction<'_>, bot: Option<&str>, hook: &str) -> Result<Hook> {
    if !crate::store::has_table(t,"bot_webhooks")? {return Err(missing());}
    let (mut record,raw) = t.query_row("SELECT bot,rule,paused,generation,access,previous,expires,signer,filters
        FROM bot_webhooks WHERE hook=? AND deleted=0",[hook],|r| Ok((Hook {
            bot:r.get(0)?,rule:r.get(1)?,paused:r.get(2)?,generation:r.get(3)?,access:r.get(4)?,
            previous:r.get(5)?,expires:r.get(6)?,signer:r.get(7)?,filters:Value::Null,
        },r.get::<_,String>(8)?))).optional().map_err(db)?.ok_or_else(missing)?;
    if bot.is_some_and(|b| b!=record.bot) { return Err(missing()); }
    require_enabled(t,&record.bot)?;
    record.filters = serde_json::from_str(&raw).map_err(|_| denied())?;
    filters::validate(&record.filters)?;
    Ok(record)
}

/// Only the trusted, local owner surface supplies this vault. Its opaque slots
/// are the only key references stored in the host database. Creation must be
/// private, durable, unique per slot and use secure random generation for
/// Access and Standard(None). Compare presented access keys in constant time.
pub trait OwnerVault {
    fn create(&self, slot: &str, material: Material<'_>) -> Result<()>;
    /// Only the local filesystem vault enrolls files for owner retirement.
    fn create_enrolled(&self,slot:&str,material:Material<'_>)->Result<Option<String>>{
        self.create(slot,material)?;
        Ok(None)
    }
    fn read(&self, slot: &str) -> Result<String>;
    fn authenticates(&self, slot: &str, supplied: &str) -> Result<bool>;
}

pub enum Material<'a> { Access, Standard(Option<&'a str>) }
pub enum Incoming<'a> { Standard(&'a Signed<'a>), KeyOnly(&'a str,&'a [u8]) }

pub struct Webhooks<'a> {
    host: &'a Host,
    vault: &'a dyn OwnerVault,
}

impl<'a> Webhooks<'a> {
    pub fn new(host: &'a Host, vault: &'a dyn OwnerVault) -> Self { Self {host,vault} }

    fn create(&self,t: &Transaction<'_>,bot:&str,hook:&str,material: Material<'_>) -> Result<String> {
        let slot: String = t.query_row("SELECT lower(hex(randomblob(24)))",[],|r| r.get(0)).map_err(db)?;
        if let Some(identity)=self.vault.create_enrolled(&slot,material)? {
            schema(t)?;
            t.execute("INSERT INTO bot_webhook_files(slot,bot,hook,identity) VALUES(?,?,?,?)",
                params![slot,bot,hook,identity]).map_err(db)?;
        }
        Ok(slot)
    }

    /// Binding is immutable. Reusing a deleted hook id would revive old calls.
    pub fn install(&self,bot:&str,hook:&str,rule:&str,filters:&Value) -> Result<()> {
        if !matches!(hook_gate(hook,&format!("webhook:{hook}"),false),Gate::Ready)
            || !safe(&filters.to_string()) { return Err(invalid()); }
        filters::validate(filters)?;
        let raw = waing_bots_wire::canonical(filters);
        self.host.lifecycle(|t| {
            require_enabled(t,bot)?;
            schema(t)?;
            owner::webhook_rule(t,bot,rule)?;
            let same = t.query_row("SELECT bot=?1 AND rule=?2 AND filters=?3 AND hook=?4 AND deleted=0
                FROM bot_webhooks WHERE hook=?4 OR (rule=?2 AND deleted=0) ORDER BY deleted DESC LIMIT 1",
                params![bot,rule,raw,hook],|r| r.get::<_,bool>(0)).optional().map_err(db)?;
            if let Some(same) = same { return if same { Ok(()) } else { Err(conflict()) }; }
            let access = self.create(t,bot,hook,Material::Access)?;
            t.execute("INSERT INTO bot_webhooks(hook,bot,rule,filters,access) VALUES(?,?,?,?,?)",
                params![hook,bot,rule,raw,access]).map_err(db)?;
            Ok(())
        })
    }

    pub fn reveal(&self,bot:&str,hook:&str,sink:impl FnOnce(&str)) -> Result<()> {
        let value = self.host.lifecycle(|t| {
            let h = load(t,Some(bot),hook)?;
            owner::webhook_rule(t,bot,&h.rule)?;
            self.vault.read(&h.access)
        })?;
        sink(&value);
        Ok(())
    }

    fn change(&self,bot:&str,hook:&str,op:&str,digest:&str,
              apply:impl FnOnce(&Transaction<'_>,Hook)->Result<Value>) -> Result<Value> {
        operation(op)?;
        let key = sha256(op.as_bytes());
        self.host.lifecycle(|t| {
            let h = load(t,Some(bot),hook)?;
            owner::webhook_rule(t,bot,&h.rule)?;
            let old: Option<(String,String)> = t.query_row(
                "SELECT digest,result FROM bot_webhook_changes WHERE hook=? AND operation=?",
                params![hook,key],|r| Ok((r.get(0)?,r.get(1)?))).optional().map_err(db)?;
            if let Some((saved,result)) = old {
                if saved!=digest {return Err(conflict());}
                return serde_json::from_str(&result).map_err(|_| denied());
            }
            let result = apply(t,h)?;
            t.execute("INSERT INTO bot_webhook_changes VALUES(?,?,?,?)",
                params![hook,key,digest,result.to_string()]).map_err(db)?;
            Ok(result)
        })
    }

    pub fn rotate(&self,bot:&str,hook:&str,op:&str,stop_now:bool) -> Result<Value> {
        self.rotate_at(bot,hook,op,stop_now,now_ms())
    }

    fn rotate_at(&self,bot:&str,hook:&str,op:&str,stop_now:bool,now:i64) -> Result<Value> {
        self.change(bot,hook,op,&format!("rotate-{stop_now}"),|t,h| {
            let access = self.create(t,bot,hook,Material::Access)?;
            let previous = (!stop_now).then_some(h.access);
            let expires = (!stop_now).then_some(now.saturating_add(DAY));
            t.execute("UPDATE bot_webhooks SET access=?,previous=?,expires=?,generation=generation+1
                WHERE hook=?",params![access,previous,expires,hook]).map_err(db)?;
            let count = if stop_now {
                t.execute("UPDATE bot_webhook_calls SET state='cancelled',view=NULL
                    WHERE hook=? AND state='queued'",[hook]).map_err(db)?
            } else { 0 };
            Ok(json!({"cancelledCalls":count}))
        })
    }

    /// Pasted signing keys never come back. A generated one leaves the vault
    /// only on its creating call, after the binding transaction commits.
    pub fn secret(&self,bot:&str,hook:&str,op:&str,pasted:Option<&str>,sink:impl FnOnce(&str)) -> Result<()> {
        let digest = format!("standard-{}",pasted.map(|s| sha256(s.as_bytes())).unwrap_or_default());
        let mut generated = None;
        self.change(bot,hook,op,&digest,|t,_| {
            let slot = self.create(t,bot,hook,Material::Standard(pasted))?;
            let value = self.vault.read(&slot)?;
            if !waing_bots_transport::webhook::valid_secret(&value) { return Err(invalid()); }
            if pasted.is_none() { generated=Some(value); }
            t.execute("UPDATE bot_webhooks SET signer=? WHERE hook=?",params![slot,hook]).map_err(db)?;
            Ok(json!({}))
        })?;
        if let Some(value) = generated { sink(&value); }
        Ok(())
    }
}
