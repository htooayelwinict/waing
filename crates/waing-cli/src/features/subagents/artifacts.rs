//! Parent-owned publication, after typed validation and before public settlement.
//! subagent_runtime_support.py:31–90 and session_subagents.py:508–542.
use crate::compose::{Chat, Secrets, known};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::Metadata,
    io::Read,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::{SystemTime, UNIX_EPOCH},
};
use waing_host::{
    artifacts::{Limits, Producer, Store},
    delegation::tools::Publication,
    files::Files,
};

const INVALID: &str = "invalid_source";
const UNAVAILABLE: &str = "[artifact unavailable]";

// Non-catalog chats have a session-local registry. A declared file stays
// path-backed, as in artifacts.py:73–122. Recheck confinement on every read.
#[derive(Clone, PartialEq, Eq)]
enum Reference {
    File(PathBuf),
    Trace(String),
}

#[derive(Clone, Default)]
pub(super) struct Local(Arc<Mutex<HashMap<String, HashMap<String, Reference>>>>);

impl Local {
    pub(super) fn claims(&self, chat: &Chat<'_>, call: &Value) -> bool {
        call["name"] == "read"
            && call["arguments"]["path"]
                .as_str()
                .is_some_and(|id| self.get(chat.id, id).is_some())
    }

    fn get(&self, session: &str, id: &str) -> Option<Reference> {
        self.0.lock().ok()?.get(session)?.get(id).cloned()
    }

    fn register(&self, session: &str, value: Reference) -> Result<String, &'static str> {
        let mut sessions = self.0.lock().map_err(|_| INVALID)?;
        let refs = sessions.entry(session.to_owned()).or_default();
        if matches!(value, Reference::File(_))
            && let Some((id, _)) = refs.iter().find(|(_, v)| **v == value)
        {
            return Ok(id.clone());
        }
        let id = format!("artifact-{}", crate::bots::nonce()?);
        refs.insert(id.clone(), value);
        Ok(id)
    }
}

struct Saved {
    store: Store,
    session: String,
}

pub(super) struct Owner {
    local: Local,
    session: String,
    root: PathBuf,
    home: Option<PathBuf>,
    agent: Option<PathBuf>,
    saved: Option<Saved>,
    held: [Secrets; 2],
    secret: Option<String>,
}

impl Owner {
    pub(super) fn new(
        agent: Option<&Path>,
        home: Option<PathBuf>,
        chat: &Chat<'_>,
        local: Local,
    ) -> Self {
        // The model never supplies a catalog or a session name.
        let agent = agent.and_then(|p| p.canonicalize().ok());
        let saved = agent.as_deref().and_then(|agent| {
            let catalog = agent.join("sessions");
            let file = chat.file?.canonicalize().ok()?;
            let session = file.strip_prefix(&catalog).ok()?.to_str()?.to_owned();
            let store = Store::new(agent, &catalog, Limits::default()).ok()?;
            Some(Saved { store, session })
        });
        Self {
            session: chat.id.to_owned(),
            local,
            root: chat.cwd.to_owned(),
            home,
            agent,
            saved,
            held: chat.held.map(Clone::clone),
            secret: chat.secret.map(str::to_owned),
        }
    }

    fn protected(&self, text: &str) -> bool {
        self.held
            .iter()
            .flat_map(known)
            .chain(self.secret.clone())
            .any(|key| !key.is_empty() && text.contains(&key))
    }

    fn source(
        &self,
        path: &Path,
        stop: &dyn Fn() -> bool,
    ) -> Result<(PathBuf, Vec<u8>), &'static str> {
        let before = path.symlink_metadata().map_err(|_| INVALID)?;
        let resolved = path.canonicalize().map_err(|_| INVALID)?;
        if !resolved.starts_with(&self.root) {
            return Err("outside_workspace");
        }
        if !before.is_file()
            || self.agent.as_ref().is_some_and(|p| resolved.starts_with(p))
            || resolved.components().any(|part| {
                let name = part.as_os_str().to_string_lossy().to_ascii_lowercase();
                name == ".env"
                    || name.starts_with(".env.")
                    || matches!(
                        name.as_str(),
                        ".ssh"
                            | ".aws"
                            | ".gnupg"
                            | "credentials"
                            | "credentials.json"
                            | "auth.json"
                    )
            })
        {
            return Err(INVALID);
        }
        let limit = Limits::default().object_bytes;
        if before.len() > limit {
            return Err("object_limit");
        }
        let files = Files::new(&self.root).map_err(|_| INVALID)?;
        let mut data = Vec::new();
        let same = |m: Metadata| {
            m.is_file()
                && m.dev() == before.dev()
                && m.ino() == before.ino()
                && m.len() == before.len()
                && m.mtime() == before.mtime()
                && m.mtime_nsec() == before.mtime_nsec()
        };
        // Reopen beneath the pinned workspace descriptor, checking identity
        // before and after reading. Never promote by reopening the path.
        let ok = files.sources("read", &json!({"path":resolved}), stop, &mut |file| {
            if !file.metadata().is_ok_and(same) || stop() {
                return Ok(false);
            }
            file.take(limit + 1)
                .read_to_end(&mut data)
                .map_err(|_| INVALID.to_owned())?;
            Ok(data.len() as u64 == before.len() && file.metadata().is_ok_and(same))
        });
        if !matches!(ok, Ok(true)) || !path.symlink_metadata().is_ok_and(same) {
            return Err("source_changed");
        }
        let text = std::str::from_utf8(&data).map_err(|_| "invalid_utf8")?;
        if self.protected(text) || stop() {
            return Err(INVALID);
        }
        Ok((resolved, data))
    }

    pub(super) fn read(&self, args: &Value, stop: &dyn Fn() -> bool) -> Result<String, String> {
        let id = args["path"].as_str().unwrap_or_default();
        if args.get("limit").is_some() || args.get("offset").is_some() {
            return Err(format!(
                "Virtual artifacts require byte pagination. Retry read with path={id}, byte_offset=0, byte_limit=51200; do not use offset/limit."
            ));
        }
        let offset = args["byte_offset"].as_f64().unwrap_or(0.).trunc();
        if offset < 0. {
            return Err("byte_offset must be non-negative".into());
        }
        let limit = args["byte_limit"].as_f64().map_or(51200, |n| n as usize);
        let data = match self.local.get(&self.session, id) {
            Some(Reference::File(path)) => {
                self.source(&path, stop)
                    .map_err(|_| "Artifact unavailable")?
                    .1
            }
            Some(Reference::Trace(text)) if !self.protected(&text) => text.into_bytes(),
            _ => return Err("Artifact unavailable".into()),
        };
        if stop() {
            return Err("Operation aborted".into());
        }
        waing_host::files::artifact_page(&data, offset as usize, limit).map(|page| page.text)
    }

    fn save(&self, path: Option<&Path>, data: Vec<u8>) -> Result<String, &'static str> {
        let Some(saved) = &self.saved else {
            let reference = match path {
                Some(p) => Reference::File(p.to_owned()),
                None => Reference::Trace(String::from_utf8(data).map_err(|_| "invalid_trace")?),
            };
            return self.local.register(&self.session, reference);
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| INVALID)?
            .as_millis() as u64;
        let kind = if path.is_some() {
            "subagent-output"
        } else {
            "subagent-trace"
        };
        saved
            .store
            .promote(&saved.session, &data, kind, Producer::default(), true, now)
            .map_err(|_| {
                if path.is_some() {
                    INVALID
                } else {
                    "invalid_trace"
                }
            })
    }

    pub(super) fn trace(&self, result: &mut Publication) {
        let trace = result.trace_json();
        let promoted = if self.protected(&trace) {
            Err("invalid_trace")
        } else {
            self.save(None, trace.into_bytes())
        };
        match promoted {
            Ok(id) => result.artifacts.push(id),
            Err(code) => result.errors.push(format!("artifact_unavailable:{code}")),
        }
    }

    pub(super) fn publish(&self, result: &mut Publication, stop: &dyn Fn() -> bool) {
        let mut replacements = Vec::new();
        for raw in std::mem::take(&mut result.artifacts) {
            if stop() {
                return;
            }
            if raw.starts_with("artifact-")
                && (self.local.get(&self.session, &raw).is_some()
                    || self
                        .saved
                        .as_ref()
                        .is_some_and(|s| s.store.read(&s.session, &raw, 0, 1).is_ok()))
            {
                result.artifacts.push(raw);
                continue;
            }
            // Path.expanduser runs before lstat and workspace confinement.
            // Never fall back to a literal tilde directory on expansion failure.
            let path = if raw.starts_with('~') {
                let (Some(home), Ok(relative)) = (&self.home, Path::new(&raw).strip_prefix("~"))
                else {
                    result
                        .errors
                        .push("artifact_unavailable:invalid_source".into());
                    replacements.push((raw, UNAVAILABLE.to_owned()));
                    continue;
                };
                self.root.join(home.join(relative))
            } else {
                self.root.join(&raw)
            };
            let promoted = self.source(&path, stop).and_then(|(resolved, data)| {
                let id = self.save(Some(&resolved), data)?;
                Ok((resolved, id))
            });
            let (path, replacement) = match promoted {
                Ok((resolved, id)) => {
                    result.artifacts.push(id.clone());
                    (resolved, id)
                }
                Err(code) => {
                    result.errors.push(format!("artifact_unavailable:{code}"));
                    (path, UNAVAILABLE.to_owned())
                }
            };
            if !raw.is_empty() {
                replacements.push((raw, replacement.clone()));
            }
            replacements.push((path.to_string_lossy().into_owned(), replacement));
        }
        replacements.sort_by_key(|(path, _)| std::cmp::Reverse(path.chars().count()));
        replacements.dedup();
        for text in [&mut result.summary, &mut result.response] {
            for (path, replacement) in &replacements {
                let growth = replacement.len().saturating_sub(path.len());
                if growth > 0 && text.matches(path).count() * growth + text.len() > 1 << 20 {
                    *text = UNAVAILABLE.into();
                    break;
                }
                *text = text.replace(path, replacement);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn outside_catalog_reads_are_scoped_rechecked_and_never_saved_to_the_profile() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let agent = root.join("agent");
        fs::create_dir_all(agent.join("sessions")).unwrap();
        let external = root.join("external.jsonl");
        fs::write(&external, "").unwrap();
        let note = root.join("note");
        fs::write(&note, "bounded").unwrap();
        let held = Secrets::default();
        let child: crate::compose::Child = Arc::new(|_, _, _, _, _, _| Err(String::new()));
        let mut chat = Chat {
            id: "owner",
            file: Some(&external),
            cwd: &root,
            secret: None,
            child: &child,
            bound: &Default::default(),
            held: [&held, &held],
        };
        let local = Local::default();
        let owner = Owner::new(Some(&agent), None, &chat, local.clone());
        let mut result = Publication {
            artifacts: vec!["note".into()],
            ..Default::default()
        };
        owner.publish(&mut result, &|| false);
        let id = result.artifacts[0].clone();
        let call = json!({"name":"read","arguments":{"path":id,"byte_offset":1,"byte_limit":3}});
        assert!(local.claims(&chat, &call));
        assert!(
            owner
                .read(&call["arguments"], &|| false)
                .unwrap()
                .starts_with("oun\n")
        );
        chat.id = "other";
        assert!(!local.claims(&chat, &call));
        let mut repeated = Publication {
            artifacts: vec![id.clone(), "note".into()],
            ..Default::default()
        };
        owner.publish(&mut repeated, &|| false);
        assert_eq!(repeated.artifacts, [id.clone(), id]);
        held.write().unwrap().push("synthetic-test-value".into());
        fs::write(&note, "synthetic-test-value").unwrap();
        assert!(owner.read(&call["arguments"], &|| false).is_err());
        assert!(!agent.join("artifacts").exists());
    }
}
