//! Synthetic signatures for the shape in composio-events-ingress.ts:107 and
//! composio-api-answers.ts:12. The Orca API tests contain no raw trigger fixture.
use waing_bots_transport::{Sender, composio::parse, webhook::Signed};
const KEY: &str = "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const USER: &str = "orca-bot-1";
const TRIGGER: &str = "PAPER_CREATED";
const NOW: i64 = 1_800_000_000;

fn delivery() -> Signed<'static> {
    Signed {
        id: "msg_fixture",
        timestamp: "1800000000",
        signature: "v1,L9hSt3j7HQSVLM/QcA/E+Ip3X55QXkrIMevOmlrVTEs=",
        body: concat!(
            r#"{"type":"composio.trigger.message""#,
            r#","metadata":{"user_id":"orca-bot-1","trigger_slug":"PAPER_CREATED"}"#,
            r#","data":{"text":"hello"}}"#,
        )
        .as_bytes(),
    }
}

#[test]
fn signed_trigger_is_stable_across_redelivery() {
    let signed = delivery();
    let first = parse(&signed, KEY, USER, TRIGGER, NOW, 1).unwrap();
    let duplicate = parse(&signed, KEY, USER, TRIGGER, NOW + 10, 2).unwrap();
    assert_eq!((first.id, duplicate.id), (1, 2));
    assert_eq!(first.message, duplicate.message);
    let message = first.message.unwrap();
    assert_eq!(message.event, signed.id);
    assert_eq!(message.thread, TRIGGER);
    assert_eq!(
        message.sender,
        Some(Sender {
            id: USER.into(),
            bot: true
        })
    );
    assert_eq!(message.text, "hello");
    assert_eq!(message.sent_at, NOW);
    assert!(!message.direct);
}

#[test]
fn a_shared_hook_only_matches_the_bound_user_and_trigger() {
    for (user, trigger) in [
        ("orca-bot-2", TRIGGER),
        (USER, "paper_created"),
        ("", TRIGGER),
        (USER, ""),
    ] {
        assert!(parse(&delivery(), KEY, user, trigger, NOW, 1).is_none());
    }
}

#[test]
fn reject_forged_or_expired_calls() {
    for bad in [
        Signed {
            id: "other",
            ..delivery()
        },
        Signed {
            signature: "",
            ..delivery()
        },
        Signed {
            body: b"{}",
            ..delivery()
        },
    ] {
        assert!(parse(&bad, KEY, USER, TRIGGER, NOW, 1).is_none());
    }
    for now in [NOW - 301, NOW + 301] {
        assert!(parse(&delivery(), KEY, USER, TRIGGER, now, 1).is_none());
    }
}

#[test]
fn account_expiration_and_malformed_data_cannot_become_triggers() {
    for signed in [
        Signed {
            body: concat!(
                r#"{"type":"composio.connected_account.expired""#,
                r#","metadata":{"user_id":"orca-bot-1","trigger_slug":"PAPER_CREATED"}"#,
                r#","data":{"id":"ca_1","toolkit":{"slug":"papers"}}}"#,
            )
            .as_bytes(),
            signature: "v1,3SVrLwqBLp8zCorq9kmlDWFny7lL0XauFJ/Dy9nQ4aY=",
            ..delivery()
        },
        Signed {
            body: concat!(
                r#"{"type":"composio.trigger.message""#,
                r#","metadata":{"user_id":"orca-bot-1","trigger_slug":"PAPER_CREATED"}"#,
                r#","data":["x"]}"#,
            )
            .as_bytes(),
            signature: "v1,k1MSjgFxUQ0FpNoEQYEFKMkQZmdAfMfQG0HmjXQmTjM=",
            ..delivery()
        },
    ] {
        assert!(signed.verify(KEY, NOW).is_some());
        assert!(parse(&signed, KEY, USER, TRIGGER, NOW, 1).is_none());
    }
}

#[test]
fn structured_trigger_without_text_preserves_json() {
    let signed = Signed {
        body: concat!(
            r#"{"type":"composio.trigger.message""#,
            r#","metadata":{"user_id":"orca-bot-1","trigger_slug":"PAPER_CREATED"}"#,
            r#","data":{"id":"paper-1"}}"#,
        )
        .as_bytes(),
        signature: "v1,QxC2YX/XWM055SNKsGKA7ndnoTkIm+keP5Vrg4be810=",
        ..delivery()
    };
    let message = parse(&signed, KEY, USER, TRIGGER, NOW, 1)
        .unwrap()
        .message
        .unwrap();
    assert_eq!(message.text.as_bytes(), signed.body);
}

#[test]
fn empty_routing_metadata_cannot_match_an_empty_binding() {
    let signed = Signed {
        body: concat!(
            r#"{"type":"composio.trigger.message""#,
            r#","metadata":{"user_id":"","trigger_slug":""}"#,
            r#","data":{}}"#,
        )
        .as_bytes(),
        signature: "v1,PWgKIzPQ3T26YNQAWy7CCGDXwnpgiQApzh1h6crhnlE=",
        ..delivery()
    };
    assert!(signed.verify(KEY, NOW).is_some());
    assert!(parse(&signed, KEY, "", "", NOW, 1).is_none());
}

#[test]
fn a_valid_signature_cannot_override_the_shared_body_limit() {
    let mut body = delivery().body.to_vec();
    body.resize((1 << 20) + 1, b' ');
    let signed = Signed {
        body: &body,
        signature: "v1,cwVVw+RtLT7vL0IDoolZIQZdrfdEyoBkhyWxSJ06C24=",
        ..delivery()
    };
    assert!(parse(&signed, KEY, USER, TRIGGER, NOW, 1).is_none());
}

mod support;
#[test]
fn verified_toolkit_and_account_stay_bound_to_one_bot_and_project() {
    use waing_bots_transport::composio::Accounts;
    use support::{Fake,reply};
    let good=serde_json::json!({"id":"ca_42","user_id":USER,"toolkit":{"slug":"docs"},"status":"ACTIVE"});
    let mut answers=vec![reply(200,"",r#"{"slug":"docs","name":"Docs"}"#),reply(200,"",&good.to_string())];
    for (k,v) in [("id","another"),("status","EXPIRED"),("user_id","orca-bot-2")] {
        let mut bad=good.clone();
        bad[k]=serde_json::json!(v);
        answers.push(reply(200,"",&bad.to_string()));
    }
    answers.push(reply(200,"",&good.to_string()));
    let fake=Fake::new(answers);
    let client=Accounts::new("fixture",fake.origin()).unwrap();
    assert!(client.toolkit("composio").is_err());
    assert!(client.toolkit("../docs").is_err());
    client.toolkit("docs").unwrap();
    let request=fake.recv().to_ascii_lowercase();
    assert!(request.starts_with("get /api/v3.1/toolkits/docs "));
    assert!(request.contains("x-api-key: fixture\r\n"));
    assert!(!request.contains("authorization:"));
    client.active("docs",USER,"ca_42").unwrap();
    assert!(fake.recv().starts_with("GET /api/v3.1/connected_accounts/ca_42 "));
    for app in ["docs","docs","docs","other"] {
        assert!(client.active(app,USER,"ca_42").is_err());
        fake.recv();
    }
}
