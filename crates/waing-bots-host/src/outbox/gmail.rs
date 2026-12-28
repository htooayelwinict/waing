//! Local review and one-shot submission of exact Gmail replies. The trusted
//! embedding supplies the separately approved account-bound send capability.
use crate::{
    Host, Result, fault,
    groups::db,
    imports::{now_ms, sha256},
};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Value, json};
use waing_connectors::google::{Workspace, gmail::ExactReply};

pub struct Preview {
    pub item: String,
    pub account: String,
    pub thread: String,
    pub events: i64,
    pub generation: i64,
    pub fields: Value,
    pub digest: String,
    pub expires: i64,
    bot: String,
    revision: i64,
    payload: ExactReply,
}

fn stale() -> waing_bots_wire::Fault {
    fault("stale_revision")
}

fn schema(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS gmail_outbox(
        operation TEXT PRIMARY KEY,item TEXT NOT NULL,bot TEXT NOT NULL,digest TEXT UNIQUE NOT NULL,
        events INTEGER NOT NULL,generation INTEGER NOT NULL,state TEXT NOT NULL,
        receipt TEXT,expires INTEGER NOT NULL,instance TEXT NOT NULL);
        CREATE UNIQUE INDEX IF NOT EXISTS gmail_one_reply ON gmail_outbox(item,events)
        WHERE state IN ('reserved','dispatching','unknown','accepted');",
    )
    .map_err(db)
}

fn preview(t: &Transaction<'_>, item: &str, fields: &Value, expires: i64) -> Result<Preview> {
    let (bot, account, thread, events, generation, revision): (
        String,
        String,
        String,
        i64,
        i64,
        i64,
    ) = t
        .query_row(
            "SELECT r.bot,r.account,x.thread,i.events,a.generation,w.rev FROM inbox_items i
        JOIN inbox_rules r ON i.rule=r.id JOIN inbox_threads x ON x.item=i.item
        JOIN google_accounts a ON a.email=r.account JOIN work_items w ON w.id=i.item
        WHERE i.item=? AND w.room=r.home AND w.status IN (0,1,2,3) AND r.state<>'removed'
        AND a.scopes IS NOT NULL",
            [item],
            |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            },
        )
        .optional()
        .map_err(db)?
        .ok_or_else(stale)?;
    crate::store::require_enabled(t, &bot)?;
    let thread = thread
        .strip_prefix(&format!("gmail:{account}:thread:"))
        .ok_or_else(stale)?
        .to_owned();
    let payload =
        ExactReply::prepare(&account, &thread, fields).map_err(|_| fault("invalid_request"))?;
    let digest = sha256(
        waing_bots_wire::canonical(&json!([
            item,
            bot,
            account,
            thread,
            events,
            generation,
            revision,
            expires,
            fields,
            payload.payload()
        ]))
        .as_bytes(),
    );
    Ok(Preview {
        item: item.into(),
        account,
        thread,
        events,
        generation,
        fields: fields.clone(),
        digest,
        expires,
        bot,
        revision,
        payload,
    })
}

impl Preview {
    fn verify(&self, t: &Transaction<'_>) -> Result<()> {
        let fresh = preview(t, &self.item, &self.fields, self.expires)?;
        if self.expires <= now_ms()
            || self.digest != fresh.digest
            || self.bot != fresh.bot
            || self.generation != fresh.generation
            || self.account != fresh.account
            || self.thread != fresh.thread
            || self.events != fresh.events
            || self.revision != fresh.revision
            || self.payload.payload() != fresh.payload.payload()
        {
            return Err(stale());
        }
        Ok(())
    }
}

impl Host {
    /// Preview never acquires send authority or calls a provider.
    pub fn gmail_preview(&self, item: &str, fields: &Value) -> Result<Preview> {
        self.lifecycle(|t| preview(t, item, fields, now_ms() + 300_000))
    }

    pub fn gmail_reserve(
        &self,
        op: &str,
        p: &Preview,
        approve: impl FnOnce(&Preview) -> bool,
    ) -> Result<()> {
        if op.len() != 32
            || !op
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            || !approve(p)
        {
            return Err(fault("access_denied"));
        }
        self.lifecycle(|t| {
            schema(t)?;
            p.verify(t)?;
            // No dispatch was allowed before the durable transition. Retire
            // only abandoned reservations, and only under a new approval.
            let at = now_ms();
            t.execute("UPDATE google_mutations SET state='cancelled'
                WHERE state='pending' AND (bot,operation) IN (
                    SELECT bot,operation FROM gmail_outbox WHERE item=? AND state='reserved'
                    AND (instance<>? OR expires<=?))",params![p.item,self.instance,at]).map_err(db)?;
            t.execute("UPDATE gmail_outbox SET state='cancelled' WHERE item=? AND state='reserved'
                AND (instance<>? OR expires<=?)",params![p.item,self.instance,at]).map_err(db)?;
            if t.execute(
                "INSERT OR IGNORE INTO gmail_outbox VALUES(?,?,?,?,?,?,'reserved',NULL,?,?)",
                params![
                    op,
                    p.item,
                    p.bot,
                    p.digest,
                    p.events,
                    p.generation,
                    p.expires,
                    self.instance
                ],
            )
            .map_err(db)?
                != 1
            {
                return Err(fault("operation_conflict"));
            }
            if t.execute(
                "INSERT OR IGNORE INTO google_mutations VALUES(?,?,'pending')",
                params![p.bot, op],
            )
            .map_err(db)?
                != 1
            {
                return Err(fault("operation_conflict"));
            }
            Ok(())
        })
    }

    /// The embedding must check the separate send grant and current thread
    /// before dispatch. Losing a reply never rolls the intent back to pending.
    pub fn gmail_dispatch(
        &self,
        op: &str,
        p: Preview,
        api: &dyn Workspace,
        live: impl Fn(&str, i64, &str) -> bool,
    ) -> Result<String> {
        let slot = self
            .dispatch
            .reserve(&format!("google:{}:{op}", p.bot))
            .map_err(|_| fault("host_busy"))?;
        let current = || slot.current() && live(&p.account, p.generation, &p.thread);
        if !current() || !api.permits_action(&p.account, "google.gmail.send") {
            return Err(fault("access_denied"));
        }
        self.lifecycle(|t| {
            p.verify(t)?;
            if t.execute(
                "UPDATE gmail_outbox SET state='dispatching' WHERE operation=? AND digest=?
                AND instance=? AND state='reserved'",
                params![op, p.digest, self.instance],
            )
            .map_err(db)?
                != 1
            {
                return Err(fault("operation_conflict"));
            }
            Ok(())
        })?;
        let result = p.payload.submit(api, &current);
        self.lifecycle(|t|{
            let receipt=result.as_ref().ok();
            if t.execute("UPDATE gmail_outbox SET state=?,receipt=? WHERE operation=? AND digest=? AND state='dispatching'",
                params![if receipt.is_some(){"accepted"}else{"unknown"},receipt,op,p.digest]).map_err(db)?!=1{
                return Err(stale())
            }
            if receipt.is_some(){
                t.execute("UPDATE google_mutations SET state='done' WHERE bot=? AND operation=?",params![p.bot,op]).map_err(db)?;
            }
            Ok(())
        })?;
        result.map_err(|_| fault("google_outcome_unknown"))
    }

    pub fn gmail_receipt(&self, op: &str) -> Result<(String, Option<String>)> {
        self.connection()?
            .query_row(
                "SELECT CASE WHEN state='dispatching' THEN 'unknown'
            WHEN state='reserved' AND (expires<=? OR instance<>?) THEN 'needs_review'
            ELSE state END,receipt FROM gmail_outbox WHERE operation=?",
                params![now_ms(), self.instance, op],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(db)
    }
}
