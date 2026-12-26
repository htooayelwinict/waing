//! Calendar wall-clock conversion through the embedding host's timezone adapter.
use super::{Error, Result, Workspace};

pub const DAY: i64 = 86_400_000;
const MINUTE: i64 = 60_000;

pub struct Zone<'a>(pub &'a dyn Workspace, pub &'a str);

impl Zone<'_> {
    fn offset(&self, instant: i64) -> Result<i64> { self.0.zone_offset_ms(self.1, instant) }
    pub fn day(&self, instant: i64) -> Result<i64> { Ok((instant + self.offset(instant)?).div_euclid(DAY)) }
    pub fn local(&self, wall: i64) -> Result<i64> {
        let first = wall - self.offset(wall)?;
        Ok(wall - self.offset(first)?)
    }
    pub fn bound(&self, input: &str, end: bool) -> Result<i64> {
        let input = input.trim();
        if let Some(day) = date(input) {
            return self.local((day + i64::from(end)) * DAY);
        }
        parse_instant(input, self).ok_or(Error::Invalid)
    }
}

pub fn iso(ms: i64) -> String {
    let seconds = ms.div_euclid(1000);
    let day = seconds.div_euclid(86_400);
    let (year, month, date) = civil(day);
    let seconds = seconds.rem_euclid(86_400);
    format!("{year:04}-{month:02}-{date:02}T{:02}:{:02}:{:02}.{:03}Z", seconds / 3600, seconds / 60 % 60, seconds % 60, ms.rem_euclid(1000))
}

pub fn date(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len()!=10 || b[4]!=b'-' || b[7]!=b'-' { return None; }
    let year = number(&b[..4])?; let month = number(&b[5..7])?; let day = number(&b[8..])?;
    if !(1..=12).contains(&month) || day==0 || day>month_days(year,month) { return None; }
    Some(days(year,month,day))
}

pub fn parse_instant(s: &str, zone: &Zone<'_>) -> Option<i64> {
    parse_precise(s, zone).map(|(ms, _)| ms)
}

// Whole milliseconds and remaining nanoseconds, ordered lexicographically.
pub(super) fn parse_precise(s: &str, zone: &Zone<'_>) -> Option<(i64, i64)> {
    let input = s.trim();
    let split = input.find(|c| c=='T' || c==' ')?;
    let (date_part, clock) = input.split_at(split);
    let clock = &clock[1..];
    let day = date(date_part)?;
    let (clock, offset) = if let Some(clock) = clock.strip_suffix('Z').or_else(|| clock.strip_suffix('z')) { (clock, Some(0)) }
        else if let Some(pos) = clock.rfind(|c| c=='+' || c=='-') {
            let (clock, tail) = clock.split_at(pos);
            let sign = if tail.starts_with('-') { -1 } else { 1 };
            let raw = &tail.as_bytes()[1..];
            let (hour, minute) = match raw {
                [a,b,c,d] | [a,b,b':',c,d] => (number(&[*a,*b])?, number(&[*c,*d])?),
                _ => return None,
            };
            if hour > 23 || minute > 59 { return None; }
            (clock, Some(sign * (hour * 60 + minute) * MINUTE))
        } else {(clock,None)};
    let fields: Vec<_> = clock.split(':').collect();
    if !(2..=3).contains(&fields.len()) { return None; }
    let hour = number(fields[0].as_bytes())?; let minute = number(fields[1].as_bytes())?;
    if hour>23 || minute>59 { return None; }
    let seconds = fields.get(2).copied().unwrap_or("00");
    let (whole, nanos) = match seconds.split_once('.') {
        Some((whole, fraction)) if fraction.len() <= 9 => {
            let n = number(fraction.as_bytes())?;
            (whole, n * 10_i64.pow(9 - fraction.len() as u32))
        }
        Some(_) => return None,
        None => (seconds, 0),
    };
    let second = number(whole.as_bytes())?;
    if second > 59 { return None; }
    let wall = (day * 86_400 + hour * 3600 + minute * 60 + second) * 1000 + nanos / 1_000_000;
    let ms = match offset { Some(offset) => wall-offset, None => zone.local(wall).ok()? };
    Some((ms, nanos % 1_000_000))
}

fn number(s: &[u8]) -> Option<i64> { (!s.is_empty() && s.iter().all(u8::is_ascii_digit)).then(|| std::str::from_utf8(s).ok()?.parse().ok()).flatten() }
fn leap(year:i64)->bool { year.rem_euclid(4)==0 && (year.rem_euclid(100)!=0 || year.rem_euclid(400)==0) }
fn month_days(year:i64, month:i64)->i64 { [31,28,31,30,31,30,31,31,30,31,30,31].get((month-1)as usize).copied().unwrap_or(0)+i64::from(month==2&&leap(year)) }
fn days(year:i64, month:i64, day:i64)->i64 { let y=year-i64::from(month<=2); let era=y.div_euclid(400); let yoe=y-era*400; let m=month+if month>2{-3}else{9}; let doy=(153*m+2)/5+day-1; era*146097+yoe*365+yoe/4-yoe/100+doy-719468 }
fn civil(day:i64)->(i64,i64,i64) { let z=day+719468; let era=z.div_euclid(146097); let doe=z-era*146097; let yoe=(doe-doe/1460+doe/36524-doe/146096)/365; let year=yoe+era*400; let doy=doe-(365*yoe+yoe/4-yoe/100); let mp=(5*doy+2)/153; (year+i64::from(mp>=10),mp+if mp<10{3}else{-9},doy-(153*mp+2)/5+1) }

/// Shared by suggested slots and timed events. Bare numbers denote minutes.
pub(super) fn duration(value: &str) -> Result<i64> {
    fn number(part: &str) -> Result<i64> {
        if !part.bytes().all(|b| b.is_ascii_digit()) {
            return Err(Error::Invalid);
        }
        part.parse().map_err(|_| Error::Invalid)
    }

    let text = value.trim();
    let (hours, minutes) = match text.split_once('h') {
        Some((h, "")) => (number(h)?, 0),
        Some((h, m)) => (number(h)?, number(m.strip_suffix('m').unwrap_or(m))?),
        None => (0, number(text.strip_suffix('m').unwrap_or(text))?),
    };
    hours.checked_mul(60)
        .and_then(|base| base.checked_add(minutes))
        .filter(|total| (1..=1440).contains(total))
        .ok_or(Error::Invalid)
}
