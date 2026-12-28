//! Single-use owner review for a live structured request. This module
//! neither grants session-wide permissions nor saves edited tool arguments.
use super::{registry::Backend,structured::{Channel,Endpoint}};
use serde_json::{Value,json};
use waing_core::Error;

#[derive(Clone,PartialEq,Eq)]
pub struct Pending {
    pub id:String,
    pub turn:String,
    pub method:String,
    pub parameters:Value,
}

/// The authenticated provider owns the pending request. It must compare and
/// consume it atomically, including the arguments, before writing the reply.
pub trait Decisions: Channel {
    fn pending(&self,endpoint:&Endpoint,id:&str)->Result<Pending,Error>;
    fn answer(&mut self,endpoint:&Endpoint,pending:&Pending,answer:Value)->Result<(),Error>;
}

#[must_use]
pub struct Review {
    endpoint:Endpoint,
    request:Pending,
    backend:Backend,
    scope:waing_core::SessionKey,
    revision:u64,
}
impl Review {
    pub fn request(&self)->&Pending {&self.request}
    pub fn agent(&self)->&str {&self.endpoint.launch.agent}
}

pub(super) fn id(value:&str)->bool {
    !value.trim().is_empty() && value.len()<=512 && !value.chars().any(char::is_control)
}

pub(super) fn response(backend:Backend,r:&Pending,allow:bool)->Result<Value,Error> {
    let p=&r.parameters;
    match (backend,r.method.as_str()) {
        (Backend::Acp,"session/request_permission")=>{
            if !allow {return Ok(json!({"outcome":{"outcome":"cancelled"}}));}
            let options=p["options"].as_array().filter(|rows|rows.len()<=64).ok_or(Error::Invalid)?;
            let mut seen=std::collections::HashSet::new();
            let mut once=None;
            for row in options {
                let key=row["optionId"].as_str().filter(|s|id(s)).ok_or(Error::Invalid)?;
                if !seen.insert(key) {return Err(Error::Invalid);}
                if row["kind"]=="allow_once" && once.replace(key).is_some() {return Err(Error::Invalid);}
            }
            let key=once.ok_or(Error::Unsupported)?;
            Ok(json!({"outcome":{"outcome":"selected","optionId":key}}))
        }
        (Backend::Codex,"item/commandExecution/requestApproval"|"item/fileChange/requestApproval")=>{
            let decision=if allow {"accept"} else {"decline"};
            if let Some(choices)=p.get("availableDecisions") &&
                !choices.as_array().is_some_and(|a|a.iter().any(|v|v==decision)) {
                return Err(Error::Unsupported);
            }
            Ok(json!({"decision":decision}))
        }
        (Backend::Pi,"confirm")=>Ok(json!({"type":"extension_ui_response","id":r.id,"confirmed":allow})),
        (Backend::Claude,"can_use_tool")=>{
            let tool=p["tool_use_id"].as_str().filter(|s|id(s)).ok_or(Error::Invalid)?;
            if !p["input"].is_object() {return Err(Error::Invalid);}
            Ok(if allow {json!({"behavior":"allow","updatedInput":p["input"],"toolUseID":tool})}
                else {json!({"behavior":"deny","message":"User denied this action.","toolUseID":tool})})
        }
        _=>Err(Error::Unsupported),
    }
}

pub(super) fn review<C:Decisions>(channel:&C,endpoint:&Endpoint,backend:Backend,
    revision:u64,request_id:&str)->Result<Review,Error> {
    if !id(request_id) || channel.endpoint()?!=*endpoint {return Err(Error::Fenced);}
    let request=channel.pending(endpoint,request_id)?;
    if request.id!=request_id || !id(&request.turn) ||
        channel.active_turn(endpoint)?.as_deref()!=Some(request.turn.as_str()) ||
        !request.parameters.is_object() || request.parameters.to_string().len()>128*1024 {
        return Err(Error::Invalid);
    }
    let p=&request.parameters;
    if backend==Backend::Acp && (p["sessionId"]!=endpoint.provider_session ||
        !p["toolCall"]["toolCallId"].as_str().is_some_and(id)) {return Err(Error::Fenced);}
    if backend==Backend::Codex && (p["threadId"]!=endpoint.provider_session ||
        p["turnId"]!=request.turn) {return Err(Error::Fenced);}
    Ok(Review {scope:endpoint.key.clone(),endpoint:endpoint.clone(),request,backend,revision})
}

pub(super) fn decide<C:Decisions>(channel:&mut C,endpoint:&Endpoint,backend:Backend,
    revision:u64,review:Review,allow:bool)->Result<(),Error> {
    if revision!=review.revision || backend!=review.backend || endpoint.key!=review.scope ||
        *endpoint!=review.endpoint || channel.endpoint()?!=*endpoint ||
        channel.active_turn(endpoint)?.as_deref()!=Some(review.request.turn.as_str()) ||
        channel.pending(endpoint,&review.request.id)?!=review.request {
        return Err(Error::Fenced);
    }
    let answer=response(backend,&review.request,allow)?;
    channel.answer(endpoint,&review.request,answer)
}
