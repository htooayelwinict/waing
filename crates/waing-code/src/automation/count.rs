//! RPC reports the active message context. The display transcript also keeps
//! failed attempts, so its length stops being useful after a retry or compaction.
use super::{Mutex, Reply, SessionError, SessionState, Value};

pub(super) struct MessageCount<'a> {
    state: &'a Mutex<SessionState>,
    initial: usize,
    ended: usize,
    recovery: bool,
    rollback: bool,
}

impl<'a> MessageCount<'a> {
    pub fn new(state: &'a Mutex<SessionState>) -> Reply<Self> {
        let initial = state.lock().map_err(|_| SessionError)?.count;
        Ok(Self { state, initial, ended: 0, recovery: false, rollback: false })
    }

    pub fn compacted(state: &Mutex<SessionState>, context: usize, first_kept: usize) {
        if let Some(tail) = context.checked_sub(first_kept)
            && let Ok(mut current) = state.lock()
        {
            current.count = tail.saturating_add(1);
        }
    }

    pub fn publish(&mut self, frame: Value, event: &mut dyn FnMut(Value)) {
        // Agent._process_event appends a message before notifying listeners.
        // Never hold the state lock while the output may block.
        if frame["type"] == "agent_start" {
            // A preflight compaction can replace the context before the first
            // message. A refused admission must never roll back another turn.
            self.rollback = true;
        } else if frame["type"] == "message_end" {
            self.rollback = true;
            self.ended += 1;
            if frame["message"]["role"] != "assistant" {
                self.recovery = false;
            }
            if let Ok(mut current) = self.state.lock() {
                current.count = current.count.saturating_add(1);
            }
        }
        if frame["type"] != "auto_retry_start" {
            event(frame);
            return;
        }
        // _prepare_retry publishes first, then drops the failed assistant.
        // Core replaces it with at most one malformed-arguments recovery prompt.
        let recovery = frame["errorMessage"].as_str().is_some_and(|s|
            s.to_ascii_lowercase().contains("malformed streamed tool-call arguments"));
        event(frame);
        if (!recovery || self.recovery) && let Ok(mut current) = self.state.lock() {
            current.count = current.count.saturating_sub(1);
        }
        self.recovery |= recovery;
    }

    pub fn commit(mut self, messages: usize) {
        // An executor may supply a settled transcript without live boundaries.
        if messages > self.ended && let Ok(mut current) = self.state.lock() {
            current.count = current.count.saturating_add(messages - self.ended);
        }
        self.rollback = false;
    }
}

impl Drop for MessageCount<'_> {
    fn drop(&mut self) {
        if self.rollback && let Ok(mut current) = self.state.lock() {
            current.count = self.initial;
        }
    }
}
