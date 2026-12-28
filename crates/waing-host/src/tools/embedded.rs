//! Embedded sessions use a caller-selected model and an explicit broker.
//! Each child gets a fresh Core session with no workspace or tools.
use crate::{
    Config, OperationId, OperationState, Sdk, SessionId, SessionKey, SessionSpec, Turn, TurnRequest,
    delegation::tools::{Backend, BackendError, Finished, Job, Subagents, definitions},
    r#loop::ToolResult, runtime::{self, Model, Tools},
};
use serde_json::Value;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};

type Approval = dyn Fn(&Value) -> bool + Send + Sync;

pub struct Delegation {
    session: Subagents,
    backend: Arc<dyn Backend>,
    approve: Box<Approval>,
}

impl Delegation {
    pub fn new(model: Arc<dyn Model + Send>, approve: impl Fn(&Value) -> bool + Send + Sync + 'static) -> Self {
        Self {
            session: Subagents::new(true, Vec::new()),
            backend: Arc::new(CoreChild(model)),
            approve: Box::new(approve),
        }
    }

    pub fn definitions(&self) -> Vec<Value> {
        definitions().into_iter().map(|(tool, _, _)| tool).collect()
    }

    pub fn begin_turn(&self, enabled: bool) {
        self.session.begin_turn(enabled);
    }

    pub fn execute(&self, call: &Value, abort: &AtomicBool) -> ToolResult {
        if let Err(reason) = Subagents::check(call) {
            return ToolResult::Error(reason);
        }
        if abort.load(Ordering::Acquire)
            || (call["name"] == "spawn_subagent" && !(self.approve)(call))
            || abort.load(Ordering::Acquire)
        {
            return ToolResult::Error("Delegation denied.".into());
        }
        self.session.execute(call, &self.backend, abort)
    }
}

struct CoreChild(Arc<dyn Model + Send>);

struct NoTools;
impl Tools for NoTools {
    fn authorize(&self, _: &Value) -> Result<(), String> {
        Err("Child tools are disabled.".into())
    }
    fn execute(&self, _: &Value, _: &AtomicBool) -> ToolResult {
        ToolResult::Error("Child tools are disabled.".into())
    }
}

impl Backend for CoreChild {
    fn run(&self, job: &Job, stop: &(dyn Fn() -> bool + Sync + 'static)) -> Result<Finished, BackendError> {
        let failed = |_| BackendError::Session("Child session failed.".into());
        let sdk = Sdk::local(Config {
            version: (1, 0), principal: "embedded".into(), policy_revision: 1, required: vec![],
        }).map_err(failed)?;
        let session = sdk.local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new(&job.id).map_err(failed)?, generation: 1,
        })).map_err(failed)?;
        let operation = OperationId::new("turn").map_err(failed)?;
        let text = match job.context.trim() {
            "" => job.goal.clone(),
            context => format!("{}\n\n{context}", job.goal),
        };
        let request = TurnRequest {
            operation: operation.clone(),
            turn: Turn::Prompt { text, images: vec![] },
        };
        let driver = runtime::Driver::new(self.0.as_ref(), &NoTools);
        if stop() { return Err(BackendError::Session("Child cancelled.".into())); }
        // A provider can be blocked inside respond. Signal Core's actual
        // operation so its cancellation flag reaches the running model.
        std::thread::scope(|scope| {
            let (finished, waiting) = std::sync::mpsc::channel::<()>();
            let mut waiting = Some(waiting);
            let handle = session.automation_handle();
            let result = session.run_notifying(&driver, request, &mut |_| {
                let operation = operation.clone();
                let Some(waiting) = waiting.take() else { return };
                scope.spawn(move || {
                    while matches!(waiting.recv_timeout(std::time::Duration::from_millis(10)),
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout))
                    {
                        if stop() {
                            let _ = handle.cancel(operation);
                            break;
                        }
                    }
                });
            });
            drop(finished);
            result
        }).map_err(failed)?;
        let state = session.automation_handle().lookup(operation).map_err(failed)?;
        let OperationState::Terminal { result, .. } = state else {
            return Err(BackendError::Session("Child did not settle.".into()));
        };
        let trace: Value = serde_json::from_str(&result).map_err(|_| BackendError::Session("Invalid child result.".into()))?;
        let text = trace["result"].as_str().filter(|_| trace["cancelled"] == false && !stop())
            .ok_or_else(|| BackendError::Session("Child did not complete.".into()))?;
        Ok(Finished { text: text.to_owned(), trace: Vec::new() })
    }
}
