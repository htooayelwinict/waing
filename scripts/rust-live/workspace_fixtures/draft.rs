//! E15 runs the Gmail composer against an in-memory thread. No network transport.
use serde_json::{Value, json};
use std::sync::atomic::{AtomicUsize, Ordering};
use waing_connectors::google::{self, Error, Workspace};

pub(super) const TO: &str = "latest@example.invalid";

pub(super) struct Mailbox<'a> {
    pub(super) body: &'a str,
    pub(super) requests: &'a AtomicUsize,
}

// Gmail wraps a MIME message in base64url. Its plain-text part uses standard base64.
pub(super) fn decode(input: &str) -> google::Result<String> {
    let mut bytes = Vec::new();
    let (mut bits, mut held) = (0u16, 0);
    for ch in input.trim_end_matches('=').bytes() {
        let value = match ch {
            b'A'..=b'Z' => ch - b'A',
            b'a'..=b'z' => ch - b'a' + 26,
            b'0'..=b'9' => ch - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err(Error::Malformed),
        };
        bits = (bits << 6) | u16::from(value);
        held += 6;
        if held >= 8 {
            held -= 8;
            bytes.push((bits >> held) as u8);
            bits &= (1 << held) - 1;
        }
    }
    if held >= 6 || bits != 0 {
        return Err(Error::Malformed);
    }
    String::from_utf8(bytes).map_err(|_| Error::Malformed)
}

impl Workspace for Mailbox<'_> {
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        match (
            self.requests.fetch_add(1, Ordering::SeqCst),
            service,
            method,
            path,
            body,
        ) {
            (0, "gmail", "GET", "/gmail/v1/users/me/threads/t2?format=full", None) => {
                let message = |id: &str, sender: &str| {
                    json!({
                        "id":id, "threadId":"t2", "labelIds":["INBOX"],
                        "payload":{"mimeType":"text/plain", "body":{"data":"Q29uZmlybT8"},
                            "headers":[{"name":"From","value":sender},
                            {"name":"Subject","value":"Meeting"},
                            {"name":"Date","value":"Tuesday"},
                            {"name":"Message-ID","value":format!("<{id}@example.invalid>")}]}
                    })
                };
                Ok(
                    json!({"id":"t2","messages":[message("m1","older@example.invalid"),message("m2",TO)]}),
                )
            }
            (1, "gmail", "POST", "/gmail/v1/users/me/drafts", Some(payload)) => {
                let msg = &payload["message"];
                let mail = decode(msg["raw"].as_str().ok_or(Error::Malformed)?)?;
                let (headers, encoded) = mail.split_once("\r\n\r\n").ok_or(Error::Malformed)?;
                let content = decode(&encoded.lines().collect::<String>())?;
                if msg["threadId"] != "t2"
                    || headers.lines().collect::<Vec<_>>()
                        != [
                            "To: latest@example.invalid",
                            "In-Reply-To: <m2@example.invalid>",
                            "References: <m2@example.invalid>",
                            "Subject: Re: Meeting",
                            "MIME-Version: 1.0",
                            "Content-Type: text/plain; charset=UTF-8",
                            "Content-Transfer-Encoding: base64",
                        ]
                    || content != format!("{}\n\nOn Tuesday, {TO} wrote:\n> Confirm?", self.body)
                {
                    return Err(Error::Malformed);
                }
                Ok(json!({"id":"d2","message":{"id":"m3","threadId":"t2"}}))
            }
            _ => Err(Error::Denied),
        }
    }
}
