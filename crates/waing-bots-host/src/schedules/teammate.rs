//! Orca automationsOfTeammate. Only a trusted host can bind an event or
//! clock rule to the exact teammate Home. A replacement invitation never
//! inherits the previous share's authority.
use super::*;
use crate::{fault, turns::Audience};

fn named(t:&Transaction<'_>,rule:&str)->Result<Option<(String,String,String)>> {
    let installed:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master
        WHERE type='table' AND name='teammate_automations')",[],|r|r.get(0)).map_err(db)?;
    if !installed { return Ok(None); }
    t.query_row("SELECT bot,account,share FROM teammate_automations WHERE rule=?",
        [rule],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional().map_err(db)
}

pub(super) fn allowed(t:&Transaction<'_>,rule:&str,expected_bot:Option<&str>)->Result<()> {
    let Some((bot,account,share))=named(t,rule)? else { return Ok(()); };
    if expected_bot.is_some_and(|id|id!=bot.as_str()) { return Err(fault("denied")); }
    crate::store::require_enabled(t,&bot)?;
    if !crate::sharing::shared(t,&bot,&account)? { return Err(fault("denied")); }
    let current:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_shares
        WHERE bot=? AND account=? AND share_id=? AND declined_at IS NULL)",
        params![bot,account,share],|r|r.get(0)).map_err(db)?;
    if current { Ok(()) } else { Err(fault("denied")) }
}

impl Host {
    /// Creating a Home rule requires a live share. Only the owner may
    /// explicitly rebind a paused rule after inviting the same account again.
    pub fn save_teammate_rule(&self,who:&Audience,bot:&str,account:&str,
        rule:&Rule<'_>,now:i64)->Result<()> {
        if !matches!(who,Audience::Owner) && !matches!(who,Audience::Teammate(id) if id==account) {
            return Err(fault("denied"));
        }
        self.lifecycle(|t| {
            crate::store::require_enabled(t,bot)?;
            if !crate::sharing::shared(t,bot,account)? { return Err(fault("denied")); }
            let share:String=t.query_row("SELECT share_id FROM bot_shares WHERE
                bot=? AND account=? AND kind='account' AND declined_at IS NULL",
                [bot,account],|r|r.get(0)).map_err(db)?;
            let saved=Saved::read(t,rule.id)?;
            match named(t,rule.id)? {
                Some((b,a,s)) if b==bot && a==account && (s==share ||
                    (matches!(who,Audience::Owner) && saved.as_ref().is_some_and(|old|!old.enabled)))=>{}
                None if saved.is_none()=>{}
                _=>return Err(fault("invalid_rule")),
            }
            t.execute_batch("CREATE TABLE IF NOT EXISTS teammate_automations(
                rule TEXT PRIMARY KEY,bot TEXT NOT NULL,account TEXT NOT NULL,share TEXT NOT NULL);
                CREATE INDEX IF NOT EXISTS automation_by_share ON teammate_automations(bot,share);
                CREATE TRIGGER IF NOT EXISTS pause_removed_share AFTER DELETE ON bot_shares BEGIN
                    UPDATE automations SET enabled=0 WHERE enabled=1 AND id IN
                        (SELECT rule FROM teammate_automations WHERE bot=OLD.bot AND share=OLD.share_id);
                END;
                CREATE TRIGGER IF NOT EXISTS pause_declined_share AFTER UPDATE OF declined_at,share_id
                    ON bot_shares WHEN NEW.declined_at IS NOT NULL OR NEW.share_id<>OLD.share_id BEGIN
                    UPDATE automations SET enabled=0 WHERE enabled=1 AND id IN
                        (SELECT rule FROM teammate_automations WHERE bot=OLD.bot AND share=OLD.share_id);
                END;").map_err(db)?;
            t.execute("INSERT OR REPLACE INTO teammate_automations VALUES(?,?,?,?)",
                params![rule.id,bot,account,share]).map_err(db)?;
            store_rule(t,rule,now,saved.as_ref())
        })
    }
}
