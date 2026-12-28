//! In-process Waing adapter for a host-owned SDK and approved driver.
//! The detached CLI runner continues to use its own signed exchange.
use super::{BotSession,EXECUTOR,bound::{BoundSession,Refusal,Registry},choices::Availability};
use crate::{Host,turns::{Context,Scope}};
use waing_core::{Cursor,Error,EventStream,OperationId,Receipt,Sdk,Session,SessionId,
    SessionSpec,Turn,TurnRequest,runtime::Driver};

pub struct NativeSession<'a> {
    session:Session,
    id:SessionId,
    driver:&'a Driver<'a>,
}

struct Native;
impl Registry for Native {
    fn revision(&self)->u64 {1}
    fn availability(&self,agent:&str)->Availability {
        if agent==EXECUTOR {Availability::Ready} else {Availability::Off}
    }
}

impl Host {
    /// The embedding chooses create vs resume explicitly. Missing history
    /// never falls through to an empty session with the same chat address.
    pub fn bind_waing_session<'a>(&'a self,sdk:&Sdk,scope:Scope,generation:u64,
        resume:bool,driver:&'a Driver<'a>)->Result<BoundSession<'a,NativeSession<'a>>,Refusal<Error>> {
        self.bind_structured_agent(&Native,scope,EXECUTOR,generation,|_,key| {
            let spec=if resume {SessionSpec::Resume(key.clone())} else {SessionSpec::Create(key.clone())};
            let session=sdk.local_session(spec)?;
            Ok(NativeSession {session,id:key.id.clone(),driver})
        })
    }
}

impl NativeSession<'_> {
    #[cfg(feature="google")]
    pub(super) async fn lookup_answer(&self,id:OperationId)->Result<waing_core::OperationState,Error> {
        self.session.tool_lease()?;
        self.session.lookup(id).await
    }

    pub(super) async fn cancel(&self,id:OperationId)->Result<Receipt,Error> {
        self.session.tool_lease()?;
        self.session.cancel(id).await
    }
}

impl BotSession for NativeSession<'_> {
    type SessionId=SessionId;
    type Cursor=Cursor;
    type TurnRequest=TurnRequest;
    type Receipt=Receipt;
    type EventStream=EventStream;
    type Error=Error;

    async fn start(&mut self,context:Context,mut request:TurnRequest)->Result<Receipt,Error> {
        if !context.policy.enabled() {return Err(Error::Revoked);}
        if !context.text.is_empty() {
            let Turn::Prompt { text,.. }=&mut request.turn else {return Err(Error::Invalid)};
            *text=format!("{}\n\n{}",context.text,text);
        }
        self.session.run(self.driver,request)
    }

    async fn resume(&mut self,id:SessionId,cursor:Cursor)->Result<EventStream,Error> {
        if id!=self.id {return Err(Error::UnknownSession);}
        self.session.tool_lease()?;
        self.session.events(cursor).await
    }
}
