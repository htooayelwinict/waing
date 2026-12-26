//! One approved reply draft on one thread. The embedding must bind an isolated
//! account, validate the intended recipient and reconcile any uncertain write.
use super::{Error, Result, Workspace};
use serde_json::Value;
use std::sync::atomic::{AtomicU8, Ordering};

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct Timeout(AtomicU8);
    impl Workspace for Timeout {
        fn request(
            &self,
            _: &'static str,
            method: &'static str,
            _: &str,
            _: Option<&Value>,
        ) -> Result<Value> {
            self.0.fetch_add(1, Ordering::SeqCst);
            if method == "GET" {
                Ok(json!({"id":"t2"}))
            } else {
                Err(Error::Unavailable)
            }
        }
    }

    #[test]
    fn no_send_cross_thread_or_automatic_replay_after_unknown_write() {
        let guard = ReplyDraft::new(Timeout(AtomicU8::new(0)), "t2").unwrap();
        let body = json!({"message":{"threadId":"t2","raw":"Zm9v"}});
        let post = |path: &str, value: &Value| guard.request("gmail", "POST", path, Some(value));
        let drafts = "/gmail/v1/users/me/drafts";
        assert_eq!(post(drafts, &body), Err(Error::Denied));
        assert_eq!(
            guard.request(
                "gmail",
                "GET",
                "/gmail/v1/users/me/threads/t1?format=full",
                None
            ),
            Err(Error::Denied)
        );
        guard
            .request(
                "gmail",
                "GET",
                "/gmail/v1/users/me/threads/t2?format=full",
                None,
            )
            .unwrap();
        for path in [
            "/gmail/v1/users/me/messages/send",
            "/gmail/v1/users/me/drafts/send",
        ] {
            assert_eq!(post(path, &body), Err(Error::Denied));
        }
        assert_eq!(
            post(drafts, &json!({"message":{"threadId":"t1","raw":"Zm9v"}})),
            Err(Error::Denied)
        );
        assert_eq!(post(drafts, &body), Err(Error::Unavailable));
        assert_eq!(post(drafts, &body), Err(Error::Denied));
        assert_eq!(guard.inner.0.load(Ordering::SeqCst), 2);
    }
}

pub struct ReplyDraft<W> {
    inner: W,
    thread: String,
    stage: AtomicU8,
}

impl<W: Workspace> ReplyDraft<W> {
    pub fn new(inner: W, thread: &str) -> Result<Self> {
        if thread.is_empty()
            || thread.len() > 128
            || !thread.bytes().all(|b| b.is_ascii_alphanumeric())
        {
            return Err(Error::Invalid);
        }
        Ok(Self {
            inner,
            thread: thread.into(),
            stage: AtomicU8::new(0),
        })
    }
}

impl<W: Workspace> Workspace for ReplyDraft<W> {
    fn permits_action(&self, account:&str, action:&str) -> bool {
        action == "google.gmail.draft" && self.inner.permits_action(account, action)
    }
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
        if service != "gmail" {
            return Err(Error::Denied);
        }
        if method == "GET"
            && path == format!("/gmail/v1/users/me/threads/{}?format=full", self.thread)
            && body.is_none()
        {
            self.stage
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .map_err(|_| Error::Denied)?;
            let reply = self.inner.request_checked(service, method, path, None, live)?;
            if reply["id"].as_str() != Some(self.thread.as_str()) {
                return Err(Error::Denied);
            }
            self.stage.store(2, Ordering::Release);
            return Ok(reply);
        }
        let payload = body.ok_or(Error::Denied)?;
        if method != "POST"
            || path != "/gmail/v1/users/me/drafts"
            || payload["message"]["threadId"].as_str() != Some(self.thread.as_str())
            || payload["message"]["raw"].as_str().is_none_or(str::is_empty)
            || payload.as_object().map(|obj| obj.len()) != Some(1)
            || payload["message"].as_object().map(|obj| obj.len()) != Some(2)
        {
            return Err(Error::Denied);
        }
        // Consume the write before I/O. A timeout is an unknown outcome.
        self.stage
            .compare_exchange(2, 3, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Error::Denied)?;
        let reply = self.inner.request_checked(service, method, path, body, live)?;
        if reply["message"]["threadId"].as_str() != Some(self.thread.as_str()) {
            return Err(Error::Malformed);
        }
        Ok(reply)
    }
}
