//! Gmail user-relative reads. Never accept a caller-supplied URL.
use super::*;

const ROOT: &str = "/gmail/v1/users/me";

fn header<'a>(message: &'a Value, key: &str) -> Result<&'a str> {
    if message.get("payload").is_none() { return Ok(""); }
    for h in rows(&message["payload"], "headers")? {
        if h["name"].as_str().ok_or(Error::Malformed)?.eq_ignore_ascii_case(key) {
            return h["value"].as_str().ok_or(Error::Malformed);
        }
    }
    Ok("")
}

fn timestamp(message: &Value) -> Result<u64> {
    match message.get("internalDate") {
        None => Ok(0),
        Some(v) => v.as_str().and_then(|s| s.parse().ok()).ok_or(Error::Malformed),
    }
}

fn text(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some((left, right)) = rest.split_once('<') {
        out.push_str(left);
        let Some((tag, tail)) = right.split_once('>') else {
            out.push('<');
            rest = right;
            break;
        };
        if matches!(tag.trim(), "br" | "br/" | "br /" | "/p" | "/div" | "/li") { out.push('\n'); }
        rest = tail;
    }
    out.push_str(rest);
    out.replace("&nbsp;", " ").replace("&lt;", "<").replace("&gt;", ">")
        .replace("&quot;", "\"").replace("&#39;", "'").replace("&amp;", "&")
}

fn summary(api: &dyn Reader, key: &str) -> Result<Option<Value>> {
    let path = format!("{ROOT}/threads/{key}?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Date");
    let data = match api.get(&path) {
        Err(Error::Missing) => return Ok(None),
        other => other?,
    };
    if data["id"] != key { return Err(Error::Malformed); }
    let messages = rows(&data, "messages")?;
    let Some(last) = messages.last() else { return Ok(None); };
    let mut unread = false;
    for message in messages {
        if message["threadId"] != key || !message["id"].as_str().is_some_and(id) {
            return Err(Error::Malformed);
        }
        for label in rows(message, "labelIds")? {
            unread |= label.as_str().ok_or(Error::Malformed)? == "UNREAD";
        }
    }
    Ok(Some(json!({
        "ref": format!("gmail:thread:{key}"),
        "subject": header(&messages[0], "Subject")?,
        "from": header(last, "From")?,
        "at": timestamp(last)?,
        "snippet": text(last["snippet"].as_str().unwrap_or_default()),
        "messages": messages.len(), "unread": unread
    })))
}

pub fn search(api: &dyn Reader, account: &str, query: &str, limit: usize, cursor: Option<&str>) -> Result<Value> {
    if account.is_empty() || query.trim().is_empty() || query.encode_utf16().count() > 2048
        || !(1..=50).contains(&limit) || cursor.is_some_and(|s| s.is_empty() || s.len()>2048) {
        return Err(Error::Invalid);
    }
    let mut path = format!("{ROOT}/threads?q={}&maxResults={limit}", encode(query));
    if let Some(token) = cursor { path.push_str(&format!("&pageToken={}",encode(token))); }
    let data = api.get(&path)?;
    let entries = rows(&data, "threads")?;
    if entries.len() > limit { return Err(Error::Malformed); }
    let keys = entries.iter().map(|row| row["id"].as_str().filter(|s| id(s))
        .ok_or(Error::Malformed)).collect::<Result<Vec<_>>>()?;
    let mut out = json!({"account":account});
    page(&data, &mut out)?;
    if let Some(n) = data.get("resultSizeEstimate") {
        out["estimate"] = json!(n.as_u64().ok_or(Error::Malformed)?);
    }
    let mut threads = Vec::new();
    for group in keys.chunks(10) {
        std::thread::scope(|scope| -> Result<()> {
            let mut jobs = Vec::new();
            for &key in group {
                jobs.push(std::thread::Builder::new().spawn_scoped(scope, move || summary(api,key))
                    .map_err(|_| Error::Unavailable)?);
            }
            for job in jobs {
                if let Some(item) = job.join().map_err(|_| Error::Unavailable)?? { threads.push(item); }
            }
            Ok(())
        })?;
    }
    out["threads"] = Value::Array(threads);
    Ok(out)
}

mod message;
mod reference;
pub use message::{read, attachment};

mod changes;
pub use changes::ExactReply;
pub(super) use changes::write;

fn target(reference: &str, account: &str) -> Result<(&'static str,String)> {
    let parsed = self::reference::parse(reference,account)?;
    Ok((match parsed.kind { self::reference::Kind::Thread => "thread", self::reference::Kind::Message => "msg" },parsed.id))
}

fn draft_id(s: &str) -> Result<&str> {
    let s = s.trim();
    let key = s.strip_prefix("gmail:draft:").unwrap_or(s);
    id(key).then_some(key).ok_or(Error::Invalid)
}

fn strings<'a>(p: &'a Value, name: &str) -> Result<Vec<&'a str>> {
    rows(p,name)?.iter().map(|v| v.as_str().map(str::trim)
        .filter(|s| !s.is_empty() && !s.chars().any(char::is_control)).ok_or(Error::Invalid)).collect()
}

fn addresses(s: &str) -> Result<Vec<&str>> {
    let (mut start,mut quoted,mut escape,mut brackets) = (0,false,false,0i32);
    let mut result = Vec::new();
    for (n,c) in s.char_indices() {
        if c.is_control() { return Err(Error::Malformed); }
        if escape { escape=false; continue; }
        match c {
            '\\' if quoted => escape=true,
            '"' => quoted=!quoted,
            '<' if !quoted => brackets+=1,
            '>' if !quoted => brackets-=1,
            ',' if !quoted && brackets==0 => {
                if !s[start..n].trim().is_empty() { result.push(s[start..n].trim()); }
                start=n+1;
            }
            _ => {}
        }
        if !(0..=1).contains(&brackets) { return Err(Error::Malformed); }
    }
    if quoted || brackets!=0 { return Err(Error::Malformed); }
    if !s[start..].trim().is_empty() { result.push(s[start..].trim()); }
    Ok(result)
}
