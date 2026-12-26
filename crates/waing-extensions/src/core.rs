//! A Core tool provider for an explicit, pure plugin selection.
//! It holds the registration guard and revocable authority, never the store.
use crate::{Binding, Error, Handle, Scope, Value};
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};
use waing_core::{
    Error as SessionError, SessionId, SessionKey, ToolDispatch, ToolLease,
    r#loop::{ToolExecution, ToolResult},
    runtime::{ToolContext, Tools},
};

pub struct CoreTools {
    guard: Binding,
    handle: Handle,
    scope: Scope,
    lease: ToolLease,
    dispatch: ToolDispatch,
    authority: Option<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl CoreTools {
    pub fn new(
        session: &waing_core::Handle,
        epoch: u64,
        guard: Binding,
    ) -> Result<Self, SessionError> {
        let guard = guard.transfer().map_err(|_| SessionError::Revoked)?;
        let handle = guard.handle();
        let scope = handle.scope().map_err(|_| SessionError::Revoked)?;
        let key = SessionKey {
            id: SessionId::new(&scope.session)?,
            generation: scope.generation,
        };
        let lease = session.scoped_tool_lease(epoch, &scope.principal, &key)?;
        let dispatch = session.tool_dispatch(epoch)?;
        Ok(Self {
            guard,
            handle,
            scope,
            lease,
            dispatch,
            authority: None,
        })
    }

    /// Add a host policy. Additional restrictions cannot replace prior ones.
    pub fn with_authority(mut self, check: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        let prior = self.authority.take();
        self.authority = Some(Box::new(move || {
            prior.as_ref().is_none_or(|f| f()) && check()
        }));
        self
    }
    pub fn bound_to(&self, handle: &waing_core::Handle, epoch: u64) -> bool {
        self.active()
            && handle
                .tool_lease(epoch)
                .is_ok_and(|lease| self.lease.same_authority(&lease))
    }

    pub fn receipts(&self) -> Vec<crate::Receipt> {
        self.guard.receipts()
    }
    pub fn revoke(&self) {
        self.guard.revoke();
    }

    pub fn definitions(&self) -> Vec<Value> {
        if self.active() {
            self.handle.definitions()
        } else {
            Vec::new()
        }
    }

    fn active(&self) -> bool {
        if self.lease.revoked()
            || self.handle.scope().is_err()
            || !self.authority.as_ref().is_none_or(|f| f())
        {
            self.revoke();
            return false;
        }
        true
    }

    fn invoke(
        &self,
        call: &Value,
        stop: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> Result<Value, Error> {
        if stop.load(Ordering::Acquire) {
            return Err(Error::Cancelled);
        }
        if !self.active() {
            return Err(Error::Denied);
        }
        let (name, id) = (
            call["name"].as_str().ok_or(Error::Input)?,
            call["id"].as_str().ok_or(Error::Input)?,
        );
        self.handle
            .validate(&self.scope, name, &call["arguments"])?;
        // Claim under the same lock as takeover. No store lock crosses a callback.
        let _claim = self
            .dispatch
            .claim(Instant::now() + Duration::from_secs(1))
            .map_err(|_| Error::Denied)?;
        self.handle.invoke_checked(
            &self.scope,
            name,
            id,
            &call["arguments"],
            &|| stop.load(Ordering::Acquire) || !self.active(),
            update,
        )
    }
}

impl Tools for CoreTools {
    fn workspace_identity(&self) -> Result<Option<[u8; 32]>, SessionError> {
        if !self.active() {
            return Err(SessionError::Revoked);
        }
        Ok(self.scope.workspace)
    }

    fn bind_session(&self, session: &ToolContext<'_>) -> Result<(), SessionError> {
        if !self.active() || !self.lease.same_authority(&session.lease()?) {
            return Err(SessionError::Revoked);
        }
        Ok(())
    }

    fn offered(&self, call: &Value) -> Result<(), String> {
        if self.definitions().iter().any(|t| t["name"] == call["name"]) {
            Ok(())
        } else {
            Err("Plugin unavailable".into())
        }
    }

    fn validate(&self, call: &mut Value) -> Result<(), String> {
        self.authorize(call)
    }

    fn authorize(&self, call: &Value) -> Result<(), String> {
        if !self.active() {
            return Err("Plugin unavailable".into());
        }
        let name = call["name"].as_str().ok_or("Missing tool")?;
        self.handle
            .validate(&self.scope, name, &call["arguments"])
            .map_err(|e| format!("Plugin rejected: {e:?}"))
    }

    fn sequential(&self, call: &Value) -> bool {
        self.handle
            .sequential(call["name"].as_str().unwrap_or_default())
    }
    fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        self.execute_updating(call, abort, &mut |_| {})
    }
    fn execute_updating(
        &self,
        call: &Value,
        abort: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        self.execute_typed(call, &ToolExecution::new(abort), update)
    }
    fn execute_typed(
        &self,
        call: &Value,
        execution: &ToolExecution<'_>,
        update: &mut dyn FnMut(&str),
    ) -> ToolResult {
        match self.invoke(call, execution.signal, update) {
            Ok(result) => ToolResult::Success {
                text: result.to_string(),
                terminate: false,
            },
            Err(e) => {
                if e == Error::Cancelled && execution.signal.load(Ordering::Acquire) {
                    execution.mark_aborted();
                }
                ToolResult::Error(format!("Plugin rejected: {e:?}"))
            }
        }
    }
}
