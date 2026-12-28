//! Run a single, explicitly requested search through the Code tool session.
//! Public output contains the size of the returned page only.
use super::*;
use waing_connectors::google::{Error, Workspace};
use waing_host::{
    Config, OperationId, Sdk, SessionId, SessionKey, SessionSpec, Turn, TurnRequest,
    runtime::LocalModel,
    tools::{Scope, google::WorkspaceTask},
};

struct Read {
    host: Host,
    address: String,
    generation: i64,
    session: Arc<WorkspaceSession>,
    count: Arc<Mutex<Option<usize>>>,
}
impl Workspace for Read {
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> waing_connectors::google::Result<Value> {
        let current =
            || self.host.google_grant_generation(&self.address).ok() == Some(self.generation);
        if service != "gmail"
            || method != "GET"
            || body.is_some()
            || !current()
            || !path.starts_with("/gmail/v1/users/me/threads")
        {
            return Err(Error::Denied);
        }
        let reply = self
            .session
            .request(service, method, path, None, None)
            .map_err(|_| Error::Unavailable)?;
        if !current() {
            return Err(Error::Denied);
        }
        if path.starts_with("/gmail/v1/users/me/threads?") {
            *self.count.lock().map_err(|_| Error::Denied)? =
                Some(reply.get("threads").map_or(Ok(0), |rows| {
                    rows.as_array().map(Vec::len).ok_or(Error::Malformed)
                })?);
        }
        Ok(reply)
    }
}

pub(super) fn search(
    h: &Host,
    manager: &AccountManager,
    address: &str,
    generation: i64,
    query: &str,
) -> Result<Value> {
    if query.trim().is_empty() || query.len() > 2048 || query.chars().any(char::is_control) {
        return Err(invalid());
    }
    let session = h
        .google_sessions
        .lock()
        .map_err(|_| storage())?
        .get(address)
        .filter(|(g, _)| *g == generation)
        .map(|(_, w)| w.clone())
        .ok_or_else(sign_in)?;
    let (_, scopes) = h.lifecycle(|t| {
        let saved = grant(t, address)?;
        if saved.0 != generation {
            return Err(stale());
        }
        Ok(saved)
    })?;
    let name = id()?;
    let consumer = Consumer::Code(name.clone());
    let slot = h
        .dispatch
        .reserve(&format!("google-code:{name}"))
        .map_err(|_| held())?;
    manager
        .allow(address, generation as u64, consumer.clone())
        .map_err(|_| sign_in())?;
    let lease = manager
        .select(address, consumer, "google.gmail.search")
        .map_err(|_| sign_in())?;
    let count = Arc::new(Mutex::new(None));
    let api = lease
        .code_workspace(Read {
            host: h.clone(),
            address: address.into(),
            generation,
            session,
            count: count.clone(),
        })
        .map_err(|_| sign_in())?;
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "owner".into(),
        policy_revision: 1,
        required: vec![],
    })
    .map_err(|_| held())?;
    let code = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new(&name).map_err(|_| invalid())?,
            generation: 1,
        }))
        .map_err(|_| held())?;
    let scratch = tempfile::tempdir().map_err(|_| storage())?;
    let (tools, retire) = code
        .with_scoped_workspace(
            scratch.path(),
            address,
            address,
            &scopes,
            api,
            WorkspaceTask::Inbox,
        )
        .map_err(|_| held())?;
    let args = json!({"query":query,"limit":10});
    let prompt = format!("/tool google_gmail_search {args}");
    let once = std::sync::atomic::AtomicBool::new(false);
    let tools = tools.with_approval(move |a| {
        Some(
            if a.operation.as_str() == "search"
                && a.call["arguments"] == args
                && !once.swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                Scope::Once
            } else {
                Scope::Deny
            },
        )
    });
    let result = tools.run(
        &LocalModel,
        "local",
        TurnRequest {
            operation: OperationId::new("search").map_err(|_| invalid())?,
            turn: Turn::Prompt {
                text: prompt,
                images: vec![],
            },
        },
    );
    retire.revoke();
    result.map_err(|_| held())?;
    if !slot.current() || h.google_grant_generation(address)? != generation {
        return Err(stale());
    }
    let matches = count.lock().map_err(|_| storage())?.ok_or_else(held)?;
    Ok(json!({"pageSize":matches,"limit":10}))
}
