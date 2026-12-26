//! E14 and E17 exercise the Google SDK against a read-only in-memory tenant.
use serde_json::{Value, json};
#[path = "workspace_fixtures/read.rs"]
mod fixture;
use fixture::{FILES, Tenant};
use std::collections::BTreeSet;
const ACCOUNT: &str = "fixture@example.invalid";

pub fn drive_version(line: &str) -> Result<u64, String> {
    let value = line.strip_suffix('\n').unwrap_or(line);
    value.parse::<u64>().ok()
        .filter(|n| *n > 0 && n.to_string() == value)
        .ok_or_else(|| "Expected a single positive Drive version".into())
}

pub fn inbox(session: &waing_host::Session, args: &Value) -> Result<Value, String> {
    if args != &json!({"query":"is:unread subject:Cedar"}) {
        return Err("Unexpected Gmail query".into());
    }
    let results = super::dispatch(session, Tenant(FILES[0].2), ACCOUNT, "google.gmail.search", args)?;
    let threads = results["threads"].as_array().ok_or("missing threads")?;
    let mut ids = BTreeSet::new();
    for thread in threads {
        if thread["unread"] != true
            || thread["subject"] != "Cedar"
            || !ids.insert(thread["ref"].as_str().ok_or("missing thread ref")?)
        {
            return Err("unexpected or duplicate mail".into());
        }
    }
    if threads.len() != 2
        || threads[0]["ref"] != "gmail:thread:m01"
        || threads[1]["ref"] != "gmail:thread:m04"
    {
        return Err("incorrect inbox order or membership".into());
    }
    Ok(results)
}

pub fn search(session: &waing_host::Session, args: &Value, version: u64) -> Result<Value, String> {
    if args["in"] != "test" {
        return Err("Unexpected Drive folder".into());
    }
    if args["query"] != "Spec" || args.as_object().is_none_or(|fields| fields.len() != 2) {
        return Err("Unexpected Drive filename or extra fields".into());
    }
    let results = super::dispatch(session, Tenant(version), ACCOUNT, "google.drive.search", args)?;
    let files = results["files"].as_array().ok_or("missing files")?;
    if results["folder"]["id"] != "test"
        || files.len() != 1
        || files[0]["name"] != "Spec"
        || files[0]["id"] != "spec_000000000000007"
    {
        return Err("ambiguous or wrong specification".into());
    }
    Ok(results)
}

pub fn read(session: &waing_host::Session, args: &Value, search: &Value, version: u64) -> Result<Value, String> {
    let file = &search["files"][0];
    if args != &json!({"ref":file["id"]}) || file["version"] != version.to_string() {
        return Err("Read does not match search ID and version".into());
    }
    let result = super::dispatch(session, Tenant(version), ACCOUNT, "google.drive.read", args)?;
    if result["file"] != *file || result["text"] != FILES[0].3 {
        return Err("specification mismatch".into());
    }
    Ok(result)
}

#[test]
fn drive_search_returns_a_directly_readable_id() {
    let session = super::session("E17").unwrap();
    let found = search(&session, &json!({"in":"test","query":"Spec"}), 3).unwrap();
    let file = &found["files"][0];
    let read = read(&session, &json!({"ref":file["id"]}), &found, 3).unwrap();
    assert_eq!(read["file"], *file);
    assert_eq!(read["text"], FILES[0].3);
    assert_eq!(read["file"]["version"], "3");
}
