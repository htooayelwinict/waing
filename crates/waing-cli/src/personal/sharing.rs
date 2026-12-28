//! Local invitations and reviewed copies. Input is a single bounded stdin object.
use super::owner;
use waing_bots_wire::{ARCHIVE_HEX_LIMIT, PANEL_CHUNK};
use serde_json::{Value, json};

#[cfg(test)]
#[path = "sharing/tests.rs"]
mod tests;

fn digest(value: &Value) -> bool {
    value.as_str().is_some_and(|s| s.len() == 64
        && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
}

fn paired_id(value:&Value)->bool {
    value.as_str().is_some_and(|id| !id.is_empty() && id.len()<=128
        && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte,b'-'|b'_')))
}

fn request(mut q: Value) -> Result<(Value, Value), &'static str> {
    let fields = q.as_object_mut().ok_or("invalid_request")?;
    let bot = fields.remove("botId");
    let action = q["action"].as_str().ok_or("invalid_request")?;
    let allowed: &[&str] = match action {
        "teamShares.list" => &[],
        "teamShares.add" => &["emails","sendEmail"],
        "teamShares.remove" => &["shareId"],
        "teamShares.resend" => &["shareId","renewDeclined","sendEmail"],
        "proposal.review" => &["offerId","archiveHex"],
        "proposal.cancel" => &["offerId"],
        "proposal.confirm" => &["offerId","archiveHex","reviewDigest","confirm"],
        "proposal.pairedReview" | "proposal.pairedLookup" => &["offerId","destination"],
        "proposal.pairedConfirm" | "proposal.pairedAbandon" =>
            &["offerId","destination","reviewDigest","confirm"],
        "import.preview" => &["importId","agent","archiveHex"],
        "import.confirm" => &["importId","agent","archiveHex","reviewDigest","confirm"],
        _ => return Err("invalid_request"),
    };
    if q.as_object().unwrap().keys().any(|k| k != "action" && !allowed.contains(&k.as_str()))
        || q.get("sendEmail").is_some_and(|v| !v.is_boolean())
        || q.get("renewDeclined").is_some_and(|v| !v.is_boolean())
        || q.get("archiveHex").is_some_and(|v| !v.as_str().is_some_and(|s|
            !s.is_empty() && s.len() <= ARCHIVE_HEX_LIMIT && s.len() % 2 == 0
                && s.bytes().all(|b| b.is_ascii_hexdigit())))
        || (action.ends_with(".confirm") || matches!(action,"proposal.pairedConfirm"|"proposal.pairedAbandon"))
            && (q["confirm"] != true || !digest(&q["reviewDigest"]))
        || matches!(action,"proposal.pairedReview"|"proposal.pairedConfirm"|"proposal.pairedLookup"|"proposal.pairedAbandon")
            && (!paired_id(&q["offerId"]) || !paired_id(&q["destination"]))
    {
        return Err("invalid_request");
    }
    let target = if action.starts_with("import.") {
        if bot.is_some() || !q["agent"].is_string() || !q["archiveHex"].is_string()
            || !q["importId"].is_string() {
            return Err("invalid_request");
        }
        json!("")
    } else {
        bot.filter(owner::id).ok_or("invalid_request")?
    };
    Ok((target, q))
}

fn exact(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|m| m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)))
}

fn text(value: &Value) -> bool {
    value.as_str().is_some_and(|s| !s.chars().any(char::is_control))
}

fn shares(rows: &Value) -> bool {
    rows.as_array().is_some_and(|rows| rows.len() <= 50 && rows.iter().all(|s| {
        exact(s, &["shareId","kind","email","accepted","declined"])
            && owner::id(&s["shareId"]) && matches!(s["kind"].as_str(), Some("invite" | "account"))
            && (s["email"].is_null() || text(&s["email"]))
            && s["accepted"].is_boolean() && s["declined"].is_boolean()
    }))
}

fn package(data: &Value) -> bool {
    exact(data, &["name","purpose","agentHint","archiveSha256","files","skills","memory",
        "tools","schedulesOff","connectors","droppedKeys"])
        && ["name","purpose","agentHint"].iter().all(|k| text(&data[*k]))
        && digest(&data["archiveSha256"])
        && ["files","skills","memory","tools","schedulesOff","connectors","droppedKeys"]
            .iter().all(|k| data[*k].is_u64())
}

fn paired_result(q:&Value,data:&Value)->bool {
    exact(data,&["destination","state","botId"])
        && data["destination"]==q["destination"]
        && match data["state"].as_str() {
            Some("pending"|"abandoned")=>data["botId"].is_null(),
            Some("created"|"deleted")=>owner::id(&data["botId"]),
            _=>false,
        }
}

fn paired_review(q:&Value,data:&Value)->bool {
    exact(data,&["name","purpose","agent","expires","destination","state","reserved","reviewDigest"])
        && ["name","purpose","agent"].iter().all(|key| text(&data[*key]))
        && data["expires"].is_i64() && data["destination"]==q["destination"]
        && matches!(data["state"].as_str(),Some("pending"|"abandoned"|"created"|"deleted"))
        && data["reserved"].is_boolean() && digest(&data["reviewDigest"])
}

fn valid(q: &Value, data: &Value) -> bool {
    match q["action"].as_str() {
        Some("teamShares.list") => exact(data, &["shares"]) && shares(&data["shares"]),
        Some("teamShares.add") => exact(data, &["added","emailed"])
            && (data["emailed"] == false || (q["sendEmail"] == true && data["emailed"] == true)) && shares(&data["added"]),
        Some("teamShares.resend") => exact(data, &["shareId","emailed"])
            && (data["emailed"] == false || (q["sendEmail"] == true && data["emailed"] == true)) && owner::id(&data["shareId"]),
        Some("teamShares.remove") => exact(data, &["removed"]) && data["removed"].is_boolean(),
        Some("proposal.cancel") => exact(data, &["state"])
            && matches!(data["state"].as_str(), Some("cancelled" | "expired")),
        Some("proposal.review") => exact(data, &["name","purpose","agent","mascot","templateId",
            "expires","package","toolIds","reviewDigest","state","reserved"])
            && matches!(data["state"].as_str(), Some("open" | "created" | "cancelled" | "expired"))
            && data["expires"].is_i64() && data["reserved"].is_boolean()
            && ["name","purpose","agent"].iter().all(|k| text(&data[*k]))
            && (data["mascot"].is_null() || text(&data["mascot"]))
            && (if q.get("archiveHex").is_some() {
                text(&data["templateId"]) && package(&data["package"])
            } else { data["templateId"].is_null() && data["package"].is_null() })
            && data["toolIds"] == json!([]) && digest(&data["reviewDigest"]),
        Some("proposal.pairedReview") => paired_review(q,data),
        Some("proposal.pairedConfirm"|"proposal.pairedLookup"|"proposal.pairedAbandon") => paired_result(q,data),
        Some("import.preview") => exact(data, &["agent","package","toolIds","reviewDigest"])
            && data["agent"] == q["agent"] && package(&data["package"])
            && data["toolIds"] == json!([]) && digest(&data["reviewDigest"]),
        Some("import.confirm" | "proposal.confirm") => exact(data, &["botId","existing"])
            && owner::id(&data["botId"]) && data["existing"].is_boolean(),
        _ => false,
    }
}

/// Only the final reply can complete the original review or confirmation.
/// Never resend a part after a lost or ambiguous response.
fn exchange(mut q: Value, mut send: impl FnMut(&Value) -> Result<Value, &'static str>)
    -> Result<Value, &'static str>
{
    let data = if q["archiveHex"].as_str().is_some_and(|s| s.len() > PANEL_CHUNK) {
        let archive = q["archiveHex"].take();
        let hex = archive.as_str().ok_or("invalid_request")?;
        let transfer = owner::nonce()?;
        q["transfer"] = json!(transfer);
        q["total"] = json!(hex.len());
        let mut offset = 0;
        loop {
            let end = (offset + PANEL_CHUNK).min(hex.len());
            q["offset"] = json!(offset);
            q["archiveHex"] = json!(hex.get(offset..end).ok_or("invalid_request")?);
            let reply = send(&q)?;
            if end == hex.len() {
                break reply;
            }
            if reply != json!({"next":end,"transfer":transfer}) {
                return Err(owner::BAD);
            }
            offset = end;
        }
    } else {
        send(&q)?
    };
    valid(&q, &data).then_some(data).ok_or(owner::BAD)
}

pub(super) fn run() -> Result<Value, &'static str> {
    let input = owner::bounded_input(ARCHIVE_HEX_LIMIT + 65536).ok_or("invalid_request")?;
    let (bot, q) = request(input)?;
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = Some(view["host"]["instance"].as_str().ok_or(owner::BAD)?.to_owned());
    exchange(q, |part| client.panel(&json!({"panel":"sharing","bot":bot,
        "roster":view["roster_id"],"request":part})))
}
