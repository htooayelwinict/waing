//! Live Luna with an in-memory Google transport. No Google account or send route.
mod workspace_calendar;
mod workspace_draft;
mod workspace_read;
mod workspace_model;

use serde_json::json;

use serde_json::Value;
use waing_code::google::{Adapter, Workspace};
use waing_host::{Config, Sdk, Session, SessionId, SessionKey, SessionSpec};

fn dispatch<W: Workspace>(
    session: &Session,
    workspace: W,
    account: &str,
    action: &str,
    args: &Value,
) -> Result<Value, String> {
    let adapter =
        Adapter::for_session(workspace, session.as_core()).map_err(|_| "Missing session lease")?;
    let grant = adapter
        .approve(account, action, args.clone())
        .map_err(|_| format!("Invalid arguments for {action}"))?;
    let result = adapter.run(grant);
    adapter.revocation().revoke();
    result.map_err(|e| format!("{action} failed ({e:?})"))
}

fn scenario(id: &str) -> Result<(&'static [&'static str], &'static str), String> {
    Ok(match id {
        "E14" => (
            &["google.gmail.search"],
            include_str!("prompts/E14-inbox.txt"),
        ),
        "E15" => (
            &["google.gmail.draft"],
            include_str!("prompts/E15-draft.txt"),
        ),
        "E16" => (
            &["google.calendar.suggestTime"],
            include_str!("prompts/E16-calendar.txt"),
        ),
        "E17" => (
            &["google.drive.search", "google.drive.read"],
            include_str!("prompts/E17-drive.txt"),
        ),
        _ => return Err("Choose E14, E15, E16 or E17".into()),
    })
}

fn session(id: &str) -> Result<Session, String> {
    Sdk::local(Config {
        version: (1, 0),
        principal: "fixture".into(),
        policy_revision: 1,
        required: vec![],
    })
    .and_then(|sdk| {
        sdk.local_session(SessionSpec::Create(SessionKey {
            id: SessionId::new(id)?,
            generation: 1,
        }))
    })
    .map_err(|_| "Cannot start Workspace session".into())
}

fn run(id: &str, key: &str, snapshot: Option<workspace_calendar::Snapshot>, version: u64) -> Result<String, String> {
    let (actions, prompt) = scenario(id)?;
    let prompt = if id == "E16" { workspace_calendar::prompt(prompt) } else { prompt.to_owned() };
    let session = session(id)?;
    let mut search = None;
    let answer = workspace_model::run(key, actions, &prompt, |action, args| {
        match action {
            "google.gmail.search" => workspace_read::inbox(&session, args),
            "google.gmail.draft" => workspace_draft::run(&session, args),
            "google.calendar.suggestTime" => workspace_calendar::week(&session, args, snapshot),
            "google.drive.search" => {
                let found = workspace_read::search(&session, args, version)?;
                search = Some(found.clone());
                Ok(found)
            }
            "google.drive.read" => workspace_read::read(
                &session,
                args,
                search.as_ref().ok_or("Missing Drive search")?,
                version,
            ),
            _ => return Err("Unexpected service".into()),
        }
    })?;
    if let Some(data) = snapshot {
        if serde_json::from_str::<Value>(&answer).ok() != Some(data.expected()) {
            return Err("Calendar answer differs from the two schedules".into());
        }
    } else {
        check_answer(id, &answer, version)?;
    }
    Ok(answer)
}
fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let projected = args == ["--calendar-snapshot", "E16"];
    let drive = args == ["--drive-snapshot", "E17"];
    if !projected && !drive && (args.len() != 2 || args[0] != "--live-luna") {
        return Err("Use --live-luna E14, E15, E16 or E17".into());
    }
    let mut key = String::new();
    std::io::stdin()
        .read_line(&mut key)
        .map_err(|_| "Missing input")?;
    let snapshot = if projected {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(|_| "Missing availability")?;
        Some(workspace_calendar::Snapshot::parse(&line)?)
    } else { None };
    let version = if drive {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map_err(|_| "Missing Drive version")?;
        workspace_read::drive_version(&line)?
    } else { 3 };
    let answer = run(&args[1], key.trim(), snapshot, version)?;
    if drive {
        println!("{}", json!({"case":"E17","model":"gpt-6-luna","workspace":"drive-snapshot","matched":true}));
        return Ok(());
    }
    if projected {
        println!("{}",json!({"case":"E16","model":"gpt-6-luna","workspace":"calendar-snapshot","days":3,"matched":true}));
        return Ok(());
    }
    println!(
        "{}",
        json!({"case":args[1],"model":"gpt-6-luna","workspace":"in-memory","answer":answer})
    );
    Ok(())
}

#[test]
fn drive_snapshot_requires_the_observed_version_through_read_and_answer() {
    let version = workspace_read::drive_version("47\n").unwrap();
    let session = session("E17").unwrap();
    let found = workspace_read::search(&session, &json!({"in":"test","query":"Spec"}), version).unwrap();
    let file = &found["files"][0];
    assert_eq!(file["version"], "47");
    let result = workspace_read::read(&session, &json!({"ref":file["id"]}), &found, version).unwrap();
    assert_eq!(result["file"], *file);
    let mut answer = json!({"id":file["id"],"version":"47","requirements":[
        "Export as JSON.","Preserve order.","Reject duplicate IDs."
    ]});
    check_answer("E17", &answer.to_string(), version).unwrap();
    answer["version"] = json!("3");
    assert!(check_answer("E17", &answer.to_string(), version).is_err());
    for invalid in ["", "0", "03", "3\n4", "1.0", "18446744073709551616"] {
        assert!(workspace_read::drive_version(invalid).is_err());
    }
}

#[test]
fn reject_incorrect_answers() {
    for (id, answer) in [
        ("E14", r#"[{"id":"m01","action":"publish April schedule"}]"#),
        ("E15", r#"{"draft":"d2","sent":true}"#),
        (
            "E16",
            r#"[{"date":"2027-01-04","start":"09:00","end":"09:30"}]"#,
        ),
        (
            "E17",
            r#"{"id":"spec_000000000000007","version":null,"requirements":["Export as JSON.","Preserve order.","Reject duplicate IDs."]}"#,
        ),
    ] {
        assert!(check_answer(id, answer, 3).is_err(), "{id}");
    }
}

fn check_answer(id: &str, answer: &str, version: u64) -> Result<(), String> {
    // Independent fixture expectations. Never include these in model instructions.
    let expected = match id {
        "E14" => json!([
            {"id":"m01","action":"publish April schedule"},
            {"id":"m04","action":"confirm quantities"}
        ]),
        "E15" => json!({"draft":"d2","sent":false}),
        "E16" => json!([
            {"date":workspace_calendar::date(0),"start":"09:30","end":"10:00"},
            {"date":workspace_calendar::date(1),"start":"09:00","end":"09:30"},
            {"date":workspace_calendar::date(2),"start":"09:30","end":"10:00"}
        ]),
        "E17" => json!({"id":"spec_000000000000007","version":version.to_string(),"requirements":[
            "Export as JSON.","Preserve order.","Reject duplicate IDs."
        ]}),
        _ => return Err("Unknown Workspace case".into()),
    };
    let actual: serde_json::Value =
        serde_json::from_str(answer).map_err(|_| format!("{id} expected one JSON answer"))?;
    if actual != expected {
        return Err(format!("{id} answer differs from the fixture: {actual}"));
    }
    Ok(())
}

#[test]
fn draft_prompt_requires_one_call_and_a_result_before_answering() {
    let (_, prompt) = scenario("E15").unwrap();
    assert!(prompt.contains("Call google_gmail_draft exactly once"));
    assert!(prompt.contains("Wait for the tool result"));
    assert!(prompt.contains("gmail:thread:t2"));
}

#[test]
fn inbox_prompt_pins_the_single_field_request() {
    let (_, prompt) = scenario("E14").unwrap();
    assert!(prompt.contains(r#"{"query":"is:unread subject:Cedar"}"#));
    assert!(prompt.contains("Omit limit and pageToken"));
}

#[test]
fn calendar_prompt_explains_the_three_day_selection_rule() {
    let (_, prompt) = scenario("E16").unwrap();
    assert!(prompt.contains("earliest three distinct weekdays"));
    assert!(prompt.contains("earliest shared opening on each"));
}
