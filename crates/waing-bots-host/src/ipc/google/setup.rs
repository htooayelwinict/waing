//! Owner setup records and permission previews. The private OAuth handoff,
//! browser, credential exchange and hidden chat messages remain inactive.
use super::*;
use crate::groups::secret_like;

const STEPS: &[&str] = &["account","project","apis","branding","links","publish","client","connect"];
const MODES: &[&str] = &["do-it-for-me","guide-here","guide-browser"];

fn token(v: &Value, allowed: &[&str]) -> Result<()> {
    if v.as_str().is_some_and(|s| allowed.contains(&s)) { Ok(()) } else { Err(invalid()) }
}

fn choices(v: &Value) -> Result<Vec<&str>> {
    let values = v.as_array().filter(|a| (1..=3).contains(&a.len())).ok_or_else(invalid)?;
    values.iter().map(|v| v.as_str().filter(|s| services::CHOICES.contains(s))
        .ok_or_else(invalid)).collect()
}

fn text(v: &Value, max: usize) -> Result<()> {
    let s = v.as_str().ok_or_else(invalid)?;
    if s.trim().is_empty() || s.encode_utf16().count()>max || secret_like(s)
        || s.chars().any(char::is_control) || s.contains("://")
    { return Err(invalid()); }
    Ok(())
}

fn answer(run: &mut Value, r: &Value) -> Result<()> {
    only(r,"card values")?;
    let card = r["card"].as_str().ok_or_else(invalid)?;
    let values = &r["values"];
    let entries = values.as_array().filter(|a| (1..=20).contains(&a.len())).ok_or_else(invalid)?;
    if let Some(previous) = run["answers"].get(card) {
        return if previous == values { Ok(()) } else { Err(fault("operation_conflict")) };
    }
    if card != "services" && entries.len()!=1 { return Err(invalid()); }
    let first = &entries[0];
    match card {
        "path" => { token(first,MODES)?; run["mode"] = first.clone(); }
        "account" => run["account"] = json!(account(first)?),
        "kind" => { token(first,&["work","personal"])?; run["kind"] = first.clone(); }
        "services" => run["services"] = json!(choices(values)?),
        "step" => { token(first,STEPS)?; run["personStep"] = first.clone(); }
        _ => return Err(invalid()),
    }
    run["answers"][card] = values.clone();
    Ok(())
}

fn edit(run: &mut Value, r: &Value) -> Result<()> {
    if run["state"] != "running" { return Err(stale()); }
    match r["action"].as_str() {
        Some("cancel") => {
            only(r,"runId")?;
            if r.get("runId").is_some_and(|id| id != &run["id"]) { return Err(stale()); }
            run["state"] = json!("cancelled");
        }
        Some("answer") => answer(run,r)?,
        Some("set") => {
            only(r,"account accounts kind projectId services")?;
            if let Some(v) = r.get("account") { run["account"] = json!(account(v)?); }
            if let Some(v) = r.get("accounts") {
                let emails = accounts(v)?;
                if emails.len()>10 { return Err(invalid()); }
                run["accounts"] = json!(emails);
            }
            if let Some(v) = r.get("services") { run["services"] = json!(choices(v)?); }
            if let Some(v) = r.get("kind") { token(v,&["work","personal"])?; run["kind"]=v.clone(); }
            if let Some(v) = r.get("projectId") { text(v,120)?; run["projectId"]=v.clone(); }
        }
        Some("step" | "need-user") => {
            let waiting = r["action"]=="need-user";
            only(r,if waiting { "step note" } else { "step status note" })?;
            token(&r["step"],STEPS)?;
            let step = r["step"].as_str().ok_or_else(invalid)?;
            let state = if waiting { json!("needs-user") } else {
                token(&r["status"],&["pending","active","done","failed","skipped"])?;
                r["status"].clone()
            };
            if waiting || r.get("note").is_some() { text(&r["note"],500)?; }
            run["steps"][step] = json!({"status":state,"note":r["note"]});
        }
        Some("fail") => {
            only(r,"error")?;
            text(&r["error"],500)?;
            run["state"] = json!("failed");
            run["error"] = r["error"].clone();
        }
        Some("done") => {
            only(r,"")?;
            if run["steps"]["connect"]["status"] != "done" { return Err(held()); }
            run["state"] = json!("done");
        }
        _ => return Err(invalid()),
    }
    Ok(())
}

pub(super) fn change(t: &Transaction<'_>, bot: &str, action: &str, r: &Value) -> Result<Value> {
    if action == "google.signIn.start" {
        only(r,"account services")?;
        let previous = match r.get("account").map(account).transpose()? {
            Some(address) => match grant(t,&address) {
                Ok((_,scopes)) => scopes,
                Err(e) if e.code=="google_account_missing" => Vec::new(),
                Err(e) => return Err(e),
            },
            None => Vec::new(),
        };
        let choices = match r.get("services") {
            Some(v) => choices(v)?,
            None if previous.is_empty() => services::CHOICES.to_vec(),
            None => Vec::new(),
        };
        let scopes = services::requested_scopes(&previous,&choices).ok_or_else(invalid)?;
        return Ok(json!({"state":"transport_held","scopes":scopes}));
    }
    let saved: Option<String> = t.query_row("SELECT run FROM google_setup WHERE bot=?",
        [bot],|row| row.get(0)).optional().map_err(db)?;
    let mut run: Value = saved.map(|s| serde_json::from_str(&s).map_err(|_| storage()))
        .transpose()?.unwrap_or(Value::Null);
    if action=="bots.googleSetup.read" {
        only(r,"")?;
        return Ok(json!({"run":run}));
    }
    if action=="bots.googleSetup.write" { only(r,"change")?; }
    let change = if action=="bots.googleSetup.write" { &r["change"] } else { r };
    if action=="bots.googleSetup.start" || change["action"]=="start" {
        if action=="bots.googleSetup.start" {
            only(r,"from newApp")?;
            token(&r["from"],&["add-connector","settings","chat"])?;
        } else {
            only(change,"mode newApp")?;
            if let Some(mode) = change.get("mode") { token(mode,MODES)?; }
        }
        if change.get("newApp").is_some_and(|v| v != true) { return Err(invalid()); }
        if run["state"] != "running" {
            let id: String = t.query_row("SELECT lower(hex(randomblob(16)))",[],|row| row.get(0)).map_err(db)?;
            run = json!({"id":id,"botId":bot,"state":"running","steps":{},"answers":{},
                "newApp":change["newApp"]==true,"mode":change["mode"].as_str().unwrap_or("unchosen")});
        }
    } else if action=="bots.googleSetup.answer" {
        if run["state"]!="running" { return Err(stale()); }
        answer(&mut run,r)?;
    } else {
        edit(&mut run,change)?;
        if run["state"]=="done" {
            let policy = access(t,bot)?;
            let address = run.get("account").map(account).transpose()?.or(policy.selected(t)?)
                .ok_or_else(missing)?;
            if !policy.permits(&address) { return Err(fault("google_account_denied")); }
            let (_,granted) = grant(t,&address)?;
            if let Some(selected) = run.get("services") {
                let need = services::requested_scopes(&[],&choices(selected)?).ok_or_else(invalid)?;
                if need.iter().any(|s| !granted.contains(s)) { return Err(fault("google_permission_required")); }
            }
        }
    }
    t.execute("INSERT OR REPLACE INTO google_setup(bot,run) VALUES(?,?)",
        params![bot,waing_bots_wire::canonical(&run)]).map_err(db)?;
    Ok(json!({"run":run}))
}

#[cfg(feature="google")]
impl Host {
    /// Only the authenticated embedding supplies the selected desktop file.
    /// The returned configuration stays in the private caller. Never copy it
    /// into the setup run or accept a filesystem path in a panel request.
    pub fn import_google_setup_client(&self,bot:&str,run_id:&str,bytes:&[u8])
        -> Result<waing_connectors::google::client::DesktopClient> {
        let client=waing_connectors::google::client::DesktopClient::import(bytes)
            .map_err(|_|invalid())?;
        self.lifecycle(|t| {
            require_enabled(t,bot)?;
            schema(t)?;
            let snapshot=change(t,bot,"bots.googleSetup.read",&json!({}))?;
            let run=&snapshot["run"];
            if run["id"]!=run_id || run["state"]!="running" {return Err(stale());}
            if let Some(wanted)=run["projectId"].as_str() {
                if client.project()!=Some(wanted) {return Err(fault("google_project_mismatch"));}
            }
            change(t,bot,"bots.googleSetup.write",&json!({
                "change":{"action":"step","step":"client","status":"done"}
            }))?;
            Ok(())
        })?;
        Ok(client)
    }
}
