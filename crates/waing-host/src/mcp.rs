//! Explicit remote MCP access for a single session generation.
//! This adapter never consults project configuration or constructs a process.
use crate::{Error, Session, ToolDispatch, ToolLease};
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::AtomicBool,
        mpsc::{SyncSender, sync_channel},
    },
    time::{Duration, Instant},
};
use waing_connectors::mcp::proxy::RemoteClient;
pub use waing_connectors::mcp::proxy::{Answer, ControlledExchange, Exchange};

type Response = (u16, Vec<(String, String)>, Vec<u8>);

enum PostEvent {
    Check(SyncSender<bool>),
    Complete(Option<Response>),
}

/// One pending POST. The trusted host owns the bounded transport queue.
/// Dropping a post declines it. Either execution method consumes it once.
pub struct RemotePost {
    url: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    lease: ToolLease,
    dispatch: Arc<ToolDispatch>,
    deadline: Instant,
    reply: SyncSender<PostEvent>,
}

impl RemotePost {
    /// The exchange must enforce endpoint restrictions and bounded I/O.
    /// Never retry a dispatched POST if its outcome is uncertain.
    pub fn execute(self, exchange: &Exchange) {
        self.execute_with(|post| {
            exchange(&post.url, &post.headers, &post.body)
                .map(|(status, body)| (status, vec![], body))
        });
    }

    /// Preserve the endpoint's session headers. The transport checks the
    /// supplied stop condition before sending and throughout bounded I/O.
    pub fn execute_controlled(self, exchange: &ControlledExchange) {
        if self.stopped() {
            return;
        }
        self.execute_with(|post| {
            exchange(&post.url, &post.headers, &post.body, &|| post.stopped())
        });
    }

    fn stopped(&self) -> bool {
        if self.lease.revoked() || Instant::now() >= self.deadline {
            return true;
        }
        // The caller borrows its abort signal. Ask it directly, without
        // retaining a session owner or polling while the transport is idle.
        let (tx, rx) = sync_channel(1);
        self.reply.try_send(PostEvent::Check(tx)).is_err()
            || rx.recv_timeout(self.deadline.saturating_duration_since(Instant::now()))
                .unwrap_or(true)
    }

    fn execute_with(self, send: impl FnOnce(&Self) -> Option<Response>) {
        // Enqueueing is reversible. Consume this post and register the send
        // with the session before calling any transport code outside its lock.
        let Ok(_claim) = self.dispatch.claim(self.deadline) else {
            return;
        };
        let result = send(&self);
        if !self.lease.revoked() {
            let _ = self.reply.try_send(PostEvent::Complete(result));
        }
    }
}

pub struct RemoteTools {
    lease: ToolLease,
    client: RemoteClient,
}

impl RemoteTools {
    /// The host chooses a trusted endpoint, bounded HTTP exchange and live policy.
    /// Each invocation, including a legacy tool call, uses normalized arguments.
    pub fn bind(
        session: &Session,
        server: &str,
        url: &str,
        outbound: SyncSender<RemotePost>,
        authorize: impl FnMut(&Value) -> bool + Send + 'static,
    ) -> Result<Self, Error> {
        let lease = session.tool_lease()?;
        let at_send = lease.clone();
        let dispatch = Arc::new(session.automation_handle().tool_dispatch(session.epoch())?);
        let guarded: ControlledExchange = Arc::new(move |url, headers, body, stopped| {
            let (reply, receiver) = sync_channel(1);
            let deadline = Instant::now() + Duration::from_secs(60);
            let post = RemotePost {
                url: url.to_owned(),
                headers: headers.to_vec(),
                body: body.to_vec(),
                lease: at_send.clone(),
                dispatch: dispatch.clone(),
                deadline,
                reply,
            };
            outbound.try_send(post).ok()?;
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                let event = receiver.recv_timeout(remaining).ok()?;
                if at_send.revoked() || Instant::now() >= deadline {
                    return None;
                }
                match event {
                    PostEvent::Check(tx) => tx.try_send(stopped()).ok()?,
                    PostEvent::Complete(_) if stopped() => return None,
                    PostEvent::Complete(result) => return result,
                }
            }
        });
        let client = RemoteClient::new_controlled(server, url, None, guarded, authorize)
            .map_err(|_| Error::Invalid)?;
        Ok(Self { lease, client })
    }

    pub fn call(
        &mut self,
        session: &Session,
        request: &Value,
        abort: &AtomicBool,
    ) -> Result<Answer, Error> {
        if self.lease.revoked() || !self.lease.same_authority(&session.tool_lease()?) {
            return Err(Error::Revoked);
        }
        let answer = self.client.call(request, abort);
        if self.lease.revoked() {
            self.client.close();
            return Err(Error::Revoked);
        }
        Ok(answer)
    }
}
