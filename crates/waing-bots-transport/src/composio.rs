//! Trigger ingress for a shared Composio project. Account expiry notifications
//! belong to sign-in management and cannot start an automation.
use crate::{Inbound, Sender, Update, webhook::Signed};

/// Supply the project signing secret and the automation's configured Composio
/// user and trigger slug. The host assigns the offset and deduplicates the
/// authenticated event ID within this project before dispatching the trigger.
pub fn parse(
    signed: &Signed<'_>,
    secret: &str,
    user: &str,
    trigger: &str,
    now: i64,
    offset: i64,
) -> Option<Update> {
    let body = signed.verify(secret, now)?;
    let metadata = &body["metadata"];
    if body["type"] != "composio.trigger.message"
        || user.trim().is_empty()
        || trigger.trim().is_empty()
        || metadata["user_id"] != user
        || metadata["trigger_slug"] != trigger
        || !body["data"].is_object()
    {
        return None;
    }
    let text = match body["data"]["text"].as_str() {
        Some(text) => text,
        None => std::str::from_utf8(signed.body).ok()?,
    };
    Some(Update {
        id: offset,
        message: Some(Inbound {
            event: signed.id.into(),
            thread: trigger.into(),
            sender: Some(Sender {
                id: user.into(),
                bot: true,
            }),
            direct: false,
            text: text.into(),
            sent_at: signed.timestamp.parse().ok()?,
        }),
    })
}

use crate::{Origin,PollError,rest};
use serde_json::Value;
pub const OFFICIAL:Origin=Origin::Provider("backend.composio.dev");

/// Reads verified account facts without publishing any provider response,
/// credentials, sign-in URLs or arbitrary request paths to the caller.
pub struct Accounts<'a>{
    key:&'a str,
    origin:Origin,
}

fn identifier(s:&str)->bool{
    (1..=200).contains(&s.len()) && s.bytes().all(|c|c.is_ascii_alphanumeric()||b"_-".contains(&c))
}

impl<'a> Accounts<'a>{
    pub fn new(key:&'a str,origin:Origin)->Option<Self>{
        if !(1..=8192).contains(&key.len()) || !key.bytes().all(|b|b.is_ascii_graphic())
            || !rest::allowed(&origin,"backend.composio.dev"){return None;}
        Some(Self{key,origin})
    }
    fn get(&self,path:&str)->Result<Value,PollError>{
        let reply=rest::project_read(&self.origin,path,self.key).map_err(|_|PollError::Unavailable)?;
        if let Some(e)=reply.poll_error(){return Err(e);}
        if reply.status!=200{return Err(PollError::Unavailable);}
        Ok(reply.json)
    }
    pub fn toolkit(&self,slug:&str)->Result<(),PollError>{
        if !identifier(slug) || slug.eq_ignore_ascii_case("composio") || slug.len()>100
            || slug.bytes().any(|b|b.is_ascii_uppercase()){return Err(PollError::Conflict);}
        let toolkit=self.get(&format!("/api/v3.1/toolkits/{slug}"))?;
        if toolkit["slug"]!=slug || toolkit["name"].as_str().is_none_or(|s|s.trim().is_empty()){
            return Err(PollError::Conflict);
        }
        Ok(())
    }
    pub fn active(&self,slug:&str,user:&str,account:&str)->Result<(),PollError>{
        if !identifier(slug) || !identifier(user) || !identifier(account)
            || slug.eq_ignore_ascii_case("composio"){return Err(PollError::Conflict);}
        let row=self.get(&format!("/api/v3.1/connected_accounts/{account}"))?;
        if row["id"]!=account || row["user_id"]!=user || row["toolkit"]["slug"]!=slug || row["status"]!="ACTIVE" {
            return Err(PollError::Unauthorized);
        }
        Ok(())
    }
}
