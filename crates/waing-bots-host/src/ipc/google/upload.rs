//! Stage large writes in memory. Only a complete canonical request matching
//! the original operation and digest may enter normal service admission.
use super::*;
use std::time::{Duration,Instant};

const LIMIT:usize=5<<20;
const TTL:Duration=Duration::from_secs(60);

pub(crate) struct GoogleUpload {
    started:Instant,
    bot:String,
    action:String,
    op:String,
    digest:String,
    address:String,
    pin:(i64,i64),
    total:usize,
    body:String,
}

pub(super) fn expire(host:&Host,now:Instant) {
    if let Ok(mut uploads)=host.google_uploads.try_lock() {
        uploads.retain(|_,u|now.saturating_duration_since(u.started)<TTL);
    }
}

fn number(v:&Value)->Result<usize> {
    v.as_u64().and_then(|n|usize::try_from(n).ok()).ok_or_else(invalid)
}

fn begin(host:&Host,bot:&str,r:&Value)->Result<Value> {
    only(r,"operationId target account digest total")?;
    let action=r["target"].as_str().filter(|s|matches!(*s,"google.gmail.draft"|"google.drive.upload"))
        .ok_or_else(invalid)?;
    let spec=services::describe(action).ok_or_else(invalid)?;
    let op=identifier(&r["operationId"])?;
    let total=number(&r["total"])?;
    if total==0 || total>LIMIT { return Err(invalid()); }
    let digest=r["digest"].as_str().filter(|s|s.len()==64 && s.bytes().all(|b|
        b.is_ascii_hexdigit() && !b.is_ascii_uppercase())).ok_or_else(invalid)?;
    let (address,pin)=host.lifecycle(|t| {
        schema(t)?;
        let policy=access(t,bot)?;
        let address=r.get("account").map(account).transpose()?.or(policy.selected(t)?).ok_or_else(missing)?;
        let pin=bind(t,bot,&address,spec.service)?;
        Ok((address,pin))
    })?;
    let mut bytes=[0u8;16];
    getrandom::fill(&mut bytes).map_err(|_|storage())?;
    let key=format!("{:032x}",u128::from_be_bytes(bytes));
    let mut uploads=host.google_uploads.lock().map_err(|_|storage())?;
    if uploads.len()>=4 || uploads.contains_key(&key) { return Err(fault("host_busy")); }
    uploads.insert(key.clone(),GoogleUpload { started:Instant::now(),bot:bot.into(),
        action:action.into(),op:op.into(),digest:digest.into(),address,pin,total,
        body:String::with_capacity(total) });
    Ok(json!({"transfer":key,"next":0}))
}

pub(super) fn handle(host:&Host,bot:&str,action:&str,r:&Value)->Result<Value> {
    expire(host,Instant::now());
    if action=="google.upload.begin" { return begin(host,bot,r); }
    only(r,"operationId transfer offset part")?;
    let op=identifier(&r["operationId"])?;
    let key=identifier(&r["transfer"])?;
    let offset=number(&r["offset"])?;
    let part=r["part"].as_str().filter(|s|!s.is_empty() && s.len()<=waing_bots_wire::MAX_BODY/8)
        .ok_or_else(invalid)?;
    let upload={
        let mut uploads=host.google_uploads.lock().map_err(|_|storage())?;
        let u=uploads.get_mut(key).ok_or_else(stale)?;
        if u.bot!=bot || u.op!=op || u.body.len()!=offset || part.len()>u.total-offset ||
            u.started.elapsed()>=TTL { return Err(invalid()); }
        u.body.push_str(part);
        if u.body.len()<u.total { return Ok(json!({"transfer":key,"next":u.body.len()})); }
        uploads.remove(key).ok_or_else(stale)?
    };
    if sha256(upload.body.as_bytes())!=upload.digest { return Err(invalid()); }
    let request:Value=serde_json::from_str(&upload.body).map_err(|_|invalid())?;
    if request["operationId"]!=op || request["action"]!=upload.action ||
        waing_bots_wire::canonical(&request)!=upload.body { return Err(invalid()); }
    let data=host.lifecycle(|t| {
        let spec=services::describe(&upload.action).ok_or_else(invalid)?;
        if bind(t,bot,&upload.address,spec.service)?!=upload.pin { return Err(stale()); }
        let data=service(t,bot,&upload.action,&request)?;
        if data["account"]!=upload.address { return Err(stale()); }
        Ok(data)
    })?;
    reader::dispatch(host,bot,&upload.action,&request,data)
}

pub(super) fn retire(host:&Host,address:&str,generation:i64)->Result<()> {
    host.google_uploads.lock().map_err(|_|storage())?.retain(|_,u|
        u.address != address || u.pin.0 > generation);
    Ok(())
}
