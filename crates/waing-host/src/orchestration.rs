//! Shared dispatch rules for already authorized work.
pub mod scheduling;

#[cfg(unix)]
pub use crate::coordination::native::{Command, Run, Supervisor};
pub use crate::coordination::scheduling::Reservation;
pub use crate::coordination::store::{Envelope, Error, Result, TaskSpec};
#[cfg(unix)]
pub use crate::coordination::workers::{Backend, Worker};

#[cfg(unix)]
impl Command {
    /// Families exposed to a coordinator chat. The embedding fixes the run and
    /// principal. Only the user interface can authorize execution or integration.
    pub fn for_tool(family: &str, input: serde_json::Value) -> Result<Self> {
        let cmd: Self =
            serde_json::from_value(input).map_err(|_| Error::Value("invalid_operation".into()))?;
        let permitted = match &cmd {
            Self::Show | Self::Receipt { .. } => "coordination_run",
            Self::Inspect { kind, .. } | Self::List { kind }
                if matches!(kind.as_str(), "task" | "report" | "gate" | "note") =>
            {
                "coordination_task"
            }
            Self::Note { .. } => "coordination_task",
            Self::Inbox
            | Self::Check { .. }
            | Self::Send { .. }
            | Self::Reply { .. }
            | Self::Ack { .. } => "coordination_message",
            Self::Inspect { kind, .. } | Self::List { kind }
                if matches!(kind.as_str(), "worker" | "attempt") =>
            {
                "waing_worker"
            }
            _ => return Err(Error::Denied("user_authority_required".into())),
        };
        if permitted != family {
            return Err(Error::Denied("wrong_tool_family".into()));
        }
        Ok(cmd)
    }
}

/// A Bot can reserve one pinned assignment and inspect its outcome. This
/// interface cannot start a run, grant a tool, accept a report or integrate.
#[cfg(unix)]
pub trait RunOwner {
    fn id(&self)->&str;
    fn task_record(&self, task:&str)->Result<serde_json::Value>;
    fn reserve(&self,task:&str,root:&std::path::Path,request:&str,intent:&serde_json::Value)->Result<Reservation>;
    fn receipt(&self,request:&str)->Result<serde_json::Value>;
    fn cancel(&self,worker:&str,request:&str)->Result<()>;
    fn accepted_output(&self,report:&str)->Result<(String,String,String)>;
}

#[cfg(unix)]
impl RunOwner for Run<'_> {
    fn id(&self)->&str {Run::id(self)}
    fn task_record(&self,task:&str)->Result<serde_json::Value>{self.inspect("task",task)}
    fn reserve(&self,task:&str,root:&std::path::Path,request:&str,intent:&serde_json::Value)->Result<Reservation>{
        if intent["run"]!=self.id() || intent["task"]!=task || !intent["item"].is_string()
            || !intent["bot"].is_string() || !intent["operation"].is_string() {
            return Err(Error::Denied("invalid_assignment".into()))
        }
        self.dispatch_with(task,root,request,None,intent)
    }
    fn receipt(&self,request:&str)->Result<serde_json::Value>{
        self.execute(Command::Receipt{request:request.into()},"readback")
    }
    fn cancel(&self,worker:&str,request:&str)->Result<()>{
        self.execute(Command::Stop{worker:worker.into()},request).map(drop)
    }
    fn accepted_output(&self,report:&str)->Result<(String,String,String)>{Run::accepted_output(self,report)}
}
