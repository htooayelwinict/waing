use super::*;
use crate::identity::BotLaunch;
use waing_core::{SessionKey, SessionId};

fn endpoint() -> Endpoint {
    Endpoint {
        key: SessionKey { id: SessionId::new("home").unwrap(), generation: 1 },
        launch: BotLaunch { agent: "codex".into(), ..Default::default() },
        provider_session: "thread".into(), generation: 1, image_budget: 0,
        max_line_bytes: 4096, live_steering: false, cancellation: true,
    }
}

#[test]
fn decisions_preserve_rpc_id_type_and_cannot_be_replayed() {
    let e = endpoint();
    let mut q = Requests::new(e.clone()).unwrap();
    let frame = json!({"id":7,"method":"item/fileChange/requestApproval",
        "params":{"threadId":"thread","turnId":"turn","itemId":"change"}});
    let id = q.receive(&e, "turn", &frame).unwrap();
    let mut string_id = frame.clone();
    string_id["id"] = json!("7");
    let second = q.receive(&e, "turn", &string_id).unwrap();
    assert_ne!(id, second);
    let p = q.pending(&e, &id).unwrap();
    let mut changed = p.clone();
    changed.parameters["itemId"] = json!("replacement");
    assert!(q.take(&e, "turn", &changed, json!({"decision":"accept"})).is_err());
    assert!(q.take(&e, "turn", &p, json!({"decision":"acceptForSession"})).is_err());
    let line = q.take(&e, "turn", &p, json!({"decision":"accept"})).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), json!({"id":7,"result":{"decision":"accept"}}));
    assert_eq!(line.last(), Some(&b'\n'));
    assert!(q.pending(&e, &id).is_err());
    assert!(q.receive(&e, "turn", &frame).is_err());
}

#[test]
fn cancelled_requests_and_replaced_connections_cannot_answer() {
    let mut e = endpoint();
    e.launch.agent = "pi".into();
    let mut q = Requests::new(e.clone()).unwrap();
    let frame = json!({"type":"extension_ui_request","method":"confirm","id":"question","message":"continue?"});
    let id = q.receive(&e, "turn", &frame).unwrap();
    let mut other = e.clone();
    other.generation += 1;
    assert!(q.pending(&other, &id).is_err());
    q.end_turn(&e, "turn").unwrap();
    assert!(q.pending(&e, &id).is_err());
}

#[test]
fn acp_allow_once_is_selected_and_allow_always_is_never_projected() {
    let mut e = endpoint();
    e.launch.agent = "acp".into();
    assert!(matches!(Requests::new(e.clone()), Err(Error::Unsupported)));
    e.launch.agent = "antigravity".into();
    let mut q = Requests::new(e.clone()).unwrap();
    let frame = json!({"jsonrpc":"2.0","id":9,"method":"session/request_permission","params":{
        "sessionId":"thread","toolCall":{"toolCallId":"call"},"options":[
            {"optionId":"once","kind":"allow_once"},{"optionId":"always","kind":"allow_always"}]}});
    let id = q.receive(&e, "turn", &frame).unwrap();
    let pending = q.pending(&e, &id).unwrap();
    let always = json!({"outcome":{"outcome":"selected","optionId":"always"}});
    assert!(matches!(q.take(&e, "turn", &pending, always), Err(Error::Invalid)));
    let line = q.take(&e, "turn", &pending, json!({"outcome":{"outcome":"selected","optionId":"once"}})).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), json!({"jsonrpc":"2.0","id":9,"result":{"outcome":{"outcome":"selected","optionId":"once"}}}));
    assert!(q.receive(&e, "turn", &frame).is_err(), "lost write replay must not reapprove");
}

#[test]
fn claude_control_response_preserves_exact_input_and_refuses_pressure() {
    let mut e = endpoint();
    e.launch.agent = "claude".into();
    let mut q = Requests::new(e.clone()).unwrap();
    let input = json!({"path":"a b","nested":{"exact":[1,true,null]}});
    let frame = json!({"type":"control_request","request_id":"request","request":{
        "subtype":"can_use_tool","tool_use_id":"tool","input":input}});
    let id = q.receive(&e, "turn", &frame).unwrap();
    let pending = q.pending(&e, &id).unwrap();
    let answer = json!({"behavior":"allow","updatedInput":input,"toolUseID":"tool"});
    let line = q.take(&e, "turn", &pending, answer.clone()).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&line).unwrap(), json!({"type":"control_response","response":{"subtype":"success","request_id":"request","response":answer}}));
    let mut tight = e.clone();
    tight.max_line_bytes = 32;
    let mut pressured = Requests::new(tight.clone()).unwrap();
    assert!(pressured.receive(&tight, "turn", &frame).is_err());
}

#[test]
fn attached_reader_is_bound_to_the_channel_and_retires_with_it() {
    struct Link(Endpoint,Option<Reader>);
    impl Channel for Link {
        fn endpoint(&self)->Result<Endpoint,Error>{Ok(self.0.clone())}
        fn active_turn(&self,_:&Endpoint)->Result<Option<String>,Error>{Ok(Some("turn".into()))}
        fn submit(&mut self,_:&Endpoint,_:&OperationId,_:Option<&str>,_:&[u8])->Result<Receipt,Error>{
            panic!("permission traffic must not submit a turn")
        }
        fn events(&mut self,_:&Endpoint,_:Cursor)->Result<EventStream,Error>{Err(Error::Unsupported)}
    }
    impl RequestChannel for Link {
        fn attach_reader(&mut self,e:&Endpoint,reader:Reader)->Result<(),Error>{
            if e!=&self.0 {return Err(Error::Fenced);}
            self.1=Some(reader);
            Ok(())
        }
        fn write_answer(&mut self,e:&Endpoint,turn:&str,line:&[u8])->Result<(),Error>{
            assert!(e==&self.0);
            assert_eq!(turn,"turn");
            assert_eq!(serde_json::from_slice::<Value>(line).unwrap()["id"],7);
            Err(Error::Unavailable)
        }
    }
    let e=endpoint();
    let mut link=attach(Link(e.clone(),None)).unwrap();
    let reader=link.channel.1.clone().unwrap();
    let frame=json!({"id":7,"method":"item/fileChange/requestApproval",
        "params":{"threadId":"thread","turnId":"turn","itemId":"change"}});
    let key=reader.receive(&e,"turn",&frame).unwrap();
    let p=link.pending(&e,&key).unwrap();
    let answer=response(Backend::Codex,&p,true).unwrap();
    assert!(matches!(link.answer(&e,&p,answer),Err(Error::Unavailable)));
    assert!(link.pending(&e,&key).is_err());
    drop(link);
    assert!(matches!(reader.end_turn(&e,"turn"),Err(Error::Closed)));
}

#[test]
fn every_reference_agent_keeps_its_backend_wire_and_one_use_answer_contract() {
    use crate::session_adapter::{frames, registry};

    fn line(frame: frames::Frame, backend: Backend) -> Value {
        let bytes = frame.line(backend, "outbound-id", 4096).unwrap();
        assert_eq!(bytes.last(), Some(&b'\n'));
        serde_json::from_slice(&bytes).unwrap()
    }
    fn request(backend: Backend) -> Value {
        match backend {
            Backend::Codex => json!({"id":41,"method":"item/fileChange/requestApproval","params":{
                "threadId":"thread","turnId":"turn","itemId":"file"}}),
            Backend::Pi => json!({"type":"extension_ui_request","method":"confirm","id":"pi-wire","message":"continue?"}),
            Backend::Claude => json!({"type":"control_request","request_id":"claude-wire","request":{
                "subtype":"can_use_tool","tool_use_id":"tool","input":{"path":"safe"}}}),
            Backend::Acp => json!({"jsonrpc":"2.0","id":"acp-wire","method":"session/request_permission","params":{
                "sessionId":"thread","toolCall":{"toolCallId":"call"},"options":[
                    {"optionId":"once","kind":"allow_once"},{"optionId":"always","kind":"allow_always"}]}}),
            Backend::Waing => unreachable!(),
        }
    }
    fn unsupported(backend: Backend) -> Value {
        match backend {
            Backend::Codex => json!({"id":42,"method":"item/unknown","params":{
                "threadId":"thread","turnId":"turn"}}),
            Backend::Pi => json!({"type":"extension_ui_request","method":"unknown","id":"pi-unsupported"}),
            Backend::Claude => json!({"type":"control_request","request_id":"claude-unsupported","request":{
                "subtype":"unknown"}}),
            Backend::Acp => json!({"jsonrpc":"2.0","id":"acp-unsupported","method":"unknown","params":{"sessionId":"thread"}}),
            Backend::Waing => unreachable!(),
        }
    }
    fn expected_answer(backend: Backend) -> Value {
        match backend {
            Backend::Codex => json!({"id":41,"result":{"decision":"accept"}}),
            Backend::Pi => json!({"type":"extension_ui_response","id":"pi-wire","confirmed":true}),
            Backend::Claude => json!({"type":"control_response","response":{"subtype":"success",
                "request_id":"claude-wire","response":{"behavior":"allow","updatedInput":{"path":"safe"},"toolUseID":"tool"}}}),
            Backend::Acp => json!({"jsonrpc":"2.0","id":"acp-wire","result":{
                "outcome":{"outcome":"selected","optionId":"once"}}}),
            Backend::Waing => unreachable!(),
        }
    }

    for &agent in crate::session_adapter::AGENTS {
        let backend = match agent {
            "claude" => Backend::Claude,
            "codex" => Backend::Codex,
            "pi" => Backend::Pi,
            _ => Backend::Acp,
        };
        assert_eq!(registry::backend(agent), Some(backend), "{agent}");
        let mut endpoint = endpoint();
        endpoint.launch.agent = agent.into();
        let prompt = line(frames::prompt(backend, "thread", "prompt-id", "reference prompt", None).unwrap(), backend);
        let expected_prompt = match backend {
            Backend::Codex => json!({"id":"outbound-id","method":"turn/start","params":{
                "threadId":"thread","clientUserMessageId":"prompt-id","input":[{"type":"text","text":"reference prompt"}]}}),
            Backend::Pi => json!({"type":"prompt","id":"outbound-id","message":"reference prompt","images":[],"streamingBehavior":"followUp"}),
            Backend::Claude => json!({"type":"user","uuid":"prompt-id","message":{"role":"user",
                "content":[{"type":"text","text":"reference prompt"}]},"parent_tool_use_id":null,"session_id":"thread"}),
            Backend::Acp => json!({"jsonrpc":"2.0","id":"outbound-id","method":"session/prompt","params":{
                "sessionId":"thread","prompt":[{"type":"text","text":"reference prompt"}]}}),
            Backend::Waing => unreachable!(),
        };
        assert_eq!(prompt, expected_prompt, "{agent}");
        let cancelled = frames::cancel(backend, "thread", "turn");
        match backend {
            Backend::Claude => assert!(cancelled.is_none(), "{agent}"),
            Backend::Codex => assert_eq!(line(cancelled.unwrap(), backend), json!({"id":"outbound-id",
                "method":"turn/interrupt","params":{"threadId":"thread","turnId":"turn"}})),
            Backend::Pi => assert_eq!(line(cancelled.unwrap(), backend), json!({"type":"abort","id":"outbound-id"})),
            Backend::Acp => assert_eq!(line(cancelled.unwrap(), backend), json!({"jsonrpc":"2.0",
                "method":"session/cancel","params":{"sessionId":"thread"}})),
            Backend::Waing => unreachable!(),
        }

        let mut requests = Requests::new(endpoint.clone()).unwrap();
        let record = request(backend);
        let key = requests.receive(&endpoint, "turn", &record).unwrap();
        let pending = requests.pending(&endpoint, &key).unwrap();
        let answer = response(backend, &pending, true).unwrap();
        let written = requests.take(&endpoint, "turn", &pending, answer).unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&written).unwrap(), expected_answer(backend), "{agent}");
        assert!(requests.take(&endpoint, "turn", &pending, json!({})).is_err(), "{agent}");
        assert!(requests.receive(&endpoint, "turn", &record).is_err(), "{agent}");
        assert!(requests.receive(&endpoint, "turn", &unsupported(backend)).is_err(), "{agent}");

        let mut wrong_session = request(backend);
        if matches!(backend, Backend::Codex) {
            wrong_session["params"]["threadId"] = json!("replacement");
        }
        if matches!(backend, Backend::Acp) {
            wrong_session["params"]["sessionId"] = json!("replacement");
        }
        if matches!(backend, Backend::Codex | Backend::Acp) {
            assert!(requests.receive(&endpoint, "turn", &wrong_session).is_err(), "{agent}");
        }
    }
}
