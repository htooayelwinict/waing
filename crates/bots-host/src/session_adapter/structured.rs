//! One authenticated structured-agent connection, pinned to its original
//! provider session. Process launch, sign-in and approval remain host-owned.
use super::{BotSession,bound::{BoundSession,Refusal,Registry},frames::{self,Frame},
    registry::{Backend,backend}};
use crate::{Host,identity::BotLaunch,turns::{Context,Scope}};
use waing_core::{Cursor,Error,EventStream,OperationId,Receipt,SessionId,SessionKey,Turn,TurnRequest};

#[derive(Clone,PartialEq,Eq)]
pub struct Endpoint {
    pub key:SessionKey,
    pub launch:BotLaunch,
    pub provider_session:String,
    pub generation:u64,
    /// Zero when the active provider has not advertised inline images.
    pub image_budget:usize,
    pub max_line_bytes:usize,
    pub live_steering:bool,
    pub cancellation:bool,
}

/// The connection checks the exact endpoint before writing, journals the
/// operation before transmission and returns the original receipt on replay.
/// A lost reply requires reconciliation. Never relaunch on a missing response.
pub trait Channel {
    fn endpoint(&self)->Result<Endpoint,Error>;
    fn active_turn(&self,endpoint:&Endpoint)->Result<Option<String>,Error>;
    fn submit(&mut self,endpoint:&Endpoint,operation:&OperationId,
        expected_turn:Option<&str>,line:&[u8])->Result<Receipt,Error>;
    /// Query only the journal for this exact authenticated endpoint.
    #[cfg(feature="google")]
    fn lookup_answer(&self,_endpoint:&Endpoint,_id:&OperationId)->Result<waing_core::OperationState,Error> {
        Err(Error::Unsupported)
    }
    fn events(&mut self,endpoint:&Endpoint,after:Cursor)->Result<EventStream,Error>;
}

pub struct Structured<C> {
    pub(super) channel:C,
    pub(super) endpoint:Endpoint,
    pub(super) backend:Backend,
}

impl Endpoint {
    pub(super) fn validate_binding(&self,launch:&BotLaunch,key:&SessionKey)->Result<(),Error> {
        if self.key!=*key || self.launch!=*launch || self.generation==0 || self.max_line_bytes==0 ||
            self.provider_session.trim().is_empty() || self.provider_session.len()>512 ||
            self.provider_session.chars().any(char::is_control) {
            return Err(Error::Fenced);
        }
        Ok(())
    }
}

impl Host {
    pub fn bind_agent_channel<'a,C:Channel>(&'a self,registry:&'a dyn Registry,scope:Scope,
        launch:&BotLaunch,generation:u64,
        open:impl FnOnce(&BotLaunch,&SessionKey)->Result<C,Error>)
        ->Result<BoundSession<'a,Structured<C>>,Refusal<Error>> {
        launch.validate().map_err(|_|Refusal::Provider(Error::Invalid))?;
        let kind=backend(&launch.agent).filter(|b|*b!=Backend::Waing)
            .ok_or(Refusal::Provider(Error::Unsupported))?;
        self.bind_structured_agent(registry,scope,&launch.agent,generation,|_,key| {
            let channel=open(launch,key)?;
            let endpoint=channel.endpoint()?;
            endpoint.validate_binding(launch,key)?;
            Ok(Structured {channel,endpoint,backend:kind})
        })
    }
}

impl<C:Channel> Structured<C> {
    pub(super) fn current(&self)->Result<(),Error> {
        if self.channel.endpoint()?!=self.endpoint {return Err(Error::Fenced);}
        Ok(())
    }

    fn submit(&mut self,id:&OperationId,turn:Option<&str>,frame:Frame)->Result<Receipt,Error> {
        self.current()?;
        let line=frame.line(self.backend,id.as_str(),self.endpoint.max_line_bytes)?;
        let receipt=self.channel.submit(&self.endpoint,id,turn,&line)?;
        if receipt.operation!=*id {return Err(Error::OperationConflict);}
        Ok(receipt)
    }

    pub(super) fn cancel(&mut self,id:&OperationId,expected:&str)->Result<Receipt,Error> {
        self.current()?;
        if !self.endpoint.cancellation {return Err(Error::Unsupported);}
        if self.channel.active_turn(&self.endpoint)?.as_deref()!=Some(expected) {
            return Err(Error::Fenced);
        }
        let frame=if self.backend==Backend::Claude {
            Frame::Message(serde_json::json!({"type":"control_request","request_id":id.as_str(),
                "request":{"subtype":"interrupt"}}))
        } else {
            frames::cancel(self.backend,&self.endpoint.provider_session,expected).ok_or(Error::Unsupported)?
        };
        self.submit(id,Some(expected),frame)
    }
}

impl<C:Channel> BotSession for Structured<C> {
    type SessionId=SessionId;
    type Cursor=Cursor;
    type TurnRequest=TurnRequest;
    type Receipt=Receipt;
    type EventStream=EventStream;
    type Error=Error;

    async fn start(&mut self,context:Context,request:TurnRequest)->Result<Receipt,Error> {
        if !context.policy.enabled() {return Err(Error::Revoked);}
        self.current()?;
        let (text,turn,images)=match request.turn {
            Turn::Prompt {text,images}=> (text,None,images),
            Turn::Steering(text) if self.endpoint.live_steering=> {
                let active=self.channel.active_turn(&self.endpoint)?.ok_or(Error::Fenced)?;
                (text,Some(active),Vec::new())
            }
            _=>return Err(Error::Unsupported),
        };
        if text.trim().is_empty() && images.is_empty() {return Err(Error::Invalid);}
        if !images.is_empty() && self.endpoint.image_budget==0 {return Err(Error::Unsupported);}
        let prompt=if context.text.is_empty() {text} else {format!("{}\n\n{}",context.text,text)};
        let image_only=prompt.is_empty();
        let frame=frames::prompt(self.backend,&self.endpoint.provider_session,request.operation.as_str(),
            if image_only {" "} else {&prompt},turn.as_deref()).ok_or(Error::Invalid)?;
        let frame=frames::attach(self.backend,frame,images,self.endpoint.image_budget,image_only)
            .ok_or(Error::Invalid)?;
        self.submit(&request.operation,turn.as_deref(),frame)
    }

    async fn resume(&mut self,id:SessionId,cursor:Cursor)->Result<EventStream,Error> {
        if id!=self.endpoint.key.id {return Err(Error::UnknownSession);}
        self.current()?;
        let events=self.channel.events(&self.endpoint,cursor)?;
        self.current()?;
        Ok(events)
    }
}
