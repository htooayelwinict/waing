//! E15. One draft on one synthetic exchange. Nothing here can send mail.
use serde_json::{Value, json};
use std::path::PathBuf;
use std::sync::OnceLock;
use waing_connectors::google::{self, Error, Workspace};

const DRAFTS: &str = "/gmail/v1/users/me/drafts";
pub(super) const BODY: &str = "Thank you for your reply. I confirm Wednesday at 14:00 UTC.";
const THANKS: &str = "Thank you for confirming that the Waing Gmail test worked.";
const INVALID: &str = "Peer fixture unavailable, changed or already attempted. Inspect Drafts before any further action.";

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    const ME: &str = "owner@gmail.com";
    const PEER: &str = "peer@example.invalid";
    const SUBJECT: &str = "Waing test peer Reply0123456789abcdef0123";
    struct Api {
        thread: Value,
        posts: AtomicUsize,
        timeout: bool,
    }
    impl Workspace for Api {
        fn request(
            &self,
            service: &'static str,
            method: &'static str,
            path: &str,
            body: Option<&Value>,
        ) -> google::Result<Value> {
            assert_eq!(service, "gmail");
            match (method, path, body) {
                ("GET", "/gmail/v1/users/me/threads/ab?format=full", None) => {
                    Ok(self.thread.clone())
                }
                ("POST", DRAFTS, Some(_)) => {
                    assert_eq!(self.posts.fetch_add(1, Ordering::SeqCst), 0);
                    if self.timeout {
                        return Err(Error::Unavailable);
                    }
                    Ok(json!({"id":"draft1","message":{"id":"ef","threadId":"ab"}}))
                }
                _ => panic!("unexpected operation"),
            }
        }
    }
    fn thread() -> Value {
        let message = |id: &str, label: &str, from: &str, to: &str, subject: &str| {
            json!({
                "id":id,"threadId":"ab","labelIds":[label],
                "payload":{"mimeType":"text/plain","body":{"data":"V2VkbmVzZGF5IGF0IDE0OjAwIFVUQyB3b3JrcyBmb3IgdGhlIHRlc3Qu"},
                    "headers":[{"name":"From","value":from},{"name":"To","value":to},
                    {"name":"Subject","value":subject},{"name":"Date","value":"Tuesday"},
                    {"name":"Message-ID","value":format!("<{id}@example.invalid>")}]}
            })
        };
        json!({"id":"ab","messages":[message("ab","SENT",ME,PEER,SUBJECT),
            message("cd","INBOX","Test Peer <peer@example.invalid>",ME,&format!("Re: {SUBJECT}"))]})
    }

    #[test]
    #[cfg(feature = "google-code")]
    fn model_guard_checks_reply_digest_before_claim_and_rejects_second_attempt() {
        use sha2::{Digest, Sha256};
        let mut data = thread();
        data["messages"][1]["payload"]["headers"].as_array_mut().unwrap().push(
            json!({"name":"In-Reply-To","value":"<ab@example.invalid>"}));
        let dir = tempfile::tempdir().unwrap();
        let fixture = Fixture::at("ab", PEER, SUBJECT, dir.path().to_owned()).unwrap();
        let correct = format!("{:x}", Sha256::digest(b"Wednesday at 14:00 UTC works for the test."));
        let args = json!({"replyTo":"gmail:thread:ab","body":BODY});
        for (digest, allowed) in [("0".repeat(64), false), (correct.clone(), true)] {
            let selected = fixture.clone().for_model(&digest).unwrap();
            let guarded = selected.guarded(Api {
                thread: data.clone(), posts: AtomicUsize::new(0), timeout: false,
            }, ME);
            let receipt = google::run(&guarded, ME, "google.gmail.draft", &args);
            assert_eq!(receipt.is_ok(), allowed);
            assert_eq!(selected.claim.exists(), allowed);
            if let Ok(receipt) = receipt {
                verify_receipt("ab", PEER, &receipt).unwrap();
            }
        }
        assert!(fixture.for_model(&correct).is_err());
    }

    #[test]
    fn draft_requires_exact_exchange_and_one_dispatch_even_after_timeout() {
        for case in [
            "missing",
            "wrong-body",
            "confirmed",
            "changed-attribution",
            "wrong-parent",
            "redirect",
            "unrelated",
            "draft",
            "wrong-recipient",
            "timeout",
            "ok",
        ] {
            let mut data = thread();
            data["messages"][1]["payload"]["headers"].as_array_mut().unwrap().push(json!({"name":"In-Reply-To","value": if case=="wrong-parent" {"<other@example.invalid>"}else{"<ab@example.invalid>"}}));
            match case {
                "confirmed" | "changed-attribution" => {
                    data["messages"][0]["payload"]["headers"][0]["value"] = json!("Fixture Owner <owner@gmail.com>");
                    let payload = &mut data["messages"][1]["payload"];
                    payload["mimeType"] = json!("multipart/alternative");
                    payload["body"] = json!({});
                    payload["parts"] = json!([
                        {"mimeType":"text/plain","body":{"data":"WWVzLCBpdCBpcyB3b3JraW5nLg0KDQpPbiBTYXQsIERlYyAyNiwgMjAyNiwgNjo1NuKAr1BNIEZpeHR1cmUgT3duZXIgPG93bmVyQGdtYWlsLmNvbT4NCndyb3RlOg0KDQo-IFRoaXMgaXMgYSBUcmF2aXMyMzQgR21haWwgaW50ZWdyYXRpb24gdGVzdC4gUGxlYXNlIHJlcGx5IHRvIHRoaXMNCj4gdGhyZWFkIHdpdGgg4oCcV2VkbmVzZGF5IGF0IDE0OjAwIFVUQyB3b3JrcyBmb3IgdGhlIHRlc3Qu4oCdIFRoaXMgaXMgYQ0KPiB0ZXN0IG9ubHkgYW5kIG5vIG1lZXRpbmcgd2lsbCBiZSBzY2hlZHVsZWQuDQo-DQo"}},
                        {"mimeType":"text/html","body":{"data":"PGI-dGVzdDwvYj4"}}
                    ]);
                    if case == "changed-attribution" {
                        payload["parts"][0]["body"]["data"] = json!("WWVzLCBpdCBpcyB3b3JraW5nLg0KDQpPbiBleHRyYSB0ZXh0IFNhdCwgRGVjIDI2LCAyMDI2LCA2OjU24oCvUE0gRml4dHVyZSBPd25lciA8b3duZXJAZ21haWwuY29tPg0Kd3JvdGU6DQoNCj4gVGhpcyBpcyBhIFRyYXZpczIzNCBHbWFpbCBpbnRlZ3JhdGlvbiB0ZXN0LiBQbGVhc2UgcmVwbHkgdG8gdGhpcw0KPiB0aHJlYWQgd2l0aCDigJxXZWRuZXNkYXkgYXQgMTQ6MDAgVVRDIHdvcmtzIGZvciB0aGUgdGVzdC7igJ0gVGhpcyBpcyBhDQo-IHRlc3Qgb25seSBhbmQgbm8gbWVldGluZyB3aWxsIGJlIHNjaGVkdWxlZC4NCj4NCg");
                    }
                }
                "wrong-body" => {
                    data["messages"][1]["payload"]["body"]["data"] = json!("Q29uZmlybT8")
                }
                "missing" => {
                    data["messages"].as_array_mut().unwrap().pop();
                }
                "redirect" => data["messages"][1]["payload"]["headers"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"name":"Reply-To","value":"other@example.invalid"})),
                "unrelated" => {
                    data["messages"][1]["payload"]["headers"][2]["value"] = json!("Alternate")
                }
                "draft" => data["messages"][1]["labelIds"] = json!(["DRAFT", "INBOX"]),
                "wrong-recipient" => {
                    data["messages"][0]["payload"]["headers"][1]["value"] =
                        json!("other@example.invalid")
                }
                _ => {}
            }
            let api = Api {
                thread: data,
                posts: AtomicUsize::new(0),
                timeout: case == "timeout",
            };
            let dir = tempfile::tempdir().unwrap();
            let mut f = Fixture::at("ab", PEER, SUBJECT, dir.path().to_owned()).unwrap();
            if matches!(case, "confirmed" | "changed-attribution") {
                f = f.confirmation();
            }
            assert!(!f.permits(
                "gmail",
                "POST",
                "/gmail/v1/users/me/drafts/send",
                Some(&json!({}))
            ));
            assert_eq!(f.check(&api, ME).is_ok(), matches!(case,"ok"|"confirmed"), "{case}");
            let restarted = f.clone();
            assert!(restarted.check(&api, ME).is_err());
            assert_eq!(
                api.posts.load(Ordering::SeqCst),
                usize::from(matches!(case, "timeout" | "ok" | "confirmed"))
            );
        }
    }
}

#[derive(Clone)]
pub struct Fixture {
    body: &'static str,
    thread: String,
    peer: String,
    subject: String,
    claim: PathBuf,
    approved_reply: Option<[u8; 32]>,
}

impl Fixture {
    pub fn new(
        thread: &str,
        peer: &str,
        subject: &str,
        client: PathBuf,
    ) -> Result<Self, &'static str> {
        // Run from the repository root. A different client cannot move the claim.
        let root = std::fs::canonicalize(".env.private/google-workspace").map_err(|_| INVALID)?;
        if std::fs::canonicalize(client).map_err(|_| INVALID)? != root.join("client.json") {
            return Err(INVALID);
        }
        Self::at(thread, peer, subject, root)
    }
    fn at(thread: &str, peer: &str, subject: &str, root: PathBuf) -> Result<Self, &'static str> {
        let tag = subject
            .strip_prefix("Waing test peer Reply")
            .ok_or(INVALID)?;
        if !(1..=64).contains(&thread.len())
            || !thread.bytes().all(|b| b.is_ascii_hexdigit())
            || !(12..=32).contains(&tag.len())
            || !tag.bytes().all(|b| b.is_ascii_alphanumeric())
            || !peer.is_ascii()
            || peer.matches('@').count() != 1
            || peer
                .bytes()
                .any(|b| !b.is_ascii_alphanumeric() && !b"@._+-".contains(&b))
        {
            return Err(INVALID);
        }
        let claim = root.join(format!("e15-{}.attempt", thread.to_ascii_lowercase()));
        Ok(Self {
            body: BODY,
            thread: thread.into(),
            peer: peer.into(),
            subject: subject.into(),
            claim,
            approved_reply: None,
        })
    }
    pub fn confirmation(mut self) -> Self {
        self.body = THANKS;
        self
    }

    #[cfg(feature = "google-code")]
    pub(super) fn for_model(mut self, digest: &str) -> Result<Self, &'static str> {
        if digest.len() != 64 || !digest.as_bytes().iter().all(u8::is_ascii_hexdigit)
            || self.claim.exists() {
            return Err(INVALID);
        }
        let mut bytes = [0; 32];
        for (index, byte) in bytes.iter_mut().enumerate() {
            *byte = u8::from_str_radix(&digest[2 * index..2 * index + 2], 16).map_err(|_| INVALID)?;
        }
        self.approved_reply = Some(bytes);
        Ok(self)
    }

    #[cfg(feature = "google-code")]
    pub(super) fn guarded<W: Workspace + Send + 'static>(&self, workspace: W, account: &str) -> impl Workspace + Send + 'static {
        Guard { workspace, fixture: self.clone(), account: account.to_owned(), reply: OnceLock::new() }
    }

    pub fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        service == "gmail"
            && match (method, body) {
                ("GET", None) => {
                    path == format!("/gmail/v1/users/me/threads/{}?format=full", self.thread)
                }
                ("POST", Some(data)) => {
                    path == DRAFTS && data["message"]["threadId"] == self.thread
                }
                _ => false,
            }
    }

    pub fn check(&self, workspace: &dyn Workspace, account: &str) -> Result<(), &'static str> {
        let reply = OnceLock::new();
        let guard = Checked {
            workspace,
            account,
            fixture: self,
            reply: &reply,
        };
        let data = google::run(
            &guard,
            account,
            "google.gmail.draft",
            &json!({
                "replyTo":format!("gmail:thread:{}",self.thread),"body":self.body
            }),
        )
        .map_err(|_| INVALID)?;
        verify_receipt(&self.thread, &self.peer, &data)
    }
}

pub(super) fn verify_receipt(thread: &str, peer: &str, data: &Value) -> Result<(), &'static str> {
        if data["kind"] != "reply"
            || data["threadRef"] != format!("gmail:thread:{thread}")
            || data["updated"] != false
            || data["to"].as_array().is_none_or(|a| a.len() != 1 || !a[0].as_str().is_some_and(|s| single_address(s, peer)))
            || data["attachments"] != json!([])
            || data["cc"] != json!([])
            || data["bcc"] != json!([])
            || !data["ref"].as_str().and_then(|s| s.strip_prefix("gmail:draft:")).is_some_and(|s| !s.is_empty())
            || !data["messageRef"].as_str().and_then(|s| s.strip_prefix("gmail:msg:")).is_some_and(|s| !s.is_empty())
        {
            return Err(INVALID);
        }
        Ok(())
}

fn header<'a>(msg: &'a Value, key: &str) -> Option<&'a str> {
    let mut values = msg["payload"]["headers"].as_array()?.iter().filter(|h| {
        h["name"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case(key))
    });
    let first = values.next()?["value"].as_str()?;
    (values.next().is_none() && !first.chars().any(char::is_control)).then_some(first)
}

fn single_address(value: &str, expected: &str) -> bool {
    if value.eq_ignore_ascii_case(expected) {
        return true;
    }
    let Some((name, address)) = value.strip_suffix('>').and_then(|s| s.split_once('<')) else {
        return false;
    };
    !name.contains([',', ';', ':', '@', '>']) && address.eq_ignore_ascii_case(expected)
}

#[cfg(feature = "google-code")]
struct Guard<W> {
    workspace: W,
    fixture: Fixture,
    account: String,
    reply: OnceLock<(String, String)>,
}

#[cfg(feature = "google-code")]
impl<W: Workspace> Workspace for Guard<W> {
    fn permits_action(&self, account: &str, action: &str) -> bool {
        self.account == account && action == "google.gmail.draft" && self.workspace.permits_action(account, action)
    }
    fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>) -> google::Result<Value> {
        self.request_checked(service, method, path, body, &|| true)
    }
    fn request_checked(&self, service: &'static str, method: &'static str, path: &str,
        body: Option<&Value>, live: &dyn Fn() -> bool) -> google::Result<Value> {
        Checked {
            workspace: &self.workspace,
            account: &self.account,
            fixture: &self.fixture,
            reply: &self.reply,
        }.request_checked(service, method, path, body, live)
    }
}

struct Checked<'a> {
    workspace: &'a dyn Workspace,
    account: &'a str,
    fixture: &'a Fixture,
    reply: &'a OnceLock<(String, String)>,
}

impl Checked<'_> {
    fn validate(&self, thread: &Value) -> Option<(String, String)> {
        let f = self.fixture;
        let [sent, reply] = thread["messages"].as_array()?.as_slice() else {
            return None;
        };
        if thread["id"] != f.thread
            || sent["id"] != f.thread
            || reply["id"].as_str()?.is_empty()
            || reply["id"] == sent["id"]
            || self.account.eq_ignore_ascii_case(&f.peer)
        {
            return None;
        }
        for (msg, label, from, to) in [
            (sent, "SENT", self.account, f.peer.as_str()),
            (reply, "INBOX", f.peer.as_str(), self.account),
        ] {
            let labels = msg["labelIds"].as_array()?;
            if msg["threadId"] != f.thread
                || !labels.iter().any(|v| v == label)
                || labels
                    .iter()
                    .any(|v| v == "DRAFT" || v == "TRASH" || v == "SPAM")
                || !single_address(header(msg, "From")?, from)
                || !single_address(header(msg, "To")?, to)
            {
                return None;
            }
        }
        if reply["labelIds"].as_array()?.iter().any(|v| v == "SENT")
            || header(sent, "Subject")? != f.subject
            || header(reply, "Subject")? != format!("Re: {}", f.subject)
            || reply["payload"]["headers"].as_array()?.iter().any(|h| {
                h["name"]
                    .as_str()
                    .is_some_and(|s| s.eq_ignore_ascii_case("Reply-To"))
            })
        {
            return None;
        }
        let parent = header(sent, "Message-ID")?;
        if !parent.starts_with('<')
            || !parent.ends_with('>')
            || !parent.contains('@')
            || header(reply, "In-Reply-To")? != parent
        {
            return None;
        }
        let id = header(reply, "Message-ID")?;
        if id == parent {
            return None;
        }
        // Compare the actual MIME quote produced by the SDK, including the
        // decoded incoming body. Extra text, signatures and history fail closed.
        let mut expected = format!(
            "{}\n\nOn {}, {} wrote:",
            f.body,
            header(reply, "Date")?,
            header(reply, "From")?
        );
        if let Some(digest) = f.approved_reply {
            use sha2::{Digest, Sha256};
            let payload = &reply["payload"];
            let plain = match payload["mimeType"].as_str()? {
                "text/plain" => payload,
                "multipart/alternative" => {
                    let [plain, html] = payload["parts"].as_array()?.as_slice() else { return None; };
                    if plain["mimeType"] != "text/plain" || html["mimeType"] != "text/html" { return None; }
                    plain
                }
                _ => return None,
            };
            let text = super::draft_wire::decode(plain["body"]["data"].as_str()?).ok()?;
            if Sha256::digest(text.as_bytes())[..] != digest
                || text.lines().next()?.trim() != "Wednesday at 14:00 UTC works for the test."
            {
                return None;
            }
            for line in text.trim().split('\n') {
                expected.push('\n');
                expected.push('>');
                if !line.is_empty() {
                    expected.push(' ');
                    expected.push_str(line);
                }
            }
        } else if f.body == THANKS {
            let payload = &reply["payload"];
            let [plain, html] = payload["parts"].as_array()?.as_slice() else {
                return None;
            };
            if payload["mimeType"] != "multipart/alternative"
                || plain["mimeType"] != "text/plain" || html["mimeType"] != "text/html"
            {
                return None;
            }
            let text = super::draft_wire::decode(plain["body"]["data"].as_str()?).ok()?;
            let (intro, quote) = text.split_once("\r\n\r\n> ")?;
            // The test peer's Gmail client rendered the original time in Yangon.
            let attribution = format!(
                "Yes, it is working.\r\n\r\nOn Sat, Dec 26, 2026, 6:56\u{202f}PM {}\r\nwrote:",
                header(sent, "From")?
            );
            if intro != attribution
                || quote.trim_end() != "This is a Waing Gmail integration test. Please reply to this\r\n> thread with “Wednesday at 14:00 UTC works for the test.” This is a\r\n> test only and no meeting will be scheduled.\r\n>"
            {
                return None;
            }
            for line in text.trim().split('\n') {
                expected.push_str("\n> ");
                expected.push_str(line);
            }
        } else {
            expected.push_str("\n> Wednesday at 14:00 UTC works for the test.");
        }
        (id.starts_with('<') && id.ends_with('>') && id.contains('@'))
            .then(|| (id.to_owned(), expected))
    }

    fn approved_body(&self, data: &Value) -> Option<()> {
        let raw = super::draft_wire::decode(data["message"]["raw"].as_str()?).ok()?;
        let (headers, part) = raw.split_once("\r\n\r\n")?;
        let lines = headers.split("\r\n").collect::<Vec<_>>();
        let [
            to,
            reply,
            refs,
            subject,
            "MIME-Version: 1.0",
            "Content-Type: text/plain; charset=UTF-8",
            "Content-Transfer-Encoding: base64",
        ] = lines.as_slice()
        else {
            return None;
        };
        let (id, expected) = self.reply.get()?;
        let body = super::draft_wire::decode(&part.lines().collect::<String>()).ok()?;
        (single_address(to.strip_prefix("To: ")?, &self.fixture.peer)
            && *reply == format!("In-Reply-To: {id}")
            && refs
                .strip_prefix("References: ")?
                .split_ascii_whitespace()
                .last()
                == Some(id.as_str())
            && *subject == format!("Subject: Re: {}", self.fixture.subject)
            && body == *expected)
            .then_some(())
    }
}

impl Workspace for Checked<'_> {
    fn permits_action(&self, account: &str, action: &str) -> bool {
        account == self.account
            && action == "google.gmail.draft"
            && self.workspace.permits_action(account, action)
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
        if !live() || !self.fixture.permits(service, method, path, body) {
            return Err(Error::Denied);
        }
        if method == "GET" {
            let data = self.workspace.request_checked(service, method, path, None, live)?;
            self.reply
                .set(self.validate(&data).ok_or(Error::Denied)?)
                .map_err(|_| Error::Denied)?;
            return Ok(data);
        }
        self.approved_body(body.ok_or(Error::Denied)?)
            .ok_or(Error::Denied)?;
        // A lost response must not create a second draft on the next process launch.
        let claim = std::fs::File::create_new(&self.fixture.claim).map_err(|_| Error::Denied)?;
        claim.sync_all().map_err(|_| Error::Denied)?;
        std::fs::File::open(self.fixture.claim.parent().ok_or(Error::Denied)?)
            .and_then(|dir| dir.sync_all())
            .map_err(|_| Error::Denied)?;
        self.workspace.request_checked(service, method, path, body, live)
    }
}
