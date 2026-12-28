//! Bounded Telegram reply links. Admission and confirmed delivery update the
//! index in their existing transactions. No message text or usernames are kept.
use crate::{Result, groups::db, ingress::Event, provider_routing::stream};
use rusqlite::{OptionalExtension, Transaction, params};

pub(crate) fn admit(t: &Transaction, e: &Event, reply: i64) -> Result<()> {
    if e.actor.origin != "telegram" || !e.thread.starts_with('-') {
        return Ok(());
    }
    let Some((chat, _)) = e.thread.split_once(['#', '/']) else {
        return Ok(());
    };
    if !e.id.split_once(':').is_some_and(|(c, _)| c == chat) {
        return Ok(());
    }
    let scope = stream(e);
    let fresh: bool = t
        .query_row(
            "SELECT NOT EXISTS(SELECT 1 FROM telegram_links WHERE stream=? AND thread=?)",
            params![scope, e.thread],
            |r| r.get(0),
        )
        .map_err(db)?;
    link(t, &scope, e.thread, e.id, reply)?;
    if fresh {
        t.execute(
            "DELETE FROM telegram_links WHERE stream=?1 AND thread IN (
                SELECT thread FROM telegram_links WHERE stream=?1 GROUP BY thread
                ORDER BY max(id) DESC LIMIT -1 OFFSET 1000)",
            [&scope],
        )
        .map_err(db)?;
    }
    Ok(())
}

fn link(t: &Transaction, scope: &str, thread: &str, message: &str, reply: i64) -> Result<()> {
    t.execute(
        "INSERT OR IGNORE INTO telegram_links(stream,thread,message,reply) VALUES(?,?,?,?)",
        params![scope, thread, message, reply],
    )
    .map_err(db)?;
    t.execute(
        "DELETE FROM telegram_links WHERE id IN (
           SELECT id FROM telegram_links WHERE stream=? AND thread=?
           ORDER BY id DESC LIMIT -1 OFFSET 200)",
        params![scope, thread],
    )
    .map_err(db)?;
    Ok(())
}

pub(crate) fn delivered(t: &Transaction, reply: i64, receipt: &str) -> Result<()> {
    if !receipt.starts_with('-') {
        return Ok(());
    }
    // A late receipt must not recreate an evicted conversation.
    let prior: Option<(String, String)> = t
        .query_row(
            "SELECT stream,thread FROM telegram_links WHERE reply=? LIMIT 1",
            [reply],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()
        .map_err(db)?;
    if let Some((scope, thread)) = prior {
        link(t, &scope, &thread, receipt, reply)?;
    }
    Ok(())
}

/// Find a live thread by its own target (topic or chain root), or by a quoted
/// message. Keep both lookups indexed even when a stream has 200,000 links.
pub(crate) fn lookup(
    t: &Transaction,
    e: &Event,
    target: &str,
    quote: Option<(i64, i64)>,
) -> Result<Option<String>> {
    t.query_row(
        "SELECT l.thread FROM telegram_links l JOIN bot_replies r ON r.id=l.reply
         JOIN rooms room ON room.id=r.room AND room.bot=r.bot AND r.seq>room.cutoff
         JOIN members m ON m.room=r.room AND m.actor=r.person
             AND m.active=1 AND m.epoch=r.grant_revision
         WHERE r.room=?2 AND r.bot=?3 AND l.id IN (
           SELECT id FROM telegram_links WHERE stream=?1 AND thread=?4
           UNION ALL
           SELECT id FROM telegram_links WHERE stream=?1 AND message=?5 AND thread GLOB ?6
         ) ORDER BY l.id DESC LIMIT 1",
        params![
            stream(e),
            e.room,
            e.actor.bot,
            target,
            quote.map(|(chat, id)| format!("{chat}:{id}")),
            quote.map(|(chat, _)| format!("{chat}#*"))
        ],
        |r| r.get(0),
    )
    .optional()
    .map_err(db)
}
