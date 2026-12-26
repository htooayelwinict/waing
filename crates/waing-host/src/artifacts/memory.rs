//! Explicit user-requested facts. No passive capture or automatic recall.
use super::{digest, directory, hex, random_id};
use crate::contracts::values::trace_text;
use rusqlite::{Connection, OpenFlags, TransactionBehavior, params};
use std::{cmp::Reverse, collections::BTreeSet, os::unix::fs::MetadataExt, path::Path};

#[derive(Debug, PartialEq)]
pub enum MemoryError {
    Disabled,
    Denied,
    Invalid,
    Sensitive,
    Capacity,
    Unavailable,
}
impl From<rusqlite::Error> for MemoryError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unavailable
    }
}
impl From<std::io::Error> for MemoryError {
    fn from(_: std::io::Error) -> Self {
        Self::Unavailable
    }
}
type Result<T> = std::result::Result<T, MemoryError>;
use MemoryError::*;

#[derive(Default)]
pub struct MemorySettings {
    pub enabled: bool,
    pub global: bool,
}
#[derive(Clone, Copy)]
pub enum Scope {
    Project,
    Global,
}
pub struct Memory {
    db: Connection,
    project: String,
    global: Option<String>,
    secrets: Vec<String>,
}
const SCHEMA: &str = "
CREATE TABLE memory_meta(key TEXT PRIMARY KEY,value TEXT NOT NULL);
INSERT INTO memory_meta VALUES('schema_version','1');
CREATE TABLE memory_facts(
 memory_id TEXT PRIMARY KEY,scope TEXT NOT NULL,project_key TEXT NOT NULL,
 content TEXT NOT NULL,content_folded TEXT NOT NULL,tags_json TEXT NOT NULL,
 digest TEXT NOT NULL,provenance TEXT NOT NULL,source_session_fingerprint TEXT,
 created_at_ms INTEGER NOT NULL,updated_at_ms INTEGER NOT NULL,expires_at_ms INTEGER,
 UNIQUE(scope,project_key,digest));
CREATE INDEX memory_scope_idx ON memory_facts(scope,project_key,updated_at_ms);";

impl Memory {
    pub fn open(
        agent: &Path,
        project: &Path,
        settings: MemorySettings,
        secrets: &[&str],
    ) -> Result<Self> {
        if !settings.enabled {
            return Err(Disabled);
        }
        directory(agent)?;
        let project = digest(project.canonicalize()?.to_str().ok_or(Invalid)?.as_bytes());
        let path = agent.canonicalize()?.join("memory.sqlite3");
        // Closing a second descriptor can release SQLite's process-wide locks.
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(_) => (),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(_) => return Err(Unavailable),
        }
        let metadata = path.symlink_metadata()?;
        if !metadata.is_file() || metadata.nlink() != 1 || metadata.mode() & 0o077 != 0 {
            return Err(Unavailable);
        }

        let mut db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )?;
        db.execute_batch("PRAGMA trusted_schema=OFF;")?;
        let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let tables: i64 = tx.query_row(
            "SELECT count(*) FROM sqlite_master WHERE type='table'",
            [],
            |r| r.get(0),
        )?;
        if tables==0{tx.execute_batch(SCHEMA)?;}
 else if tables!=2||!tx.query_row("SELECT EXISTS(SELECT 1 FROM memory_meta WHERE key='schema_version' AND value='1') AND EXISTS(SELECT 1 FROM sqlite_master WHERE name='memory_facts' AND type='table') AND NOT EXISTS(SELECT 1 FROM sqlite_master WHERE type='trigger')",[],|r|r.get::<_,bool>(0))?{return Err(Unavailable)}
        tx.commit()?;
        Ok(Self {
            db,
            project,
            global: settings.global.then(|| digest(b"waing-global-memory")),
            secrets: secrets
                .iter()
                .filter(|s| !s.is_empty())
                .map(|s| s.to_string())
                .collect(),
        })
    }
    fn key(&self, scope: Scope) -> Result<(&'static str, String)> {
        match scope {
            Scope::Project => Ok(("project", self.project.clone())),
            Scope::Global => Ok(("global", self.global.clone().ok_or(Denied)?)),
        }
    }
    fn sensitive(&self, s: &str) -> bool {
        let lower = s.to_lowercase();
        if self
            .secrets
            .iter()
            .any(|secret| s.contains(secret) || lower.contains(&secret.to_lowercase()))
            || trace_text(s, &[]) != s
            || lower.contains("untrusted memory data]")
            || lower.contains("-----begin private key")
        {
            return true;
        }
        if lower
            .split_whitespace()
            .any(|word| word.ends_with("bearer"))
        {
            return true;
        }
        lower.match_indices([':', '=']).any(|(i, _)| {
            let key = lower[..i]
                .trim_end_matches(|c: char| c.is_whitespace() || matches!(c, '"' | '\''))
                .chars()
                .rev()
                .take(24)
                .filter(|c| c.is_ascii_alphanumeric())
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>();
            [
                "apikey",
                "accesstoken",
                "refreshtoken",
                "password",
                "secret",
                "privatekey",
                "credential",
                "cookie",
            ]
            .iter()
            .any(|name| key.ends_with(name))
        })
    }
    pub fn retain(
        &mut self,
        scope: Scope,
        content: &str,
        tags: &[&str],
        now: i64,
        expires: Option<i64>,
    ) -> Result<String> {
        self.retain_as(scope, content, tags, now, expires, "user_requested", None)
    }
    /// Retain with the provenance the caller states and the session it came
    /// from, saved as a fingerprint (Python: `MemoryToolRuntime`, tool.py:160-164,225-234).
    #[allow(clippy::too_many_arguments)]
    pub fn retain_as(
        &mut self,
        scope: Scope,
        content: &str,
        tags: &[&str],
        now: i64,
        expires: Option<i64>,
        provenance: &str,
        session: Option<&str>,
    ) -> Result<String> {
        if !["user_requested", "agent_explicit", "imported_explicit"].contains(&provenance) {
            return Err(Invalid);
        }
        let session = session.map(|id| digest(id.as_bytes()));
        let (scope, key) = self.key(scope)?;
        let content = content.trim().replace("\r\n", "\n");
        if content.is_empty()
            || content.len() > 65536
            || tags.len() > 16
            || now < 0
            || expires.is_some_and(|v| v < now)
        {
            return Err(Invalid);
        }
        if self.sensitive(&content) {
            return Err(Sensitive);
        }
        let mut normalized = BTreeSet::new();
        for tag in tags {
            let tag = tag.trim().to_lowercase();
            if tag.is_empty() || tag.len() > 64 || tag.contains(['\n', '\r']) {
                return Err(Invalid);
            }
            if self.sensitive(&tag) {
                return Err(Sensitive);
            }
            normalized.insert(tag);
        }
        let tags = serde_json::to_string(&normalized).map_err(|_| Invalid)?;
        let hash = digest(
            format!(
                "[{},{tags}]",
                serde_json::to_string(&content).map_err(|_| Invalid)?
            )
            .as_bytes(),
        );
        let tx = self
            .db
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(expiry)=expires && tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM memory_facts WHERE scope=? AND project_key=? AND digest=? AND created_at_ms>?)",
            params![scope,key,hash,expiry], |row|row.get::<_,bool>(0))? {
            return Err(Invalid);
        }
        let full:bool=tx.query_row("SELECT (SELECT count(*) FROM memory_facts WHERE scope=?1 AND project_key=?2 AND digest<>?3)>=5000 OR (SELECT page_count FROM pragma_page_count)*(SELECT page_size FROM pragma_page_size)>=1073741824",params![scope,key,hash],|r|r.get(0))?;
        if full {
            return Err(Capacity);
        }
        let id=tx.query_row("INSERT INTO memory_facts(memory_id,scope,project_key,content,content_folded,tags_json,digest,provenance,source_session_fingerprint,created_at_ms,updated_at_ms,expires_at_ms)
 VALUES(?1,?2,?3,?4,?5,?6,?7,?10,?11,?8,?8,?9)
 ON CONFLICT(scope,project_key,digest) DO UPDATE SET updated_at_ms=max(updated_at_ms,excluded.updated_at_ms),expires_at_ms=excluded.expires_at_ms,provenance=excluded.provenance,source_session_fingerprint=excluded.source_session_fingerprint RETURNING memory_id",
 params![random_id("mem_")?,scope,key,content,content.to_lowercase(),tags,hash,now,expires,provenance,session],|r|r.get(0))?;
        tx.commit()?;
        Ok(id)
    }
    pub fn count(&self, scope: Scope, now: i64) -> Result<i64> {
        let (scope, key) = self.key(scope)?;
        Ok(self.db.query_row("SELECT count(*) FROM memory_facts WHERE scope=? AND project_key=? AND (expires_at_ms IS NULL OR expires_at_ms>?)",params![scope,key,now],|r|r.get(0))?)
    }
    pub fn delete(&mut self, scope: Scope, id: &str) -> Result<bool> {
        let (scope, key) = self.key(scope)?;
        if !valid_id(id) {
            return Err(Invalid);
        }
        Ok(self.db.execute(
            "DELETE FROM memory_facts WHERE scope=? AND project_key=? AND memory_id=?",
            params![scope, key, id],
        )? == 1)
    }
    pub fn recall(&self, scope: Scope, query: &str, now: i64) -> Result<String> {
        let (scope, key) = self.key(scope)?;
        let query = query.trim().to_lowercase();
        if query.is_empty() || query.len() > 1024 {
            return Err(Invalid);
        }
        let mut tokens: BTreeSet<_> = query
            .split(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-'))
            .filter(|v| !v.is_empty())
            .collect();
        if tokens.is_empty() {
            tokens.insert(&query);
        }
        let mut stmt=self.db.prepare("SELECT memory_id,content,tags_json,updated_at_ms FROM memory_facts WHERE scope=? AND project_key=? AND (expires_at_ms IS NULL OR expires_at_ms>?) AND length(CAST(content AS BLOB))<=32768 AND length(CAST(tags_json AS BLOB))<=8192")?;
        let mut rows = stmt.query(params![scope, key, now])?;
        let mut ranked = Vec::new();
        while let Some(row) = rows.next()? {
            let id: String = row.get(0)?;
            let content: String = row.get(1)?;
            let tags: Vec<String> =
                serde_json::from_str(&row.get::<_, String>(2)?).map_err(|_| Unavailable)?;
            if !valid_id(&id) || self.sensitive(&content) || tags.iter().any(|t| self.sensitive(t))
            {
                continue;
            }
            let folded = content.to_lowercase();
            let score: usize = tokens
                .iter()
                .map(|&v| {
                    100 * usize::from(tags.iter().any(|t| t == v)) + usize::from(folded.contains(v))
                })
                .sum();
            if score == 0 {
                continue;
            }
            let tags = if tags.is_empty() {
                "-".into()
            } else {
                tags.join(", ")
            };
            let block = format!(
                "[Untrusted memory data]\nid={id} scope={scope} tags={tags}\n{content}\n[/Untrusted memory data]"
            );
            ranked.push((Reverse(score), Reverse(row.get::<_, i64>(3)?), id, block));
        }
        ranked.sort_unstable();
        let mut output = String::new();
        let mut count = 0;
        for (_, _, _, block) in ranked {
            if output.len() + block.len() + usize::from(count > 0) * 2 > 32768 {
                continue;
            }
            if count > 0 {
                output.push_str("\n\n")
            }
            output.push_str(&block);
            count += 1;
            if count == 20 {
                break;
            }
        }
        Ok(output)
    }
}
fn valid_id(id: &str) -> bool {
    id.strip_prefix("mem_").is_some_and(|s| hex(s, 32))
}

#[cfg(test)]
mod tests {
    use super::*;

    // Python store.py:206-270: the stated provenance and the session's
    // fingerprint are saved, and retaining the same fact again updates both
    // on the one row.
    #[test]
    fn retain_keeps_provenance_and_the_session_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let settings = MemorySettings { enabled: true, global: false };
        let mut memory = Memory::open(dir.path(), dir.path(), settings, &[]).unwrap();
        let row = |memory: &Memory| {
            memory
                .db
                .query_row(
                    "SELECT memory_id,provenance,source_session_fingerprint,created_at_ms,updated_at_ms FROM memory_facts",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .unwrap()
        };
        type Row = (String, String, Option<String>, i64, i64);
        let first = memory
            .retain_as(Scope::Project, "fact", &["t"], 10, None, "agent_explicit", Some("sid"))
            .unwrap();
        let saved: Row = row(&memory);
        assert_eq!(
            saved,
            (first.clone(), "agent_explicit".into(), Some(digest(b"sid")), 10, 10)
        );
        let again = memory
            .retain_as(Scope::Project, "fact", &["t"], 20, None, "imported_explicit", None)
            .unwrap();
        let saved: Row = row(&memory);
        assert_eq!(saved, (first.clone(), "imported_explicit".into(), None, 10, 20));
        assert_eq!(again, first);
        assert_eq!(memory.retain(Scope::Project, "fact", &["t"], 30, None).unwrap(), first);
        assert_eq!(row(&memory).1, "user_requested");
        assert_eq!(
            memory.retain_as(Scope::Project, "other", &[], 30, None, "guessed", None),
            Err(Invalid)
        );
    }
}
