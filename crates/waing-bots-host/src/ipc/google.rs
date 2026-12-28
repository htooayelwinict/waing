//! Local Google Workspace setup and service admission. Only a trusted account
//! callback can supply verified scope metadata. A stored grant alone cannot
//! activate a transport. Reads require a matching in-memory session.
use crate::{Host, Result, fault, groups::db, imports::sha256, store::require_enabled};
use waing_bots_transport::google::services;
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};

#[cfg(feature = "google")]
mod reader;
#[cfg(feature="google")]
mod answers;
#[cfg(feature="google")]
pub(super) mod upload;
#[cfg(feature = "google")]
pub(super) mod signin;
mod setup;
pub(super) mod poll;
#[cfg(feature="google")]
mod items;
#[cfg(feature="google")]
pub(super) mod watch;
#[cfg(test)]
mod tests;

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn stale() -> waing_bots_wire::Fault { fault("stale_revision") }
fn missing() -> waing_bots_wire::Fault { fault("google_account_missing") }
fn held() -> waing_bots_wire::Fault { fault("google_transport_held") }
fn storage() -> waing_bots_wire::Fault { fault("storage_error") }

fn schema(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch("
        CREATE TABLE IF NOT EXISTS google_accounts(email TEXT PRIMARY KEY,scopes TEXT,
            generation INTEGER NOT NULL,chosen INTEGER NOT NULL DEFAULT 0);
        CREATE UNIQUE INDEX IF NOT EXISTS google_default ON google_accounts(chosen) WHERE chosen=1;
        CREATE TABLE IF NOT EXISTS google_access(bot TEXT PRIMARY KEY,enabled INTEGER NOT NULL,
            accounts TEXT,revision INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS google_requests(bot TEXT,operation TEXT,digest TEXT NOT NULL,
            email TEXT NOT NULL,generation INTEGER NOT NULL,revision INTEGER NOT NULL,
            PRIMARY KEY(bot,operation));
        CREATE TABLE IF NOT EXISTS google_epoch(singleton INTEGER PRIMARY KEY CHECK(singleton=1),revision INTEGER NOT NULL);
        INSERT OR IGNORE INTO google_epoch VALUES(1,0);
        CREATE TRIGGER IF NOT EXISTS google_new_account AFTER INSERT ON google_accounts BEGIN
            UPDATE google_epoch SET revision=revision+1;
        END;
        CREATE TRIGGER IF NOT EXISTS google_change_grant AFTER UPDATE OF generation ON google_accounts BEGIN
            UPDATE google_epoch SET revision=revision+1;
        END;
        CREATE TABLE IF NOT EXISTS google_mutations(bot TEXT,operation TEXT,state TEXT NOT NULL,
            PRIMARY KEY(bot,operation));
        CREATE TRIGGER IF NOT EXISTS google_remove_mutations AFTER DELETE ON bots BEGIN
            DELETE FROM google_mutations WHERE bot=OLD.id;
        END;
        CREATE TABLE IF NOT EXISTS google_setup(bot TEXT PRIMARY KEY,run TEXT NOT NULL);
        CREATE TRIGGER IF NOT EXISTS google_remove_bot AFTER DELETE ON bots BEGIN
            DELETE FROM google_access WHERE bot=OLD.id;
            DELETE FROM google_requests WHERE bot=OLD.id;
            DELETE FROM google_setup WHERE bot=OLD.id;
        END;
    ").map_err(db)
}

fn email(value: &str) -> Result<String> {
    let clean = value.trim().to_lowercase();
    let (user, domain) = clean.split_once('@').ok_or_else(invalid)?;
    if user.is_empty() || domain.is_empty() || domain.contains('@') || clean.len()>320
        || clean.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, ':'|'/'|'<'|'>'))
    { return Err(invalid()); }
    Ok(clean)
}

fn account(v: &Value) -> Result<String> { email(v.as_str().ok_or_else(invalid)?) }

fn identifier(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| s.len()==32 && s.bytes().all(|b| b.is_ascii_hexdigit()
        && !b.is_ascii_uppercase())).ok_or_else(invalid)
}

fn only(r: &Value, fields: &str) -> Result<()> {
    if r.as_object().is_none_or(|m| m.keys().any(|k| k!="action" &&
        !fields.split_whitespace().any(|field| field == k.as_str()))) {
        return Err(invalid());
    }
    Ok(())
}

/// No owner IPC action installs a grant. A fresh successful sign-in for the
/// same address also fences existing operations from the previous identity.
impl Host {
    pub(crate) fn record_google_grant(&self, address: &str, granted: &[String]) -> Result<()> {
        self.install_google_grant(address,granted).map(|_| ())
    }

    fn install_google_grant(&self, address: &str, granted: &[String]) -> Result<i64> {
        self.lifecycle(|t| install(t,address,granted))
    }
}

fn stored_scopes(granted: &[String]) -> Result<Vec<String>> {
    #[cfg(feature="google")]
    if waing_connectors::google::account::permits("google.gmail.watch", granted) {
        return waing_connectors::google::consent::action_scopes(&["google.gmail.watch"]).map_err(|_| invalid());
    }
    let known = services::requested_scopes(&[], &services::CHOICES).ok_or_else(invalid)?;
    Ok(known.into_iter().filter(|s| granted.contains(s)).collect())
}

fn install(t: &Transaction<'_>, address: &str, granted: &[String]) -> Result<i64> {
        let address = email(address)?;
        let scopes = stored_scopes(granted)?;
        schema(t)?;
        t.execute("INSERT INTO google_accounts(email,scopes,generation,chosen)
                VALUES(?1,?2,1,NOT EXISTS(SELECT 1 FROM google_accounts WHERE chosen))
                ON CONFLICT(email) DO UPDATE SET generation=generation+1,scopes=excluded.scopes,
                  chosen=MAX(chosen,excluded.chosen)",
                params![address,json!(scopes).to_string()]).map_err(db)?;
        grant(t,&address).map(|(generation,_)| generation)
}

#[derive(Default)]
struct Access {
    enabled: bool,
    accounts: Option<Vec<String>>,
    revision: i64,
}

fn access(t: &Transaction<'_>, bot: &str) -> Result<Access> {
    require_enabled(t, bot)?;
    let row: Option<(bool,Option<String>,i64)> = t.query_row(
        "SELECT enabled,accounts,revision FROM google_access WHERE bot=?", [bot],
        |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?)),
    ).optional().map_err(db)?;
    let Some((enabled,raw,revision)) = row else { return Ok(Access::default()) };
    let accounts = raw.map(|s| serde_json::from_str(&s).map_err(|_| storage())).transpose()?;
    Ok(Access { enabled, accounts, revision })
}

impl Access {
    fn permits(&self, email: &str) -> bool {
        self.enabled && self.accounts.as_ref().is_none_or(|a| a.iter().any(|v| v==email))
    }

    fn selected(&self, t: &Transaction<'_>) -> Result<Option<String>> {
        if !self.enabled { return Ok(None); }
        let selected: Option<String> = t.query_row(
            "SELECT email FROM google_accounts WHERE chosen AND scopes IS NOT NULL",[],|row| row.get(0)
        ).optional().map_err(db)?;
        Ok(selected.filter(|id| self.permits(id)).or_else(||
            self.accounts.as_ref().and_then(|rows| rows.first().cloned())))
    }
}

fn grant(t: &Transaction<'_>, address: &str) -> Result<(i64,Vec<String>)> {
    let (generation, raw): (i64,String) = t.query_row(
        "SELECT generation,scopes FROM google_accounts WHERE email=? AND scopes IS NOT NULL",
        [address], |row| Ok((row.get(0)?,row.get(1)?)),
    ).optional().map_err(db)?.ok_or_else(missing)?;
    Ok((generation,serde_json::from_str(&raw).map_err(|_| storage())?))
}

fn askers(t: &Transaction<'_>, bot: &str) -> Result<Vec<String>> {
    let mut keys = Vec::new();
    let mut query = t.prepare("SELECT m.room,m.actor,m.epoch FROM members m JOIN rooms r ON r.id=m.room
        WHERE r.bot=? AND m.active").map_err(db)?;
    let rows = query.query_map([bot], |row| Ok(json!(["room",row.get::<_,String>(0)?,
        row.get::<_,String>(1)?,row.get::<_,i64>(2)?]))).map_err(db)?;
    for row in rows { keys.push(sha256(row.map_err(db)?.to_string().as_bytes())); }
    let has_members: bool = t.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE name='access_members' AND type='table')",
        [], |row| row.get(0)).map_err(db)?;
    if has_members {
        let mut query = t.prepare("SELECT source,workspace,person FROM access_members WHERE bot=?").map_err(db)?;
        let rows = query.query_map([bot], |row| Ok(json!([row.get::<_,String>(0)?,
            row.get::<_,String>(1)?,row.get::<_,String>(2)?]))).map_err(db)?;
        for row in rows { keys.push(sha256(row.map_err(db)?.to_string().as_bytes())); }
    }
    keys.sort();
    Ok(keys)
}

fn status(t: &Transaction<'_>, bot: &str) -> Result<Value> {
    let policy = access(t,bot)?;
    let mut visible = Vec::new();
    if policy.enabled {
        let mut query = t.prepare("SELECT email FROM google_accounts WHERE scopes IS NOT NULL ORDER BY rowid")
            .map_err(db)?;
        let rows = query.query_map([],|r| r.get::<_,String>(0)).map_err(db)?;
        for address in rows {
            let address = address.map_err(db)?;
            if !policy.permits(&address) { continue; }
            let (_,scopes) = grant(t,&address)?;
            let services = services::SERVICES.into_iter().filter(|s|
                services::ready(s,&scopes)).collect::<Vec<_>>();
            visible.push(json!({"email":address,"services":services}));
        }
    }
    Ok(json!({"botId":bot,"on":policy.enabled,"accounts":policy.accounts,"revision":policy.revision,
        "defaultAccount":policy.selected(t)?,"visible":visible,"askers":askers(t,bot)?}))
}

fn accounts(value: &Value) -> Result<Vec<String>> {
    let list = value.as_array().filter(|v| (1..=100).contains(&v.len())).ok_or_else(invalid)?;
    let mut out = Vec::new();
    for v in list {
        let email = account(v)?;
        if !out.contains(&email) { out.push(email); }
    }
    Ok(out)
}

fn set(t: &Transaction<'_>, bot: &str, r: &Value) -> Result<Value> {
    only(r,"on accounts allAccounts basedOn confirmedAskers")?;
    let on = r["on"].as_bool().ok_or_else(invalid)?;
    let current = access(t,bot)?;
    let selected = r.get("accounts").map(accounts).transpose()?;
    let all = r.get("allAccounts").is_some();
    if all && (selected.is_some() || r["allAccounts"] != true) { return Err(invalid()); }
    if on && let Some(keys) = r.get("confirmedAskers") {
        let mut keys = keys.as_array().filter(|a| a.len()<=1000).ok_or_else(invalid)?.iter()
            .map(|s| s.as_str().map(String::from).ok_or_else(invalid)).collect::<Result<Vec<_>>>()?;
        keys.sort();
        keys.dedup();
        if keys != askers(t,bot)? { return Err(stale()); }
    }
    if on && let Some(before) = r.get("basedOn") {
        if before.as_object().is_none_or(|m| m.keys().any(|k| !matches!(k.as_str(),"on"|"accounts"))) {
            return Err(invalid());
        }
        let mut old = before.get("accounts").filter(|v| !v.is_null()).map(accounts).transpose()?;
        let mut now = current.accounts.clone();
        if let Some(list) = &mut old { list.sort(); }
        if let Some(list) = &mut now { list.sort(); }
        if before["on"] != current.enabled || old != now { return Err(stale()); }
    }
    let next = if !on || all { None } else { selected.or(current.accounts.clone()) };
    if current.enabled != on || current.accounts != next {
        let raw = next.map(|rows| json!(rows).to_string());
        t.execute("INSERT INTO google_access(bot,enabled,accounts,revision) VALUES(?,?,?,1)
            ON CONFLICT(bot) DO UPDATE SET enabled=excluded.enabled,accounts=excluded.accounts,
            revision=revision+1",params![bot,on,raw]).map_err(db)?;
    }
    status(t,bot)
}

fn bind(t: &Transaction<'_>, bot: &str, address: &str, service: &str) -> Result<(i64,i64)> {
    let policy = access(t,bot)?;
    if !policy.enabled { return Err(fault("google_off")); }
    if !policy.permits(address) { return Err(fault("google_account_denied")); }
    let (generation, scopes) = grant(t,address)?;
    if !services::ready(service,&scopes) { return Err(fault("google_permission_required")); }
    Ok((generation,policy.revision))
}

fn disconnect(t:&Transaction<'_>, email:&str, expected:Option<i64>) -> Result<i64> {
    let (generation,_) = grant(t,email)?;
    if expected.is_some_and(|g| g != generation) { return Err(stale()); }
    t.execute("UPDATE google_accounts SET scopes=NULL,generation=generation+1,chosen=0
        WHERE email=?",[email]).map_err(db)?;
    t.execute("UPDATE google_accounts SET chosen=1 WHERE email=(SELECT email
        FROM google_accounts WHERE scopes IS NOT NULL ORDER BY rowid LIMIT 1)
        AND NOT EXISTS(SELECT 1 FROM google_accounts WHERE chosen)",[]).map_err(db)?;
    Ok(generation)
}

fn service(t: &Transaction<'_>, bot: &str, action: &str, r: &Value) -> Result<Value> {
    let spec = services::describe(action).ok_or_else(invalid)?;
    only(r,"params account operationId approve")?;
    let op = identifier(&r["operationId"])?;
    let requested = r.get("account").map(account).transpose()?;
    if !spec.accepts(&r["params"]) || r.get("approve").is_some_and(|v| !v.is_boolean()) {
        return Err(invalid());
    }
    if spec.write && action != "google.gmail.draft" && r["approve"] != true {
        return Err(fault("google_approval_required"));
    }
    let digest = sha256(waing_bots_wire::canonical(r).as_bytes());
    let prior: Option<(String,String,i64,i64)> = t.query_row(
        "SELECT digest,email,generation,revision FROM google_requests WHERE bot=? AND operation=?",
        [bot,op], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)),
    ).optional().map_err(db)?;
    let email = if let Some((saved,address,generation,revision)) = prior {
        if digest != saved { return Err(fault("operation_conflict")); }
        if bind(t,bot,&address,spec.service)? != (generation,revision) { return Err(stale()); }
        address
    } else {
        let policy = access(t,bot)?;
        if !policy.enabled { return Err(fault("google_off")); }
        let address = requested.or(policy.selected(t)?).ok_or_else(missing)?;
        let (generation,revision) = bind(t,bot,&address,spec.service)?;
        t.execute("INSERT INTO google_requests VALUES(?,?,?,?,?,?)",
            params![bot,op,digest,address,generation,revision]).map_err(db)?;
        address
    };
    // Store the binding and digest only. No message, file, title, attachment
    // or provider response is retained and no deferred write will auto-run.
    Ok(json!({"state":"transport_held","operationId":op,"action":action,"account":email,"write":spec.write}))
}

pub(super) fn handle(host: &Host, q: &Value) -> Result<Value> {
    let bot = identifier(&q["bot"])?;
    let r = &q["request"];
    let action = r["action"].as_str().ok_or_else(invalid)?;
    #[cfg(feature = "google")]
    if q["workspace"] == true && matches!(action,"google.signIn.wait"|"google.signIn.cancel") {
        let data=signin::control(host,bot,action,r)?;
        return Ok(json!({"panel":"google","data":data}));
    }
    #[cfg(feature = "google")]
    if q["workspace"] == true && matches!(action,"google.upload.begin"|"google.upload.part") {
        let data=upload::handle(host,bot,action,r)?;
        return Ok(json!({"panel":"google","data":data}));
    }
    #[cfg(feature="google")]
    if q["workspace"] == true && action=="google.download.chunk" {
        only(r,"transfer operationId offset")?;
        let data = reader::chunk(host,bot,r)?;
        return Ok(json!({"panel":"google","data":data}));
    }
    let data = host.lifecycle(|t| {
        require_enabled(t,bot)?;
        schema(t)?;
        match action {
            "google.status" => {
                only(r,"check")?;
                if r["check"] == true && (!cfg!(feature="google") || q["workspace"] != true) { return Err(held()); }
                if r.get("check").is_some_and(|v| !v.is_boolean()) { return Err(invalid()); }
                status(t,bot)
            }
            "google.bot.set" => set(t,bot,r),
            "google.default.set" => {
                only(r,"account")?;
                let email = account(&r["account"])?;
                grant(t,&email)?;
                t.execute("UPDATE google_accounts SET chosen=0 WHERE chosen",[]).map_err(db)?;
                t.execute("UPDATE google_accounts SET chosen=1 WHERE email=?",[&email]).map_err(db)?;
                Ok(json!({"defaultAccount":email}))
            }
            "google.disconnect" => {
                only(r,"account revoke")?;
                if r["revoke"] == true { return Err(held()); }
                if r.get("revoke").is_some_and(|v| !v.is_boolean()) { return Err(invalid()); }
                let email = account(&r["account"])?;
                disconnect(t,&email,None)?;
                Ok(json!({"disconnected":email}))
            }
            "bots.googleSetup.read" | "bots.googleSetup.start" | "bots.googleSetup.answer" |
            "bots.googleSetup.write" | "google.signIn.start" => setup::change(t,bot,action,r),
            #[cfg(feature="google")]
            "google.bot.connected" if q["workspace"]==true => answers::queue(t,bot,r),
            "google.bot.connected" | "bots.googleSetup.importHostKey" | "google.client.export" |
            "google.client.import" | "google.signIn.wait" | "google.signIn.cancel" | "google.finishSignIn" =>
                Err(held()),
            _ => service(t,bot,action,r),
        }
    })?;
    #[cfg(feature = "google")]
    let data = if q["workspace"] == true || action == "google.disconnect" {
        reader::dispatch(host,bot,action,r,data)?
    } else { data };
    Ok(json!({"panel":"google","data":data}))
}

#[cfg(feature="google")]
pub(super) fn sweep_downloads(host:&Host,now:std::time::Instant) {
    reader::sweep_downloads(host,now);
    upload::expire(host,now);
}
