//! Per-connection permission requests, separate from the event replay stream.
//! The authenticated reader pauses on QueueFull. The host serializes receipt,
//! cancellation and take with the active turn and the connection's writer.
use super::{approval::{Pending,id,response},registry::{Backend,backend},structured::Endpoint};
use serde_json::{Value,json};
use std::collections::{HashMap,HashSet};
use waing_core::Error;

#[cfg(test)]
mod tests;

struct Held {
    request: Pending,
    wire_id: Value,
    bytes: usize,
}

pub struct Requests {
    endpoint: Endpoint,
    kind: Backend,
    pending: HashMap<String,Held>,
    seen: HashSet<String>,
    bytes: usize,
}

impl Requests {
    pub fn new(endpoint: Endpoint) -> Result<Self,Error> {
        let kind = backend(&endpoint.launch.agent).filter(|k| *k != Backend::Waing)
            .ok_or(Error::Unsupported)?;
        Ok(Self { endpoint, kind, pending: HashMap::new(), seen: HashSet::new(), bytes: 0 })
    }

    fn check(&self, e: &Endpoint) -> Result<(),Error> {
        if e != &self.endpoint { return Err(Error::Fenced); }
        Ok(())
    }

    /// Only call for requests from the authenticated provider. The returned
    /// local ID is for review. Keep the original JSON ID for the response.
    pub fn receive(&mut self, e: &Endpoint, turn: &str, record: &Value) -> Result<String,Error> {
        self.check(e)?;
        if !id(turn) { return Err(Error::Invalid); }
        let (wire,method,params) = match self.kind {
            Backend::Claude if record["type"]=="control_request" =>
                (&record["request_id"], &record["request"]["subtype"], &record["request"]),
            Backend::Pi if record["type"]=="extension_ui_request" =>
                (&record["id"], &record["method"], record),
            Backend::Acp if record["jsonrpc"]=="2.0" && record["params"]["sessionId"]==e.provider_session =>
                (&record["id"], &record["method"], &record["params"]),
            Backend::Codex if record["params"]["threadId"]==e.provider_session && record["params"]["turnId"]==turn =>
                (&record["id"], &record["method"], &record["params"]),
            _ => return Err(Error::Fenced),
        };
        let method = method.as_str().filter(|s| id(s)).ok_or(Error::Invalid)?;
        let key = match wire {
            Value::String(s) if id(s) => match self.kind {
                Backend::Acp | Backend::Codex => format!("j:{wire}"),
                _ => s.clone(),
            },
            Value::Number(n) if matches!(self.kind, Backend::Acp | Backend::Codex)
                && (n.is_i64() || n.is_u64()) => format!("j:{n}"),
            _ => return Err(Error::Invalid),
        };
        if !id(&key) { return Err(Error::Invalid); }
        if self.seen.contains(&key) { return Err(Error::OperationConflict); }
        if !params.is_object() { return Err(Error::Invalid); }
        let bytes = record.to_string().len();
        if bytes > 128*1024 || bytes >= e.max_line_bytes { return Err(Error::FrameTooLarge); }
        // Keep tombstones until the endpoint is retired. Never evict an
        // unanswered request or reuse an old approval ID under pressure.
        if self.pending.len() >= 256 || self.bytes + bytes > 8*1024*1024 || self.seen.len() >= 8192 {
            return Err(Error::QueueFull);
        }
        let request = Pending { id:key.clone(), turn:turn.into(), method:method.into(), parameters:params.clone() };
        if response(self.kind,&request,false).is_err() && response(self.kind,&request,true).is_err() {
            return Err(Error::Unsupported);
        }
        self.seen.insert(key.clone());
        self.pending.insert(key.clone(),Held {request,wire_id:wire.clone(),bytes});
        self.bytes += bytes;
        Ok(key)
    }

    pub fn pending(&self,e:&Endpoint,key:&str) -> Result<Pending,Error> {
        self.check(e)?;
        self.pending.get(key).map(|h|h.request.clone()).ok_or(Error::UnknownDecision)
    }

    pub fn cancel(&mut self,e:&Endpoint,key:&str) -> Result<(),Error> {
        self.check(e)?;
        let held = self.pending.remove(key).ok_or(Error::UnknownDecision)?;
        self.bytes -= held.bytes;
        Ok(())
    }

    pub fn end_turn(&mut self,e:&Endpoint,turn:&str) -> Result<(),Error> {
        self.check(e)?;
        self.pending.retain(|_,h| h.request.turn != turn);
        self.bytes = self.pending.values().map(|h|h.bytes).sum();
        Ok(())
    }

    /// Called by Decisions::answer while holding the transport's writer.
    /// Consume before writing. A lost write requires reconciliation.
    pub fn take(&mut self,e:&Endpoint,turn:&str,p:&Pending,answer:Value) -> Result<Vec<u8>,Error> {
        self.check(e)?;
        let held = self.pending.get(&p.id).ok_or(Error::UnknownDecision)?;
        if held.request != *p || turn != p.turn { return Err(Error::Fenced); }
        if ![false,true].into_iter().any(|allow|response(self.kind,p,allow).is_ok_and(|v| v==answer)) {
            return Err(Error::Invalid);
        }
        let body = match self.kind {
            Backend::Codex => json!({"id":held.wire_id,"result":answer}),
            Backend::Acp => json!({"jsonrpc":"2.0","id":held.wire_id,"result":answer}),
            Backend::Claude => json!({"type":"control_response","response":{
                "subtype":"success","request_id":held.wire_id,"response":answer}}),
            Backend::Pi => answer,
            Backend::Waing => return Err(Error::Unsupported),
        };
        let mut line = serde_json::to_vec(&body).map_err(|_|Error::Invalid)?;
        if line.len() >= e.max_line_bytes { return Err(Error::FrameTooLarge); }
        line.push(b'\n');
        self.cancel(e,&p.id)?;
        Ok(line)
    }
}

use super::{approval::Decisions,structured::Channel};
use std::sync::{Arc,Mutex,Weak};
use waing_core::{Cursor,EventStream,OperationId,Receipt};

/// The reader loses access when the bound session closes. It can register
/// or withdraw a prompt, never approve one.
#[derive(Clone)]
pub struct Reader(Weak<Mutex<Requests>>);

impl Reader {
    pub fn receive(&self,e:&Endpoint,turn:&str,record:&Value)->Result<String,Error> {
        self.0.upgrade().ok_or(Error::Closed)?.lock().map_err(|_|Error::Closed)?
            .receive(e,turn,record)
    }
    pub fn cancel(&self,e:&Endpoint,key:&str)->Result<(),Error> {
        self.0.upgrade().ok_or(Error::Closed)?.lock().map_err(|_|Error::Closed)?
            .cancel(e,key)
    }
    pub fn end_turn(&self,e:&Endpoint,turn:&str)->Result<(),Error> {
        self.0.upgrade().ok_or(Error::Closed)?.lock().map_err(|_|Error::Closed)?
            .end_turn(e,turn)
    }
}

/// Wrap the authenticated channel before returning it to bind_agent_channel.
/// The writer must compare endpoint and active turn under its transport lock
/// before sending. It must never retry an ambiguous write.
pub struct WithRequests<C,W> {
    channel:C,
    requests:Arc<Mutex<Requests>>,
    write:W,
}

impl<C:Channel,W:FnMut(&mut C,&Endpoint,&str,&[u8])->Result<(),Error>> WithRequests<C,W> {
    pub fn new(channel:C,write:W)->Result<(Self,Reader),Error> {
        let requests=Arc::new(Mutex::new(Requests::new(channel.endpoint()?)?));
        let reader=Reader(Arc::downgrade(&requests));
        Ok((Self{channel,requests,write},reader))
    }
}

impl<C:Channel,W> Channel for WithRequests<C,W> {
    fn endpoint(&self)->Result<Endpoint,Error> {
        let e=self.channel.endpoint()?;
        self.requests.lock().map_err(|_|Error::Closed)?.check(&e)?;
        Ok(e)
    }
    fn active_turn(&self,e:&Endpoint)->Result<Option<String>,Error> {
        self.channel.active_turn(e)
    }
    fn submit(&mut self,e:&Endpoint,id:&OperationId,turn:Option<&str>,line:&[u8])->Result<Receipt,Error> {
        self.channel.submit(e,id,turn,line)
    }
    #[cfg(feature="google")]
    fn lookup_answer(&self,e:&Endpoint,id:&OperationId)->Result<waing_core::OperationState,Error> {
        if self.endpoint()?!=*e {return Err(Error::Fenced);}
        self.channel.lookup_answer(e,id)
    }
    fn events(&mut self,e:&Endpoint,after:Cursor)->Result<EventStream,Error> {
        self.channel.events(e,after)
    }
}

impl<C:Channel,W:FnMut(&mut C,&Endpoint,&str,&[u8])->Result<(),Error>> Decisions for WithRequests<C,W> {
    fn pending(&self,e:&Endpoint,key:&str)->Result<Pending,Error> {
        self.requests.lock().map_err(|_|Error::Closed)?.pending(e,key)
    }
    fn answer(&mut self,e:&Endpoint,p:&Pending,answer:Value)->Result<(),Error> {
        if self.endpoint()?!=*e {return Err(Error::Fenced);}
        let turn=self.active_turn(e)?.ok_or(Error::Fenced)?;
        let line=self.requests.lock().map_err(|_|Error::Closed)?.take(e,&turn,p,answer)?;
        (self.write)(&mut self.channel,e,&turn,&line)
    }
}

/// A host-owned authenticated connection. Register inbound prompts,
/// withdrawals and turn ends with this reader. Under the write lock, recheck
/// both the endpoint and active turn before sending the answer exactly once.
pub trait RequestChannel:Channel {
    fn attach_reader(&mut self,endpoint:&Endpoint,reader:Reader)->Result<(),Error>;
    fn write_answer(&mut self,endpoint:&Endpoint,turn:&str,line:&[u8])->Result<(),Error>;
}

pub type Attached<C> = WithRequests<C,fn(&mut C,&Endpoint,&str,&[u8])->Result<(),Error>>;

pub(super) fn attach<C:RequestChannel>(channel:C)->Result<Attached<C>,Error> {
    let writer:fn(&mut C,&Endpoint,&str,&[u8])->Result<(),Error>=C::write_answer;
    let (mut link,reader)=WithRequests::new(channel,writer)?;
    let endpoint=link.endpoint()?;
    link.channel.attach_reader(&endpoint,reader)?;
    if link.endpoint()?!=endpoint {return Err(Error::Fenced);}
    Ok(link)
}

impl crate::Host {
    /// The opener supplies a private channel with input paused until
    /// attach_reader. A failed bind drops the only strong request registry.
    pub fn bind_request_channel<'a,C:RequestChannel>(&'a self,registry:&'a dyn super::bound::Registry,
        scope:crate::turns::Scope,launch:&crate::identity::BotLaunch,generation:u64,
        open:impl FnOnce(&crate::identity::BotLaunch,&waing_core::SessionKey)->Result<C,Error>)
        ->Result<super::bound::BoundSession<'a,super::structured::Structured<Attached<C>>>,
            super::bound::Refusal<Error>> {
        self.bind_agent_channel(registry,scope,launch,generation,|launch,key| {
            let channel=open(launch,key)?;
            let endpoint=channel.endpoint()?;
            endpoint.validate_binding(launch,key)?;
            let link=attach(channel)?;
            if link.endpoint()?!=endpoint {return Err(Error::Fenced);}
            Ok(link)
        })
    }
}
