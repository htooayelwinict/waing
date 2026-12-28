//! One request over an inherited, same-owner Unix socket. The launcher selects
//! the role before any request bytes are read. Neither role opens a listener.
use super::*;
use nix::{fcntl::{openat,OFlag},sys::stat::Mode,unistd::geteuid};
use std::{fs::File,io::{Read,Write},os::{fd::AsFd,unix::{fs::MetadataExt,net::UnixStream}},path::Path};
use subtle::ConstantTimeEq;

pub(crate) struct Vault<'a>(pub(crate) &'a Host);

fn name(slot:&str)->Result<String>{
    if slot.len()!=48 || !slot.bytes().all(|b|b.is_ascii_hexdigit() && !b.is_ascii_uppercase()){
        return Err(invalid());
    }
    Ok(format!("webhook-{slot}.key"))
}

fn random()->Result<String>{
    let mut bytes=[0u8;32];
    getrandom::fill(&mut bytes).map_err(|_|fault("storage_error"))?;
    Ok(bytes.iter().map(|b|format!("{b:02x}")).collect())
}

fn private(file:&File)->Result<()>{
    let m=file.metadata().map_err(|_|denied())?;
    if !m.is_file() || m.uid()!=geteuid().as_raw() || m.nlink()!=1 || m.mode()&0o7777!=0o600 {
        return Err(denied());
    }
    Ok(())
}

fn identity(file:&File)->Result<String>{
    private(file)?;
    let m=file.metadata().map_err(|_|denied())?;
    Ok(format!("{}:{}",m.dev(),m.ino()))
}

impl Vault<'_>{
    pub(super) fn write_slot(&self,slot:&str,material:Material<'_>)->Result<File>{
        let name=name(slot)?;
        let value=match material {
            Material::Access=>random()?,
            Material::Standard(Some(s)) if waing_bots_transport::webhook::valid_secret(s)=>s.to_owned(),
            Material::Standard(Some(_))=>return Err(invalid()),
            // 64 hex characters are also a complete, unpadded Base64 string.
            Material::Standard(None)=>format!("whsec_{}",random()?),
        };
        let flags=OFlag::O_WRONLY|OFlag::O_CREAT|OFlag::O_EXCL|OFlag::O_NOFOLLOW|OFlag::O_CLOEXEC;
        let mut file=File::from(openat(&*self.0.directory,name.as_str(),flags,Mode::from_bits_truncate(0o600))
            .map_err(|_|denied())?);
        private(&file)?;
        // A failed transaction can leave an unreferenced private slot. Never
        // overwrite a slot or refer to a key before both writes are durable.
        file.write_all(value.as_bytes()).and_then(|_|file.sync_all())
            .and_then(|_|self.0.directory.sync_all()).map_err(|_|fault("storage_error"))?;
        Ok(file)
    }

    fn pinned(&self,slot:&str)->Result<Option<File>>{
        let flags=OFlag::O_RDONLY|OFlag::O_NONBLOCK|OFlag::O_NOFOLLOW|OFlag::O_CLOEXEC;
        let fd=match openat(&*self.0.directory,name(slot)?.as_str(),flags,Mode::empty()){
            Ok(fd)=>fd,
            Err(nix::errno::Errno::ENOENT)=>return Ok(None),
            Err(_)=>return Err(denied()),
        };
        Ok(Some(File::from(fd)))
    }

    pub(super) fn enrolled_identity(&self,slot:&str,file:&File)->Result<String>{
        let current=self.pinned(slot)?.ok_or_else(denied)?;
        let id=identity(file)?;
        if identity(&current)?!=id{return Err(denied());}
        Ok(id)
    }
}

impl OwnerVault for Vault<'_>{
    fn create(&self,slot:&str,material:Material<'_>)->Result<()>{
        self.create_enrolled(slot,material).map(|_|())
    }

    fn create_enrolled(&self,slot:&str,material:Material<'_>)->Result<Option<String>>{
        let file=self.write_slot(slot,material)?;
        self.enrolled_identity(slot,&file).map(Some)
    }

    fn read(&self,slot:&str)->Result<String>{
        let flags=OFlag::O_RDONLY|OFlag::O_NONBLOCK|OFlag::O_NOFOLLOW|OFlag::O_CLOEXEC;
        let file=File::from(openat(&*self.0.directory,name(slot)?.as_str(),flags,Mode::empty())
            .map_err(|_|denied())?);
        private(&file)?;
        let mut value=String::new();
        file.take(1025).read_to_string(&mut value).map_err(|_|denied())?;
        if !(value.len()==64 && value.bytes().all(|b|b.is_ascii_hexdigit()))
            && !waing_bots_transport::webhook::valid_secret(&value){return Err(denied());}
        Ok(value)
    }

    fn authenticates(&self,slot:&str,supplied:&str)->Result<bool>{
        let saved=self.read(slot)?;
        Ok(saved.len()==64 && bool::from(saved.as_bytes().ct_eq(supplied.as_bytes())))
    }
}

// Commit expiration before unlink. A crash after unlink leaves an enrolled
// missing slot, which the next pass can acknowledge without deleting anything.
pub(super) fn retire(host:&Host,bot:&str,hook:&str,now:i64)->Result<usize>{
    use nix::unistd::{unlinkat,UnlinkatFlags};
    host.lifecycle(|t|{
        require_enabled(t,bot)?;
        schema(t)?;
        let exists:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_webhooks WHERE bot=? AND hook=?)",
            [bot,hook],|r|r.get(0)).map_err(db)?;
        if !exists{return Err(missing());}
        t.execute("UPDATE bot_webhooks SET previous=NULL,expires=NULL
            WHERE bot=? AND hook=? AND expires<=? AND previous IN
            (SELECT slot FROM bot_webhook_files WHERE bot=? AND hook=?)",
            params![bot,hook,now,bot,hook]).map_err(db)?;
        Ok(())
    })?;
    host.lifecycle(|t|{
        require_enabled(t,bot)?;
        // Obtain the writer lock before comparing references across all hooks.
        t.execute("DELETE FROM bot_webhook_files WHERE 0",[]).map_err(db)?;
        let mut q=t.prepare("SELECT slot,identity FROM bot_webhook_files f
            WHERE bot=? AND hook=? AND NOT EXISTS(
                SELECT 1 FROM bot_webhooks w WHERE f.slot IN (w.access,w.previous,w.signer))
            ORDER BY slot LIMIT 64").map_err(db)?;
        let slots=q.query_map([bot,hook],|r|Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?)))
            .map_err(db)?.collect::<rusqlite::Result<Vec<_>>>().map_err(db)?;
        drop(q);
        for (slot,id) in &slots {
            if let Some(file)=Vault(host).pinned(slot)? {
                if Vault(host).enrolled_identity(slot,&file)?!=*id{return Err(denied());}
                unlinkat(&*host.directory,name(slot)?.as_str(),UnlinkatFlags::NoRemoveDir)
                    .map_err(|_|fault("storage_error"))?;
                if file.metadata().map_err(|_|denied())?.nlink()!=0{return Err(denied());}
            }
            t.execute("DELETE FROM bot_webhook_files WHERE slot=? AND bot=? AND hook=?",
                params![slot,bot,hook]).map_err(db)?;
        }
        if !slots.is_empty(){host.directory.sync_all().map_err(|_|fault("storage_error"))?;}
        Ok(slots.len())
    })
}

pub(super) fn request(host:&Host,admin:bool,q:&Value)->Result<Value>{
    let fields=q.as_object().ok_or_else(invalid)?.len();
    let text=|k:&str|q[k].as_str().filter(|s|!s.is_empty()).ok_or_else(invalid);
    let action=text("action")?;
    if !admin && action=="composio"{
        return crate::ipc::composio::events::receive(host,q);
    }
    let hook=text("hookId")?;
    let vault=Vault(host);
    let hooks=Webhooks::new(host,&vault);
    if !admin {
        if action!="receive" {return Err(denied());}
        let key=text("key")?;
        let body=text("body")?.as_bytes();
        let id=text("eventId")?;
        let headers=envelope::headers(q.get("headers"))?;
        return match fields-usize::from(q.get("headers").is_some()) {
            5=>hooks.accept(hook,key,Incoming::KeyOnly(id,body),&headers),
            7=>hooks.accept(hook,key,Incoming::Standard(&Signed{
                id,body,timestamp:text("timestamp")?,signature:text("signature")?,
            }),&headers),
            _=>Err(invalid()),
        };
    }
    if text("roster")?!=host.roster_id{return Err(denied());}
    let bot=text("bot")?;
    host.lifecycle(|t|require_enabled(t,bot))?;
    let mut result=json!({"ok":true});
    match (action,fields){
        ("retire",4)=>result=json!({"retired":retire(host,bot,hook,now_ms())?}),
        ("install",6) if q.get("filters").is_some()=>hooks.install(bot,hook,text("automationId")?,&q["filters"])?,
        ("reveal",4)=>hooks.reveal(bot,hook,|s|result=json!({"key":s}))?,
        ("rotate",6)=>result=hooks.rotate(bot,hook,text("operationId")?,q["stopNow"].as_bool().ok_or_else(invalid)?)?,
        ("secret",5|6)=>{
            let pasted=if fields==6 {Some(text("secret")?)} else {None};
            hooks.secret(bot,hook,text("operationId")?,pasted,|s|result=json!({"secret":s}))?;
        }
        _=>return Err(invalid()),
    }
    Ok(result)
}

pub fn serve(root:&Path,admin:bool)->Result<()>{
    if std::env::var_os("WAING_BOT_CHANNEL").is_some(){return Err(denied());}
    let descriptor=std::io::stdin().as_fd().try_clone_to_owned().map_err(|_|denied())?;
    exchange(root,admin,UnixStream::from(descriptor))
}

fn document(bytes:&[u8])->Result<Value>{
    object(bytes,true)
}

pub(crate) fn object(bytes:&[u8],compact:bool)->Result<Value>{
    let q:Value=serde_json::from_slice(bytes).map_err(|_|invalid())?;
    // After JSON syntax validation, each unquoted colon denotes one object
    // member. Any duplicate (including an escaped name) makes the decoded
    // tree smaller. This accepts equivalent string escapes from other encoders.
    fn members(value:&Value)->usize{
        match value {
            Value::Object(o)=>o.len()+o.values().map(members).sum::<usize>(),
            Value::Array(a)=>a.iter().map(members).sum(),
            _=>0,
        }
    }
    let mut count=0usize;
    let mut quoted=false;
    let mut input=bytes.iter().copied();
    while let Some(b)=input.next(){
        match b {
            b'\\' if quoted=>{let _=input.next();}
            b'"'=>quoted=!quoted,
            b':' if !quoted=>count+=1,
            b' '|b'\t'|b'\n'|b'\r' if compact && !quoted=>return Err(invalid()),
            _=>{}
        }
    }
    if !q.is_object() || count!=members(&q){return Err(invalid());}
    Ok(q)
}

pub(super) fn exchange(root:&Path,admin:bool,mut channel:UnixStream)->Result<()> {
    crate::ipc::verify(&channel)?;
    let mut bytes=Vec::new();
    const LIMIT:u64=7<<20;
    (&mut channel).take(LIMIT+1).read_to_end(&mut bytes).map_err(|_|invalid())?;
    if bytes.len() as u64>LIMIT{return Err(invalid());}
    let q=document(&bytes)?;
    let value=request(&crate::open(root)?,admin,&q)?;
    channel.write_all(value.to_string().as_bytes()).map_err(|_|fault("transport_error"))
}
