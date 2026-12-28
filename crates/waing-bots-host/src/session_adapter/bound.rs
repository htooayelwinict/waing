//! An embedding supplies a registered structured provider, never a command
//! line or an executable selected by an RPC. Session IDs remain host-bound.
use super::{BotSession,choices::Availability,known_choice};
use crate::{Host,turns::{Audience,Context,Scope}};
use rusqlite::OptionalExtension;
use waing_core::{SessionId,SessionKey};
use serde_json::json;

#[derive(Debug)]
pub enum Refusal<E> { Unavailable(Availability), Revoked, WrongSession, Provider(E) }

/// Complete snapshots replace earlier ones. A saved selection never
/// authorizes an installation, a new permission mode, or a provider switch.
pub trait Registry {
    fn availability(&self,agent:&str)->Availability;
    fn revision(&self)->u64;
}

pub struct BoundSession<'a,S> {
    host:&'a Host,
    registry:&'a dyn Registry,
    revision:u64,
    scope:Scope,
    agent:String,
    key:SessionKey,
    share:Option<String>,
    adapter:S,
}

fn audience(host:&Host,scope:&Scope)->crate::Result<Option<String>> {
    match &scope.audience {
        Audience::Owner=>Ok(None),
        Audience::Other=>Err(crate::fault("access_denied")),
        Audience::Teammate(account)=>host.lifecycle(|t| {
            if !crate::sharing::shared(t,&scope.bot,account)? {
                return Err(crate::fault("access_denied"));
            }
            let share=t.query_row("SELECT share_id FROM bot_shares WHERE bot=? AND account=?
                AND kind='account' AND declined_at IS NULL", [&scope.bot,account],|r|r.get::<_,String>(0))
                .optional().map_err(crate::groups::db)?.ok_or_else(||crate::fault("access_denied"))?;
            Ok(Some(share))
        })
    }
}

fn open_chat(host:&Host,scope:&Scope,agent:&str)->bool {
    host.check_bot_start(&scope.bot).is_ok() &&
        host.chats(&scope.bot,scope.audience.clone()).list(true).is_ok_and(|rows|
            rows.iter().any(|c|c.id==scope.session && c.visible && !c.retired &&
                !c.linked && c.agent==agent))
}

impl Host {
    pub fn bind_structured_agent<'a,S:BotSession<SessionId=SessionId>>(
        &'a self, registry:&'a dyn Registry, scope:Scope, agent:&str, generation:u64,
        open:impl FnOnce(&str,&SessionKey)->Result<S,S::Error>,
    )->Result<BoundSession<'a,S>,Refusal<S::Error>> {
        if generation==0 || scope.host.is_empty() || !known_choice(agent) {
            return Err(Refusal::WrongSession);
        }
        let revision=registry.revision();
        let ready=registry.availability(agent);
        if ready!=Availability::Ready { return Err(Refusal::Unavailable(ready)); }
        let share=audience(self,&scope).map_err(|_|Refusal::Revoked)?;
        if !open_chat(self,&scope,agent) || registry.revision()!=revision { return Err(Refusal::Revoked); }
        let identity=crate::imports::sha256(waing_bots_wire::canonical(&json!([
            self.roster_id,scope.host,scope.bot,scope.session,share,agent
        ])).as_bytes());
        let key=SessionKey { id:SessionId::new(&format!("bot-{identity}")).map_err(|_|Refusal::WrongSession)?,generation };
        let adapter=open(agent,&key).map_err(Refusal::Provider)?;
        let session=BoundSession {host:self,registry,scope,agent:agent.into(),key,adapter,revision,share};
        session.live()?;
        Ok(session)
    }
}

impl<S:BotSession> BoundSession<'_,S> {
    pub fn key(&self)->&SessionKey {&self.key}
    fn live(&self)->Result<(),Refusal<S::Error>> {
        if self.registry.revision()!=self.revision ||
            !open_chat(self.host,&self.scope,&self.agent) ||
            audience(self.host,&self.scope).map_err(|_|Refusal::Revoked)?!=self.share {
            return Err(Refusal::Revoked);
        }
        let ready=self.registry.availability(&self.agent);
        if ready!=Availability::Ready { return Err(Refusal::Unavailable(ready)); }
        if self.registry.revision()!=self.revision {return Err(Refusal::Revoked);}
        Ok(())
    }
}

impl<S:BotSession<SessionId=SessionId>> BotSession for BoundSession<'_,S> {
    type SessionId=SessionId;
    type Cursor=S::Cursor;
    type TurnRequest=S::TurnRequest;
    type Receipt=S::Receipt;
    type EventStream=S::EventStream;
    type Error=Refusal<S::Error>;

    async fn start(&mut self,context:Context,request:S::TurnRequest)->Result<S::Receipt,Self::Error> {
        if context.scope!=self.scope || !context.policy.enabled() { return Err(Refusal::Revoked); }
        self.live()?;
        self.adapter.start(context,request).await.map_err(Refusal::Provider)
    }

    async fn resume(&mut self,id:SessionId,cursor:S::Cursor)->Result<S::EventStream,Self::Error> {
        if id!=self.key.id {return Err(Refusal::WrongSession);}
        self.live()?;
        let stream=self.adapter.resume(id,cursor).await.map_err(Refusal::Provider)?;
        self.live()?;
        Ok(stream)
    }
}

impl BoundSession<'_,super::native::NativeSession<'_>> {
    pub async fn cancel(&self,operation:waing_core::OperationId)
        ->Result<waing_core::Receipt,Refusal<waing_core::Error>> {
        self.live()?;
        self.adapter.cancel(operation).await.map_err(Refusal::Provider)
    }
}

impl<C:super::structured::Channel> BoundSession<'_,super::structured::Structured<C>> {
    pub fn cancel_turn(&mut self,id:&waing_core::OperationId,expected_turn:&str)
        ->Result<waing_core::Receipt,Refusal<waing_core::Error>> {
        self.live()?;
        self.adapter.cancel(id,expected_turn).map_err(Refusal::Provider)
    }
}

impl<C:super::approval::Decisions> BoundSession<'_,super::structured::Structured<C>> {
    pub fn review_request(&self,id:&str)->Result<super::approval::Review,Refusal<waing_core::Error>> {
        if self.scope.audience!=Audience::Owner {return Err(Refusal::Revoked);}
        self.live()?;
        let adapter=&self.adapter;
        let review=super::approval::review(&adapter.channel,&adapter.endpoint,adapter.backend,self.revision,id)
            .map_err(Refusal::Provider)?;
        self.live()?;
        Ok(review)
    }
    pub fn answer_request(&mut self,review:super::approval::Review,allow:bool)
        ->Result<(),Refusal<waing_core::Error>> {
        if self.scope.audience!=Audience::Owner {return Err(Refusal::Revoked);}
        self.live()?;
        let adapter=&mut self.adapter;
        super::approval::decide(&mut adapter.channel,&adapter.endpoint,adapter.backend,self.revision,
            review,allow).map_err(Refusal::Provider)
    }
}

#[cfg(feature="google")]
impl<S> BoundSession<'_,S>
where S: BotSession<SessionId=SessionId,TurnRequest=waing_core::TurnRequest,
    Receipt=waing_core::Receipt,Error=waing_core::Error> {
    fn answer_binding(&self)->String {
        crate::imports::sha256(waing_bots_wire::canonical(&json!(self.key)).as_bytes())
    }

    fn pending_answer(&self)->Result<Option<waing_core::OperationId>,Refusal<waing_core::Error>> {
        if self.scope.audience!=Audience::Owner {return Err(Refusal::Revoked);}
        self.live()?;
        self.host.pending_google_answer(&self.scope.bot,&self.scope.session,&self.answer_binding())
            .map_err(|_|Refusal::Provider(waing_core::Error::Unavailable))?
            .map(|id|waing_core::OperationId::new(&id)).transpose().map_err(Refusal::Provider)
    }

    fn record_answer(&self,id:waing_core::OperationId,state:waing_core::OperationState)
        ->Result<Option<waing_core::Receipt>,Refusal<waing_core::Error>> {
        use waing_core::{OperationState,Error,Receipt};
        self.live()?;
        let receipt=match state {
            OperationState::Admitted(r) if r.operation==id=>r,
            OperationState::Terminal {cursor,..}=>Receipt {operation:id.clone(),cursor},
            OperationState::Admitted(_)=>return Err(Refusal::Provider(Error::OperationConflict)),
            _=>return Err(Refusal::Provider(Error::Unavailable)),
        };
        self.host.finish_google_answer(&self.scope.bot,&self.scope.session,&self.answer_binding(),id.as_str())
            .map_err(|_|Refusal::Provider(Error::Unavailable))?;
        Ok(Some(receipt))
    }

    /// Called by the owning host when this session is idle. A connection
    /// notification is a separate card answer, never live steering.
    pub async fn deliver_google_answer(&mut self,policy:super::Policy)
        ->Result<Option<waing_core::Receipt>,Refusal<waing_core::Error>> {
        use waing_core::{Error,OperationId,Turn,TurnRequest};
        if self.scope.audience!=Audience::Owner || !policy.enabled() {return Err(Refusal::Revoked);}
        self.live()?;
        let Some((op,text))=self.host.claim_google_answer(&self.scope.bot,&self.scope.session,&self.answer_binding())
            .map_err(|_|Refusal::Provider(Error::Unavailable))? else {return Ok(None)};
        let operation=OperationId::new(&op).map_err(Refusal::Provider)?;
        let context=Context {scope:self.scope.clone(),policy,
            text:"Owner card answer about Google connection status. This grants no tool permissions.".into()};
        let request=TurnRequest {operation:operation.clone(),turn:Turn::Prompt {text,images:Vec::new()}};
        let receipt=self.start(context,request).await?;
        self.record_answer(operation,waing_core::OperationState::Admitted(receipt))
    }
}

#[cfg(feature="google")]
impl BoundSession<'_,super::native::NativeSession<'_>> {
    /// Resolve the oldest outstanding notice without submitting a turn.
    pub async fn reconcile_google_answer(&self)
        ->Result<Option<waing_core::Receipt>,Refusal<waing_core::Error>> {
        let Some(id)=self.pending_answer()? else {return Ok(None)};
        let state=self.adapter.lookup_answer(id.clone()).await.map_err(Refusal::Provider)?;
        self.record_answer(id,state)
    }
}

#[cfg(feature="google")]
impl<C:super::structured::Channel> BoundSession<'_,super::structured::Structured<C>> {
    pub fn reconcile_google_answer(&self)
        ->Result<Option<waing_core::Receipt>,Refusal<waing_core::Error>> {
        let Some(id)=self.pending_answer()? else {return Ok(None)};
        self.adapter.current().map_err(Refusal::Provider)?;
        let state=self.adapter.channel.lookup_answer(&self.adapter.endpoint,&id).map_err(Refusal::Provider)?;
        self.adapter.current().map_err(Refusal::Provider)?;
        self.record_answer(id,state)
    }
}
