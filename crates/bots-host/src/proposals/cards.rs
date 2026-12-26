//! Local bots.createOffer. The existing reviewed proposal and status card
//! share one transaction. Acceptance stays with the owner-only offer path.
use super::{DDL, Host, MAX_LIFETIME_MS, Proposal, db};
use crate::{
    Result, identity::pick_mascot, imports::cards::{CardCall, invalid, line},
    session_adapter::known_choice, supervisor::Supervisor,
};
use serde_json::{Value, json};

impl Supervisor {
    /// None means the name is already taken. No proposal or card was written.
    /// Reject fields that the existing proposal journal cannot bind to review.
    pub fn create_offer_card(
        &self,
        call: &CardCall<'_>,
        input: &Value,
        now: i64,
    ) -> Result<Option<Value>> {
        let fields = input.as_object().ok_or_else(invalid)?;
        if fields.keys().any(|key| !matches!(key.as_str(), "name" | "purpose" | "agent" | "templateId")) {
            return Err(invalid());
        }
        let name = line(&input["name"], 64)?;
        let purpose = line(&input["purpose"], 1000)?;
        let template = input.get("templateId").map(|v| line(v, 64)).transpose()?;
        let agent = input.get("agent").map(|v| line(v, 64)).transpose()?;
        let proposer = &call.actor.bot;
        self.append_card(call, "bot-create-offer", input, |t, id| {
            let mut names = t.prepare("SELECT name FROM bots").map_err(db)?;
            let wanted = name.to_lowercase();
            for current in names.query_map([], |row| row.get::<_, String>(0)).map_err(db)? {
                if current.map_err(db)?.to_lowercase() == wanted {
                    return Ok(None);
                }
            }
            drop(names);
            let (sender, default): (String, String) = t.query_row(
                "SELECT b.name,coalesce(l.agent,c.agent) FROM bots b
                 JOIN bot_chats c ON c.bot=b.id LEFT JOIN bot_launch l ON l.bot=b.id
                 WHERE c.id=? AND b.id=?",
                [&call.attempt.session, proposer], |row| Ok((row.get(0)?,row.get(1)?)),
            ).map_err(db)?;
            let look = pick_mascot(None, usize::from_str_radix(&id[..4], 16).map_err(|_| invalid())?);
            let mascot = look.strip_prefix("mascot:").ok_or_else(invalid)?;
            let mut proposal = Proposal {
                name, purpose, template, agent, mascot: Some(mascot),
                expires: now.checked_add(MAX_LIFETIME_MS).ok_or_else(invalid)?,
            };
            Host::validate_proposal(id, &proposal, now)?;
            // An omitted agent inherits the host's own choice, including the
            // personal executor. It is pinned in the reviewed proposal digest.
            if agent.is_none() {
                if !known_choice(&default) {
                    return Err(invalid());
                }
                proposal.agent = Some(&default);
            }
            t.execute_batch(DDL).map_err(db)?;
            Host::propose_in(t, proposer, id, &proposal, now)?;
            let mut details = json!({"name":name,"purpose":purpose,"mascot":mascot});
            if let Some(template) = template {
                details["templateId"] = json!(template);
            }
            let mut text = format!("{sender} suggests a new bot, {name}: {purpose}");
            let field = if let Some(agent) = agent {
                details["agent"] = json!(agent);
                text.push_str(&format!(" It would run on {agent}."));
                "botCreateOfferWithAgent"
            } else {
                "botCreateOffer"
            };
            text.push_str(" Review it before creating it.");
            let mut body = json!({"kind":"status","presentation":"bot-create-offer","text":text});
            body[field] = json!({"botId":proposer,"offerId":id,"offeredAt":now,"proposal":details});
            Ok(Some(body))
        })
    }
}
