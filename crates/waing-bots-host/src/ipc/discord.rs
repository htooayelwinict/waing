//! Local Discord installation records. Only a trusted provider configuration
//! can introduce a route. Owner controls never receive a token or contact Discord.
use crate::{Host,Result,fault,groups::db,imports::sha256,store::require_enabled};
use waing_bots_transport::{Provider,discord::{Discord,Revocation}};
use rusqlite::{OptionalExtension,Transaction,params};
use serde_json::{Value,json};

#[cfg(test)]
mod tests;

fn invalid() -> waing_bots_wire::Fault { fault("invalid_request") }
fn denied() -> waing_bots_wire::Fault { fault("access_denied") }

fn schema(t: &Transaction<'_>) -> Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS bot_discord_routes(
        route TEXT PRIMARY KEY, bot TEXT NOT NULL, account TEXT NOT NULL, guild TEXT NOT NULL,
        channel TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 1 CHECK(typeof(revision)='integer'),
        active INTEGER NOT NULL DEFAULT 1, people TEXT NOT NULL DEFAULT '[]', binding TEXT,
        is_default INTEGER NOT NULL DEFAULT 0, UNIQUE(account,channel))").map_err(db)
}

fn room_for_guild(t: &Transaction<'_>, bot: &str, guild: &str) -> Result<()> {
    if !guild.is_empty() && t.query_row("SELECT count(DISTINCT guild)>=7 FROM bot_discord_routes
        WHERE bot=? AND active AND guild<>'' AND guild<>?",[bot,guild],|r| r.get::<_,bool>(0))
        .map_err(db)? {
        return Err(denied());
    }
    Ok(())
}

pub(crate) fn configure(host: &Host, bot: &str, p: &Value) -> Result<()> {
    let bad = || fault("invalid_config");
    if p["kind"]!="discord" || p.as_object().is_none_or(|m| m.keys().any(|k|
        !matches!(k.as_str(),"kind"|"token"|"bot_id"|"guild"|"channel"|"loopback")))
        || p["token"].as_str().is_none_or(|s| !(1..=1024).contains(&s.len())
            || !s.bytes().all(|b| b.is_ascii_graphic()))
        || p.get("loopback").is_some_and(|v| v.as_u64().is_none_or(|n| !(1..=65535).contains(&n)))
    {
        return Err(bad());
    }
    let account = p["bot_id"].as_str().ok_or_else(bad)?;
    let channel = p["channel"].as_str().ok_or_else(bad)?;
    let guild = p.get("guild").map(|v| v.as_str().ok_or_else(bad)).transpose()?;
    let route = Discord::installation_key(account,guild,channel).ok_or_else(bad)?;
    let guild = guild.unwrap_or_default();
    host.check_bot_start(bot)?;
    host.lifecycle(|t| {
        require_enabled(t,bot)?;
        schema(t)?;
        let existing: Option<bool> = t.query_row(
            "SELECT route=? AND bot=? AND active FROM bot_discord_routes WHERE account=? AND channel=?",
            params![route,bot,account,channel],|r| r.get(0)).optional().map_err(db)?;
        if let Some(ok) = existing { return if ok { Ok(()) } else { Err(denied()) }; }
        room_for_guild(t,bot,guild)?;
        // A provider restart or a new channel cannot undo a local disconnect.
        let changed = t.execute("INSERT INTO bot_discord_routes(route,bot,account,guild,channel,is_default)
            SELECT ?1,?2,?3,?4,?5,EXISTS(SELECT 1 FROM bot_discord_routes
                WHERE bot=?2 AND guild=?4 AND guild<>'' AND is_default AND active)
            WHERE NOT EXISTS(SELECT 1 FROM bot_discord_routes
                WHERE bot=?2 AND guild=?4 AND guild<>'' AND NOT active)",
            params![route,bot,account,guild,channel]).map_err(db)?;
        if changed != 1 { return Err(denied()); }
        Ok(())
    })
}

pub(crate) fn bind(host: &Host, bot: &str, provider: &mut Discord, people: &[(String,String)]) -> Result<()> {
    let mut pairs = people.to_vec();
    pairs.sort_unstable();
    let ids: Vec<_> = pairs.iter().map(|(id,_)| id.as_str()).collect();
    let mut allowed: Vec<_> = provider.people().iter().map(String::as_str).collect();
    allowed.sort_unstable();
    if ids.is_empty() || ids!=allowed || ids.windows(2).any(|w| w[0]==w[1])
        || pairs.iter().any(|(_,local)| local.trim().is_empty()) {
        return Err(denied());
    }
    let signature = sha256(waing_bots_wire::canonical(&json!(pairs)).as_bytes());
    let revision = host.lifecycle(|t| {
        require_enabled(t,bot)?;
        // The public allowlist is sufficient for owner lookup. A changed
        // mapping to room members also fences the previous listener.
        t.query_row("UPDATE bot_discord_routes SET people=?1,
                revision=revision+(binding IS NOT NULL AND binding<>?2), binding=?2
            WHERE bot=?3 AND route=?4 AND active AND (guild<>'' OR (
                json_array_length(?1)=1 AND (people='[]' OR people=?1)
                AND NOT EXISTS(SELECT 1 FROM bot_discord_routes old
                    WHERE old.bot=?3 AND old.guild='' AND NOT old.active AND old.people=?1)))
            RETURNING revision",params![json!(ids).to_string(),signature,bot,provider.installation()],
            |r| r.get::<_,i64>(0)).optional().map_err(db)?.ok_or_else(denied)
    })?;
    if !provider.bind_revision(revision) { return Err(denied()); }
    let (store, id) = (host.clone(),bot.to_owned());
    provider.on_revocation(move |installation, scope| {
        match withdraw(&store,&id,installation,scope) {
            Ok(()) => true,
            Err(e) => e.code == "access_denied", // already fenced by a newer owner operation
        }
    });
    let (store, id) = (host.clone(),bot.to_owned());
    provider.on_delivery(move |installation| require(&store,&id,installation).is_ok());
    Ok(())
}

/// A delayed Gateway event belongs to the installation that received it.
/// One lost thread never revokes the other channels of the same guild.
fn withdraw(host: &Host, bot: &str, installation: &str, scope: Revocation) -> Result<()> {
    host.lifecycle(|t| {
        let (account,guild,route): (String,String,String) = t.query_row(
            "SELECT account,guild,route FROM bot_discord_routes
             WHERE bot=? AND active AND binding IS NOT NULL AND route||'@'||revision=?",
            [bot,installation], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?)),
        ).optional().map_err(db)?.ok_or_else(denied)?;
        if scope == Revocation::Guild && guild.is_empty() { return Err(denied()); }
        t.execute("UPDATE bot_discord_routes SET active=0,revision=revision+1,
                   is_default=0,binding=NULL WHERE bot=? AND account=? AND guild=? AND active
                   AND (? OR route=?)",
            params![bot,account,guild,scope==Revocation::Guild,route]).map_err(db)?;
        Ok(())
    })
}

/// Repeat before taking an update, starting its turn and posting its reply.
pub(crate) fn require(host: &Host, bot: &str, installation: &str) -> Result<()> {
    let db_conn = host.connection()?;
    require_enabled(&db_conn,bot)?;
    let ok: bool = db_conn.query_row("SELECT EXISTS(SELECT 1 FROM bot_discord_routes
        WHERE bot=? AND active AND binding IS NOT NULL AND route||'@'||revision=?)",
        [bot,installation],|r| r.get(0)).map_err(db)?;
    if !ok { return Err(denied()); }
    Ok(())
}

fn snowflake(v: &Value) -> Result<&str> {
    v.as_str().filter(|id| (17..=20).contains(&id.len())
        && id.parse::<u64>().is_ok_and(|n| n.to_string()==*id)).ok_or_else(invalid)
}

fn list(t: &Transaction<'_>, bot: &str, guilds: bool) -> Result<Value> {
    let sql = if guilds {
        "SELECT guild,max(active),max(is_default) FROM bot_discord_routes
         WHERE bot=? AND guild<>'' GROUP BY guild ORDER BY guild"
    } else {
        "SELECT guild,active AND binding IS NOT NULL,is_default,account,channel,revision FROM bot_discord_routes
         WHERE bot=? ORDER BY guild,account,channel"
    };
    let mut stmt = t.prepare(sql).map_err(db)?;
    let rows = stmt.query_map([bot],|r| {
        let guild: String = r.get(0)?;
        let active: bool = r.get(1)?;
        let default = r.get::<_,bool>(2)?.then_some(bot);
        if guilds {
            Ok(json!({"guildId":guild,"joined":active,"defaultBotId":default}))
        } else {
            Ok(json!({"guildId":(!guild.is_empty()).then_some(guild),"active":active,
                "defaultBotId":default,"accountId":r.get::<_,String>(3)?,
                "channelId":r.get::<_,String>(4)?,"revision":r.get::<_,i64>(5)?}))
        }
    }).map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
    Ok(if guilds { json!({"guilds":rows}) } else { json!({"installations":rows}) })
}

pub(super) fn handle(host: &Host, q: &Value) -> Result<Value> {
    let bot = q["bot"].as_str().ok_or_else(invalid)?;
    let r = &q["request"];
    let action = r["action"].as_str().ok_or_else(invalid)?;
    let fields = r.as_object().ok_or_else(invalid)?.len();
    let data = host.lifecycle(|t| {
        // The owner may still withdraw access while the Bot is paused.
        if matches!(action,"disconnect"|"unlink") {
            if !t.prepare("SELECT 1 FROM bots WHERE id=?").and_then(|mut s| s.exists([bot])).map_err(db)? {
                return Err(denied());
            }
        } else {
            require_enabled(t,bot)?;
        }
        schema(t)?;
        match action {
            "state" | "guilds" if fields==1 => list(t,bot,action=="guilds"),
            "people" if fields==2+usize::from(r.get("query").is_some()) => {
                let guild = snowflake(&r["guildId"])?;
                let query = r.get("query").map(|v| v.as_str().filter(|s| s.len()<=128)
                    .ok_or_else(invalid)).transpose()?.unwrap_or("").trim();
                let known: bool = t.query_row("SELECT EXISTS(SELECT 1 FROM bot_discord_routes
                    WHERE bot=? AND guild=? AND active)",[bot,guild],|r| r.get(0)).map_err(db)?;
                if !known { return Err(denied()); }
                let mut s = t.prepare("SELECT DISTINCT p.value FROM bot_discord_routes d,json_each(d.people) p
                    WHERE d.bot=? AND d.guild=? AND d.active AND d.binding IS NOT NULL
                    AND instr(p.value,?)>0 ORDER BY 1 LIMIT 100")
                    .map_err(db)?;
                let people = s.query_map([bot,guild,query],|r| r.get::<_,String>(0)).map_err(db)?
                    .collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
                Ok(json!({"people":people,"complete":false}))
            }
            "join" | "disconnect" | "unlink" | "setDefaultBot"
                if fields==2+usize::from(action=="setDefaultBot") => {
                let dm = action=="unlink" || action=="setDefaultBot" && r.get("userId").is_some();
                let scope = snowflake(&r[if dm {"userId"} else {"guildId"}])?;
                let guild = if dm { "" } else { scope };
                let changed = if action=="setDefaultBot" {
                    let selected = r.get("defaultBotId").ok_or_else(invalid)?;
                    if !selected.is_null() && selected!=bot { return Err(denied()); }
                    t.execute("UPDATE bot_discord_routes SET is_default=? WHERE bot=? AND active AND guild=?
                        AND (guild<>'' OR json_extract(people,'$[0]')=?)",
                        params![!selected.is_null(),bot,guild,scope]).map_err(db)?
                } else {
                    let active = action=="join";
                    if active { room_for_guild(t,bot,guild)?; }
                    t.execute("UPDATE bot_discord_routes SET revision=revision+(active<>?1),
                            binding=CASE WHEN ?1 THEN binding END,
                            active=?1,is_default=CASE WHEN ?1 THEN is_default ELSE 0 END
                        WHERE bot=?2 AND guild=?3 AND (guild<>'' OR json_extract(people,'$[0]')=?4)",
                        params![active,bot,guild,scope]).map_err(db)?
                };
                if changed==0 { return Err(denied()); }
                Ok(json!({"local":true,"saved":true}))
            }
            _ => Err(invalid()),
        }
    })?;
    Ok(json!({"panel":"discord","data":data}))
}
