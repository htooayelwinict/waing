use super::*;
use super::super::{approval::{Decisions,response},registry::Backend};
use serde_json::json;
use waing_core::{SessionId,SessionKey};

struct Link {
    endpoint:Endpoint,
    turn:Option<String>,
    sent:Vec<u8>,
    fail:bool,
}

impl Channel for Link {
    fn endpoint(&self)->Result<Endpoint,Error>{Ok(self.endpoint.clone())}
    fn active_turn(&self,_:&Endpoint)->Result<Option<String>,Error>{Ok(self.turn.clone())}
    fn submit(&mut self,_:&Endpoint,_:&OperationId,_:Option<&str>,_:&[u8])->Result<Receipt,Error>{
        panic!("answers cannot start a turn")
    }
    fn events(&mut self,_:&Endpoint,_:Cursor)->Result<EventStream,Error>{Err(Error::Unsupported)}
}

impl Write for Link {
    fn write(&mut self,line:&[u8])->std::io::Result<usize> {
        self.sent.extend_from_slice(line);
        Ok(line.len())
    }
    fn flush(&mut self)->std::io::Result<()> {
        if self.fail {Err(std::io::ErrorKind::BrokenPipe.into())} else {Ok(())}
    }
}

fn link()->Link {
    Link {endpoint:Endpoint {
        key:SessionKey {id:SessionId::new("home").unwrap(),generation:1},
        launch:BotLaunch{agent:"codex".into(),..Default::default()},
        provider_session:"thread".into(),generation:1,image_budget:0,max_line_bytes:4096,
        live_steering:true,cancellation:true,
    },turn:Some("turn".into()),sent:vec![],fail:false}
}

#[test]
fn relay_uses_only_the_current_turn_and_retires_the_reader_after_disconnect() {
    let (relay,input)=Relay::pair(link()).unwrap();
    let endpoint=relay.endpoint().unwrap();
    let state=relay.state.clone();
    let mut attached=super::super::requests::attach(relay).unwrap();
    let frame=json!({"id":4,"method":"item/fileChange/requestApproval",
        "params":{"threadId":"thread","turnId":"turn","itemId":"change"}});
    assert_eq!(input.receive("wrong",&frame),Err(Error::Fenced));
    let key=input.receive("turn",&frame).unwrap();
    let pending=attached.pending(&endpoint,&key).unwrap();
    let answer=response(Backend::Codex,&pending,true).unwrap();
    input.cancel(&key).unwrap();
    assert!(attached.answer(&endpoint,&pending,answer).is_err());
    assert!(state.lock().unwrap().channel.sent.is_empty());
    let mut next=frame;
    next["id"]=json!(5);
    let key=input.receive("turn",&next).unwrap();
    let pending=attached.pending(&endpoint,&key).unwrap();
    state.lock().unwrap().channel.fail=true;
    let answer=response(Backend::Codex,&pending,false).unwrap();
    assert_eq!(attached.answer(&endpoint,&pending,answer),Err(Error::Unavailable));
    assert!(attached.endpoint().is_err());
    let sent=state.lock().unwrap().channel.sent.clone();
    assert_eq!(serde_json::from_slice::<Value>(&sent).unwrap(),json!({"id":5,"result":{"decision":"decline"}}));
    drop(attached);
    drop(state);
    assert_eq!(input.cancel(&key),Err(Error::Closed));
}

#[test]
fn endpoint_replacement_cannot_receive_an_old_answer() {
    let (mut relay,_)=Relay::pair(link()).unwrap();
    let e=relay.endpoint().unwrap();
    relay.state.lock().unwrap().channel.endpoint.generation+=1;
    assert_eq!(relay.write_answer(&e,"turn",b"{}\n"),Err(Error::Fenced));
    assert!(relay.state.lock().unwrap().channel.sent.is_empty());
}
