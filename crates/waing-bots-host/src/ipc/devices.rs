//! Device and account administration after the local owner handshake.
//! Pairing proofs, key offers and remote actions never cross this panel.
use crate::{Host, Result, fault, turns::Audience::Owner};
use serde_json::{Value,json};
use sha2::{Digest,Sha256};

#[cfg(test)]
mod tests;

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }

fn id(v: &Value) -> Result<&str> {
    v.as_str().filter(|s| !s.trim().is_empty() && s.len()<=256
        && !s.chars().any(char::is_control)).ok_or_else(invalid)
}

pub(super) fn handle(host: &Host, panel: &Value) -> Result<Value> {
    let bot = id(&panel["bot"])?;
    let q = &panel["request"];
    let action = q["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "list" => &["cursor"],
        "revoke" => &["deviceId"],
        "rosters" => &["scope","cursor","environmentId","refresh"],
        "shares" => &["scope","cursor"],
        "accept" | "decline" => &["scope","shareId"],
        "forgetPhone" => &["scope","phoneId"],
        _ => return Err(invalid()),
    };
    if q.as_object().is_none_or(|m| m.keys().any(|k| k!="action" && !fields.contains(&k.as_str())))
        || q.get("refresh").is_some_and(|v|!v.is_boolean())
        || fields.contains(&"scope") && q["scope"]!="account"
    {
        return Err(invalid());
    }
    let cursor = q.get("cursor").map(id).transpose()?;
    let status = host.bot_status(&super::owner(bot))?;
    if !status.enabled && !matches!(action,"revoke"|"forgetPhone") {
        return Err(fault("bots_disabled"));
    }
    let mut data = match action {
        "list" => json!({"botId":bot,"devices":host.device_list(&Owner,bot)?}),
        "revoke" => json!({"revoked":host.device_revoke(&Owner,bot,id(&q["deviceId"])?)?}),
        "rosters" if q["refresh"]==true => {
            if status.paused { return Err(fault("bot_paused")); }
            host.refresh_owner_machines(bot,q.get("environmentId").map(id).transpose()?)?
        }
        "rosters" => host.device_rosters(&Owner,q.get("environmentId").map(id).transpose()?)?,
        "shares" => host.device_shares(&Owner)?,
        "accept" | "decline" => json!({"answered":host.device_answer(
            &Owner,id(&q["shareId"])?,action=="accept")?}),
        "forgetPhone" => json!({"forgotten":host.device_forget(&Owner,id(&q["phoneId"])?)?}),
        _ => return Err(invalid()),
    };
    if fields.contains(&"scope") { data["scope"] = json!("account"); }
    if fields.contains(&"cursor") {
        // A cursor identifies one public snapshot, never a capability. On
        // loss, compaction or change return the complete fresh projection.
        let content = waing_bots_wire::canonical(&json!([host.roster_id,bot,action,q["environmentId"],data]));
        let next = format!("{:x}", Sha256::digest(content.as_bytes()));
        data["reset"] = json!(cursor != Some(next.as_str()));
        data["cursor"] = json!(next);
    }
    Ok(json!({"panel":"devices","data":data}))
}
