//! Resolve the existing read tool against the opened session's sidecar.
//! An arbitrary workspace session cannot grant access to the profile store.
use crate::compose::{Chat, Context, Feature, Registered};
use serde_json::Value;
use std::{
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};
use waing_host::{
    artifacts::{Limits, Store},
    r#loop::ToolResult,
};

struct Artifacts {
    agent: PathBuf,
}

pub(crate) fn register(session: &Context<'_>) -> Registered {
    Ok(session.agent.map(|agent| {
        Box::new(Artifacts {
            agent: agent.to_owned(),
        }) as Box<dyn Feature>
    }))
}

impl Artifacts {
    /// The store and the open session's name in it, for a read of a path
    /// with the exact shape of an ID; any other name, such as
    /// artifact-notes.md, is a workspace file whatever the store says.
    fn owner(&self, chat: &Chat<'_>, call: &Value) -> Option<(Result<Store, ()>, String)> {
        if call["name"] != "read" {
            return None;
        }
        let id = call["arguments"]["path"].as_str()?.strip_prefix("artifact-")?;
        if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return None;
        }
        // The same folder however it was spelled: HOME may be a symlink.
        let catalog = self.agent.join("sessions").canonicalize().ok()?;
        let file = chat.file?.canonicalize().ok()?;
        let session = file.strip_prefix(&catalog).ok()?.to_str()?.to_owned();
        let store = Store::new(&self.agent, &catalog, Limits::default()).map_err(|_| ());
        Some((store, session))
    }
}

impl Feature for Artifacts {
    /// Python tools/read.py:115-139: with both line and byte arguments, a
    /// registered ID keeps the byte ones; a file keeps the line ones, which
    /// the file reader's own preparation does.
    fn prepare(&self, chat: &Chat<'_>, call: &mut Value) {
        let Some((Ok(store), session)) = self.owner(chat, call) else {
            return;
        };
        let path = call["arguments"]["path"].as_str().unwrap_or_default().to_owned();
        if let Some(args) = call["arguments"].as_object_mut()
            && (args.contains_key("byte_offset") || args.contains_key("byte_limit"))
            && (args.contains_key("offset") || args.contains_key("limit"))
            && store.claims(&session, &path)
        {
            args.remove("offset");
            args.remove("limit");
        }
    }
    fn answer(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> Option<ToolResult> {
        let (store, session) = self.owner(chat, call)?;
        let Ok(store) = store else {
            return Some(ToolResult::Error("Artifact store unavailable".into()));
        };
        let result = store.read_tool(&session, &call["arguments"], chat.secret, &|| {
            abort.load(Ordering::SeqCst)
        })?;
        Some(match result {
            Ok(page) => ToolResult::Success {
                text: page.text,
                terminate: false,
            },
            Err(reason) => ToolResult::Error(reason),
        })
    }
}
