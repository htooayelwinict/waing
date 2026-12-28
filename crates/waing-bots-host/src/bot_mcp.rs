//! Bot-side MCP catalog, consent and launch checks. The trusted host adapter
//! supplies the resolved session and caller. Neither comes from pasted input.
//! No MCP process, provider or shell is invoked by configuration or discovery.
use crate::{
    Host, Result, fault,
    groups::db,
    ingress::{Caller, Gate, host_tools},
    store::require_enabled,
    turns::{Audience, Scope},
};
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::{Value, json};
use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

const TABLES: &str = "
CREATE TABLE IF NOT EXISTS mcp_grants(
 bot TEXT PRIMARY KEY, opted INTEGER NOT NULL DEFAULT 0,
 epoch INTEGER NOT NULL DEFAULT 0, workspace TEXT);
CREATE TABLE IF NOT EXISTS mcp_servers(
 id INTEGER PRIMARY KEY AUTOINCREMENT, owner TEXT NOT NULL, name TEXT NOT NULL,
 config TEXT NOT NULL, revision INTEGER NOT NULL DEFAULT 1, generation INTEGER NOT NULL DEFAULT 1,
 approved INTEGER NOT NULL DEFAULT 0, agents_off TEXT NOT NULL DEFAULT '[]',
 workspaces TEXT, shared INTEGER NOT NULL DEFAULT 0, UNIQUE(owner,name));
CREATE TABLE IF NOT EXISTS mcp_agent_files(agent TEXT PRIMARY KEY);
CREATE TRIGGER IF NOT EXISTS drop_bot_mcp AFTER DELETE ON bots BEGIN
 DELETE FROM mcp_grants WHERE bot=OLD.id;
 DELETE FROM mcp_servers WHERE owner=OLD.id;
END;
CREATE TEMP TABLE IF NOT EXISTS mcp_session_epochs(
 bot TEXT NOT NULL,session TEXT NOT NULL,epoch INTEGER NOT NULL,PRIMARY KEY(bot,session));
CREATE TEMP TABLE IF NOT EXISTS mcp_flows(
 id INTEGER PRIMARY KEY AUTOINCREMENT, server INTEGER, state TEXT, expiry INTEGER, stamp TEXT NOT NULL);
CREATE TEMP TABLE IF NOT EXISTS mcp_waiters(
 id INTEGER PRIMARY KEY AUTOINCREMENT, check_key TEXT, run INTEGER, expiry INTEGER, result TEXT);";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Catalog {
    Bot,
    Host,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Http,
    Command,
}
#[derive(Debug, PartialEq, Eq)]
pub struct Preview {
    pub name: String,
    pub transport: Transport,
}

/// Keep the actual endpoint out of Debug, receipt payloads and launch metadata.
pub enum Endpoint {
    Http(String),
    Command { program: String, args: Vec<String> },
}

#[derive(Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    pub transport: Transport,
    pub approved: bool,
    pub shared_process: bool,
    catalog: Catalog,
    id: i64,
    revision: i64,
    generation: i64,
    roster: String,
}

/// A list/detail view never contains argument values or the URL path.
pub struct Details {
    pub target: String,
    pub argument_count: usize,
}

#[derive(Default)]
pub struct Visibility {
    pub agents_off: Vec<String>,
    /// None follows the host default (all), Some(empty) grants nowhere.
    pub workspaces: Option<Vec<String>>,
    pub shared_process: bool,
}

#[derive(PartialEq, Eq)]
pub struct Launch {
    scope: Scope,
    instance: String,
    agent: String,
    epoch: i64,
    host_servers:bool,
    session_epoch:i64,
    servers: Vec<Entry>,
}
impl Launch {
    pub fn servers(&self) -> &[Entry] {
        &self.servers
    }
}

fn denied() -> waing_bots_wire::Fault {
    fault("access_denied")
}
fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_mcp_server")
}
fn check_name(name: &str) -> Result<()> {
    if name.len() > 64
        || !name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(invalid());
    }
    Ok(())
}
fn text(s: &str) -> bool {
    !s.is_empty() && s.len() <= 4096 && !s.chars().any(char::is_control)
}
fn authority(url: &str) -> Result<&str> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or_else(invalid)?;
    let host = rest.split(['/', '?', '#']).next().ok_or_else(invalid)?;
    if !text(url)
        || url.len() > 2048
        || host.is_empty()
        || host.contains(['@', '%'])
        || url.contains('\\')
        || url.chars().any(char::is_whitespace)
    {
        return Err(invalid());
    }
    Ok(host)
}

// No arbitrary positional arguments. They can be credentials even when no
// flag precedes them. Recognize public paths, typed switches and the single
// package slot of a known launcher. The same parser supplies preview names.
fn public_path(s: &str) -> bool {
    text(s)
        && !s.starts_with('-')
        && !s.contains([':', '=', '?', '#'])
        && !s.chars().any(char::is_whitespace)
}

fn public_command<'a>(program: &str, args: &'a [String]) -> Result<Option<&'a str>> {
    if !public_path(program) || program.len() > 1024 || args.len() > 64 {
        return Err(invalid());
    }
    let mut words = args.iter().map(String::as_str).peekable();
    let mut package = None;
    if matches!(program, "npx" | "uvx" | "bunx") {
        while matches!(words.peek(), Some(&"-y" | &"--yes" | &"--")) {
            words.next();
        }
        if let Some(spec) = words.next() {
            let name = match spec.strip_prefix('@') {
                Some(scoped) => {
                    let (scope, name) = scoped.split_once('/').ok_or_else(invalid)?;
                    check_name(scope)?;
                    name
                }
                None => spec,
            };
            if !public_path(name)
                || !name.as_bytes()[0].is_ascii_alphanumeric()
                || !name
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.@".contains(&c))
            {
                return Err(invalid());
            }
            package = Some(spec);
        }
    }
    while let Some(word) = words.next() {
        match word {
            "--stdio" => (),
            "--transport" if words.next() == Some("stdio") => (),
            "--port"
                if words
                    .next()
                    .and_then(|s| s.parse::<u16>().ok())
                    .is_some_and(|n| n > 0) =>
            {
                ()
            }
            "--path" | "--directory" if words.next().is_some_and(public_path) => (),
            path if path.starts_with('/') && public_path(path) => (),
            _ => return Err(invalid()),
        }
    }
    Ok(package)
}

fn command_args(cfg: &Value) -> Result<Vec<String>> {
    let Some(raw) = cfg.get("args") else {
        return Ok(vec![]);
    };
    raw.as_array()
        .filter(|list| list.len() <= 64)
        .ok_or_else(invalid)?
        .iter()
        .map(|item| {
            item.as_str()
                .filter(|s| text(s))
                .map(str::to_owned)
                .ok_or_else(invalid)
        })
        .collect()
}

// Without a sealed credential provider do not save inline headers, environment,
// query strings or unsupported fields. Inspect only name and transport in preview.
fn endpoint(cfg: &Value) -> Result<Endpoint> {
    let obj = cfg.as_object().ok_or_else(invalid)?;
    if obj
        .keys()
        .any(|k| !matches!(k.as_str(), "url" | "command" | "args"))
    {
        return Err(invalid());
    }
    if let Some(url) = cfg["url"].as_str() {
        authority(url)?;
        if obj.len() != 1 || url.contains(['?', '#']) {
            return Err(invalid());
        }
        return Ok(Endpoint::Http(url.into()));
    }
    let program = cfg["command"].as_str().ok_or_else(invalid)?;
    if obj.contains_key("url") {
        return Err(invalid());
    }
    let args = command_args(cfg)?;
    public_command(program, &args)?;
    Ok(Endpoint::Command {
        program: program.into(),
        args,
    })
}

pub struct BotMcp<'a> {
    host: &'a Host,
    scope: &'a Scope,
    read_only: bool,
}

impl<'a> BotMcp<'a> {
    /// Trust the authenticated local owner surface only. A paired agent or
    /// bot CLI must never set its own approval bit by naming another session.
    pub fn open(
        host: &'a Host,
        scope: &'a Scope,
        caller: Option<Caller>,
        look: bool,
    ) -> Result<Self> {
        if scope.host != "local"
            || scope.audience != Audience::Owner
            || !text(&scope.session)
            || caller.map(host_tools) != Some(Gate::Ready)
        {
            return Err(denied());
        }
        let this = Self {
            host,
            scope,
            read_only: look,
        };
        this.tx(|t| {
            t.execute_batch(TABLES).map_err(db)?;
            Ok(())
        })?;
        Ok(this)
    }
    fn tx<T>(&self, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut conn = self.host.connection()?;
        let tx = conn.transaction().map_err(db)?;
        // Recheck ownership even for an already open handle. A continuation
        // can retire a chat while a consent dialog or sign-in is pending.
        self.chat_agent(&tx)?;
        let out = f(&tx)?;
        tx.commit().map_err(db)?;
        Ok(out)
    }
    fn chat_agent(&self, t: &Connection) -> Result<String> {
        t.query_row(
            "SELECT c.agent FROM bot_chats c JOIN bots b ON b.id=c.bot
             WHERE c.bot=? AND c.id=? AND c.viewer='owner' AND c.retired=0",
            params![self.scope.bot, self.scope.session],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?
        .ok_or_else(denied)
    }
    fn writable(&self) -> Result<()> {
        if self.read_only {
            return Err(denied());
        }
        Ok(())
    }
    fn owner(&self, catalog: Catalog) -> &str {
        match catalog {
            Catalog::Host => "",
            Catalog::Bot => &self.scope.bot,
        }
    }
    fn grant(&self, t: &Connection) -> Result<(bool, i64, String)> {
        Ok(t.query_row(
            "SELECT opted,epoch,coalesce(workspace,bot) FROM mcp_grants WHERE bot=?",
            [&self.scope.bot],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()
        .map_err(db)?
        .unwrap_or_else(|| (false, 0, self.scope.bot.clone())))
    }
    pub fn set_host_servers(&self, enabled: bool) -> Result<i64> {
        self.set_host_servers_at(enabled,None)
    }
    fn set_host_servers_at(&self, enabled:bool, expected:Option<i64>) -> Result<i64> {
        self.writable()?;
        self.tx(|t| {
            // Revocation must remain available when policy blocks launching.
            let epoch=if enabled {self.snapshot(t,&self.chat_agent(t)?)?.epoch} else {self.grant(t)?.1};
            if expected.is_some_and(|e|e!=epoch) {return Err(fault("stale_revision"));}
            t.execute(
                "INSERT INTO mcp_grants(bot,opted,epoch) VALUES(?1,?2,?2)
              ON CONFLICT(bot) DO UPDATE SET opted=?2,epoch=epoch+1 WHERE opted!=?2",
                params![self.scope.bot, enabled],
            )
            .map_err(db)?;
            Ok(self.grant(t)?.1)
        })
    }
    /// Only the trusted project resolver supplies a local repo key. SSH-only
    /// and standalone bots stay on their own Home key. Launch accepts no key.
    pub fn bind_workspace(&self, repo: Option<&str>) -> Result<()> {
        self.writable()?;
        if repo.is_some_and(|s| !text(s)) {
            return Err(invalid());
        }
        self.tx(|t| {
            t.execute(
                "INSERT INTO mcp_grants(bot,workspace) VALUES(?1,?2)
              ON CONFLICT(bot) DO UPDATE SET workspace=?2,epoch=epoch+1 WHERE workspace IS NOT ?2",
                params![self.scope.bot, repo],
            )
            .map_err(db)?;
            Ok(())
        })
    }
    pub fn allow_agent_files(&self, agent: &str, allowed: bool) -> Result<()> {
        self.writable()?;
        check_name(agent)?;
        self.tx(|t| {
            t.execute(
                if allowed {
                    "INSERT OR IGNORE INTO mcp_agent_files VALUES(?)"
                } else {
                    "DELETE FROM mcp_agent_files WHERE agent=?"
                },
                [agent],
            )
            .map_err(db)?;
            Ok(())
        })
    }
    pub fn agent_files_allowed(&self, agent: &str) -> Result<bool> {
        self.tx(|t| {
            t.prepare("SELECT 1 FROM mcp_agent_files WHERE agent=?")
                .and_then(|mut q| q.exists([agent]))
                .map_err(db)
        })
    }
    fn entries(
        &self,
        t: &Connection,
        catalog: Catalog,
        launch: Option<(&str, &str)>,
    ) -> Result<Vec<Entry>> {
        let mut stmt = t.prepare(
            "SELECT id,name,revision,generation,approved,shared,json_type(config,'$.url')='text',
             agents_off,workspaces FROM mcp_servers WHERE owner=? ORDER BY id",
        ).map_err(db)?;
        let mut rows = stmt.query([self.owner(catalog)]).map_err(db)?;
        let mut servers = vec![];
        while let Some(row) = rows.next().map_err(db)? {
            let approved: bool = row.get(4).map_err(db)?;
            if let Some((agent, workspace)) = launch {
                if !approved {
                    continue;
                }
                let off: Vec<String> = serde_json::from_str(&row.get::<_, String>(7).map_err(db)?)
                    .map_err(|_| invalid())?;
                let on = row
                    .get::<_, Option<String>>(8)
                    .map_err(db)?
                    .map(|s| serde_json::from_str::<Vec<String>>(&s))
                    .transpose()
                    .map_err(|_| invalid())?;
                if off.iter().any(|a| a == agent)
                    || on.is_some_and(|ws| !ws.iter().any(|w| w == workspace))
                {
                    continue;
                }
            }
            servers.push(Entry {
                id: row.get(0).map_err(db)?,
                name: row.get(1).map_err(db)?,
                revision: row.get(2).map_err(db)?,
                generation: row.get(3).map_err(db)?,
                approved,
                shared_process: row.get(5).map_err(db)?,
                transport: if row.get::<_, Option<bool>>(6).map_err(db)?.unwrap_or(false) {
                    Transport::Http
                } else {
                    Transport::Command
                },
                catalog,
                roster: self.host.roster_id.clone(),
            });
        }
        Ok(servers)
    }
    pub fn list(&self, catalog: Catalog) -> Result<Vec<Entry>> {
        self.tx(|t| self.entries(t, catalog, None))
    }
    fn current(&self, t: &Connection, e: &Entry) -> Result<bool> {
        if e.roster != self.host.roster_id {
            return Err(denied());
        }
        t.query_row(
            "SELECT approved FROM mcp_servers WHERE id=? AND owner=? AND revision=?",
            params![e.id, self.owner(e.catalog), e.revision],
            |r| r.get(0),
        )
        .optional()
        .map_err(db)?
        .ok_or_else(|| fault("stale_revision"))
    }
    pub fn add(&self, catalog: Catalog, name: &str, cfg: &Value) -> Result<Entry> {
        self.writable()?;
        check_name(name)?;
        endpoint(cfg)?;
        self.tx(|t| {
            let owner = self.owner(catalog);
            if t.execute(
                "INSERT OR IGNORE INTO mcp_servers(owner,name,config) VALUES(?,?,?)",
                params![owner, name, cfg.to_string()],
            )
            .map_err(db)?
                == 0
            {
                return Err(fault("name_taken"));
            }
            self.entries(t, catalog, None)?.pop().ok_or_else(invalid)
        })
    }
    pub fn details(&self, e: &Entry) -> Result<Details> {
        self.tx(|t| {
            self.current(t, e)?;
            let raw: String = t
                .query_row("SELECT config FROM mcp_servers WHERE id=?", [e.id], |r| {
                    r.get(0)
                })
                .map_err(db)?;
            let (target, argument_count) =
                match endpoint(&serde_json::from_str(&raw).map_err(|_| invalid())?)? {
                    Endpoint::Command { program, args } => (program, args.len()),
                    Endpoint::Http(url) => (authority(&url)?.into(), 0),
                };
            Ok(Details {
                target,
                argument_count,
            })
        })
    }

    pub fn approve(&self, e: &Entry, yes: bool) -> Result<()> {
        self.writable()?;
        self.tx(|t| {
            if self.current(t, e)? != yes {
                t.execute(
                    "UPDATE mcp_servers SET approved=?,generation=generation+1 WHERE id=?",
                    params![yes, e.id],
                )
                .map_err(db)?;
                if !yes {
                    end_flows(t, e.id)?
                }
            }
            Ok(())
        })
    }
    pub fn update(&self, e: &Entry, cfg: &Value) -> Result<Entry> {
        self.writable()?;
        endpoint(cfg)?;
        self.tx(|t| {
            self.current(t, e)?;
            end_flows(t, e.id)?;
            t.execute(
                "UPDATE mcp_servers SET config=?, approved=0, revision=revision+1,
               generation=generation+1 WHERE id=?",
                params![cfg.to_string(), e.id],
            )
            .map_err(db)?;
            self.entries(t, e.catalog, None)?
                .into_iter()
                .find(|x| x.id == e.id)
                .ok_or_else(invalid)
        })
    }
    pub fn remove(&self, e: &Entry) -> Result<()> {
        self.writable()?;
        self.tx(|t| {
            self.current(t, e)?;
            end_flows(t, e.id)?;
            t.execute("DELETE FROM mcp_servers WHERE id=?", [e.id])
                .map_err(db)?;
            Ok(())
        })
    }
    pub fn visibility(&self, e: &Entry, v: &Visibility) -> Result<()> {
        self.writable()?;
        if e.catalog != Catalog::Host
            || v.agents_off.iter().any(|a| check_name(a).is_err())
            || v.workspaces.iter().flatten().any(|w| !text(w))
        {
            return Err(invalid());
        }
        self.tx(|t| {
            self.current(t, e)?;
            let ws = v.workspaces.as_ref().map(|w| json!(w).to_string());
            t.execute(
                "UPDATE mcp_servers SET agents_off=?1,workspaces=?2,shared=?3,
                 generation=generation+1 WHERE id=?4 AND
                 (agents_off!=?1 OR workspaces IS NOT ?2 OR shared!=?3)",
                params![json!(v.agents_off).to_string(), ws, v.shared_process, e.id],
            )
            .map_err(db)?;
            Ok(())
        })
    }
    fn snapshot(&self, t: &Connection, agent: &str) -> Result<Launch> {
        require_enabled(t, &self.scope.bot)?;
        check_name(agent)?;
        if self.chat_agent(t)? != agent {
            return Err(denied());
        }
        let visible:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=?
            AND id=? AND visible AND NOT retired AND NOT linked AND NOT background)",
            [&self.scope.bot,&self.scope.session],|r|r.get(0)).map_err(db)?;
        if !visible {return Err(denied());}
        let session_epoch=t.query_row("SELECT epoch FROM mcp_session_epochs WHERE bot=? AND session=?",
            [&self.scope.bot,&self.scope.session],|r|r.get(0)).optional().map_err(db)?.unwrap_or(0);
        let (opted, epoch, ws) = self.grant(t)?;
        let mut servers = self.entries(t, Catalog::Bot, Some((agent, &ws)))?;
        if opted {
            let own: HashSet<_> = servers.iter().map(|e| e.name.clone()).collect();
            servers.extend(
                self.entries(t, Catalog::Host, Some((agent, &ws)))?
                    .into_iter()
                    .filter(|e| !own.contains(&e.name)),
            );
        }
        Ok(Launch {
            scope: self.scope.clone(),
            instance: self.host.instance.clone(),
            epoch,
            host_servers:opted,
            session_epoch,
            agent: agent.into(),
            servers,
        })
    }
    pub fn launch(&self, agent: &str) -> Result<Launch> {
        self.tx(|t| self.snapshot(t, agent))
    }
    pub(crate) fn restart(&self, launch:&Launch)->Result<()> {
        self.writable()?;
        self.tx(|t|{
            if self.snapshot(t,&launch.agent)?!=*launch {return Err(fault("stale_revision"));}
            t.execute("INSERT INTO mcp_session_epochs VALUES(?,?,1) ON CONFLICT(bot,session)
                DO UPDATE SET epoch=epoch+1",[&self.scope.bot,&self.scope.session]).map_err(db)?;
            Ok(())
        })
    }
    pub fn stale(&self, launch: &Launch) -> Result<bool> {
        Ok(self.launch(&launch.agent)? != *launch)
    }
    /// Describe one approved remote connector. This grants no authority to
    /// dispatch a call. Recheck the launch at the point of use.
    #[cfg(feature = "connectors")]
    pub fn remote_schema(&self, launch: &Launch, name: &str) -> Result<Value> {
        let Endpoint::Http(_) = self.connect(launch, name)? else {
            return Err(denied());
        };
        let mut schema = waing_connectors::mcp::proxy::schema();
        schema["properties"]["server"]["enum"] = json!([name]);
        Ok(schema)
    }

    /// Admission boundary for the local transport. Recheck on every request,
    /// including a resumed relay. A saved launch alone conveys no authority.
    pub fn connect(&self, launch: &Launch, name: &str) -> Result<Endpoint> {
        self.writable()?;
        self.tx(|t| {
            let live = self.snapshot(t, &launch.agent)?;
            if live != *launch {
                return Err(denied());
            }
            let e = live
                .servers
                .iter()
                .find(|e| e.name == name)
                .ok_or_else(denied)?;
            let raw: String = t
                .query_row("SELECT config FROM mcp_servers WHERE id=?", [e.id], |r| {
                    r.get(0)
                })
                .map_err(db)?;
            endpoint(&serde_json::from_str(&raw).map_err(|_| invalid())?)
        })
    }
}

// TEMP tables stay on the host's single connection. Scope and instance are
// also checked on the handle because row IDs can recur after a restart.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignIn {
    Starting,
    Waiting,
    Done,
    Failed,
}
pub struct Attempt {
    instance: String,
    scope: Scope,
    id: i64,
}
pub struct Check {
    launch: Launch,
    instance: String,
    scope: Scope,
    id: i64,
    run: i64,
    allowed: HashSet<String>,
    budget: CheckBudget,
}
impl Check {
    pub fn leader(&self) -> bool {
        self.id == self.run
    }
}
fn end_flows(t: &Connection, server: i64) -> Result<()> {
    t.execute(
        "UPDATE mcp_flows SET state='failed' WHERE server=? AND state IN ('starting','waiting')",
        [server],
    )
    .map_err(db)?;
    Ok(())
}

impl BotMcp<'_> {
    /// The supervised provider calls ready only when its authorization page
    /// exists, and finish only after exchanging its own validated callback.
    /// The catalog never receives a code, token, URL or provider error.
    pub fn sign_in(&self, e: &Entry) -> Result<Attempt> {
        self.writable()?;
        self.tx(|t| {
            let launch=self.snapshot(t,&self.chat_agent(t)?)?;
            self.begin_sign_in(t,e,&launch)
        })
    }
    // A trusted adapter may hold an entry from before approval. Resolve the
    // current generation under this transaction before superseding any flow.
    fn begin_sign_in(&self,t:&Connection,e:&Entry,launch:&Launch)->Result<Attempt> {
        if !self.current(t,e)? || !launch.servers().iter().any(|live|live.id==e.id
            && live.catalog==e.catalog && live.revision==e.revision && live.transport==Transport::Http) {
            return Err(denied());
        }
        end_flows(t,e.id)?;
        t.execute("DELETE FROM mcp_flows WHERE expiry<unixepoch()-60",[]).map_err(db)?;
        t.execute("INSERT INTO mcp_flows(server,state,expiry,stamp)
            VALUES(?,'starting',unixepoch()+600,?)",
            params![e.id,panel::fingerprint(launch)]).map_err(db)?;
        Ok(Attempt{instance:self.host.instance.clone(),scope:self.scope.clone(),id:t.last_insert_rowid()})
    }
    fn attempt(&self, t: &Connection, a: &Attempt) -> Result<(SignIn, i64)> {
        if a.instance != self.host.instance || a.scope != *self.scope {
            return Err(denied());
        }
        let (state, server, expired, stamp): (String, i64, bool, String) = t
            .query_row(
                "SELECT state,server,expiry<=unixepoch(),stamp FROM mcp_flows WHERE id=?",
                [a.id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?,r.get(3)?)),
            )
            .optional()
            .map_err(db)?
            .ok_or_else(denied)?;
        // A callback cannot restore consent after opt-out/regrant, restart
        // or a visibility change. Check even when there is no panel handle.
        if !expired && matches!(state.as_str(),"starting"|"waiting")
            && panel::fingerprint(&self.snapshot(t,&self.chat_agent(t)?)?)!=stamp {
            return Ok((SignIn::Failed,server));
        }
        let status = match state.as_str() {
            "done" => SignIn::Done,
            "waiting" if !expired => SignIn::Waiting,
            "starting" if !expired => SignIn::Starting,
            _ => SignIn::Failed,
        };
        Ok((status, server))
    }
    pub fn status(&self, a: &Attempt) -> Result<SignIn> {
        self.tx(|t| Ok(self.attempt(t, a)?.0))
    }
    fn transition(&self, a: &Attempt, from: SignIn, to: &str) -> Result<()> {
        self.writable()?;
        self.tx(|t| {
            require_enabled(t, &self.scope.bot)?;
            let (state, server) = self.attempt(t, a)?;
            if state != from {
                return Err(fault("attempt_ended"));
            }
            t.execute("UPDATE mcp_flows SET state=? WHERE id=?", params![to, a.id])
                .map_err(db)?;
            if to == "done" {
                t.execute(
                    "UPDATE mcp_servers SET generation=generation+1 WHERE id=?",
                    [server],
                )
                .map_err(db)?;
            }
            Ok(())
        })
    }
    pub fn ready(&self, a: &Attempt) -> Result<()> {
        self.transition(a, SignIn::Starting, "waiting")
    }
    pub fn finish(&self, a: &Attempt) -> Result<()> {
        self.transition(a, SignIn::Waiting, "done")
    }
    pub fn cancel(&self, a: &Attempt) -> Result<()> {
        self.writable()?;
        self.tx(|t| {
            self.attempt(t, a)?;
            t.execute(
                "UPDATE mcp_flows SET state='failed' WHERE id=? AND state IN ('starting','waiting')",
                [a.id],
            ).map_err(db)?;
            Ok(())
        })
    }
    pub fn sign_out(&self, e: &Entry) -> Result<()> {
        self.writable()?;
        self.tx(|t| {
            self.current(t, e)?;
            end_flows(t, e.id)?;
            t.execute(
                "UPDATE mcp_servers SET generation=generation+1 WHERE id=?",
                [e.id],
            )
            .map_err(db)?;
            Ok(())
        })
    }
    /// Exactly one waiter starts a diagnostic for this effective catalog.
    /// Each client owns only its own wait. Discard abandoned requests.
    pub fn problems(&self, agent: &str, remote: bool) -> Result<Check> {
        self.writable()?;
        self.tx(|t| {
            let launch = self.snapshot(t, agent)?;
            let revisions: Vec<_> = launch
                .servers
                .iter()
                .map(|s| (s.id, s.generation))
                .collect();
            let key = json!([self.scope.bot, self.scope.session, agent, remote,
                launch.epoch, launch.session_epoch, revisions]).to_string();
            let allowed = launch
                .servers
                .iter()
                .filter(|e| !remote || e.transport == Transport::Http)
                .map(|e| e.name.clone())
                .collect();
            t.execute("DELETE FROM mcp_waiters WHERE expiry<=unixepoch()", [])
                .map_err(db)?;
            let run: Option<i64> = t
                .query_row(
                    "SELECT run FROM mcp_waiters WHERE check_key=? AND result IS NULL LIMIT 1",
                    [&key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?;
            t.execute(
                "INSERT INTO mcp_waiters(check_key,run,expiry) VALUES(?1,?2,
                 coalesce((SELECT MIN(expiry) FROM mcp_waiters WHERE run=?2),unixepoch()+60))",
                params![key, run],
            )
            .map_err(db)?;
            let id = t.last_insert_rowid();
            if run.is_none() {
                t.execute("UPDATE mcp_waiters SET run=id WHERE id=?", [id])
                    .map_err(db)?;
            }
            Ok(Check {
                launch,
                instance: self.host.instance.clone(),
                scope: self.scope.clone(),
                id,
                run: run.unwrap_or(id),
                allowed,
                budget: CheckBudget::new(Duration::from_secs(60))?,
            })
        })
    }
    fn check_owner(&self, check: &Check) -> Result<()> {
        if check.instance != self.host.instance || check.scope != *self.scope {
            return Err(denied());
        }
        Ok(())
    }
    /// Deliver only known, eligible server names. Provider messages, response
    /// bodies and credentials never enter the diagnostic queue.
    pub fn complete(&self, check: &Check, failed: &[&str]) -> Result<()> {
        self.check_owner(check)?;
        if !check.leader()
            || failed.len() > check.allowed.len()
            || failed.iter().any(|s| !check.allowed.contains(*s))
        {
            return Err(denied());
        }
        let result = json!(failed).to_string();
        check.budget.accept(result.len())?;
        self.tx(|t|{
            if self.snapshot(t,&check.launch.agent)? != check.launch {return Err(denied());}
            let n=t.execute(
              "UPDATE mcp_waiters SET result=? WHERE run=? AND expiry>unixepoch() AND result IS NULL",
              params![result,check.run]
            ).map_err(db)?;
            if n==0{return Err(fault("check_ended"))}
            Ok(())
        })
    }
    pub fn result(&self, check: &Check) -> Result<Option<Vec<String>>> {
        self.check_owner(check)?;
        self.tx(|t| {
            if self.snapshot(t, &check.launch.agent)? != check.launch {
                return Err(denied());
            }
            let result: Option<String> = t
                .query_row(
                    "SELECT result FROM mcp_waiters WHERE id=? AND expiry>unixepoch()",
                    [check.id],
                    |r| r.get(0),
                )
                .optional()
                .map_err(db)?
                .ok_or_else(|| fault("check_ended"))?;
            result
                .map(|s| serde_json::from_str(&s).map_err(|_| invalid()))
                .transpose()
        })
    }
    /// True tells the diagnostic adapter to stop the underlying operation.
    pub fn cancel_problems(&self, check: &Check) -> Result<bool> {
        self.check_owner(check)?;
        self.tx(|t| {
            let removed = t
                .execute(
                    "DELETE FROM mcp_waiters WHERE id=? AND result IS NULL",
                    [check.id],
                )
                .map_err(db)?;
            Ok(removed == 1
                && !t
                    .prepare("SELECT 1 FROM mcp_waiters WHERE run=?")
                    .and_then(|mut q| q.exists([check.run]))
                    .map_err(db)?)
        })
    }
}

pub struct CheckBudget(Instant);
impl CheckBudget {
    pub fn new(timeout: Duration) -> Result<Self> {
        if timeout.is_zero() || timeout > Duration::from_secs(60) {
            return Err(invalid());
        }
        Ok(Self(Instant::now() + timeout))
    }
    /// The adapter passes the cumulative byte count before buffering a chunk.
    pub fn accept(&self, total: usize) -> Result<()> {
        if Instant::now() >= self.0 {
            return Err(fault("timeout"));
        }
        if total > 2 * 1024 * 1024 {
            return Err(fault("result_too_large"));
        }
        Ok(())
    }
}

// Discovery projects only names and transport, never URL paths, arguments,
// headers or environment values. Preview input is never an executable plan.
impl BotMcp<'_> {
    pub fn preview(&self, catalog: Catalog, source: &str) -> Result<Vec<Preview>> {
        let source = source.trim();
        if source.len() > 256 * 1024 || source.is_empty() {
            return Err(invalid());
        }
        let mut found = vec![];
        if source.starts_with('{') || source.starts_with('"') && source.contains("\":") {
            let value = jsonc(source)?;
            let block = value
                .get("mcpServers")
                .or_else(|| value.get("servers"))
                .unwrap_or(&value);
            if block["command"].is_string()
                || block["url"].is_string()
                || block["httpUrl"].is_string()
            {
                found.push(json_preview(None, block)?);
            } else {
                for (name, cfg) in block.as_object().ok_or_else(invalid)? {
                    if let Ok(p) = json_preview(Some(name), cfg) {
                        found.push(p)
                    }
                }
            }
        } else {
            let lines = source.replace("\\\n", " ");
            for line in lines
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty() && !s.starts_with('#'))
            {
                let entry = line_preview(line.strip_prefix("$ ").unwrap_or(line))?;
                if let Some(old) = found.iter_mut().find(|p| p.name == entry.name) {
                    *old = entry
                } else {
                    found.push(entry)
                }
            }
        }
        if found.is_empty() {
            return Err(invalid());
        }
        let mut used: HashSet<_> = self.list(catalog)?.into_iter().map(|e| e.name).collect();
        for p in &mut found {
            let base = p.name.clone();
            let mut n = 2;
            while !used.insert(p.name.clone()) {
                let suffix = format!("-{n}");
                p.name = format!("{}{suffix}", &base[..base.len().min(64 - suffix.len())]);
                n += 1;
            }
        }
        Ok(found)
    }
}

// Strip JSONC trivia outside strings, keeping escaped quotes and https://.
fn jsonc(input: &str) -> Result<Value> {
    let mut s = String::new();
    let mut it = input.chars().peekable();
    let mut quoted = false;
    while let Some(ch) = it.next() {
        match ch {
            '"' => quoted = !quoted,
            '\\' if quoted => {
                s.push(ch);
                s.push(it.next().ok_or_else(invalid)?);
                continue;
            }
            '/' if !quoted && it.peek() == Some(&'/') => {
                it.by_ref().take_while(|&c| c != '\n').for_each(drop);
                continue;
            }
            '}' | ']' if !quoted && s.trim_end().ends_with(',') => {
                s.truncate(s.trim_end().len() - 1)
            }
            _ => {}
        }
        s.push(ch);
    }
    if s.starts_with('"') {
        s = format!("{{{s}}}")
    }
    serde_json::from_str(&s).map_err(|_| invalid())
}
fn name_from(parts: impl Iterator<Item = String>) -> String {
    let mut name = parts
        .map(|s| {
            s.to_ascii_lowercase()
                .chars()
                .filter(char::is_ascii_alphanumeric)
                .collect::<String>()
        })
        .filter(|s| {
            !matches!(
                s.as_str(),
                "" | "mcp"
                    | "server"
                    | "servers"
                    | "api"
                    | "www"
                    | "app"
                    | "com"
                    | "io"
                    | "dev"
                    | "ai"
            )
        })
        .collect::<Vec<_>>()
        .join("-");
    name.truncate(64);
    if name.is_empty() { "tool".into() } else { name }
}
fn json_preview(name: Option<&str>, cfg: &Value) -> Result<Preview> {
    if cfg["type"] == "sse" || cfg["transport"] == "sse" {
        return Err(invalid());
    }
    let (transport, automatic) = if let Some(url) = cfg
        .get("url")
        .or_else(|| cfg.get("httpUrl"))
        .and_then(Value::as_str)
    {
        let host = authority(url)?.split(':').next().ok_or_else(invalid)?;
        (
            Transport::Http,
            name_from(host.split('.').map(str::to_owned)),
        )
    } else {
        let cmd = cfg["command"]
            .as_str()
            .filter(|s| text(s))
            .ok_or_else(invalid)?;
        if !public_path(cmd) {
            return Err(invalid());
        }
        let args = command_args(cfg)?;
        let package = public_command(cmd, &args).ok().flatten().unwrap_or(cmd);
        let base = package
            .rsplit('/')
            .next()
            .unwrap_or(package)
            .split('@')
            .next()
            .unwrap_or("");
        (
            Transport::Command,
            name_from(base.split(['-', '_', '.']).map(str::to_owned)),
        )
    };
    let name = name.map(|s| s.replace('.', "-")).unwrap_or(automatic);
    check_name(&name)?;
    Ok(Preview { name, transport })
}
fn line_preview(line: &str) -> Result<Preview> {
    let mut words = Vec::new();
    let mut part = String::new();
    let mut quote = None;
    let mut it = line.chars();
    while let Some(c) = it.next() {
        match c {
            '$' | '\u{60}' | '\0' => return Err(invalid()),
            '\\' => part.push(it.next().ok_or_else(invalid)?),
            c if Some(c) == quote => quote = None,
            _ if quote.is_some() => part.push(c),
            '"' | '\'' => quote = Some(c),
            ';' | '&' | '|' | '<' | '>' => return Err(invalid()),
            c if c.is_whitespace() => {
                if !part.is_empty() {
                    words.push(std::mem::take(&mut part))
                }
            }
            _ => part.push(c),
        }
    }
    if quote.is_some() {
        return Err(invalid());
    }
    if !part.is_empty() {
        words.push(part)
    }
    let mut args = words.iter().map(String::as_str).peekable();
    let mut given = None;
    if matches!(args.peek(), Some(&"codex" | &"claude")) && words.get(1).is_some_and(|s| s == "mcp")
    {
        args.next();
        args.next();
        let add = args.next().ok_or_else(invalid)?;
        if !matches!(add, "add" | "add-json") {
            return Err(invalid());
        }
        while let Some(&word) = args.peek() {
            match word {
                "--" => {
                    args.next();
                    break;
                }
                "--url" => {
                    args.next();
                    break;
                }
                "--transport" | "-t" => {
                    args.next();
                    if !matches!(args.next(), Some("http" | "stdio")) {
                        return Err(invalid());
                    }
                }
                "--scope" | "-s" | "-e" | "--env" | "-H" | "--header" => {
                    args.next();
                    args.next().ok_or_else(invalid)?;
                }
                s if s.starts_with('-') => return Err(invalid()),
                _ if given.is_none() => given = args.next(),
                _ => break,
            }
        }
        if given.is_none() {
            return Err(invalid());
        }
        if add == "add-json" {
            return json_preview(given, &jsonc(args.next().ok_or_else(invalid)?)?);
        }
    }
    while args
        .peek()
        .is_some_and(|s| s.contains('=') && !s.contains("://"))
    {
        args.next();
    }
    let first = args.next().ok_or_else(invalid)?;
    if first.contains("://") {
        json_preview(given, &json!({"url":first}))
    } else {
        json_preview(
            given,
            &json!({"command":first,"args":args.collect::<Vec<_>>()}),
        )
    }
}

pub(crate) mod panel;
pub use panel::SignInOffer;
#[cfg(test)]
mod owner_tests;
#[cfg(feature="connectors")]
mod remote;
#[cfg(feature="connectors")]
pub use remote::RemoteSession;
