//! End-to-end desktop handoff using the diagnostic suite's offline tenants.
use super::*;
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::SeqCst},
};
use waing_host::{
    Config, OperationId, OperationState, Sdk, SessionId, SessionKey, SessionSpec, Turn,
    TurnRequest, runtime::LocalModel, tools::Scope,
};

#[path = "../../../scripts/rust-live/workspace_fixtures/calendar.rs"]
mod calendar;
use calendar::day;
#[path = "../../../scripts/rust-live/workspace_fixtures/draft.rs"]
mod draft;
#[path = "../../../scripts/rust-live/workspace_fixtures/read.rs"]
mod read;

fn exercise<W: Workspace + Send + 'static>(
    operation: Operation,
    tenant: W,
    expected_requests: usize,
    calls: &[(&str, Value)],
) -> Vec<Value> {
    exercise_with_revocation(operation, tenant, expected_requests, calls, false)
}

fn exercise_with_revocation<W: Workspace + Send + 'static>(
    operation: Operation,
    tenant: W,
    expected_requests: usize,
    calls: &[(&str, Value)],
    revoke_on_last: bool,
) -> Vec<Value> {
    let config = json!({"installed":{
        "client_id":"demo.apps.googleusercontent.com",
        "client_secret":"fixture","project_id":"isolated"
    }});
    let client = DesktopClient::import(config.to_string().as_bytes()).unwrap();
    let (pending, prompt) = Pending::start(
        &client,
        "isolated",
        "lab.invalid",
        "a@lab.invalid",
        4300,
        operation.clone(),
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
    let count = Arc::new(AtomicUsize::new(0));
    let seen = count.clone();
    let retirement = Arc::new(std::sync::OnceLock::<waing_host::tools::google::Revocation>::new());
    let callback_retirement = retirement.clone();
    let approve = move |_: &str, _: &str, _: &str, _: Option<&Value>| {
        let index = seen.fetch_add(1, SeqCst);
        if revoke_on_last && index + 1 == expected_requests {
            callback_retirement.get().unwrap().revoke();
        }
        index < expected_requests
    };
    let bound = Bound {
        session: tenant,
        operation,
        approve,
    };
    let approved = pending
        .finish_approved(&callback, |_, _, _| Ok((bound, prompt.scopes)))
        .unwrap();
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let session = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new("fixture").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let root = tempfile::tempdir().unwrap();
    let (tools, retire) = approved.bind_code(&session, root.path()).unwrap();
    assert!(retirement.set(retire.clone()).is_ok());
    let tools = tools.with_approval(|_| Some(Scope::Once));
    let mut results: Vec<Value> = vec![];
    for (i, (name, args)) in calls.iter().enumerate() {
        let args = if *name == "google_drive_read" {
            let search = results.last().expect("search before read");
            let [file] = search["files"].as_array().unwrap().as_slice() else {
                panic!("stop on absent or ambiguous file")
            };
            assert_eq!(search["folder"]["id"], "test");
            assert_eq!(file["name"], "Spec");
            json!({"ref":file["id"].as_str().unwrap()})
        } else {
            args.clone()
        };
        let receipt = tools
            .run(
                &LocalModel,
                "local",
                TurnRequest {
                    operation: OperationId::new(&format!("op{i}")).unwrap(),
                    turn: Turn::Prompt {
                        text: format!("/tool {name} {args}"),
                        images: vec![],
                    },
                },
            )
            .unwrap();
        let OperationState::Terminal { result, .. } = session
            .automation_handle()
            .lookup(receipt.operation)
            .unwrap()
        else {
            panic!("missing receipt")
        };
        if revoke_on_last && retire.revoked() {
            assert_eq!(count.load(SeqCst), expected_requests);
            return results;
        }
        let result = serde_json::from_str::<Value>(&result).unwrap();
        let text = result["result"].as_str().unwrap();
        results.push(
            serde_json::from_str(text)
                .unwrap_or_else(|_| panic!("unexpected {name} fixture result {text}")),
        );
    }
    assert!(!revoke_on_last, "approval callback never revoked");
    retire.revoke();
    assert_eq!(count.load(SeqCst), expected_requests);
    results
}

#[test]
fn e14_inbox_filters_by_project_and_unread_state() {
    let result = exercise(
        Operation::Inbox,
        read::Tenant::default(),
        3,
        &[(
            "google_gmail_search",
            json!({"query":"is:unread subject:Cedar"}),
        )],
    );
    let threads = result[0]["threads"].as_array().unwrap();
    assert_eq!(threads.len(), 2);
    assert_eq!(threads[0]["ref"], "gmail:thread:m01");
    assert_eq!(threads[1]["ref"], "gmail:thread:m04");
    assert!(
        threads
            .iter()
            .all(|t| t["unread"] == true && t["subject"] == "Cedar")
    );
}

#[test]
fn revoking_during_draft_approval_prevents_the_post() {
    struct Audit(Arc<AtomicUsize>);
    impl Workspace for Audit {
        fn request(
            &self,
            s: &'static str,
            m: &'static str,
            p: &str,
            b: Option<&Value>,
        ) -> Result<Value> {
            draft::Mailbox {
                body: "Confirmed.",
                requests: &self.0,
            }
            .request(s, m, p, b)
        }
    }
    let requests = Arc::new(AtomicUsize::new(0));
    exercise_with_revocation(
        Operation::Draft {
            thread: "t2".into(),
        },
        Audit(requests.clone()),
        2,
        &[(
            "google_gmail_draft",
            json!({"replyTo":"gmail:thread:t2","body":"Confirmed."}),
        )],
        true,
    );
    assert_eq!(
        requests.load(SeqCst),
        1,
        "only the thread GET may reach transport"
    );
}

#[test]
fn e15_saves_one_reply_to_the_latest_sender() {
    const BODY: &str = "Confirmed for Wednesday at 14:00 UTC.";
    struct Mail(AtomicUsize);
    impl Workspace for Mail {
        fn request(
            &self,
            s: &'static str,
            m: &'static str,
            p: &str,
            b: Option<&Value>,
        ) -> Result<Value> {
            draft::Mailbox {
                body: BODY,
                requests: &self.0,
            }
            .request(s, m, p, b)
        }
    }
    let result = exercise(
        Operation::Draft {
            thread: "t2".into(),
        },
        Mail(AtomicUsize::new(0)),
        2,
        &[(
            "google_gmail_draft",
            json!({"replyTo":"gmail:thread:t2","body":BODY}),
        )],
    );
    assert_eq!(result[0]["ref"], "gmail:draft:d2");
    assert_eq!(result[0]["threadRef"], "gmail:thread:t2");
    assert_eq!(result[0]["to"], json!(["latest@example.invalid"]));
}

#[test]
fn e16_calendar_intersects_both_schedules_without_booking() {
    let result = exercise(
        Operation::Calendar,
        calendar::Calendar,
        2,
        &[(
            "google_calendar_suggestTime",
            json!({"from":day(0),"to":day(6),"with":["participant@example.invalid"],"duration":"30m","hours":"09:00-10:00"}),
        )],
    );
    let slots = result[0]["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 3);
    for (slot, (day, start, end)) in slots.iter().zip([
        (day(0), "09:30", "10:00"),
        (day(1), "09:00", "09:30"),
        (day(2), "09:30", "10:00"),
    ]) {
        assert_eq!(slot["start"], format!("{day}T{start}:00.000Z"));
        assert_eq!(slot["end"], format!("{day}T{end}:00.000Z"));
    }
}

#[test]
fn revoking_during_download_approval_prevents_media_access() {
    struct Audit(Arc<AtomicUsize>);
    impl Workspace for Audit {
        fn request(
            &self,
            s: &'static str,
            m: &'static str,
            p: &str,
            b: Option<&Value>,
        ) -> Result<Value> {
            read::Tenant::default().request(s, m, p, b)
        }
        fn drive_download(&self, path: &str, key: &str) -> Result<Vec<u8>> {
            self.0.fetch_add(1, SeqCst);
            read::Tenant::default().drive_download(path, key)
        }
    }
    let downloads = Arc::new(AtomicUsize::new(0));
    exercise_with_revocation(
        Operation::Drive,
        Audit(downloads.clone()),
        4,
        &[
            ("google_drive_search", json!({"in":"test","query":"Spec"})),
            ("google_drive_read", Value::Null),
        ],
        true,
    );
    assert_eq!(downloads.load(SeqCst), 0);
}

#[test]
fn e17_drive_reads_only_the_selected_version() {
    let result = exercise(
        Operation::Drive,
        read::Tenant::default(),
        5,
        &[
            ("google_drive_search", json!({"in":"test","query":"Spec"})),
            ("google_drive_read", Value::Null),
        ],
    );
    let files = result[0]["files"].as_array().unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0], result[1]["file"]);
    assert_eq!(files[0]["version"], "3");
    assert_eq!(
        result[1]["text"],
        "Export as JSON. Preserve order. Reject duplicate IDs."
    );
}

#[test]
fn rejected_fixture_requests_do_not_reach_the_transport() {
    struct Never;
    impl Workspace for Never {
        fn request(
            &self,
            _: &'static str,
            _: &'static str,
            _: &str,
            _: Option<&Value>,
        ) -> Result<Value> {
            panic!("unapproved service request");
        }
        fn drive_download(&self, _: &str, _: &str) -> Result<Vec<u8>> {
            panic!("unapproved download");
        }
    }
    let asked = AtomicUsize::new(0);
    let deny = |_: &str, _: &str, _: &str, _: Option<&Value>| {
        asked.fetch_add(1, SeqCst);
        false
    };
    let bound = |operation| Bound {
        session: Never,
        operation,
        approve: deny,
    };
    let drive = bound(Operation::Drive);
    let media = "/drive/v3/files/fixture?alt=media";
    assert_eq!(
        drive.drive_download(media, "unexpected"),
        Err(Error::Denied)
    );
    assert_eq!(
        drive.request("gmail", "GET", "/gmail/v1/users/me/threads", None),
        Err(Error::Denied)
    );
    assert_eq!(asked.load(SeqCst), 0);
    assert_eq!(drive.drive_download(media, ""), Err(Error::Denied));
    assert_eq!(
        bound(Operation::Inbox).request("gmail", "GET", "/gmail/v1/users/me/threads?q=other", None),
        Err(Error::Denied)
    );
    assert_eq!(
        bound(Operation::Calendar).request(
            "calendar",
            "POST",
            "/calendar/v3/freeBusy",
            Some(&json!({}))
        ),
        Err(Error::Denied)
    );
    assert_eq!(
        bound(Operation::Draft {
            thread: "t2".into()
        })
        .request(
            "gmail",
            "POST",
            "/gmail/v1/users/me/drafts",
            Some(&json!({}))
        ),
        Err(Error::Denied)
    );
    assert_eq!(asked.load(SeqCst), 4);
}

#[test]
fn e16_desktop_uses_calendar_zone_for_one_hour_opening() {
    struct Yangon;
    impl Workspace for Yangon {
        fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>) -> Result<Value> {
            assert_eq!(service, "calendar");
            match (method, path, body) {
                ("GET", "/calendar/v3/users/me/calendarList/primary", None) => {
                    Ok(json!({"id":"primary","timeZone":"Asia/Yangon"}))
                }
                ("POST", "/calendar/v3/freeBusy", Some(query)) => {
                    assert_eq!(query["timeZone"], "Asia/Yangon");
                    assert_eq!(query["timeMin"], format!("{}T17:30:00.000Z", day(-1)));
                    assert_eq!(query["timeMax"], format!("{}T17:30:00.000Z", day(0)));
                    Ok(json!({"calendars":{"primary":{"busy":[]},"participant@example.invalid":{"busy":[]}}}))
                }
                _ => Err(Error::Denied),
            }
        }
    }
    let result = exercise(Operation::Calendar, Yangon, 2, &[(
        "google_calendar_suggestTime",
        json!({"from":day(0),"to":day(0),"with":["participant@example.invalid"],"duration":"1h","hours":"09:00-10:00"}),
    )]);
    assert_eq!(result[0]["durationMinutes"], 60);
    assert_eq!(result[0]["slots"], json!([{"start":format!("{}T02:30:00.000Z", day(0)),"end":format!("{}T03:30:00.000Z", day(0))}]));
}
