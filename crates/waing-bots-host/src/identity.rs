//! Owner-side identity and first-job admission. The host serializes mutations
//! with roster deletion. No provider calls or executable choices live here.
use crate::{
    Host, Result, fault, homes,
    session_adapter::known_choice,
    turns::{Audience, Scope},
};
use rusqlite::{Connection, OptionalExtension, params};
use sha2::{Digest, Sha256};
use std::{
    collections::HashSet,
    fs,
    io::Read,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

pub(crate) mod icon;
mod launch;
mod skills;
pub use skills::{
    OwnSkill, OwnSkillView, ProjectSkill, SkillProjectView, SkillRepository, scan_skill_projects,
};
#[cfg(test)]
mod tests;

pub const START_SETUP: &str = "Waing: you were just created. Start your first-run setup.";

fn storage(_: rusqlite::Error) -> waing_bots_wire::Fault {
    fault("storage_error")
}

fn check_home(db: &Connection, bot: &str, key: &str) -> Result<()> {
    if !db
        .prepare("SELECT 1 FROM bots WHERE id=? AND home_identity=?")
        .and_then(|mut query| query.exists(params![bot, key]))
        .map_err(storage)?
    {
        return Err(fault("home_conflict"));
    }
    Ok(())
}

// One authoritative version per bot. The projected bot.json is owned by the
// roster writer. A stale projection can never roll back a generation stamp.
pub(crate) const TABLES: &str = "
CREATE TABLE IF NOT EXISTS bot_picture(
 bot TEXT PRIMARY KEY, epoch TEXT NOT NULL DEFAULT (lower(hex(randomblob(16)))),
 revision INTEGER NOT NULL DEFAULT 0, avatar TEXT, outfit TEXT, color TEXT,
 png BLOB, generated_over TEXT, icon BLOB
);
CREATE TABLE IF NOT EXISTS bot_launch(
 bot TEXT PRIMARY KEY, agent TEXT NOT NULL, model TEXT, effort TEXT,
 template TEXT, skills TEXT NOT NULL, projects TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS bot_launch_options(
 bot TEXT PRIMARY KEY, fast_mode INTEGER, service_tier TEXT
);
CREATE TRIGGER IF NOT EXISTS drop_launch_options AFTER DELETE ON bots BEGIN
 DELETE FROM bot_launch_options WHERE bot=OLD.id;
END;
CREATE TRIGGER IF NOT EXISTS change_launch_agent AFTER UPDATE OF agent ON bot_launch
WHEN OLD.agent <> NEW.agent BEGIN
 DELETE FROM bot_launch_options WHERE bot=OLD.bot;
END;
CREATE TABLE IF NOT EXISTS bot_first_run(
 bot TEXT PRIMARY KEY, home TEXT NOT NULL, fingerprint TEXT NOT NULL, message TEXT,
 done INTEGER NOT NULL DEFAULT 0, other_send INTEGER NOT NULL DEFAULT 0,
 attempt INTEGER NOT NULL DEFAULT 0, operation TEXT,
 state TEXT NOT NULL DEFAULT 'ready'
);
CREATE TRIGGER IF NOT EXISTS drop_identity AFTER DELETE ON bots BEGIN
 DELETE FROM bot_first_run WHERE bot=OLD.id;
 DELETE FROM bot_picture WHERE bot=OLD.id;
 DELETE FROM bot_launch WHERE bot=OLD.id;
END;";

impl Host {
    fn identity_tx<T>(&self, bot: &str, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let mut db = self.connection()?;
        let tx = db.transaction().map_err(storage)?;
        if !tx
            .prepare("SELECT 1 FROM bots WHERE id=?")
            .and_then(|mut query| query.exists([bot]))
            .map_err(storage)?
        {
            return Err(fault("bot_missing"));
        }
        tx.execute_batch(TABLES).map_err(storage)?;
        let result = work(&tx)?;
        tx.commit().map_err(storage)?;
        Ok(result)
    }
    fn picture_tx<T>(&self, bot: &str, work: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
        let parent = homes::home_parent(&self.state, false)?;
        let dir = homes::validate_update(&self.state, &parent, bot)?;
        let key = homes::home_key(&parent, &dir)?;
        self.identity_tx(bot, |db| {
            check_home(db, bot, &key)?;
            db.execute("INSERT OR IGNORE INTO bot_picture(bot) VALUES(?)", [bot])
                .map_err(storage)?;
            work(db)
        })
    }
}

fn is_owner(s: &Scope) -> bool {
    s.host == "local" && s.audience == Audience::Owner
}
fn current(db: &Connection, s: &Scope) -> Result<bool> {
    Ok(is_owner(s) && crate::chats::owner_home(db, &s.bot)?.as_ref() == Some(&s.session))
}
fn require_owner(db: &Connection, s: &Scope) -> Result<()> {
    if current(db, s)? {
        Ok(())
    } else {
        Err(fault("access_denied"))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureStamp {
    pub revision: i64,
    pub epoch: String,
}
#[derive(Debug, PartialEq, Eq)]
pub struct BotPicture {
    pub stamp: PictureStamp,
    pub avatar: Option<String>,
    pub outfit: Option<String>,
    pub color: Option<String>,
    pub png: Option<Vec<u8>>,
    generated_over: Option<String>,
}
fn picture(db: &Connection, bot: &str) -> Result<BotPicture> {
    db.query_row(
        "SELECT epoch,revision,avatar,outfit,color,png,generated_over FROM bot_picture WHERE bot=?",
        [bot],
        |r| {
            Ok(BotPicture {
                stamp: PictureStamp {
                    epoch: r.get(0)?,
                    revision: r.get(1)?,
                },
                avatar: r.get(2)?,
                outfit: r.get(3)?,
                color: r.get(4)?,
                png: r.get(5)?,
                generated_over: r.get(6)?,
            })
        },
    )
    .map_err(storage)
}
const MASCOTS: &[&str] = &[
    "A1", "B1", "D1", "E1", "F1", "G1", "H1", "H2", "I1", "J1", "K2", "L2", "M1", "N1", "O1",
    "P3", "Q1", "R3", "S2", "T1",
];
fn mascot(value: &str) -> Option<&str> {
    let id = value.strip_prefix("mascot:")?;
    MASCOTS.contains(&id).then_some(id)
}
/// Use host randomness on creation or shuffle. A stored S2 remains readable.
pub fn pick_mascot(current: Option<&str>, index: usize) -> String {
    let shown = current.and_then(mascot);
    let mut choices = MASCOTS.iter().copied().filter(|id| *id != "S2" && Some(*id) != shown);
    let count = choices.clone().count();
    format!("mascot:{}", choices.nth(index % count).unwrap_or("A1"))
}
fn validate_avatar(value: Option<&str>) -> Result<()> {
    if value.is_some_and(|s| {
        s.starts_with("upload:")
            || s.starts_with("mascot:") && mascot(s).is_none()
            || s.is_empty()
            || s.len() > 128
            || s.chars().any(char::is_control)
    }) {
        return Err(fault("bot_avatar_invalid"));
    }
    Ok(())
}
/// Preflight a create request before the roster or Home is changed.
pub fn validate_launch_look(
    avatar: Option<&str>,
    outfit: Option<&str>,
    color: Option<&str>,
) -> Result<()> {
    validate_avatar(avatar)?;
    if outfit.is_some_and(|o| {
        !(1..=40).contains(&o.len())
            || !o.bytes().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'-')
    }) || color.is_some_and(|c| {
        c.len() != 7
            || !c.starts_with('#')
            || !c[1..].bytes().all(|x| x.is_ascii_hexdigit() && !x.is_ascii_uppercase())
    }) {
        return Err(fault("bot_avatar_invalid"));
    }
    Ok(())
}
fn valid_png(png: &[u8]) -> bool {
    if !(24..=2 * 1024 * 1024).contains(&png.len())
        || !png.starts_with(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR")
    {
        return false;
    }
    let side = u32::from_be_bytes(png[16..20].try_into().unwrap());
    (512..=2000).contains(&side) && png[16..20] == png[20..24]
}
impl Host {
    pub fn picture(&self, bot: &str) -> Result<BotPicture> {
        self.picture_tx(bot, |db| picture(db, bot))
    }
    /// The catalog and authoritative picture share the same row. Never upgrade
    /// an old catalog stamp into permission to overwrite a newer selection.
    pub fn generation_stamp(&self, bot: &str, seen: &PictureStamp) -> Result<PictureStamp> {
        if seen.revision < 0 {
            return Err(fault("invalid_request"));
        }
        self.picture_tx(bot, |_| Ok(seen.clone()))
    }
    /// Explicit owner repair (including clearing to the initial). Revoke all prior stamps.
    pub fn repair_picture(&self, bot: &str, avatar: Option<&str>) -> Result<BotPicture> {
        validate_avatar(avatar)?;
        self.picture_tx(bot, |db| {
            db.execute(
                "UPDATE bot_picture SET epoch=lower(hex(randomblob(16))), revision=1,
                 avatar=?, png=NULL, generated_over=NULL, icon=NULL WHERE bot=?",
                params![avatar, bot],
            )
            .map_err(storage)?;
            picture(db, bot)
        })
    }
    /// None leaves the picture alone. The outfit and tile arguments are
    /// the complete new look (None clears that field).
    pub fn set_picture(
        &self,
        bot: &str,
        avatar: Option<&str>,
        outfit: Option<&str>,
        color: Option<&str>,
        look_at: Option<&PictureStamp>,
    ) -> Result<BotPicture> {
        validate_launch_look(avatar, outfit, color)?;
        self.picture_tx(bot, |db| {
            let prior = picture(db, bot)?;
            let restore = look_at.is_some_and(|s| {
                s.epoch == prior.stamp.epoch
                    && s.revision.checked_add(1) == Some(prior.stamp.revision)
            });
            let chosen = avatar.or(if restore {
                prior.generated_over.as_deref()
            } else {
                None
            });
            db.execute(
                "UPDATE bot_picture SET revision=revision+1, avatar=coalesce(?1,avatar),
                 outfit=?2,color=?3, png=CASE WHEN ?1 IS NULL THEN png END,
                 generated_over=NULL,icon=NULL WHERE bot=?4",
                params![chosen, outfit, color, bot],
            )
            .map_err(storage)?;
            picture(db, bot)
        })
    }
    /// Generation passes the stamp read before starting. Manual upload omits it.
    pub fn upload_picture(
        &self,
        bot: &str,
        expected: Option<&PictureStamp>,
        png: &[u8],
    ) -> Result<BotPicture> {
        self.upload_guarded(bot,expected,expected.is_some(),png)
    }
    pub(crate) fn upload_guarded(&self,bot:&str,expected:Option<&PictureStamp>,
                                 generated:bool,png:&[u8])->Result<BotPicture>{
        if !valid_png(png) {
            return Err(fault("bot_avatar_invalid"));
        }
        let digest = format!("{:x}", Sha256::digest(png));
        let version = format!("upload:{}", &digest[..16]);
        self.picture_tx(bot, |db| {
            let prior = picture(db, bot)?;
            if expected.is_some_and(|s| s != &prior.stamp) {
                return Err(fault("bot_avatar_changed"));
            }
            let over = prior
                .avatar
                .filter(|s| generated && mascot(s).is_some());
            db.execute(
                "UPDATE bot_picture SET revision=revision+1, avatar=?, png=?,
                 generated_over=?, icon=NULL WHERE bot=?",
                params![version, png, over, bot],
            )
            .map_err(storage)?;
            picture(db, bot)
        })
    }
}

#[derive(Default)]
pub struct IconWant {
    pub wanted: bool,
    pub current: bool,
}
fn icon_wanted(db: &Connection, bot: &str, look: &str) -> Result<IconWant> {
    let pic = picture(db, bot)?;
    let Some(id) = pic.avatar.as_deref().and_then(mascot) else {
        return Ok(IconWant::default());
    };
    let outfit = pic.outfit.as_deref().unwrap_or("none");
    let tile = pic
        .color
        .as_deref()
        .filter(|s| *s != "#b3dbf4")
        .and_then(|s| s.strip_prefix('#'))
        .unwrap_or("plain");
    let suffix = format!("{id}-{tile}-{outfit}");
    let current = (look == format!("v1-{suffix}")
        || id == "G1" && outfit == "hard-hat" && look == format!("v2-{suffix}"))
        && crate::store::require_switch(db).is_ok();
    Ok(IconWant {
        current,
        wanted: current
            && db
                .prepare("SELECT 1 FROM bot_picture WHERE bot=? AND icon IS NULL")
                .and_then(|mut query| query.exists([bot]))
                .map_err(storage)?,
    })
}
impl Host {
    pub fn icon_wanted(&self, bot: &str, look: &str) -> Result<IconWant> {
        self.picture_tx(bot, |db| icon_wanted(db, bot, look))
    }
    /// The native image decoder validates checksums, row filters and bounded
    /// inflation outside the writer lock. Recheck the look after it returns.
    pub fn store_icon(
        &self,
        bot: &str,
        look: &str,
        png: &[u8],
        decode: impl FnOnce(&[u8]) -> bool,
    ) -> Result<bool> {
        if !self.icon_wanted(bot, look)?.current {
            return Ok(false);
        }
        if !valid_png(png) || !decode(png) {
            return Err(fault("bot_avatar_invalid"));
        }
        self.picture_tx(bot, |db| {
            let want = icon_wanted(db, bot, look)?;
            if want.wanted {
                db.execute(
                    "UPDATE bot_picture SET icon=? WHERE bot=?",
                    params![png, bot],
                )
                .map_err(storage)?;
            }
            Ok(want.current)
        })
    }
    pub fn slack_icon(&self, bot: &str) -> Result<Option<Vec<u8>>> {
        self.picture_tx(bot, |db| {
            db.query_row("SELECT icon FROM bot_picture WHERE bot=?", [bot], |r| {
                r.get(0)
            })
            .map_err(storage)
        })
    }
}

/// Inputs come from the host catalog, never from a shared proposal. The
/// package installer applies the reviewed seed, setup note and paused rules.
pub struct Template<'a> {
    pub id: &'a str,
    pub skills: &'a [&'a str],
    pub schedules: &'a [&'a str],
    pub first_steps: &'a str,
    pub connectors: &'a [&'a str],
}
#[derive(Default)]
pub struct TemplatePlan<'a> {
    pub template: Option<&'a str>,
    pub skills: Vec<&'a str>,
    pub paused_schedules: &'a [&'a str],
    pub first_steps: &'a str,
    pub connectors: &'a [&'a str],
}
pub fn template_plan<'a>(catalog: &[Template<'a>], id: &str, kept: &[&str]) -> TemplatePlan<'a> {
    match catalog.iter().find(|t| t.id == id) {
        Some(t) => TemplatePlan {
            template: Some(t.id),
            skills: t
                .skills
                .iter()
                .copied()
                .filter(|s| kept.contains(s))
                .collect(),
            paused_schedules: t.schedules,
            first_steps: t.first_steps,
            connectors: t.connectors,
        },
        None => TemplatePlan::default(),
    }
}
pub fn template_suggestions() -> Result<()> {
    Err(fault("bot_suggestions_removed"))
}

#[derive(Default, Debug, Clone, PartialEq, Eq)]
pub struct BotLaunch {
    pub agent: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub fast_mode: Option<bool>,
    pub service_tier: Option<String>,
    pub template: Option<String>,
    pub skills: Vec<String>,
    pub projects: Vec<String>,
}
impl Host {
    /// Only owner Home switches change defaults. The caller resolves the
    /// selected skill projects against its registered repository inventory.
    pub fn save_bot_launch(
        &self,
        s: &Scope,
        launch: &BotLaunch,
        template: &TemplatePlan<'_>,
        projects: &[&str],
    ) -> Result<()> {
        launch.validate()?;
        if projects.len() > 20 || projects.iter().any(|id| id.is_empty()) {
            return Err(fault("invalid_request"));
        }
        let selected =
            serde_json::to_string(&template.skills).map_err(|_| fault("invalid_request"))?;
        let projects = serde_json::to_string(projects).map_err(|_| fault("invalid_request"))?;
        self.identity_tx(&s.bot, |db| {
            require_owner(db, s)?;
            db.execute(
                "INSERT OR REPLACE INTO bot_launch(bot,agent,model,effort,template,skills,projects)
                 VALUES(?,?,?,?,?,?,?)",
                params![
                    s.bot,
                    launch.agent,
                    launch.model,
                    launch.effort,
                    template.template,
                    selected,
                    projects,
                ],
            )
            .map_err(storage)?;
            launch.save_options(db, &s.bot)
        })
    }
    pub fn bot_launch(&self, bot: &str) -> Result<BotLaunch> {
        Ok(self.configured_bot_launch(bot)?.unwrap_or_else(|| BotLaunch {
            agent: "claude".into(),
            ..Default::default()
        }))
    }
    /// Distinguish a saved choice (including an explicit Claude selection)
    /// from an untouched bot whose adapter supplies the initial agent.
    pub fn configured_bot_launch(&self, bot: &str) -> Result<Option<BotLaunch>> {
        self.identity_tx(bot, |db| {
            let row = db.query_row(
                "SELECT agent,model,effort,template,skills,projects,fast_mode,service_tier
                 FROM bot_launch LEFT JOIN bot_launch_options USING(bot) WHERE bot=?",
                [bot],
                |r| {
                    let launch = BotLaunch {
                        agent:r.get(0)?, model:r.get(1)?, effort:r.get(2)?, template:r.get(3)?,
                        fast_mode: r.get(6)?, service_tier: r.get(7)?, ..Default::default()
                    };
                    Ok((launch, r.get::<_,String>(4)?, r.get::<_,String>(5)?))
                }
            ).optional().map_err(storage)?;
            let Some((mut launch, skills, projects)) = row else { return Ok(None) };
            launch.skills = serde_json::from_str(&skills).map_err(|_| fault("storage_error"))?;
            launch.projects =
                serde_json::from_str(&projects).map_err(|_| fault("storage_error"))?;
            Ok(Some(launch))
        })
    }
}

/// Trusted host-side repository choice. Remote and missing projects never
/// trigger a filesystem read.
#[derive(Clone, Copy)]
pub enum Project<'a> {
    Local(&'a Path),
    Remote,
    Missing,
}
pub struct ProjectScan {
    pub status: &'static str,
    pub skills: Vec<Skill>,
}
pub struct Skill {
    pub name: String,
    pub description: String,
    pub folder: PathBuf,
}

fn declared(text: &str, key: &str) -> Option<String> {
    let mut lines = text.lines().peekable();
    while let Some(line) = lines.next() {
        if let Some(value) = line.strip_prefix(key) {
            let raw = value.trim();
            let value = if raw.is_empty() || raw.starts_with(['|', '>']) {
                let mut block = String::new();
                while let Some(line) = lines
                    .next_if(|line| line.trim().is_empty() || line.starts_with(char::is_whitespace))
                {
                    block.push(' ');
                    block.push_str(line.trim());
                }
                block
            } else if raw.starts_with('"') {
                serde_json::from_str(raw).ok()?
            } else if let Some(inner) = raw.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')) {
                inner.replace("''", "'")
            } else {
                raw.to_owned()
            };
            let flat = value.split_whitespace().collect::<Vec<_>>().join(" ");
            return (!flat.is_empty()).then_some(flat);
        }
    }
    None
}

fn admit_skill(folder: &Path) -> Option<Skill> {
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(folder.join("SKILL.md"))
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut text = String::new();
    file.take(256 * 1024).read_to_string(&mut text).ok()?;
    let normalized = text.replace("\r\n", "\n");
    let header = normalized.strip_prefix("---\n")?.split_once("\n---")?.0;
    Some(Skill {
        name: declared(header, "name:")?,
        description: declared(header, "description:")?,
        folder: folder.into(),
    })
}
fn scan_directory(folder: &Path, depth: u8, seen: &mut HashSet<PathBuf>, skills: &mut Vec<Skill>) {
    let Ok(real) = folder.canonicalize() else {
        return;
    };
    if !real.is_dir() || !seen.insert(real.clone()) {
        return;
    }
    if let Some(skill) = admit_skill(&real) {
        skills.push(skill)
    }
    if depth > 0
        && let Ok(entries) = fs::read_dir(real)
    {
        for entry in entries.flatten() {
            if entry
                .file_type()
                .is_ok_and(|k| k.is_dir() || k.is_symlink())
            {
                scan_directory(&entry.path(), depth - 1, seen, skills);
            }
        }
    }
}
pub fn scan_project(project: Project<'_>) -> ProjectScan {
    skills::scan_with_root(project).0
}
/// Return only selected skill folders, never project settings or commands.
/// The native agent adapter refreshes the actual directory links.
pub fn skill_links(projects: &[ProjectScan], disabled: &[&str]) -> Vec<(String, PathBuf)> {
    let mut used = HashSet::new();
    let mut links = Vec::new();
    for skill in projects.iter().flat_map(|p| &p.skills) {
        if disabled.contains(&skill.name.as_str()) {
            continue;
        }
        let Some(name) = skill.folder.file_name() else {
            continue;
        };
        let base = name.to_string_lossy().replace(
            |c: char| !c.is_ascii_alphanumeric() && !".-_".contains(c),
            "-",
        );
        let mut link = base.clone();
        let mut n = 2;
        while !used.insert(link.to_ascii_lowercase()) {
            link = format!("{base}-{n}");
            n += 1;
        }
        links.push((link, skill.folder.clone()));
    }
    links
}

/// Inputs are resolved by the host's owner-Home adapter. Created replays
/// must never act as Open, which may consume the single automatic retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trigger {
    Created,
    Open,
    TryAgain,
}
/// Pending includes a lost admission reply. Only definitive journal evidence
/// of an unanswered end permits a retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState {
    Pending,
    Accepted,
    Rejected,
    EndedSilent,
    Answered,
}
#[derive(Debug)]
pub struct Kickoff {
    pub id: String,
    pub fingerprint: String,
    pub text: String,
    pub state: JobState,
}
fn pending_job(db: &Connection, s: &Scope) -> Result<Option<Kickoff>> {
    let info = db
        .query_row(
            "SELECT operation,fingerprint,message,state FROM bot_first_run
         WHERE bot=? AND home=? AND operation IS NOT NULL",
            params![s.bot, s.session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?)),
        )
        .optional()
        .map_err(storage)?;
    let Some((id, fingerprint, text, state)) = info else {
        return Ok(None);
    };
    let state = match state.as_str() {
        "pending" => JobState::Pending,
        "accepted" => JobState::Accepted,
        "rejected" => JobState::Rejected,
        "silent" => JobState::EndedSilent,
        "answered" => JobState::Answered,
        _ => return Err(fault("storage_error")),
    };
    Ok(Some(Kickoff {
        id,
        fingerprint,
        text,
        state,
    }))
}

impl Host {
    /// Bind reviewed first text to the newly created bot and its current
    /// owner Home. Taking over a workspace has rules but no greeting.
    pub fn start_first_run(&self, s: &Scope, greeting: Option<&str>) -> Result<()> {
        if greeting.is_some_and(|s| s.trim().is_empty() || s.len() > waing_bots_wire::MAX_BODY) {
            return Err(fault("invalid_request"));
        }
        let payload = serde_json::json!(["bot-created", s.bot, s.session, greeting]);
        let fingerprint = format!("{:x}", Sha256::digest(payload.to_string()));
        self.identity_tx(&s.bot, |db| {
            require_owner(db, s)?;
            db.execute(
                "INSERT OR IGNORE INTO bot_first_run(bot,home,fingerprint,message) VALUES(?,?,?,?)",
                params![s.bot, s.session, fingerprint, greeting],
            )
            .map_err(storage)?;
            if !db
                .prepare("SELECT 1 FROM bot_first_run WHERE bot=? AND home=? AND fingerprint=?")
                .and_then(|mut query| query.exists(params![s.bot, s.session, fingerprint]))
                .map_err(storage)?
            {
                return Err(fault("operation_conflict"));
            }
            Ok(())
        })
    }
    pub fn in_first_run(&self, s: &Scope) -> Result<bool> {
        self.identity_tx(&s.bot, |db| {
            Ok(current(db, s)?
                && db
                    .prepare("SELECT 1 FROM bot_first_run WHERE bot=? AND home=? AND done=0")
                    .and_then(|mut query| query.exists(params![s.bot, s.session]))
                    .map_err(storage)?)
        })
    }
    /// The structured journal supplies the opener of the answered turn.
    /// A teammate reply prevents a silent retry but cannot end owner rules.
    pub fn first_reply(&self, s: &Scope, owner_opened: bool) -> Result<bool> {
        self.identity_tx(&s.bot, |db| {
            if !current(db, s)? {
                return Ok(false);
            }
            let changed=db.execute(
                "UPDATE bot_first_run SET done=?,other_send=2 WHERE bot=? AND home=? AND done=0",
                params![owner_opened,s.bot,s.session]
            ).map_err(storage)?;
            Ok(owner_opened && changed == 1)
        })
    }
    /// A refused owner send disables automatic retries only. Any other
    /// non-kickoff submission also blocks the owner's Try again.
    pub fn other_submission(&self, s: &Scope, rejected: bool) -> Result<()> {
        self.identity_tx(&s.bot, |db| {
            require_owner(db, s)?;
            db.execute(
                "UPDATE bot_first_run SET other_send=max(other_send,?) WHERE bot=? AND home=?",
                params![if rejected { 1 } else { 2 }, s.bot, s.session],
            )
            .map_err(storage)?;
            Ok(())
        })
    }
    /// Read for reconciliation only. A stored token is never another grant.
    pub fn kickoff_status(&self, s: &Scope) -> Result<Option<Kickoff>> {
        self.identity_tx(&s.bot, |db| {
            require_owner(db, s)?;
            pending_job(db, s)
        })
    }

    /// Commit before giving a sender the new operation id. A killed or
    /// disconnected sender cannot reclaim an unresolved operation.
    pub fn claim_kickoff(&self, s: &Scope, trigger: Trigger) -> Result<Option<Kickoff>> {
        self.claim_job(s, trigger, None)
    }

    /// A personal owner supplies the approved operation, never the greeting.
    /// An interrupted attempt can only recover that same operation. No caller
    /// can turn a replacement Home or an imported conversation into a new Bot.
    pub(crate) fn owner_setup(&self, s: &Scope, op: &str) -> Result<Kickoff> {
        self.claim_job(s, Trigger::Created, Some(op))?.ok_or_else(|| fault("stale_revision"))
    }

    fn claim_job(&self, s: &Scope, trigger: Trigger, owner_op: Option<&str>) -> Result<Option<Kickoff>> {
        if !is_owner(s) {
            return Err(fault("access_denied"));
        }
        self.check_bot_start(&s.bot)?;
        self.identity_tx(&s.bot, |db| {
            require_owner(db, s)?;
            crate::store::require_enabled(db, &s.bot)?;
            let mut trigger = trigger;
            if let Some(op) = owner_op {
                if !db.prepare("SELECT 1 FROM bot_setup_origins WHERE bot=? AND home=?")
                    .and_then(|mut q| q.exists(params![s.bot,s.session])).map_err(storage)?
                {
                    return Ok(None);
                }
                let payload = serde_json::json!(["bot-created", s.bot, s.session, START_SETUP]);
                let fingerprint = format!("{:x}", Sha256::digest(payload.to_string()));
                let previous = pending_job(db, s)?;
                if let Some(job) = &previous {
                    if job.fingerprint != fingerprint || job.text != START_SETUP {
                        return Err(fault("operation_conflict"));
                    }
                    if job.id == op {
                        return Ok(previous);
                    }
                    trigger = Trigger::TryAgain;
                }
                // An owner turn supersedes setup, including a queued turn.
                // The only prior turn allowed here is the previous greeting.
                if db.prepare("SELECT 1 FROM bot_chat_messages
                        WHERE bot=? AND session=? AND viewer='owner' AND state<>'status' AND id IS NOT ?")
                    .and_then(|mut q| q.exists(params![s.bot,s.session,previous.as_ref().map(|j| j.id.as_str())]))
                    .map_err(storage)?
                {
                    return Ok(None);
                }
                db.execute("INSERT OR IGNORE INTO bot_first_run(bot,home,fingerprint,message) VALUES(?,?,?,?)",
                    params![s.bot,s.session,fingerprint,START_SETUP]).map_err(storage)?;
                if !db.prepare("SELECT 1 FROM bot_first_run WHERE bot=? AND home=? AND fingerprint=? AND message=?")
                    .and_then(|mut q| q.exists(params![s.bot,s.session,fingerprint,START_SETUP])).map_err(storage)?
                {
                    return Err(fault("operation_conflict"));
                }
            }
            let guard = match trigger {
                Trigger::Created => "state='ready' AND other_send=0",
                Trigger::Open => "state IN ('silent','rejected') AND attempt=1 AND other_send=0",
                Trigger::TryAgain => "state IN ('silent','rejected') AND other_send<2",
            };
            let statement = format!(
                "UPDATE bot_first_run SET state='pending',attempt=attempt+1,
                 operation=coalesce(?3,lower(hex(randomblob(16)))) WHERE bot=?1 AND home=?2
                 AND done=0 AND message IS NOT NULL AND {guard}"
            );
            let changed = db
                .execute(&statement, params![s.bot, s.session, owner_op])
                .map_err(storage)?;
            if changed == 0 {
                return Ok(None);
            }
            db.execute(
                "UPDATE bots SET active_work=active_work+1 WHERE id=?",
                [&s.bot],
            )
            .map_err(storage)?;
            pending_job(db, s)
        })
    }
    /// Transition only the current attempt. Settling twice, or after a
    /// later retry, never releases someone else's work.
    pub fn kickoff_observed(&self, s: &Scope, id: &str, state: JobState) -> Result<bool> {
        self.identity_tx(&s.bot, |db| {
            require_owner(db, s)?;
            let Some(job) = pending_job(db, s)? else {
                return Ok(false);
            };
            if job.id != id || !matches!(job.state, JobState::Pending | JobState::Accepted) {
                return Ok(false);
            }
            let next = match state {
                JobState::Pending => return Ok(false),
                JobState::Accepted if job.state == JobState::Pending => "accepted",
                JobState::Rejected if job.state == JobState::Pending => "rejected",
                JobState::Accepted | JobState::Rejected => return Ok(false),
                JobState::EndedSilent => "silent",
                JobState::Answered => "answered",
            };
            db.execute(
                "UPDATE bot_first_run SET state=?,done=max(done,?) WHERE bot=? AND operation=?",
                params![next, state == JobState::Answered, s.bot, id],
            )
            .map_err(storage)?;
            if state != JobState::Accepted {
                db.execute(
                    "UPDATE bots SET active_work=active_work-1 WHERE id=?",
                    [&s.bot],
                )
                .map_err(storage)?;
            }
            Ok(true)
        })
    }
}
