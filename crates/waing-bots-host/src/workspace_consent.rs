//! Private, single-use desktop consent for an approved tenant or opt-in personal Gmail.
//! No IPC entry point, profile writes, implicit browser or inherited grants.

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn restricted_workspace_personal_consent_is_explicit_and_account_bound() {
        let config = json!({"installed":{"client_id":"demo.apps.googleusercontent.com",
            "client_secret":"fixture","project_id":"isolated"}});
        let client = DesktopClient::import(config.to_string().as_bytes()).unwrap();
        let account = "fixture@gmail.com";
        assert!(Pending::start(&client, "isolated", "gmail.com", account, 4300, Operation::Inbox).is_err());
        let begin = |project, address, op| Pending::start_personal(&client, project, address, 4300, op);
        assert!(begin("wrong", account, Operation::Inbox).is_err());
        for address in ["fixture@lab.invalid", "a@b@gmail.com", "@gmail.com", "a b@gmail.com"] {
            assert!(begin("isolated", address, Operation::Inbox).is_err());
        }
        assert!(begin("isolated", account, Operation::Draft { thread: "../".into() }).is_err());
        let (pending, prompt) = begin("isolated", account, Operation::Inbox).unwrap();
        let state = prompt.authorize_url.split("&state=").nth(1).unwrap().split('&').next().unwrap();
        let callback = format!("{}?state={state}&code=fixture", prompt.redirect_uri);
        pending.finish_with(&callback, |_, selected, identity| {
            assert_eq!(selected, account);
            assert!(matches!(identity, DesktopIdentity::Personal));
            Ok(((), prompt.scopes))
        }).unwrap();
    }

    #[test]
    fn restricted_workspace_callback_binds_project_account_and_scopes() {
        let config = json!({"installed":{"client_id":"demo.apps.googleusercontent.com",
            "client_secret":"fixture&secret","project_id":"isolated"}});
        let client = DesktopClient::import(config.to_string().as_bytes()).unwrap();
        let begin = |project, account| {
            Pending::start(
                &client,
                project,
                "lab.invalid",
                account,
                4300,
                Operation::Inbox,
            )
        };
        assert!(begin("wrong", "a@lab.invalid").is_err());
        assert!(begin("isolated", "a@gmail.com").is_err());
        for case in 0..4 {
            let (pending, prompt) = begin("isolated", "a@lab.invalid").unwrap();
            let state = prompt
                .authorize_url
                .split("&state=")
                .nth(1)
                .unwrap()
                .split('&')
                .next()
                .unwrap();
            let callback = format!(
                "{}?state={}&code=a%26b",
                prompt.redirect_uri,
                if case == 0 { "wrong" } else { state }
            );
            let mut sent = false;
            let result = pending.finish_with(&callback, |form, account, identity| {
                sent = true;
                assert!(form.contains("code=a%26b&"));
                assert!(form.contains("client_secret=fixture%26secret&"));
                assert!(form.contains("code_verifier="));
                assert_eq!(account, "a@lab.invalid");
                assert!(matches!(identity, DesktopIdentity::Hosted(d) if d == "lab.invalid"));
                let mut scopes = prompt.scopes;
                if case == 1 {
                    scopes.pop();
                }
                if case == 2 {
                    scopes.push("https://www.googleapis.com/auth/gmail.compose".into());
                }
                Ok(((), scopes))
            });
            assert_eq!(sent, case != 0);
            assert_eq!(result.is_ok(), case == 3);
        }
    }
}

use waing_bots_transport::google::workspace::{Failure, WorkspaceSession, personal_gmail_address};
use serde_json::Value;
use waing_connectors::google::{
    Error, Result, Workspace,
    client::DesktopClient,
    consent::{Flow, Prompt},
    reply_draft::ReplyDraft,
};

#[derive(Clone)]
pub enum Operation {
    Inbox,
    Draft { thread: String },
    Calendar,
    Drive,
}

impl Operation {
    fn actions(&self) -> &'static [&'static str] {
        match self {
            Self::Inbox => &["google.gmail.search"],
            Self::Draft { .. } => &["google.gmail.draft"],
            Self::Calendar => &["google.calendar.suggestTime"],
            Self::Drive => &["google.drive.search", "google.drive.read"],
        }
    }

    fn permits(&self, service: &str, method: &str, path: &str, body: bool) -> bool {
        let route = path.split('?').next().unwrap_or_default();
        let item = |prefix: &str| {
            route.strip_prefix(prefix).is_some_and(|s| {
                !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
            })
        };
        match (self, service, method, body) {
            (Self::Inbox, "gmail", "GET", false) => {
                route == "/gmail/v1/users/me/threads" || item("/gmail/v1/users/me/threads/")
            }
            (Self::Draft { thread }, "gmail", "GET", false) => {
                path == format!("/gmail/v1/users/me/threads/{thread}?format=full")
            }
            (Self::Draft { .. }, "gmail", "POST", true) => path == "/gmail/v1/users/me/drafts",
            (Self::Calendar, "calendar", "GET", false) => {
                path == "/calendar/v3/users/me/calendarList/primary"
            }
            (Self::Calendar, "calendar", "POST", true) => path == "/calendar/v3/freeBusy",
            (Self::Drive, "drive", "GET", false) => {
                route == "/drive/v3/files" || item("/drive/v3/files/")
            }
            _ => false,
        }
    }
}

enum DesktopIdentity {
    Hosted(String),
    Personal,
}

/// Inputs come from a trusted host's independent account approval, never from
/// model arguments. A domain match alone cannot establish tenant isolation.
pub struct Pending<'a> {
    client: &'a DesktopClient,
    account: String,
    identity: DesktopIdentity,
    operation: Operation,
    flow: Flow,
    id: String,
}

impl<'a> Pending<'a> {
    pub fn start(
        client: &'a DesktopClient,
        project: &str,
        domain: &str,
        account: &str,
        port: u16,
        operation: Operation,
    ) -> Result<(Self, Prompt)> {
        let (name, suffix) = account.split_once('@').ok_or(Error::Invalid)?;
        if name.is_empty()
            || !suffix.eq_ignore_ascii_case(domain)
            || !domain.contains('.')
            || !domain.split('.').all(|label| {
                !label.is_empty()
                    && label
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            || matches!(
                domain.to_ascii_lowercase().as_str(),
                "gmail.com" | "googlemail.com"
            )
        {
            return Err(Error::Denied);
        }
        Self::begin(client, project, account, port, operation, DesktopIdentity::Hosted(domain.into()))
    }

    /// Explicit opt-in for one verified consumer account. The embedding must
    /// restrict approval to synthetic data and check any draft recipient.
    pub fn start_personal(
        client: &'a DesktopClient,
        project: &str,
        account: &str,
        port: u16,
        operation: Operation,
    ) -> Result<(Self, Prompt)> {
        if !personal_gmail_address(account) {
            return Err(Error::Denied);
        }
        Self::begin(client, project, account, port, operation, DesktopIdentity::Personal)
    }

    fn begin(
        client: &'a DesktopClient,
        project: &str,
        account: &str,
        port: u16,
        operation: Operation,
        identity: DesktopIdentity,
    ) -> Result<(Self, Prompt)> {
        if project.is_empty() || client.project() != Some(project) {
            return Err(Error::Denied);
        }
        if let Operation::Draft { thread } = &operation {
            if thread.is_empty()
                || thread.len() > 128
                || !thread.bytes().all(|b| b.is_ascii_alphanumeric())
            {
                return Err(Error::Invalid);
            }
        }
        let (flow, prompt) =
            Flow::start_for_actions(client.id(), port, account, operation.actions())?;
        Ok((
            Self {
                client,
                account: account.into(),
                identity,
                operation,
                flow,
                id: prompt.flow_id.clone(),
            },
            prompt,
        ))
    }

    fn finish_with<T>(
        mut self,
        callback: &str,
        exchange: impl FnOnce(&str, &str, &DesktopIdentity) -> Result<(T, Vec<String>)>,
    ) -> Result<(T, Operation, Vec<String>)> {
        let code = self.flow.callback(&self.id, callback)?;
        let (session, scopes) = self
            .client
            .exchange_once(code, |form| exchange(form, &self.account, &self.identity))?;
        self.flow
            .publish_for_actions(&self.id, Some(&self.account), &scopes, || {
                Ok((session, self.operation, scopes.clone()))
            })
    }

    /// The trusted caller must approve the exact fixture path, query and body
    /// at each dispatch. Dropping Pending cancels a pending authorization.
    pub fn finish(
        self,
        callback: &str,
        approve: impl Fn(&str, &str, &str, Option<&Value>) -> bool + Sync + Send + 'static,
    ) -> Result<ApprovedWorkspace> {
        let operation = self.operation.clone();
        self.finish_approved(callback, |form, account, identity| {
            let (session, scopes) = match identity {
                DesktopIdentity::Hosted(domain) => WorkspaceSession::exchange_desktop(form, account, domain),
                DesktopIdentity::Personal => WorkspaceSession::exchange_personal_desktop(form, account),
            }.map_err(map_error)?;
            Ok((
                Bound {
                    session: DesktopTransport(session),
                    operation,
                    approve,
                },
                scopes,
            ))
        })
    }

    fn finish_approved<W: Workspace + Send + 'static>(
        self,
        callback: &str,
        exchange: impl FnOnce(&str, &str, &DesktopIdentity) -> Result<(W, Vec<String>)>,
    ) -> Result<ApprovedWorkspace> {
        let account = self.account.clone();
        let (bound, operation, granted) = self.finish_with(callback, exchange)?;
        #[cfg(not(feature = "google-code"))]
        drop(granted);
        let transport: Box<dyn Workspace + Send> = if let Operation::Draft { thread } = &operation {
            Box::new(ReplyDraft::new(bound, thread)?)
        } else {
            Box::new(bound)
        };
        Ok(ApprovedWorkspace {
            account,
            operation,
            #[cfg(feature = "google-code")]
            granted,
            transport,
        })
    }
}

/// A caller may move this into the Code session adapter. Raw credentials
/// and the general-purpose WorkspaceSession stay private to this module.
pub struct ApprovedWorkspace {
    account: String,
    operation: Operation,
    #[cfg(feature = "google-code")]
    granted: Vec<String>,
    transport: Box<dyn Workspace + Send>,
}

impl Workspace for ApprovedWorkspace {
    fn zone_offset_ms(&self, zone: &str, instant_ms: i64) -> Result<i64> {
        if !matches!(self.operation, Operation::Calendar) {
            return Err(Error::Denied);
        }
        if matches!(zone, "UTC" | "Etc/UTC") {
            return Ok(0);
        }
        crate::schedules::zone_offset_ms(zone, instant_ms).ok_or(Error::Invalid)
    }

    fn permits_action(&self, account: &str, action: &str) -> bool {
        self.account.eq_ignore_ascii_case(account)
            && self.operation.actions().contains(&action)
            && self.transport.permits_action(account, action)
    }
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.transport.request(service, method, path, body)
    }
    fn request_checked(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        live: &dyn Fn() -> bool,
    ) -> Result<Value> {
        self.transport
            .request_checked(service, method, path, body, live)
    }
    fn drive_download(&self, path: &str, key: &str) -> Result<Vec<u8>> {
        self.transport.drive_download(path, key)
    }
    fn drive_download_checked(
        &self,
        path: &str,
        key: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        self.transport.drive_download_checked(path, key, live)
    }
}

#[cfg(feature = "google-code")]
impl ApprovedWorkspace {
    /// Bind exactly the selection verified at consent. Code still requires
    /// a one-time approval for each individual request.
    pub fn bind_code(
        self,
        session: &waing_host::Session,
        cwd: &std::path::Path,
    ) -> Result<(
        waing_host::tools::ToolSession,
        waing_host::tools::google::Revocation,
    )> {
        use waing_host::tools::google::WorkspaceTask;
        let operation = self.operation.clone();
        let task = match &operation {
            Operation::Inbox => WorkspaceTask::Inbox,
            Operation::Draft { thread } => WorkspaceTask::ReplyDraft(thread),
            Operation::Calendar => WorkspaceTask::Availability,
            Operation::Drive => WorkspaceTask::ReadDrive,
        };
        let account = self.account.clone();
        let granted = self.granted.clone();
        session
            .with_scoped_workspace(cwd, &account, &account, &granted, self, task)
            .map_err(|_| Error::Denied)
    }
}

fn map_error(error: Failure) -> Error {
    match error {
        Failure::Missing => Error::Missing,
        Failure::Denied => Error::Denied,
        Failure::Unavailable => Error::Unavailable,
        Failure::TooLarge => Error::TooLarge,
    }
}

struct DesktopTransport(WorkspaceSession);

impl Workspace for DesktopTransport {
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.0
            .request(service, method, path, body, None)
            .map_err(map_error)
    }

    fn drive_download(&self, path: &str, key: &str) -> Result<Vec<u8>> {
        if !key.is_empty() {
            return Err(Error::Denied);
        }
        self.0.download("drive", path, None).map_err(map_error)
    }
}

struct Bound<W, F> {
    session: W,
    operation: Operation,
    approve: F,
}
impl<W: Workspace, F: Fn(&str, &str, &str, Option<&Value>) -> bool + Sync> Workspace
    for Bound<W, F>
{
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> Result<Value> {
        self.request_checked(service, method, path, body, &|| true)
    }
    fn request_checked(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        live: &dyn Fn() -> bool,
    ) -> Result<Value> {
        if !self
            .operation
            .permits(service, method, path, body.is_some())
            || !live()
            || !(self.approve)(service, method, path, body)
            || !live()
        {
            return Err(Error::Denied);
        }
        self.session
            .request_checked(service, method, path, body, live)
    }

    fn drive_download(&self, path: &str, key: &str) -> Result<Vec<u8>> {
        self.drive_download_checked(path, key, &|| true)
    }
    fn drive_download_checked(
        &self,
        path: &str,
        key: &str,
        live: &dyn Fn() -> bool,
    ) -> Result<Vec<u8>> {
        if !key.is_empty()
            || !path.ends_with("?alt=media")
            || !self.operation.permits("drive", "GET", path, false)
            || !live()
            || !(self.approve)("drive", "GET", path, None)
            || !live()
        {
            return Err(Error::Denied);
        }
        self.session.drive_download_checked(path, key, live)
    }
}

#[test]
fn restricted_workspace_service_boundaries() {
    let draft = Operation::Draft {
        thread: "abc".into(),
    };
    assert!(draft.permits("gmail", "POST", "/gmail/v1/users/me/drafts", true));
    assert!(!draft.permits("gmail", "POST", "/gmail/v1/users/me/drafts/send", true));
    assert!(!draft.permits(
        "gmail",
        "GET",
        "/gmail/v1/users/me/threads/xyz?format=full",
        false
    ));
    assert!(!Operation::Inbox.permits("gmail", "POST", "/gmail/v1/users/me/drafts", true));
    assert!(Operation::Calendar.permits("calendar", "POST", "/calendar/v3/freeBusy", true));
    assert!(!Operation::Calendar.permits(
        "calendar",
        "POST",
        "/calendar/v3/calendars/primary/events",
        true
    ));
    assert!(Operation::Drive.permits("drive", "GET", "/drive/v3/files/abc?alt=media", false));
    assert!(!Operation::Drive.permits("drive", "GET", "/drive/v3/files/../about", false));
}

#[test]
fn restricted_workspace_checks_identity_before_any_transport() {
    struct Unreachable;
    impl Workspace for Unreachable {
        fn request(
            &self,
            _: &'static str,
            _: &'static str,
            _: &str,
            _: Option<&Value>,
        ) -> Result<Value> {
            panic!("unapproved network request")
        }
    }
    let workspace = ApprovedWorkspace {
        account: "fixture@lab.invalid".into(),
        operation: Operation::Inbox,
        #[cfg(feature = "google-code")]
        granted: vec![],
        transport: Box::new(Unreachable),
    };
    let query = serde_json::json!({"query":"is:unread"});
    assert!(workspace.permits_action("fixture@lab.invalid", "google.gmail.search"));
    for (address, action) in [
        ("other@lab.invalid", "google.gmail.search"),
        ("fixture@lab.invalid", "google.drive.search"),
        ("fixture@lab.invalid", "google.gmail.send"),
    ] {
        assert_eq!(
            waing_connectors::google::run(&workspace, address, action, &query),
            Err(Error::Denied)
        );
    }
}

#[test]
fn restricted_workspace_satisfies_code_tool_session_contract() {
    fn require_host_transport<T: Workspace + Send + 'static>() {}
    require_host_transport::<ApprovedWorkspace>();
}

#[cfg(feature = "google-code")]
#[test]
fn restricted_workspace_desktop_selection_reaches_only_the_approved_code_session() {
    use serde_json::json;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::SeqCst},
    };
    use waing_host::{
        Config, OperationId, Sdk, SessionId, SessionKey, SessionSpec, Turn, TurnRequest,
        runtime::LocalModel, tools::Scope,
    };

    struct Fixture(Arc<AtomicUsize>);
    impl Workspace for Fixture {
        fn request(
            &self,
            service: &'static str,
            method: &'static str,
            path: &str,
            body: Option<&Value>,
        ) -> Result<Value> {
            assert_eq!((service, method), ("gmail", "GET"));
            assert!(path.contains("q=invoice") && body.is_none());
            self.0.fetch_add(1, SeqCst);
            Ok(json!({"threads":[]}))
        }
    }
    let config = json!({"installed":{"client_id":"demo.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"isolated"}});
    let client = DesktopClient::import(config.to_string().as_bytes()).unwrap();
    let root = tempfile::tempdir().unwrap();
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let session = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new("code").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    for (operation, mut names) in [
        (
            Operation::Draft {
                thread: "a1".into(),
            },
            vec!["google_gmail_draft"],
        ),
        (Operation::Calendar, vec!["google_calendar_suggestTime"]),
        (
            Operation::Drive,
            vec!["google_drive_read", "google_drive_search"],
        ),
        (Operation::Inbox, vec!["google_gmail_search"]),
    ] {
        let (pending, prompt) = Pending::start(
            &client,
            "isolated",
            "lab.invalid",
            "a@lab.invalid",
            4300,
            operation,
        )
        .unwrap();
        let state = prompt
            .authorize_url
            .split("&state=")
            .nth(1)
            .unwrap()
            .split('&')
            .next()
            .unwrap();
        let callback = format!("{}?state={state}&code=fixture", prompt.redirect_uri);
        let approved = pending
            .finish_approved(&callback, |_, account, identity| {
                assert_eq!(account, "a@lab.invalid");
                assert!(matches!(identity, DesktopIdentity::Hosted(d) if d == "lab.invalid"));
                Ok((Fixture(hits.clone()), prompt.scopes))
            })
            .unwrap();
        let (tools, retire) = approved.bind_code(&session, root.path()).unwrap();
        let mut actual = tools.active_tool_names();
        actual.sort();
        names.sort();
        assert_eq!(actual, names);
        assert_eq!(hits.load(SeqCst), 0);
        if names == ["google_gmail_search"] {
            let tools = tools.with_approval(|a| {
                Some(if a.operation.as_str() == "batch" {
                    Scope::Session
                } else {
                    Scope::Once
                })
            });
            for (id, n) in [("batch", 0), ("one", 1), ("retired", 1)] {
                if id == "retired" {
                    retire.revoke();
                }
                tools
                    .run(
                        &LocalModel,
                        "local",
                        TurnRequest {
                            operation: OperationId::new(id).unwrap(),
                            turn: Turn::Prompt {
                                text: r#"/tool google_gmail_search {"query":"invoice"}"#.into(),
                                images: vec![],
                            },
                        },
                    )
                    .unwrap();
                assert_eq!(hits.load(SeqCst), n);
            }
        }
    }
}

#[cfg(all(test, feature = "google-code"))]
#[path = "workspace_scenarios.rs"]
mod restricted_workspace_scenarios;
