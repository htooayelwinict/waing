//! Free/busy slot selection in the selected account's calendar timezone.
use super::{Error, Result, Workspace, json, rows};
use super::time::{Zone, DAY, iso};
use serde_json::Value;

const MAX_DAYS: i64 = 14;
const DEFAULT_DAYS: i64 = 7;
const MINUTE: i64 = 60_000;

fn addresses(value: &Value) -> Result<Vec<String>> {
    let values=value.as_array().filter(|v|(1..=49).contains(&v.len())).ok_or(Error::Invalid)?;
    let mut out: Vec<String> = Vec::new();
    for value in values { let email=value.as_str().map(str::trim).filter(|s|s.len()<=512&&s.contains('@')&&!s.chars().any(char::is_whitespace)).ok_or(Error::Invalid)?; if !out.iter().any(|v|v.eq_ignore_ascii_case(email)){out.push(email.to_ascii_lowercase());} }
    Ok(out)
}
fn duration(value: &Value) -> Result<i64> {
    super::time::duration(value.as_str().ok_or(Error::Invalid)?)
}
fn hours(value:Option<&str>)->Result<(i64,i64,String,String)>{
    let value=value.unwrap_or("09:00-17:00").trim(); let (from,to)=value.split_once('-').ok_or(Error::Invalid)?;
    let parse = |v: &str| {
        let (h, m) = v.trim().split_once(':')?;
        if !h.bytes().chain(m.bytes()).all(|b| b.is_ascii_digit()) {
            return None;
        }
        let h = h.parse::<u16>().ok()?;
        let m = m.parse::<u16>().ok()?;
        (h < 24 && m < 60 || h == 24 && m == 0).then(|| i64::from(h) * 60 + i64::from(m))
    };
    let (from,to)=(parse(from).ok_or(Error::Invalid)?,parse(to).ok_or(Error::Invalid)?); if from>=to{return Err(Error::Invalid);} Ok((from,to,format!("{:02}:{:02}",from/60,from%60),format!("{:02}:{:02}",to/60,to%60)))
}
fn weekday(day:i64)->i64{(day+4).rem_euclid(7)}
fn primary(api:&dyn Workspace)->Result<Value>{
    let data=api.request("calendar","GET","/calendar/v3/users/me/calendarList/primary",None)?;
    data["id"].as_str().filter(|s|!s.is_empty()).ok_or(Error::Malformed)?; Ok(data)
}
fn windows(api:&dyn Workspace, p:&Value, now:i64, zone:&Zone<'_>)->Result<(i64,i64)>{
    let from=p["from"].as_str().map(|s|zone.bound(s,false)).transpose()?.unwrap_or(now).max(now);
    let end_default=zone.local((zone.day(from)?+DEFAULT_DAYS)*DAY)?;
    let to=p["to"].as_str().map(|s|zone.bound(s,true)).transpose()?.unwrap_or(end_default).min(from+MAX_DAYS*DAY);
    (to>from).then_some((from,to)).ok_or(Error::Invalid)
}
pub fn suggest(api:&dyn Workspace, account:&str, p:&Value, now:i64)->Result<Value>{
    let people=addresses(&p["with"])?; let minutes=duration(&p["duration"])?; let (opening,closing,from_hour,to_hour)=hours(p["hours"].as_str())?;
    let calendar=primary(api)?; let timezone=calendar["timeZone"].as_str().unwrap_or("UTC"); let zone=Zone(api,timezone); let (from,to)=windows(api,p,now,&zone)?;
    let items=std::iter::once(json!({"id":"primary"})).chain(people.iter().map(|id|json!({"id":id}))).collect::<Vec<_>>();
    let body=json!({"timeMin":iso(from),"timeMax":iso(to),"timeZone":timezone,"items":items});
    let data=api.request("calendar","POST","/calendar/v3/freeBusy",Some(&body))?; let calendars=data["calendars"].as_object().ok_or(Error::Malformed)?;
    let mut busy = Vec::new();
    let mut unknown = Vec::new();
    for id in std::iter::once("primary").chain(people.iter().map(String::as_str)) {
        let Some(entry) = calendars.get(id) else {
            if id == "primary" {
                return Err(Error::Unavailable);
            }
            unknown.push(json!({"email":id,"reason":"notFound"}));
            continue;
        };
        if !rows(entry, "errors")?.is_empty() {
            if id == "primary" {
                return Err(Error::Unavailable);
            }
            unknown.push(json!({"email":id,"reason":"unavailable"}));
            continue;
        }
        for span in entry["busy"].as_array().ok_or(Error::Malformed)? {
            let instant = |key: &str| span[key].as_str()
                .and_then(|s| super::time::parse_precise(s, &zone))
                .ok_or(Error::Malformed);
            let (start, end) = (instant("start")?, instant("end")?);
            if end <= start {
                return Err(Error::Malformed);
            }
            busy.push((start.0, end.0 + i64::from(end.1 != 0)));
        }
    }
    let length=minutes*MINUTE; let step=if minutes<30{15}else{30}*MINUTE; let mut slots=Vec::new(); let mut day=zone.day(from)?;
    while slots.len()<10 && zone.local(day*DAY)?<to { if !matches!(weekday(day),0|6) { let open=zone.local(day*DAY+opening*MINUTE)?; let close=if closing==1440 {zone.local((day+1)*DAY)?}else{zone.local(day*DAY+closing*MINUTE)?}.min(to); let mut picked=0; let mut last=i64::MIN/2; let mut start=open; while start+length<=close && picked<3 { let end=start+length; if start>=from&&start>=last+90*MINUTE&&!busy.iter().any(|(a,b)|*a<end&&*b>start) {slots.push(json!({"start":iso(start),"end":iso(end)}));picked+=1;last=start;if slots.len()>=10{break;}} start+=step; } } day+=1; }
    Ok(json!({"account":account,"now":now,"timeZone":timezone,"durationMinutes":minutes,"hours":{"from":from_hour,"to":to_hour},"from":iso(from),"to":iso(to),"people":people,"unknown":unknown,"slots":slots}))
}

#[test]
fn free_busy_addresses_preserve_first_seen_order_after_normalization() {
    let participants = json!([" B@example.invalid ", "a@example.invalid", "b@EXAMPLE.invalid"]);
    assert_eq!(
        addresses(&participants).unwrap(),
        ["b@example.invalid", "a@example.invalid"]
    );
    assert!(addresses(&json!(["bad address@example.invalid"])).is_err());
}

#[test]
fn e16_duration_requires_valid_components() {
    for (text, expected) in [("1h",60),("1h30m",90),("90m",90),("30",30),("24h",1440)] {
        assert_eq!(duration(&json!(text)).unwrap(),expected,"{text}");
    }
    for text in ["1hx","1h-1m","x90m","30mm","0h","24h1m","999999999999999999h99m"] {
        assert!(duration(&json!(text)).is_err(),"{text}");
    }
}

#[test]
fn e16_invalid_clock_fields_do_not_shift_the_window() {
    assert_eq!(hours(Some("09:00-24:00")).unwrap().1, 1440);
    for window in ["09:00-10:-1", "09:00-+11:00", "09:00-24:01"] {
        assert!(hours(Some(window)).is_err(), "{window}");
    }
}

#[test]
fn e16_incomplete_primary_calendar_is_not_free() {
    struct Calendar(Value);
    impl Workspace for Calendar {
        fn request(&self, _: &'static str, method: &'static str, _: &str, _: Option<&Value>) -> Result<Value> {
            match method {
                "GET" => Ok(json!({"id":"primary","timeZone":"UTC"})),
                "POST" => Ok(json!({"calendars":{"primary":self.0, "guest@example.invalid":{"busy":[]}}})),
                _ => Err(Error::Denied),
            }
        }
    }
    let query = json!({"with":["guest@example.invalid"],"duration":"30m"});
    for malformed in [
        json!({}),
        json!({"busy":[],"errors":"unknown"}),
        json!({"busy":[{"start":"2027-01-04T10:00:00Z","end":"2027-01-04T09:00:00Z"}]}),
    ] {
        assert!(suggest(&Calendar(malformed.clone()), "owner@example.invalid", &query, 1_799_020_800_000).is_err(), "{malformed}");
    }
    assert!(suggest(&Calendar(json!({"busy":[]})), "owner@example.invalid", &query, 1_799_020_800_000).is_ok());
}

#[test]
fn e16_busy_until_fraction_of_a_second_blocks_slot_at_boundary() {
    struct Calendar;
    impl Workspace for Calendar {
        fn request(&self, _: &'static str, method: &'static str, _: &str, _: Option<&Value>) -> Result<Value> {
            match method {
                "GET" => Ok(json!({"id":"primary","timeZone":"UTC"})),
                "POST" => Ok(json!({"calendars":{"primary":{"busy":[
                    {"start":"2027-01-04T09:00:00Z","end":"2027-01-04T09:30:00.500Z"},
                    {"start":"2027-01-04T10:00:00Z","end":"2027-01-04T10:00:00.000000001Z"}
                ]},"guest@example.invalid":{"busy":[]}}})),
                _ => Err(Error::Denied),
            }
        }
    }
    let query = json!({"with":["guest@example.invalid"],"duration":"30m","hours":"09:00-11:00"});
    let result = suggest(&Calendar, "owner@example.invalid", &query, 1_799_020_800_000).unwrap();
    assert_eq!(result["slots"][0]["start"], "2027-01-04T10:30:00.000Z");
}

#[test]
fn e16_rejects_bad_offsets() {
    struct Clock;
    impl Workspace for Clock {
        fn request(&self, _: &'static str, _: &'static str, _: &str, _: Option<&Value>) -> Result<Value> {
            Err(Error::Denied)
        }
    }
    let parse = |suffix: &str| super::time::parse_instant(
        &format!("2027-01-04T09:00:00{suffix}"), &Zone(&Clock, "UTC"));
    for bad in ["+24:00", "-05:60", "+9999", "+1:00", ".Z", "+1€"] {
        assert_eq!(parse(bad), None, "{bad}");
    }
    assert_eq!(parse(".500+06:30").unwrap(), parse("+0630").unwrap() + 500);
}
