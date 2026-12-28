//! Attach Orca-style permission traffic to an already authenticated, journaled
//! channel. The embedding owns process launch and authentication. Its writer
//! must use bounded I/O and must not call back into the reader synchronously.
use super::{approval::id,bound::{BoundSession,Refusal,Registry},
    requests::{Attached,Reader,RequestChannel},structured::{Channel,Endpoint,Structured}};
use crate::{Host,identity::BotLaunch,turns::Scope};
use serde_json::Value;
use std::{io::Write,sync::{Arc,Mutex,MutexGuard,Weak}};
use waing_core::{Cursor,Error,EventStream,OperationId,Receipt,SessionKey};

#[cfg(test)]
mod tests;

struct State<C> {
    channel:C,
    endpoint:Endpoint,
    reader:Option<Reader>,
    closed:bool,
}

impl<C:Channel> State<C> {
    fn check(&self,e:&Endpoint)->Result<(),Error> {
        if self.closed {return Err(Error::Closed);}
        if self.endpoint!=*e || self.channel.endpoint()?!=*e {return Err(Error::Fenced);}
        Ok(())
    }

    fn require_turn(&self,turn:&str)->Result<(),Error> {
        if !id(turn) || self.channel.active_turn(&self.endpoint)?.as_deref()!=Some(turn) {
            return Err(Error::Fenced);
        }
        Ok(())
    }
}

/// The session alone holds the transport. A retained inbound callback neither
/// keeps the writer alive nor gains permission to write a decision.
pub struct Relay<C> {state:Arc<Mutex<State<C>>>}
pub struct RelayInput<C>(Weak<Mutex<State<C>>>);

impl<C:Channel> RelayInput<C> {
    fn read<T>(&self,apply:impl FnOnce(&State<C>,&Reader)->Result<T,Error>)->Result<T,Error> {
        let state=self.0.upgrade().ok_or(Error::Closed)?;
        let guard=state.lock().map_err(|_|Error::Closed)?;
        guard.check(&guard.endpoint)?;
        apply(&guard,guard.reader.as_ref().ok_or(Error::Closed)?)
    }

    pub fn receive(&self,turn:&str,record:&Value)->Result<String,Error> {
        self.read(|s,r| {
            s.require_turn(turn)?;
            r.receive(&s.endpoint,turn,record)
        })
    }

    pub fn cancel(&self,key:&str)->Result<(),Error> {
        self.read(|s,r|r.cancel(&s.endpoint,key))
    }

    pub fn end_turn(&self,turn:&str)->Result<(),Error> {
        self.read(|s,r|r.end_turn(&s.endpoint,turn))
    }

    pub fn disconnect(&self) {
        if let Some(state)=self.0.upgrade() && let Ok(mut guard)=state.lock() {
            guard.closed=true;
            guard.reader=None;
        }
    }
}

impl<C:Channel> Relay<C> {
    fn pair(channel:C)->Result<(Self,RelayInput<C>),Error> {
        let endpoint=channel.endpoint()?;
        let state=Arc::new(Mutex::new(State {channel,endpoint,reader:None,closed:false}));
        let input=RelayInput(Arc::downgrade(&state));
        Ok((Self{state},input))
    }

    fn lock(&self,e:&Endpoint)->Result<MutexGuard<'_,State<C>>,Error> {
        let guard=self.state.lock().map_err(|_|Error::Closed)?;
        guard.check(e)?;
        Ok(guard)
    }
}

impl<C:Channel> Channel for Relay<C> {
    fn endpoint(&self)->Result<Endpoint,Error> {
        let state=self.state.lock().map_err(|_|Error::Closed)?;
        state.check(&state.endpoint)?;
        Ok(state.endpoint.clone())
    }

    fn active_turn(&self,e:&Endpoint)->Result<Option<String>,Error> {
        self.lock(e)?.channel.active_turn(e)
    }

    fn submit(&mut self,e:&Endpoint,op:&OperationId,turn:Option<&str>,line:&[u8])->Result<Receipt,Error> {
        let mut state=self.lock(e)?;
        if let Some(turn)=turn {state.require_turn(turn)?;}
        state.channel.submit(e,op,turn,line)
    }

    fn events(&mut self,e:&Endpoint,after:Cursor)->Result<EventStream,Error> {
        self.lock(e)?.channel.events(e,after)
    }

    #[cfg(feature="google")]
    fn lookup_answer(&self,e:&Endpoint,op:&OperationId)->Result<waing_core::OperationState,Error> {
        self.lock(e)?.channel.lookup_answer(e,op)
    }
}

impl<C:Channel+Write> RequestChannel for Relay<C> {
    fn attach_reader(&mut self,e:&Endpoint,reader:Reader)->Result<(),Error> {
        let mut state=self.lock(e)?;
        if state.reader.is_some() {return Err(Error::AlreadyExists);}
        state.reader=Some(reader);
        Ok(())
    }

    fn write_answer(&mut self,e:&Endpoint,turn:&str,line:&[u8])->Result<(),Error> {
        let mut state=self.lock(e)?;
        state.require_turn(turn)?;
        if line.len()>e.max_line_bytes || !line.ends_with(b"\n") || line[..line.len()-1].contains(&b'\n') {
            return Err(Error::Invalid);
        }
        // Once a partial line might be visible, fence the entire connection.
        if state.channel.write_all(line).and_then(|_|state.channel.flush()).is_err() {
            state.closed=true;
            return Err(Error::Unavailable);
        }
        Ok(())
    }
}

pub type RelaySession<'a,C> = BoundSession<'a,Structured<Attached<Relay<C>>>>;

impl Host {
    pub fn bind_agent_relay<'a,C:Channel+Write>(&'a self,registry:&'a dyn Registry,scope:Scope,
        launch:&BotLaunch,generation:u64,open:impl FnOnce(&BotLaunch,&SessionKey)->Result<C,Error>)
        ->Result<(RelaySession<'a,C>,RelayInput<C>),Refusal<Error>> {
        let mut input=None;
        let session=self.bind_request_channel(registry,scope,launch,generation,|launch,key| {
            let (relay,reader)=Relay::pair(open(launch,key)?)?;
            input=Some(reader);
            Ok(relay)
        })?;
        Ok((session,input.ok_or(Refusal::Revoked)?))
    }
}
