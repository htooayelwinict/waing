//! Typed boundary for an approved coding host. No personal CLI request can
//! supply a workspace, a proof of exit, an approval or a session grant.
use super::*;
use super::runtime::Binding;
use crate::imports::sha256;
use waing_core::runtime::Tools;

#[derive(PartialEq)]
pub struct Target {
    pub bot: String,
    pub workspace: String,
    pub work: i64,
    pub generation: i64,
    pub(super) chat: String,
    home: Option<String>,
    pub(super) item: String,
    report: Option<String>,
    pub(super) active: bool,
}

impl Target {
    // A legitimate stop can change activity or the report during dispatch.
    pub(super) fn same_binding(&self, other: &Self) -> bool {
        self.bot == other.bot && self.work == other.work && self.generation == other.generation
            && self.workspace == other.workspace && self.item == other.item
            && self.chat == other.chat && self.home == other.home
    }
}

pub struct Grant {
    pub identity: [u8; 32],
    pub bases: Vec<String>,
    pub branch: String,
    pub checks: Option<String>,
    pub pull_request: Option<String>,
}

#[derive(Clone, Copy)]
pub enum Control<'a> {
    ChooseBase(&'a str),
    Steer(&'a str),
    Stop,
    TakeOver {
        home: Option<&'a str>,
        goal: Option<&'a str>,
        /// Only supplied for a new chat. Call after admission. Reopening
        /// the same operation yields the original reserved session.
        new_chat: Option<&'a (dyn Fn() -> Result<String> + Sync)>,
    },
    ReleaseBotHome,
}

pub enum Outcome {
    BaseChosen,
    Steered,
    StopRequested,
    TookOver(String),
    Released(u64),
}

/// The approved driver owns admission, lookup by operation ID after an
/// interrupted call, and closing an unaccepted live session. It must compare
/// the target generation and grant again at dispatch. Only an uncommitted
/// admission_refused means the effect definitely did not start. No host
/// writer is held during driver calls.
pub trait Coding: Tools {
    fn approve(&self, work: &Target) -> Result<Grant>;
    fn apply(&self, work: &Target, operation: &str, command: Control<'_>) -> Result<Outcome>;
}

/// A borrowed handle to one authenticated coding driver and one retained
/// reservation. It cannot be serialized into personal panel data.
pub struct ApprovedWork<'a>{
    host:&'a Host,
    driver:&'a dyn Coding,
    pinned:Target,
    identity:[u8;32],
}

impl Host {
    pub fn coding_work<'a>(&'a self,bot:&str,work:&delegation::Work,driver:&'a dyn Coding)
        ->Result<ApprovedWork<'a>> {
        let pinned=self.lifecycle(|t|target(t,bot,work.id,work.generation))?;
        let grant=driver.approve(&pinned)?;
        verify(driver,&grant)?;
        Ok(ApprovedWork{host:self,driver,pinned,identity:grant.identity})
    }
}

impl ApprovedWork<'_> {
    pub(crate) fn binding(&self) -> Binding {
        Binding {
            workspace: self.pinned.workspace.clone(),
            session: self.pinned.chat.clone(),
            generation: self.pinned.generation,
            identity: self.identity,
        }
    }

    fn current(&self,job:&Target)->Result<Grant>{
        if !self.pinned.same_binding(job) {return Err(denied());}
        let grant=self.driver.approve(job)?;
        if grant.identity!=self.identity{return Err(denied());}
        verify(self.driver,&grant)?;
        Ok(grant)
    }
    pub fn request(&self,mut input:Value)->Result<Value>{
        if !matches!(input["action"].as_str(),Some("inspect"|"chooseBase"|"steer"|"stop"|"takeOver"|"releaseBotHome"))
            || input.get("workId").is_some() || input.get("generation").is_some(){return Err(invalid());}
        input["workId"]=json!(self.pinned.work);
        input["generation"]=json!(self.pinned.generation);
        let q=json!({"panel":"work","bot":self.pinned.bot,"roster":self.host.roster_id,"request":input});
        super::handle_with(self.host,&q,Some(self)).map(|mut v|v["data"].take())
    }
}

fn denied() -> waing_bots_wire::Fault {
    fault("coding_context_required")
}

fn unavailable() -> waing_bots_wire::Fault {
    fault("work_unavailable")
}

pub(super) fn target(t: &Transaction<'_>, bot: &str, work: i64, generation: i64) -> Result<Target> {
    prepare(t, bot)?;
    t.query_row(&format!(
        "{SCOPE} SELECT w.workspace,o.chat,(SELECT id FROM owned WHERE home),w.item,w.report,
            i.room=o.chat AND NOT i.human AND i.status<4 AND w.report IS NULL
         FROM work w JOIN work_origin o ON o.work=w.id AND o.generation=w.gen
         JOIN owned c ON c.id=o.chat JOIN work_items i ON i.id=w.item
         WHERE o.bot=?1 AND w.id=?3 AND w.gen=?4"
    ), params![bot,EXECUTOR,work,generation], |row| Ok(Target {
        bot:bot.into(), work, generation, workspace:row.get(0)?, chat:row.get(1)?,
        home:row.get(2)?, item:row.get(3)?, report:row.get(4)?, active:row.get(5)?,
    })).optional().map_err(db)?.ok_or_else(unavailable)
}

fn prose(v: &Value) -> Result<&str> {
    v.as_str().map(str::trim).filter(|s| !s.is_empty() && s.encode_utf16().count() <= 4000
        && !secret_like(s) && !s.chars().any(|c| c.is_control() && c != '\n')).ok_or_else(invalid)
}

fn command<'a>(job: &'a Target, r: &'a Value, action: &str) -> Result<Control<'a>> {
    match action {
        "chooseBase" => Ok(Control::ChooseBase(r["base"].as_str().filter(|s|
            matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()))
            .ok_or_else(invalid)?)),
        "steer" => Ok(Control::Steer(prose(&r["text"])?)),
        "stop" => Ok(Control::Stop),
        "takeOver" => {
            let home = match r["chat"].as_str() {
                Some("home") => Some(job.home.as_deref().ok_or_else(|| fault("chat_missing"))?),
                Some("new") => None,
                _ => return Err(invalid()),
            };
            Ok(Control::TakeOver { home, goal:r.get("goal").map(prose).transpose()?, new_chat:None })
        }
        "releaseBotHome" => Ok(Control::ReleaseBotHome),
        _ => Err(invalid()),
    }
}

fn inspect(job: &Target, grant: Option<&Grant>) -> Value {
    let mut data = json!({"kind":"reservation","workId":job.work,"generation":job.generation,
        "chatId":job.chat,"itemId":job.item,"report":job.report.as_deref().map(visible_text),
        "state":if job.report.is_some() { "settled" } else { "unknown" }});
    if let Some(g) = grant {
        data["workspace"] = json!({"branch":visible_text(&g.branch),
            "checks":g.checks.as_deref().map(visible_text),
            "pullRequest":g.pull_request.as_deref().map(visible_text)});
    }
    data
}

fn verify(driver: &dyn Coding, grant: &Grant) -> Result<()> {
    if driver.workspace_identity().ok().flatten() != Some(grant.identity) {
        return Err(denied());
    }
    Ok(())
}

fn takeover_session(t: &Transaction<'_>, bot: &str, op: &str) -> Result<Option<String>> {
    t.query_row("SELECT session FROM work_takeovers WHERE bot=? AND op=?",
        [bot,op], |r| r.get(0)).optional().map_err(db)
}

// Ordinary Chats::side can reuse a previously opened chat. A handover must
// allocate and bind its own chat in the same transaction, including on retry.
fn open_takeover(context: &ApprovedWork<'_>, job: &Target, op: &str, digest: &str) -> Result<String> {
    context.current(job)?;
    let bot = job.bot.as_str();
    context.host.lifecycle(|t| {
        if target(t,bot,job.work,job.generation)? != *job || !job.active {
            return Err(unavailable());
        }
        let pending: bool = t.query_row(
            "SELECT EXISTS(SELECT 1 FROM work_controls WHERE bot=? AND op=? AND digest=? AND result IS NULL)",
            [bot,op,digest], |r| r.get(0)).map_err(db)?;
        if !pending { return Err(fault("operation_conflict")); }
        if let Some(session) = takeover_session(t,bot,op)? {
            if chat(t,bot,&session)? { return Err(unavailable()); }
            return Ok(session);
        }
        let session: String = t.query_row(
            "INSERT INTO bot_chats(id,bot,viewer,agent,title,home,visible,background)
             VALUES(lower(hex(randomblob(16))),?,'owner',?,'Take over',0,1,0) RETURNING id",
            [bot,EXECUTOR], |r| r.get(0)).map_err(db)?;
        t.execute("INSERT INTO work_takeovers(bot,op,session) VALUES(?,?,?)",
            params![bot,op,session]).map_err(db)?;
        Ok(session)
    })
}

fn check_takeover(t: &Transaction<'_>, bot: &str, op: &str, home: Option<&str>, session: &str) -> Result<()> {
    let bound = match home {
        Some(id) => id == session,
        None => takeover_session(t,bot,op)?.as_deref() == Some(session),
    };
    if !bound || chat(t,bot,session)? != home.is_some() { return Err(unavailable()); }
    Ok(())
}

// A JSON null is a definitive refusal. SQL NULL remains an unresolved effect.
// Release only the refused choice, retaining the original operation digest.
fn refused(host: &Host, bot: &str, op: &str, digest: &str) -> Result<()> {
    host.lifecycle(|t| {
        let changed = t.execute("UPDATE work_controls SET result='null',base=NULL
            WHERE bot=? AND op=? AND digest=? AND result IS NULL", [bot,op,digest]).map_err(db)?;
        if changed != 1 { return Err(fault("operation_conflict")); }
        if let Some(session) = takeover_session(t,bot,op)? {
            t.execute("UPDATE bot_chats SET visible=0,retired=1
                WHERE id=? AND bot=? AND viewer='owner' AND agent=? AND NOT home
                AND NOT linked AND NOT background AND title='Take over'
                AND NOT EXISTS(SELECT 1 FROM bot_chat_messages WHERE session=bot_chats.id)
                AND NOT EXISTS(SELECT 1 FROM rooms WHERE id=bot_chats.id)",
                params![session,bot,EXECUTOR]).map_err(db)?;
        }
        Ok(())
    })
}

pub(super) fn request(
    host: &Host, bot: &str, r: &Value, action: &str, driver: Option<&ApprovedWork<'_>>,
) -> Result<Value> {
    let work = positive(&r["workId"])?;
    let generation = positive(&r["generation"])?;
    let job = host.lifecycle(|t| target(t, bot, work, generation))?;
    if action == "inspect" {
        let Some(driver) = driver else { return Ok(inspect(&job, None)) };
        let grant=driver.current(&job)?;
        return host.lifecycle(|t| {
            if target(t,bot,work,generation)? != job { return Err(unavailable()); }
            Ok(inspect(&job, Some(&grant)))
        });
    }
    let op = id(&r["operationId"])?;
    let mut control = command(&job, r, action)?;
    let context=driver.ok_or_else(denied)?;
    let grant=context.current(&job)?;
    let driver=context.driver;
    let digest = sha256(waing_bots_wire::canonical(&json!([r,grant.identity])).as_bytes());
    let (prior,fresh) = host.lifecycle(|t| {
        if target(t, bot, work, generation)? != job { return Err(unavailable()); }
        t.execute_batch("CREATE TABLE IF NOT EXISTS work_controls(
            bot TEXT, op TEXT, digest TEXT NOT NULL, work INTEGER, generation INTEGER,
            base TEXT, result TEXT, PRIMARY KEY(bot,op));
            CREATE TABLE IF NOT EXISTS work_takeovers(
            bot TEXT, op TEXT, session TEXT NOT NULL UNIQUE, PRIMARY KEY(bot,op));").map_err(db)?;
        let saved: Option<(String,Option<String>)> = t.query_row(
            "SELECT digest,result FROM work_controls WHERE bot=? AND op=?",
            [bot,op], |row| Ok((row.get(0)?,row.get(1)?)),
        ).optional().map_err(db)?;
        if let Some((previous, result)) = &saved {
            if *previous != digest { return Err(fault("operation_conflict")); }
            if let Some(raw) = result {
                if raw == "null" { return Err(fault("admission_refused")); }
                let data: Value = serde_json::from_str(raw).map_err(|_| fault("storage_error"))?;
                if let Control::TakeOver { home, .. } = control {
                    check_takeover(t,bot,op,home,data["sessionId"].as_str().ok_or_else(unavailable)?)?;
                }
                return Ok((Some(data),false));
            }
        }
        if !job.active && !matches!(control, Control::ReleaseBotHome) { return Err(unavailable()); }
        let base = if let Control::ChooseBase(base) = control {
            if !grant.bases.iter().any(|b| b == base) { return Err(denied()); }
            let conflict: bool = t.query_row(
                "SELECT EXISTS(SELECT 1 FROM work_controls
                 WHERE bot=? AND work=? AND generation=? AND base<>?)",
                params![bot,work,generation,base], |row| row.get(0),
            ).map_err(db)?;
            if conflict { return Err(fault("operation_conflict")); }
            Some(base)
        } else { None };
        if saved.is_none() {
            t.execute("INSERT INTO work_controls(bot,op,digest,work,generation,base) VALUES(?,?,?,?,?,?)",
                params![bot,op,digest,work,generation,base]).map_err(db)?;
        }
        Ok((None,saved.is_none()))
    })?;
    if let Some(data) = prior { return Ok(data); }
    let open = || open_takeover(context,&job,op,&digest);
    if let Control::TakeOver { home:None, new_chat, .. } = &mut control {
        *new_chat = Some(&open);
    }
    let outcome = match driver.apply(&job,op,control) {
        // Refusing a retry cannot prove the original attempt did nothing.
        Err(e) if fresh && e.code == "admission_refused" && !e.committed => {
            refused(host,bot,op,&digest)?;
            return Err(e);
        }
        result => result?,
    };
    context.current(&job)?;
    host.lifecycle(|t| {
        let current = target(t, bot, work, generation)?;
        if !current.same_binding(&job) { return Err(unavailable()); }
        let data = match (control, outcome) {
            (Control::ChooseBase(base), Outcome::BaseChosen) => json!({"base":base}),
            (Control::Steer(_), Outcome::Steered) => json!({"steered":true}),
            (Control::Stop, Outcome::StopRequested) => json!({"stopRequested":true}),
            (Control::ReleaseBotHome, Outcome::Released(n)) => json!({"released":n}),
            (Control::TakeOver { home, .. }, Outcome::TookOver(session)) => {
                check_takeover(t,bot,op,home,&session)?;
                json!({"sessionId":session})
            }
            _ => return Err(unavailable()),
        };
        let changed = t.execute("UPDATE work_controls SET result=?
            WHERE bot=? AND op=? AND digest=? AND result IS NULL",
            params![waing_bots_wire::canonical(&data),bot,op,digest]).map_err(db)?;
        if changed != 1 { return Err(fault("operation_conflict")); }
        Ok(data)
    })
}
