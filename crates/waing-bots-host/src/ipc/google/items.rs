//! The occurrence, board receipt and cursor share a single transaction.
//! Only watches enrolled by the local owner can write to the pinned Home.
use super::*;
use crate::schedules::Admission;
use waing_bots_transport::Update;

pub(super) fn tables(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch("
        CREATE TABLE IF NOT EXISTS gmail_retry_holds(account TEXT PRIMARY KEY,deadline INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS inbox_rules(id TEXT PRIMARY KEY,bot TEXT NOT NULL,
            home TEXT NOT NULL,account TEXT NOT NULL,sender TEXT NOT NULL,since INTEGER NOT NULL,
            revision INTEGER NOT NULL,owner TEXT NOT NULL,state TEXT NOT NULL,checked INTEGER NOT NULL,
            attempts INTEGER NOT NULL,next INTEGER NOT NULL,access INTEGER NOT NULL,generation INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS inbox_recovery(rule TEXT,at INTEGER,prior INTEGER,current INTEGER,kind TEXT);
        CREATE TABLE IF NOT EXISTS inbox_items(rule TEXT,run INTEGER UNIQUE,item TEXT UNIQUE,
            events INTEGER NOT NULL,PRIMARY KEY(rule,run));
        CREATE TABLE IF NOT EXISTS inbox_threads(item TEXT PRIMARY KEY,thread TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS inbox_actions(rule TEXT,event TEXT,run INTEGER,
            disposition TEXT NOT NULL,reference TEXT NOT NULL,revision INTEGER NOT NULL,
            PRIMARY KEY(rule,event));").map_err(db)
}

pub(super) fn record_action(
    t: &Transaction<'_>,
    rule: &str,
    event: &str,
    admission: &Admission,
    input: &Update,
) -> Result<()> {
    tables(t)?;
    let Some((bot, home, account, sender, revision, owner, state)) = t
        .query_row(
            "SELECT bot,home,account,sender,revision,owner,state FROM inbox_rules WHERE id=?",
            [rule],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
    else {
        return Ok(());
    };
    let msg = input.message.as_ref().ok_or_else(invalid)?;
    if state != "watching"
        || msg.sender.as_ref().map(|s| s.id.as_str()) != Some(sender.as_str())
        || msg.event.len() > 1024
    {
        return Err(stale());
    }
    let (run, kind) = match *admission {
        Admission::Launch(n) => (Some(n), "created"),
        Admission::Joined(n) => (Some(n), "joined"),
        Admission::Missed(n) => (Some(n), "missed"),
        Admission::Nothing => (None, "ineligible"),
        Admission::Known(n) => {
            return if t
                .prepare("SELECT 1 FROM inbox_actions WHERE rule=? AND event=? AND run=?")
                .and_then(|mut q| q.exists(params![rule, event, n]))
                .map_err(db)?
            {
                Ok(())
            } else {
                Err(stale())
            };
        }
    };
    if let Some(n) = run {
        let dest =
            sha256(waing_bots_wire::canonical(&json!([bot, "gmail", account, account])).as_bytes());
        if !t
            .prepare(
                "SELECT 1 FROM google_occurrences WHERE rule=? AND event=? AND run=? AND bot=?
            AND source='gmail' AND destination=? AND revision=? AND owner_instance=?",
            )
            .and_then(|mut q| q.exists(params![rule, event, n, bot, dest, revision, owner]))
            .map_err(db)?
        {
            return Err(stale());
        }
        if !matches!(admission, Admission::Missed(_)) {
            let digest = sha256(
                waing_bots_wire::canonical(&json!(["inbox", rule, n, bot, home])).as_bytes(),
            );
            let item = &digest[..32];
            if msg.thread.is_empty() || msg.thread.len() > 1024 {
                return Err(invalid());
            }
            t.execute(
                "INSERT OR IGNORE INTO inbox_threads VALUES(?,?)",
                params![item, msg.thread],
            )
            .map_err(db)?;
            if !t
                .prepare("SELECT 1 FROM inbox_threads WHERE item=? AND thread=?")
                .and_then(|mut q| q.exists(params![item, msg.thread]))
                .map_err(db)?
            {
                return Err(stale());
            }
            crate::orchestration::inbox_item(t, &bot, &home, item)?;
            if matches!(admission, Admission::Launch(_)) {
                t.execute(
                    "INSERT INTO inbox_items VALUES(?,?,?,1)",
                    params![rule, n, item],
                )
                .map_err(db)?;
            } else if t
                .execute(
                    "UPDATE inbox_items SET events=events+1 WHERE rule=? AND run=? AND item=?",
                    params![rule, n, item],
                )
                .map_err(db)?
                != 1
            {
                return Err(stale());
            }
        }
    }
    t.execute(
        "INSERT INTO inbox_actions VALUES(?,?,?,?,?,?)",
        params![rule, event, run, kind, msg.event, revision],
    )
    .map_err(db)?;
    Ok(())
}
