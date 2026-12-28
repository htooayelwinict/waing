//! Local owner actions after the roster handshake. Team sign-in, invite delivery,
//! account resolution and remote proposal reservations stay with their authorities.
use crate::{
    Host, Result, fault, groups::{db, secret_like},
    imports::{self, Choice, Expected, Imported, Preview, now_ms, sha256, url_safe_id},
    sharing::{MAX_SHARES, Share, ShareKind}, turns::Audience::Owner,
};
use serde_json::{Value, json};

pub(crate) mod transfer;

#[cfg(test)]
mod tests;

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }

fn id(value: &Value) -> Result<&str> {
    value.as_str().filter(|s| url_safe_id(s, 64)).ok_or_else(invalid)
}

fn public(text: &str) -> bool {
    !secret_like(text) && !text.chars().any(char::is_control)
}

fn share(row: Share) -> Value {
    let kind = match row.kind { ShareKind::Invite => "invite", ShareKind::Account => "account" };
    json!({"shareId":row.share_id,"kind":kind,"email":public(&row.email).then_some(row.email),
        "accepted":row.accepted_at.is_some(),"declined":row.declined_at.is_some()})
}

fn team(host: &Host, bot: &str, action: &str, q: &Value) -> Result<Value> {
    match action {
        "teamShares.list" => {
            let rows = host.shares(&Owner, bot)?;
            Ok(json!({"shares":rows.into_iter().map(share).collect::<Vec<_>>()}))
        }
        "teamShares.add" => {
            let entries = q["emails"].as_array().filter(|a| (1..=MAX_SHARES).contains(&a.len()))
                .ok_or_else(invalid)?;
            let emails = entries.iter().map(|v| {
                v.as_str().filter(|s| public(s)).ok_or_else(|| fault("invalid_email"))
            }).collect::<Result<Vec<_>>>()?;
            let binding = host.invitation_binding();
            let added = host.share_add(&Owner, bot, &emails, now_ms())?;
            let emailed = q["sendEmail"] == true && host.mail_invitations(binding,bot,
                &added.iter().map(|row| row.share_id.as_str()).collect::<Vec<_>>());
            Ok(json!({"added":added.into_iter().map(share).collect::<Vec<_>>(),"emailed":emailed}))
        }
        "teamShares.resend" => {
            let expected = match q.get("renewDeclined") {
                None | Some(Value::Bool(false)) => ShareKind::Invite,
                Some(Value::Bool(true)) => ShareKind::Account,
                _ => return Err(invalid()),
            };
            let binding = host.invitation_binding();
            let renewed = host.share_resend(&Owner, bot, id(&q["shareId"])?, now_ms(), expected)?;
            let emailed = q["sendEmail"] == true && host.mail_invitations(binding,bot,&[&renewed]);
            Ok(json!({"shareId":renewed,"emailed":emailed}))
        }
        "teamShares.remove" => {
            let removed = host.share_remove_and_revoke(&Owner, bot, id(&q["shareId"])?)?;
            Ok(json!({"removed":removed}))
        }
        _ => Err(invalid()),
    }
}

// Decode one bounded frame. Neither side opens a caller-supplied path.
fn archive(value: &Value) -> Result<Vec<u8>> {
    let hex = value.as_str().filter(|s| !s.is_empty() && s.len() <= waing_bots_wire::MAX_BODY
        && s.len() % 2 == 0 && s.is_ascii()).ok_or_else(invalid)?;
    hex.as_bytes().chunks_exact(2).map(|pair| {
        let high = (pair[0] as char).to_digit(16).ok_or_else(invalid)?;
        let low = (pair[1] as char).to_digit(16).ok_or_else(invalid)?;
        Ok((high * 16 + low) as u8)
    }).collect()
}

fn package(p: &Preview) -> Result<Value> {
    if !public(&p.name) || !public(&p.purpose) {
        return Err(fault("package_secret"));
    }
    // No archive contents, tool URLs, setup notes, home paths or header names.
    Ok(json!({"name":p.name,"purpose":p.purpose,"agentHint":p.agent_hint,
        "archiveSha256":p.archive_sha256,"files":p.files.len(),"skills":p.skills.len(),
        "memory":p.memory.len(),"tools":p.tools.len(),"schedulesOff":p.schedules.len(),
        "connectors":p.connectors.len(),"droppedKeys":p.dropped_keys.len()}))
}

fn digest(value: &Value) -> String {
    sha256(waing_bots_wire::canonical(value).as_bytes())
}

// The import journal identifies bytes and the proposal journal identifies a card.
// Keep the remaining reviewed choices stable across retries, including a template's
// bytes and the recipient's selected agent. Store only digests, never the archive.
fn bind(host: &Host, key: &str, reviewed: &str, q: &Value) -> Result<()> {
    if q["confirm"] != true { return Err(invalid()); }
    if q["reviewDigest"] != reviewed {
        return Err(fault(if q["action"] == "proposal.confirm" {
            "proposal_changed"
        } else { "package_changed" }));
    }
    host.with_tables(
        "CREATE TABLE IF NOT EXISTS owner_share_confirmations(
         operation TEXT PRIMARY KEY, digest TEXT NOT NULL);",
        |t| {
            crate::store::require_switch(t)?;
            t.execute("INSERT OR IGNORE INTO owner_share_confirmations VALUES(?,?)",
                [key, reviewed]).map_err(db)?;
            let saved: String = t.query_row(
                "SELECT digest FROM owner_share_confirmations WHERE operation=?",
                [key], |r| r.get(0),
            ).map_err(db)?;
            if saved != reviewed { return Err(fault("import_conflict")); }
            Ok(())
        },
    )
}

fn made(result: Imported) -> Value {
    json!({"botId":result.bot,"existing":result.existing})
}

fn import(host: &Host, q: &Value, bytes: Vec<u8>) -> Result<Value> {
    let operation = id(&q["importId"])?;
    let agent = q["agent"].as_str().filter(|s| imports::AGENTS.contains(s))
        .ok_or_else(|| fault("invalid_agent"))?;
    let expected = Expected::default();
    let p = imports::preview(&bytes, &expected)?;
    let mut review = json!({"agent":agent,"package":package(&p)?,"toolIds":[]});
    let key = digest(&json!(["owner-import",host.roster_id,operation]));
    let reviewed = digest(&json!([key,review]));
    if q["action"] == "import.preview" {
        review["reviewDigest"] = json!(reviewed);
        return Ok(review);
    }
    bind(host, &key, &reviewed, q)?;
    host.import_package(&Owner, &key, &bytes, &expected, &p.archive_sha256,
        &Choice { agent, tool_ids:&[] }).map(made)
}

fn proposal(host: &Host, bot: &str, q: &Value, bytes: Option<Vec<u8>>) -> Result<Value> {
    let offer = id(&q["offerId"])?;
    if q["action"] == "proposal.cancel" {
        host.cancel_offer(&Owner, bot, offer)?;
        return Ok(json!({"state":host.offer(&Owner, bot, offer)?.state}));
    }
    let card = host.offer(&Owner, bot, offer)?;
    if !public(&card.name) || !public(&card.purpose)
        || !crate::session_adapter::known_choice(&card.agent)
        || card.template.as_deref().is_some_and(|s| !public(s))
    {
        return Err(invalid());
    }
    let summary = match (card.template.as_deref(), bytes.as_deref()) {
        (None, None) => Value::Null,
        (Some(template), Some(archive)) => {
            let p = imports::preview(archive, &Expected::default())?;
            if p.package_id != template || p.name != card.name {
                return Err(fault("package_identity_mismatch"));
            }
            package(&p)?
        }
        (Some(_), None) => return Err(fault("package_required")),
        (None, Some(_)) => return Err(fault("package_identity_mismatch")),
    };
    let mut review = json!({"name":card.name,"purpose":card.purpose,"agent":card.agent,
        "mascot":card.mascot,"templateId":card.template,"expires":card.expires,
        "package":summary,"toolIds":[]});
    let key = digest(&json!(["owner-proposal",host.roster_id,bot,offer]));
    let reviewed = digest(&json!([key,card.digest,review]));
    if q["action"] == "proposal.review" {
        review["reviewDigest"] = json!(reviewed);
        review["state"] = json!(card.state);
        review["reserved"] = json!(card.reserved_for.is_some());
        return Ok(review);
    }
    if card.reserved_for.is_some() { return Err(fault("offer_reserved")); }
    bind(host, &key, &reviewed, q)?;
    host.confirm_owner_offer(&Owner, bot, offer, &card.digest, bytes.as_deref()).map(made)
}

pub(super) fn handle(host: &Host, panel: &Value) -> Result<Value> {
    let bot = panel["bot"].as_str().ok_or_else(invalid)?;
    let q = &panel["request"];
    let action = q["action"].as_str().ok_or_else(invalid)?;
    let fields: &[&str] = match action {
        "teamShares.list" => &[],
        "teamShares.add" => &["emails","sendEmail"],
        "teamShares.remove" => &["shareId"],
        "teamShares.resend" => &["shareId","renewDeclined","sendEmail"],
        "proposal.pairedReview" | "proposal.pairedLookup" => &["offerId","destination"],
        "proposal.pairedConfirm" | "proposal.pairedAbandon" => &["offerId","destination","reviewDigest","confirm"],
        "proposal.review" => &["offerId","archiveHex"],
        "proposal.cancel" => &["offerId"],
        "proposal.confirm" => &["offerId","archiveHex","reviewDigest","confirm"],
        "import.preview" => &["importId","agent","archiveHex"],
        "import.confirm" => &["importId","agent","archiveHex","reviewDigest","confirm"],
        _ => return Err(invalid()),
    };
    if q.get("sendEmail").is_some_and(|v| !v.is_boolean()) { return Err(invalid()); }
    let parts=fields.contains(&"archiveHex") && q.get("transfer").is_some();
    if q.as_object().is_none_or(|m| m.keys().any(|k| k != "action" && !fields.contains(&k.as_str())
        && !(parts && matches!(k.as_str(),"transfer"|"offset"|"total")))) {
        return Err(invalid());
    }
    if action.starts_with("import.") {
        if !bot.is_empty() { return Err(invalid()); }
        {
            let db = host.connection()?;
            crate::store::require_switch(&db)?;
        }
    } else {
        let status = host.bot_status(&super::owner(bot))?;
        if !matches!(action, "teamShares.remove" | "proposal.cancel") {
            if !status.enabled { return Err(fault("bots_disabled")); }
            if status.paused && matches!(action, "teamShares.add" | "teamShares.resend" | "proposal.confirm" | "proposal.pairedConfirm") {
                return Err(fault("bot_paused"));
            }
        }
    }
    let bytes=if parts{
        match transfer::push(host,bot,q)?{
            transfer::Part::More(data)=>return Ok(json!({"panel":"sharing","data":data})),
            transfer::Part::Complete(bytes)=>Some(bytes),
        }
    }else{q.get("archiveHex").map(archive).transpose()?};
    let data=if action.starts_with("import."){
        import(host,q,bytes.ok_or_else(invalid)?)?
    }else if action.starts_with("teamShares."){team(host,bot,action,q)?}
    else if action.starts_with("proposal.paired"){paired(host,bot,action,q)?}
    else{proposal(host,bot,q,bytes)?
    };
    Ok(json!({"panel":"sharing","data":data}))
}

fn paired(host:&Host,bot:&str,action:&str,q:&Value)->Result<Value> {
    use crate::proposals::OfferResult;
    let offer=id(&q["offerId"])?;
    let destination=q["destination"].as_str().filter(|v|url_safe_id(v,128)).ok_or_else(invalid)?;
    let peer=host.offer_peer(destination)?;
    let review=host.review_paired_offer(&Owner,bot,offer,&peer)?;
    let card=&review.card;
    if card.template.is_some() || card.mascot.is_some() {return Err(fault("package_required"));}
    if !public(&card.name) || !public(&card.purpose) || !crate::session_adapter::known_choice(&card.agent) {
        return Err(invalid());
    }
    let token=digest(&json!(["paired",host.roster_id,bot,offer,review.source,destination,
        peer.nonce,card.digest,card.state,review.pending.as_ref().map(|r|(&r.attempt,&r.digest))]));
    if action=="proposal.pairedReview" {
        return Ok(json!({"name":card.name,"purpose":card.purpose,"agent":card.agent,
            "expires":card.expires,"destination":destination,"state":card.state,
            "reserved":review.pending.is_some(),"reviewDigest":token}));
    }
    if action!="proposal.pairedLookup" && (q["confirm"]!=true || q["reviewDigest"]!=token) {
        return Err(fault("proposal_changed"));
    }
    let abandon=action=="proposal.pairedAbandon";
    let outcome=if action=="proposal.pairedConfirm" {
        host.confirm_paired_offer(&Owner,&review,&peer)?
    } else {
        let pending=review.pending.as_ref().ok_or_else(||fault("offer_missing"))?;
        host.reconcile_paired_offer(&Owner,pending,&peer,abandon)?
    };
    let (state,created)=match outcome.map(|r|r.result) {
        Some(OfferResult::Created(id))=>("created",Some(id)),
        Some(OfferResult::Deleted(id))=>("deleted",Some(id)),
        Some(OfferResult::Abandoned)=>("abandoned",None),
        None if abandon=>("abandoned",None),
        None=>("pending",None),
    };
    Ok(json!({"destination":destination,"state":state,"botId":created}))
}
