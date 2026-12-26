//! E16 uses the Calendar SDK with a closed, in-memory Workspace transport.
use serde_json::{Value, json};
#[path = "workspace_fixtures/calendar.rs"]
mod fixture;
use fixture::{Calendar, GUEST, day};
pub fn prompt(template: &str) -> String {
    template.replace("{from}", &day(0)).replace("{to}", &day(6))
}
pub fn date(offset: i64) -> String {
    day(offset)
}

pub fn week(
    session: &waing_host::Session,
    args: &Value,
    snapshot: Option<Snapshot>,
) -> Result<Value, String> {
    if args
        != &json!({"from":day(0),"to":day(6),"with":[GUEST],"duration":"30m","hours":"09:00-10:00"})
    {
        return Err("Calendar arguments outside the requested window".into());
    }
    if let Some(data) = snapshot {
        return super::dispatch(
            session,
            data,
            "organizer@example.invalid",
            "google.calendar.suggestTime",
            args,
        );
    }
    super::dispatch(
        session,
        Calendar,
        "organizer@example.invalid",
        "google.calendar.suggestTime",
        args,
    )
}

#[test]
fn snapshot_requires_two_complete_schedules_and_checks_intersection() {
    let make = |a: &str, b: &str| Snapshot::parse(&format!("{} {a} {b}", day(0)));
    for mask in ["000000000", "10000000000", "000000000x", "1111111111"] {
        assert!(make(mask, "0000000000").is_err());
    }
    assert!(Snapshot::parse("2000-01-01 0000000000 0000000000").is_err());
    let selected = make("1000110000", "0010001000").unwrap();
    assert_eq!(
        selected.expected(),
        json!([
            {"date":day(0),"start":"09:30","end":"10:00"},
            {"date":day(1),"start":"09:30","end":"10:00"},
            {"date":day(3),"start":"09:30","end":"10:00"}
        ])
    );
    let result = google::run(
        &selected,
        "fixture@example.invalid",
        "google.calendar.suggestTime",
        &json!({"from":day(0),"to":day(6),"with":[GUEST],"duration":"30m","hours":"09:00-10:00"}),
    )
    .unwrap();
    assert_eq!(
        result["slots"][2]["start"],
        format!("{}T09:30:00.000Z", day(3))
    );
    assert_eq!(result["unknown"], json!([]));
}

use waing_connectors::google::{self, Error, Workspace};

/// UTC weekday half-hours from 09:00 to 10:00. No IDs or event data.
#[derive(Clone, Copy)]
pub struct Snapshot([[bool; 10]; 2]);

impl Snapshot {
    pub fn parse(line: &str) -> Result<Self, String> {
        let mut parts = line.split_ascii_whitespace();
        if parts.next() != Some(day(0).as_str()) {
            return Err("Wrong calendar week".into());
        }
        let mut masks = [[false; 10]; 2];
        for mask in &mut masks {
            let raw = parts
                .next()
                .filter(|s| s.len() == 10)
                .ok_or("Incomplete calendar")?;
            for (slot, byte) in mask.iter_mut().zip(raw.bytes()) {
                *slot = match byte {
                    b'0' => false,
                    b'1' => true,
                    _ => return Err("Unknown availability".into()),
                };
            }
        }
        let data = Self(masks);
        if parts.next().is_some() || data.expected().as_array().unwrap().len() != 3 {
            return Err("Expected two schedules with three shared days".into());
        }
        Ok(data)
    }

    pub fn expected(&self) -> Value {
        let mut days = Vec::new();
        for d in 0..5 {
            for half in 0..2 {
                if self.0.iter().all(|mask| !mask[2 * d + half]) {
                    days.push(
                        json!({"date":day(d as i64),"start":CLOCK[half],"end":CLOCK[half+1]}),
                    );
                    break;
                }
            }
            if days.len() == 3 {
                break;
            }
        }
        Value::Array(days)
    }
}

const CLOCK: [&str; 3] = ["09:00", "09:30", "10:00"];

impl Workspace for Snapshot {
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        // The fixture enforces the same exact primary, guest and date range.
        let mut reply = Calendar.request(service, method, path, body)?;
        if method == "POST" {
            for (id, mask) in ["primary", GUEST].into_iter().zip(self.0) {
                let mut busy = Vec::new();
                for (i, occupied) in mask.into_iter().enumerate() {
                    if occupied {
                        let date = day((i / 2) as i64);
                        busy.push(json!({"start":format!("{date}T{}:00Z",CLOCK[i%2]),
                            "end":format!("{date}T{}:00Z",CLOCK[i%2+1])}));
                    }
                }
                reply["calendars"][id]["busy"] = Value::Array(busy);
            }
        }
        Ok(reply)
    }
}
