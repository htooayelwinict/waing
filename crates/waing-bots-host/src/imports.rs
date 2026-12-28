//! Row 02 import: a bot package (a shared link's copy or a template) and a bot from another
//! app, read as data and applied to a bot made the normal way.
//!
//! Ported from Orca 3036a454: `src/shared/bots/bot-package.ts` (bot.json and its parts),
//! `src/main/bots/sharing/bot-package-transport.ts` (the transport manifest and digest),
//! `src/main/bots/sharing/bot-package-archive.ts` (reading and writing the archive),
//! `src/main/bots/bot-package-apply.ts` (applying it, deleting the bot on failure),
//! `src/main/bots/sharing/bot-package-export.ts` (what an export may carry) and
//! `src/main/bots/bot-import-sources.ts` (which bots other apps keep on this host).
//!
//! The whole archive is read and checked in memory before anything is written, so a refused
//! package leaves no bot, no home and no record. Nothing in a package runs: files land
//! without execute bits, under the new bot's own home, through descriptor-relative writes that
//! never follow a link.

use crate::groups::{db, owner, secret_like};
use crate::{Host, Result, fault, turns::Audience};
use rusqlite::{OptionalExtension, Transaction, params};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeSet, HashMap};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

pub mod cards;
pub mod links;

pub const MANIFEST_PATH: &str = "dev.orca.bot-sharing/bot.json";
pub const TRANSPORT_PATH: &str = "dev.orca.bot-sharing/manifest.json";
/// What the new bot still sets up, read by its first turn (Orca `BOT_SHARED_SETUP_FILE`).
pub const SETUP_PATH: &str = "import/shared-setup.json";

const SOUL_PATH: &str = "SOUL.md";
const AVATAR_PATH: &str = "avatar.png";
const MAX_TOTAL_BYTES: u64 = 32 * 1024 * 1024;
const MAX_MANIFEST_BYTES: u64 = 256 * 1024;
const MAX_AVATAR_BYTES: u64 = 2 * 1024 * 1024;
const MAX_TRANSPORT_BYTES: u64 = 1024 * 1024;
const MAX_FILES: usize = 512;
const BLOCK: usize = 512;
/// The largest archive the limits above allow: the files, the manifest, one header and padding
/// block per entry, and the end.
const MAX_ARCHIVE_BYTES: usize =
    (MAX_TOTAL_BYTES + MAX_TRANSPORT_BYTES) as usize + (MAX_FILES + 1) * 2 * BLOCK + 20 * BLOCK;

const _: () = assert!(MAX_ARCHIVE_BYTES * 2 == waing_bots_wire::ARCHIVE_HEX_LIMIT);

/// The agents a package may name, as Orca's `BOT_AGENTS`.
pub const AGENTS: &[&str] = &[
    "claude",
    "codex",
    "antigravity",
    "grok",
    "opencode",
    "omp",
    "pi",
    "cursor",
    "hermes",
    "copilot",
    "opencode2",
    "kimi",
    "kiro",
    "aug",
    "goose",
    "kilo",
    "mimo-code",
    "gemini",
    "droid",
    "qwen-code",
    "cline",
    "devin",
    "codebuddy",
    "dsh",
    "qoder-cn",
];
pub(crate) const MASCOTS: &[&str] = &[
    "A1", "B1", "D1", "E1", "F1", "G1", "H1", "H2", "I1", "J1", "K2", "L2", "M1", "N1", "O1", "P3",
    "Q1", "R3", "S2", "T1",
];
const RESULTS: &[&str] = &["chat", "slack-channel", "linear-issue", "none"];
const CONNECTORS: &[&str] = &["github", "slack", "linear", "google", "composio"];

/// Every import, proposal and apply on this process runs one at a time: a second press of the
/// same button waits for the first and then finds its answer.
static APPLYING: Mutex<()> = Mutex::new(());

pub(crate) fn applying() -> std::sync::MutexGuard<'static, ()> {
    APPLYING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub(crate) fn sha256(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

fn is_sha256(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_default()
}

// ---- Names and paths ----

fn windows_reserved(segment: &str) -> bool {
    let stem = segment.split('.').next().unwrap_or("").to_ascii_lowercase();
    matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
        || ((stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.len() == 4
            && matches!(stem.as_bytes()[3], b'1'..=b'9'))
}

/// A skill or memory name: it becomes a folder or file name.
pub(crate) fn part_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 64
        && matches!(bytes[0], b'a'..=b'z' | b'0'..=b'9')
        && bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
        && !windows_reserved(name)
}

fn part_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'))
}

pub(crate) fn url_safe_id(id: &str, max: usize) -> bool {
    (1..=max).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Orca `validateSkillPackagePath`. Paths are ASCII here: without a Unicode normalizer this
/// build cannot check NFC, so it refuses what it cannot check.
fn valid_path(path: &str) -> Result<()> {
    let invalid = || Err(fault("package_path_invalid"));
    if !path.is_ascii()
        || path.len() > 1024
        || path.starts_with('/')
        || path.contains('\\')
        || path.contains('\0')
    {
        return invalid();
    }
    let segments: Vec<&str> = path.split('/').collect();
    if segments.len() > 16 {
        return invalid();
    }
    for segment in segments {
        if segment.is_empty()
            || segment == "."
            || segment == ".."
            || segment.len() > 255
            || segment.bytes().any(|b| b <= 0x1f || b == 0x7f)
            || segment.chars().any(|c| ":*?\"<>|".contains(c))
            || segment.ends_with(' ')
            || segment.ends_with('.')
            || windows_reserved(segment)
        {
            return invalid();
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Manifest,
    Soul,
    Avatar,
    Memory(String),
    Skill(String, String),
}

fn part_of(path: &str) -> Option<Part> {
    match path {
        MANIFEST_PATH => return Some(Part::Manifest),
        SOUL_PATH => return Some(Part::Soul),
        AVATAR_PATH => return Some(Part::Avatar),
        _ => {}
    }
    if let Some(topic) = path
        .strip_prefix("memory/")
        .and_then(|rest| rest.strip_suffix(".md"))
        && !topic.contains('/')
        && part_name(topic)
    {
        return Some(Part::Memory(topic.into()));
    }
    let (name, rest) = path.strip_prefix("skills/")?.split_once('/')?;
    (part_name(name) && !rest.is_empty()).then(|| Part::Skill(name.into(), rest.into()))
}

fn role(part: &Part) -> String {
    match part {
        Part::Manifest => "manifest".into(),
        Part::Soul => "soul".into(),
        Part::Avatar => "avatar".into(),
        Part::Memory(_) => "memory".into(),
        Part::Skill(name, _) => format!("skill:{name}"),
    }
}

/// Files that hold keys wherever they appear. A skill may carry any document but these.
fn credential_file(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with(".env")
        || [".pem", ".key", ".p12", ".pfx", ".keystore", ".jks"]
            .iter()
            .any(|end| name.ends_with(end))
        || name.starts_with("id_rsa")
        || name.starts_with("id_ed25519")
        || name.starts_with("id_ecdsa")
        || name.starts_with("id_dsa")
        || matches!(
            name.as_str(),
            ".netrc"
                | ".npmrc"
                | ".pypirc"
                | ".git-credentials"
                | ".mcp.json"
                | "credentials"
                | "credentials.json"
                | "auth.json"
                | "secrets.json"
                | "tokens.json"
                | "token.json"
                | "service-account.json"
        )
}

/// Paths that cannot sit side by side on a case-insensitive filesystem.
fn reject_collisions<'a>(paths: impl Iterator<Item = &'a str>) -> Result<()> {
    let mut folded: Vec<String> = paths
        .map(|path| path.to_ascii_lowercase().replace('/', "\0"))
        .collect();
    folded.sort();
    for pair in folded.windows(2) {
        if pair[0] == pair[1] {
            return Err(fault("package_case_collision"));
        }
        if pair[1].starts_with(&format!("{}\0", pair[0])) {
            return Err(fault("package_path_collision"));
        }
    }
    Ok(())
}

/// One-line text a landing page could show: trimmed, short, no control, bidi or zero-width
/// characters (Orca `isLandingText`).
fn landing_text(value: &str, max: usize) -> bool {
    value == value.trim()
        && value.encode_utf16().count() <= max
        && !value.chars().any(|c| {
            c.is_control()
                || matches!(c, '\u{061c}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
                    | '\u{2066}'..='\u{2069}' | '\u{feff}')
        })
}

// ---- File identity and the transport manifest ----

#[derive(Clone, Copy, Debug)]
pub struct PackageMeta<'a> {
    pub package_id: &'a str,
    pub version_id: &'a str,
    /// The cloud package name, `bot-<id>`.
    pub name: &'a str,
    /// The bot's own name: bot.json's `name`.
    pub display_name: &'a str,
    pub description: &'a str,
    pub created_at: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageFile {
    pub path: String,
    pub role: String,
    pub size: u64,
    pub executable: bool,
    pub classification: String,
    pub sha256: String,
    pub identity_sha256: String,
}

#[derive(Clone, Debug)]
pub struct FileIdentity {
    pub size: u64,
    pub classification: String,
    pub sha256: String,
    pub identity_sha256: String,
}

/// Orca `describeObservedSkillFile`: text is UTF-8 without NUL, and its identity ignores line
/// endings unless it is executable.
pub fn file_identity(_path: &str, bytes: &[u8], executable: bool) -> FileIdentity {
    let exact = sha256(bytes);
    let text = (!bytes.contains(&0))
        .then(|| std::str::from_utf8(bytes).ok())
        .flatten();
    let identity = match text {
        Some(text) if !executable => {
            let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
            if normalized.as_bytes() == bytes {
                exact.clone()
            } else {
                sha256(normalized.as_bytes())
            }
        }
        _ => exact.clone(),
    };
    FileIdentity {
        size: bytes.len() as u64,
        classification: if text.is_some() { "text" } else { "binary" }.into(),
        sha256: exact,
        identity_sha256: identity,
    }
}

/// The digest Orca Cloud checks: each file's path, role, kind and content identity, in order,
/// serialized exactly as `JSON.stringify` writes it.
pub fn package_digest(files: &[PackageFile]) -> String {
    let entries: Vec<String> = files
        .iter()
        .map(|f| {
            format!(
                r#"{{"path":{},"role":{},"executable":{},"classification":{},"identitySha256":{}}}"#,
                json_string(&f.path),
                json_string(&f.role),
                f.executable,
                json_string(&f.classification),
                json_string(&f.identity_sha256)
            )
        })
        .collect();
    sha256(format!("[{}]", entries.join(",")).as_bytes())
}

#[derive(Clone, Debug)]
struct Transport {
    package_id: String,
    version_id: String,
    display_name: String,
    files: Vec<PackageFile>,
    bot_digest: String,
}

fn strict<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Map<String, Value>> {
    let object = value.as_object()?;
    object
        .keys()
        .all(|k| keys.contains(&k.as_str()))
        .then_some(object)
}

/// Orca `parseBotTransportManifest`: every rule the inventory meets, checked before a byte
/// of any file is read.
fn parse_transport(value: &Value) -> Result<Transport> {
    let invalid = || fault("package_transport_invalid");
    let m = strict(
        value,
        &[
            "schemaVersion",
            "kind",
            "packageId",
            "versionId",
            "name",
            "displayName",
            "description",
            "createdAt",
            "files",
            "botDigest",
        ],
    )
    .ok_or_else(invalid)?;
    let text = |key: &str| m.get(key).and_then(Value::as_str).ok_or_else(invalid);
    if m.get("schemaVersion") != Some(&json!(1)) || text("kind")? != "bot" {
        return Err(invalid());
    }
    let (package_id, version_id) = (text("packageId")?, text("versionId")?);
    let display_name = text("displayName")?;
    let created_at = text("createdAt")?;
    if !url_safe_id(package_id, 128)
        || !url_safe_id(version_id, 128)
        || !part_name(text("name")?)
        || display_name.is_empty()
        || !landing_text(display_name, 80)
        || !landing_text(text("description")?, 200)
        || created_at.is_empty()
        || created_at.len() > 40
        || !is_sha256(text("botDigest")?)
    {
        return Err(invalid());
    }
    let listed = m
        .get("files")
        .and_then(Value::as_array)
        .ok_or_else(invalid)?;
    if !(2..=MAX_FILES).contains(&listed.len()) {
        return Err(invalid());
    }
    let mut files = Vec::with_capacity(listed.len());
    for entry in listed {
        let f = strict(
            entry,
            &[
                "path",
                "role",
                "size",
                "executable",
                "classification",
                "sha256",
                "identitySha256",
            ],
        )
        .ok_or_else(invalid)?;
        let text = |key: &str| f.get(key).and_then(Value::as_str).ok_or_else(invalid);
        let file = PackageFile {
            path: text("path")?.into(),
            role: text("role")?.into(),
            size: f.get("size").and_then(Value::as_u64).ok_or_else(invalid)?,
            executable: f
                .get("executable")
                .and_then(Value::as_bool)
                .ok_or_else(invalid)?,
            classification: text("classification")?.into(),
            sha256: text("sha256")?.into(),
            identity_sha256: text("identitySha256")?.into(),
        };
        if !matches!(file.classification.as_str(), "text" | "binary")
            || !is_sha256(&file.sha256)
            || !is_sha256(&file.identity_sha256)
        {
            return Err(invalid());
        }
        files.push(file);
    }
    let mut total = 0u64;
    let mut previous: Option<&str> = None;
    for file in &files {
        valid_path(&file.path)?;
        if previous.is_some_and(|p| file.path.as_str() <= p) {
            return Err(fault("package_transport_order"));
        }
        previous = Some(&file.path);
        let part = part_of(&file.path).ok_or_else(|| fault("package_path_not_allowed"))?;
        if role(&part) != file.role {
            return Err(fault("package_role_mismatch"));
        }
        // Only a skill's own files may be runnable; every other part is text but the avatar.
        if !matches!(part, Part::Skill(..))
            && (file.executable
                || (file.classification == "binary") != matches!(part, Part::Avatar))
        {
            return Err(fault("package_part_kind"));
        }
        if (part == Part::Manifest && file.size > MAX_MANIFEST_BYTES)
            || (part == Part::Avatar && file.size > MAX_AVATAR_BYTES)
        {
            return Err(fault("package_part_size"));
        }
        if let Part::Skill(_, rest) = &part
            && credential_file(rest.rsplit('/').next().unwrap_or(rest))
        {
            return Err(fault("package_credential_file"));
        }
        total = total.saturating_add(file.size);
    }
    reject_collisions(files.iter().map(|f| f.path.as_str()))?;
    if total > MAX_TOTAL_BYTES {
        return Err(fault("package_size_limit"));
    }
    for (required, code) in [
        ("manifest", "package_manifest_required"),
        ("soul", "package_soul_required"),
    ] {
        if !files.iter().any(|f| f.role == required) {
            return Err(fault(code));
        }
    }
    let bot_digest = text("botDigest")?.to_owned();
    if package_digest(&files) != bot_digest {
        return Err(fault("package_digest_mismatch"));
    }
    Ok(Transport {
        package_id: package_id.into(),
        version_id: version_id.into(),
        display_name: display_name.into(),
        files,
        bot_digest,
    })
}

// ---- bot.json ----

#[derive(Clone, Debug)]
pub struct ToolOffer {
    pub id: String,
    pub name: String,
    pub url: String,
    pub header_names: Vec<String>,
}

#[derive(Clone, Debug)]
struct PackageSchedule {
    id: String,
    name: String,
    prompt: String,
    rrule: String,
    zone: Option<String>,
    results: String,
}

#[derive(Clone, Debug)]
enum Avatar {
    Mascot(String),
    Image,
}

#[derive(Clone, Debug)]
struct BotPackage {
    name: String,
    avatar: Option<Avatar>,
    purpose: String,
    agent_hint: String,
    skills: Vec<String>,
    tools: Vec<ToolOffer>,
    connectors: Vec<String>,
    schedules: Vec<PackageSchedule>,
    events: Vec<Value>,
    memory: Vec<String>,
    setup_note: Option<String>,
}

/// Reads one object, listing the keys it drops as dotted paths (Orca `droppedKeys`).
fn object<'a>(
    value: &'a Value,
    path: &str,
    keys: &[&str],
    dropped: &mut Vec<String>,
) -> Result<&'a Map<String, Value>> {
    let object = value.as_object().ok_or_else(|| fault("package_invalid"))?;
    for key in object.keys() {
        if !keys.contains(&key.as_str()) {
            dropped.push(if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            });
        }
    }
    Ok(object)
}

fn string_in(m: &Map<String, Value>, key: &str, min: usize, max: usize) -> Result<String> {
    let value = m
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| fault("package_invalid"))?;
    let length = value.encode_utf16().count();
    if length < min || length > max {
        return Err(fault("package_invalid"));
    }
    Ok(value.into())
}

fn list<'a>(m: &'a Map<String, Value>, key: &str, max: usize) -> Result<&'a Vec<Value>> {
    m.get(key)
        .and_then(Value::as_array)
        .filter(|items| items.len() <= max)
        .ok_or_else(|| fault("package_invalid"))
}

pub(crate) fn valid_bot_name(name: &str) -> bool {
    let trimmed = name.trim();
    !trimmed.is_empty()
        && trimmed == name
        && !name.chars().any(char::is_control)
        && name.encode_utf16().count() <= 64
}

/// A tool address with no sign-in part and no key in its query (Orca `BotToolUrl`, plus the
/// query parameters Orca's export flags as keys).
fn valid_tool_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    let Some(rest) = lower
        .strip_prefix("https://")
        .or_else(|| lower.strip_prefix("http://"))
    else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let userinfo = authority.rsplit_once('@').map_or("", |(user, _)| user);
    // Parameters after the path, in the query or the fragment.
    let query = lower.split_once(['?', '#']).map_or("", |(_, q)| q);
    let key_param = query.split(['&', '#', '?', ';']).any(|pair| {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        let name = percent_decoded(name);
        !value.is_empty()
            && name.split(['_', '-', '.']).any(|word| {
                matches!(
                    word,
                    "key"
                        | "apikey"
                        | "token"
                        | "secret"
                        | "password"
                        | "passwd"
                        | "pwd"
                        | "sig"
                        | "signature"
                        | "auth"
                        | "credential"
                        | "credentials"
                ) || word.ends_with("token")
                    || word.ends_with("key")
            })
    });
    url.len() <= 2048
        && !authority.is_empty()
        && matches!(userinfo, "" | ":")
        && !key_param
        && !url.chars().any(|c| c.is_control() || c.is_whitespace())
}

/// `name` with each `%XX` decoded, as a URL parser reads a parameter name.
fn percent_decoded(name: &str) -> String {
    let bytes = name.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        match (bytes[i], bytes.get(i + 1), bytes.get(i + 2)) {
            (b'%', Some(&h), Some(&l)) if hex(h).is_some() && hex(l).is_some() => {
                out.push((hex(h).unwrap_or(0) * 16 + hex(l).unwrap_or(0)) as u8);
                i += 3;
            }
            (b'+', _, _) => {
                out.push(b' ');
                i += 1;
            }
            (b, _, _) => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_ascii_lowercase()
}

fn valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+.^_`|~-".contains(&b))
}

fn valid_zone(zone: &str) -> bool {
    (1..=64).contains(&zone.len())
        && zone
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"/_+-".contains(&b))
}

/// Orca `parseBotPackage`: unknown keys are dropped and listed; a newer schema is refused.
fn parse_bot(value: &Value) -> Result<(BotPackage, Vec<String>)> {
    if let Some(version) = value.get("schemaVersion").and_then(Value::as_f64)
        && version > 1.0
    {
        return Err(fault("package_newer_schema"));
    }
    let invalid = || fault("package_invalid");
    let mut dropped = Vec::new();
    let m = object(
        value,
        "",
        &[
            "schemaVersion",
            "name",
            "avatar",
            "purpose",
            "agentHint",
            "skills",
            "tools",
            "connectors",
            "schedules",
            "eventSuggestions",
            "memory",
            "setupNote",
        ],
        &mut dropped,
    )?;
    if m.get("schemaVersion") != Some(&json!(1)) {
        return Err(invalid());
    }
    let name = string_in(m, "name", 1, 64)?;
    if !valid_bot_name(&name) {
        return Err(invalid());
    }
    let avatar = match m.get("avatar") {
        None => None,
        Some(avatar) if avatar.get("mascot").is_some() => {
            let a = object(
                avatar,
                "avatar",
                &["mascot", "color", "outfit"],
                &mut dropped,
            )?;
            let mascot = a
                .get("mascot")
                .and_then(Value::as_str)
                .ok_or_else(invalid)?;
            if !MASCOTS.contains(&mascot) {
                return Err(invalid());
            }
            Some(Avatar::Mascot(mascot.into()))
        }
        Some(avatar) => {
            let a = object(avatar, "avatar", &["image"], &mut dropped)?;
            if a.get("image").and_then(Value::as_str) != Some(AVATAR_PATH) {
                return Err(invalid());
            }
            Some(Avatar::Image)
        }
    };
    let purpose = string_in(m, "purpose", 0, 200)?;
    let agent_hint = string_in(m, "agentHint", 1, 32)?;
    if !AGENTS.contains(&agent_hint.as_str()) {
        return Err(invalid());
    }
    let mut skills = Vec::new();
    for (i, skill) in list(m, "skills", 64)?.iter().enumerate() {
        let s = object(skill, &format!("skills.{i}"), &["name"], &mut dropped)?;
        let name = string_in(s, "name", 1, 64)?;
        if !part_name(&name) {
            return Err(invalid());
        }
        skills.push(name);
    }
    let mut tools = Vec::new();
    for (i, tool) in list(m, "tools", 32)?.iter().enumerate() {
        let t = object(
            tool,
            &format!("tools.{i}"),
            &["id", "name", "url", "headerNames"],
            &mut dropped,
        )?;
        let id = string_in(t, "id", 1, 32)?;
        let name = string_in(t, "name", 1, 64)?;
        let url = string_in(t, "url", 1, 2048)?;
        let headers = list(t, "headerNames", 16)?;
        let header_names = headers
            .iter()
            .map(|h| {
                h.as_str()
                    .filter(|h| valid_header_name(h))
                    .map(str::to_owned)
            })
            .collect::<Option<Vec<_>>>()
            .ok_or_else(invalid)?;
        let name_ok = name.as_bytes()[0].is_ascii_alphanumeric()
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        if !part_id(&id) || !name_ok {
            return Err(invalid());
        }
        if !valid_tool_url(&url) {
            return Err(fault("package_tool_url"));
        }
        tools.push(ToolOffer {
            id,
            name,
            url,
            header_names,
        });
    }
    let mut connectors = Vec::new();
    for (i, connector) in list(m, "connectors", 8)?.iter().enumerate() {
        let c = object(
            connector,
            &format!("connectors.{i}"),
            &["kind"],
            &mut dropped,
        )?;
        let kind = string_in(c, "kind", 1, 16)?;
        if !CONNECTORS.contains(&kind.as_str()) {
            return Err(invalid());
        }
        connectors.push(kind);
    }
    let mut schedules = Vec::new();
    for (i, schedule) in list(m, "schedules", 32)?.iter().enumerate() {
        let s = object(
            schedule,
            &format!("schedules.{i}"),
            &["id", "name", "prompt", "rrule", "timezone", "results"],
            &mut dropped,
        )?;
        let id = string_in(s, "id", 1, 32)?;
        let results = string_in(s, "results", 1, 32)?;
        if !part_id(&id) || !RESULTS.contains(&results.as_str()) {
            return Err(invalid());
        }
        let zone = match s.get("timezone") {
            None => None,
            Some(_) => Some(string_in(s, "timezone", 1, 64)?),
        };
        schedules.push(PackageSchedule {
            id,
            name: string_in(s, "name", 1, 200)?,
            prompt: string_in(s, "prompt", 1, 20_000)?,
            rrule: string_in(s, "rrule", 1, 512)?,
            zone,
            results,
        });
    }
    let mut events = Vec::new();
    for (i, event) in list(m, "eventSuggestions", 32)?.iter().enumerate() {
        let e = object(
            event,
            &format!("eventSuggestions.{i}"),
            &[
                "id",
                "name",
                "prompt",
                "source",
                "event",
                "textContains",
                "results",
            ],
            &mut dropped,
        )?;
        let id = string_in(e, "id", 1, 32)?;
        let results = string_in(e, "results", 1, 32)?;
        if !part_id(&id) || !(RESULTS.contains(&results.as_str()) || results == "thread") {
            return Err(invalid());
        }
        events.push(json!({
            "id": id,
            "name": string_in(e, "name", 1, 200)?,
            "prompt": string_in(e, "prompt", 1, 20_000)?,
            "source": string_in(e, "source", 1, 64)?,
            "event": string_in(e, "event", 1, 64)?,
        }));
    }
    let mut memory = Vec::new();
    for (i, note) in list(m, "memory", 64)?.iter().enumerate() {
        let n = object(note, &format!("memory.{i}"), &["topic"], &mut dropped)?;
        let topic = string_in(n, "topic", 1, 64)?;
        if !part_name(&topic) {
            return Err(invalid());
        }
        memory.push(topic);
    }
    let setup_note = match m.get("setupNote") {
        None => None,
        Some(_) => Some(string_in(m, "setupNote", 0, 2000)?),
    };
    let ids: Vec<String> = tools
        .iter()
        .map(|t| format!("tool:{}", t.id))
        .chain(schedules.iter().map(|s| format!("schedule:{}", s.id)))
        .chain(events.iter().map(|e| format!("event:{}", e["id"])))
        .chain(skills.iter().map(|s| format!("skill:{s}")))
        .chain(memory.iter().map(|m| format!("memory:{m}")))
        .collect();
    if ids.iter().collect::<BTreeSet<_>>().len() != ids.len() {
        return Err(fault("package_duplicate_part"));
    }
    Ok((
        BotPackage {
            name,
            avatar,
            purpose,
            agent_hint,
            skills,
            tools,
            connectors,
            schedules,
            events,
            memory,
            setup_note,
        },
        dropped,
    ))
}

/// bot.json declares exactly the parts the inventory carries (Orca `requireDeclaredParts`).
fn require_declared(bot: &BotPackage, files: &[PackageFile]) -> Result<()> {
    let carried: BTreeSet<String> = files.iter().map(|f| f.role.clone()).collect();
    let mut declared: BTreeSet<String> = ["manifest".to_owned(), "soul".to_owned()].into();
    declared.extend(bot.skills.iter().map(|s| format!("skill:{s}")));
    if !bot.memory.is_empty() {
        declared.insert("memory".into());
    }
    if matches!(bot.avatar, Some(Avatar::Image)) {
        declared.insert("avatar".into());
    }
    let memory_files: BTreeSet<&str> = files
        .iter()
        .filter(|f| f.role == "memory")
        .map(|f| f.path.as_str())
        .collect();
    let declared_memory: BTreeSet<String> = bot
        .memory
        .iter()
        .map(|topic| format!("memory/{topic}.md"))
        .collect();
    if carried != declared
        || memory_files.len() != declared_memory.len()
        || declared_memory
            .iter()
            .any(|path| !memory_files.contains(path.as_str()))
        || bot.skills.iter().any(|s| {
            !files
                .iter()
                .any(|f| f.path == format!("skills/{s}/SKILL.md"))
        })
    {
        return Err(fault("package_undeclared_part"));
    }
    Ok(())
}

/// Orca `skillFrontmatterName`: the name in the opening frontmatter only, exactly once.
fn skill_frontmatter_name(text: &str) -> Option<String> {
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.first()?.trim_end() != "---" {
        return None;
    }
    let end = lines
        .iter()
        .enumerate()
        .skip(1)
        .find(|(_, line)| line.trim_end() == "---")?
        .0;
    let names: Vec<&str> = lines[1..end]
        .iter()
        .filter_map(|line| {
            let rest = line.strip_prefix("name")?;
            rest.trim_start_matches([' ', '\t']).strip_prefix(':')
        })
        .collect();
    let [raw] = names[..] else { return None };
    let raw = raw.trim();
    let quoted = ['"', '\''].iter().find_map(|q| {
        let inner = raw.strip_prefix(*q)?;
        let close = inner.rfind(*q)?;
        let after = inner[close + 1..].trim();
        (after.is_empty() || after.starts_with('#')).then(|| inner[..close].to_owned())
    });
    let value = quoted.unwrap_or_else(|| {
        let cut = raw
            .char_indices()
            .find(|&(i, c)| c == '#' && i > 0 && raw[..i].ends_with(char::is_whitespace))
            .map_or(raw.len(), |(i, _)| i);
        raw[..cut].trim().to_owned()
    });
    (!value.is_empty()).then_some(value)
}

/// Orca `isBotAvatarImage`: a square PNG of 512 to 2000 px, at most 2 MB.
fn avatar_image(png: &[u8]) -> bool {
    const SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
    if png.len() < 24 || &png[..8] != SIGNATURE || &png[12..16] != b"IHDR" {
        return false;
    }
    let width = u32::from_be_bytes([png[16], png[17], png[18], png[19]]);
    let height = u32::from_be_bytes([png[20], png[21], png[22], png[23]]);
    width == height && (512..=2000).contains(&width) && png.len() as u64 <= MAX_AVATAR_BYTES
}

// ---- The archive ----

struct Header {
    path: String,
    size: u64,
    executable: bool,
}

fn octal(field: &[u8]) -> Option<u64> {
    let text = std::str::from_utf8(field).ok()?;
    let text = text.trim_matches(|c| c == '\0' || c == ' ');
    if text.is_empty() {
        return Some(0);
    }
    u64::from_str_radix(text, 8).ok()
}

fn c_string(field: &[u8]) -> Result<String> {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8(field[..end].to_vec()).map_err(|_| fault("package_path_invalid"))
}

/// Orca `parseSkillTarHeader`: ustar, a valid checksum, and a regular file only.
fn parse_header(block: &[u8]) -> Result<Option<Header>> {
    if block.len() != BLOCK {
        return Err(fault("package_truncated"));
    }
    if block.iter().all(|&b| b == 0) {
        return Ok(None);
    }
    let expected = octal(&block[148..156]).ok_or_else(|| fault("package_checksum"))?;
    let sum: u64 = block
        .iter()
        .enumerate()
        .map(|(i, &b)| {
            if (148..156).contains(&i) {
                32
            } else {
                u64::from(b)
            }
        })
        .sum();
    if sum != expected {
        return Err(fault("package_checksum"));
    }
    if &block[257..263] != b"ustar\0" || &block[263..265] != b"00" {
        return Err(fault("package_format"));
    }
    if !matches!(block[156], 0 | b'0') {
        return Err(fault("package_entry_type"));
    }
    let name = c_string(&block[0..100])?;
    let prefix = c_string(&block[345..500])?;
    let path = if prefix.is_empty() {
        name
    } else {
        format!("{prefix}/{name}")
    };
    if path.is_empty() {
        return Err(fault("package_path_invalid"));
    }
    let mode = octal(&block[100..108]).ok_or_else(|| fault("package_format"))?;
    let size = octal(&block[124..136]).ok_or_else(|| fault("package_format"))?;
    Ok(Some(Header {
        path,
        size,
        executable: mode & 0o111 != 0,
    }))
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn block(&mut self) -> Result<&'a [u8]> {
        self.take(BLOCK)
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .at
            .checked_add(n)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| fault("package_truncated"))?;
        let out = &self.bytes[self.at..end];
        self.at = end;
        Ok(out)
    }
    /// A file's bytes and the padding to its block, which must be zero.
    fn file(&mut self, size: u64) -> Result<&'a [u8]> {
        let size = usize::try_from(size).map_err(|_| fault("package_size_limit"))?;
        let bytes = self.take(size)?;
        let pad = (BLOCK - size % BLOCK) % BLOCK;
        if self.take(pad)?.iter().any(|&b| b != 0) {
            return Err(fault("package_format"));
        }
        Ok(bytes)
    }
}

/// A read and checked package. Its files are held in memory; nothing has been written.
#[derive(Clone, Debug)]
pub(crate) struct Package {
    transport: Transport,
    bot: BotPackage,
    dropped: Vec<String>,
    archive_sha256: String,
    files: Vec<(String, Vec<u8>)>,
}

#[derive(Clone, Debug, Default)]
pub struct Expected {
    pub package_id: Option<String>,
    pub version_id: Option<String>,
    pub bot_digest: Option<String>,
    pub archive_sha256: Option<String>,
}

/// Orca `readBotPackageArchive`, in memory: the transport manifest first, then each declared
/// file with its envelope and hash checked, then the end; then the identity of each file,
/// the avatar, skill names, bot.json and its declared parts. This port also refuses any text
/// that looks like it holds a secret, and schedules this host could not keep.
pub(crate) fn read_package(archive: &[u8], expected: &Expected) -> Result<Package> {
    if archive.len() > MAX_ARCHIVE_BYTES {
        return Err(fault("package_size_limit"));
    }
    if archive.starts_with(&[0x1f, 0x8b]) {
        return Err(fault("package_compressed"));
    }
    let mut reader = Reader {
        bytes: archive,
        at: 0,
    };
    let first = parse_header(reader.block()?)?.ok_or_else(|| fault("package_truncated"))?;
    if first.path != TRANSPORT_PATH || first.executable || first.size > MAX_TRANSPORT_BYTES {
        return Err(fault("package_file_envelope_mismatch"));
    }
    let manifest: Value = serde_json::from_slice(reader.file(first.size)?)
        .map_err(|_| fault("package_transport_invalid"))?;
    let transport = parse_transport(&manifest)?;
    let mismatch = |want: &Option<String>, have: &str| want.as_deref().is_some_and(|w| w != have);
    if mismatch(&expected.package_id, &transport.package_id)
        || mismatch(&expected.version_id, &transport.version_id)
        || mismatch(&expected.bot_digest, &transport.bot_digest)
    {
        return Err(fault("package_identity_mismatch"));
    }
    let mut files = Vec::with_capacity(transport.files.len());
    for file in &transport.files {
        let header = parse_header(reader.block()?)?.ok_or_else(|| fault("package_truncated"))?;
        if header.path != file.path
            || header.size != file.size
            || header.executable != file.executable
        {
            return Err(fault("package_file_envelope_mismatch"));
        }
        let bytes = reader.file(file.size)?;
        if sha256(bytes) != file.sha256 {
            return Err(fault("package_file_digest_mismatch"));
        }
        files.push((file.path.clone(), bytes.to_vec()));
    }
    for _ in 0..2 {
        if parse_header(reader.block()?)?.is_some() {
            return Err(fault("package_trailing_data"));
        }
    }
    if archive[reader.at..].iter().any(|&b| b != 0) {
        return Err(fault("package_trailing_data"));
    }
    let archive_sha256 = sha256(archive);
    if mismatch(&expected.archive_sha256, &archive_sha256) {
        return Err(fault("package_archive_digest_mismatch"));
    }
    for (file, (_, bytes)) in transport.files.iter().zip(&files) {
        let seen = file_identity(&file.path, bytes, file.executable);
        if seen.identity_sha256 != file.identity_sha256
            || seen.classification != file.classification
        {
            return Err(fault("package_identity_mismatch"));
        }
        match part_of(&file.path) {
            Some(Part::Avatar) if !avatar_image(bytes) => {
                return Err(fault("package_avatar_invalid"));
            }
            Some(Part::Skill(name, rest)) if rest == "SKILL.md" => {
                let text = std::str::from_utf8(bytes).unwrap_or("");
                if skill_frontmatter_name(text).as_deref() != Some(name.as_str()) {
                    return Err(fault("package_skill_name_mismatch"));
                }
            }
            _ => {}
        }
    }
    let manifest_bytes = &files
        .iter()
        .find(|(path, _)| path == MANIFEST_PATH)
        .ok_or_else(|| fault("package_manifest_required"))?
        .1;
    let value: Value =
        serde_json::from_slice(manifest_bytes).map_err(|_| fault("package_invalid"))?;
    let (bot, dropped) = parse_bot(&value)?;
    if bot.name != transport.display_name {
        return Err(fault("package_identity_mismatch"));
    }
    require_declared(&bot, &transport.files)?;
    for (file, (_, bytes)) in transport.files.iter().zip(&files) {
        if file.classification == "text"
            && std::str::from_utf8(bytes).is_ok_and(|text| text.lines().any(secret_like))
        {
            return Err(fault("package_secret"));
        }
    }
    let now = now_ms();
    for schedule in &bot.schedules {
        if !crate::schedules::Schedule::accepts(&schedule.rrule, now)
            || schedule.zone.as_deref().is_some_and(|z| !valid_zone(z))
        {
            return Err(fault("package_schedule_invalid"));
        }
    }
    Ok(Package {
        transport,
        bot,
        dropped,
        archive_sha256,
        files,
    })
}

pub(crate) fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn tar_header(path: &str, size: u64) -> Result<[u8; BLOCK]> {
    let mut h = [0u8; BLOCK];
    let (prefix, name) = if path.len() <= 100 {
        ("", path)
    } else {
        let split = path[..path.len().min(156)]
            .rfind('/')
            .filter(|&i| i <= 155 && path.len() - i - 1 <= 100)
            .ok_or_else(|| fault("package_path_invalid"))?;
        (&path[..split], &path[split + 1..])
    };
    h[..name.len()].copy_from_slice(name.as_bytes());
    h[345..345 + prefix.len()].copy_from_slice(prefix.as_bytes());
    let mut field = |range: std::ops::Range<usize>, value: u64| {
        let text = format!("{:0width$o}\0", value, width = range.len() - 1);
        h[range].copy_from_slice(text.as_bytes());
    };
    field(100..108, 0o644);
    field(108..116, 0);
    field(116..124, 0);
    field(124..136, size);
    field(136..148, 0);
    h[156] = b'0';
    h[257..263].copy_from_slice(b"ustar\0");
    h[263..265].copy_from_slice(b"00");
    h[148..156].copy_from_slice(b"        ");
    let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
    h[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
    Ok(h)
}

/// Orca `writeBotPackageArchive`, in memory: a transport manifest naming and hashing every
/// file, then the files, then the archive read back the way a recipient reads it.
pub fn write_package(meta: &PackageMeta, files: &[(&str, &[u8])]) -> Result<Vec<u8>> {
    let mut sorted: Vec<&(&str, &[u8])> = files.iter().collect();
    sorted.sort_by(|a, b| a.0.cmp(b.0));
    let mut inventory = Vec::with_capacity(sorted.len());
    for (path, bytes) in &sorted {
        valid_path(path)?;
        let part = part_of(path).ok_or_else(|| fault("package_path_not_allowed"))?;
        let id = file_identity(path, bytes, false);
        inventory.push(PackageFile {
            path: (*path).into(),
            role: role(&part),
            size: id.size,
            executable: false,
            classification: id.classification,
            sha256: id.sha256,
            identity_sha256: id.identity_sha256,
        });
    }
    let digest = package_digest(&inventory);
    let manifest = waing_bots_wire::canonical(&json!({
        "schemaVersion": 1,
        "kind": "bot",
        "packageId": meta.package_id,
        "versionId": meta.version_id,
        "name": meta.name,
        "displayName": meta.display_name,
        "description": meta.description,
        "createdAt": meta.created_at,
        "files": inventory.iter().map(|f| json!({
            "path": f.path, "size": f.size, "executable": f.executable,
            "classification": f.classification, "sha256": f.sha256,
            "identitySha256": f.identity_sha256, "role": f.role,
        })).collect::<Vec<_>>(),
        "botDigest": digest,
    }));
    let mut out = Vec::new();
    let mut push = |path: &str, bytes: &[u8]| -> Result<()> {
        out.extend_from_slice(&tar_header(path, bytes.len() as u64)?);
        out.extend_from_slice(bytes);
        out.resize(out.len().div_ceil(BLOCK) * BLOCK, 0);
        Ok(())
    };
    push(TRANSPORT_PATH, manifest.as_bytes())?;
    for (path, bytes) in sorted {
        push(path, bytes)?;
    }
    out.extend_from_slice(&[0u8; 2 * BLOCK]);
    read_package(
        &out,
        &Expected {
            bot_digest: Some(digest),
            ..Expected::default()
        },
    )?;
    Ok(out)
}

// ---- Preview ----

#[derive(Clone, Debug, Default)]
pub struct Preview {
    /// What the owner reviewed: confirming binds to it.
    pub archive_sha256: String,
    pub package_id: String,
    pub version_id: String,
    pub name: String,
    pub purpose: String,
    pub agent_hint: String,
    /// Each file and the home path it is written to.
    pub files: Vec<String>,
    pub skills: Vec<String>,
    pub memory: Vec<String>,
    pub tools: Vec<ToolOffer>,
    pub schedules: Vec<String>,
    pub connectors: Vec<String>,
    pub setup_note: Option<String>,
    /// bot.json keys this host does not take, as dotted paths.
    pub dropped_keys: Vec<String>,
}

/// What a package would make, for the owner to review. It has no effect.
pub fn preview(archive: &[u8], expected: &Expected) -> Result<Preview> {
    let package = read_package(archive, expected)?;
    Ok(package.preview())
}

impl Package {
    fn preview(&self) -> Preview {
        Preview {
            archive_sha256: self.archive_sha256.clone(),
            package_id: self.transport.package_id.clone(),
            version_id: self.transport.version_id.clone(),
            name: self.bot.name.clone(),
            purpose: self.bot.purpose.clone(),
            agent_hint: self.bot.agent_hint.clone(),
            files: self.plan_files().into_iter().map(|(to, _)| to).collect(),
            skills: self.bot.skills.clone(),
            memory: self.bot.memory.clone(),
            tools: self.bot.tools.clone(),
            schedules: self.bot.schedules.iter().map(|s| s.name.clone()).collect(),
            connectors: self.bot.connectors.clone(),
            setup_note: self.bot.setup_note.clone(),
            dropped_keys: self.dropped.clone(),
        }
    }

    pub(crate) fn package_id(&self) -> &str {
        &self.transport.package_id
    }

    pub(crate) fn name(&self) -> &str {
        &self.bot.name
    }

    /// Orca `planBotFromPackage`: every file but bot.json, and the home path it goes to.
    fn plan_files(&self) -> Vec<(String, &[u8])> {
        self.files
            .iter()
            .filter_map(|(path, bytes)| {
                let to = match part_of(path)? {
                    Part::Manifest => return None,
                    Part::Soul => SOUL_PATH.to_owned(),
                    Part::Avatar => AVATAR_PATH.to_owned(),
                    Part::Memory(topic) => format!("memory/{topic}.md"),
                    Part::Skill(name, rest) => format!("skills/{name}/{rest}"),
                };
                Some((to, bytes.as_slice()))
            })
            .collect()
    }
}

// ---- Applying a package to a new bot ----

pub struct Choice<'a> {
    /// The recipient's own agent; the package's is a hint.
    pub agent: &'a str,
    /// The tools the recipient ticked.
    pub tool_ids: &'a [&'a str],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Imported {
    pub bot: String,
    pub name: String,
    /// An earlier confirmation already made it.
    pub existing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImportedSchedule {
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub rrule: String,
    pub zone: Option<String>,
    pub results: String,
    /// Always true: the owner turns each on.
    pub paused: bool,
}

/// What the new bot is made from: a name, and optionally a package and the recipient's choices.
pub(crate) struct Making<'a> {
    pub name: &'a str,
    pub agent: &'a str,
    pub package: Option<&'a Package>,
    pub tool_ids: &'a [&'a str],
    /// Extra setup the first turn reads (a template's name, a proposal's purpose).
    pub setup: Map<String, Value>,
    /// SOUL.md for a bot made without a package.
    pub soul: Option<String>,
    /// Runs in the transaction that marks the bot made, with its id, so the caller's own
    /// record of the answer (a proposal card, a remote reservation) commits with it or not at all.
    pub finish: Option<Finish<'a>>,
}

/// The caller's own record, written with the bot's id in the commit that marks it made.
pub(crate) type Finish<'a> = &'a dyn Fn(&Transaction, &str) -> Result<()>;

/// A make-once record: digest, state, attempt, bot and name.
type MadeRow = (String, String, String, Option<String>, Option<String>);

const MADE_DDL: &str = "
    CREATE TABLE IF NOT EXISTS bot_made(key TEXT PRIMARY KEY,digest TEXT NOT NULL,
        state TEXT NOT NULL,attempt TEXT NOT NULL,bot TEXT,name TEXT);
    CREATE TABLE IF NOT EXISTS imported_schedules(bot TEXT,id TEXT,name TEXT,prompt TEXT,
        rrule TEXT,zone TEXT,results TEXT,paused INTEGER NOT NULL DEFAULT 1,
        PRIMARY KEY(bot,id));";

impl Host {
    /// A short transaction of this module's own tables, beside the roster's.
    pub(crate) fn with_tables<T>(
        &self,
        ddl: &str,
        f: impl FnOnce(&Transaction) -> Result<T>,
    ) -> Result<T> {
        let mut conn = self.connection()?;
        let tx = conn.transaction().map_err(db)?;
        tx.execute_batch(ddl).map_err(db)?;
        let result = f(&tx)?;
        tx.commit().map_err(db)?;
        Ok(result)
    }

    /// The bots on this host, by id and name, in creation order.
    pub fn roster(&self, a: &Audience) -> Result<Vec<(String, String)>> {
        owner(a)?;
        let conn = self.connection()?;
        let mut query = conn
            .prepare("SELECT id,name FROM bots ORDER BY rowid")
            .map_err(db)?;
        query
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db)?
            .collect::<rusqlite::Result<_>>()
            .map_err(db)
    }

    /// Sends one roster change through the journaled command path, at the current revision.
    pub(crate) fn roster_change(&self, target: &str, mut body: Value) -> Result<Value> {
        for _ in 0..16 {
            let revision: i64 = self
                .connection()?
                .query_row("SELECT revision FROM settings WHERE id=1", [], |r| r.get(0))
                .map_err(db)?;
            body["expected_revision"] = json!(revision);
            body["major"] = json!(1);
            let data = body.to_string();
            let frame = [&(data.len() as u32).to_be_bytes()[..], data.as_bytes()].concat();
            let request = waing_bots_wire::read_frame(&mut &frame[..])?;
            let actor = waing_bots_wire::Actor {
                bot: target.into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            };
            match self.execute(waing_bots_wire::Command { actor, request }) {
                Err(e) if e.code == "stale_revision" => continue,
                other => return other.map(|(_, view)| view),
            }
        }
        Err(fault("stale_revision"))
    }

    pub(crate) fn bot_exists(&self, bot: &str) -> Result<bool> {
        self.connection()?
            .query_row("SELECT EXISTS(SELECT 1 FROM bots WHERE id=?)", [bot], |r| {
                r.get(0)
            })
            .map_err(db)
    }

    /// Removes the bot an unfinished attempt made, if it made one and it is still there.
    fn undo_attempt(&self, key: &str, attempt: &str) -> Result<()> {
        let create = format!("{key}:{attempt}");
        let made: Option<String> = self
            .connection()?
            .query_row(
                "SELECT result FROM operations WHERE operation_id=?",
                [&create],
                |r| r.get(0),
            )
            .optional()
            .map_err(db)?;
        let bot = made
            .and_then(|result| serde_json::from_str::<Value>(&result).ok())
            .and_then(|view| view["bot"]["id"].as_str().map(str::to_owned));
        if let Some(bot) = bot
            && self.bot_exists(&bot)?
        {
            crash_point("undo")?;
            self.roster_change(
                &bot,
                json!({"action":"bots.delete","target":bot,
                    "operation_id":format!("{create}:undo"),"delete_folder":true}),
            )?;
        }
        Ok(())
    }

    /// Removes what unfinished attempts made: those of `key` only, or all of them. Every
    /// attempt runs under `applying()`, and only one host process owns a profile, so an
    /// `applying` record seen under it was left by a crash, or by a failure whose cleanup
    /// failed. An operation clears its own key before it reads any state, so a stuck leftover
    /// of another key never blocks it; the whole sweep runs once at startup, before the roster
    /// is served, so nobody uses a half-made bot that is removed later.
    pub(crate) fn finish_unfinished(&self, key: Option<&str>) -> Result<()> {
        let unfinished: Vec<(String, String)> = self.with_tables(MADE_DDL, |t| {
            let mut query = t
                .prepare(
                    "SELECT key,attempt FROM bot_made WHERE state='applying'
                    AND (?1 IS NULL OR key=?1)",
                )
                .map_err(db)?;
            query
                .query_map([key], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })?;
        for (key, attempt) in unfinished {
            self.undo_attempt(&key, &attempt)
                .map_err(|_| fault("import_cleanup_failed"))?;
            self.with_tables(MADE_DDL, |t| {
                t.execute(
                    "DELETE FROM bot_made WHERE key=? AND attempt=?",
                    [&key, &attempt],
                )
                .map(drop)
                .map_err(db)
            })?;
        }
        Ok(())
    }

    /// Orca's startup recovery for imports and proposals: removes every bot an interrupted
    /// import or confirmation left half made. `ipc::serve` runs it before serving anyone.
    pub fn finish_interrupted_imports(&self, a: &Audience) -> Result<()> {
        owner(a)?;
        let _one = applying();
        self.finish_unfinished(None)
    }

    /// Makes one bot for `key`, however often it is asked and across restarts: an earlier
    /// finished answer is returned, and an attempt a crash left unfinished is removed first.
    /// Any failure removes what the attempt made, so a half-made bot never stays; when that
    /// removal fails too, `import_cleanup_failed` says so and the next attempt finishes it.
    /// The caller holds `applying()`.
    pub(crate) fn make_once(&self, key: &str, digest: &str, making: &Making) -> Result<Imported> {
        self.finish_unfinished(Some(key))?;
        let found: Option<MadeRow> = self.with_tables(MADE_DDL, |t| {
            t.query_row(
                "SELECT digest,state,attempt,bot,name FROM bot_made WHERE key=?",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()
            .map_err(db)
        })?;
        if let Some((saved, state, _, bot, name)) = found {
            if saved != digest {
                return Err(fault("import_conflict"));
            }
            if state == "discarded" {
                return Err(fault("import_discarded"));
            }
            return Ok(Imported {
                bot: bot.unwrap_or_default(),
                name: name.unwrap_or_default(),
                existing: true,
            });
        }
        let attempt: String = self
            .connection()?
            .query_row("SELECT lower(hex(randomblob(8)))", [], |r| r.get(0))
            .map_err(db)?;
        self.with_tables(MADE_DDL, |t| {
            t.execute(
                "INSERT INTO bot_made(key,digest,state,attempt) VALUES(?,?,'applying',?)",
                params![key, digest, attempt],
            )
            .map(drop)
            .map_err(db)
        })?;
        crash_point("after_reserve")?;
        match self.make_attempt(key, &attempt, making) {
            Ok(made) => Ok(made),
            Err(error) => {
                if self.undo_attempt(key, &attempt).is_err() {
                    // The record stays `applying`: the next attempt removes the bot.
                    return Err(fault("import_cleanup_failed"));
                }
                // Nothing was made: no record either, so a retry starts clean.
                self.with_tables(MADE_DDL, |t| {
                    t.execute(
                        "DELETE FROM bot_made WHERE key=? AND attempt=?",
                        [key, &attempt],
                    )
                    .map(drop)
                    .map_err(db)
                })?;
                Err(error)
            }
        }
    }

    /// Removes whatever `key` made, finished or not: an abandoned remote proposal keeps nothing.
    pub(crate) fn discard(&self, key: &str) -> Result<()> {
        let found: Option<(String, String, Option<String>)> = self.with_tables(MADE_DDL, |t| {
            t.query_row(
                "SELECT state,attempt,bot FROM bot_made WHERE key=?",
                [key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()
            .map_err(db)
        })?;
        let Some((state, attempt, bot)) = found else {
            return Ok(());
        };
        match (state.as_str(), bot) {
            ("done", Some(bot)) if self.bot_exists(&bot)? => {
                self.roster_change(
                    &bot,
                    json!({"action":"bots.delete","target":bot,
                        "operation_id":format!("{key}:{attempt}:discard"),"delete_folder":true}),
                )?;
            }
            ("applying", _) => self.undo_attempt(key, &attempt)?,
            _ => {}
        }
        self.with_tables(MADE_DDL, |t| {
            t.execute("UPDATE bot_made SET state='discarded' WHERE key=?", [key])
                .map(drop)
                .map_err(db)
        })
    }

    fn make_attempt(&self, key: &str, attempt: &str, making: &Making) -> Result<Imported> {
        let view = self.roster_change(
            "local",
            json!({"action":"bots.create","target":"local",
                "operation_id":format!("{key}:{attempt}"),"name":making.name}),
        )?;
        let bot = view["bot"]["id"]
            .as_str()
            .ok_or_else(|| fault("storage_error"))?
            .to_owned();
        let name = view["bot"]["name"]
            .as_str()
            .unwrap_or(making.name)
            .to_owned();
        crash_point("after_create")?;
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let mut setup = making.setup.clone();
        setup.insert("agent".into(), json!(making.agent));
        let mut schedules = Vec::new();
        if let Some(soul) = &making.soul {
            files.push((SOUL_PATH.into(), soul.clone().into_bytes()));
        }
        if let Some(package) = making.package {
            let bot_package = &package.bot;
            for (to, bytes) in package.plan_files() {
                files.push((to, bytes.to_vec()));
            }
            let ticked: Vec<&ToolOffer> = bot_package
                .tools
                .iter()
                .filter(|t| making.tool_ids.contains(&t.id.as_str()))
                .collect();
            setup.insert(
                "avatar".into(),
                match &bot_package.avatar {
                    Some(Avatar::Mascot(id)) => json!(format!("mascot:{id}")),
                    Some(Avatar::Image) => json!(AVATAR_PATH),
                    None => Value::Null,
                },
            );
            setup.insert("connectors".into(), json!(bot_package.connectors));
            // Ticked tools only, without header values: the owner signs in to each.
            setup.insert(
                "tools".into(),
                json!(
                    ticked
                        .iter()
                        .map(|t| json!({"name": t.name, "url": t.url}))
                        .collect::<Vec<_>>()
                ),
            );
            setup.insert(
                "toolsToSignIn".into(),
                json!(
                    ticked
                        .iter()
                        .filter(|t| !t.header_names.is_empty())
                        .map(|t| t.name.clone())
                        .collect::<Vec<_>>()
                ),
            );
            setup.insert(
                "schedulesOff".into(),
                json!(
                    bot_package
                        .schedules
                        .iter()
                        .map(|s| s.name.clone())
                        .collect::<Vec<_>>()
                ),
            );
            setup.insert("eventsSuggested".into(), json!(bot_package.events));
            if let Some(note) = &bot_package.setup_note {
                setup.insert("sharerNote".into(), json!(note));
            }
            schedules = bot_package.schedules.clone();
        }
        let mut text = serde_json::to_string_pretty(&Value::Object(setup))
            .map_err(|_| fault("storage_error"))?;
        text.push('\n');
        files.push((SETUP_PATH.into(), text.into_bytes()));
        self.write_home(&bot, &files)?;
        crash_point("after_files")?;
        self.with_tables(MADE_DDL, |t| {
            for s in &schedules {
                t.execute(
                    "INSERT INTO imported_schedules VALUES(?,?,?,?,?,?,?,1)",
                    params![bot, s.id, s.name, s.prompt, s.rrule, s.zone, s.results],
                )
                .map_err(db)?;
            }
            let changed = t
                .execute(
                    "UPDATE bot_made SET state='done',bot=?,name=? WHERE key=? AND attempt=?",
                    params![bot, name, key, attempt],
                )
                .map_err(db)?;
            if changed != 1 {
                return Err(fault("import_conflict"));
            }
            match making.finish {
                Some(finish) => finish(t, &bot),
                None => Ok(()),
            }
        })?;
        Ok(Imported {
            bot,
            name,
            existing: false,
        })
    }

    /// Writes files under the bot's own verified home. Every folder is opened without
    /// following links, and each file is written beside its place and renamed over it.
    fn write_home(&self, bot: &str, files: &[(String, Vec<u8>)]) -> Result<()> {
        let parent = crate::homes::home_parent(&self.state, false)?;
        let home = crate::homes::validate_update(&self.state, &parent, bot)?;
        for (path, bytes) in files {
            write_at(&home, path, bytes)?;
        }
        home.sync_all().map_err(|_| fault("storage_error"))?;
        crate::homes::verify_home(&self.state, &parent, bot, &home)
    }

    /// The schedules an import brought, each paused until the owner turns it on.
    pub fn imported_schedules(&self, a: &Audience, bot: &str) -> Result<Vec<ImportedSchedule>> {
        owner(a)?;
        self.with_tables(MADE_DDL, |t| {
            let mut query = t
                .prepare(
                    "SELECT id,name,prompt,rrule,zone,results,paused FROM imported_schedules
                    WHERE bot=? AND bot IN (SELECT id FROM bots) ORDER BY rowid",
                )
                .map_err(db)?;
            query
                .query_map([bot], |r| {
                    Ok(ImportedSchedule {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        prompt: r.get(2)?,
                        rrule: r.get(3)?,
                        zone: r.get(4)?,
                        results: r.get(5)?,
                        paused: r.get(6)?,
                    })
                })
                .map_err(db)?
                .collect::<rusqlite::Result<_>>()
                .map_err(db)
        })
    }

    /// Makes one bot from a reviewed package. `reviewed` is the archive digest the owner saw in
    /// the preview; `import_id` names this import, so a retry or a restart finds its answer.
    pub fn import_package(
        &self,
        a: &Audience,
        import_id: &str,
        archive: &[u8],
        expected: &Expected,
        reviewed: &str,
        choice: &Choice,
    ) -> Result<Imported> {
        owner(a)?;
        if !url_safe_id(import_id, 64) {
            return Err(fault("invalid_request"));
        }
        if sha256(archive) != reviewed {
            return Err(fault("package_changed"));
        }
        if !AGENTS.contains(&choice.agent) {
            return Err(fault("invalid_agent"));
        }
        let package = read_package(archive, expected)?;
        let _one = applying();
        let mut setup = Map::new();
        setup.insert("importedFrom".into(), json!(package.transport.package_id));
        self.make_once(
            &format!("import:{import_id}"),
            &package.archive_sha256,
            &Making {
                name: package.name(),
                agent: choice.agent,
                package: Some(&package),
                tool_ids: choice.tool_ids,
                setup,
                soul: None,
                finish: None,
            },
        )
    }
}

fn io_fault(error: nix::Error) -> waing_bots_wire::Fault {
    match error {
        nix::Error::ELOOP | nix::Error::ENOTDIR | nix::Error::EISDIR => {
            fault("package_path_linked")
        }
        _ => fault("storage_error"),
    }
}

/// Opens `name` in `dir` as a folder, never through a link.
fn open_child(dir: &File, name: &str) -> Result<File> {
    use nix::fcntl::{OFlag, openat};
    let flags = OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_RDONLY | OFlag::O_CLOEXEC;
    openat(dir, name, flags, nix::sys::stat::Mode::empty())
        .map(File::from)
        .map_err(io_fault)
}

/// Writes `bytes` at `path` beneath `dir`, creating folders, never following a link, with no
/// execute bit. The file is written under a fresh name and renamed into place.
fn write_at(dir: &File, path: &str, bytes: &[u8]) -> Result<()> {
    use nix::fcntl::{OFlag, openat, renameat};
    use nix::sys::stat::{Mode, mkdirat};
    valid_path(path)?;
    let segments: Vec<&str> = path.split('/').collect();
    let (name, folders) = segments
        .split_last()
        .ok_or_else(|| fault("package_path_invalid"))?;
    let mut current = dir.try_clone().map_err(|_| fault("storage_error"))?;
    for folder in folders {
        match mkdirat(&current, *folder, Mode::from_bits_truncate(0o700)) {
            Ok(()) | Err(nix::Error::EEXIST) => {}
            Err(error) => return Err(io_fault(error)),
        }
        current = open_child(&current, folder)?;
    }
    let temporary = format!(
        ".import-{}.tmp",
        &sha256(format!("{path}{}", now_ms()).as_bytes())[..16]
    );
    let flags =
        OFlag::O_WRONLY | OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC;
    let mut file = File::from(
        openat(
            &current,
            temporary.as_str(),
            flags,
            Mode::from_bits_truncate(0o600),
        )
        .map_err(io_fault)?,
    );
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| fault("storage_error"));
    let renamed = written
        .and_then(|()| renameat(&current, temporary.as_str(), &current, *name).map_err(io_fault));
    if renamed.is_err() {
        let _ = nix::unistd::unlinkat(
            &current,
            temporary.as_str(),
            nix::unistd::UnlinkatFlags::NoRemoveDir,
        );
    }
    renamed?;
    current.sync_all().map_err(|_| fault("storage_error"))
}

/// Reads a regular file at `path` beneath `dir` without following any link.
fn read_at(dir: &File, path: &str, max: u64) -> Result<Vec<u8>> {
    use nix::fcntl::{OFlag, openat};
    use std::io::Read;
    let segments: Vec<&str> = path.split('/').collect();
    let (name, folders) = segments
        .split_last()
        .ok_or_else(|| fault("package_path_invalid"))?;
    let mut current = dir.try_clone().map_err(|_| fault("storage_error"))?;
    for folder in folders {
        current = open_child(&current, folder)?;
    }
    let flags = OFlag::O_RDONLY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC | OFlag::O_NONBLOCK;
    let file = File::from(
        openat(&current, *name, flags, nix::sys::stat::Mode::empty()).map_err(io_fault)?,
    );
    let meta = file.metadata().map_err(|_| fault("storage_error"))?;
    if !meta.is_file() {
        return Err(fault("package_path_linked"));
    }
    if meta.len() > max {
        return Err(fault("package_size_limit"));
    }
    let mut bytes = Vec::new();
    file.take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| fault("storage_error"))?;
    Ok(bytes)
}

// A test stands in for a crash at a named point: it panics there, so nothing after it runs.
#[cfg(test)]
thread_local! {
    pub(crate) static CRASH_AT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
    pub(crate) static FAIL_AT: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn crash_point(name: &'static str) -> Result<()> {
    if CRASH_AT.get() == Some(name) {
        CRASH_AT.set(None);
        panic!("crash at {name}");
    }
    let fails = FAIL_AT.with_borrow_mut(|names| {
        let at = names.iter().position(|n| *n == name);
        at.map(|i| names.remove(i)).is_some()
    });
    if fails {
        return Err(fault("test_failure"));
    }
    Ok(())
}

#[cfg(not(test))]
fn crash_point(_: &'static str) -> Result<()> {
    Ok(())
}

// ---- Export ----

pub struct Selection<'a> {
    pub memory: &'a [&'a str],
    pub skills: &'a [&'a str],
    pub purpose: &'a str,
    pub agent: &'a str,
}

#[derive(Debug)]
pub struct Export {
    /// The archive, or none while a secret blocks it.
    pub archive: Option<Vec<u8>>,
    pub blocked: bool,
    /// Lines that look like they hold a secret: the path and the 1-based line.
    pub flags: Vec<(String, usize)>,
    /// Parts left out: kind, name and why (`linked`, `unreadable`, `missing`).
    pub left_out: Vec<(String, String, String)>,
}

impl Host {
    /// Orca `BotShareCandidates.prepare`, for the parts this host keeps: SOUL.md and the chosen
    /// memory notes and skills. Chats, settings and connector links are never read. A linked
    /// folder or file is left out, never followed, and any secret blocks the archive.
    pub fn export_package(
        &self,
        a: &Audience,
        bot: &str,
        selection: &Selection,
        meta: &PackageMeta,
    ) -> Result<Export> {
        owner(a)?;
        if !AGENTS.contains(&selection.agent) {
            return Err(fault("invalid_agent"));
        }
        let name: String = self
            .connection()?
            .query_row("SELECT name FROM bots WHERE id=?", [bot], |r| r.get(0))
            .optional()
            .map_err(db)?
            .ok_or_else(|| fault("bot_missing"))?;
        let parent = crate::homes::home_parent(&self.state, false)?;
        let home = crate::homes::validate_update(&self.state, &parent, bot)?;
        let mut left_out = Vec::new();
        let mut files: Vec<(String, Vec<u8>)> = Vec::new();
        let soul = read_at(&home, SOUL_PATH, MAX_TOTAL_BYTES).map_err(|e| {
            if e.code == "package_path_linked" {
                fault("soul_linked")
            } else {
                e
            }
        })?;
        files.push((SOUL_PATH.into(), soul));
        let mut memory = Vec::new();
        for topic in &chosen(selection.memory) {
            if !part_name(topic) {
                return Err(fault("invalid_request"));
            }
            match read_at(&home, &format!("memory/{topic}.md"), MAX_TOTAL_BYTES) {
                Ok(bytes) => {
                    files.push((format!("memory/{topic}.md"), bytes));
                    memory.push(*topic);
                }
                Err(e) => left_out.push(("memory".into(), (*topic).into(), why(&e))),
            }
        }
        let mut skills = Vec::new();
        for skill in &chosen(selection.skills) {
            if !part_name(skill) {
                return Err(fault("invalid_request"));
            }
            let folder = open_child(&home, "skills").and_then(|s| open_child(&s, skill));
            let mut found = Vec::new();
            let read = folder.and_then(|dir| {
                collect_files(
                    &dir,
                    &format!("skills/{skill}"),
                    0,
                    &mut found,
                    &mut left_out,
                )
            });
            match read {
                Ok(())
                    if found
                        .iter()
                        .any(|(p, _)| *p == format!("skills/{skill}/SKILL.md")) =>
                {
                    files.extend(found);
                    skills.push(*skill);
                }
                Ok(()) => left_out.push(("skill".into(), (*skill).into(), "missing".into())),
                Err(e) => left_out.push(("skill".into(), (*skill).into(), why(&e))),
            }
        }
        let bot_json = waing_bots_wire::canonical(&json!({
            "schemaVersion": 1,
            "name": name,
            "purpose": selection.purpose,
            "agentHint": selection.agent,
            "skills": skills.iter().map(|s| json!({"name": s})).collect::<Vec<_>>(),
            "tools": [],
            "connectors": [],
            "schedules": [],
            "eventSuggestions": [],
            "memory": memory.iter().map(|t| json!({"topic": t})).collect::<Vec<_>>(),
        }));
        let mut flags = Vec::new();
        for (path, bytes) in files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .chain([(MANIFEST_PATH, bot_json.as_bytes())])
        {
            if let Ok(text) = std::str::from_utf8(bytes) {
                for (index, line) in text.lines().enumerate() {
                    if secret_like(line) {
                        flags.push((path.to_owned(), index + 1));
                    }
                }
            }
        }
        if !flags.is_empty() {
            return Ok(Export {
                archive: None,
                blocked: true,
                flags,
                left_out,
            });
        }
        files.push((MANIFEST_PATH.into(), bot_json.into_bytes()));
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, b)| (p.as_str(), b.as_slice()))
            .collect();
        let archive = write_package(
            &PackageMeta {
                display_name: &name,
                ..*meta
            },
            &refs,
        )?;
        Ok(Export {
            archive: Some(archive),
            blocked: false,
            flags,
            left_out,
        })
    }
}

/// Each chosen part once, in name order.
fn chosen<'s>(parts: &[&'s str]) -> Vec<&'s str> {
    let mut parts = parts.to_vec();
    parts.sort_unstable();
    parts.dedup();
    parts
}

fn why(error: &waing_bots_wire::Fault) -> String {
    if error.code == "package_path_linked" {
        "linked"
    } else {
        "unreadable"
    }
    .into()
}

/// A skill folder's regular files, without following links; a linked entry is left out.
fn collect_files(
    dir: &File,
    prefix: &str,
    depth: usize,
    found: &mut Vec<(String, Vec<u8>)>,
    left_out: &mut Vec<(String, String, String)>,
) -> Result<()> {
    use nix::dir::{Dir, Type};
    if depth > 8 {
        return Err(fault("package_path_invalid"));
    }
    let mut entries = Dir::openat(
        dir,
        ".",
        nix::fcntl::OFlag::O_DIRECTORY
            | nix::fcntl::OFlag::O_NOFOLLOW
            | nix::fcntl::OFlag::O_RDONLY,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(io_fault)?;
    let mut names = Vec::new();
    for entry in entries.iter() {
        let entry = entry.map_err(io_fault)?;
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "." || name == ".." {
            continue;
        }
        names.push((name, entry.file_type()));
    }
    names.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, kind) in names {
        let path = format!("{prefix}/{name}");
        if valid_path(&path).is_err() || credential_file(&name) {
            left_out.push(("file".into(), path, "not_allowed".into()));
            continue;
        }
        match kind {
            Some(Type::Directory) => {
                collect_files(&open_child(dir, &name)?, &path, depth + 1, found, left_out)?
            }
            Some(Type::File) => found.push((path.clone(), read_at(dir, &name, MAX_TOTAL_BYTES)?)),
            _ => left_out.push(("file".into(), path, "linked".into())),
        }
    }
    Ok(())
}

// ---- A bot from another app ----

#[derive(Clone, Debug)]
pub struct Earlier {
    pub bot: String,
    pub name: String,
    pub app: String,
    pub path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct Candidate {
    pub agent: String,
    pub name: String,
    /// Shown with `~` for the home folder.
    pub path: String,
    pub absolute: PathBuf,
    /// The bot an earlier import made from it.
    pub imported_as: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Source {
    pub app: String,
    pub home: String,
    pub bots: Vec<Candidate>,
}

const MAX_BOTS_PER_APP: usize = 24;

fn is_dir(path: &Path) -> bool {
    path.is_dir()
}

fn child_folders(path: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(path)
        .map(|entries| {
            entries
                .filter_map(|entry| entry.ok())
                .filter(|entry| entry.file_type().is_ok_and(|t| t.is_dir()))
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| !name.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn tilde(path: &Path, home: &Path) -> String {
    match path.strip_prefix(home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// Orca `botNameFromId`.
fn name_from_id(id: &str) -> String {
    let words: String = id
        .split(['_', '-'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let words = words.trim();
    let mut chars = words.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => id.into(),
    }
}

/// The name OpenClaw's IDENTITY.md gives the agent ("- **Name:** Molty"): the first Name line
/// only, so an unfilled one never takes the next line.
fn identity_name(workspace: &Path) -> Option<String> {
    let folder = File::open(workspace).ok()?;
    let bytes = read_at(&folder, "IDENTITY.md", MAX_MANIFEST_BYTES).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let raw = text.lines().find_map(|line| {
        let rest = line.trim_start_matches([' ', '\t', '*', '-']);
        let rest = rest.trim_start_matches('*');
        let rest = rest
            .get(..4)
            .filter(|w| w.eq_ignore_ascii_case("name"))
            .map(|_| &rest[4..])?;
        let rest = rest.trim_start_matches('*').trim_start_matches([' ', '\t']);
        let rest = rest.strip_prefix(':')?;
        let value = rest
            .trim_start_matches([' ', '\t'])
            .trim_start_matches('*')
            .trim_matches([' ', '\t']);
        (!value.is_empty()).then(|| value.to_owned())
    })?;
    let name = raw.trim_end_matches('*').trim().to_owned();
    (valid_bot_name(&name) && !name.starts_with('(')).then_some(name)
}

/// Orca `findBotImportSources`: the apps found, each with its bots, and the bot an earlier
/// import made from each. Reads folder names and IDENTITY.md's name line only.
pub fn find_sources(
    home: &Path,
    platform: &str,
    env: &HashMap<String, String>,
    earlier: &[Earlier],
) -> Vec<Source> {
    let mut found = Vec::new();
    // OpenClaw, under any of its earlier names.
    let roots: Vec<PathBuf> = env
        .get("OPENCLAW_STATE_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .into_iter()
        .chain(
            [".openclaw", ".clawdbot", ".moltbot"]
                .iter()
                .map(|n| home.join(n)),
        )
        .collect();
    if let Some(root) = roots.into_iter().find(|r| is_dir(r)) {
        let mut ids = child_folders(&root.join("agents"));
        if ids.is_empty() && is_dir(&root.join("workspace")) {
            ids.push("main".into());
        }
        let bots = ids
            .into_iter()
            .take(MAX_BOTS_PER_APP)
            .map(|agent| {
                let mut places = Vec::new();
                if agent == "main" {
                    places.push(root.join("workspace"));
                }
                places.push(root.join(format!("workspace-{agent}")));
                places.push(root.join("workspace").join(&agent));
                let workspace = places.into_iter().find(|p| is_dir(p));
                let folder = workspace
                    .clone()
                    .unwrap_or_else(|| root.join("agents").join(&agent));
                Candidate {
                    name: workspace
                        .as_deref()
                        .and_then(identity_name)
                        .unwrap_or_else(|| name_from_id(&agent)),
                    agent,
                    path: tilde(&folder, home),
                    absolute: folder,
                    imported_as: None,
                }
            })
            .collect();
        found.push(Source {
            app: "openclaw".into(),
            home: tilde(&root, home),
            bots,
        });
    }
    // Hermes: a HERMES_HOME that names a profile points two levels below the Hermes folder.
    let hermes = env
        .get("HERMES_HOME")
        .filter(|v| !v.is_empty())
        .map(|set| {
            let path = PathBuf::from(set.trim_end_matches('/'));
            match path.parent() {
                Some(parent) if parent.file_name().is_some_and(|n| n == "profiles") => {
                    parent.parent().map(Path::to_path_buf).unwrap_or(path)
                }
                _ => path,
            }
        })
        .unwrap_or_else(|| home.join(".hermes"));
    if is_dir(&hermes) {
        let profile = |p: &Path| p.join("SOUL.md").exists() || p.join("config.yaml").exists();
        let mut bots = Vec::new();
        if profile(&hermes) {
            bots.push(Candidate {
                agent: "default".into(),
                name: "Hermes".into(),
                path: tilde(&hermes, home),
                absolute: hermes.clone(),
                imported_as: None,
            });
        }
        for name in child_folders(&hermes.join("profiles")) {
            let folder = hermes.join("profiles").join(&name);
            if bots.len() < MAX_BOTS_PER_APP && profile(&folder) {
                bots.push(Candidate {
                    name: name_from_id(&name),
                    agent: name,
                    path: tilde(&folder, home),
                    absolute: folder,
                    imported_as: None,
                });
            }
        }
        found.push(Source {
            app: "hermes".into(),
            home: tilde(&hermes, home),
            bots,
        });
    }
    // OpenBot.
    let data = match platform {
        "darwin" => home.join("Library/Application Support/OpenBot"),
        "win32" => env
            .get("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"))
            .join("OpenBot"),
        _ => env
            .get("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("OpenBot"),
    };
    let agents = home.join("OpenBot/Agents");
    if is_dir(&data) || is_dir(&agents) {
        let bots = child_folders(&agents)
            .into_iter()
            .take(MAX_BOTS_PER_APP)
            .map(|agent| {
                let id = agent
                    .strip_prefix("agent-")
                    .or_else(|| agent.strip_prefix("bot-"))
                    .unwrap_or(&agent);
                // Older agents are named by a random id; their bot reads the real name later.
                let b = id.as_bytes();
                let uuid_like = b.len() > 13
                    && b[..8].iter().all(u8::is_ascii_hexdigit)
                    && b[8] == b'-'
                    && b[9..13].iter().all(u8::is_ascii_hexdigit)
                    && b[13] == b'-';
                let folder = agents.join(&agent);
                Candidate {
                    name: if uuid_like {
                        "OpenBot agent".into()
                    } else {
                        name_from_id(id)
                    },
                    agent: agent.clone(),
                    path: tilde(&folder, home),
                    absolute: folder,
                    imported_as: None,
                }
            })
            .collect();
        found.push(Source {
            app: "openbot".into(),
            home: tilde(&data, home),
            bots,
        });
    }
    for source in &mut found {
        for candidate in &mut source.bots {
            candidate.imported_as = earlier
                .iter()
                .find(|e| e.app == source.app && e.path == candidate.absolute)
                .map(|e| e.bot.clone());
        }
    }
    found
}

/// What a bot in another app's folder brings, as a package to preview and import the same way:
/// its SOUL.md (or a line naming it) and its memory notes. Only Markdown notes are opened, never
/// config, keys or databases; links are left out, and each line that looks like it holds a
/// secret is left out (Orca `redactBotText`). The rest of what the old bot knew is the new
/// bot's first turn to bring over, with its owner, as in Orca.
pub fn app_package(folder: &Path, name: &str, package_id: &str) -> Result<(Vec<u8>, Vec<String>)> {
    if !valid_bot_name(name) || !url_safe_id(package_id, 128) {
        return Err(fault("invalid_request"));
    }
    let root = File::open(folder).map_err(|_| fault("source_unreadable"))?;
    let mut left_out = Vec::new();
    let clean = |bytes: &[u8], left_out: &mut Vec<String>, path: &str| -> Option<Vec<u8>> {
        let text = std::str::from_utf8(bytes)
            .ok()
            .filter(|t| !t.contains('\0'))?;
        let mut lines = Vec::new();
        for line in text.split('\n') {
            if secret_like(line) {
                left_out.push(format!("{path}: a line that looked like it held a secret"));
                lines.push("[line left out: it looked like it held a secret]");
            } else {
                lines.push(line);
            }
        }
        Some(lines.join("\n").into_bytes())
    };
    let soul = match read_at(&root, SOUL_PATH, MAX_MANIFEST_BYTES) {
        Ok(bytes) => {
            let text = clean(&bytes, &mut left_out, SOUL_PATH);
            if text.is_none() {
                left_out.push("SOUL.md: not text".into());
            }
            text
        }
        Err(e) => {
            left_out.push(format!("SOUL.md: {}", why(&e)));
            None
        }
    }
    .unwrap_or_else(|| format!("# {name}\n").into_bytes());
    let mut files = vec![(SOUL_PATH.to_owned(), soul)];
    let mut topics = Vec::new();
    if let Ok(memory) = open_child(&root, "memory") {
        let mut names: Vec<String> = std::fs::read_dir(folder.join("memory"))
            .map(|entries| {
                entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        for file in names {
            let Some(topic) = file.strip_suffix(".md").filter(|t| part_name(t)) else {
                left_out.push(format!("memory/{file}: not a note"));
                continue;
            };
            if topics.len() == 64 {
                left_out.push(format!("memory/{file}: more than 64 notes"));
                continue;
            }
            match read_at(&memory, &file, MAX_MANIFEST_BYTES) {
                Ok(bytes) => match clean(&bytes, &mut left_out, &file) {
                    Some(text) => {
                        files.push((format!("memory/{topic}.md"), text));
                        topics.push(topic.to_owned());
                    }
                    None => left_out.push(format!("memory/{file}: not text")),
                },
                Err(e) => left_out.push(format!("memory/{file}: {}", why(&e))),
            }
        }
    }
    let bot_json = waing_bots_wire::canonical(&json!({
        "schemaVersion": 1, "name": name, "purpose": "", "agentHint": "claude",
        "skills": [], "tools": [], "connectors": [], "schedules": [], "eventSuggestions": [],
        "memory": topics.iter().map(|t| json!({"topic": t})).collect::<Vec<_>>(),
    }));
    files.push((MANIFEST_PATH.into(), bot_json.into_bytes()));
    let refs: Vec<(&str, &[u8])> = files
        .iter()
        .map(|(p, b)| (p.as_str(), b.as_slice()))
        .collect();
    let archive = write_package(
        &PackageMeta {
            package_id,
            version_id: "1",
            name: "bot-imported",
            display_name: name,
            description: "",
            created_at: "1970-01-01T00:00:00.000Z",
        },
        &refs,
    )?;
    Ok((archive, left_out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::turns::Audience::Owner;

    fn package() -> Vec<u8> {
        package_named("Ivy")
    }

    // WP9-1: a package's own manifest keeps the bytes released builds wrote:
    // compact JSON with sorted keys, at every depth.
    #[test]
    fn the_package_manifest_is_written_with_sorted_keys() {
        let archive = package();
        let has = |needle: &[u8]| archive.windows(needle.len()).any(|w| w == needle);
        assert!(has(br#"{"botDigest":""#));
        assert!(has(br#""files":[{"classification":""#));
    }

    fn package_named(name: &str) -> Vec<u8> {
        let slug = format!("bot-{}", name.to_ascii_lowercase());
        let bot = format!(
            r#"{{"schemaVersion":1,"name":"{name}","purpose":"","agentHint":"claude","skills":[],"tools":[],"connectors":[],"schedules":[{{"id":"s1","name":"Daily","prompt":"p","rrule":"FREQ=DAILY;BYHOUR=9","results":"chat"}}],"eventSuggestions":[],"memory":[{{"topic":"notes"}}]}}"#
        );
        let soul = format!("# {name}\n");
        write_package(
            &PackageMeta {
                package_id: "p",
                version_id: "1",
                name: &slug,
                display_name: name,
                description: "",
                created_at: "2026-11-08T00:00:00.000Z",
            },
            &[
                (MANIFEST_PATH, bot.as_bytes()),
                ("SOUL.md", soul.as_bytes()),
                ("memory/notes.md", b"A note\n"),
            ],
        )
        .unwrap()
    }

    fn import(h: &Host, archive: &[u8]) -> Result<Imported> {
        import_as(h, "imp", archive)
    }

    fn import_as(h: &Host, id: &str, archive: &[u8]) -> Result<Imported> {
        h.import_package(
            &Owner,
            id,
            archive,
            &Expected::default(),
            &sha256(archive),
            &Choice {
                agent: "claude",
                tool_ids: &[],
            },
        )
    }

    fn homes(root: &Path) -> usize {
        std::fs::read_dir(root.join("bots/homes")).map_or(0, |e| e.count())
    }

    fn crash(h: &Host, archive: &[u8], at: &'static str) {
        CRASH_AT.set(Some(at));
        let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| import(h, archive)));
        assert!(run.is_err(), "no crash at {at}");
    }

    #[test]
    fn a_restart_at_any_point_of_an_import_ends_with_exactly_one_bot() {
        for at in ["after_reserve", "after_create", "after_files"] {
            let dir = crate::test_profile();
            let archive = package();
            let h = crate::open(dir.path()).unwrap();
            crash(&h, &archive, at);
            drop(h);
            let h = crate::open(dir.path()).unwrap();
            let made = import(&h, &archive).unwrap();
            assert!(!made.existing, "{at}");
            assert_eq!(h.roster(&Owner).unwrap().len(), 1, "{at}");
            assert_eq!(homes(dir.path()), 1, "{at}");
            assert_eq!(
                h.imported_schedules(&Owner, &made.bot).unwrap().len(),
                1,
                "{at}"
            );
            let again = import(&h, &archive).unwrap();
            assert_eq!(again.bot, made.bot);
            assert!(again.existing);
        }
    }

    #[test]
    fn a_failure_after_the_bot_is_made_removes_it_and_its_home() {
        for at in ["after_create", "after_files"] {
            let dir = crate::test_profile();
            let archive = package();
            let h = crate::open(dir.path()).unwrap();
            FAIL_AT.set(vec![at]);
            assert_eq!(
                import(&h, &archive).unwrap_err().code,
                "test_failure",
                "{at}"
            );
            assert!(h.roster(&Owner).unwrap().is_empty(), "{at}: a bot stayed");
            assert_eq!(homes(dir.path()), 0, "{at}: a home stayed");
            let made = import(&h, &archive).unwrap();
            assert!(!made.existing);
            assert_eq!(
                h.roster(&Owner).unwrap(),
                vec![(made.bot.clone(), "Ivy".into())]
            );
            assert_eq!(homes(dir.path()), 1, "{at}");
        }
    }

    #[test]
    fn a_failed_undo_is_reported_and_finished_by_a_retry() {
        let dir = crate::test_profile();
        let archive = package();
        let h = crate::open(dir.path()).unwrap();
        FAIL_AT.set(vec!["after_files", "undo"]);
        assert_eq!(
            import_as(&h, "first", &archive).unwrap_err().code,
            "import_cleanup_failed"
        );
        assert_eq!(h.roster(&Owner).unwrap().len(), 1);
        let made = import_as(&h, "first", &archive).unwrap();
        assert!(!made.existing);
        assert_eq!(
            h.roster(&Owner).unwrap(),
            vec![(made.bot.clone(), "Ivy".into())]
        );
        assert_eq!(homes(dir.path()), 1);
    }

    #[test]
    fn a_leftover_another_import_cannot_remove_never_blocks_this_one() {
        let dir = crate::test_profile();
        let archive = package();
        let h = crate::open(dir.path()).unwrap();
        FAIL_AT.set(vec!["after_files", "undo"]);
        assert_eq!(
            import_as(&h, "first", &archive).unwrap_err().code,
            "import_cleanup_failed"
        );
        // The first import's leftover still cannot be removed; another import goes ahead.
        FAIL_AT.set(vec!["undo"]);
        let made = import_as(&h, "second", &package_named("Oak")).unwrap();
        FAIL_AT.set(vec![]);
        assert_eq!(h.roster(&Owner).unwrap().len(), 2);
        // Startup finishes it, and keeps the finished import.
        h.finish_interrupted_imports(&Owner).unwrap();
        assert_eq!(
            h.roster(&Owner).unwrap(),
            vec![(made.bot.clone(), "Oak".into())]
        );
        assert_eq!(homes(dir.path()), 1);
    }

    #[test]
    fn startup_removes_what_an_interrupted_import_made_before_anything_else_runs() {
        for at in ["after_create", "after_files"] {
            let dir = crate::test_profile();
            let archive = package();
            let h = crate::open(dir.path()).unwrap();
            CRASH_AT.set(Some(at));
            let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                import_as(&h, "first", &archive)
            }));
            assert!(run.is_err(), "no crash at {at}");
            drop(h);
            let h = crate::open(dir.path()).unwrap();
            assert_eq!(h.roster(&Owner).unwrap().len(), 1, "{at}");
            h.finish_interrupted_imports(&Owner).unwrap();
            assert!(h.roster(&Owner).unwrap().is_empty(), "{at}");
            assert_eq!(homes(dir.path()), 0, "{at}");
            assert_eq!(
                h.finish_interrupted_imports(&crate::turns::Audience::Other)
                    .unwrap_err()
                    .code,
                "denied"
            );
        }
    }
}
