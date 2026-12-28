//! Workspace clients. The embedding host owns authorization, account selection
//! and bounded HTTPS. No bearer material crosses the tool boundary.
use serde_json::{Value, json};
use std::fmt::Write;

#[path = "../../shared/google_services.rs"]
pub mod services;
pub mod gmail;
pub mod consent;
pub mod account;
pub mod client;
pub mod readiness;
pub mod reply_draft;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Invalid,
    Malformed,
    Denied,
    Missing,
    Unavailable,
    TooLarge,
}

pub type Result<T> = std::result::Result<T, Error>;

/// The callback must use the selected account, reject redirects, and bound
/// response bytes and time. Only a provider 404 may produce Missing.
pub trait Reader: Sync {
    fn get(&self, path: &str) -> Result<Value>;
}

fn encode(value: &str) -> String {
    let mut out = String::new();
    for b in value.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => out.push(b as char),
            b' ' => out.push('+'),
            _ => { let _ = write!(out, "%{b:02X}"); }
        }
    }
    out
}

fn id(s: &str) -> bool {
    (1..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'-' | b'_'))
}

fn rows<'a>(data: &'a Value, field: &str) -> Result<&'a [Value]> {
    match data.as_object().ok_or(Error::Malformed)?.get(field) {
        None => Ok(&[]),
        Some(v) => v.as_array().map(Vec::as_slice).ok_or(Error::Malformed),
    }
}

fn page(data: &Value, out: &mut Value) -> Result<()> {
    if let Some(token) = data.get("nextPageToken") {
        if !token.as_str().is_some_and(|s| (1..=2048).contains(&s.len())) {
            return Err(Error::Malformed);
        }
        out["nextPageToken"] = token.clone();
    }
    Ok(())
}

mod calendar;
mod files;
mod sheets;

/// A session bound to one account. Hosts pin the origin for each service,
/// authorize each call and never retry a mutation after an uncertain reply.
/// No implementation receives credentials through operation parameters.
pub trait Workspace: Sync {
    /// Restricted embeddings can narrow the operations available under a
    /// session grant. Existing hosts retain their own per-request admission.
    fn permits_action(&self, _account:&str, _action:&str) -> bool { true }
    fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>) -> Result<Value>;
    /// Wrappers that wait for approval must forward this guard after the wait.
    /// The final transport checks it at dispatch. In-flight I/O cannot be undone.
    fn request_checked(
        &self, service: &'static str, method: &'static str, path: &str,
        body: Option<&Value>, live: &dyn Fn() -> bool,
    ) -> Result<Value> {
        if !live() { return Err(Error::Denied); }
        self.request(service, method, path, body)
    }
    fn drive_resource(&self, _path: &str, _key: &str) -> Result<Value> { Err(Error::Denied) }
    fn drive_download(&self, _path: &str, _key: &str) -> Result<Vec<u8>> { Err(Error::Denied) }
    /// Apply the same dispatch guard to Drive media reads.
    fn drive_download_checked(&self, path: &str, key: &str, live: &dyn Fn() -> bool) -> Result<Vec<u8>> {
        if !live() { return Err(Error::Denied); }
        self.drive_download(path, key)
    }
    fn zone_offset_ms(&self, zone: &str, _instant_ms: i64) -> Result<i64> {
        if matches!(zone,"UTC"|"Etc/UTC") { Ok(0) } else { Err(Error::Unavailable) }
    }
    fn download(&self, _service: &'static str, _path: &str) -> Result<Vec<u8>> { Err(Error::Denied) }
    fn upload(&self, _path: &str, _metadata: &Value, _bytes: &[u8], _mime: &str) -> Result<Value> { Err(Error::Denied) }
}

struct Mail<'a>(&'a dyn Workspace);
impl Reader for Mail<'_> {
    fn get(&self, path: &str) -> Result<Value> {
        self.0.request("gmail","GET",path,None)
    }
}

/// Run an admitted, schema-checked operation. The host must bind the
/// account and the exact parameters to the user's decision before calling.
pub fn run(api: &dyn Workspace, account: &str, action: &str, p: &Value) -> Result<Value> {
    if !api.permits_action(account, action) { return Err(Error::Denied); }
    if account.is_empty() || !services::describe(action).is_some_and(|s| s.accepts(p)) { return Err(Error::Invalid); }
    let reference = || p["ref"].as_str().ok_or(Error::Invalid);
    match action {
        "google.gmail.search" => gmail::search(&Mail(api),account,p["query"].as_str().ok_or(Error::Invalid)?,
            p["limit"].as_u64().unwrap_or(20) as usize,p["pageToken"].as_str()),
        "google.gmail.read" => gmail::read(&Mail(api),account,reference()?,p["offset"].as_u64().unwrap_or(0) as usize),
        "google.gmail.attachment" => gmail::attachment(&Mail(api),reference()?),
        "google.gmail.draft" | "google.gmail.send" | "google.gmail.modify" => gmail::write(api,account,action,p),
        "google.contacts.find" => calendar::run(api,account,action,p),
        s if s.starts_with("google.calendar.") => calendar::run(api,account,action,p),
        s if s.starts_with("google.sheets.") => sheets::run(api,account,action,p),
        s if s.starts_with("google.drive.") || s.starts_with("google.docs.") => files::run(api,account,action,p),
        _ => Err(Error::Invalid),
    }
}
