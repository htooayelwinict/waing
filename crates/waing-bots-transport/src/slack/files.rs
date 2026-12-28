//! The file on the authenticated message is the entire source of metadata.
//! File bodies, thumbnails, upload tickets and download links stay out of scope.
use super::{Slack, id};
use serde_json::Value;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileMetadata {
    pub id: String,
    pub name: String,
    pub media_type: Option<String>,
    pub size: Option<u64>,
}

impl Slack {
    /// Available on redelivery of the same update until the durable host ACK.
    pub fn message_files(&self, update_id: i64) -> &[FileMetadata] {
        self.pending.as_ref().filter(|p| p.update.id == update_id)
            .map_or(&[], |p| p.files.as_slice())
    }
}

fn filename(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    !name.is_empty() && name.encode_utf16().count() <= 1024 && name == name.trim()
        && !matches!(name, "." | "..")
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(|c| c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
        && !["xox", "xapp-", "bearer ", "token=", "secret=", "password=", "sk-", "ghp_"]
            .iter().any(|part| lower.contains(part))
}

fn metadata(file: &Value, team: &str, user: &str) -> Option<FileMetadata> {
    let file_id = file["id"].as_str().filter(|s| id(s, "F"))?;
    let name = file["name"].as_str().filter(|s| filename(s))?;
    if file["user"] != user || file["user_team"] != team || file["is_external"] != false
        || file.get("team_id").is_some_and(|t| t != team)
        || file.get("source_team").is_some_and(|t| t != team)
        || file.get("mode").is_some_and(|m| !matches!(m.as_str(), Some("hosted" | "snippet" | "post")))
        || file.get("file_access").is_some_and(|v| v != "visible")
    {
        return None;
    }
    let media_type = match file.get("mimetype") {
        None => None,
        Some(v) => {
            let media = v.as_str()?;
            let (main, sub) = media.split_once('/')?;
            if media.len() > 128 || [main, sub].iter().any(|s| s.is_empty()
                || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b".+-_".contains(&b))) {
                return None;
            }
            Some(media.to_owned())
        }
    };
    let size = match file.get("size") {
        None => None,
        Some(v) => Some(v.as_u64().filter(|n| *n <= (1u64 << 53) - 1)?),
    };
    Some(FileMetadata { id:file_id.to_owned(), name:name.to_owned(), media_type, size })
}

pub(super) fn attached(payload: &Value, team: &str, user: &str) -> Vec<FileMetadata> {
    let event = &payload["event"];
    let Some(entries) = event["files"].as_array() else { return vec![]; };
    if entries.len() > 10 || payload.get("is_ext_shared_channel").is_some_and(|v| v != false)
        || ["user_team","source_team","team_id"].iter().any(|k| event.get(*k).is_some_and(|v| v != team))
    {
        return vec![];
    }
    let mut files = Vec::new();
    for entry in entries {
        if let Some(file) = metadata(entry, team, user) {
            if files.iter().any(|seen: &FileMetadata| seen.id == file.id) { return vec![]; }
            files.push(file);
        }
    }
    files
}
