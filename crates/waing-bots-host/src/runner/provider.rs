//! Keep the private exchange responsive during a potentially long model stream.
use serde_json::{Value, json};
use std::{collections::HashSet, sync::{Arc, Mutex, mpsc}, thread};
use waing_core::{Error, Handle, Receipt, TurnRequest, runtime::Inbox};
use waing_host::openai::client::Client;

mod mail;
#[cfg(feature = "extensions")]
pub mod plugins;

struct Steering { actor:Value, operation:String, inbox:Inbox, ids:Mutex<HashSet<String>> }

pub struct Provider {
    #[cfg(feature = "extensions")]
    plugins: Option<Arc<plugins::ChatPlugins>>,
    client: Client,
    active: Option<thread::JoinHandle<Result<Receipt, Error>>>,
    callbacks: Option<Arc<mail::TurnTools>>,
    steer: Option<Arc<Steering>>,
}
impl Provider {
    pub fn new(client: impl Into<Client>) -> Self {
        Self {
            #[cfg(feature = "extensions")]
            plugins: None,
            client: client.into(),
            active: None,
            callbacks: None,
            steer: None,
        }
    }
    pub fn identity(&self) -> String {
        self.client.route()
    }
    pub fn supports_mail(&self) -> bool {
        matches!(&self.client, Client::OpenAi(_))
    }
    pub fn supports_board(&self) -> bool {
        matches!(&self.client, Client::OpenAi(_) | Client::Bedrock(_))
    }
    pub fn supports_owner_steer(&self) -> bool { self.callbacks.is_none() && matches!(&self.client, Client::OpenAi(_)) }
    pub fn callback(&self, body: &Value) -> Value {
        let live=||self.active.as_ref().is_some_and(|job|!job.is_finished());
        if let Some(tools)=&self.callbacks {
            if body["operation_id"]!=tools.operation || !live() {return json!({"error":"access_denied"});}
            return match body["method"].as_str() {
                Some(method) if method==tools.methods().0 && body.as_object().is_some_and(|m|m.len()==2)=>tools.poll(),
                Some(method) if method==tools.methods().1 && tools.answer(body)=>json!({"accepted":true}),
                _=>json!({"error":"access_denied"}),
            };
        }
        let Some(steering)=&self.steer else{return json!({"error":"access_denied"});};
        let id=body["steer_id"].as_str().filter(|id|id.len()==32&&id.bytes().all(|b|b.is_ascii_hexdigit()&&!b.is_ascii_uppercase()));
        let actor=&body["actor"];
        let valid=body.as_object().is_some_and(|m|m.len()==5) && *actor==steering.actor
            && body["method"]=="owner_steer" && body["operation_id"]==steering.operation
            && id.is_some() && body["text"].as_str().is_some_and(|text|!text.is_empty()&&text.len()<=16384)
            && actor["role"]=="owner"&&actor["person"]=="owner"&&actor["host"]=="local"&&actor["tenant"]=="local"&&actor["origin"]=="terminal";
        if !valid || !live(){return json!({"accepted":false});}
        let mut ids=match steering.ids.lock(){Ok(ids)=>ids,Err(_)=>return json!({"accepted":false})};
        if ids.len()>=32 || !ids.insert(id.unwrap().into()) {return json!({"accepted":false});}
        if steering.inbox.try_steer(body["text"].as_str().unwrap_or_default().to_owned()).is_err(){ids.remove(id.unwrap());return json!({"accepted":false});}
        json!({"accepted":true})
    }
    pub fn admit(
        &mut self,
        handle: &Handle,
        epoch: u64,
        request: TurnRequest,
        context: Value,
    ) -> Result<Receipt, Error> {
        self.start(handle,epoch,request,context,None)
    }
    pub fn admit_board(
        &mut self, handle: &Handle, epoch: u64, request: TurnRequest, context: Value, item: &str,
    ) -> Result<Receipt, Error> {
        let op = request.operation.as_str();
        if !self.supports_board() || context["request"]["operation_id"] != op
            || !waing_bots_wire::orchestration::board_assignment(&context["actor"], &context["request"], item)
        {
            return Err(Error::Invalid);
        }
        let tools = Arc::new(mail::TurnTools::board(op.into(), item.into()));
        self.start(handle, epoch, request, context, Some(tools))
    }
    pub fn admit_mail(
        &mut self, handle: &Handle, epoch: u64, request: TurnRequest, context: Value,
    ) -> Result<Receipt, Error> {
        let op = request.operation.as_str();
        let id = op.strip_prefix("mail-").filter(|s| s.len()==32
            && s.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).ok_or(Error::Invalid)?;
        let req = &context["request"];
        let payload: Value = serde_json::from_str(req["payload"].as_str().ok_or(Error::Invalid)?)
            .map_err(|_| Error::Invalid)?;
        if !self.supports_mail() || req["method"]!="submit" || req["turn_id"]!=op
            || req["operation_id"]!=op || payload["mail_tools"]!=true
            || payload["bot_mail"]["message_id"]!=id || context["actor"]["role"]!="owner"
        {
            return Err(Error::Invalid);
        }
        let tools = Arc::new(mail::TurnTools::new(op.into()));
        self.start(handle,epoch,request,context,Some(tools))
    }
    fn start(
        &mut self, handle: &Handle, epoch: u64, request: TurnRequest, context: Value,
        tools: Option<Arc<mail::TurnTools>>,
    ) -> Result<Receipt, Error> {
        if self.active.as_ref().is_some_and(|job| !job.is_finished()) {
            return Err(Error::QueueFull);
        }
        if let Some(job) = self.active.take() {
            // The session already recorded how that turn ended. This reply is only
            // about the new request.
            let _ = job.join();
        }
        let client = self.client.clone();
        self.callbacks = tools.clone();
        let ordinary=tools.is_none() && context["actor"]["role"]=="owner" && context["actor"]["person"]=="owner" && context["actor"]["host"]=="local" && context["actor"]["tenant"]=="local" && context["actor"]["origin"]=="terminal" && context["request"]["method"]=="submit" && context["request"]["operation_id"]==request.operation.as_str() && context["request"]["turn_id"]==request.operation.as_str() && request.operation.as_str().len()==32 && request.operation.as_str().bytes().all(|b|b.is_ascii_hexdigit()&&!b.is_ascii_uppercase());
        #[cfg(feature = "extensions")]
        let selected = match (&self.plugins, tools.is_none()) {
            (Some(p), true) if ordinary && p.permits(handle,epoch,&context) => Some(p.clone()),
            (Some(_), true) => return Err(Error::Revoked),
            _ => None,
        };
        let steering=if ordinary { match &self.client { Client::OpenAi(_)=>Some(Arc::new(Steering{actor:context["actor"].clone(),operation:request.operation.as_str().into(),inbox:Inbox::terminal(),ids:Mutex::new(HashSet::new())})), _=>None } } else {None};
        self.steer=steering.clone();
        let handle = handle.clone();
        let (tx, rx) = mpsc::channel();
        let job = thread::Builder::new()
            .spawn(move || {
                let started = |receipt: &Receipt| {
                    let _ = tx.send(receipt.clone());
                };
                #[cfg(feature = "extensions")]
                if let Some(p) = selected {
                    let Client::OpenAi(model) = client else { return Err(Error::Invalid) };
                    let definitions = p.tools().definitions();
                    if definitions.is_empty() { return Err(Error::Revoked); }
                    let model = model.with_tools(definitions)?;
                    let mut driver = waing_core::runtime::Driver::new(&model, p.tools());
                    driver.allow_images = true;
                    driver.max_retries = model.max_retries().into();
                    driver.inbox = steering.as_ref().map(|s| &s.inbox);
                    return driver.run_notifying_for_reply(&handle,epoch,request,Some(context),started);
                }
                let Some(tools) = tools else {
                    if let (Client::OpenAi(model),Some(steering))=(&client,steering) {
                        return model.run_notifying_with_inbox(&handle,epoch,request,Some(context),started,&steering.inbox);
                    }
                    return client.run_notifying(&handle, epoch, request, Some(context), started);
                };
                if let Client::Bedrock(model) = &client {
                    if !tools.is_board() { return Err(Error::Invalid); }
                    let model = model.clone().with_tools(tools.definitions())?;
                    let mut driver = waing_core::runtime::Driver::new(&model, tools.as_ref());
                    driver.max_retries = 0;
                    return driver.run_notifying_for_reply(&handle, epoch, request, Some(context), started);
                }
                let Client::OpenAi(model) = client else { return Err(Error::Invalid) };
                let model = model.with_tools(tools.definitions())?;
                let mut driver = waing_core::runtime::Driver::new(&model,tools.as_ref());
                driver.allow_images = true;
                driver.max_retries = model.max_retries().into();
                driver.run_notifying_for_reply(&handle,epoch,request,Some(context),started)
            })
            .map_err(|_| Error::Unavailable)?;
        match rx.recv() {
            Ok(receipt) => {
                self.active = Some(job);
                Ok(receipt)
            }
            Err(_) => job.join().map_err(|_| Error::Unavailable)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::{Read, Write},
        net::TcpListener,
        sync::atomic::{AtomicBool, Ordering::SeqCst},
        time::{Duration, Instant},
    };
    use waing_core::{
        Config, OperationId, OperationState, Owner, SessionId, SessionKey, SessionSpec, Turn,
    };
    use waing_host::openai::OpenAi;

    #[test]
    fn bedrock_board_does_not_enable_mail_or_steering() {
        let model = waing_host::openai::Bedrock::new("global.xai.grok-4.7", "us-east-1", "test-only").unwrap();
        let mut provider = Provider::new(model);
        assert!(provider.supports_board());
        assert!(!provider.supports_mail());
        assert!(!provider.supports_owner_steer());
        assert!(matches!(
            provider.admit_board(&handle(), 1, prompt("bad"), json!({}), "unassigned"),
            Err(Error::Invalid)
        ));
    }

    /// Announces each request, then answers it once told to.
    struct Server {
        port: u16,
        asked: mpsc::Receiver<String>,
        release: mpsc::Sender<()>,
        job: thread::JoinHandle<()>,
    }
    fn serve(texts: &'static [&'static str]) -> Server {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (release, held) = mpsc::channel();
        let (ask, asked) = mpsc::channel();
        let job = thread::spawn(move || {
            for text in texts {
                let (mut socket, _) = listener.accept().unwrap();
                let (mut head, mut byte) = (vec![], [0]);
                while !head.ends_with(b"\r\n\r\n") {
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let length = head
                    .lines()
                    .find_map(|l| l.strip_prefix("content-length: "))
                    .unwrap();
                let mut body = vec![0; length.parse().unwrap()];
                socket.read_exact(&mut body).unwrap();
                ask.send(String::from_utf8(body).unwrap()).unwrap();
                held.recv().unwrap();
                let part = json!([{"type":"output_text","text":text}]);
                let done = json!({"type":"response.completed","response":{"status":"completed",
                    "output":[{"type":"message","content":part}]}});
                // A cancelled turn has already hung up.
                let _ = write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\ndata: {}\n\ndata: {done}\n\n",
                    json!({"type":"response.output_text.delta","delta":text})
                );
            }
        });
        Server {
            port,
            asked,
            release,
            job,
        }
    }
    fn handle() -> Handle {
        Owner::open(Config {
            version: (1, 0),
            principal: "fixture".into(),
            policy_revision: 1,
            required: vec![],
        })
        .unwrap()
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("fixture").unwrap(),
            generation: 1,
        }))
        .unwrap()
    }
    fn id(name: &str) -> OperationId {
        OperationId::new(name).unwrap()
    }
    fn prompt(name: &str) -> TurnRequest {
        TurnRequest {
            operation: id(name),
            turn: Turn::Prompt {
                text: name.into(),
                images: vec![],
            },
        }
    }
    fn finish(provider: &Provider) {
        let end = Instant::now() + Duration::from_secs(10);
        while !provider.active.as_ref().unwrap().is_finished() {
            assert!(Instant::now() < end, "turn did not finish");
            thread::sleep(Duration::from_millis(5));
        }
    }
    /// The second turn must report itself, whatever happened to the first.
    fn second_turn(provider: &mut Provider, h: &Handle, epoch: u64, server: Server) {
        finish(provider);
        let receipt = provider.admit(h, epoch, prompt("two"), json!({})).unwrap();
        assert_eq!(receipt.operation, id("two"));
        assert!(server.asked.recv().unwrap().contains("two"));
        server.release.send(()).unwrap();
        finish(provider);
        let OperationState::Terminal { result, .. } = h.lookup(id("two")).unwrap() else {
            panic!("not settled")
        };
        let result: Value = serde_json::from_str(&result).unwrap();
        assert_eq!(result["result"], "second");
        assert_eq!(h.lookup(id("one")), Ok(OperationState::Uncertain));
        server.job.join().unwrap();
    }

    #[test]
    fn a_turn_that_lost_its_lease_does_not_fail_the_next_request() {
        let server = serve(&["first", "second"]);
        let h = handle();
        let mut provider = Provider::new(OpenAi::loopback("gpt-5.4", server.port).unwrap());
        let receipt = provider.admit(&h, 1, prompt("one"), json!({})).unwrap();
        assert_eq!(receipt.operation, id("one"));
        assert!(server.asked.recv().unwrap().contains("one"));
        h.attach_epoch(2).unwrap();
        server.release.send(()).unwrap();
        second_turn(&mut provider, &h, 2, server);
    }
    #[test]
    fn a_turn_that_panicked_does_not_fail_the_next_request() {
        // The loopback credential starts with "d", so this text is held back until
        // the end and reaches the observer outside the transport's own guard.
        let server = serve(&["d", "second"]);
        let h = handle();
        let first = AtomicBool::new(true);
        let client = OpenAi::loopback("gpt-5.4", server.port)
            .unwrap()
            .on_text(move |_| {
                if first.swap(false, SeqCst) {
                    panic!("synthetic")
                }
            });
        let mut provider = Provider::new(client);
        provider.admit(&h, 1, prompt("one"), json!({})).unwrap();
        assert!(server.asked.recv().unwrap().contains("one"));
        server.release.send(()).unwrap();
        second_turn(&mut provider, &h, 1, server);
    }
}
