//! A single incomplete package per running host. Decode incrementally so
//! the host never retains a full hex copy or accepts a caller-supplied path.
use super::*;
use waing_bots_wire::{ARCHIVE_HEX_LIMIT,PANEL_CHUNK};
use std::time::{Duration,Instant};

pub(crate) struct Upload{
    start:Instant,
    binding:String,
    bytes:Vec<u8>,
}

pub(super) enum Part{More(Value),Complete(Vec<u8>)}

fn expired(u:&Upload,now:Instant)->bool{
    now.saturating_duration_since(u.start)>=Duration::from_secs(120)
}

pub(crate) fn sweep(h:&Host,now:Instant){
    if let Ok(mut slot)=h.archive_upload.try_lock()
        && slot.as_ref().is_some_and(|u|expired(u,now)){
        *slot=None;
    }
}

pub(super) fn push(h:&Host,bot:&str,q:&Value)->Result<Part>{
    let token=q["transfer"].as_str().filter(|s|s.len()==32 &&
        s.bytes().all(|b|b.is_ascii_hexdigit()&&!b.is_ascii_uppercase())).ok_or_else(invalid)?;
    let number=|k:&str|q[k].as_u64().and_then(|n|usize::try_from(n).ok()).ok_or_else(invalid);
    let offset=number("offset")?;
    let total=number("total")?;
    if total<=PANEL_CHUNK || total>ARCHIVE_HEX_LIMIT || total%2!=0 || offset>=total
        || offset%PANEL_CHUNK!=0 {return Err(invalid());}
    let action=q["action"].as_str().ok_or_else(invalid)?;
    if action.starts_with("import."){
        id(&q["importId"])?;
        if !q["agent"].as_str().is_some_and(|v|imports::AGENTS.contains(&v)){return Err(invalid());}
    }else{
        id(&q["offerId"])?;
    }
    if action.ends_with(".confirm") && (q["confirm"]!=true ||
        !q["reviewDigest"].as_str().is_some_and(|s|s.len()==64 && s.bytes().all(|b|b.is_ascii_hexdigit()))){
        return Err(invalid());
    }
    let frame=archive(&q["archiveHex"])?;
    let size=frame.len()*2;
    if size!=(total-offset).min(PANEL_CHUNK){return Err(invalid());}
    let binding=digest(&json!([h.roster_id,bot,token,total,action,q["importId"],q["agent"],
        q["offerId"],q["reviewDigest"],q["confirm"]]));
    let mut slot=h.archive_upload.lock().map_err(|_|fault("host_busy"))?;
    let now=Instant::now();
    if slot.as_ref().is_some_and(|u|expired(u,now)){*slot=None;}
    if offset==0{
        if slot.is_some(){return Err(fault("host_busy"));}
        *slot=Some(Upload{start:now,binding:binding.clone(),bytes:Vec::new()});
    }
    let upload=slot.as_mut().ok_or_else(invalid)?;
    if upload.binding!=binding || upload.bytes.len()*2!=offset{return Err(invalid());}
    if upload.bytes.capacity()-upload.bytes.len()<frame.len(){
        let next=upload.bytes.capacity().saturating_mul(2).max((offset+size)/2).min(total/2);
        upload.bytes.try_reserve_exact(next-upload.bytes.len()).map_err(|_|fault("host_busy"))?;
    }
    upload.bytes.extend_from_slice(&frame);
    if offset+size<total{
        return Ok(Part::More(json!({"transfer":token,"next":offset+size})));
    }
    Ok(Part::Complete(slot.take().ok_or_else(invalid)?.bytes))
}
