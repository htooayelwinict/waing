//! Project two authorized calendars to ten weekday half-hours each.
//! No event listing, booking, reminders or attendee notifications.
use super::week::day;
use serde_json::{Value, json};
use waing_connectors::google::Workspace;

const PATH: &str = "/calendar/v3/freeBusy";
const INVALID: &str = "Incomplete Calendar availability";
const TIMES: [&str; 3] = ["09:00", "09:30", "10:00"];

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use waing_connectors::google;

    struct Api<'a>(&'a Fixture, AtomicUsize, bool);
    impl Workspace for Api<'_> {
        fn request(
            &self,
            service: &'static str,
            method: &'static str,
            path: &str,
            body: Option<&Value>,
        ) -> google::Result<Value> {
            assert!(self.0.permits(service, method, path, body));
            let i = self.1.fetch_add(1, Ordering::SeqCst);
            assert_eq!(body, Some(&self.0.queries[i]));
            let mut reply =
                json!({"calendars":{"primary":{"busy":[]},(self.0.other.as_str()):{"busy":[]}}});
            if i == 1 {
                reply["calendars"]["primary"]["busy"] =
                    json!([{"start":body.unwrap()["timeMin"],"end":body.unwrap()["timeMax"]}]);
            }
            if self.2 {
                reply["calendars"][&self.0.other]["errors"] = json!([{"reason":"notFound"}]);
            }
            Ok(reply)
        }
    }

    #[test]
    fn only_selected_half_hours_and_both_calendars_required() {
        assert!(Fixture::new("person@example.com").is_err());
        let f = Fixture::new("fixture@group.calendar.google.com").unwrap();
        let mut q = f.queries[0].clone();
        assert!(!f.permits(
            "calendar",
            "POST",
            "/calendar/v3/calendars/primary/events",
            Some(&q)
        ));
        q["items"][1]["id"] = json!("unrelated@example.invalid");
        assert!(!f.permits("calendar", "POST", PATH, Some(&q)));
        let bad = Api(&f, AtomicUsize::new(0), true);
        assert!(f.snapshot(&bad).is_err());
        assert_eq!(bad.1.load(Ordering::SeqCst), 1);
        let good = Api(&f, AtomicUsize::new(0), false);
        assert_eq!(
            f.snapshot(&good).unwrap(),
            format!("{} 0100000000 0000000000", day(0))
        );
        assert_eq!(good.1.load(Ordering::SeqCst), 10);
    }
}

#[derive(Clone)]
pub struct Fixture {
    other: String,
    queries: [Value; 10],
}
impl Fixture {
    pub fn new(other: &str) -> Result<Self, &'static str> {
        let local = other
            .strip_suffix("@group.calendar.google.com")
            .ok_or("Expected a secondary calendar ID")?;
        if local.is_empty()
            || local.len() > 256
            || !local
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err("Invalid secondary calendar ID");
        }
        let queries = std::array::from_fn(|i| {
            let date = day((i / 2) as i64);
            json!({"timeMin":format!("{date}T{}:00Z",TIMES[i%2]),"timeMax":format!("{date}T{}:00Z",TIMES[i%2+1]),
                "timeZone":"UTC","items":[{"id":"primary"},{"id":other}]})
        });
        Ok(Self {
            other: other.into(),
            queries,
        })
    }
    pub fn permits(&self, service: &str, method: &str, path: &str, body: Option<&Value>) -> bool {
        service == "calendar"
            && method == "POST"
            && path == PATH
            && body.is_some_and(|q| self.queries.contains(q))
    }
    pub fn snapshot(&self, workspace: &dyn Workspace) -> Result<String, &'static str> {
        let mut masks = [String::new(), String::new()];
        for query in &self.queries {
            let reply = workspace
                .request("calendar", "POST", PATH, Some(query))
                .map_err(|_| INVALID)?;
            for (i, id) in ["primary", self.other.as_str()].iter().enumerate() {
                let row = &reply["calendars"][*id];
                if row
                    .get("errors")
                    .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty()))
                {
                    return Err(INVALID);
                }
                let busy = row["busy"].as_array().ok_or(INVALID)?;
                masks[i].push(if busy.is_empty() { '0' } else { '1' });
            }
        }
        Ok(format!("{} {} {}", day(0), masks[0], masks[1]))
    }
}
