use super::*;
use serde_json::json;

#[test]
fn service_choices_are_monotonic_and_calendar_requires_all_three_scopes() {
    let gmail = requested_scopes(&[], &["gmail"]).unwrap();
    let full = requested_scopes(&gmail, &["files","gmail","calendar"]).unwrap();
    assert_eq!(full.len(), 12);
    assert!(gmail.iter().all(|s| full.contains(s)));
    assert!(ready("contacts",&gmail));
    assert!(!ready("drive",&gmail));
    assert!(ready("docs",&full) && ready("sheets",&full));
    assert!(ready("calendar",&full));
    let partial = full.into_iter().filter(|s| !s.ends_with("freebusy")).collect::<Vec<_>>();
    assert!(!ready("calendar",&partial));
    assert!(requested_scopes(&[], &["unknown"]).is_none());
}

#[test]
fn matrix_service_inputs_from_orca_3036a454() {
    let samples = [
        ("gmail.search",json!({"query":"is:unread"})), ("gmail.read",json!({"ref":"m"})),
        ("gmail.attachment",json!({"ref":"m/a"})),
        ("gmail.draft",json!({"to":["Ada"],"attachments":[{"name":"file","data":"YQ=="}]})),
        ("gmail.send",json!({"ref":"draft-1"})),
        ("gmail.modify",json!({"refs":["m"],"add":["STARRED"]})),
        ("calendar.list",json!({})), ("calendar.calendars",json!({})),
        ("calendar.get",json!({"ref":"event"})),
        ("calendar.create",json!({"title":"Standup","start":"09:00","duration":"30m","repeat":"weekly"})),
        ("calendar.update",json!({"ref":"event","series":true,"title":"Sync"})),
        ("calendar.delete",json!({"ref":"event","series":false})),
        ("calendar.respond",json!({"ref":"event","answer":"maybe"})),
        ("calendar.suggestTime",json!({"with":["Ada"],"duration":"30m"})),
        ("contacts.find",json!({"query":"Ada"})),
        ("drive.list",json!({"folder":"root"})), ("drive.search",json!({"query":"totals"})),
        ("drive.read",json!({"ref":"file"})), ("drive.download",json!({"ref":"file"})),
        ("drive.upload",json!({"name":"file","data":"YQ=="})),
        ("drive.mkdir",json!({"name":"Folder"})), ("drive.move",json!({"ref":"file","folder":"to"})),
        ("drive.share",json!({"ref":"file","with":["a@example.org"],"role":"reader"})),
        ("docs.read",json!({"ref":"doc"})), ("docs.create",json!({"title":"Plan","markdown":""})),
        ("docs.append",json!({"ref":"doc","markdown":"# Update"})),
        ("docs.replace",json!({"ref":"doc","pairs":[{"old":"one","new":"two"}],"suggest":true})),
        ("docs.comment",json!({"ref":"doc","text":"Check this","on":"total"})),
        ("sheets.create",json!({"title":"Data"})), ("sheets.read",json!({"ref":"s","range":"A1:C3"})),
        ("sheets.write",json!({"ref":"s","range":"A1","values":[[1]]})),
        ("sheets.append",json!({"ref":"s","values":[["item",true]]})),
        ("sheets.upsert",json!({"ref":"s","values":[["item",2]],"key":"item"})),
    ];
    assert_eq!(samples.len(),33);
    for (method, mut params) in samples {
        let action = format!("google.{method}");
        let spec = describe(&action).unwrap();
        assert!(spec.accepts(&params), "{action}");
        params["botToken"] = json!("caller supplied");
        assert!(!spec.accepts(&params));
    }
    for (method, bad) in [
        ("gmail.send",json!({"to":["Ada"],"body":"not a draft reference"})),
        ("docs.replace",json!({"ref":"doc","pairs":[{"old":"","new":"replace everything"}]})),
        ("sheets.write",json!({"ref":"sheet","range":"Private!A1","values":[[1]]})),
        ("calendar.update",json!({"ref":"event","repeat":"weekly"})),
        ("drive.share",json!({"ref":"doc","with":["a@example.org"],"role":"owner"})),
        ("gmail.draft",json!({"attachments":[{"name":"x","url":"not file data"}]})),
    ] {
        assert!(!describe(&format!("google.{method}")).unwrap().accepts(&bad));
    }
}
