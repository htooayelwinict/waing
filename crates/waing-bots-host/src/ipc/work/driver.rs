//! The trusted coding caller supplies the workspace and approves each exact
//! operation. A personal chat or a board entry cannot create this capability.
use super::{coding::{Target, target}, delegation, Host, Result, db, fault, id};
use rusqlite::{OptionalExtension, params};
use serde_json::Value;
use std::{path::Path, sync::atomic::{AtomicBool, Ordering}};
use waing_code::policy::{LocalTools, Mode, Policy, Scope};
use waing_core::{r#loop::ToolResult, runtime::Tools};

pub struct Driver<'a> {
    host: &'a Host,
    pinned: Target,
    tools: LocalTools,
    identity: [u8; 32],
    root: std::path::PathBuf,
}

impl<'a> Driver<'a> {
    pub fn bind(host: &'a Host, bot: &str, work: &delegation::Work, workspace: &str, root: &Path) -> Result<Self> {
        let pinned = host.lifecycle(|tx| target(tx, bot, work.id, work.generation))?;
        if !pinned.active || pinned.workspace != workspace || !root.is_absolute() {
            return Err(fault("access_denied"));
        }
        let tools = LocalTools::new(root, Policy::new(Mode::Enforce, []))
            .map_err(|_| fault("access_denied"))?;
        let identity = tools.workspace_identity().ok().flatten().ok_or_else(|| fault("access_denied"))?;
        Ok(Self { host, pinned, tools, identity, root:root.to_owned() })
    }

    fn verify(&self) -> Result<()> {
        let pin = &self.pinned;
        let current = self.host.lifecycle(|tx| target(tx, &pin.bot, pin.work, pin.generation))?;
        if !current.active || !pin.same_binding(&current)
            || self.tools.workspace_identity().ok().flatten() != Some(self.identity)
        {
            return Err(fault("stale_revision"));
        }
        Ok(())
    }

    pub fn execute(&self, operation: &str, mut call: Value, stop: &AtomicBool,
        approve: impl FnOnce(&Value) -> bool) -> Result<String> {
        id(&Value::from(operation))?;
        if call.as_object().is_none_or(|map| map.len() != 2)
            || !matches!(call["name"].as_str(), Some("read"|"ls"|"find"|"grep"|"edit"|"write"))
            || !call["arguments"].is_object()
        {
            return Err(fault("invalid_request"));
        }
        self.tools.validate(&mut call).map_err(|_| fault("invalid_request"))?;
        self.verify()?;
        if stop.load(Ordering::Acquire) || !approve(&call) {
            return Err(fault("access_denied"));
        }
        let pin = &self.pinned;
        let digest = crate::imports::sha256(waing_bots_wire::canonical(
            &serde_json::json!([pin.bot,pin.work,pin.generation,pin.workspace,self.identity,call])
        ).as_bytes());
        self.host.with_recovery(&format!("launch:{}", pin.bot), || {
            self.verify()?;
            let existing = self.host.lifecycle(|tx| {
                delegation::work_schema(tx)?;
                if tx.query_row("SELECT EXISTS(SELECT 1 FROM supervised_items WHERE work=?)",[pin.work],|r|r.get::<_,bool>(0)).map_err(db)? {
                    return Err(fault("supervision_active"))
                }
                tx.execute_batch("CREATE TABLE IF NOT EXISTS item_tool_receipts(
                    bot TEXT NOT NULL, op TEXT NOT NULL, digest TEXT NOT NULL, result TEXT,
                    PRIMARY KEY(bot,op))").map_err(db)?;
                let prior: Option<(String, Option<String>)> = tx.query_row(
                    "SELECT digest,result FROM item_tool_receipts WHERE bot=? AND op=?",
                    params![pin.bot,operation], |r| Ok((r.get(0)?,r.get(1)?))
                ).optional().map_err(db)?;
                if let Some((saved, result)) = prior {
                    if saved != digest { return Err(fault("operation_conflict")); }
                    return result.map(Some).ok_or_else(|| fault("recovery_required"));
                }
                tx.execute("INSERT INTO item_tool_receipts(bot,op,digest) VALUES(?,?,?)",
                    params![pin.bot, operation,digest]).map_err(db)?;
                Ok(None)
            })?;
            if let Some(result) = existing { return Ok(result); }
            call["id"] = Value::from(operation);
            self.tools.authorize_with(&call, stop, |_| Some(Scope::Once)).map_err(|_| fault("access_denied"))?;
            self.verify()?;
            let ToolResult::Success {text, ..} = self.tools.execute(&call, stop) else {
                return Err(fault("recovery_required"));
            };
            self.verify()?;
            self.host.lifecycle(|tx| {
                let count = tx.execute("UPDATE item_tool_receipts SET result=? WHERE bot=? AND op=? AND digest=? AND result IS NULL",
                    params![text,pin.bot,operation,digest]).map_err(db)?;
                if count != 1 { return Err(fault("recovery_required")); }
                Ok(text)
            })
        })
    }
}

mod supervision;
