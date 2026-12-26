//! Calendar and People APIs. Host admission precedes every provider exchange.
use super::{Workspace,Error,Result,encode,rows,page};
use serde_json::{Value,json};
use std::time::{SystemTime,UNIX_EPOCH};
mod time;
mod changes;
mod contacts;
mod free;
use time::{Zone,DAY,iso};

const BASE:&str = "/calendar/v3";

fn string(v:&Value)->Result<&str> {
    v.as_str().filter(|s| !s.trim().is_empty()).ok_or(Error::Invalid)
}

fn key(v:&Value)->Result<&str> {
    v["id"].as_str().filter(|s| !s.is_empty() && *s!="." && *s!=".." && s.len()<=2048 &&
        !s.chars().any(char::is_control)).ok_or(Error::Malformed)
}

fn event_id(s:&str)->Result<&str> {
    if s.is_empty() || s.len()>2048 || !s.bytes().all(|b| b.is_ascii_alphanumeric() || b==b'_') {
        return Err(Error::Invalid);
    }
    Ok(s)
}

fn segment(s:&str)->String { encode(s).replace('+',"%20") }
fn name(c:&Value)->Result<&str> {
    Ok(c["summaryOverride"].as_str().or(c["summary"].as_str()).unwrap_or(key(c)?))
}
fn zone(c:&Value)->&str { c["timeZone"].as_str().unwrap_or("UTC") }

fn entries(api:&dyn Workspace)->Result<Vec<Value>> {
    let mut list = Vec::new();
    let mut cursor = String::new();
    for _ in 0..20 {
        let data = api.request("calendar","GET",&format!("{BASE}/users/me/calendarList?maxResults=250{cursor}"),None)?;
        let items = rows(&data,"items")?;
        if items.len()>250 { return Err(Error::Malformed); }
        for item in items { key(item)?; list.push(item.clone()); }
        let Some(token) = data.get("nextPageToken") else { return Ok(list) };
        let token = token.as_str().filter(|s| !s.is_empty() && s.len()<=2048).ok_or(Error::Malformed)?;
        cursor = format!("&pageToken={}",encode(token));
    }
    Err(Error::TooLarge)
}

fn pick(api:&dyn Workspace,wanted:&str)->Result<Value> {
    let wanted = wanted.trim();
    if wanted=="primary" || wanted.contains('@') {
        match api.request("calendar","GET",&format!("{BASE}/users/me/calendarList/{}",segment(wanted)),None) {
            Ok(c) => {
                if wanted!="primary" && key(&c)?!=wanted { return Err(Error::Malformed); }
                return Ok(c);
            }
            Err(Error::Missing) => {}
            Err(e) => return Err(e),
        }
    }
    let needle = wanted.to_lowercase();
    let mut matching = entries(api)?.into_iter().filter(|c| name(c).is_ok_and(|n| n.to_lowercase()==needle));
    let first = matching.next().ok_or(Error::Missing)?;
    if matching.next().is_some() { return Err(Error::Invalid); }
    Ok(first)
}

fn live(api:&dyn Workspace,route:&str,s:&str)->Result<Value> {
    let id = event_id(s)?;
    let event = api.request("calendar","GET",&format!("{route}/{id}"),None)?;
    if key(&event)?!=id { return Err(Error::Malformed); }
    if event["status"]=="cancelled" { return Err(Error::Missing); }
    Ok(event)
}

fn optional(out:&mut Value,k:&str,s:Option<&str>) {
    if let Some(s) = s.filter(|s| !s.is_empty()) { out[k]=json!(s); }
}

fn summary(cal:&str,e:&Value,full:bool)->Result<Value> {
    let when = |k:&str| e[k]["dateTime"].as_str().or(e[k]["date"].as_str()).unwrap_or("");
    let mut guests = Vec::new();
    for guest in rows(e,"attendees")? {
        let reply = match guest["responseStatus"].as_str() {
            Some(s @ ("accepted"|"declined"|"tentative")) => s,
            _ => "needsAction",
        };
        let mut row = json!({"email":guest["email"].as_str().unwrap_or(""),"response":reply});
        optional(&mut row,"name",guest["displayName"].as_str());
        for k in ["organizer","self"] { if guest[k]==true { row[k]=json!(true); } }
        guests.push(row);
    }
    let mut view = json!({
        "ref":format!("calendar:{cal}:event:{}",event_id(key(e)?)?),
        "title":e["summary"].as_str().unwrap_or("(no title)"),
        "start":when("start"),"end":when("end"),"allDay":e["start"].get("dateTime").is_none(),
        "attendees":guests,"recurring":e.get("recurringEventId").is_some() || e.get("recurrence").is_some()
    });
    for k in ["location","status"] { optional(&mut view,k,e[k].as_str()); }
    let video = e["conferenceData"]["entryPoints"].as_array().and_then(|a|
        a.iter().find(|v| v["entryPointType"]=="video")).and_then(|v| v["uri"].as_str());
    optional(&mut view,"meetUrl",e["hangoutLink"].as_str().or(video));
    if full {
        for k in ["description","htmlLink"] { optional(&mut view,k,e[k].as_str()); }
        optional(&mut view,"organizer",e["organizer"]["displayName"].as_str().or(e["organizer"]["email"].as_str()));
    }
    Ok(view)
}

pub fn run(api:&dyn Workspace, account:&str, action:&str, p:&Value)->Result<Value> {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_err(|_| Error::Unavailable)?.as_millis() as i64;
    run_at(api,account,action,p,now)
}

pub fn run_at(api:&dyn Workspace,account:&str,action:&str,p:&Value,now:i64)->Result<Value> {
    if account.is_empty() || !p.is_object() || !(0..253_400_000_000_000).contains(&now) { return Err(Error::Invalid); }
    if action=="google.contacts.find" { return contacts::find(api,account,string(&p["query"])?.trim()); }
    let op = action.strip_prefix("google.calendar.").ok_or(Error::Invalid)?;
    let target = match op {
        "calendars" => {
            let all = entries(api)?;
            let tz = all.iter().find(|v| v["primary"]==true).map(zone).unwrap_or("UTC");
            let mut calendars = Vec::new();
            for c in &all {
                calendars.push(json!({"id":key(c)?,"name":name(c)?,"primary":c["primary"]==true,
                    "access":c["accessRole"].as_str().unwrap_or("reader")}));
            }
            return Ok(json!({"account":account,"now":now,"timeZone":tz,"calendars":calendars}));
        }
        "suggestTime" => return free::suggest(api,account,p,now),
        "list"|"create" => None,
        "get"|"update"|"respond"|"delete" => Some(string(&p["ref"])?.trim()),
        _ => return Err(Error::Invalid),
    };
    let mut wanted = p["calendar"].as_str().unwrap_or("primary");
    let mut event = None;
    if let Some(raw) = target {
        let id = if let Some(s) = raw.strip_prefix("calendar:") {
            let (calendar,id) = s.rsplit_once(":event:").ok_or(Error::Invalid)?;
            if calendar.is_empty() { return Err(Error::Invalid); }
            wanted = calendar;
            id
        } else { raw };
        event = Some(event_id(id)?);
    }
    let c = pick(api,wanted)?;
    let cal = key(&c)?;
    let route = format!("{BASE}/calendars/{}/events",segment(cal));
    let mut out = json!({"account":account,"now":now,"timeZone":zone(&c),"calendar":{"id":cal,"name":name(&c)?}});
    if op=="list" {
        let tz = Zone(api,zone(&c));
        let from = match p["from"].as_str() {
            Some(s) => tz.bound(s,false)?,
            None => tz.local(tz.day(now)?*DAY)?,
        };
        let to = match p["to"].as_str() {
            Some(s) => tz.bound(s,true)?,
            None => tz.local((tz.day(now.max(from))?+2)*DAY)?,
        };
        if from>=to { return Err(Error::Invalid); }
        let mut url = format!("{route}?timeMin={}&timeMax={}&singleEvents=true&orderBy=startTime&maxResults=20",encode(&iso(from)),encode(&iso(to)));
        if let Some(cursor) = p["pageToken"].as_str() { url.push_str(&format!("&pageToken={}",encode(cursor))); }
        let data = api.request("calendar","GET",&url,None)?;
        let items = rows(&data,"items")?;
        if items.len()>20 { return Err(Error::Malformed); }
        out["events"]=Value::Array(items.iter().filter(|e| e["status"]!="cancelled")
            .map(|e| summary(cal,e,false)).collect::<Result<Vec<_>>>()?);
        out["from"]=json!(iso(from));
        out["to"]=json!(iso(to));
        page(&data,&mut out)?;
    } else {
        let old = event.map(|id| live(api,&route,id)).transpose()?;
        if op=="get" {
            out["event"]=summary(cal,old.as_ref().ok_or(Error::Invalid)?,true)?;
        } else {
            changes::apply(api,op,p,&route,old,&mut out)?;
        }
    }
    Ok(out)
}
