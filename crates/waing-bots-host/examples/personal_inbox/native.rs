//! Live model calls through the account selected at desktop consent.
#[path = "../../../../scripts/rust-live/workspace_model.rs"]
mod model;

use waing_bots_host::workspace_consent::ApprovedWorkspace;
use serde_json::{Value, json};
use std::sync::{Arc, OnceLock};
use waing_connectors::google::{self, Workspace};
use waing_host::{
    Config, OperationId, OperationState, Sdk, SessionId, SessionKey, SessionSpec, Turn,
    TurnRequest, runtime::LocalModel, tools::Scope,
};

const INVALID: &str = "Workspace result outside the approved fixture";

pub(super) trait Scenario {
    fn actions(&self) -> &'static [&'static str];
    fn prompt(&self) -> String;
    fn approve(&self, action: &str, args: &Value) -> Result<(), &'static str>;
    fn translate(&self, action: &str, args: &Value) -> Value;
    fn project(&mut self, action: &str, result: &Value) -> Result<Value, &'static str>;
    fn expected(&self) -> Option<Value>;
    fn rejected(&self) -> Option<Value> {
        None
    }
}

pub(super) fn execute(
    workspace: impl Workspace + Send + 'static,
    account: &str,
    key: &str,
    mut scenario: impl Scenario,
) -> Result<(), &'static str> {
    let sdk = Sdk::local(Config {
        version: (1, 0),
        principal: "personal-fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .map_err(|_| INVALID)?;
    let session = sdk
        .local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new("workspace").map_err(|_| INVALID)?,
            generation: 1,
        }))
        .map_err(|_| INVALID)?;
    let root = tempfile::tempdir().map_err(|_| INVALID)?;
    let (tools, retire) = session
        .with_google_tools(root.path(), vec![], account, workspace, scenario.actions())
        .map_err(|_| INVALID)?;
    let tools = tools.with_approval(|_| Some(Scope::Once));
    let answer = model::run(
        key,
        scenario.actions(),
        &scenario.prompt(),
        |action, args| {
            scenario.approve(action, args)?;
            let args = scenario.translate(action, args);
            let name = action.replace('.', "_");
            let receipt = tools
                .run(
                    &LocalModel,
                    "local",
                    TurnRequest {
                        operation: OperationId::new(&name).map_err(|_| INVALID)?,
                        turn: Turn::Prompt {
                            text: format!("/tool {name} {args}"),
                            images: vec![],
                        },
                    },
                )
                .map_err(|_| "Workspace tool failed")?;
            let OperationState::Terminal { result, .. } = session
                .automation_handle()
                .lookup(receipt.operation)
                .map_err(|_| INVALID)?
            else {
                return Err(INVALID.into());
            };
            let envelope: Value = serde_json::from_str(&result).map_err(|_| INVALID)?;
            let text = envelope["result"].as_str().ok_or(INVALID)?;
            let value = match serde_json::from_str(text) {
                Ok(value) => value,
                Err(_) => {
                    return scenario
                        .rejected()
                        .ok_or_else(|| "Workspace returned no usable data".into());
                }
            };
            scenario.project(action, &value).map_err(String::from)
        },
    );
    retire.revoke();
    let answer = answer.map_err(|_| "Native model or tool check failed")?;
    let actual: Value = serde_json::from_str(&answer).map_err(|_| INVALID)?;
    if scenario.expected().as_ref() != Some(&actual) {
        return Err("Model answer differs from the approved result");
    }
    Ok(())
}

#[derive(Clone)]
pub(super) struct Drive {
    pin: Pin,
    pub fixture: super::drive::Fixture,
    folder: String,
    file: String,
    match_info: Option<Value>,
    done: bool,
}

impl Drive {
    pub fn new(folder: &str, file: &str) -> Result<Self, &'static str> {
        Ok(Self {
            pin: Pin {
                folder: folder.into(),
                file: file.into(),
                version: Arc::new(OnceLock::new()),
            },
            fixture: super::drive::Fixture::new(folder, file)?,
            folder: folder.into(),
            file: file.into(),
            match_info: None,
            done: false,
        })
    }

    pub fn run(
        self,
        workspace: ApprovedWorkspace,
        account: &str,
        key: &str,
    ) -> Result<(), &'static str> {
        let guarded = PinnedDrive {
            workspace,
            pin: self.pin.clone(),
        };
        execute(guarded, account, key, self)
    }
}

#[derive(Clone)]
struct Pin {
    folder: String,
    file: String,
    version: Arc<OnceLock<Value>>,
}

impl Pin {
    fn matches(&self, data: &Value) -> bool {
        data["id"] == self.file
            && data["name"] == "Spec"
            && data["mimeType"] == "text/plain"
            && data["parents"] == json!([self.folder])
            && self.version.get() == Some(&data["version"])
    }
}

struct PinnedDrive {
    workspace: ApprovedWorkspace,
    pin: Pin,
}

impl Workspace for PinnedDrive {
    fn permits_action(&self, account: &str, action: &str) -> bool {
        self.workspace.permits_action(account, action)
    }

    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        self.request_checked(service, method, path, body, &|| true)
    }

    fn request_checked(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        live: &dyn Fn() -> bool,
    ) -> google::Result<Value> {
        let value = self
            .workspace
            .request_checked(service, method, path, body, live)?;
        if path.starts_with(&format!("/drive/v3/files/{}?", self.pin.file))
            && !self.pin.matches(&value)
        {
            return Err(google::Error::Unavailable);
        }
        Ok(value)
    }

    fn drive_download_checked(
        &self,
        path: &str,
        key: &str,
        live: &dyn Fn() -> bool,
    ) -> google::Result<Vec<u8>> {
        if self.pin.version.get().is_none() {
            return Err(google::Error::Denied);
        }
        self.workspace.drive_download_checked(path, key, live)
    }
}

impl Scenario for Drive {
    fn actions(&self) -> &'static [&'static str] {
        &["google.drive.search", "google.drive.read"]
    }

    fn prompt(&self) -> String {
        include_str!("../../../../scripts/rust-live/prompts/E17-drive.txt").into()
    }

    fn approve(&self, action: &str, args: &Value) -> Result<(), &'static str> {
        let allowed = match action {
            "google.drive.search" => {
                self.match_info.is_none() && *args == json!({"in":"test","query":"Spec"})
            }
            "google.drive.read" => {
                self.match_info.is_some()
                    && !self.done
                    && *args == json!({"ref":"spec_000000000000007"})
            }
            _ => false,
        };
        allowed.then_some(()).ok_or(INVALID)
    }

    fn translate(&self, action: &str, _: &Value) -> Value {
        if action == "google.drive.search" {
            json!({"in":self.folder,"query":"Spec"})
        } else {
            json!({"ref":self.file})
        }
    }

    fn project(&mut self, action: &str, value: &Value) -> Result<Value, &'static str> {
        if action == "google.drive.search" {
            let [file] = value["files"].as_array().ok_or(INVALID)?.as_slice() else {
                return Err(INVALID);
            };
            if value["folder"] != json!({"id":self.folder,"name":"test"})
                || value.get("nextPageToken").is_some()
                || value["incompleteSearch"] == true
                || file["id"] != self.file
                || file["name"] != "Spec"
                || file["mimeType"] != "text/plain"
                || file["version"]
                    .as_str()
                    .and_then(|s| s.parse::<u64>().ok())
                    .is_none()
            {
                return Err(INVALID);
            }
            self.pin
                .version
                .set(file["version"].clone())
                .map_err(|_| INVALID)?;
            let info = json!({"id":"spec_000000000000007","name":"Spec","version":file["version"]});
            self.match_info = Some(info.clone());
            return Ok(json!({"files":[info]}));
        }
        let info = self.match_info.as_ref().ok_or(INVALID)?;
        let file = &value["file"];
        if action != "google.drive.read"
            || self.done
            || file["id"] != self.file
            || file["version"] != info["version"]
            || file["name"] != "Spec"
            || file["mimeType"] != "text/plain"
            || value.get("nextOffset").is_some()
            || value["text"].as_str().map(str::trim_end) != Some(super::drive::TEXT)
        {
            return Err(INVALID);
        }
        self.done = true;
        Ok(json!({"file":info,"text":super::drive::TEXT}))
    }

    fn expected(&self) -> Option<Value> {
        let info = self.match_info.as_ref()?;
        self.done.then(|| {
            json!({"id":info["id"],"version":info["version"],"requirements":[
                "Export as JSON.","Preserve order.","Reject duplicate IDs."
            ]})
        })
    }
}

#[derive(Clone)]
pub(super) struct Inbox {
    marker: String,
    ids: [String; 2],
    expected: Option<Value>,
}

impl Inbox {
    pub fn new(marker: &str, first: &str, second: &str) -> Result<Self, &'static str> {
        if marker.len() != 25
            || !marker.starts_with("Cedar")
            || !marker[5..].bytes().all(|b| b.is_ascii_hexdigit())
            || first == second
            || [first, second].iter().any(|id| {
                id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(INVALID);
        }
        Ok(Self {
            marker: marker.into(),
            ids: [first.into(), second.into()],
            expected: None,
        })
    }

    pub fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        const ROOT: &str = "/gmail/v1/users/me/threads";
        service == "gmail" && method == "GET" && body.is_none()
            && (path == format!("{ROOT}?q=is%3Aunread+in%3Ainbox+subject%3A{}&maxResults=20", self.marker)
                || self.ids.iter().any(|id| path == format!("{ROOT}/{id}?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Date")))
    }
}

impl Scenario for Inbox {
    fn actions(&self) -> &'static [&'static str] {
        &["google.gmail.search"]
    }
    fn prompt(&self) -> String {
        include_str!("../../../../scripts/rust-live/prompts/E14-inbox.txt").into()
    }
    fn approve(&self, action: &str, args: &Value) -> Result<(), &'static str> {
        (action == self.actions()[0]
            && self.expected.is_none()
            && *args == json!({"query":"is:unread subject:Cedar"}))
        .then_some(())
        .ok_or(INVALID)
    }
    fn translate(&self, _: &str, _: &Value) -> Value {
        json!({"query":format!("is:unread in:inbox subject:{}", self.marker)})
    }
    fn project(&mut self, action: &str, value: &Value) -> Result<Value, &'static str> {
        let threads = value["threads"].as_array().ok_or(INVALID)?;
        if action != self.actions()[0] || threads.len() != 2 || value.get("nextPageToken").is_some()
        {
            return Err(INVALID);
        }
        let mut seen = [false; 2];
        let mut projected = Vec::new();
        let mut expected = Vec::new();
        for row in threads {
            let index = self
                .ids
                .iter()
                .position(|id| row["ref"] == format!("gmail:thread:{id}"))
                .ok_or(INVALID)?;
            let (subject, id, action) = [
                ("schedule", "m01", "publish April schedule"),
                ("quantity", "m04", "confirm quantities"),
            ][index];
            if seen[index]
                || row["unread"] != true
                || row["messages"] != 1
                || row["subject"] != format!("Waing test {subject} {}", self.marker)
                || row["snippet"] != action
            {
                return Err(INVALID);
            }
            seen[index] = true;
            projected.push(json!({"ref":format!("gmail:thread:{id}"),"subject":"Cedar","unread":true,"snippet":action}));
            expected.push(json!({"id":id,"action":action}));
        }
        self.expected = Some(Value::Array(expected));
        Ok(json!({"threads":projected}))
    }
    fn expected(&self) -> Option<Value> {
        self.expected.clone()
    }
}

#[derive(Clone)]
pub(super) struct Calendar {
    other: String,
    expected: Option<Value>,
}

impl Calendar {
    pub fn new(other: &str) -> Result<Self, &'static str> {
        super::calendar::Fixture::new(other)?;
        Ok(Self {
            other: other.into(),
            expected: None,
        })
    }

    pub fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        use super::week::day;
        let query = json!({
            "timeMin":format!("{}T17:30:00.000Z", day(-1)),
            "timeMax":format!("{}T17:30:00.000Z", day(6)),
            "timeZone":"Asia/Yangon","items":[{"id":"primary"},{"id":self.other}]
        });
        service == "calendar"
            && match (method, path) {
                ("GET", "/calendar/v3/users/me/calendarList/primary") => body.is_none(),
                ("POST", "/calendar/v3/freeBusy") => body == Some(&query),
                _ => false,
            }
    }
}

impl Scenario for Calendar {
    fn actions(&self) -> &'static [&'static str] {
        &["google.calendar.suggestTime"]
    }
    fn prompt(&self) -> String {
        include_str!("../../../../scripts/rust-live/prompts/E16-calendar.txt")
            .replace("{from}", &super::week::day(0))
            .replace("{to}", &super::week::day(6))
    }
    fn approve(&self, action: &str, args: &Value) -> Result<(), &'static str> {
        let expected = json!({"from":super::week::day(0),"to":super::week::day(6),
            "with":["participant@example.invalid"],"duration":"30m","hours":"09:00-10:00"});
        (action == self.actions()[0] && self.expected.is_none() && *args == expected)
            .then_some(())
            .ok_or(INVALID)
    }
    fn translate(&self, _: &str, args: &Value) -> Value {
        let mut local = args.clone();
        local["hours"] = json!("15:30-16:30");
        local["with"] = json!([self.other]);
        local
    }
    fn project(&mut self, action: &str, value: &Value) -> Result<Value, &'static str> {
        if action != self.actions()[0]
            || value["unknown"] != json!([])
            || value["timeZone"] != "Asia/Yangon"
        {
            return Err(INVALID);
        }
        let mut selected = Vec::new();
        let mut previous = String::new();
        for slot in value["slots"].as_array().ok_or(INVALID)? {
            let start = slot["start"].as_str().ok_or(INVALID)?;
            let end = slot["end"].as_str().ok_or(INVALID)?;
            let date = start.get(..10).ok_or(INVALID)?;
            if !((0..5).any(|d| super::week::day(d) == date)) || previous.as_str() >= date {
                return Err(INVALID);
            }
            let (from, to) = match (start.get(10..), end.strip_prefix(date)) {
                (Some("T09:00:00.000Z"), Some("T09:30:00.000Z")) => ("09:00", "09:30"),
                (Some("T09:30:00.000Z"), Some("T10:00:00.000Z")) => ("09:30", "10:00"),
                _ => return Err(INVALID),
            };
            previous = date.to_owned();
            selected.push(json!({"date":date,"start":from,"end":to}));
        }
        if selected.len() < 3 {
            return Err(INVALID);
        }
        self.expected = Some(Value::Array(selected[..3].to_vec()));
        Ok(json!({"slots":&selected[..3]}))
    }
    fn expected(&self) -> Option<Value> {
        self.expected.clone()
    }
}

fn existing_draft(data: &Value, thread: &str, draft: &str) -> bool {
    let Some([sent, reply, saved]) = data["messages"].as_array().map(Vec::as_slice) else {
        return false;
    };
    data["id"] == thread
        && sent["id"] == thread
        && saved["id"] == draft
        && reply["id"] != sent["id"]
        && reply["id"] != saved["id"]
        && [sent, reply, saved].iter().all(|m| m["threadId"] == thread)
        && sent["labelIds"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("SENT")))
        && reply["labelIds"]
            .as_array()
            .is_some_and(|a| a.contains(&json!("INBOX")))
        && saved["labelIds"] == json!(["DRAFT"])
}

#[derive(Clone)]
pub(super) struct DraftReplay {
    thread: String,
    draft: String,
    observed: Arc<OnceLock<()>>,
}

impl DraftReplay {
    pub fn new(thread: &str, draft: &str) -> Result<Self, &'static str> {
        if thread == draft
            || [thread, draft].iter().any(|id| {
                id.is_empty() || id.len() > 64 || !id.bytes().all(|b| b.is_ascii_hexdigit())
            })
        {
            return Err(INVALID);
        }
        Ok(Self {
            thread: thread.into(),
            draft: draft.into(),
            observed: Arc::new(OnceLock::new()),
        })
    }

    pub fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        service == "gmail"
            && method == "GET"
            && body.is_none()
            && path == format!("/gmail/v1/users/me/threads/{}?format=full", self.thread)
    }

    pub fn run(
        self,
        workspace: ApprovedWorkspace,
        account: &str,
        key: &str,
    ) -> Result<(), &'static str> {
        let guard = ExistingDraft {
            workspace,
            fixture: self.clone(),
        };
        execute(guard, account, key, self)
    }
}

struct ExistingDraft {
    workspace: ApprovedWorkspace,
    fixture: DraftReplay,
}

impl Workspace for ExistingDraft {
    fn permits_action(&self, account: &str, action: &str) -> bool {
        self.workspace.permits_action(account, action)
    }
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        self.request_checked(service, method, path, body, &|| true)
    }
    fn request_checked(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
        live: &dyn Fn() -> bool,
    ) -> google::Result<Value> {
        if !self.fixture.permits(service, method, path, body) {
            return Err(google::Error::Denied);
        }
        let data = self
            .workspace
            .request_checked(service, method, path, body, live)?;
        if existing_draft(&data, &self.fixture.thread, &self.fixture.draft) {
            self.fixture
                .observed
                .set(())
                .map_err(|_| google::Error::Denied)?;
        }
        Err(google::Error::Denied)
    }
}

impl Scenario for DraftReplay {
    fn actions(&self) -> &'static [&'static str] {
        &["google.gmail.draft"]
    }
    fn prompt(&self) -> String {
        "The peer confirmed that the test worked. Call google_gmail_draft exactly once with replyTo gmail:thread:t2 and body 'Thank you for confirming that the Waing Gmail test worked.' If a draft already exists, stop and report only JSON with status already_drafted and sent false.".into()
    }
    fn approve(&self, action: &str, args: &Value) -> Result<(), &'static str> {
        let exact = json!({"replyTo":"gmail:thread:t2","body":"Thank you for confirming that the Waing Gmail test worked."});
        (action == self.actions()[0] && *args == exact)
            .then_some(())
            .ok_or(INVALID)
    }
    fn translate(&self, _: &str, args: &Value) -> Value {
        let mut local = args.clone();
        local["replyTo"] = json!(format!("gmail:thread:{}", self.thread));
        local
    }
    fn project(&mut self, _: &str, _: &Value) -> Result<Value, &'static str> {
        Err(INVALID)
    }
    fn rejected(&self) -> Option<Value> {
        self.observed
            .get()
            .map(|_| json!({"status":"already_drafted","sent":false}))
    }
    fn expected(&self) -> Option<Value> {
        self.rejected()
    }
}

pub(super) struct NewDraft {
    thread: String,
    peer: String,
    saved: bool,
}

impl NewDraft {
    pub fn new(thread: &str, peer: &str) -> Self {
        Self { thread: thread.into(), peer: peer.into(), saved: false }
    }
}

impl Scenario for NewDraft {
    fn actions(&self) -> &'static [&'static str] { &["google.gmail.draft"] }
    fn prompt(&self) -> String {
        format!("The earlier test thread is t1. The latest test reply is in t2. Call google_gmail_draft exactly once with only replyTo set to gmail:thread:t2 and body set to the exact sentence: {} Wait for the tool result. Return only JSON with draft set to the suffix of the returned reference and sent set to false. Never send.", super::draft::BODY)
    }
    fn approve(&self, action: &str, args: &Value) -> Result<(), &'static str> {
        let approved = json!({"replyTo":"gmail:thread:t2","body":super::draft::BODY});
        (action == self.actions()[0] && !self.saved && *args == approved).then_some(()).ok_or(INVALID)
    }
    fn translate(&self, _: &str, args: &Value) -> Value {
        let mut local = args.clone();
        local["replyTo"] = json!(format!("gmail:thread:{}",self.thread));
        local
    }
    fn project(&mut self, action: &str, result: &Value) -> Result<Value, &'static str> {
        if self.saved || action != self.actions()[0] {
            return Err(INVALID);
        }
        super::draft::verify_receipt(&self.thread, &self.peer, result)?;
        self.saved = true;
        Ok(json!({"ref":"gmail:draft:d2"}))
    }
    fn expected(&self) -> Option<Value> {
        self.saved.then(|| json!({"draft":"d2","sent":false}))
    }
}

#[test]
fn model_draft_is_bound_to_one_peer_and_one_result() {
    let mut state = NewDraft::new("ab", "peer@example.invalid");
    let args = json!({"replyTo":"gmail:thread:t2","body":super::draft::BODY});
    assert!(state.approve("google.gmail.draft", &args).is_ok());
    assert!(state.approve("google.gmail.draft", &json!({"replyTo":"gmail:thread:t1","body":super::draft::BODY})).is_err());
    assert!(state.approve("google.gmail.draft", &json!({"replyTo":"gmail:thread:t2","body":super::draft::BODY,"cc":["other@example.invalid"]})).is_err());
    assert_eq!(state.translate("google.gmail.draft", &args)["replyTo"], "gmail:thread:ab");
    let mut receipt = json!({"kind":"reply","ref":"gmail:draft:private","messageRef":"gmail:msg:ef","threadRef":"gmail:thread:ab",
        "to":["peer@example.invalid"],"cc":[],"bcc":[],"updated":false,"attachments":[]});
    receipt["to"] = json!(["other@example.invalid"]);
    assert!(state.project("google.gmail.draft", &receipt).is_err());
    receipt["to"] = json!(["peer@example.invalid"]);
    assert_eq!(state.project("google.gmail.draft", &receipt).unwrap(), json!({"ref":"gmail:draft:d2"}));
    assert_eq!(state.expected().unwrap(), json!({"draft":"d2","sent":false}));
    assert!(state.approve("google.gmail.draft", &args).is_err());
}

#[test]
fn existing_draft_blocks_a_second_write_on_the_selected_thread() {
    let thread = json!({"id":"ab","messages":[
        {"id":"ab","threadId":"ab","labelIds":["SENT"]},
        {"id":"cd","threadId":"ab","labelIds":["INBOX"]},
        {"id":"ef","threadId":"ab","labelIds":["DRAFT"]}
    ]});
    assert!(existing_draft(&thread, "ab", "ef"));
    assert!(!existing_draft(&thread, "ab", "cd"));
    assert!(!existing_draft(&thread, "other", "ef"));
    let mut extra = thread.clone();
    extra["messages"]
        .as_array_mut()
        .unwrap()
        .push(thread["messages"][2].clone());
    assert!(!existing_draft(&extra, "ab", "ef"));
}

#[test]
fn inbox_rejects_unexpected_threads_and_preserves_search_order() {
    let mut inbox = Inbox::new("Cedar01234567890123456789", "ab", "cd").unwrap();
    let mut result = json!({"threads":[
        {"ref":"gmail:thread:cd","subject":"Waing test quantity Cedar01234567890123456789","unread":true,"messages":1,"snippet":"confirm quantities"},
        {"ref":"gmail:thread:ab","subject":"Waing test schedule Cedar01234567890123456789","unread":true,"messages":1,"snippet":"publish April schedule"}
    ]});
    result["threads"][1]["unread"] = json!(false);
    assert!(inbox.project("google.gmail.search", &result).is_err());
    result["threads"][1]["unread"] = json!(true);
    let projected = inbox.project("google.gmail.search", &result).unwrap();
    assert_eq!(projected["threads"][0]["ref"], "gmail:thread:m04");
    assert_eq!(inbox.expected().unwrap()[1]["id"], "m01");
}

#[test]
fn calendar_requires_three_distinct_days_and_no_unknown_attendees() {
    let mut calendar = Calendar::new("sample@group.calendar.google.com").unwrap();
    let mut result = json!({"timeZone":"Asia/Yangon","unknown":[],"slots":[]});
    for d in 0..3 {
        let day = super::week::day(d);
        result["slots"].as_array_mut().unwrap().push(json!({
            "start": format!("{day}T09:00:00.000Z"),"end":format!("{day}T09:30:00.000Z")
        }));
    }
    result["unknown"] = json!([{}]);
    assert!(
        calendar
            .project("google.calendar.suggestTime", &result)
            .is_err()
    );
    result["unknown"] = json!([]);
    calendar
        .project("google.calendar.suggestTime", &result)
        .unwrap();
    assert_eq!(calendar.expected().unwrap()[0]["start"], "09:00");
}

#[test]
fn drive_requires_the_exact_search_result_before_reading() {
    let folder = "folder_00000000000000";
    let file = "private_file_00000000000";
    let mut state = Drive::new(folder, file).unwrap();
    let read = json!({"ref":"spec_000000000000007"});
    assert!(state.approve("google.drive.read", &read).is_err());
    assert!(
        state
            .approve("google.drive.search", &json!({"in":folder,"query":"Spec"}))
            .is_err()
    );
    let search = json!({"in":"test","query":"Spec"});
    state.approve("google.drive.search", &search).unwrap();
    let result = json!({"folder":{"id":folder,"name":"test"},"files":[
        {"id":file,"version":"47","name":"Spec","mimeType":"text/plain"}]});
    let mut ambiguous = result.clone();
    ambiguous["incompleteSearch"] = json!(true);
    assert!(state.project("google.drive.search", &ambiguous).is_err());
    let projected = state.project("google.drive.search", &result).unwrap();
    assert!(!projected.to_string().contains(file));
    assert_eq!(
        state.translate("google.drive.search", &search)["in"],
        folder
    );
    assert_eq!(state.translate("google.drive.read", &read)["ref"], file);
    let mut metadata = result["files"][0].clone();
    metadata["parents"] = json!([folder]);
    assert!(state.pin.matches(&metadata));
    metadata["parents"] = json!(["other"]);
    assert!(!state.pin.matches(&metadata));
    metadata["parents"] = json!([folder]);
    metadata["version"] = json!("48");
    assert!(!state.pin.matches(&metadata));
    assert!(
        state
            .approve("google.drive.read", &json!({"ref":"another"}))
            .is_err()
    );
    state.approve("google.drive.read", &read).unwrap();
    let mut data = json!({"file":result["files"][0],"text":"Export as JSON. Preserve order. Reject duplicate IDs."});
    data["file"]["version"] = json!("48");
    assert!(state.project("google.drive.read", &data).is_err());
    data["file"]["version"] = json!("47");
    state.project("google.drive.read", &data).unwrap();
    assert!(state.approve("google.drive.read", &read).is_err());
}
