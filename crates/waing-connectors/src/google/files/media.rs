//! Read and upload Drive file content. Bytes stay behind the account-bound
//! Workspace until the host has admitted the exact operation.
use super::{file_id, get, resource_key, summary, target, DOC, FOLDER, SHEET, SLIDES};
use crate::google::{Error, Result, Workspace};
use crate::google::sheets::read_all_tabs;
use serde_json::{json, Value};

const ROOT: &str = "/drive/v3/files";
const MAX_BYTES: usize = 10 * 1024 * 1024;
const PAGE: usize = 16_000;

fn b64_decode(value: &str) -> Result<Vec<u8>> {
    let raw = value.trim();
    if raw.is_empty() || raw.len() > MAX_BYTES.saturating_mul(4).div_ceil(3) + 4 {
        return Err(Error::TooLarge);
    }
    let mut out = Vec::with_capacity(raw.len().saturating_mul(3) / 4);
    let mut bits = 0u32;
    let mut held = 0u8;
    let mut padding = 0usize;
    for byte in raw.bytes() {
        if byte == b'=' {
            padding += 1;
            continue;
        }
        if padding != 0 { return Err(Error::Malformed); }
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            _ => return Err(Error::Malformed),
        };
        bits = (bits << 6) | u32::from(value);
        held += 6;
        while held >= 8 {
            held -= 8;
            out.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    if padding > 2 || (raw.len() % 4 != 0 && padding != 0) || bits != 0 || out.len() > MAX_BYTES {
        return Err(Error::Malformed);
    }
    Ok(out)
}

fn b64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let number = (usize::from(group[0]) << 16)
            | (usize::from(*group.get(1).unwrap_or(&0)) << 8)
            | usize::from(*group.get(2).unwrap_or(&0));
        for part in 0..4 {
            out.push(if part > group.len() { '=' } else { TABLE[(number >> (18 - part * 6)) & 63] as char });
        }
    }
    out
}

fn clip(text: &str, offset: usize, limit: usize) -> Result<(&str, usize, usize)> {
    let units = text.encode_utf16().count();
    if offset > units { return Err(Error::Invalid); }
    let mut at = 0usize;
    let mut start = text.len();
    let mut end = text.len();
    for (index, ch) in text.char_indices() {
        if at == offset { start = index; }
        if at >= offset && at.saturating_sub(offset) + ch.len_utf16() > limit {
            end = index;
            break;
        }
        at += ch.len_utf16();
    }
    if offset == units { start = text.len(); }
    if end < start { end = start; }
    Ok((&text[start..end], offset + text[start..end].encode_utf16().count(), units))
}

fn export_path(id: &str, mime: &str) -> String {
    format!("{ROOT}/{id}/export?mimeType={}", super::encode(mime))
}

fn media_path(id: &str) -> String { format!("{ROOT}/{id}?alt=media") }

fn text(api: &dyn Workspace, account: &str, resource: Option<&str>, file: &Value) -> Result<(String, String)> {
    let id = file_id(file)?;
    let mime = file["mimeType"].as_str().ok_or(Error::Malformed)?;
    let (path, source) = match mime {
        DOC => (export_path(id, "text/markdown"), "Doc as Markdown".to_owned()),
        SLIDES => (export_path(id, "text/plain"), "slides as text".to_owned()),
        SHEET => {
            let sheet = read_all_tabs(api, account, id)?;
            let mut text = String::new();
            for tab in crate::google::rows(&sheet, "tabs")? {
                let title = tab["title"].as_str().ok_or(Error::Malformed)?;
                text.push_str("## ");
                text.push_str(title);
                text.push('\n');
                for row in crate::google::rows(tab, "values")? {
                    let cells = row.as_array().ok_or(Error::Malformed)?;
                    text.push_str(&cells.iter().map(|cell| cell.as_str().map(str::to_owned).unwrap_or_else(|| cell.to_string()))
                        .collect::<Vec<_>>().join(" | "));
                    text.push('\n');
                }
                text.push('\n');
            }
            return Ok((text.trim().to_owned(), "spreadsheet".to_owned()));
        }
        FOLDER => return Err(Error::Invalid),
        value if value.starts_with("text/") || matches!(value,
            "application/json" | "application/xml" | "application/x-yaml" | "application/yaml" |
            "application/javascript" | "application/x-sh" | "application/sql") => (media_path(id), value.to_owned()),
        _ => return Err(Error::Invalid),
    };
    let bytes = api.drive_download(&path, resource.unwrap_or(""))?;
    if bytes.len() > MAX_BYTES { return Err(Error::TooLarge); }
    let text = String::from_utf8(bytes).map_err(|_| Error::Malformed)?;
    Ok((text, source))
}

fn exported(file: &Value) -> Result<(String, String)> {
    let name = file["name"].as_str().ok_or(Error::Malformed)?;
    let mime = file["mimeType"].as_str().ok_or(Error::Malformed)?;
    let export = match mime {
        DOC => Some(("application/vnd.openxmlformats-officedocument.wordprocessingml.document", "docx")),
        SHEET => Some(("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", "xlsx")),
        SLIDES => Some(("application/vnd.openxmlformats-officedocument.presentationml.presentation", "pptx")),
        "application/vnd.google-apps.drawing" => Some(("image/png", "png")),
        value if value.starts_with("application/vnd.google-apps.") => return Err(Error::Invalid),
        _ => None,
    };
    Ok(match export {
        Some((mime, extension)) if !name.to_ascii_lowercase().ends_with(&format!(".{extension}")) =>
            (export_path(file_id(file)?, mime), format!("{name}.{extension}")),
        Some((mime, _)) => (export_path(file_id(file)?, mime), name.to_owned()),
        None => (media_path(file_id(file)?), name.to_owned()),
    })
}

pub(super) fn read(api: &dyn Workspace, account: &str, action: &str, p: &Value) -> Result<Value> {
    let reference = p["ref"].as_str().ok_or(Error::Invalid)?;
    let id = target(reference)?;
    let resource = resource_key(reference);
    let file = get(api, id, resource)?;
    let metadata = summary(&file)?;
    // A media response does not carry the version from the metadata request.
    // Never return bytes under a version that changed during the read.
    let verify_version = || -> Result<()> {
        if let Some(version) = metadata.get("version") {
            let current = get(api, id, resource)?;
            if current.get("version") != Some(version) {
                return Err(Error::Unavailable);
            }
        }
        Ok(())
    };
    if action == "google.drive.download" {
        let (path, name) = exported(&file)?;
        let bytes = api.drive_download(&path, resource.unwrap_or(""))?;
        if bytes.len() > MAX_BYTES { return Err(Error::TooLarge); }
        verify_version()?;
        return Ok(json!({"file":metadata,"name":name,"data":b64(&bytes)}));
    }
    let offset = p["offset"].as_u64().unwrap_or(0) as usize;
    let (body, source) = text(api, account, resource, &file)?;
    verify_version()?;
    let (shown, to, of) = clip(&body, offset, PAGE)?;
    let mut out = json!({"account":account,"file":metadata,"source":source,"text":shown});
    if offset > 0 || to < of { out["part"] = json!({"from":offset,"to":to,"of":of}); }
    if to < of { out["nextOffset"] = json!(to); }
    Ok(out)
}

fn upload_type(name: &str, convert: bool) -> Result<(&'static str, Option<&'static str>)> {
    let extension = name.rsplit_once('.').map(|(_, value)| value.to_ascii_lowercase()).unwrap_or_default();
    let found = match extension.as_str() {
        "pdf" => ("application/pdf", None),
        "txt" => ("text/plain", Some(DOC)),
        "md" => ("text/markdown", Some(DOC)),
        "html" => ("text/html", Some(DOC)),
        "docx" => ("application/vnd.openxmlformats-officedocument.wordprocessingml.document", Some(DOC)),
        "csv" => ("text/csv", Some(SHEET)),
        "xlsx" => ("application/vnd.openxmlformats-officedocument.spreadsheetml.sheet", Some(SHEET)),
        "pptx" => ("application/vnd.openxmlformats-officedocument.presentationml.presentation", Some(SLIDES)),
        "png" => ("image/png", None),
        "jpg" | "jpeg" => ("image/jpeg", None),
        "json" => ("application/json", None),
        "zip" => ("application/zip", None),
        _ => ("application/octet-stream", None),
    };
    if convert && found.1.is_none() { return Err(Error::Invalid); }
    Ok(found)
}

pub(super) fn upload(api: &dyn Workspace, name: &str, mut metadata: Value, data: &str, convert: bool) -> Result<Value> {
    if name.trim().is_empty() || name.chars().any(char::is_control) || name.len() > 1024 { return Err(Error::Invalid); }
    let (mime, converted) = upload_type(name, convert)?;
    let bytes = b64_decode(data)?;
    if let Some(kind) = converted { metadata["mimeType"] = json!(kind); }
    if convert { metadata["name"] = json!(name.rsplit_once('.').map(|(base, _)| base).unwrap_or(name)); }
    let path = format!("/upload/drive/v3/files?uploadType=multipart&supportsAllDrives=true&fields={}", super::encode(super::FIELDS));
    let file = api.upload(&path, &metadata, &bytes, mime)?;
    let _ = file_id(&file)?;
    Ok(file)
}

#[test]
fn e17_never_returns_media_under_a_stale_version() {
    use std::sync::atomic::{AtomicBool, Ordering};
    struct Changed(AtomicBool);
    impl Workspace for Changed {
        fn request(&self, service: &'static str, method: &'static str, _: &str, _: Option<&Value>) -> Result<Value> {
            assert_eq!((service, method), ("drive", "GET"));
            let version = if self.0.load(Ordering::SeqCst) { "4" } else { "3" };
            Ok(json!({"id":"spec_000000000000007","name":"Spec","mimeType":"text/plain","version":version}))
        }
        fn drive_download(&self, _: &str, _: &str) -> Result<Vec<u8>> {
            assert!(!self.0.swap(true, Ordering::SeqCst));
            Ok(b"new content".to_vec())
        }
    }
    for action in ["google.drive.read", "google.drive.download"] {
        let transport = Changed(AtomicBool::new(false));
        let result = read(&transport, "fixture@example.invalid", action, &json!({"ref":"spec_000000000000007"}));
        assert_eq!(result, Err(Error::Unavailable));
        assert!(transport.0.load(Ordering::SeqCst));
    }
}
