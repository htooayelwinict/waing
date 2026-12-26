//! Calendar event mutations. Every provider write has one bounded request.
use super::{Error, Result, Workspace, json, rows, summary};
use super::time::{Zone, DAY, iso, date, parse_instant};
use serde_json::{Value, Map};

fn email(value:&str)->Result<String>{let value=value.trim();let value=value.rsplit_once('<').map(|(_,v)|v.trim_end_matches('>').trim()).unwrap_or(value);(value.len()<=512&&value.contains('@')&&!value.chars().any(char::is_whitespace)).then(||value.to_ascii_lowercase()).ok_or(Error::Invalid)}
fn emails(p:&Value,key:&str)->Result<Vec<String>>{rows(p,key)?.iter().map(|v|v.as_str().ok_or(Error::Invalid).and_then(email)).collect()}
use super::time::duration;
fn recurrence(value:&str)->Result<String>{let value=value.trim();let value=if value.starts_with("RRULE:")||value.starts_with("RDATE:")||value.starts_with("EXDATE:"){value.to_owned()}else{format!("RRULE:{value}")};(!value.chars().any(|c|matches!(c,'\r'|'\n'|' '))&&value.len()<=2048&&value.contains(':')).then_some(value).ok_or(Error::Invalid)}
fn zone(api:&dyn Workspace, raw:Option<&str>, fallback:&str)->Result<String>{let value=raw.unwrap_or(fallback).trim();if value.is_empty()||value.len()>128{return Err(Error::Invalid);}api.zone_offset_ms(value,0)?;Ok(value.to_owned())}
fn event_times(api:&dyn Workspace,p:&Value,timezone:&str,existing:Option<&Value>)->Result<(Value,Value)>{
    let local=Zone(api,timezone);let start=p["start"].as_str().or_else(||existing.and_then(|e|e["start"]["dateTime"].as_str().or_else(||e["start"]["date"].as_str()))).ok_or(Error::Invalid)?;
    if let Some(day)=date(start.trim()) { if p["duration"].is_string(){return Err(Error::Invalid);} let end=match p["end"].as_str(){Some(value)=>date(value).ok_or(Error::Invalid)?,None=>day};if end<day{return Err(Error::Invalid);}return Ok((json!({"date":iso(day*DAY)[..10]}),json!({"date":iso((end+1)*DAY)[..10]}))); }
    if p["allDay"]==true{return Err(Error::Invalid);}let start=parse_instant(start,&local).ok_or(Error::Invalid)?;let end=match p["end"].as_str(){Some(value)=>parse_instant(value,&local).ok_or(Error::Invalid)?,None=>start+p["duration"].as_str().map(duration).transpose()?.unwrap_or(30)*60_000};if end<=start{return Err(Error::Invalid);}Ok((json!({"dateTime":iso(start),"timeZone":timezone}),json!({"dateTime":iso(end),"timeZone":timezone})))
}
fn write_path(route:&str,id:Option<&str>,notify:bool)->String{format!("{}{}?conferenceDataVersion=1&sendUpdates={}",route,id.map(|id|format!("/{id}")).unwrap_or_default(),if notify{"all"}else{"none"})}
fn event_out(api:&dyn Workspace,account:&str,calendar:&Value,event:&Value,now:i64,rest:Value)->Result<Value>{let cal=super::key(calendar)?;let mut out=json!({"account":account,"now":now,"timeZone":super::zone(calendar),"calendar":{"id":cal,"name":super::name(calendar)?},"event":summary(cal,event,false)?});if let Some(rest)=rest.as_object(){for (key,value) in rest {out[key]=value.clone();}}Ok(out)}
fn target(event:&Value,series:bool)->Result<Value>{if series{if event["recurringEventId"].is_string(){return Err(Error::Invalid)}if !event["recurrence"].is_array(){return Err(Error::Invalid)}}else if event["recurrence"].is_array(){return Err(Error::Invalid);}Ok(event.clone())}

pub fn apply(api:&dyn Workspace,op:&str,p:&Value,route:&str,old:Option<Value>,out:&mut Value)->Result<()>{
    let account=out["account"].as_str().ok_or(Error::Malformed)?.to_owned();let now=out["now"].as_i64().ok_or(Error::Malformed)?;let calendar=json!({"id":out["calendar"]["id"],"summary":out["calendar"]["name"],"timeZone":out["timeZone"]});let timezone=out["timeZone"].as_str().unwrap_or("UTC");let notify=p["notify"]!=false;
    if op=="create" { let title=p["title"].as_str().map(str::trim).filter(|v|!v.is_empty()).ok_or(Error::Invalid)?;let timezone=zone(api,p["tz"].as_str(),timezone)?;let(start,end)=event_times(api,p,&timezone,None)?;let guests=emails(p,"with")?;let mut body=json!({"summary":title,"start":start,"end":end});if let Some(value)=p["where"].as_str(){body["location"]=json!(value);}if let Some(value)=p["body"].as_str(){body["description"]=json!(value);}if !guests.is_empty(){body["attendees"]=json!(guests.into_iter().map(|email|json!({"email":email})).collect::<Vec<_>>());}if let Some(value)=p["repeat"].as_str(){body["recurrence"]=json!([recurrence(value)?]);}if p["meet"]==true{body["conferenceData"]=json!({"createRequest":{"requestId":format!("waing-{now}"),"conferenceSolutionKey":{"type":"hangoutsMeet"}}});}let event=api.request("calendar","POST",&write_path(route,None,notify),Some(&body))?;*out=event_out(api,&account,&calendar,&event,now,json!({"action":"created","series":p["repeat"].is_string(),"notified":if notify{event["attendees"].clone()}else{json!([])}}))?;return Ok(()); }
    let initial=old.as_ref().ok_or(Error::Invalid)?;let event=if p["series"]==true&&initial["recurringEventId"].is_string(){let series=super::event_id(initial["recurringEventId"].as_str().unwrap_or_default())?;let event=api.request("calendar","GET",&format!("{route}/{series}"),None)?;if super::key(&event)?!=series{return Err(Error::Malformed);}event}else{target(initial,p["series"]==true)?};let id=super::key(&event)?;
    if op=="delete" { api.request("calendar","DELETE",&write_path(route,Some(id),notify),None)?;*out=event_out(api,&account,&calendar,&event,now,json!({"action":"deleted","series":event["recurrence"].is_array(),"notified":[],"cancelled":event["organizer"]["self"]==true}))?;return Ok(()); }
    let mut patch=Map::new();if op=="respond" {let response=match p["answer"].as_str(){Some("accept")=>"accepted",Some("decline")=>"declined",Some("maybe")=>"tentative",_=>return Err(Error::Invalid)};let mut attendees=rows(&event,"attendees")?.to_vec();let mut mine=false;for attendee in &mut attendees{if attendee["self"]==true{mine=true;attendee["responseStatus"]=json!(response);}}if !mine{return Err(Error::Invalid);}patch.insert("attendees".into(),Value::Array(attendees));}else{if let Some(value)=p["title"].as_str(){patch.insert("summary".into(),json!(value.trim()));}if p.get("where").is_some(){patch.insert("location".into(),p["where"].clone());}if p.get("body").is_some(){patch.insert("description".into(),p["body"].clone());}if p["start"].is_string()||p["end"].is_string()||p["duration"].is_string()||p["tz"].is_string(){let timezone=zone(api,p["tz"].as_str(),event["start"]["timeZone"].as_str().unwrap_or(timezone))?;let(start,end)=event_times(api,p,&timezone,Some(&event))?;patch.insert("start".into(),start);patch.insert("end".into(),end);}let add=emails(p,"with")?;let drop=emails(p,"without")?;if !add.is_empty()||!drop.is_empty(){let mut attendees=rows(&event,"attendees")?.to_vec();attendees.retain(|v|!v["email"].as_str().is_some_and(|email|drop.iter().any(|drop|drop.eq_ignore_ascii_case(email))));for email in add{if !attendees.iter().any(|v|v["email"].as_str().is_some_and(|known|known.eq_ignore_ascii_case(&email))){attendees.push(json!({"email":email}));}}patch.insert("attendees".into(),Value::Array(attendees));}if p["meet"]==true&&event.get("conferenceData").is_none(){patch.insert("conferenceData".into(),json!({"createRequest":{"requestId":format!("waing-{now}"),"conferenceSolutionKey":{"type":"hangoutsMeet"}}}));}if patch.is_empty(){return Err(Error::Invalid);}}
    let updated=api.request("calendar","PATCH",&write_path(route,Some(id),op=="respond"||notify),Some(&Value::Object(patch)))?;let action=if op=="respond"{"responded"}else{"updated"};*out=event_out(api,&account,&calendar,&updated,now,json!({"action":action,"series":updated["recurrence"].is_array(),"notified":[],"response":p["answer"]}))?;Ok(())
}

#[cfg(test)]
mod mutation_tests {
    use super::*;

    struct Calendar;
    impl Workspace for Calendar {
        fn request(&self, service: &'static str, method: &'static str, path: &str, body: Option<&Value>) -> Result<Value> {
            assert_eq!(service, "calendar");
            let route = match method {
                "POST" => "/events",
                "PATCH" => "/events/event1",
                _ => panic!("unexpected provider method"),
            };
            assert_eq!(path, format!("{route}?conferenceDataVersion=1&sendUpdates=none"));
            assert_eq!(body.unwrap()["conferenceData"], json!({
                "createRequest": {
                    "requestId": "waing-42",
                    "conferenceSolutionKey": {"type": "hangoutsMeet"}
                }
            }));
            Ok(json!({"id":"event1","start":{"date":"2026-12-21"},"end":{"date":"2026-12-22"},
                      "attendees":[{"email":"guest@example.org"}]}))
        }
    }

    #[test]
    fn meet_create_and_update_keep_notifications_disabled() {
        for (action, old, resulting_action) in [
            ("create", None, "created"),
            ("update", Some(json!({"id":"event1"})), "updated"),
        ] {
            let mut out = json!({"account":"fixture","now":42,"timeZone":"UTC",
                                 "calendar":{"id":"primary","name":"Fixture"}});
            let mut params = json!({"meet":true,"notify":false});
            if action == "create" {
                params["title"] = json!("Meeting");
                params["start"] = json!("2026-12-21");
            }
            apply(&Calendar, action, &params, "/events", old, &mut out).unwrap();
            assert_eq!(out["action"], resulting_action);
            assert_eq!(out["notified"], json!([]));
        }
    }
}

#[test]
fn e16_event_duration_matches_whole_hour_suggestions() {
    assert_eq!(duration("1h").unwrap(), 60);
    assert!(duration("1hbad").is_err());
    assert!(duration("9223372036854775807h").is_err());
}
