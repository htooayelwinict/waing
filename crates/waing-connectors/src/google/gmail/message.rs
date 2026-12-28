use super::*;

const MAX_BYTES: usize = 2_900_000;
const PAGE: usize = 16_000;

fn decode(data: &str) -> Result<Vec<u8>> {
    let body = data.trim_end_matches('=');
    if body.len() > (MAX_BYTES * 8).div_ceil(6) { return Err(Error::TooLarge); }
    if body.len()%4 == 1 || data.len()-body.len()>2 || (data!=body && data.len()%4!=0) {
        return Err(Error::Malformed);
    }
    let (mut bits, mut held) = (0u32,0);
    let mut out = Vec::with_capacity(body.len()*3/4);
    for b in body.bytes() {
        let n = match b {
            b'A'..=b'Z' => b-b'A',
            b'a'..=b'z' => b-b'a'+26,
            b'0'..=b'9' => b-b'0'+52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            _ => return Err(Error::Malformed),
        };
        bits = (bits<<6) | u32::from(n);
        held += 6;
        if held >= 8 {
            held -= 8;
            out.push((bits>>held) as u8);
            bits &= (1<<held)-1;
        }
    }
    if bits != 0 { return Err(Error::Malformed); }
    Ok(out)
}

fn stored(api: &dyn Reader, key: &str, body: &Value, file: bool) -> Result<String> {
    if body["size"].as_u64().unwrap_or(0)>MAX_BYTES as u64 { return Err(Error::TooLarge); }
    let inline = body["data"].as_str().unwrap_or("");
    if let Some(remote) = body.get("attachmentId").filter(|_| file || inline.is_empty()) {
        let remote = remote.as_str().filter(|s| (1..=2048).contains(&s.len()) &&
            s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b,b'_'|b'-'))).ok_or(Error::Malformed)?;
        let data = api.get(&format!("{ROOT}/messages/{key}/attachments/{remote}"))?;
        return data["data"].as_str().map(str::to_owned).ok_or(Error::Malformed);
    }
    Ok(inline.to_owned())
}

#[derive(Default)]
struct Parts<'a> {
    plain: Vec<&'a Value>,
    html: Vec<&'a Value>,
    files: Vec<(Value,&'a Value)>,
    count: usize,
}

fn part_id(s: &str) -> bool {
    s.len()<=128 && s.split('.').all(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
}

impl<'a> Parts<'a> {
    fn visit(&mut self, node: &'a Value, key: &str, depth: usize, nested: bool) -> Result<()> {
        self.count += 1;
        if depth>32 || self.count>1024 { return Err(Error::TooLarge); }
        let name = node["filename"].as_str().unwrap_or("");
        let mime = node["mimeType"].as_str().unwrap_or("");
        if !name.is_empty() {
            let part = match node["partId"].as_str().filter(|s| !s.is_empty()) {
                Some(n) if part_id(n) => n,
                None if depth==0 => "top",
                _ => return Err(Error::Malformed),
            };
            let mut file = json!({"ref":format!("gmail:att:{key}:{part}"),"name":name});
            if !mime.is_empty() { file["type"] = json!(mime); }
            if let Some(size) = node["body"].get("size") {
                file["size"] = json!(size.as_u64().ok_or(Error::Malformed)?);
            }
            self.files.push((file,&node["body"]));
        } else if !nested {
            match mime {
                "text/plain" => self.plain.push(&node["body"]),
                "text/html" => self.html.push(&node["body"]),
                _ => {}
            }
        }
        for child in rows(node,"parts")? {
            self.visit(child,key,depth+1,nested || !name.is_empty())?;
        }
        Ok(())
    }

    fn body(&self, api: &dyn Reader, key: &str) -> Result<String> {
        let html = self.plain.is_empty();
        let mut result = String::new();
        let parts = if html { &self.html } else { &self.plain };
        if parts.len()>64 { return Err(Error::TooLarge); }
        for part in parts {
            let bytes = decode(&stored(api,key,part,false)?)?;
            let s = String::from_utf8_lossy(&bytes);
            if !result.is_empty() { result.push('\n'); }
            if html { result.push_str(&text(&s)); } else { result.push_str(&s); }
            if result.len()>MAX_BYTES { return Err(Error::TooLarge); }
        }
        Ok(result)
    }
}

fn key(s: &str) -> bool {
    (1..=256).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric())
}

pub fn attachment(api: &dyn Reader, reference: &str) -> Result<Value> {
    let reference = reference.trim();
    let (msg,part) = reference.strip_prefix("gmail:att:").and_then(|s| s.split_once(':'))
        .filter(|(m,p)| key(m) && (*p=="top" || part_id(p))).ok_or(Error::Invalid)?;
    let message = api.get(&format!("{ROOT}/messages/{msg}?format=full"))?;
    if message["id"]!=msg { return Err(Error::Malformed); }
    let mut parts = Parts::default();
    parts.visit(&message["payload"],msg,0,false)?;
    let mut matches = parts.files.into_iter().filter(|(f,_)| f["ref"]==reference);
    let (mut file,body) = matches.next().ok_or(Error::Missing)?;
    if matches.next().is_some() { return Err(Error::Malformed); }
    let mut data = stored(api,msg,body,true)?.replace('-',"+").replace('_',"/");
    let size = decode(&data)?.len();
    if file["size"].as_u64().is_some_and(|n| n!=size as u64) { return Err(Error::Malformed); }
    while data.len()%4 != 0 { data.push('='); }
    file["data"] = Value::String(data);
    Ok(file)
}

fn units(s: &str) -> usize { s.encode_utf16().count() }

fn clip(s: &str, limit: usize) -> &str {
    let mut len = 0;
    for (i,c) in s.char_indices() {
        len += c.len_utf16();
        if len>limit { return &s[..i]; }
    }
    s
}

fn who(message: &Value, name: &str) -> Result<String> {
    let s = header(message,name)?;
    let value = clip(s,2000);
    Ok(if value.len()==s.len() { value.to_owned() } else { format!("{value} (cut)") })
}

pub fn read(api: &dyn Reader, account: &str, reference: &str, offset: usize) -> Result<Value> {
    let raw = reference.trim();
    let (kind,target) = target(raw,account)?;
    let thread = kind=="thread";
    if !key(&target) || account.is_empty() { return Err(Error::Invalid); }
    let route = if thread { "threads" } else { "messages" };
    let data = api.get(&format!("{ROOT}/{route}/{target}?format=full"))?;
    if data["id"].as_str()!=Some(target.as_str()) { return Err(Error::Malformed); }
    let messages = if thread { rows(&data,"messages")? } else { std::slice::from_ref(&data) };
    let mut out = json!({"account":account,"ref":format!("gmail:thread:{target}"),"subject":""});
    let mut views = Vec::new();
    let (mut seen,mut shown) = (0usize,0usize);
    for (i,m) in messages.iter().enumerate() {
        let msg = m["id"].as_str().filter(|s| key(s)).ok_or(Error::Malformed)?;
        let tid = m["threadId"].as_str().filter(|s| key(s)).ok_or(Error::Malformed)?;
        if thread && tid!=target.as_str() { return Err(Error::Malformed); }
        if i==0 {
            out["ref"] = json!(format!("gmail:thread:{tid}"));
            out["subject"] = json!(header(m,"Subject")?);
        }
        let mut parts = Parts::default();
        if let Some(node) = m.get("payload") { parts.visit(node,msg,0,false)?; }
        let (from,to,cc) = (who(m,"From")?,who(m,"To")?,who(m,"Cc")?);
        let frame = 300 + units(&from)+units(&to)+units(&cc)+250*parts.files.len();
        let room = PAGE.saturating_sub(shown+frame);
        if !views.is_empty() && room==0 { out["nextOffset"]=json!(seen); break; }
        let raw_body = parts.body(api,msg)?;
        let body = raw_body.trim();
        let len = units(&body);
        let start = offset.saturating_sub(seen);
        seen += len.max(1);
        if offset>=seen { continue; }
        let prefix = clip(&body,start);
        if units(prefix)!=start { return Err(Error::Invalid); }
        let slice = clip(&body[prefix.len()..],room.max(2000));
        let end = start+units(slice);
        shown += frame+end-start;
        let mut view = json!({"ref":format!("gmail:msg:{msg}"),"from":from,"to":to,
            "at":timestamp(m)?,"body":slice,"attachments":parts.files.into_iter().map(|(v,_)|v).collect::<Vec<_>>()});
        if !cc.is_empty() { view["cc"]=json!(cc); }
        if start>0 || end<len { view["part"]=json!({"from":start,"to":end,"of":len}); }
        views.push(view);
        if end<len { out["nextOffset"]=json!(seen-len+end); break; }
    }
    out["messages"]=Value::Array(views);
    Ok(out)
}

mod compose;
pub(super) use compose::{draft,exact_raw};
