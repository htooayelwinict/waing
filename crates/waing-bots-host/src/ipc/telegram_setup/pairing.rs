//! Managed setup is available only to an installed private pairing client.
//! It alone can hold the single-use handoff or claim an owner. No relay is
//! configured by the personal distribution.
use super::*;
use std::collections::HashMap;

pub(super) struct Ticket {
    pub id: String,
    pub expires: i64,
}

pub(super) enum Redemption {
    Pending,
    Expired,
    Ready,
}

pub(super) trait Client {
    fn start(&mut self, bot: &str, replace: Option<&str>) -> Result<Ticket>;
    /// On Ready, cache the handoff privately until finish or forget.
    fn poll(&mut self, id: &str) -> Result<Redemption>;
    /// Recheck the owning account and replacement at commit. The returned
    /// identifier is the verified public numeric Telegram bot ID.
    fn finish(&mut self, bot: &str, id: &str, check: Check) -> std::result::Result<String, SetupError>;
    fn forget(&mut self, id: &str);
}

struct Entry {
    bot: String,
    expires: i64,
    redeemed: bool,
    conflict: bool,
}

#[derive(Default)]
pub(super) struct Sessions(HashMap<String, Entry>);

pub(super) fn request(
    bound: Option<(&mut Sessions, &mut dyn Client)>, bot: &str, r: &Value, now: i64,
) -> Result<Value> {
    let Some((sessions,client)) = bound else { return Ok(fail("managed_pairing_unavailable")) };
    let action = r["action"].as_str().ok_or_else(invalid)?;
    sessions.0.retain(|id, entry| {
        if entry.expires > now { return true; }
        client.forget(id);
        false
    });
    if action == "startPairing" {
        let ticket = client.start(bot, r["replaceTelegramBotId"].as_str())?;
        if !(1..=256).contains(&ticket.id.len()) || !ticket.id.bytes().all(|b|
            b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) || ticket.expires <= now
            || sessions.0.contains_key(&ticket.id)
        {
            return Err(invalid());
        }
        sessions.0.insert(ticket.id.clone(), Entry {
            bot:bot.into(),expires:ticket.expires,redeemed:false,conflict:false,
        });
        return Ok(json!({"pairingId":ticket.id,"expiresAt":ticket.expires}));
    }
    let id = r["pairingId"].as_str().ok_or_else(invalid)?;
    let Some(entry) = sessions.0.get_mut(id).filter(|entry| entry.bot == bot) else {
        return Ok(json!({"status":"expired"}));
    };
    if action == "cancelPairing" {
        sessions.0.remove(id);
        client.forget(id);
        return Ok(json!({"status":"canceled"}));
    }
    let check = match action {
        "clearWebhookAndConnect" if entry.conflict && r["approve"] == true => Check::ClearWebhook,
        "clearWebhookAndConnect" => return Ok(json!({"status":"expired"})),
        "pollPairing" if entry.conflict => return Ok(json!({"status":"webhook_conflict"})),
        "pollPairing" => Check::Verify,
        _ => return Err(invalid()),
    };
    if !entry.redeemed {
        match client.poll(id)? {
            Redemption::Pending => return Ok(json!({"status":"pending","expiresAt":entry.expires})),
            Redemption::Expired => {
                sessions.0.remove(id);
                client.forget(id);
                return Ok(json!({"status":"expired"}));
            }
            Redemption::Ready => entry.redeemed = true,
        }
    }
    let data = match client.finish(bot, id, check) {
        Ok(account) if numeric(&account) => json!({"status":"connected","telegramBotId":account}),
        Ok(_) | Err(SetupError::Unauthorized) => fail("unauthorized"),
        Err(SetupError::WebhookConflict) => {
            entry.conflict = true;
            return Ok(json!({"status":"webhook_conflict"}));
        }
        Err(error) => {
            // An uncertain clear must be rechecked before asking to clear again.
            if error == SetupError::Uncertain { entry.conflict = false; }
            return Ok(fail(error.code()));
        }
    };
    sessions.0.remove(id);
    client.forget(id);
    Ok(data)
}
