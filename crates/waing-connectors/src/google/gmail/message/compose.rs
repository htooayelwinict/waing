//! Build a Gmail draft. Only the separate send operation delivers mail.
use super::*;
use std::collections::HashSet;

fn b64(bytes: &[u8]) -> String {
    const TABLE: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3)*4);
    for group in bytes.chunks(3) {
        let n = (usize::from(group[0])<<16) |
            (usize::from(*group.get(1).unwrap_or(&0))<<8) | usize::from(*group.get(2).unwrap_or(&0));
        for i in 0..4 {
            out.push(if i>group.len() { '=' } else { TABLE[(n>>(18-i*6))&63] as char });
        }
    }
    out
}

fn encoded(s: &str) -> Result<String> {
    if s.chars().any(char::is_control) { return Err(Error::Invalid); }
    if s.is_ascii() && s.len()<=76 { return Ok(s.to_owned()); }
    let mut rest = s;
    let mut words = Vec::new();
    while !rest.is_empty() {
        let mut end = rest.len().min(45);
        while !rest.is_char_boundary(end) { end-=1; }
        words.push(format!("=?UTF-8?B?{}?=", b64(&rest.as_bytes()[..end])));
        rest = &rest[end..];
    }
    Ok(words.join("\r\n "))
}

fn mailbox(s: &str) -> &str {
    s.strip_suffix('>').and_then(|v| v.rsplit_once('<')).map(|(_,addr)| addr.trim()).unwrap_or(s.trim())
}

fn recipient(s: &str) -> Result<String> {
    let addr = mailbox(s);
    let (user,domain) = addr.split_once('@').ok_or(Error::Invalid)?;
    if user.is_empty() || domain.contains('@') || !domain.contains('.') || domain.split('.').any(str::is_empty)
        || addr.len()>320 || !addr.bytes().all(|b| b.is_ascii_graphic() && !b"<>(),;:\"[]\\".contains(&b)) {
        return Err(Error::Invalid);
    }
    if s==addr { return Ok(s.to_owned()); }
    let name = s.rsplit_once('<').ok_or(Error::Invalid)?.0.trim().trim_matches('"');
    if name.contains(['<','>']) { return Err(Error::Invalid); }
    if name.is_empty() { return Ok(addr.to_owned()); }
    let label = encoded(name)?;
    if label.starts_with("=?") { return Ok(format!("{label} <{addr}>")); }
    Ok(format!("\"{}\" <{addr}>",label.replace('\\',"\\\\").replace('"',"\\\"")))
}

fn part(raw: &mut String, data: &[u8]) {
    raw.push_str("Content-Transfer-Encoding: base64\r\n\r\n");
    let encoded = b64(data);
    for line in encoded.as_bytes().chunks(76) {
        raw.push_str(std::str::from_utf8(line).unwrap_or_default());
        raw.push_str("\r\n");
    }
}

#[derive(Default)]
struct Draft {
    to: Vec<String>,
    cc: Vec<String>,
    bcc: Vec<String>,
    subject: String,
    body: String,
    thread: Option<String>,
    reply: String,
    references: String,
    files: Vec<(String,String,Vec<u8>)>,
    bytes: usize,
}

impl Draft {
    fn attach(&mut self,name: &str,mime: &str,data: &str) -> Result<()> {
        if name.trim().is_empty() || name.chars().any(char::is_control) || name.len()>1024 {
            return Err(Error::Invalid);
        }
        let bytes = decode(data)?;
        self.bytes += bytes.len();
        if self.bytes>MAX_BYTES { return Err(Error::TooLarge); }
        let mime = if mime.contains('/') && mime.bytes().all(|b| b.is_ascii_alphanumeric() || b"/.+-_".contains(&b)) {
            mime
        } else { "application/octet-stream" };
        self.files.push((name.to_owned(),mime.to_owned(),bytes));
        Ok(())
    }

    fn raw(&self) -> Result<String> {
        let mut raw = String::new();
        for (field,addresses) in [("To",&self.to),("Cc",&self.cc),("Bcc",&self.bcc)] {
            if addresses.is_empty() { continue; }
            let values = addresses.iter().map(|a| recipient(a)).collect::<Result<Vec<_>>>()?;
            raw.push_str(&format!("{field}: {}\r\n",values.join(",\r\n ")));
        }
        for (field,s) in [("In-Reply-To",&self.reply),("References",&self.references)] {
            if s.is_empty() { continue; }
            if !s.is_ascii() || s.chars().any(char::is_control) || s.len()>970 { return Err(Error::Invalid); }
            raw.push_str(&format!("{field}: {s}\r\n"));
        }
        raw.push_str(&format!("Subject: {}\r\nMIME-Version: 1.0\r\n",encoded(&self.subject)?));
        // An underscore cannot appear in the standard Base64 parts.
        let boundary = "waing_gmail_mixed";
        if !self.files.is_empty() {
            raw.push_str(&format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n--{boundary}\r\n"));
        }
        raw.push_str("Content-Type: text/plain; charset=UTF-8\r\n");
        part(&mut raw,self.body.as_bytes());
        for (name,mime,data) in &self.files {
            let file = encode(name).replace('+',"%20");
            raw.push_str(&format!("--{boundary}\r\nContent-Type: {mime}\r\nContent-Disposition: attachment; filename*=UTF-8''{file}\r\n"));
            part(&mut raw,data);
        }
        if !self.files.is_empty() { raw.push_str(&format!("--{boundary}--\r\n")); }
        Ok(b64(raw.as_bytes()).trim_end_matches('=').replace('+',"-").replace('/',"_"))
    }
}

fn original(api: &dyn Reader, account: &str, reference: &str) -> Result<Value> {
    let (kind,key) = target(reference,account)?;
    let route = if kind=="msg" { "messages" } else { "threads" };
    let mut result = api.get(&format!("{ROOT}/{route}/{key}?format=full"))?;
    if result["id"].as_str()!=Some(key.as_str()) { return Err(Error::Malformed); }
    if kind=="msg" { return Ok(result); }
    let messages = result["messages"].as_array_mut().ok_or(Error::Malformed)?;
    for m in messages.iter_mut().rev() {
        if m["threadId"].as_str()!=Some(key.as_str()) { return Err(Error::Malformed); }
        if !rows(m,"labelIds")?.iter().any(|v| v=="DRAFT") { return Ok(m.take()); }
    }
    Err(Error::Missing)
}

fn people(s: &str) -> Result<Vec<String>> {
    Ok(addresses(s)?.into_iter().map(str::to_owned).collect())
}

fn prefix(s: &str,reply: bool) -> String {
    let lower = s.to_ascii_lowercase();
    if reply {
        if lower.starts_with("re:") { s.to_owned() } else { format!("Re: {s}") }
    } else if lower.starts_with("fw:") || lower.starts_with("fwd:") {
        s.to_owned()
    } else { format!("Fwd: {s}") }
}

pub(in crate::google::gmail) fn draft(api: &dyn Workspace, account: &str, p: &Value) -> Result<Value> {
    let reader = Mail(api);
    let revision = p["draft"].as_str().map(draft_id).transpose()?;
    let reply = p["replyTo"].as_str();
    let forward = p["forward"].as_str();
    if [reply,forward,revision].iter().flatten().count()>1 || (p["replyAll"]==true && reply.is_none()) {
        return Err(Error::Invalid);
    }
    let entries = |name| strings(p,name).map(|items| items.into_iter().map(str::to_owned).collect::<Vec<_>>());
    let mut d = Draft {
        to: entries("to")?,cc: entries("cc")?,bcc: entries("bcc")?,
        subject: p["subject"].as_str().unwrap_or("").to_owned(),
        body: p["body"].as_str().unwrap_or("").to_owned(),
        ..Draft::default()
    };
    let mut kind = "new";
    let source = if let Some(key) = revision {
        let mut old = reader.get(&format!("{ROOT}/drafts/{key}?format=full"))?;
        if old["id"]!=key { return Err(Error::Malformed); }
        Some(old["message"].take())
    } else if let Some(reference) = reply.or(forward) {
        Some(original(&reader,account,reference)?)
    } else { None };
    if let Some(m) = source {
        let msg = m["id"].as_str().filter(|s| key(s)).ok_or(Error::Malformed)?;
        let tid = m["threadId"].as_str().filter(|s| key(s)).ok_or(Error::Malformed)?;
        let mut parts = Parts::default();
        if let Some(node) = m.get("payload") { parts.visit(node,msg,0,false)?; }
        let subject = header(&m,"Subject")?;
        let sender = header(&m,"From")?;
        let date = header(&m,"Date")?;
        let to = header(&m,"To")?;
        let cc = header(&m,"Cc")?;
        if revision.is_some() {
            d.thread = Some(tid.to_owned());
            if d.to.is_empty() { d.to=people(to)?; }
            if d.cc.is_empty() { d.cc=people(cc)?; }
            if d.bcc.is_empty() { d.bcc=people(header(&m,"Bcc")?)?; }
            if p.get("subject").is_none() { d.subject=subject.to_owned(); }
            if p.get("body").is_none() { d.body=parts.body(&reader,msg)?; }
            d.reply=header(&m,"In-Reply-To")?.to_owned();
            d.references=header(&m,"References")?.to_owned();
            if !d.reply.is_empty() { kind="reply"; }
        } else if reply.is_some() {
            kind="reply";
            d.thread=Some(tid.to_owned());
            let expected = prefix(subject,true);
            if p.get("subject").is_some() && d.subject.trim()!=expected { return Err(Error::Invalid); }
            d.subject=expected;
            let from = mailbox(sender).to_lowercase();
            let mine = from==account.to_lowercase() || rows(&m,"labelIds")?.iter().any(|v| v=="SENT");
            let preferred = header(&m,"Reply-To")?;
            let mut direct = people(if mine { to } else if preferred.is_empty() { sender } else { preferred })?;
            let mut copied = Vec::new();
            if p["replyAll"]==true {
                if !mine { copied.extend(people(to)?); }
                copied.extend(people(cc)?);
            }
            if mine {
                direct.retain(|s| mailbox(s).to_lowercase()!=from);
                copied.retain(|s| mailbox(s).to_lowercase()!=from);
            }
            let mut seen = HashSet::from([account.to_lowercase()]);
            direct.append(&mut d.to);
            copied.append(&mut d.cc);
            direct.retain(|s| seen.insert(mailbox(s).to_lowercase()));
            copied.retain(|s| seen.insert(mailbox(s).to_lowercase()));
            d.to=direct;
            d.cc=copied;
            d.reply=header(&m,"Message-ID")?.to_owned();
            d.references=format!("{} {}",header(&m,"References")?,d.reply).trim().to_owned();
            d.body.push_str(&format!("\n\nOn {date}, {sender} wrote:"));
            for line in parts.body(&reader,msg)?.trim().split('\n') {
                d.body.push_str("\n>");
                if !line.is_empty() { d.body.push(' '); d.body.push_str(line); }
            }
        } else {
            kind="forward";
            if p.get("subject").is_none() { d.subject=prefix(subject,false); }
            d.body.push_str(&format!("\n\n---------- Forwarded message ---------\nFrom: {sender}\nDate: {date}\nSubject: {subject}\nTo: {to}"));
            if !cc.is_empty() { d.body.push_str(&format!("\nCc: {cc}")); }
            d.body.push_str("\n\n");
            d.body.push_str(parts.body(&reader,msg)?.trim());
        }
        if reply.is_none() {
            for (file,body) in parts.files {
                let data = stored(&reader,msg,body,true)?;
                d.attach(file["name"].as_str().ok_or(Error::Malformed)?,
                    file["type"].as_str().unwrap_or(""),&data)?;
            }
        }
    } else if d.subject.trim().is_empty() { return Err(Error::Invalid); }
    if d.to.is_empty() && d.cc.is_empty() && d.bcc.is_empty() { return Err(Error::Invalid); }
    for file in rows(p,"attachments")? {
        d.attach(file["name"].as_str().ok_or(Error::Invalid)?,"",file["data"].as_str().ok_or(Error::Invalid)?)?;
    }
    let mut request = json!({"message":{"raw":d.raw()?}});
    if let Some(thread) = &d.thread { request["message"]["threadId"]=json!(thread); }
    let mut path = format!("{ROOT}/drafts");
    let method = if let Some(key) = revision {
        path.push('/');
        path.push_str(key);
        request["id"]=json!(key);
        "PUT"
    } else { "POST" };
    let saved = api.request("gmail",method,&path,Some(&request))?;
    let draft = saved["id"].as_str().filter(|s| id(s)).ok_or(Error::Malformed)?;
    let msg = saved["message"]["id"].as_str().filter(|s| key(s)).ok_or(Error::Malformed)?;
    let thread = saved["message"]["threadId"].as_str().filter(|s| key(s)).ok_or(Error::Malformed)?;
    if revision.is_some_and(|key| key!=draft) { return Err(Error::Malformed); }
    Ok(json!({"account":account,"ref":format!("gmail:draft:{draft}"),"messageRef":format!("gmail:msg:{msg}"),
        "threadRef":format!("gmail:thread:{thread}"),"kind":kind,"updated":revision.is_some(),
        "to":d.to,"cc":d.cc,"bcc":d.bcc,"subject":d.subject,
        "attachments":d.files.iter().map(|(name,_,_)|name).collect::<Vec<_>>(),
        "link":format!("https://mail.google.com/mail/u/{}/#drafts?compose={msg}",encode(account))}))
}

pub(in crate::google::gmail) fn exact_raw(input:&Value)->Result<String>{
    let fields=input.as_object().ok_or(Error::Invalid)?;
    if fields.keys().any(|s|!matches!(s.as_str(),"to"|"cc"|"bcc"|"subject"|"body"|"inReplyTo"|"attachments")){
        return Err(Error::Invalid)
    }
    let entries=|key:&str|->Result<Vec<String>>{
        let Some(list)=input.get(key) else{return Ok(vec![])};
        let list=list.as_array().filter(|l|l.len()<=50).ok_or(Error::Invalid)?;
        list.iter().map(|v|v.as_str().filter(|s|mailbox(s)==*s).map(String::from).ok_or(Error::Invalid)).collect()
    };
    let reference=input["inReplyTo"].as_str().filter(|s|s.starts_with('<')&&s.ends_with('>')&&s.contains('@')
        &&s[1..s.len()-1].bytes().all(|b|b.is_ascii_graphic()&&b!=b'<'&&b!=b'>')).ok_or(Error::Invalid)?;
    let mut d=Draft{
        to:entries("to")?,cc:entries("cc")?,bcc:entries("bcc")?,
        subject:input["subject"].as_str().filter(|s|s.len()<=512).ok_or(Error::Invalid)?.into(),
        body:input["body"].as_str().filter(|s|!s.is_empty()&&s.len()<=65536).ok_or(Error::Invalid)?.into(),
        reply:reference.into(),references:reference.into(),..Draft::default()
    };
    if d.to.is_empty(){return Err(Error::Invalid)}
    if let Some(files)=input.get("attachments"){
        for file in files.as_array().filter(|a|a.len()<=8).ok_or(Error::Invalid)?{
            let get=|key:&str|file[key].as_str().ok_or(Error::Invalid);
            if get("data")?.len()>MAX_BYTES*2{return Err(Error::TooLarge)}
            d.attach(get("name")?,get("mime")?,get("data")?)?;
        }
    }
    d.raw()
}
