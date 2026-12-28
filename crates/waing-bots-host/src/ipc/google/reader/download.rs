//! Ephemeral, session-pinned frames for Google download payloads.
use super::super::{bind, identifier, invalid, stale, storage};
use crate::{Host, Result, fault, groups::db, store::GoogleDownload};
use waing_bots_transport::google::workspace::WorkspaceSession;
use waing_bots_wire::PANEL_CHUNK;
use rusqlite::OptionalExtension;
use serde_json::{Value, json};
use std::{collections::HashMap, sync::Arc, time::{Duration, Instant}};

const MAX_TRANSFERS: usize = 4;
const MAX_MEMORY: usize = 32 * 1024 * 1024;
const TTL: Duration = Duration::from_secs(60);

/// Download bytes live only in this host process and are released after the
/// final frame, expiry, account/session replacement, or a pin mismatch.
type Download = GoogleDownload;

fn token() -> Result<String> {
    let mut bytes=[0u8;16];getrandom::fill(&mut bytes).map_err(|_|fault("host_busy"))?;
    Ok(bytes.iter().map(|byte|format!("{byte:02x}")).collect())
}
fn expired(download:&Download,now:Instant)->bool { now.saturating_duration_since(download.started)>=TTL }
fn sweep(downloads:&mut HashMap<String,Download>,now:Instant) { downloads.retain(|_,download|!expired(download,now)); }
fn number(value:&Value,key:&str)->Result<usize>{value[key].as_u64().and_then(|n|usize::try_from(n).ok()).ok_or_else(invalid)}

fn live(host:&Host, download:&Download)->Result<()> {
    host.lifecycle(|transaction| {
        let pin: Option<(i64,i64)>=transaction.query_row("SELECT generation,revision FROM google_requests
            WHERE bot=? AND operation=? AND email=?",[&download.bot,&download.operation,&download.account],
            |row|Ok((row.get(0)?,row.get(1)?))).optional().map_err(db)?;
        if pin != Some((download.generation,download.revision)) ||
            bind(transaction,&download.bot,&download.account,download.service)? != (download.generation,download.revision) {
            return Err(stale());
        }
        Ok(())
    })?;
    let sessions=host.google_sessions.lock().map_err(|_|storage())?;
    sessions.get(&download.account).filter(|(generation,session)| *generation==download.generation && Arc::ptr_eq(session,&download.session))
        .map(|_|()).ok_or_else(stale)
}

/// Keep a download only when its normal response would exceed the panel limit.
/// The compact result retains the provider metadata but never the full bytes.
pub(super) fn hold(host:&Host,bot:&str,account:&str,pin:(i64,i64),operation:&str,service:&'static str,
    session:Arc<WorkspaceSession>,mut result:Value)->Result<Value>{
    let data=result["data"].as_str().filter(|data|data.is_ascii()).ok_or_else(||fault("response_too_large"))?.to_owned();
    if data.len()<=PANEL_CHUNK || data.len()>MAX_MEMORY {return Err(fault("response_too_large"));}
    let mut downloads=host.google_downloads.lock().map_err(|_|fault("host_busy"))?;
    sweep(&mut downloads,Instant::now());
    let used=downloads.values().map(|download|download.data.len()).sum::<usize>();
    if downloads.len()>=MAX_TRANSFERS || used.saturating_add(data.len())>MAX_MEMORY {return Err(fault("host_busy"));}
    let transfer=token()?;
    result.as_object_mut().ok_or_else(invalid)?.remove("data");
    result["transfer"]=json!(transfer);
    result["total"]=json!(data.len());
    downloads.insert(transfer,Download{started:Instant::now(),bot:bot.into(),account:account.into(),
        generation:pin.0,revision:pin.1,operation:operation.into(),service,session,data});
    Ok(result)
}

/// Read one fixed-size base64 frame. The caller must repeat the original
/// operation ID; the frame is not a new provider request and cannot migrate
/// between bots, accounts, generations, revisions, or live OAuth sessions.
pub(crate) fn chunk(host:&Host,bot:&str,r:&Value)->Result<Value>{
    if r["action"]!="google.download.chunk" {return Err(invalid());}
    let transfer=r["transfer"].as_str().filter(|value|value.len()==32&&value.bytes().all(|byte|byte.is_ascii_hexdigit()&&!byte.is_ascii_uppercase())).ok_or_else(invalid)?;
    let operation=identifier(&r["operationId"])?;let offset=number(r,"offset")?;
    let mut downloads=host.google_downloads.lock().map_err(|_|fault("host_busy"))?;
    sweep(&mut downloads,Instant::now());
    let download=downloads.get(transfer).ok_or_else(||fault("google_download_missing"))?;
    if download.bot!=bot || download.operation!=operation || offset>=download.data.len() || offset%PANEL_CHUNK!=0 {return Err(invalid());}
    live(host,download)?;
    let end=(offset+PANEL_CHUNK).min(download.data.len());
    let data=download.data[offset..end].to_owned();let total=download.data.len();
    if end==total {downloads.remove(transfer);}
    let mut reply=json!({"transfer":transfer,"offset":offset,"total":total,"data":data});
    if end<total {reply["next"]=json!(end);}Ok(reply)
}

pub(super) fn expire(host:&Host,now:Instant) {
    if let Ok(mut downloads)=host.google_downloads.try_lock() { sweep(&mut downloads,now); }
}
