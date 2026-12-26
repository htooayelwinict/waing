//! Telegram group addressing, following Orca's telegram-addressing and telegram-router.
use super::*;

/// Facts from a group message. Only the host knows whether the referenced
/// message or forum topic belongs to a conversation it actually admitted.
#[derive(Clone, Copy)]
pub struct GroupAddress {
    pub chat: i64,
    pub message: i64,
    pub topic: Option<i64>,
    pub reply: Option<i64>,
    pub addressed: bool,
    pub elsewhere: bool,
}

fn word(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_'
}

// Telegram offsets count UTF-16 code units even when Rust stores the text as UTF-8.
fn entity_mentions(text: &str, entities: &Value, target: &str) -> bool {
    let Some(items) = entities.as_array() else {
        return false;
    };
    let units: Vec<_> = text.encode_utf16().collect();
    let name: Vec<_> = target.encode_utf16().collect();
    items.iter().any(|item| {
        let (Some(start), Some(len)) = (item["offset"].as_u64(), item["length"].as_u64()) else {
            return false;
        };
        let Some(end) = start.checked_add(len).filter(|&n| n <= units.len() as u64) else {
            return false;
        };
        let span = &units[start as usize..end as usize];
        match item["type"].as_str() {
            Some("mention") => span == name,
            Some("bot_command") => span.ends_with(&name),
            _ => false,
        }
    })
}

fn mention(text: &str, name: &str, entities: &Value) -> (bool, String) {
    let target = format!("@{}", name.to_ascii_lowercase());
    let lower = text.to_ascii_lowercase();
    let mut found = entity_mentions(&lower, entities, &target);
    let mut kept = String::new();
    let mut start = 0;
    for (i, _) in lower.match_indices(&target) {
        let before = lower[..i].chars().next_back();
        let end = i + target.len();
        let after = lower[end..].chars().next();
        let command = lower[..i]
            .split_whitespace()
            .next_back()
            .and_then(|s| s.strip_prefix('/'))
            .is_some_and(|s| !s.is_empty() && s.chars().all(word));
        if (!before.is_some_and(word) || command) && !after.is_some_and(word) {
            found = true;
            if before.is_none_or(char::is_whitespace)
                && after.is_none_or(|c| c.is_whitespace() || ".,!?:;".contains(c))
            {
                kept.push_str(&text[start..i]);
                start = end;
            }
        }
    }
    kept.push_str(&text[start..]);
    let stripped = kept.trim();
    (
        found,
        if stripped.is_empty() {
            text.trim()
        } else {
            stripped
        }
        .into(),
    )
}

impl Telegram {
    pub(super) fn username(&self) -> Result<String, PollError> {
        let (status, body) = self
            .call("getMe", &json!({}), Duration::from_secs(15))
            .map_err(|_| PollError::Unavailable)?;
        let user = &body["result"];
        if status == 401 {
            return Err(PollError::Unauthorized);
        }
        if status == 429 {
            return Err(rate_limited(&body));
        }
        if status != 200 || body["ok"] != true {
            return Err(PollError::Unavailable);
        }
        if user["is_bot"] != true
            || !user["id"]
                .as_i64()
                .is_some_and(|n| n.to_string() == self.bot)
        {
            return Err(PollError::Unauthorized);
        }
        user["username"]
            .as_str()
            .filter(|s| !s.is_empty() && s.chars().all(word))
            .map(str::to_owned)
            .ok_or(PollError::Unavailable)
    }

    pub(super) fn address(
        &self,
        raw: &Value,
        inbound: &mut Inbound,
        name: Option<&str>,
    ) -> Option<GroupAddress> {
        let chat = raw["chat"]["id"].as_i64().filter(|n| *n < 0)?;
        let message = raw["message_id"].as_i64().filter(|n| *n > 0)?;
        let forum = raw["chat"]["is_forum"] == true;
        let thread = raw["message_thread_id"].as_i64();
        let topic = thread.filter(|n| forum && *n > 1);
        let quoted = &raw["reply_to_message"];
        let reply = quoted["message_id"].as_i64().filter(|n| {
            *n > 0
                && quoted["chat"]["id"].as_i64().is_none_or(|id| id == chat)
                && !((forum || raw["is_topic_message"] == true) && Some(*n) == thread)
        });
        let from = reply.and_then(|_| quoted["from"]["id"].as_i64());
        let to_bot = from.is_some_and(|id| id.to_string() == self.bot);
        let mut mentioned = false;
        let elsewhere = inbound
            .text
            .trim_start()
            .strip_prefix('@')
            .and_then(|s| s.chars().next())
            .is_some_and(word);
        if let Some(name) = name {
            (mentioned, inbound.text) = mention(&inbound.text, name, &raw["entities"]);
        }
        inbound.thread = match topic {
            Some(t) => format!("{chat}/{t}"),
            None => format!("{chat}#{message}"),
        };
        Some(GroupAddress {
            chat,
            message,
            topic,
            reply,
            addressed: to_bot || mentioned,
            elsewhere: !to_bot && (from.is_some() || elsewhere),
        })
    }
}
