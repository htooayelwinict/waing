//! At most four unfinished transfers, scoped to a single running profile.
//! No files or user-chosen paths. Only the last frame may publish a picture.
use super::*;
use waing_bots_wire::{PANEL_CHUNK, AVATAR_BASE64_LIMIT};
use std::time::{Duration,Instant};

pub(crate) struct Upload {
    token:String,
    started:Instant,
    anchor:PictureStamp,
    generated:bool,
    icon:Option<String>,
    total:usize,
    encoded:String,
}

/// Called only when the listener owns the idle host. Keep the expiration
/// deadline independent of a sender's last successful frame.
pub(crate) fn sweep(host:&Host,now:Instant) {
    let Ok(mut uploads)=host.avatar_uploads.try_lock() else {return};
    uploads.retain(|_,u|now.saturating_duration_since(u.started)<Duration::from_secs(60));
    if uploads.is_empty(){return;}
    let Ok(db)=host.connection() else {uploads.clear();return;};
    uploads.retain(|bot,u|db.query_row("SELECT EXISTS(SELECT 1 FROM bots b JOIN bot_picture p
        ON b.id=p.bot WHERE b.id=? AND p.epoch=? AND p.revision=?)",
        rusqlite::params![bot,u.anchor.epoch,u.anchor.revision],|row|row.get::<_,bool>(0)).unwrap_or(false));
}

fn invalid()->waing_bots_wire::Fault {fault("invalid_request")}
fn changed()->waing_bots_wire::Fault {fault("bot_avatar_changed")}
fn number(q:&Value,key:&str)->Result<usize>{
    q[key].as_u64().and_then(|n|usize::try_from(n).ok()).ok_or_else(invalid)
}

pub(super) fn upload(host:&Host,bot:&str,q:&Value)->Result<Value>{
    let token=q["transfer"].as_str().filter(|s|s.len()==32 &&
        s.bytes().all(|b|b.is_ascii_hexdigit()&&!b.is_ascii_uppercase())).ok_or_else(invalid)?;
    let offset=number(q,"offset")?;
    let total=number(q,"total")?;
    let data=q["png"].as_str().ok_or_else(invalid)?;
    if total>AVATAR_BASE64_LIMIT || offset>=total || offset%PANEL_CHUNK!=0 ||
        data.len()!=(total-offset).min(PANEL_CHUNK) || !data.is_ascii() {return Err(invalid());}
    let icon=if q["action"]=="avatar.slackIcon.uploadPart" {
        Some(q["look"].as_str().filter(|s|(1..=120).contains(&s.encode_utf16().count()))
            .ok_or_else(invalid)?.to_owned())
    } else {None};
    let seen=stamp(q,"expectedAvatarRevision","expectedAvatarEpoch")?;
    host.with_recovery(&format!("picture:{bot}"),||{
        let anchor=host.picture(bot)?.stamp;
        let mut uploads=host.avatar_uploads.lock().map_err(|_|fault("host_busy"))?;
        uploads.retain(|_,u|u.started.elapsed()<Duration::from_secs(60));
        if seen.as_ref().is_some_and(|s|s!=&anchor){
            if uploads.get(bot).is_some_and(|u|u.token==token){uploads.remove(bot);}
            return Err(changed());
        }
        if offset==0 {
            if uploads.get(bot).is_some_and(|u|u.token==token){return Err(invalid());}
            if uploads.len()>=4 || uploads.contains_key(bot){return Err(fault("host_busy"));}
            uploads.insert(bot.into(),Upload{token:token.into(),started:Instant::now(),
                anchor:anchor.clone(),generated:seen.is_some(),icon:icon.clone(),total,encoded:String::with_capacity(total)});
        }
        let u=uploads.get_mut(bot).ok_or_else(invalid)?;
        if u.token!=token || u.icon!=icon || u.total!=total || u.generated!=seen.is_some() || u.encoded.len()!=offset {
            return Err(invalid());
        }
        if u.anchor!=anchor {uploads.remove(bot);return Err(changed());}
        u.encoded.push_str(data);
        if u.encoded.len()<total {return Ok(json!({"next":u.encoded.len(),"transfer":token}));}
        let u=uploads.remove(bot).ok_or_else(invalid)?;
        drop(uploads);
        let bytes=decode(&u.encoded)?;
        if let Some(look)=u.icon {
            return Ok(json!({"stored":host.store_icon(bot,&look,&bytes,identity::icon::whole)?}));
        }
        Ok(picture(&host.upload_guarded(bot,Some(&u.anchor),u.generated,&bytes)?))
    })
}

pub(super) fn read(host:&Host,bot:&str,q:&Value)->Result<Value>{
    let offset=number(q,"offset")?;
    let seen=stamp(q,"avatarRevision","avatarEpoch")?;
    if (offset==0)!=seen.is_none() || offset%PANEL_CHUNK!=0 {return Err(invalid());}
    let saved=host.picture(bot)?;
    if seen.is_some_and(|s|s!=saved.stamp){return Err(changed());}
    let bytes=saved.png.as_deref().ok_or_else(changed)?;
    let total=bytes.len().div_ceil(3)*4;
    if total>AVATAR_BASE64_LIMIT || offset>=total {return Err(invalid());}
    let start=offset/4*3;
    let end=(start+PANEL_CHUNK/4*3).min(bytes.len());
    Ok(json!({"png":encode_png(&bytes[start..end]),"total":total,"offset":offset,
        "avatarRevision":saved.stamp.revision,"avatarEpoch":saved.stamp.epoch}))
}
