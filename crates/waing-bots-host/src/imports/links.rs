//! Owner-reviewed bot copies. The host keeps one service per signed-in account.
//! Dropping it releases every candidate and review. No link grants team access.
use super::{
    Choice, Expected, Imported, MANIFEST_PATH, Package, PackageMeta, Part, Preview, Selection,
    is_sha256, now_ms, part_name, part_of, preview, read_package, sha256, url_safe_id, write_package,
};
use crate::{Host, Result, fault, groups::{db, owner, secret_like}, turns::Audience};
use serde_json::{Value, json};
use std::collections::VecDeque;

const TTL_MS: i64 = 30 * 60 * 1000;
const LIMIT: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    pub package_id: String,
    pub version_id: String,
    pub bot_digest: String,
    pub archive_sha256: String,
}

impl Version {
    fn expected(&self) -> Expected {
        Expected {
            package_id: Some(self.package_id.clone()),
            version_id: Some(self.version_id.clone()),
            bot_digest: Some(self.bot_digest.clone()),
            archive_sha256: Some(self.archive_sha256.clone()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub share_id: String,
    pub name: String,
    pub url: String,
    pub version: Version,
}

impl Link {
    fn check(&self) -> Result<()> {
        if !url_safe_id(&self.share_id, 128)
            || !self.name.starts_with("bot-")
            || !part_name(&self.name)
            || !url_safe_id(&self.version.package_id, 128)
            || !url_safe_id(&self.version.version_id, 128)
            || !is_sha256(&self.version.bot_digest)
            || !is_sha256(&self.version.archive_sha256)
            || !self.url.starts_with("https://")
            || self.url.contains('@')
            || self.url.chars().any(|c| c.is_control() || c.is_whitespace())
        {
            return Err(fault("link_invalid"));
        }
        Ok(())
    }
}

pub struct Publication<'a> {
    pub name: &'a str,
    pub version: &'a Version,
    pub archive: &'a [u8],
    pub previous: Option<&'a Link>,
}

/// Supplied only by the authenticated host. Implementations must scope owned
/// links to that account, bound downloads to the package limit, verify the
/// uploaded version before pointing the link, and atomically compare the old
/// pin on both publish and revoke. A missing previous link means create only.
/// The version ID stays stable across retries of the same reviewed content.
pub trait Transport {
    fn find_package(&self, name: &str) -> Result<Option<String>>;
    fn owned(&self, name: &str) -> Result<Option<Link>>;
    fn resolve(&self, share_id: &str) -> Result<Option<Link>>;
    fn download(&self, link: &Link) -> Result<Vec<u8>>;
    fn publish(&mut self, request: Publication<'_>) -> Result<Link>;
    fn revoke(&mut self, link: &Link) -> Result<bool>;
}

#[derive(Debug)]
pub struct Prepared {
    pub id: String,
    pub preview: Preview,
    pub previous: Option<Link>,
    pub left_out: Vec<(String, String, String)>,
    pub expires_at: i64,
}

#[derive(Debug)]
pub struct PartFile {
    pub path: String,
    pub text: Option<String>,
}

#[derive(Debug)]
pub struct Review {
    pub id: String,
    pub preview: Preview,
    pub link: Link,
    pub expires_at: i64,
}

struct Candidate {
    id: String,
    bot: String,
    previous: Option<Link>,
    package: Package,
    created_at: String,
    expires_at: i64,
}

struct Received {
    id: String,
    link: Link,
    archive: Vec<u8>,
    expires_at: i64,
}

pub struct Links<'a, T> {
    host: &'a Host,
    cloud: T,
    candidates: VecDeque<Candidate>,
    reviews: VecDeque<Received>,
}

fn name(bot: &str) -> String {
    format!("bot-{}", bot.replace('-', "").to_ascii_lowercase())
}

fn clean_note(note: &str) -> Result<String> {
    let mut text = String::new();
    let mut units = 0;
    for c in note.trim().chars() {
        if !matches!(c, '\n' | '\t') && (c.is_control() || matches!(c,
            '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' | '\u{feff}')) {
            continue;
        }
        units += c.len_utf16();
        if units > 2000 {
            break;
        }
        text.push(c);
    }
    if secret_like(&text) {
        return Err(fault("package_secret"));
    }
    Ok(text)
}

impl Candidate {
    // Only the note may change at publish. Never reopen the bot's home here.
    fn noted(&self, note: &str) -> Result<(Vec<u8>, Package)> {
        let note = clean_note(note)?;
        let version_id = sha256(waing_bots_wire::canonical(&json!([self.id, note])).as_bytes());
        let files = &self.package.files;
        let (_, raw) = files.iter().find(|(p, _)| p == MANIFEST_PATH)
            .ok_or_else(|| fault("package_invalid"))?;
        let mut bot: Value = serde_json::from_slice(raw).map_err(|_| fault("package_invalid"))?;
        if !note.is_empty() {
            bot["setupNote"] = json!(note);
        }
        let manifest = waing_bots_wire::canonical(&bot);
        let refs: Vec<_> = files.iter().map(|(path, data)| {
            let bytes = if path == MANIFEST_PATH { manifest.as_bytes() } else { data.as_slice() };
            (path.as_str(), bytes)
        }).collect();
        let archive = write_package(&PackageMeta {
            package_id: self.package.package_id(),
            version_id: &version_id,
            name: &name(&self.bot),
            display_name: self.package.name(),
            description: "",
            created_at: &self.created_at,
        }, &refs)?;
        let package = read_package(&archive, &Expected::default())?;
        Ok((archive, package))
    }
}

impl<'a, T: Transport> Links<'a, T> {
    pub fn new(host: &'a Host, cloud: T) -> Self {
        Self { host, cloud, candidates: VecDeque::new(), reviews: VecDeque::new() }
    }

    fn authorize(&self, actor: &Audience, bot: Option<&str>) -> Result<()> {
        owner(actor)?;
        self.host.lifecycle(|tx| {
            match bot {
                Some(bot) => crate::store::require_enabled(tx, bot)?,
                None => crate::store::require_switch(tx)?,
            }
            if !crate::outbox::sharing_on(tx)? {
                return Err(fault("sharing_off"));
            }
            Ok(())
        })
    }

    fn id(&self) -> Result<String> {
        self.host.connection()?.query_row("SELECT lower(hex(randomblob(16)))", [], |r| r.get(0))
            .map_err(db)
    }

    fn prune(&mut self) {
        let now = now_ms();
        self.candidates.retain(|c| c.expires_at > now);
        self.reviews.retain(|r| r.expires_at > now);
    }

    fn owned(&self, bot: &str) -> Result<Option<Link>> {
        let expected = name(bot);
        let Some(link) = self.cloud.owned(&expected)? else { return Ok(None) };
        link.check()?;
        if link.name != expected || self.cloud.resolve(&link.share_id)?.as_ref() != Some(&link) {
            return Err(fault("link_moved"));
        }
        Ok(Some(link))
    }

    pub fn status(&self, actor: &Audience, bot: &str) -> Result<Option<Link>> {
        self.authorize(actor, None)?;
        let link = self.owned(bot)?;
        self.authorize(actor, None)?;
        Ok(link)
    }

    pub fn prepare(&mut self, actor: &Audience, bot: &str, selection: &Selection, note: &str)
        -> Result<Prepared>
    {
        self.authorize(actor, Some(bot))?;
        self.prune();
        self.candidates.retain(|c| c.bot != bot);
        let previous = self.owned(bot)?;
        let name = name(bot);
        let package_id = match self.cloud.find_package(&name)? {
            Some(found) => found,
            None => self.id()?,
        };
        if previous.as_ref().is_some_and(|l| l.version.package_id != package_id) {
            return Err(fault("link_moved"));
        }
        let id = self.id()?;
        let created_at: String = self.host.connection()?.query_row(
            "SELECT strftime('%Y-%m-%dT%H:%M:%fZ','now')", [], |r| r.get(0),
        ).map_err(db)?;
        self.authorize(actor, Some(bot))?;
        let export = self.host.export_package(actor, bot, selection, &PackageMeta {
            package_id: &package_id, version_id: &id, name: &name,
            display_name: "", description: "", created_at: &created_at,
        })?;
        let archive = export.archive.ok_or_else(|| fault("package_secret"))?;
        let package = read_package(&archive, &Expected::default())?;
        let expires_at = now_ms() + TTL_MS;
        let candidate = Candidate {
            id: id.clone(), bot: bot.into(), previous: previous.clone(), package, created_at, expires_at,
        };
        let preview = candidate.noted(note)?.1.preview();
        self.authorize(actor, Some(bot))?;
        if self.candidates.len() == LIMIT {
            self.candidates.pop_front();
        }
        self.candidates.push_back(candidate);
        Ok(Prepared { id, preview, previous, left_out: export.left_out, expires_at })
    }

    fn candidate(&self, bot: &str, id: &str) -> Result<&Candidate> {
        self.candidates.iter().find(|c| c.bot == bot && c.id == id && c.expires_at > now_ms())
            .ok_or_else(|| fault("candidate_expired"))
    }

    /// The owner's selected files only. The part key never becomes a filesystem path.
    pub fn view(&self, actor: &Audience, bot: &str, id: &str, part: &str) -> Result<Vec<PartFile>> {
        self.authorize(actor, Some(bot))?;
        let mut result = Vec::new();
        for (path, bytes) in &self.candidate(bot, id)?.package.files {
            let relative = match part_of(path) {
                Some(Part::Soul) if part == "soul" => path.clone(),
                Some(Part::Memory(topic)) if part == format!("memory:{topic}") => path.clone(),
                Some(Part::Skill(skill, rest)) if part == format!("skill:{skill}") => rest,
                _ => continue,
            };
            let text = std::str::from_utf8(bytes).ok().filter(|s| !s.contains('\0')).map(str::to_owned);
            result.push(PartFile { path: relative, text });
        }
        if result.is_empty() { return Err(fault("part_missing")); }
        Ok(result)
    }

    pub fn publish(&mut self, actor: &Audience, bot: &str, id: &str, note: &str,
                   previous: Option<&Link>) -> Result<Link> {
        self.authorize(actor, Some(bot))?;
        self.prune();
        let candidate = self.candidate(bot, id)?;
        if previous != candidate.previous.as_ref() {
            return Err(fault("link_moved"));
        }
        let (archive, package) = candidate.noted(note)?;
        let version = Version {
            package_id: package.transport.package_id,
            version_id: package.transport.version_id,
            bot_digest: package.transport.bot_digest,
            archive_sha256: package.archive_sha256,
        };
        let name = name(bot);
        if self.cloud.find_package(&name)?.is_some_and(|found| found != version.package_id) {
            return Err(fault("prepare_again"));
        }
        let current = self.owned(bot)?;
        self.authorize(actor, Some(bot))?;
        self.candidate(bot, id)?;
        let link = match current {
            // Lost reply after publication. Observe the accepted version before retrying.
            Some(live) if live.version == version => live,
            live if live.as_ref() == previous => {
                let link = self.cloud.publish(Publication { name: &name, version: &version, archive: &archive, previous })?;
                link.check()?;
                if link.name != name || link.version != version || self.owned(bot)?.as_ref() != Some(&link) {
                    return Err(fault("link_moved"));
                }
                link
            }
            None => return Err(fault("link_stopped")),
            _ => return Err(fault("link_moved")),
        };
        if previous.is_some_and(|old| old.share_id != link.share_id) {
            return Err(fault("link_moved"));
        }
        self.authorize(actor, Some(bot))?;
        self.candidates.retain(|c| c.id != id);
        Ok(link)
    }

    pub fn review(&mut self, actor: &Audience, share_id: &str, version: Option<&str>)
        -> Result<Option<Review>>
    {
        self.authorize(actor, None)?;
        self.prune();
        if !url_safe_id(share_id, 128) { return Err(fault("invalid_request")); }
        let Some(link) = self.cloud.resolve(share_id)? else { return Ok(None) };
        link.check()?;
        if link.share_id != share_id { return Err(fault("link_invalid")); }
        if version.is_some_and(|pin| pin != link.version.version_id) { return Ok(None); }
        let archive = self.cloud.download(&link)?;
        let preview = preview(&archive, &link.version.expected())?;
        if self.cloud.resolve(share_id)?.as_ref() != Some(&link) { return Ok(None); }
        self.authorize(actor, None)?;
        let id = self.id()?;
        let expires_at = now_ms() + TTL_MS;
        if self.reviews.len() == LIMIT {
            self.reviews.pop_front();
        }
        self.reviews.push_back(Received { id: id.clone(), link: link.clone(), archive, expires_at });
        Ok(Some(Review { id, preview, link, expires_at }))
    }

    pub fn import_review(&mut self, actor: &Audience, id: &str, import_id: &str, choice: &Choice)
        -> Result<Imported>
    {
        self.authorize(actor, None)?;
        self.prune();
        let r = self.reviews.iter().find(|r| r.id == id).ok_or_else(|| fault("review_expired"))?;
        let live = self.cloud.resolve(&r.link.share_id)?.ok_or_else(|| fault("link_stopped"))?;
        if live != r.link { return Err(fault("link_moved")); }
        self.authorize(actor, None)?;
        if r.expires_at <= now_ms() { return Err(fault("review_expired")); }
        self.host.import_package(actor, import_id, &r.archive, &live.version.expected(),
                                 &live.version.archive_sha256, choice)
    }

    pub fn stop(&mut self, actor: &Audience, bot: &str, link: &Link) -> Result<bool> {
        self.authorize(actor, None)?;
        let Some(current) = self.owned(bot)? else { return Ok(false) };
        if &current != link { return Err(fault("link_moved")); }
        self.authorize(actor, None)?;
        let stopped = self.cloud.revoke(&current)?;
        if self.cloud.resolve(&current.share_id)?.is_some() {
            return Err(fault("link_moved"));
        }
        self.candidates.retain(|c| c.bot != bot);
        self.reviews.retain(|r| r.link.share_id != current.share_id);
        Ok(stopped)
    }
}

#[cfg(test)]
mod tests;
