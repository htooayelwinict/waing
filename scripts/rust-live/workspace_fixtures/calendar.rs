//! E16 uses the Calendar SDK with a closed, in-memory Workspace transport.
use serde_json::{Value, json};
use waing_connectors::google::{self, Error, Workspace};

pub(super) const GUEST: &str = "participant@example.invalid";

pub(super) struct Calendar;

impl Workspace for Calendar {
    fn request(
        &self,
        service: &'static str,
        method: &'static str,
        path: &str,
        body: Option<&Value>,
    ) -> google::Result<Value> {
        match (service, method, path, body) {
            ("calendar", "GET", "/calendar/v3/users/me/calendarList/primary", None) => {
                Ok(json!({"id": "primary", "timeZone": "UTC"}))
            }
            ("calendar", "POST", "/calendar/v3/freeBusy", Some(query)) => {
                let expected = json!({
                    "timeMin": format!("{}T00:00:00.000Z", day(0)),
                    "timeMax": format!("{}T00:00:00.000Z", day(7)),
                    "timeZone": "UTC",
                    "items": [{"id": "primary"}, {"id": GUEST}]
                });
                if query != &expected {
                    return Err(Error::Invalid);
                }
                // Close the remainder of the week after Wednesday.
                Ok(json!({"calendars": {
                    "primary": {"busy": [
                        {"start":format!("{}T09:00:00Z", day(0)),"end":format!("{}T09:30:00Z", day(0))},
                        {"start":format!("{}T09:00:00Z", day(2)),"end":format!("{}T09:30:00Z", day(2))},
                        {"start":format!("{}T00:00:00Z", day(3)),"end":format!("{}T00:00:00Z", day(7))}
                    ]},
                    (GUEST): {"busy": [
                        {"start":format!("{}T09:30:00Z", day(1)),"end":format!("{}T10:00:00Z", day(1))}
                    ]}
                }}))
            }
            _ => Err(Error::Denied),
        }
    }
}

#[test]
fn e16_moves_beyond_the_original_week() {
    // Jan 1, 2027 was Friday. Keep two full days of margin for local offsets.
    assert_eq!(fixture_day(0, 0), "2027-01-04");
    assert_eq!(fixture_day(3, 0), "2027-01-11");
    assert_eq!(fixture_day(3, -1), "2027-01-10");
    assert_eq!(fixture_day(364, 0), "2028-01-03");
    assert_eq!(fixture_day(420, 1), "2028-02-29");
}

// Keep the original Monday until the local start could be clamped to now.
// All transports, prompts and score checks share one date anchor per process.
pub(super) fn day(offset: i64) -> String {
    static TODAY: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    let today = TODAY.get_or_init(|| {
        let seconds = std::time::UNIX_EPOCH.elapsed().unwrap().as_secs() as i64;
        (seconds - 1_798_761_600).div_euclid(86400)
    });
    fixture_day(*today, offset)
}

fn fixture_day(today: i64, offset: i64) -> String {
    let monday = 3 + 7 * ((today.max(0) + 6) / 7);
    let mut remaining = monday + offset;
    for year in 2027.. {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let months = [31, if leap { 29 } else { 28 }, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        for (month, length) in months.iter().enumerate() {
            if remaining < *length {
                return format!("{year}-{:02}-{:02}", month + 1, remaining + 1);
            }
            remaining -= length;
        }
    }
    unreachable!()
}
