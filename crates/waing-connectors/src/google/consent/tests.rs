use super::*;

const CLIENT: &str = "fixture.apps.googleusercontent.com";
const ACCOUNT: &str = "test@example.invalid";
const SEARCH: &str = "google.gmail.search";

#[test]
fn workspace_actions_request_only_their_own_scopes() {
    let cases: &[(&[&str], &[&str])] = &[
        (&[SEARCH], &["gmail.readonly"]),
        (&["google.gmail.draft"], &["gmail.readonly", "gmail.compose"]),
        (&["google.calendar.suggestTime"], &["calendar.calendarlist.readonly", "calendar.events.freebusy"]),
        (&["google.drive.search", "google.drive.read"], &["drive.readonly"]),
    ];
    for &(actions, suffixes) in cases {
        let (_, prompt) = Flow::start_for_actions(CLIENT, 4001, ACCOUNT, actions).unwrap();
        let mut expected = vec![String::from("openid"), String::from("email")];
        expected.extend(suffixes.iter().map(|name| format!("https://www.googleapis.com/auth/{name}")));
        assert_eq!(prompt.scopes, expected);
        assert!(prompt.authorize_url.contains("&include_granted_scopes=false&"));
        assert!(prompt.authorize_url.contains("&access_type=online&"));
        assert!(!actions_ready(actions, &expected[1..]));
        expected.reverse();
        assert!(actions_ready(actions, &expected));
        *expected.iter_mut().find(|s| s.as_str() == "email").unwrap() =
            "https://www.googleapis.com/auth/userinfo.email".into();
        assert!(actions_ready(actions, &expected));
        expected.push("https://www.googleapis.com/auth/gmail.modify".into());
        assert!(!actions_ready(actions, &expected));
    }
    for invalid in ["google.gmail.send", "google.gmail.modify", "google.drive.upload", "unknown"] {
        assert!(action_scopes(&[SEARCH, invalid]).is_err());
    }
    assert!(action_scopes(&[]).is_err());
    let (_, owner) = Flow::start(CLIENT, 4001, None, &[], &[]).unwrap();
    assert_eq!(owner.scopes, services::requested_scopes(&[], &services::CHOICES).unwrap());
    assert!(owner.authorize_url.contains("&access_type=offline&include_granted_scopes=true&"));
}

#[test]
fn action_consent_requires_the_bound_grant_before_publication() {
    for attempt in 0..4 {
        let (mut flow, prompt) = Flow::start_for_actions(CLIENT, 4001, ACCOUNT, &[SEARCH]).unwrap();
        let id = &prompt.flow_id;
        let state = prompt.authorize_url.split("&state=").nth(1).unwrap().split('&').next().unwrap();
        flow.callback(id, &format!("{}?state={state}&code=fixture", prompt.redirect_uri)).unwrap();
        let mut published = false;
        let commit = || { published = true; Ok(()) };
        let mut granted = prompt.scopes;
        if attempt == 1 { granted.push("https://www.googleapis.com/auth/gmail.compose".into()); }
        let account = if attempt == 2 { "other@example.invalid" } else { ACCOUNT };
        let result = if attempt == 0 {
            flow.publish(id, Some(account), commit)
        } else {
            flow.publish_for_actions(id, Some(account), &granted, commit)
        };
        assert_eq!(result.is_ok(), attempt == 3);
        assert_eq!(published, attempt == 3);
        assert_eq!(flow.status(id).unwrap().1, if published { State::Connected } else { State::Failed });
    }
}

#[test]
fn inbox_scope_is_independent_of_full_gmail() {
    let read = action_scopes(&[SEARCH]).unwrap();
    assert!(actions_ready(&["google.gmail.watch"], &read));
    assert!(!services::ready("gmail", &read));
    for denied in ["google.gmail.draft", "google.gmail.send", "google.gmail.modify", "google.contacts.search"] {
        assert!(!actions_ready(&[denied], &read));
    }
}

#[test]
fn owner_exchange_rejects_stale_or_changed_identity() {
    let (mut flow, prompt) = Flow::start_for_actions(CLIENT, 4001, ACCOUNT, &["google.gmail.watch"]).unwrap();
    let id = &prompt.flow_id;
    let state = prompt.authorize_url.split("&state=").nth(1).unwrap().split('&').next().unwrap();
    let callback = format!("{}?state={state}&code=fixture", prompt.redirect_uri);
    flow.callback(id, &callback).unwrap();
    assert!(flow.callback(id, &callback).is_err());
    assert!(flow.publish_for_actions(id, Some("other@example.invalid"), &prompt.scopes, || Ok(())).is_err());
}
