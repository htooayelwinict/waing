//! Owner resources are inert data. No host path, download or worker lookup.
use super::*;
use crate::items::{LinkKind,link_words};

const MAX_BYTES:usize = 256*1024;

pub(super) fn scope(t:&Connection,bot:&str,item:&Value)->Result<()> {
    let chat=item["chatId"].as_str().ok_or_else(invalid)?;
    let ok:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM bot_chats WHERE bot=? AND id=?
        AND viewer='owner' AND visible AND NOT retired AND NOT background AND NOT linked
        AND NOT EXISTS(SELECT 1 FROM members WHERE room=bot_chats.id))",
        [bot,chat],|r|r.get(0)).map_err(db)?;
    if !ok {return Err(fault("item_missing"));}
    Ok(())
}

fn pr(project:&str,n:&str)->Option<String>{
    let (org,repo)=project.split_once('/')?;
    if ![org,repo].iter().all(|s| !s.trim_matches('.').is_empty()
        && s.bytes().all(|b|b.is_ascii_alphanumeric() || b"_-.".contains(&b)))
        || !n.bytes().all(|b|b.is_ascii_digit()) {return None;}
    let number=n.parse::<u64>().ok().filter(|n|*n>0)?;
    Some(format!("{project}#{number}"))
}

fn reference(raw:&str)->Option<(LinkKind,String)> {
    let s=raw.trim();
    if s.len()>2048 || secret_like(s) || raw.chars().any(char::is_control) {return None;}
    let Some(rest)=s.strip_prefix("https://") else {
        let (project,n)=s.strip_prefix("pr:").unwrap_or(s).split_once('#')?;
        return Some((LinkKind::Pr,pr(project,n)?));
    };
    let mut parts=rest.split('/');
    let host=parts.next()?;
    if host.len()>253 || !host.contains('.') || !host.rsplit('.').next()?.bytes().any(|b|b.is_ascii_lowercase())
        || !host.split('.').all(|label| (1..=63).contains(&label.len())
            && !label.starts_with('-') && !label.ends_with('-')
            && label.bytes().all(|b|b.is_ascii_lowercase() || b.is_ascii_digit() || b==b'-'))
        || !parts.clone().all(|part| !matches!(part,"."|"..")
            && part.bytes().all(|b|b.is_ascii_alphanumeric() || b"-._~".contains(&b))) {return None;}
    if matches!(host,"github.com"|"www.github.com")
        && let (Some(org),Some(repo),Some("pull"),Some(n))=(parts.next(),parts.next(),parts.next(),parts.next()) {
        return Some((LinkKind::Pr,pr(&format!("{org}/{repo}"),n)?));
    }
    Some((LinkKind::Url,s.into()))
}

pub(super) fn link(t:&Connection,id:&str,rev:i64,r:&Value,request:Option<&str>)->Result<Value>{
    let check=r.get("check").map_or(Some(false),Value::as_bool).ok_or_else(invalid)?;
    let refs=r["refs"].as_array().filter(|a|(1..=20).contains(&a.len())).ok_or_else(invalid)?;
    let values=refs.iter().map(|v|reference(v.as_str()?)).collect::<Option<Vec<_>>>().ok_or_else(invalid)?;
    if values.iter().map(|(k,s)|k.word().len()+s.len()+2).sum::<usize>()>TEXT_MAX+1{return Err(invalid());}
    let links:Vec<_>=values.iter().map(|(k,v)|(*k,v.as_str())).collect();
    let (made,added)=Host::link_in(t,id,Writer::Owner,&links,check,request)?;
    Ok(json!({"revision":made.unwrap_or(rev),"added":added,"checked":check}))
}

fn name_ok(name:&str)->bool {
    let stem=name.split('.').next().unwrap_or_default().trim_end().to_ascii_uppercase();
    (1..=128).contains(&name.len()) && name.as_bytes()[0].is_ascii_alphanumeric()
        && name.bytes().all(|b|b.is_ascii_alphanumeric() || b"._- ".contains(&b))
        && !name.ends_with([' ','.']) && !name.contains("..") && !secret_like(name)
        && !matches!(stem.as_str(),"CON"|"PRN"|"AUX"|"NUL")
        && !matches!(stem.as_bytes(),[b'C',b'O',b'M',b'1'..=b'9']|[b'L',b'P',b'T',b'1'..=b'9'])
}

pub(super) fn files(r:&Value)->Result<Vec<(&str,Vec<u8>)>> {
    let Some(files)=r.get("files") else{return Ok(vec![])};
    let mut left=MAX_BYTES;
    files.as_array().filter(|a|(1..=10).contains(&a.len())).ok_or_else(invalid)?.iter().map(|f|{
        let name=f["name"].as_str().filter(|n|name_ok(n)).ok_or_else(invalid)?;
        let raw=f["bytesHex"].as_str().ok_or_else(invalid)?;
        if f.as_object().is_none_or(|m|m.len()!=2) || raw.is_empty() || raw.len()>left*2 || raw.len()%2!=0
            || !raw.bytes().all(|b|b.is_ascii_hexdigit() && !b.is_ascii_uppercase()){return Err(invalid());}
        left-=raw.len()/2;
        let bytes=(0..raw.len()).step_by(2).map(|i|u8::from_str_radix(&raw[i..i+2],16)
            .map_err(|_|invalid())).collect::<Result<Vec<_>>>()?;
        Ok((name,bytes))
    }).collect()
}

fn table(t:&Connection)->Result<()> {
    t.execute_batch("CREATE TABLE IF NOT EXISTS owner_item_files(
        id TEXT PRIMARY KEY, bot TEXT NOT NULL,item TEXT NOT NULL,rev INTEGER NOT NULL,
        name TEXT NOT NULL,data BLOB NOT NULL CHECK(length(data) BETWEEN 1 AND 262144));
        CREATE INDEX IF NOT EXISTS owner_item_files_by_item ON owner_item_files(bot,item);
        CREATE TRIGGER IF NOT EXISTS remove_item_files AFTER DELETE ON work_items BEGIN
          DELETE FROM owner_item_files WHERE item=OLD.id;
        END;
        CREATE TRIGGER IF NOT EXISTS remove_bot_item_files AFTER DELETE ON bots BEGIN
          DELETE FROM owner_item_files WHERE bot=OLD.id;
        END;").map_err(db)
}

pub(super) fn save(t:&Connection,bot:&str,id:&str,rev:i64,files:Vec<(&str,Vec<u8>)>)->Result<()> {
    table(t)?;
    let (count,size):(usize,usize)=t.query_row(
        "SELECT count(*),coalesce(sum(length(data)),0) FROM owner_item_files WHERE bot=? AND item=?",
        [bot,id],|r|Ok((r.get(0)?,r.get(1)?))).map_err(db)?;
    if count+files.len()>1000 || size+files.iter().map(|(_,b)|b.len()).sum::<usize>()>8*1024*1024 {
        return Err(invalid());
    }
    for (name,data) in files {
        t.execute("INSERT INTO owner_item_files VALUES(lower(hex(randomblob(16))),?,?,?,?,?)",
            params![bot,id,rev,name,data]).map_err(db)?;
    }
    Ok(())
}

fn metadata(row:&rusqlite::Row<'_>)->rusqlite::Result<Value>{
    let name:String=row.get(2)?;
    if !name_ok(&name){return Err(rusqlite::Error::InvalidQuery);}
    Ok(json!({"id":row.get::<_,String>(0)?,"commentRevision":row.get::<_,i64>(1)?,
        "name":name,"size":row.get::<_,i64>(3)?}))
}

pub(super) fn page(t:&Connection,bot:&str,id:&str,revision:&Value,r:&Value)->Result<Value>{
    let offset=number(r,"offset",0)?;
    let n=limit(r)? as usize;
    if r["action"]=="links" {
        let mut links:Vec<_>=link_words(t,id)?.into_iter().filter_map(|(kind,raw,_)|{
            if !matches!(kind.as_str(),"pr"|"url"){return None;}
            let (k,s)=reference(&raw)?;
            (kind==k.word()).then(||json!({"kind":kind,"ref":s}))
        }).skip(offset as usize).take(n+1).collect();
        let more=links.len()>n;
        links.truncate(n);
        return Ok(json!({"revision":revision,"links":links,"more":more}));
    }
    table(t)?;
    let mut files=t.prepare("SELECT id,rev,name,length(data) FROM owner_item_files
        WHERE bot=? AND item=? ORDER BY rowid LIMIT ? OFFSET ?")
        .and_then(|mut s|s.query_map(params![bot,id,n+1,offset],metadata)?.collect::<rusqlite::Result<Vec<_>>>())
        .map_err(db)?;
    let more=files.len()>n;
    files.truncate(n);
    Ok(json!({"revision":revision,"attachments":files,"more":more}))
}

pub(super) fn attachment(t:&Connection,bot:&str,id:&str,r:&Value)->Result<Value>{
    let key=field(r,"attachmentId")?;
    if key.len()!=32 || !key.bytes().all(|b|b.is_ascii_hexdigit() && !b.is_ascii_uppercase()){return Err(invalid());}
    table(t)?;
    t.query_row("SELECT id,rev,name,length(data),data FROM owner_item_files WHERE bot=? AND item=? AND id=?",
        [bot,id,key],|row|{
            let mut result=metadata(row)?;
            result["bytesHex"]=json!(crate::imports::hex(&row.get::<_,Vec<u8>>(4)?));
            Ok(result)
        }).optional().map_err(db)?.ok_or_else(||fault("item_missing"))
}
