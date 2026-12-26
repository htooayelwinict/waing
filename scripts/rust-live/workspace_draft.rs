//! E15 runs the Gmail composer against an in-memory thread. No network transport.
use serde_json::{Value, json};
#[path = "workspace_fixtures/draft.rs"]
mod fixture;
use fixture::{Mailbox, TO};
use std::sync::atomic::{AtomicUsize, Ordering};
use waing_connectors::google;

pub fn run(session: &waing_host::Session, args: &Value) -> Result<Value, String> {
    let body = args["body"].as_str().ok_or("Missing draft body")?;
    if args != &json!({"replyTo":"gmail:thread:t2","body":body})
        || !body.contains("Wednesday")
        || !body.contains("14:00 UTC")
        || body.len() > 4096
    {
        return Err("Draft scope or meeting time mismatch".into());
    }
    let requests = AtomicUsize::new(0);
    let mailbox = Mailbox {
        body,
        requests: &requests,
    };
    let saved = super::dispatch(
        session,
        google::reply_draft::ReplyDraft::new(mailbox, "t2").map_err(|_| "Invalid thread")?,
        "owner@example.invalid",
        "google.gmail.draft",
        args,
    )?;
    if requests.load(Ordering::SeqCst) != 2
        || saved["kind"] != "reply"
        || saved["ref"] != "gmail:draft:d2"
        || saved["threadRef"] != "gmail:thread:t2"
        || saved["to"] != json!([TO])
    {
        return Err("Draft receipt mismatch".into());
    }
    Ok(saved)
}
