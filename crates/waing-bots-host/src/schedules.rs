//! Automation claims and wall-clock conversion.
//! Times are Unix milliseconds.
//! A history cancellation never signals the agent.

use crate::{Host, Result, groups::*};
use rusqlite::{OptionalExtension, Transaction, params};

pub(crate) mod owner;
mod teammate;
pub use owner::runtime::{Consent as ScheduleConsent,Runtime as ScheduleRuntime};

#[derive(Clone, Copy)]
pub struct Event<'a> {
    pub rule: &'a str,
    pub key: &'a str,
    pub subject: Option<&'a str>,
    pub at: i64,
}
impl Host {
    /// Reuse the original history on replay before considering subject folding.
    pub fn claim_occurrence(&self, e: Event) -> Result<i64> {
        self.claim(e, None)
    }
    fn claim(&self, e: Event, turn: Option<(&str, i64)>) -> Result<i64> {
        self.lifecycle(|t| {
            owner::require_separate_rule(t, e.rule)?;
        teammate::allowed(t,e.rule,None)?;
            record(t, e, turn).map(|(id, _)| id)
        })
    }
    pub fn history(&self, id: i64) -> Result<(i64, i64, bool)> {
        self.lifecycle(|t| {
            t.query_row(
                "SELECT (SELECT count(*)
                FROM events
                WHERE run=id),latest,canceled
                FROM histories
                WHERE id=?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .map_err(db)
        })
    }
    /// Stop a run. Its reply ends with it, unless the reply is already with the
    /// provider (`sending`), whose outcome only a receipt can tell.
    pub fn cancel_history(&self, id: i64) -> Result<()> {
        self.records(|t| {
            schema(t)?;
            let stopped = t
                .execute(
                    "UPDATE histories SET canceled=1 WHERE id=? AND seq IS NULL
                    AND id NOT IN (SELECT run FROM run_results)",
                    [id],
                )
                .map_err(db)?;
            if stopped > 0 {
                t.execute(
                    "UPDATE bot_replies SET state='failed',reason='stopped',owner=NULL,text=NULL
                     WHERE run=? AND state IN ('owed','answering','held')",
                    [id],
                )
                .map_err(db)?;
            }
            Ok(())
        })
    }
    pub fn wait(&self, id: &str, room: &str, created: i64, deadline: Option<i64>) -> Result<()> {
        // Orca's explicit once deadline is strictly future and at most 360 days.
        if deadline.is_some_and(|due| due <= created || due > created.saturating_add(360 * DAY)) {
            return Err(crate::fault("invalid_argument"));
        }
        self.lifecycle(|t| {
            t.execute(
                "INSERT INTO timers(id,room,due) VALUES(?,?,?)",
                params![
                    id,
                    room,
                    deadline.unwrap_or_else(|| created.saturating_add(7 * DAY))
                ],
            )
            .map(drop)
            .map_err(db)
        })
    }
    pub fn wake(&self, id: &str, now: i64, event: bool) -> Result<bool> {
        self.lifecycle(|t| {
            t.execute(
                "UPDATE timers
                SET fired=1
                WHERE id=?
                AND fired=0
                AND (due<=? OR ?)",
                params![id, now, event],
            )
            .map(|n| n > 0)
            .map_err(db)
        })
    }
}
/// Read the system TZif transition table without changing process-wide TZ.
/// Restrict the local adapter to the common signed 32-bit epoch range.
fn offset(bytes: &[u8], ms: i64) -> Option<i64> {
    let seconds = i64::from(i32::try_from(ms.div_euclid(1000)).ok()?);
    let version = *bytes.get(4)?;
    let widths: &[usize] = match version {
        0 => &[4],
        b'2' | b'3' | b'4' => &[4, 8],
        _ => return None,
    };
    let mut rest = bytes;
    for &width in widths {
        let (header, body) = rest.split_at_checked(44)?;
        if &header[..4] != b"TZif" || header[4] != version {
            return None;
        }
        let mut counts = [0; 6];
        for (count, word) in counts.iter_mut().zip(header[20..].as_chunks::<4>().0) {
            *count = usize::try_from(i32::from_be_bytes(*word)).ok()?;
        }
        let [ut, standard, leaps, times, types, chars] = counts;
        if !(1..=256).contains(&types)
            || chars == 0
            || (ut != 0 && ut != types)
            || (standard != 0 && standard != types)
        {
            return None;
        }
        let (stamps, body) = body.split_at_checked(times.checked_mul(width)?)?;
        let (indices, body) = body.split_at_checked(times)?;
        let (records, body) = body.split_at_checked(types * 6)?;
        let (names, body) = body.split_at_checked(chars)?;
        rest = body
            .get(leaps.checked_mul(width + 4)?..)?
            .get(ut + standard..)?;
        // Modern files can have a placeholder instead of real 32-bit data.
        if width == 4 && version != 0 {
            continue;
        }
        if names.last() != Some(&0)
            || records
                .as_chunks::<6>()
                .0
                .iter()
                .any(|r| r[4] > 1 || usize::from(r[5]) >= chars)
        {
            return None;
        }
        let mut selected = 0;
        let mut previous = None;
        for (stamp, &index) in stamps.chunks_exact(width).zip(indices) {
            let at = if width == 4 {
                i64::from(i32::from_be_bytes(stamp.try_into().ok()?))
            } else {
                i64::from_be_bytes(stamp.try_into().ok()?)
            };
            if previous.is_some_and(|t| t >= at) || usize::from(index) >= types {
                return None;
            }
            previous = Some(at);
            if at <= seconds {
                selected = usize::from(index);
            }
        }
        if width == 8 {
            let footer = rest.strip_prefix(b"\n")?.strip_suffix(b"\n")?;
            if !footer.is_empty() {
                let recurring = PosixTz(footer).offset(version, seconds)?;
                if let Some(last) = previous {
                    let index = usize::from(*indices.last()?);
                    let tail =
                        i32::from_be_bytes(records[index * 6..index * 6 + 4].try_into().ok()?);
                    if PosixTz(footer).offset(version, last)? != i64::from(tail) {
                        return None;
                    }
                }
                if previous.is_none_or(|last| seconds > last) {
                    return Some(recurring * 1000);
                }
            }
        }
        let record = &records[selected * 6..];
        return Some(i64::from(i32::from_be_bytes(record[..4].try_into().ok()?)) * 1000);
    }
    None
}

// TZif footers use POSIX signs for offsets and local wall time for changes.
// Parse bytes directly so malformed input never reaches process-wide TZ state.
struct PosixTz<'a>(&'a [u8]);

impl PosixTz<'_> {
    fn take(&mut self, byte: u8) -> bool {
        if let Some(rest) = self.0.strip_prefix(&[byte]) {
            self.0 = rest;
            true
        } else {
            false
        }
    }

    fn name(&mut self) -> Option<()> {
        let quoted = self.take(b'<');
        let len = self
            .0
            .iter()
            .take_while(|c| {
                c.is_ascii_alphabetic() || (quoted && (c.is_ascii_digit() || b"+-".contains(c)))
            })
            .count();
        self.0 = &self.0[len..];
        (len >= 3 && (!quoted || self.take(b'>'))).then_some(())
    }

    fn number(&mut self, min: i64, max: i64) -> Option<i64> {
        let mut value = 0;
        let mut digits = 0;
        while let Some(&digit @ b'0'..=b'9') = self.0.first() {
            self.0 = &self.0[1..];
            value = value * 10 + i64::from(digit - b'0');
            digits += 1;
            if value > max || digits > 3 {
                return None;
            }
        }
        (digits > 0 && value >= min).then_some(value)
    }

    fn clock(&mut self, max_hour: i64, signed: bool) -> Option<i64> {
        let sign = if signed && self.take(b'-') {
            -1
        } else {
            if signed {
                self.take(b'+');
            }
            1
        };
        let mut seconds = self.number(0, max_hour)? * 3600;
        for unit in [60, 1] {
            if !self.take(b':') {
                break;
            }
            let len = self.0.len();
            seconds += self.number(0, 59)? * unit;
            if len - self.0.len() != 2 {
                return None;
            }
        }
        Some(sign * seconds)
    }

    fn change(&mut self, extended: bool) -> Option<ZoneChange> {
        self.take(b',').then_some(())?;
        let day = if self.take(b'M') {
            let month = self.number(1, 12)?;
            self.take(b'.').then_some(())?;
            let week = self.number(1, 5)?;
            self.take(b'.').then_some(())?;
            ZoneDay::Weekday(month, week, self.number(0, 6)?)
        } else if self.take(b'J') {
            ZoneDay::Julian(self.number(1, 365)?)
        } else {
            ZoneDay::Ordinal(self.number(0, 365)?)
        };
        let time = if self.take(b'/') {
            self.clock(if extended { 167 } else { 24 }, extended)?
        } else {
            7200
        };
        Some(ZoneChange { day, time })
    }

    fn offset(mut self, version: u8, seconds: i64) -> Option<i64> {
        self.name()?;
        let standard = -self.clock(24, true)?;
        if self.0.is_empty() {
            return Some(standard);
        }
        self.name()?;
        let daylight = if self.0.first() == Some(&b',') {
            standard + 3600
        } else {
            -self.clock(24, true)?
        };
        let start = self.change(version >= b'3')?;
        let end = self.change(version >= b'3')?;
        if !self.0.is_empty() {
            return None;
        }

        // Fold even extreme 64-bit tail stamps into a Gregorian 400-year
        // cycle. Include adjacent years for signed times and southern summers.
        let instant = seconds.rem_euclid(146097 * 86400);
        // The mean year estimate can be one year off near New Year.
        let estimate = 1970 + (instant / 86400) * 400 / 146097;
        let mut latest = None;
        for year in estimate - 3..=estimate + 2 {
            let jan = january_first(year);
            let leap = january_first(year + 1) - jan == 366;
            let on = start.utc(jan, leap, standard);
            let off = end.utc(jan, leap, daylight);
            if on == off {
                return None;
            }
            for (at, dst) in [(on, true), (off, false)] {
                if at <= instant {
                    // A simultaneous end and new start denotes year-round DST.
                    latest = latest.max(Some((at, dst)));
                }
            }
        }
        Some(if latest?.1 { daylight } else { standard })
    }
}

fn january_first(year: i64) -> i64 {
    let y = year - 1;
    365 * y + y / 4 - y / 100 + y / 400 - 719162
}

enum ZoneDay {
    Weekday(i64, i64, i64),
    Julian(i64),
    Ordinal(i64),
}

struct ZoneChange {
    day: ZoneDay,
    time: i64,
}

impl ZoneChange {
    fn utc(&self, jan: i64, leap: bool, before: i64) -> i64 {
        let day = match self.day {
            ZoneDay::Ordinal(n) => n,
            ZoneDay::Julian(n) => n - 1 + i64::from(leap && n >= 60),
            ZoneDay::Weekday(month, week, weekday) => {
                let months = [0, 31, 59, 90, 120, 151, 181, 212, 243, 273, 304, 334, 365];
                let first = months[month as usize - 1] + i64::from(leap && month > 2);
                let next = months[month as usize] + i64::from(leap && month >= 2);
                // Epoch day zero was Thursday. Week five means the last match.
                let candidate =
                    first + (weekday - (jan + first + 4)).rem_euclid(7) + 7 * (week - 1);
                if candidate >= next {
                    candidate - 7
                } else {
                    candidate
                }
            }
        };
        (jan + day) * 86400 + self.time - before
    }
}

/// Like Orca's zonedCalendar.atTime, choose the earlier repeated minute
/// and advance a missing minute by the spring offset change.
pub fn at_time(zone: &str, date: i64, hour: u8, minute: u8) -> Result<i64> {
    let zone = Zone::named(zone)
        .filter(|_| hour < 24 && minute < 60)
        .ok_or_else(|| crate::fault("invalid_schedule"))?;
    zone.instant(zone.midnight(date)? + (i64::from(hour) * 60 + i64::from(minute)) * MINUTE)
}
impl Host {
    pub fn record_in_turn(&self, room: &str, seq: i64, e: Event) -> Result<i64> {
        self.claim(e, Some((room, seq)))
    }
}
impl Host {
    pub fn dispatch_result(&self, id: i64) -> Result<(String, Option<String>)> {
        self.lifecycle(|t| {
            schema(t)?;
            t.query_row(
                "SELECT canceled,seq IS NOT NULL,status,error
                FROM histories LEFT JOIN run_results ON run=id WHERE id=?",
                [id],
                |r| {
                    Ok(if r.get(0)? {
                        ("dispatch_failed".into(), Some("runCancelled".into()))
                    } else if r.get(1)? {
                        ("completed".into(), None)
                    } else if let Some(status) = r.get(2)? {
                        (status, r.get(3)?)
                    } else {
                        ("running".into(), None)
                    })
                },
            )
            .map_err(db)
        })
    }
}

const MINUTE: i64 = 60000;
const DAY: i64 = 86400000;
/// Leap days can be eight years apart.
const SCAN_DAYS: i64 = 9 * 366;

/// The wall clock a schedule's hours and days are read in.
/// None is UTC.
struct Zone(Option<Vec<u8>>);

impl Zone {
    fn named(name: &str) -> Option<Self> {
        let safe = name.len() <= 128
            && name.split('/').all(|part| {
                !part.is_empty()
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
            });
        let path = std::path::Path::new("/usr/share/zoneinfo").join(name);
        let zone = Self(Some(safe.then(|| std::fs::read(path).ok())??));
        zone.delta(0).is_ok().then_some(zone)
    }
    /// The clock this process runs on: TZ, else the system's zone file, else UTC.
    fn host(tz: Option<&str>, file: &std::path::Path) -> Self {
        let system = || {
            let zone = Self(Some(std::fs::read(file).ok()?));
            zone.delta(0).is_ok().then_some(zone)
        };
        tz.and_then(|tz| Self::named(tz.strip_prefix(':').unwrap_or(tz)))
            .or_else(system)
            .unwrap_or(Self(None))
    }
    /// A stored zone this host does not know runs on the host's own clock.
    fn or_local(name: Option<&str>) -> Self {
        name.and_then(Self::named).unwrap_or_else(|| {
            let tz = std::env::var("TZ").ok();
            Self::host(tz.as_deref(), std::path::Path::new("/etc/localtime"))
        })
    }
    /// Wall time minus the instant.
    fn delta(&self, at: i64) -> Result<i64> {
        match &self.0 {
            Some(file) => offset(file, at).ok_or_else(|| crate::fault("invalid_schedule")),
            None => Ok(0),
        }
    }
    fn wall(&self, at: i64) -> Result<i64> {
        Ok(at + self.delta(at)?)
    }
    fn midnight(&self, at: i64) -> Result<i64> {
        Ok(self.wall(at)?.div_euclid(DAY) * DAY)
    }
    /// Like Orca's zonedCalendar, choose the earlier repeated minute and advance a
    /// missing minute by the spring offset change.
    fn instant(&self, wall: i64) -> Result<i64> {
        let before = self.delta(wall - DAY)?;
        let after = self.delta(wall + DAY)?;
        let early = wall - before;
        let late = wall - after;
        Ok(
            match (self.delta(early)? == before, self.delta(late)? == after) {
                (true, true) => early.min(late),
                (false, true) => late,
                _ => early,
            },
        )
    }
}

/// Return an IANA zone's wall-clock offset at an instant without changing process-wide TZ.
pub(crate) fn zone_offset_ms(zone: &str, instant_ms: i64) -> Option<i64> {
    Zone::named(zone)?.delta(instant_ms).ok()
}

/// When a rule runs: five-field cron, or the hourly, daily and weekly RRULE forms.
/// Other RRULE parts are dropped when stored and refused when new.
pub struct Schedule {
    cadence: Cadence,
    /// Why new input is refused although the stored rule runs.
    dropped: bool,
}
enum Cadence {
    Hourly {
        minute: u8,
    },
    /// Bit 0 is Sunday.
    Daily {
        days: u64,
        hour: u8,
        minute: u8,
    },
    Cron(Cron),
}
struct Cron {
    minutes: u64,
    hours: u64,
    dates: u64,
    months: u64,
    weekdays: u64,
    /// Both day fields name days, so either may match.
    either: bool,
    /// No star in minute or hour: each time names one wall-clock moment.
    fixed: bool,
}
fn has(set: u64, value: i64) -> bool {
    set >> value & 1 == 1
}
fn digits(text: &str) -> Option<u64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

impl Cron {
    /// Returns the rule and whether a step is too large for new input.
    fn parse(text: &str) -> Option<(Self, bool)> {
        const MONTHS: [&str; 12] = [
            "JAN", "FEB", "MAR", "APR", "MAY", "JUN", "JUL", "AUG", "SEP", "OCT", "NOV", "DEC",
        ];
        if text.len() > 2048 {
            return None;
        }
        let parts: Vec<_> = text.split_whitespace().collect();
        let [minute, hour, date, month, weekday] = parts[..] else {
            return None;
        };
        let mut oversized = false;
        let mut field = |text: &str, min, max, names: &dyn Fn(&str) -> Option<u64>| {
            let mut set = 0u64;
            for term in text.split(',') {
                let (range, step) = match term.split_once('/') {
                    Some((range, step)) => (range, Some(digits(step).filter(|&n| n > 0)?)),
                    None => (term, None),
                };
                let number = |s: &str| {
                    names(&s.to_ascii_uppercase())
                        .or_else(|| digits(s))
                        .filter(|n| (min..=max).contains(n))
                };
                let (start, end) = if range == "*" {
                    (min, max)
                } else if let Some((start, end)) = range.split_once('-') {
                    (number(start)?, number(end)?)
                } else {
                    let start = number(range)?;
                    (start, if step.is_some() { max } else { start })
                };
                if start > end {
                    return None;
                }
                let step = step.unwrap_or(1);
                // Weekday 7 is Sunday again, so that field holds seven values.
                oversized |= step > if max == 7 { 7 } else { max - min + 1 };
                let step = usize::try_from(step).unwrap_or(usize::MAX);
                for value in (start..=end).step_by(step) {
                    set |= 1 << if max == 7 { value % 7 } else { value };
                }
            }
            Some(set)
        };
        let none = |_: &str| None;
        let position = |names: &[&str], s: &str, first: u64| {
            names.iter().position(|n| *n == s).map(|i| i as u64 + first)
        };
        let weekday_name = |s: &str| {
            position(&DAY_CODES, s, 0)
                .or_else(|| position(&["SUN", "MON", "TUE", "WED", "THU", "FRI", "SAT"], s, 0))
        };
        // Vixie's rule: any star term leaves the field unrestricted, */2 included.
        let restricted = |text: &str| !text.split(',').any(|t| t.split('/').next() == Some("*"));
        let rule = Self {
            minutes: field(minute, 0, 59, &none)?,
            hours: field(hour, 0, 23, &none)?,
            dates: field(date, 1, 31, &none)?,
            months: field(month, 1, 12, &|s| position(&MONTHS, s, 1))?,
            weekdays: field(weekday, 0, 7, &weekday_name)?,
            either: restricted(date) && restricted(weekday),
            fixed: restricted(minute) && restricted(hour),
        };
        Some((rule, oversized))
    }
    fn on(&self, wall: i64) -> bool {
        let day = wall.div_euclid(DAY);
        let (month, date) = month_and_date(day);
        let dates = has(self.dates, date);
        let weekdays = has(self.weekdays, weekday(day));
        has(self.months, month)
            && if self.either {
                dates || weekdays
            } else {
                dates && weekdays
            }
    }
}
const DAY_CODES: [&str; 7] = ["SU", "MO", "TU", "WE", "TH", "FR", "SA"];

fn weekday(day: i64) -> i64 {
    // Epoch day zero was Thursday.
    (day + 4).rem_euclid(7)
}
fn month_and_date(day: i64) -> (i64, i64) {
    let mut year = 1970 + day * 400 / 146097;
    while january_first(year) > day {
        year -= 1;
    }
    while january_first(year + 1) <= day {
        year += 1;
    }
    let leap = january_first(year + 1) - january_first(year) == 366;
    let mut rest = day - january_first(year);
    for (month, length) in (1..).zip([31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]) {
        let length = length + i64::from(leap && month == 2);
        if rest < length {
            return (month, rest + 1);
        }
        rest -= length;
    }
    unreachable!("a year has twelve months")
}

impl Schedule {
    /// Read a stored schedule. Use accepts for new input.
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim();
        if text.contains('=') {
            Self::rrule(&text.to_ascii_uppercase())
        } else {
            Cron::parse(text).map(|(cron, dropped)| Self {
                cadence: Cadence::Cron(cron),
                dropped,
            })
        }
        .ok_or_else(|| crate::fault("invalid_schedule"))
    }
    fn rrule(text: &str) -> Option<Self> {
        let mut dropped = false;
        let mut found = std::collections::BTreeMap::new();
        for part in text.split(';').filter(|part| !part.is_empty()) {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let (value, extra) = value
                .split_once('=')
                .map_or((value, false), |v| (v.0, true));
            dropped |= key.is_empty() || value.is_empty() || extra;
            if !key.is_empty() && !value.is_empty() {
                dropped |= found.insert(key, value).is_some();
            }
        }
        let freq = *found.get("FREQ")?;
        dropped |= found.iter().any(|(&key, &value)| {
            !(matches!(key, "FREQ" | "BYMINUTE")
                || (key == "BYHOUR" && freq != "HOURLY")
                || (key == "BYDAY" && freq == "WEEKLY")
                || matches!((key, value), ("INTERVAL", "1") | ("BYSECOND", "0"))
                || (key == "WKST" && DAY_CODES.contains(&value)))
        });
        let time = |key, default, max| {
            let value = found.get(key).map_or(Some(default), |v| digits(v))?;
            u8::try_from(value).ok().filter(|v| *v <= max)
        };
        let (hour, minute) = (time("BYHOUR", 9, 23)?, time("BYMINUTE", 0, 59)?);
        let cadence = match freq {
            "HOURLY" => Cadence::Hourly { minute },
            "DAILY" => Cadence::Daily {
                days: 127,
                hour,
                minute,
            },
            "WEEKLY" => {
                let mut days = 0;
                for code in found.get("BYDAY")?.split(',') {
                    if code.is_empty() {
                        dropped = true;
                        continue;
                    }
                    days |= 1 << DAY_CODES.iter().position(|day| *day == code)?;
                }
                (days != 0).then_some(Cadence::Daily { days, hour, minute })?
            }
            _ => return None,
        };
        Some(Self { cadence, dropped })
    }
    /// Whether new input is taken: every part is honoured and it can occur.
    pub fn accepts(text: &str, now: i64) -> bool {
        let today = now.div_euclid(DAY);
        Self::parse(text).is_ok_and(|rule| {
            !rule.dropped
                && match rule.cadence {
                    Cadence::Cron(cron) => (today..today + SCAN_DAYS).any(|day| cron.on(day * DAY)),
                    _ => true,
                }
        })
    }
    /// The first occurrence after `after`, never before `start`.
    pub fn next(&self, zone: Option<&str>, start: i64, after: i64) -> Result<i64> {
        self.scan(&Zone::or_local(zone), after.max(start - 1), 1, start)?
            .ok_or_else(|| crate::fault("invalid_schedule"))
    }
    /// The last occurrence at or before `now`, never before `start`.
    pub fn latest(&self, zone: Option<&str>, start: i64, now: i64) -> Result<Option<i64>> {
        if now < start {
            return Ok(None);
        }
        self.scan(&Zone::or_local(zone), now, -1, start)
    }
    fn scan(&self, zone: &Zone, anchor: i64, step: i64, start: i64) -> Result<Option<i64>> {
        match &self.cadence {
            Cadence::Cron(cron) if !cron.fixed => {
                let minutes = |wall: i64| {
                    has(cron.hours, wall.rem_euclid(DAY) / (60 * MINUTE))
                        && has(cron.minutes, wall.rem_euclid(60 * MINUTE) / MINUTE)
                };
                scan_minutes(zone, anchor, step, start, |wall| cron.on(wall), minutes)
            }
            Cadence::Hourly { minute } => {
                let minute = i64::from(*minute) * MINUTE;
                scan_minutes(
                    zone,
                    anchor,
                    step,
                    start,
                    |_| true,
                    |wall| wall.rem_euclid(60 * MINUTE) / MINUTE * MINUTE == minute,
                )
            }
            Cadence::Daily { days, hour, minute } => {
                let time = i64::from(*hour) * 60 * MINUTE + i64::from(*minute) * MINUTE;
                scan_days(zone, anchor, step, start, |midnight, found| {
                    let at = zone.instant(midnight + time)?;
                    if has(*days, weekday(zone.wall(at)?.div_euclid(DAY))) {
                        found.push(at);
                    }
                    Ok(())
                })
            }
            // A fixed time fires once on a repeated minute and late on a skipped one.
            Cadence::Cron(cron) => scan_days(zone, anchor, step, start, |midnight, found| {
                if cron.on(midnight) {
                    for hour in (0..24).filter(|h| has(cron.hours, *h)) {
                        for minute in (0..60).filter(|m| has(cron.minutes, *m)) {
                            found.push(
                                zone.instant(midnight + hour * 60 * MINUTE + minute * MINUTE)?,
                            );
                        }
                    }
                }
                Ok(())
            }),
        }
    }
    /// How long after `at` this rule starts, fixed by its id, so hosts do not all
    /// start on the hour. Schedules under 15 minutes apart keep their minute.
    pub fn spread(&self, rule: &str, zone: Option<&str>, start: i64, at: i64) -> i64 {
        if !self
            .next(zone, start, at)
            .is_ok_and(|next| next - at >= 15 * MINUTE)
        {
            return 0;
        }
        let mut hash = 0x811c9dc5_u32;
        for unit in rule.encode_utf16() {
            hash = (hash ^ u32::from(unit)).wrapping_mul(0x01000193);
        }
        hash = (hash ^ hash >> 16).wrapping_mul(0x85ebca6b);
        hash = (hash ^ hash >> 13).wrapping_mul(0xc2b2ae35);
        hash ^= hash >> 16;
        (i64::from(hash) * 3 * MINUTE) >> 32
    }
}
/// Walk calendar days from the anchor's, taking the nearest listed instant in range.
fn scan_days(
    zone: &Zone,
    anchor: i64,
    step: i64,
    start: i64,
    times: impl Fn(i64, &mut Vec<i64>) -> Result<()>,
) -> Result<Option<i64>> {
    let mut midnight = zone.midnight(anchor)?;
    for _ in 0..SCAN_DAYS {
        // Two spare days cover partial ends and short DST days.
        if step < 0 && midnight < start - 2 * DAY {
            break;
        }
        let mut found = vec![];
        times(midnight, &mut found)?;
        let nearest = if step > 0 {
            found.into_iter().filter(|at| *at > anchor).min()
        } else {
            found.into_iter().filter(|at| *at <= anchor).max()
        };
        if let Some(at) = nearest {
            return Ok((at >= start).then_some(at));
        }
        midnight += step * DAY;
    }
    Ok(None)
}
/// Walk instants minute by minute, so both passes of a repeated hour are seen. Days
/// that cannot match are skipped whole unless the offset changes within them.
fn scan_minutes(
    zone: &Zone,
    anchor: i64,
    step: i64,
    start: i64,
    day: impl Fn(i64) -> bool,
    minute: impl Fn(i64) -> bool,
) -> Result<Option<i64>> {
    let mut at = anchor.div_euclid(MINUTE) * MINUTE;
    if step > 0 {
        while at <= anchor || at < start {
            at += MINUTE;
        }
    }
    while (at - anchor).abs() <= SCAN_DAYS * DAY && (step > 0 || at >= start) {
        let delta = zone.delta(at)?;
        let wall = at + delta;
        let mut next = at + step * MINUTE;
        if day(wall) {
            if minute(wall) {
                return Ok(Some(at));
            }
        } else {
            let into = wall.rem_euclid(DAY);
            let edge = at + if step > 0 { DAY - into } else { -into - MINUTE };
            if zone.delta(edge)? == delta {
                next = edge;
            }
        }
        at = next;
    }
    Ok(None)
}

/// Find or record an event's run, and whether it is new. A repeat on a subject joins
/// its unfinished run only.
fn record(t: &Transaction, e: Event, turn: Option<(&str, i64)>) -> Result<(i64, bool)> {
    schema(t)?;
    let (room, seq) = turn.unzip();
    if let Some((id, same)) = t
        .query_row(
            "SELECT run,events.subject IS ?
                AND at=?
                AND room IS ? AND seq IS ?
                FROM events JOIN histories ON histories.id=events.run
                WHERE events.rule=?
                AND key=?",
            params![e.subject, e.at, room, seq, e.rule, e.key],
            |r| Ok((r.get(0)?, r.get::<_, bool>(1)?)),
        )
        .optional()
        .map_err(db)?
    {
        if !same {
            return Err(crate::fault("event_conflict"));
        }
        return Ok((id, false));
    }
    let mut fresh = true;
    let id = if let Some((room, seq)) = turn {
        if t.execute(
            "INSERT INTO histories(rule,subject,latest,room,seq)
                SELECT ?,?,?,room,seq
                FROM posts
                WHERE room=?
                AND seq=?
                AND withdrawn=0",
            params![e.rule, e.subject, e.at, room, seq],
        )
        .map_err(db)?
            == 0
        {
            return Err(crate::fault("turn_not_found"));
        }
        t.last_insert_rowid()
    } else if let Some(id) = running(t, e.rule, e.subject)? {
        t.execute(
            "UPDATE histories SET latest=max(latest,?) WHERE id=?",
            [e.at, id],
        )
        .map_err(db)?;
        fresh = false;
        id
    } else {
        t.execute(
            "INSERT INTO histories(rule,subject,latest) VALUES(?,?,?)",
            params![e.rule, e.subject, e.at],
        )
        .map_err(db)?;
        t.last_insert_rowid()
    };
    add_event(t, id, e)?;
    Ok((id, fresh))
}
/// Historical context for an explicit run. It carries no reply destination.
#[derive(Debug, PartialEq, Eq)]
pub struct ManualEvent {
    pub key: String,
    pub subject: Option<String>,
    pub at: i64,
}

/// A saved automation. Without a schedule it runs on events alone.
pub struct Rule<'a> {
    pub id: &'a str,
    pub schedule: Option<&'a str>,
    pub zone: Option<&'a str>,
    /// How late a run may still start, in milliseconds.
    pub grace: i64,
    pub enabled: bool,
}
/// What a tick or an event came to. Only Launch starts an agent.
#[derive(Debug, PartialEq, Eq)]
pub enum Admission {
    Nothing,
    Launch(i64),
    /// Already recorded, or counted into this unfinished run.
    Known(i64),
    /// A new event counted into its subject's unfinished run. Pass it to that run's agent.
    Joined(i64),
    Missed(i64),
}
/// Lateness beyond the grace that a tick or a slow start accounts for.
const LATE_START: i64 = 2 * MINUTE;
const MISSED: &str = "skipped_missed";
/// Occurrences are recorded as events under this name and the rule's id.
const SCHEDULED: &str = "[\"schedule\",";

fn schema(t: &Transaction) -> Result<()> {
    t.execute_batch(
        "CREATE TABLE IF NOT EXISTS run_results(
 run INTEGER PRIMARY KEY, status TEXT NOT NULL, error TEXT);
 CREATE TABLE IF NOT EXISTS run_owners(run INTEGER PRIMARY KEY, owner TEXT NOT NULL);
 CREATE TABLE IF NOT EXISTS manual_runs(
 run INTEGER PRIMARY KEY, rule TEXT NOT NULL, operation TEXT NOT NULL,
 binding TEXT NOT NULL, source_key TEXT, UNIQUE(rule,operation));
 CREATE TABLE IF NOT EXISTS automations(
 id TEXT PRIMARY KEY, schedule TEXT, zone TEXT, start INTEGER NOT NULL, next INTEGER,
 grace INTEGER NOT NULL, enabled INTEGER NOT NULL);",
    )
    .map_err(db)
}
fn settle(t: &Transaction, run: i64, status: &str, error: Option<&str>) -> Result<bool> {
    t.execute(
        "INSERT INTO run_results SELECT id,?,? FROM histories
        WHERE id=? AND canceled=0 AND seq IS NULL
        AND id NOT IN (SELECT run FROM run_results)",
        params![status, error, run],
    )
    .map(|n| n > 0)
    .map_err(db)
}
struct Saved {
    schedule: Option<String>,
    zone: Option<String>,
    start: i64,
    next: Option<i64>,
    grace: i64,
    enabled: bool,
}
impl Saved {
    fn read(t: &Transaction, id: &str) -> Result<Option<Self>> {
        schema(t)?;
        t.query_row(
            "SELECT schedule,zone,start,next,grace,enabled FROM automations WHERE id=?",
            [id],
            |r| {
                Ok(Self {
                    schedule: r.get(0)?,
                    zone: r.get(1)?,
                    start: r.get(2)?,
                    next: r.get(3)?,
                    grace: r.get(4)?,
                    enabled: r.get(5)?,
                })
            },
        )
        .optional()
        .map_err(db)
    }
    fn missed(&self, due: i64, now: i64) -> bool {
        now.saturating_sub(due) > self.grace.saturating_add(LATE_START)
    }
}
/// Trigger polling only applies to enabled, event-only rules. A wall
/// clock or an owner-panel schedule cannot borrow a connector's approval.
#[cfg(feature="google")]
pub(crate) fn trigger_snapshot(t:&Transaction<'_>,rule:&str,bot:&str)->Result<(i64,i64,i64)> {
    owner::require_separate_rule(t,rule)?;
    teammate::allowed(t,rule,Some(bot))?;
    let saved=Saved::read(t,rule)?.filter(|s| s.enabled && s.schedule.is_none())
        .ok_or_else(||crate::fault("stale_revision"))?;
    // A pause followed by a resume can preserve both start and grace.
    // Keep a generation for watched rules only. INSERT covers replacement
    // even on connections where SQLite recursive triggers are disabled.
    t.execute_batch("CREATE TABLE IF NOT EXISTS event_watch_generations(
        rule TEXT PRIMARY KEY,generation INTEGER NOT NULL);
        CREATE TRIGGER IF NOT EXISTS event_watch_insert AFTER INSERT ON automations BEGIN
            UPDATE event_watch_generations SET generation=generation+1 WHERE rule=NEW.id;
        END;
        CREATE TRIGGER IF NOT EXISTS event_watch_change AFTER UPDATE OF id,enabled,schedule,zone,start,grace
        ON automations BEGIN
            UPDATE event_watch_generations SET generation=generation+1 WHERE rule IN (OLD.id,NEW.id);
        END;
        CREATE TRIGGER IF NOT EXISTS event_watch_remove AFTER DELETE ON automations BEGIN
            UPDATE event_watch_generations SET generation=generation+1 WHERE rule=OLD.id;
        END;").map_err(db)?;
    t.execute("INSERT OR IGNORE INTO event_watch_generations VALUES(?,1)",[rule]).map_err(db)?;
    let epoch=t.query_row("SELECT generation FROM event_watch_generations WHERE rule=?",
        [rule],|row|row.get(0)).map_err(db)?;
    Ok((saved.start,saved.grace,epoch))
}

#[cfg(feature="google")]
pub(crate) fn inbox_schedule(t:&Transaction,id:&str,start:i64)->Result<()>{
    if Saved::read(t,id)?.is_some(){return Err(crate::fault("operation_conflict"))}
    store_rule(t,&Rule{id,schedule:None,zone:None,grace:180000,enabled:true},start,None)
}

fn store_rule(t: &Transaction, r: &Rule, now: i64, saved: Option<&Saved>) -> Result<()> {
    owner::require_separate_rule(t, r.id)?;
    if r.enabled { teammate::allowed(t,r.id,None)?; }
    store_at(t, r, now, saved.map_or(now, |old| old.start), saved)
}

fn store_at(t: &Transaction, r: &Rule, now: i64, start: i64, saved: Option<&Saved>) -> Result<()> {
    if r.id.starts_with(SCHEDULED) {
        return Err(crate::fault("invalid_rule"));
    }
    // What is already saved keeps running, so it never blocks a pause or a rename.
    if saved.and_then(|old| old.schedule.as_deref()) != r.schedule
        && r.schedule.is_some_and(|s| !Schedule::accepts(s, now))
    {
        return Err(crate::fault("invalid_schedule"));
    }
    if saved.and_then(|old| old.zone.as_deref()) != r.zone
        && r.zone.is_some_and(|zone| Zone::named(zone).is_none())
    {
        return Err(crate::fault("unknown_time_zone"));
    }
    let next = match (saved, r.schedule) {
        (Some(old), _)
            if old.start == start && old.schedule.as_deref() == r.schedule
                && old.zone.as_deref() == r.zone
                && (old.enabled || !r.enabled) =>
        {
            old.next
        }
        (_, Some(text)) => Some(Schedule::parse(text)?.next(r.zone, start, now)?),
        (_, None) => None,
    };
    t.execute(
        "INSERT OR REPLACE INTO automations VALUES(?,?,?,?,?,?,?)",
        params![r.id, r.schedule, r.zone, start, next, r.grace, r.enabled],
    )
    .map(drop)
    .map_err(db)
}

impl Host {
    /// Save or edit a rule. Its next run moves only when the time it runs changed or
    /// it was resumed, so other saves keep a due run and a resume replays nothing.
    pub fn save_rule(&self, r: &Rule, now: i64) -> Result<()> {
        self.lifecycle(|t| store_rule(t, r, now, Saved::read(t, r.id)?.as_ref()))
    }

    /// A connector restart can update timing, but only an explicit rule edit
    /// can resume a paused automation. Apply the configuration as one unit.
    pub(crate) fn reload_rules<'a>(
        &self,
        rules: impl Iterator<Item = Rule<'a>>,
        now: i64,
    ) -> Result<()> {
        self.lifecycle(|t| {
            let mut ids = std::collections::HashSet::new();
            for mut rule in rules {
                if !ids.insert(rule.id) {
                    return Err(crate::fault("invalid_rule"));
                }
                let saved = Saved::read(t, rule.id)?;
                if let Some(previous) = &saved {
                    rule.enabled = previous.enabled;
                }
                store_rule(t, &rule, now, saved.as_ref())?;
            }
            Ok(())
        })
    }
    /// The occurrence a listening rule waits for.
    pub fn next_run(&self, rule: &str) -> Result<Option<i64>> {
        self.lifecycle(|t| {
            Ok(Saved::read(t, rule)?
                .filter(|saved| saved.enabled)
                .and_then(|saved| saved.next))
        })
    }
    /// One tick for one rule. After a sleep only the latest occurrence counts. Its
    /// history and the next run commit together, so no restart launches it twice.
    pub fn run_due(&self, rule: &str, now: i64) -> Result<Admission> {
        self.lifecycle(|t| {
            owner::require_separate_rule(t, rule)?;
            teammate::allowed(t,rule,None)?;
            let admission = Self::reserve_due(t, rule, now)?;
            if let Admission::Launch(run) = &admission {
                self.own(t, *run)?;
            }
            Ok(admission)
        })
    }

    // A local owner request can reserve this occurrence without starting an agent.
    fn reserve_due(t: &Transaction, rule: &str, now: i64) -> Result<Admission> {
        let Some(saved) = Saved::read(t, rule)?.filter(|saved| saved.enabled) else {
            return Ok(Admission::Nothing);
        };
        let (Some(text), Some(next)) = (&saved.schedule, saved.next) else {
            return Ok(Admission::Nothing);
        };
        let zone = saved.zone.as_deref();
        if next > now {
            return Ok(Admission::Nothing);
        }
        let schedule = Schedule::parse(text)?;
        let advance = || {
            let next = schedule.next(zone, saved.start, now)?;
            t.execute(
                "UPDATE automations SET next=? WHERE id=?",
                params![next, rule],
            )
            .map_err(db)
        };
        let Some(at) = schedule.latest(zone, saved.start, now)? else {
            advance()?;
            return Ok(Admission::Nothing);
        };
        let due = at + schedule.spread(rule, zone, saved.start, at);
        if now < due {
            return Ok(Admission::Nothing);
        }
        // No rule id starts like this, so a source's event can never match.
        let scheduled = format!("{SCHEDULED}{rule}");
        let key = at.to_string();
        if event_run(t, &scheduled, &key)?.is_some() {
            // The host's clock moved to a zone where this instant is due again.
            advance()?;
            return Ok(Admission::Nothing);
        }
        t.execute(
            "INSERT INTO histories(rule,latest) VALUES(?,?)",
            params![rule, at],
        )
        .map_err(db)?;
        let run = t.last_insert_rowid();
        t.execute(
            "INSERT INTO events VALUES(?,?,?,NULL,?)",
            params![run, scheduled, key, at],
        )
        .map_err(db)?;
        advance()?;
        if saved.missed(due, now) {
            settle(t, run, MISSED, Some("missedGraceWindow"))?;
            return Ok(Admission::Missed(run));
        }
        Ok(Admission::Launch(run))
    }
    /// Admit an explicit run for a saved automation. A retry must reuse the
    /// operation id. Only Launch starts work, exactly as for a scheduled tick.
    pub fn run_now(&self, rule: &str, operation: &str, now: i64) -> Result<Admission> {
        self.run_now_bound(rule, operation, now, "")
    }

    pub(crate) fn run_now_bound(
        &self,
        rule: &str,
        operation: &str,
        now: i64,
        binding: &str,
    ) -> Result<Admission> {
        if operation.trim().is_empty() || waing_core::OperationId::new(operation).is_err() {
            return Err(crate::fault("invalid_argument"));
        }
        self.lifecycle(|t| {
            owner::require_separate_rule(t, rule)?;
            teammate::allowed(t,rule,None)?;
            let admission = Self::reserve_manual(t, rule, operation, now, binding)?;
            if let Admission::Launch(run) = &admission {
                self.own(t, *run)?;
            }
            Ok(admission)
        })
    }

    // A local owner request can reserve this occurrence without starting an agent.
    fn reserve_manual(t: &Transaction, rule: &str, operation: &str, now: i64, binding: &str) -> Result<Admission> {
        let saved = Saved::read(t, rule)?.ok_or_else(|| crate::fault("automation_missing"))?;
        if let Some((run, same)) = t
            .query_row(
                "SELECT run,binding=? FROM manual_runs WHERE rule=? AND operation=?",
                params![binding, rule, operation],
                |row| Ok((row.get(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()
            .map_err(db)?
        {
            return if same {
                Ok(Admission::Known(run))
            } else {
                Err(crate::fault("operation_conflict"))
            };
        }
        // No subject on a manual history. A new event must join the
        // actual source run, never this replay. A tick keeps its slot.
        t.execute(
            "INSERT INTO histories(rule,latest) VALUES(?,?)",
            params![rule, now],
        )
        .map_err(db)?;
        let run = t.last_insert_rowid();
        // Keep an immutable event reference without moving its receipt.
        // Include events handled in room turns. Scheduled ticks use a
        // separate namespace and cannot supersede a real event.
        t.execute(
            "INSERT INTO manual_runs(run,rule,operation,binding,source_key)
             VALUES(?1,?2,?3,?4,(SELECT e.key FROM events e JOIN histories h ON h.id=e.run
             WHERE e.rule=?2 AND h.rule=?2 AND e.at>=?5
             ORDER BY e.at DESC,h.id DESC,e.rowid DESC LIMIT 1))",
            params![run, rule, operation, binding, saved.start],
        )
        .map_err(db)?;
        Ok(Admission::Launch(run))
    }

    /// Read the original event even after later deliveries or a restart.
    pub fn manual_event(&self, run: i64) -> Result<Option<ManualEvent>> {
        self.lifecycle(|t| {
            schema(t)?;
            t.query_row(
                "SELECT m.source_key,e.subject,e.at FROM manual_runs m
                 LEFT JOIN events e ON e.rule=m.rule AND e.key=m.source_key
                 WHERE m.run=?",
                [run],
                |row| {
                    row.get::<_, Option<String>>(0)?
                        .map(|key| {
                            Ok(ManualEvent {
                                key,
                                subject: row.get(1)?,
                                at: row.get(2)?,
                            })
                        })
                        .transpose()
                },
            )
            .optional()
            .map_err(db)?
            .ok_or_else(|| crate::fault("manual_run_missing"))
        })
    }

    /// Admit a source event to a saved rule: a resend finds its run, a repeat on an
    /// unfinished subject joins that run, and one past its grace starts nothing.
    pub fn admit_event(&self, e: Event, now: i64) -> Result<Admission> {
        self.lifecycle(|t| self.admit_event_in(t,e,now))
    }

    /// A provider advances its checkpoint in this same transaction.
    pub(crate) fn admit_event_in(&self,t:&Transaction<'_>,e:Event,now:i64) -> Result<Admission> {
        owner::require_separate_rule(t, e.rule)?;
        teammate::allowed(t,e.rule,None)?;
        let Some(saved) =
            Saved::read(t, e.rule)?.filter(|saved| saved.enabled && e.at >= saved.start)
        else {
            return Ok(Admission::Nothing);
        };
        // The key alone identifies a resend, also one a chat turn handled.
        if let Some(run) = event_run(t, e.rule, e.key)? {
            return Ok(Admission::Known(run));
        }
        self.reconcile_board_runs(t,Some(e.rule))?;
        // A running run takes its subject's event however late it is.
        let missed = saved.missed(e.at, now) && running(t, e.rule, e.subject)?.is_none();
        if missed && let Some(run) = last_missed_event(t, e.rule)? {
            add_event(t, run, e)?;
            t.execute(
                "UPDATE histories SET latest=max(latest,?) WHERE id=?",
                [e.at, run],
            )
            .map_err(db)?;
            return Ok(Admission::Missed(run));
        }
        let (run, fresh) = record(t, e, None)?;
        // A resend was found by its key above, so an old run here took a new event.
        Ok(if !fresh {
            Admission::Joined(run)
        } else if missed {
            settle(t, run, MISSED, Some("missedGraceWindow"))?;
            Admission::Missed(run)
        } else {
            self.own(t, run)?;
            Admission::Launch(run)
        })
    }
    /// Launched runs with no result, oldest first. After a restart, call
    /// finish_ownerless_runs first; what this still lists has no proof of its owner.
    /// Never launch an uncertain one again. Until it is finished a run keeps taking
    /// its subject's events.
    pub fn unfinished_runs(&self, rule: &str) -> Result<Vec<i64>> {
        self.lifecycle(|t| {
            schema(t)?;
            t.prepare(&format!("{RUNNING} AND rule=? ORDER BY id"))
                .and_then(|mut q| q.query_map([rule], |r| r.get(0))?.collect())
                .map_err(db)
        })
    }
    /// Finish every unfinished run launched by a host process that has ended, oldest
    /// first, and return them. Call it at startup, before the first tick or event. The
    /// host directory lock proves that process is gone, and its agents ran inside it.
    /// Nothing is launched again. A run whose reply is held stays open until the drain
    /// settles that reply; the rest end hostStopped. (A reply that reached its outcome
    /// ended its run in the same commit, so no such run is still unfinished here.) A
    /// run without a recorded launch stays unfinished.
    pub fn finish_ownerless_runs(&self) -> Result<Vec<i64>> {
        self.records(|t| {
            schema(t)?;
            self.reconcile_board_runs(t,None)?;
            let runs: Vec<(i64, Option<String>)> = t
                .prepare(&format!(
                    "SELECT h.id,(SELECT state FROM bot_replies WHERE run=h.id) FROM histories h
                     WHERE h.id IN ({RUNNING}) AND h.id IN (SELECT run FROM run_owners WHERE owner<>?)
                     ORDER BY h.id"
                ))
                .and_then(|mut q| {
                    q.query_map([&self.instance], |r| Ok((r.get(0)?, r.get(1)?)))?
                        .collect()
                })
                .map_err(db)?;
            let mut finished = vec![];
            for (run, reply) in runs {
                if reply.as_deref() == Some("held") {
                    continue;
                }
                settle(t, run, "dispatch_failed", Some("hostStopped"))?;
                finished.push(run);
            }
            Ok(finished)
        })
    }
    /// This process launches the run, so it owns it until it ends.
    fn own(&self, t: &Transaction, run: i64) -> Result<()> {
        t.execute(
            "INSERT INTO run_owners(run,owner) VALUES(?,?)",
            params![run, self.instance],
        )
        .map(drop)
        .map_err(db)
    }
    /// Record how a launched run ended. The first result stands: a canceled or
    /// finished run, or one handled in a turn, returns false.
    pub fn finish_history(&self, id: i64, error: Option<&str>) -> Result<bool> {
        self.lifecycle(|t| {
            schema(t)?;
            // Owner-chat runs require a signed settlement for their pinned
            // operation. A connector's generic callback cannot attest to it.
            if let Some(rule)=t.query_row("SELECT rule FROM histories WHERE id=?",
                [id],|r|r.get::<_,String>(0)).optional().map_err(db)? {
                owner::require_separate_rule(t,&rule)?;
            }
            let status = if error.is_some() {
                "dispatch_failed"
            } else {
                "completed"
            };
            settle(t, id, status, error)
        })
    }
}
/// A run's reply reached its outcome in the process that owns the run: the run
/// ends with it. The first result stands.
pub(crate) fn reply_settled(t: &Transaction, run: i64, state: &str, why: Option<&str>) -> Result<()> {
    schema(t)?;
    let error = match state {
        "delivered" => None,
        "refused" => Some("replyRefused"),
        "unknown" => Some("replyUnknown"),
        "denied" => Some("replyDenied"),
        "expired" => Some("replyExpired"),
        _ => Some(why.unwrap_or("noAnswer")),
    };
    let status = if error.is_some() {
        "dispatch_failed"
    } else {
        "completed"
    };
    settle(t, run, status, error).map(drop)
}
/// Older callers also attach a scheduled reply to a run handled in
/// a room turn. Preserve that route, but never reserve a future run ID.
pub(crate) fn can_owe_reply(t: &Transaction, run: i64) -> Result<bool> {
    schema(t)?;
    let rule: Option<String> = t.query_row(
        "SELECT rule FROM histories WHERE id=?1
         AND NOT EXISTS(SELECT 1 FROM manual_runs WHERE run=?1)",
        [run],
        |row| row.get(0),
    )
    .optional().map_err(db)?;
    match rule {
        Some(rule) => Ok(!owner::belongs_to_panel(t, &rule)?),
        None => Ok(false),
    }
}

/// Whether Stop (`cancel_history`) ended this run.
pub(crate) fn stopped(t: &Transaction, run: i64) -> Result<bool> {
    t.query_row(
        "SELECT coalesce(canceled,0) FROM histories WHERE id=?",
        [run],
        |r| r.get(0),
    )
    .optional()
    .map(|stopped| stopped.unwrap_or(false))
    .map_err(db)
}
const RUNNING: &str = "SELECT id FROM histories WHERE canceled=0 AND seq IS NULL
    AND id NOT IN (SELECT run FROM run_results)";

/// The unfinished run that takes this subject's events.
fn running(t: &Transaction, rule: &str, subject: Option<&str>) -> Result<Option<i64>> {
    t.query_row(
        &format!("{RUNNING} AND rule=? AND subject=?"),
        params![rule, subject],
        |r| r.get(0),
    )
    .optional()
    .map_err(db)
}
/// The run that already has this event.
fn event_run(t: &Transaction, rule: &str, key: &str) -> Result<Option<i64>> {
    t.query_row(
        "SELECT run FROM events WHERE rule=? AND key=?",
        [rule, key],
        |r| r.get(0),
    )
    .optional()
    .map_err(db)
}
/// The rule's newest run, when that is an event it missed.
fn last_missed_event(t: &Transaction, rule: &str) -> Result<Option<i64>> {
    t.query_row(
        "SELECT h.id FROM histories h JOIN run_results r ON r.run=h.id
        WHERE h.id=(SELECT max(id) FROM histories WHERE rule=?1) AND r.status=?2
        AND EXISTS(SELECT 1 FROM events WHERE run=h.id AND rule=?1)",
        [rule, MISSED],
        |r| r.get(0),
    )
    .optional()
    .map_err(db)
}
fn add_event(t: &Transaction, run: i64, e: Event) -> Result<()> {
    t.execute(
        "INSERT INTO events VALUES(?,?,?,?,?)",
        params![run, e.rule, e.key, e.subject, e.at],
    )
    .map(drop)
    .map_err(db)
}

#[cfg(test)]
mod tests {
    use super::{Zone, offset};
    use std::path::Path;

    fn slim(version: u8) -> Vec<u8> {
        let mut header = [0; 44];
        header[..4].copy_from_slice(b"TZif");
        header[4] = version;
        header[39] = 1;
        header[43] = 1;
        let mut data = header.to_vec();
        data.extend([0; 7]); // UTC placeholder
        header[35] = 2;
        header[39] = 2;
        header[43] = 8;
        data.extend(header);
        data.extend(1772953200_i64.to_be_bytes());
        data.extend(1793512800_i64.to_be_bytes());
        data.extend([1, 0]);
        data.extend((-18000_i32).to_be_bytes());
        data.extend([0, 0]);
        data.extend((-14400_i32).to_be_bytes());
        data.extend(b"\x01\x04EST\0EDT\0\n\n");
        data
    }

    #[test]
    fn parity_bots_host_clock_follows_tz_then_the_system_then_utc() {
        let system = Path::new("/usr/share/zoneinfo/Asia/Yangon");
        let missing = Path::new("/nonexistent");
        let delta = |tz, file| Zone::host(tz, file).delta(0).unwrap() / 60000;
        assert_eq!(delta(Some("Asia/Kathmandu"), system), 330);
        assert_eq!(delta(Some(":Asia/Kathmandu"), system), 330);
        for tz in [None, Some(""), Some("No/Such_Zone")] {
            assert_eq!(delta(tz, system), 390);
            assert_eq!(delta(tz, missing), 0);
        }
    }
    #[test]
    fn slim_transitions() {
        for version in *b"23" {
            let data = slim(version);
            assert_eq!(
                [1772953199999, 1772953200000, 1793512799999, 1793512800000]
                    .map(|ms| offset(&data, ms)),
                [
                    Some(-18000000),
                    Some(-14400000),
                    Some(-14400000),
                    Some(-18000000)
                ]
            );
        }
    }

    #[test]
    fn malformed_second_block_never_uses_placeholder() {
        let data = slim(b'3');
        let mut bad_magic = data.clone();
        bad_magic[51] = 0;
        let mut bad_count = data.clone();
        bad_count[83..87].fill(255);
        let mut bad_type = data.clone();
        bad_type[111] = 2;
        assert_eq!(
            [&data[..51], &data[..131], &bad_magic, &bad_count, &bad_type]
                .map(|bytes| offset(bytes, 1772953200000)),
            [None; 5]
        );
    }

    fn with_footer(version: u8, transitions: bool, footer: &[u8]) -> Vec<u8> {
        let mut data = slim(version);
        if !transitions {
            data[86] = 0;
            data.drain(95..113);
        }
        data.truncate(data.len() - 2);
        data.extend_from_slice(footer);
        data
    }

    #[test]
    fn recurring_after_tail_and_without_transitions() {
        for version in *b"234" {
            for transitions in [true, false] {
                let data = with_footer(version, transitions, b"\nEST5EDT,M3.2.0,M11.1.0\n");
                // 2027 spring at 07 UTC, fall at 06 UTC.
                assert_eq!(
                    [
                        1798761600000,
                        1805007599999,
                        1805007600000,
                        1814400000000,
                        1825567199999,
                        1825567200000
                    ]
                    .map(|ms| offset(&data, ms)),
                    [
                        Some(-18000000),
                        Some(-18000000),
                        Some(-14400000),
                        Some(-14400000),
                        Some(-14400000),
                        Some(-18000000)
                    ]
                );
                assert_eq!(offset(&data, 2147483648000), None);
            }
        }
    }

    #[test]
    fn southern_and_julian_rules() {
        let data = with_footer(b'4', false, b"\n<+1030>-10:30<+11>-11,M10.1.0,M4.1.0\n");
        assert_eq!(offset(&data, 1798761600000), Some(39600000));
        assert_eq!(offset(&data, 1814400000000), Some(37800000));
        let data = with_footer(b'3', false, b"\nSTD0DST,J60/-1,300/26\n");
        assert_eq!(offset(&data, 1835481600000 - 3600001), Some(0));
        assert_eq!(offset(&data, 1835481600000 - 3600000), Some(3600000));
        let fixed = with_footer(b'2', false, b"\n<+0545>-5:45\n");
        assert_eq!(offset(&fixed, -1), Some(20700000));
    }

    #[test]
    fn invalid_footer_never_freezes_last_offset() {
        for footer in [
            "",
            "EST5",
            "\nEST5",
            "\nEST5EDT\n",
            "\nEST5EDT,M13.1.0,M4.1.0\n",
            "\nEST5EDT,M3.2.0/168,M4.1.0\n",
            "\nEST5EDT,J0,300\n",
            "\nEST5junk!\n",
            "\nEST5\nextra\n",
            "\nUTC0\n",
        ] {
            assert_eq!(
                offset(&with_footer(b'3', true, footer.as_bytes()), 1814400000000),
                None,
                "{footer:?}"
            );
        }
    }

    #[test]
    fn footer_does_not_replace_explicit_history() {
        let data = with_footer(b'2', true, b"\nEST5\n");
        assert_eq!(offset(&data, 1772953200000), Some(-14400000));
        assert_eq!(offset(&data, 1793512800000), Some(-18000000));
        assert_eq!(offset(&data, 1814400000000), Some(-18000000));
    }
}

// A committed item is a durable local owner. An interrupted notification
// does not orphan its open conversation, even after a feature downgrade.
impl Host {
    fn reconcile_board_runs(&self,t:&Transaction<'_>,rule:Option<&str>)->Result<()> {
        if !t.prepare("SELECT 1 FROM sqlite_schema WHERE type='table' AND name='inbox_items'")
            .and_then(|mut q|q.exists([])).map_err(db)? {return Ok(())}
        if !t.prepare("SELECT 1 FROM inbox_items LIMIT 1").and_then(|mut q|q.exists([])).map_err(db)? {
            return Ok(());
        }
        let runs=t.prepare(&format!("SELECT i.run,w.status FROM inbox_items i
            LEFT JOIN work_items w ON w.id=i.item WHERE i.run IN ({RUNNING})
            AND (?1 IS NULL OR i.rule=?1)"))
            .and_then(|mut q|q.query_map([rule],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,Option<i64>>(1)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()).map_err(db)?;
        for (run,status) in runs {
            match status {
                Some(0..=3)=>{ t.execute("UPDATE run_owners SET owner=? WHERE run=? AND owner<>?",
                    params![self.instance,run,self.instance]).map_err(db)?; }
                Some(4)=>{settle(t,run,"completed",None)?;}
                _=>{settle(t,run,"dispatch_failed",Some("itemClosed"))?;}
            }
        }
        Ok(())
    }
}
