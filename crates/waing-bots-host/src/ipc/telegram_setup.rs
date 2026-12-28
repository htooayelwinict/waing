//! Explicit owner setup. The Bot API client stays with the private bootstrap.
//! The control socket never accepts a token, provider URL or poller identity.
use super::telegram;
use crate::{Host, Result, bridge::Binding, fault, groups::{db, member_grant, secret_like}};
use waing_bots_transport::{Provider, telegram::{Telegram, setup::{Check, Privacy, SetupError}}};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::os::unix::fs::MetadataExt;

#[cfg(test)]
mod tests;
mod pairing;

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn fail(code: &'static str) -> Value { json!({"error":code}) }

fn numeric(s: &str) -> bool {
    (1..=20).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_digit())
}

fn validate(r: &Value) -> Result<&str> {
    let action = r["action"].as_str().ok_or_else(invalid)?;
    let (keys, approve): (&[&str], bool) = match action {
        "state" => (&[], false),
        "startPairing" | "connectToken" => (&["replaceTelegramBotId"], true),
        "pollPairing" | "clearWebhookAndConnect" => (&["pairingId"], true),
        "cancelPairing" => (&["pairingId"], false),
        "checkPrivacy" | "disconnect" | "retry" => (&["telegramBotId"], true),
        "claimState" | "exportDiagnostics" => (&["telegramBotId"], false),
        "people" => (&["telegramBotId","query"], false),
        _ => return Err(invalid()),
    };
    if approve && r["approve"] != true || r.as_object().is_none_or(|fields|
        fields.keys().any(|k| k != "action" && !(approve && k == "approve") && !keys.contains(&k.as_str())))
    {
        return Err(invalid());
    }
    for key in keys {
        if *key == "replaceTelegramBotId" && r.get(*key).is_none() { continue; }
        let s = r[*key].as_str().ok_or_else(invalid)?;
        let ok = match *key {
            "query" => s.encode_utf16().count() <= 200 && !s.contains(':')
                && !s.chars().any(char::is_control) && !secret_like(s),
            "pairingId" => (1..=256).contains(&s.len()) && s.bytes().all(|b|
                b.is_ascii_alphanumeric() || matches!(b,b'-'|b'_')),
            _ => numeric(s),
        };
        if !ok { return Err(invalid()); }
    }
    Ok(action)
}

fn config(host: &Host, bot: &str) -> Result<Option<(Binding, Telegram)>> {
    // Resolve from the already pinned Bots directory, even for a dedicated
    // process whose working directory is now inside the private profile.
    let pinned = super::resolved_directory(&host.directory)?;
    let root = pinned.parent().ok_or_else(invalid)?;
    let same = || -> Result<bool> {
        let before = host.directory.metadata().map_err(super::denied)?;
        let after = root.join("bots").symlink_metadata().map_err(super::denied)?;
        Ok(after.is_dir() && (before.dev(),before.ino()) == (after.dev(),after.ino()))
    };
    if !same()? { return Err(fault("access_denied")); }
    let Some((binding, provider)) = telegram::setup_config(root) else { return Ok(None) };
    if binding.bot != bot || !same()? || !numeric(provider.account()) { return Ok(None); }
    let bound = host.lifecycle(|t| {
        t.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND bot=?)",
            [binding.room.as_str(),bot], |row| row.get::<_,bool>(0)).map_err(db)
    })?;
    Ok(bound.then_some((binding,provider)))
}

fn saved(host: &Host, bot: &str, account: &str) -> Result<(bool, Option<Privacy>)> {
    let conn = host.connection()?;
    let exists: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type='table' AND name='telegram_setup_status')",
        [], |r| r.get(0),
    ).map_err(db)?;
    if !exists { return Ok((false,None)); }
    Ok(conn.query_row("SELECT disabled,read_all,join_groups,topics FROM telegram_setup_status
        WHERE bot=? AND account=?", [bot,account], |row| {
        let privacy = match row.get::<_,Option<bool>>(1)? {
            Some(read_all) => Some(Privacy { read_all, join_groups:row.get(2)?, topics:row.get(3)? }),
            None => None,
        };
        Ok((row.get(0)?,privacy))
    }).optional().map_err(db)?.unwrap_or((false,None)))
}

pub(super) fn disconnected(host: &Host, bot: &str, account: &str) -> Result<bool> {
    saved(host, bot, account).map(|(disabled,_)| disabled)
}

fn save(host: &Host, binding: &Binding, account: &str, privacy: Option<Privacy>) -> Result<()> {
    host.lifecycle(|t| {
        if privacy.is_some() { crate::store::require_enabled(t, &binding.bot)?; }
        let bound: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM rooms WHERE id=? AND bot=?)",
            [&binding.room,&binding.bot], |row| row.get(0)).map_err(db)?;
        if !bound { return Err(fault("access_denied")); }
        t.execute_batch("CREATE TABLE IF NOT EXISTS telegram_setup_status(
            bot TEXT,account TEXT,disabled INTEGER NOT NULL,read_all INTEGER,
            join_groups INTEGER,topics INTEGER,PRIMARY KEY(bot,account));").map_err(db)?;
        t.execute("INSERT OR REPLACE INTO telegram_setup_status VALUES(?,?,?,?,?,?)",params![
            binding.bot,account,privacy.is_none(),privacy.map(|p| p.read_all),
            privacy.map(|p| p.join_groups),privacy.map(|p| p.topics)
        ]).map_err(db)?;
        Ok(())
    })
}

fn people(host: &Host, b: &Binding, query: &str) -> Result<Value> {
    let filter = query.trim().to_lowercase();
    host.lifecycle(|t| {
        crate::store::require_enabled(t, &b.bot)?;
        let mut rows = Vec::new();
        for (uid,name) in &b.people {
            if !numeric(uid) || name.eq_ignore_ascii_case("owner") || name.contains(':') || secret_like(name)
                || name.encode_utf16().count() > 200 || (!name.to_lowercase().contains(&filter) && !uid.contains(&filter))
                || member_grant(t, &b.room, name)?.is_none()
            { continue; }
            rows.push(json!({"userId":uid,"name":name}));
            if rows.len() == 100 { break; }
        }
        Ok(json!({"people":rows}))
    })
}

fn flags(value: Option<Privacy>) -> Value {
    json!({"canReadAllGroupMessages":value.map(|p| p.read_all),
        "canJoinGroups":value.map(|p| p.join_groups),"hasTopicsEnabled":value.map(|p| p.topics)})
}

fn direct(host: &Host, state: &telegram::State, bot: &str, action: &str, r: &Value) -> Result<Value> {
    let absent = || if action == "state" { json!({"bots":[]}) } else { fail("not_connected") };
    let Some((binding,provider)) = config(host, bot)? else { return Ok(absent()) };
    let account = provider.account();
    if r.get("telegramBotId").or_else(|| r.get("replaceTelegramBotId")).is_some_and(|v| v != account) {
        return Ok(absent());
    }
    let (disabled,metadata) = saved(host, bot, account)?;
    if disabled && action != "connectToken" { return Ok(absent()); }
    let status = state.poll_state(bot, &binding.room, account)?;
    Ok(match action {
        "state" => {
            let mut entry = flags(metadata);
            entry["botId"] = json!(bot);
            entry["telegramBotId"] = json!(account);
            entry["pollState"] = json!(status);
            json!({"bots":[entry]})
        }
        "people" => people(host, &binding, r["query"].as_str().ok_or_else(invalid)?)?,
        // The private file supplies a member map. It cannot prove who claimed
        // a managed Bot, so no owner claim or claim code may be inferred.
        "claimState" => json!({"status":"unverified","telegramBotId":account}),
        "disconnect" => {
            save(host, &binding, account, None)?;
            state.control(bot,&binding.room,account,true)?;
            json!({"disconnected":true})
        }
        "retry" => if state.control(bot,&binding.room,account,false)? {
            json!({"retrying":true})
        } else { fail("not_connected") },
        "exportDiagnostics" => {
            let suffix = if account.len() > 3 { &account[account.len()-3..] } else { "" };
            let mut bundle = flags(metadata);
            bundle["schemaVersion"] = json!(1);
            bundle["maskedBotId"] = json!(format!("***{suffix}"));
            bundle["pollState"] = json!(status);
            bundle["pollingConflict"] = json!(status == "conflict");
            bundle["lastErrorKind"] = match status {
                "conflict" | "auth_error" | "unavailable" => json!(status),
                _ => Value::Null,
            };
            bundle
        }
        "checkPrivacy" | "connectToken" => {
            let verify = action == "connectToken";
            let check = if verify { Check::Verify } else { Check::Privacy };
            match provider.check_setup(check) {
                Ok(privacy) => {
                    let Some((current, fresh)) = config(host, bot)? else { return Ok(absent()) };
                    if current.room != binding.room || fresh.account() != account { return Ok(absent()); }
                    save(host, &binding, account, Some(privacy))?;
                    let mut data = flags(Some(privacy));
                    data["status"] = json!(if verify { "verified" } else { "ok" });
                    data["telegramBotId"] = json!(account);
                    data
                }
                Err(SetupError::WebhookConflict) if verify => fail("token_in_use"),
                Err(error) => fail(error.code()),
            }
        }
        _ => return Err(invalid()),
    })
}

pub(super) fn handle(host: &Host, q: &Value, state: &telegram::State) -> Result<Value> {
    let bot = q["bot"].as_str().filter(|s| s.len()==32 &&
        s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).ok_or_else(invalid)?;
    let request = &q["request"];
    let action = validate(request)?;
    if action == "disconnect" {
        host.bot_status(&super::owner(bot))?;
    } else {
        host.check_bot_start(bot)?;
    }
    let data = host.with_recovery(&format!("telegram-setup:{bot}"), || match action {
        "startPairing" | "pollPairing" | "cancelPairing" | "clearWebhookAndConnect" =>
            pairing::request(None, bot, request, crate::imports::now_ms()),
        _ => direct(host, state, bot, action, request),
    })?;
    Ok(json!({"panel":"telegram","data":data}))
}
