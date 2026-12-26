//! Drive and Docs operations for an account-bound Workspace. The host
//! validates service parameters and retains the approval for each write.
use super::{Workspace,Error,Result,encode,id,rows,page};
use serde_json::{Value,json};

mod docs;
mod media;

const ROOT: &str = "/drive/v3/files";
const FOLDER: &str = "application/vnd.google-apps.folder";
const DOC: &str = "application/vnd.google-apps.document";
const SHEET: &str = "application/vnd.google-apps.spreadsheet";
const SLIDES: &str = "application/vnd.google-apps.presentation";
const FIELDS: &str = "id,name,mimeType,version,modifiedTime,size,owners(displayName,emailAddress),webViewLink,parents,shortcutDetails(targetId,targetResourceKey)";

fn arg<'a>(p:&'a Value,k:&str)->Result<&'a str>{
    p[k].as_str().ok_or(Error::Invalid)
}

fn field<'a>(p:&'a Value,k:&str)->Result<&'a str>{
    p[k].as_str().ok_or(Error::Malformed)
}

fn file_id(v:&Value)->Result<&str>{
    v["id"].as_str().filter(|s| id(s)).ok_or(Error::Malformed)
}

fn query<'a>(s:&'a str,key:&str)->Option<&'a str> {
    s.split_once('?')?.1.split('#').next()?.split('&')
        .filter_map(|x| x.split_once('=')).find(|(k,_)| *k==key).map(|(_,v)|v)
}

fn resource_key(s: &str) -> Option<&str> {
    query(s, "resourcekey").filter(|key| id(key))
}

fn target(s:&str)->Result<&str>{
    let s=s.trim();
    if s.len()>=19 && id(s) {return Ok(s)}
    let rest=["docs","drive","sheets"].iter()
        .find_map(|h|s.strip_prefix(&format!("https://{h}.google.com/"))).ok_or(Error::Invalid)?;
    let path=rest.split(['?','#']).next().unwrap_or_default();
    let segments:Vec<_>=path.split('/').collect();
    let found=match segments.as_slice(){
        ["document"|"file"|"presentation"|"spreadsheets"|"forms"|"drawings","d",key,..]=>Some(*key),
        ["document"|"file"|"presentation"|"spreadsheets"|"forms"|"drawings","u",slot,"d",key,..]
            if slot.parse::<u32>().is_ok()=>Some(*key),
        _=>segments.windows(2).find(|w|w[0]=="folders").map(|w|w[1]).or_else(||query(s,"id")),
    };
    found.filter(|s|id(s)).ok_or(Error::Invalid)
}

fn quoted(s:&str)->String{
    format!("'{}'",s.replace('\\',"\\\\").replace('\'',"\\'"))
}

fn get(api:&dyn Workspace,key:&str,resource:Option<&str>)->Result<Value>{
    if !id(key) {return Err(Error::Invalid)}
    let path=format!("{ROOT}/{key}?supportsAllDrives=true&fields={}",encode(FIELDS));
    let v=match resource{
        Some(r)=>api.drive_resource(&path,r)?,
        None=>api.request("drive","GET",&path,None)?,
    };
    if file_id(&v)?!=key {return Err(Error::Malformed)}
    Ok(v)
}

fn folder(api:&dyn Workspace,name:&str)->Result<Value>{
    let name=name.trim();
    if name.eq_ignore_ascii_case("root") || name.eq_ignore_ascii_case("my drive"){
        return Ok(json!({"id":"root","name":"My Drive"}))
    }
    match target(name) {
        Ok(key)=>match get(api,key,None){
            Ok(f) if f["mimeType"]==FOLDER=>return Ok(json!({"id":key,"name":field(&f,"name")?})),
            Ok(_)=>return Err(Error::Invalid),
            Err(Error::Missing) if key==name=>{},
            Err(e)=>return Err(e)
        },
        Err(e) if name.contains("://") || name.is_empty()=>return Err(e),
        _=>{}
    }
    let q=encode(&format!("mimeType = '{FOLDER}' and name = {} and trashed = false",quoted(name)));
    let path=format!("{ROOT}?supportsAllDrives=true&q={q}&fields=files(id%2Cname)%2CnextPageToken%2CincompleteSearch&pageSize=5&includeItemsFromAllDrives=true&corpora=allDrives");
    let v=api.request("drive","GET",&path,None)?;
    if v["incompleteSearch"]==true || v.get("nextPageToken").is_some(){return Err(Error::Invalid)}
    match rows(&v,"files")?{
        [one]=>Ok(json!({"id":file_id(one)?,"name":field(one,"name")?})),
        []=>Err(Error::Missing),
        _=>Err(Error::Invalid)
    }
}

fn modified(s:&str)->Option<i64>{
    let (date,time)=s.strip_suffix('Z')?.split_once('T')?;
    let (time,fraction)=time.split_once('.').unwrap_or((time,""));
    let [mut y,m,d,h,min,sec]:[i64;6]=date.split('-').chain(time.split(':'))
        .map(|s|s.parse::<i64>().ok()).collect::<Option<Vec<_>>>()?.try_into().ok()?;
    if !(1..=9999).contains(&y)||!(1..=12).contains(&m)||!(1..=31).contains(&d)
        ||!(0..24).contains(&h)||!(0..60).contains(&min)||!(0..60).contains(&sec){return None}
    y-=i64::from(m<=2);
    let days=365*y+y/4-y/100+y/400+(153*(if m>2{m-3}else{m+9})+2)/5+d-719469;
    let ms=format!("{fraction}000").get(..3)?.parse::<i64>().ok()?;
    Some((((days*24+h)*60+min)*60+sec)*1000+ms)
}

fn summary(v:&Value)->Result<Value>{
    let mut out=json!({"id":file_id(v)?,"name":field(v,"name")?,"mimeType":field(v,"mimeType")?});
    // Keep the provider's decimal string intact, including values above 2^53.
    if let Some(version) = v.get("version") {
        let digits = version.as_str().ok_or(Error::Malformed)?;
        if digits.len() > 20 || !digits.bytes().all(|b| b.is_ascii_digit()) || digits.parse::<u64>().is_err() {
            return Err(Error::Malformed);
        }
        out["version"] = version.clone();
    }
    if let Some(n)=v["size"].as_str().and_then(|s|s.parse::<u64>().ok()){out["size"]=json!(n)}
    if let Some(n)=v["modifiedTime"].as_str().and_then(modified){out["modifiedAt"]=json!(n)}
    if let Some(owner)=rows(v,"owners")?.first(){
        out["owner"]=json!(owner["emailAddress"].as_str().or(owner["displayName"].as_str()).unwrap_or(""));
    }
    if let Some(link)=v["webViewLink"].as_str(){out["link"]=json!(link)}
    Ok(out)
}

fn search(api:&dyn Workspace,account:&str,p:&Value)->Result<Value>{
    let mut out=json!({"account":account});
    let mut terms=Vec::new();
    let words=p["query"].as_str().unwrap_or_default().trim();
    if !words.is_empty(){
        let q=quoted(words);
        terms.push(format!("(name contains {q} or fullText contains {q})"));
    }
    if let Some(s)=p["in"].as_str().or(p["folder"].as_str()){
        let parent=folder(api,s)?;
        terms.push(format!("{} in parents",quoted(file_id(&parent)?)));
        out["folder"]=parent;
    }
    terms.push("trashed = false".to_owned());
    let limit=p["limit"].as_u64().unwrap_or(20);
    if !(1..=50).contains(&limit){return Err(Error::Invalid)}
    let fields=encode(&format!("nextPageToken,incompleteSearch,files({FIELDS})"));
    let mut path=format!("{ROOT}?supportsAllDrives=true&q={}&fields={fields}&pageSize={limit}&includeItemsFromAllDrives=true&corpora=allDrives",encode(&terms.join(" and ")));
    if words.is_empty(){
        path.push_str(if out.get("folder").is_some(){"&orderBy=folder%2Cname"}else{"&orderBy=modifiedTime+desc"});
    }
    if let Some(t)=p["pageToken"].as_str(){path.push_str(&format!("&pageToken={}",encode(t)))}
    let data=api.request("drive","GET",&path,None)?;
    let files=rows(&data,"files")?;
    if files.len()>limit as usize{return Err(Error::Malformed)}
    out["files"]=Value::Array(files.iter().map(summary).collect::<Result<_>>()?);
    if data["incompleteSearch"]==true{out["incompleteSearch"]=json!(true)}
    page(&data,&mut out)?;
    Ok(out)
}

fn write(api:&dyn Workspace,account:&str,action:&str,p:&Value)->Result<Value>{
    let mut out=json!({"account":account});
    if let Some(s)=p["in"].as_str().or(p["folder"].as_str()){out["folder"]=folder(api,s)?;}
    let fields=encode(FIELDS);
    let (file,done)=match action {
        "google.drive.mkdir"|"google.drive.upload"=>{
            let name=arg(p,"name")?;
            let mut meta=json!({"name":name});
            if let Some(f)=out.get("folder"){meta["parents"]=json!([file_id(f)?]);}
            if action=="google.drive.mkdir"{
                meta["mimeType"]=json!(FOLDER);
                let path=format!("{ROOT}?supportsAllDrives=true&fields={fields}");
                (api.request("drive","POST",&path,Some(&meta))?,"Made folder".to_owned())
            }else{
                let convert=p["convert"]==true;
                let file=media::upload(api,name,meta,arg(p,"data")?,convert)?;
                (file,if convert{"Uploaded and converted"}else{"Uploaded"}.to_owned())
            }
        }
        "google.drive.move"=>{
            let key=target(arg(p,"ref")?)?;
            let f=get(api,key,None)?;
            let dest=file_id(&out["folder"])?;
            let mut path=format!("{ROOT}/{key}?supportsAllDrives=true&addParents={dest}");
            let mut remove=Vec::new();
            for v in rows(&f,"parents")?{
                let parent=v.as_str().filter(|s|id(s)).ok_or(Error::Malformed)?;
                if parent!=dest{remove.push(parent)}
            }
            if !remove.is_empty(){path.push_str(&format!("&removeParents={}",encode(&remove.join(","))))}
            path.push_str(&format!("&fields={fields}"));
            let moved=api.request("drive","PATCH",&path,Some(&json!({})))?;
            if file_id(&moved)?!=key{return Err(Error::Malformed)}
            (moved,"Moved".to_owned())
        }
        "google.drive.share"=>{
            let key=target(arg(p,"ref")?)?;
            let f=get(api,key,None)?;
            let role=arg(p,"role")?;
            let can=match role{"reader"=>"view","commenter"=>"comment","writer"=>"edit",_=>return Err(Error::Invalid)};
            let notify=p["notify"]!=false;
            let path=format!("{ROOT}/{key}/permissions?supportsAllDrives=true&sendNotificationEmail={notify}");
            let emails=rows(p,"with")?.iter().map(|v|v.as_str().filter(|s|s.contains('@')).ok_or(Error::Invalid)).collect::<Result<Vec<_>>>()?;
            if !(1..=50).contains(&emails.len()){return Err(Error::Invalid)}
            for email in &emails{
                let body=json!({"type":"user","role":role,"emailAddress":email});
                let grant=api.request("drive","POST",&path,Some(&body))?;
                field(&grant,"id")?;
            }
            (f,format!("{} can {can}{}",emails.join(", "),if notify{"; Google emailed them"}else{""}))
        }
        _=>return Err(Error::Invalid)
    };
    out["file"]=summary(&file)?;
    out["done"]=json!(done);
    Ok(out)
}

pub fn run(api:&dyn Workspace,account:&str,action:&str,p:&Value)->Result<Value>{
    match action{
        "google.drive.search"|"google.drive.list"=>search(api,account,p),
        "google.drive.read"|"google.drive.download"=>media::read(api,account,action,p),
        "google.docs.create"|"google.docs.read"|"google.docs.append"|"google.docs.replace"|
        "google.docs.comment"=>docs::run(api,account,action,p),
        _=>write(api,account,action,p)
    }
}
