//! One approved chat and remote endpoint. The transport and operation policy
//! come from the trusted host, never from server config or a model argument.
use super::*;
use sha2::{Digest,Sha256};
use std::sync::{Arc,atomic::{AtomicBool,Ordering}};
use waing_connectors::mcp::proxy::{Answer,ControlledExchange,RemoteClient};

struct Binding {
    host:Host,
    launch:Launch,
    name:String,
    url:String,
}
impl Binding {
    fn catalog(&self)->BotMcp<'_>{
        BotMcp{host:&self.host,scope:&self.launch.scope,read_only:false}
    }
    fn live(&self)->bool {
        matches!(self.catalog().connect(&self.launch,&self.name),
            Ok(Endpoint::Http(url)) if url==self.url)
    }
}

pub struct RemoteSession {
    binding:Arc<Binding>,
    client:RemoteClient,
    closed:bool,
    permission:Box<dyn Fn(&Connection)->Result<bool>+Send+Sync>,
}

impl BotMcp<'_> {
    pub fn remote(&self,launch:Launch,name:&str,exchange:ControlledExchange,
        authorize:impl FnMut(&Value)->bool+Send+'static)->Result<RemoteSession>{
        let Endpoint::Http(url)=self.connect(&launch,name)? else {return Err(denied());};
        if !url.starts_with("https://") {return Err(denied());}
        let binding=Arc::new(Binding{host:self.host.clone(),launch,name:name.to_owned(),url});
        let weak=Arc::downgrade(&binding);
        let guarded:ControlledExchange=Arc::new(move|endpoint,headers,body,stop|{
            let live=||weak.upgrade().is_some_and(|b|endpoint==b.url && b.live());
            if stop() || !live() {return None;}
            let response=exchange(endpoint,headers,body,&|| stop() || !live())?;
            if stop() || !live() {return None;}
            Some(response)
        });
        let client=RemoteClient::new_controlled(name,&binding.url,Some(60_000),guarded,authorize)
            .map_err(|_|invalid())?;
        Ok(RemoteSession{binding,client,closed:false,permission:Box::new(|_|Ok(true))})
    }
}

impl RemoteSession {
    pub(crate) fn with_permission(mut self,check:impl Fn(&Connection)->Result<bool>+Send+Sync+'static)->Self{
        self.permission=Box::new(check);
        self
    }
    pub fn close(&mut self){
        self.closed=true;
        self.client.close();
    }
    /// Receipt rows contain no request parameters, response body or transport
    /// headers. A previously dispatched operation is never sent again.
    pub fn call(&mut self,op:&str,request:&Value,abort:&AtomicBool)->Result<Answer>{
        if op.len()!=32 || !op.bytes().all(|b|b.is_ascii_digit()||(b'a'..=b'f').contains(&b))
            || request["server"]!=self.binding.name || request.as_object().is_none()
            || !request["operation"].is_string() {return Err(invalid());}
        if self.closed || abort.load(Ordering::SeqCst) || !self.binding.live(){
            self.close();
            return Err(denied());
        }
        let b=&self.binding;
        let s=&b.launch.scope;
        let digest=format!("{:x}",Sha256::digest(waing_bots_wire::canonical(request).as_bytes()));
        b.catalog().tx(|t|{
            t.execute_batch("CREATE TABLE IF NOT EXISTS bot_connector_receipts(
                bot TEXT,session TEXT,op TEXT,digest TEXT NOT NULL,state TEXT NOT NULL,
                PRIMARY KEY(bot,session,op))").map_err(db)?;
            if !(self.permission)(t)? || b.catalog().snapshot(t,&b.launch.agent)?!=b.launch {return Err(denied());}
            let n=t.execute("INSERT OR IGNORE INTO bot_connector_receipts VALUES(?,?,?,?,'pending')",
                params![s.bot,s.session,op,digest]).map_err(db)?;
            if n==0 {
                let (saved,state):(String,String)=t.query_row(
                    "SELECT digest,state FROM bot_connector_receipts WHERE bot=? AND session=? AND op=?",
                    params![s.bot,s.session,op],|r|Ok((r.get(0)?,r.get(1)?))).map_err(db)?;
                return Err(fault(if saved!=digest {"operation_conflict"} else if state=="pending" {
                    "recovery_required"
                } else {"operation_settled"}));
            }
            Ok(())
        })?;
        let answer=self.client.call(request,abort);
        let released=b.catalog().tx(|t|{
            let live=!abort.load(Ordering::SeqCst) && (self.permission)(t)? && b.catalog().snapshot(t,&b.launch.agent)?==b.launch;
            // An error without a tool result can follow a committed effect.
            // Keep its intent pending even if access was withdrawn mid-flight.
            let state=if request["operation"]=="tools.call" && !answer.tool_result_received() {
                "pending"
            } else if !live {"withdrawn"} else if answer.is_error {"error"} else {"settled"};
            if t.execute("UPDATE bot_connector_receipts SET state=? WHERE bot=? AND session=? AND op=?
                AND digest=? AND state='pending'",params![state,s.bot,s.session,op,digest]).map_err(db)?!=1 {
                return Err(denied());
            }
            Ok(live)
        })?;
        if !released {self.close();return Err(denied());}
        Ok(answer)
    }
}
