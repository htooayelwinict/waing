//! Room answers are projections of trusted relay mail. The relay retains the full body.
use super::{Audience, Host, Result, access, db, fault, principal};
use rusqlite::{OptionalExtension, params};

/// The adapter supplies conversation and envelope fields from its local mail store.
/// Only the answer marker comes from the payload. Process in mailbox sequence order.
#[derive(Clone, Copy)]
pub struct RoomMail<'a> {
    pub home: bool,
    pub local_party: &'a str,
    pub environment: &'a str,
    pub to: &'a str,
    pub thread: &'a str,
    pub payload: Option<&'a str>,
    pub body: &'a str,
}

impl RoomMail<'_> {
    fn answer(&self) -> bool {
        self.payload
            .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
            .is_some_and(|v| {
                v.get("requestId").and_then(|id| id.as_str()) == Some(self.thread)
                    && v.get("botAnswer").is_some()
            })
    }
}

fn saved_answer(body: &str) -> &str {
    let mut units = 0;
    for (i, ch) in body.char_indices() {
        units += ch.len_utf16();
        if units > 64_000 {
            return &body[..i];
        }
    }
    body
}

// Unlinked group rooms use the current membership. Linked owner chats remain private.
fn room_scope(t: &rusqlite::Connection, room: &str, a: &Audience) -> Result<()> {
    crate::store::require_switch(t)?;
    control_scope(t, room, a).map(drop)
}

pub(super) fn control_scope(t: &rusqlite::Connection, room: &str, a: &Audience) -> Result<String> {
    access(t, room, principal(a)?)?;
    let bot: String = t
        .query_row("SELECT bot FROM rooms WHERE id=?", [room], |r| r.get(0))
        .map_err(db)?;
    super::prepare_owner_rooms(t, &bot)?;
    let allowed: bool = t
        .query_row(
            &format!(
                "{} SELECT EXISTS(SELECT 1 FROM owned
        WHERE id=?2 AND (chat IS NULL OR ?3))",
                super::OWNER_ROOMS
            ),
            params![bot, room, *a == Audience::Owner],
            |r| r.get(0),
        )
        .map_err(db)?;
    if !allowed {
        return Err(fault("denied"));
    }
    Ok(bot)
}

impl Host {
    /// Register the question before handing it to the remote member. A legacy
    /// target-only ask has no verified conversation and cannot receive mail.
    pub fn ask_remote_member(
        &self,
        room: &str,
        seq: i64,
        environment: &str,
        bot: &str,
        request: &str,
    ) -> Result<()> {
        if [room, environment, bot, request]
            .iter()
            .any(|id| id.trim().is_empty())
        {
            return Err(fault("invalid_argument"));
        }
        let target = format!("remote:{environment}:{bot}");
        self.lifecycle(|t| {
            room_scope(t, room, &Audience::Owner)?;
            let inserted = t
                .execute(
                    "INSERT INTO remote_asks(room,seq,target)
                SELECT room,seq,?3 FROM posts WHERE room=?1 AND seq=?2 AND NOT withdrawn
                ON CONFLICT DO NOTHING",
                    params![room, seq, target],
                )
                .map_err(db)?;
            if inserted == 0 {
                return Err(fault("request_mismatch"));
            }
            if t.execute(
                "INSERT INTO remote_requests(room,seq,target,environment,request)
                VALUES (?,?,?,?,?) ON CONFLICT DO NOTHING",
                params![room, seq, target, environment, request],
            )
            .map_err(db)?
                == 0
            {
                return Err(fault("request_mismatch"));
            }
            Ok(())
        })
    }

    /// Returns true only when the post changed. Stop cannot confirm a remote
    /// cancellation, so it never invalidates the conversation binding.
    pub fn collect_room_mail(&self, mail: RoomMail<'_>) -> Result<bool> {
        let Some(room) = mail.to.strip_prefix("bot-group-room:") else {
            return Ok(false);
        };
        if !mail.home || mail.local_party != mail.to || room.is_empty() {
            return Ok(false);
        }
        self.lifecycle(|t| {
            room_scope(t, room, &Audience::Owner)?;
            let pending = t.query_row(
                "SELECT m.seq,m.target FROM remote_requests m
                 JOIN remote_asks a USING(room,seq,target) JOIN posts p USING(room,seq)
                 WHERE m.room=? AND m.environment=? AND m.request=?
                   AND a.reply IS NULL AND NOT p.withdrawn",
                params![room, mail.environment, mail.thread],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            ).optional().map_err(db)?;
            let Some((seq, target)) = pending else { return Ok(false); };
            if !mail.answer() {
                let changed = t.execute(
                    "UPDATE remote_requests SET notice=1
                     WHERE room=? AND seq=? AND target=? AND NOT notice",
                    params![room, seq, target],
                ).map_err(db)?;
                return Ok(changed == 1);
            }
            let saved = saved_answer(mail.body);
            t.execute(
                "UPDATE remote_asks SET reply=? WHERE room=? AND seq=? AND target=?",
                params![saved, room, seq, target],
            ).map_err(db)?;
            t.execute(
                "UPDATE remote_requests SET notice=0,truncated=? WHERE room=? AND seq=? AND target=?",
                params![saved.len() < mail.body.len(), room, seq, target],
            ).map_err(db)?;
            Ok(true)
        })
    }

    /// Read the stored room copy and its truncation flag under current membership.
    pub fn room_answer(
        &self,
        room: &str,
        seq: i64,
        target: &str,
        a: &Audience,
    ) -> Result<Option<(String, bool)>> {
        self.lifecycle(|t| {
            room_scope(t, room, a)?;
            t.query_row(
                "SELECT reply,truncated FROM remote_asks JOIN remote_requests USING(room,seq,target)
                 JOIN posts USING(room,seq) WHERE room=? AND seq=? AND target=?
                   AND NOT withdrawn AND reply IS NOT NULL",
                params![room, seq, target],
                |r| Ok((r.get(0)?, r.get(1)?)),
            ).optional().map_err(db)
        })
    }
}
