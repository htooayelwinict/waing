//! WP9-1: digests and stored canonical text, pinned for fixed input.
//! Every value here is made from sorted, compact JSON, whatever order the
//! value was built or received in. The expected values were computed from the
//! Python reference form, `json.dumps(sort_keys=True, separators=(",", ":"))`.
use crate::supervisor::{Attempt, Supervisor};
use crate::turns::{Audience, Card};
use rusqlite::params;
use serde_json::{Value, json};

const ADMISSION: &str = "f8bc46b819d53bf90999cfff5dfca26ff7dbcbd7394d428574090573fc44c060";
const BODY: &str = r#"{"actor":{"bot":"b","grant_revision":0,"host":"local","origin":"terminal","person":"owner","policy_revision":0,"role":"owner","tenant":"local"},"method":"admit","request":{"expected_revision":0,"generation":1,"major":1,"method":"submit","operation_id":"op","payload":"x","target":"b","turn_id":"t"}}"#;

fn actor() -> waing_bots_wire::Actor {
    waing_bots_wire::Actor {
        bot: "b".into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    }
}

fn request() -> Value {
    serde_json::from_str(
        r#"{"payload":"x","target":"b","major":1,"operation_id":"op","turn_id":"t","method":"submit","generation":1,"expected_revision":0}"#,
    )
    .unwrap()
}

fn attempt() -> Attempt {
    Attempt {
        session: "a".repeat(32),
        epoch: 1,
        generation: 1,
    }
}

fn started(host: &crate::Host, supervisor: &Supervisor) -> Attempt {
    let a = attempt();
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO engine_attempts(session,secret,epoch,owner,implementation) VALUES(?,zeroblob(32),1,?,?)",
            params![a.session, host.instance, supervisor.implementation()],
        )
        .unwrap();
    a
}

#[test]
fn a_stored_intent_is_checked_against_the_pinned_digest_in_any_key_order() {
    let reordered = r#"{"request":{"turn_id":"t","target":"b","payload":"x","operation_id":"op","method":"submit","major":1,"generation":1,"expected_revision":0},"method":"admit","actor":{"tenant":"local","role":"owner","policy_revision":0,"person":"owner","origin":"terminal","host":"local","grant_revision":0,"bot":"b"}}"#;
    for raw in [BODY, reordered] {
        assert!(Supervisor::intent_body(&attempt(), "op", ADMISSION, raw).is_ok());
    }
    assert!(Supervisor::intent_body(&attempt(), "op", &"0".repeat(64), BODY).is_err());
}

#[test]
fn an_admission_stores_the_pinned_digest_and_canonical_body() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let supervisor = Supervisor::new(&host).unwrap();
    let a = started(&host, &supervisor);
    // No engine is running, so the dispatch itself may fail; the intent is
    // recorded first.
    let _ = supervisor.admit(&a, &actor(), &request());
    let (digest, body): (String, String) = host
        .connection()
        .unwrap()
        .query_row("SELECT digest,body FROM engine_intents WHERE op='op'", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })
        .unwrap();
    assert_eq!((digest.as_str(), body.as_str()), (ADMISSION, BODY));
}

#[test]
fn recovery_finds_an_intent_by_the_pinned_digest() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let supervisor = Supervisor::new(&host).unwrap();
    let a = started(&host, &supervisor);
    host.connection()
        .unwrap()
        .execute(
            "INSERT INTO engine_intents(session,generation,op,digest,body) VALUES(?,1,'op',?,?)",
            params![a.session, "0".repeat(64), BODY],
        )
        .unwrap();
    let code = |supervisor: &Supervisor| {
        supervisor
            .recovery_state(&a, &actor(), &request())
            .err()
            .map(|e| e.code)
    };
    assert_eq!(code(&supervisor), Some("access_denied"));
    host.connection()
        .unwrap()
        .execute("UPDATE engine_intents SET digest=?", [ADMISSION])
        .unwrap();
    assert_ne!(code(&supervisor), Some("access_denied"));
}

#[test]
fn a_chat_card_stores_canonical_text_and_the_pinned_fingerprint() {
    use crate::imports::Making;
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let bot = host
        .make_once(
            "test:pins",
            "d",
            &Making {
                name: "Scout",
                agent: "claude",
                package: None,
                tool_ids: &[],
                setup: serde_json::Map::new(),
                soul: None,
                finish: None,
            },
        )
        .unwrap()
        .bot;
    let chats = host.chats(&bot, Audience::Owner);
    let home = chats.home("waing").unwrap();
    let card = Card {
        id: "op",
        text: "unfinished",
        sender: "owner",
        ..Default::default()
    };
    chats.enqueue(&home.id, &card, false, false).unwrap();
    let (body, fingerprint): (String, Vec<u8>) = host
        .connection()
        .unwrap()
        .query_row(
            "SELECT body,fingerprint FROM bot_chat_messages WHERE id='op'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(
        body,
        r#"{"claim":false,"connector":false,"editing":false,"effort":null,"hold":null,"images":[],"mail":false,"mode":null,"model":null,"returned":false,"sender":"owner","steer":false,"text":"unfinished"}"#
    );
    let hex: String = fingerprint.iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(
        hex,
        "db3ec12a8fe2129663d220051aa011085b422a03cd144b08116a968c7ce0b440"
    );
}

// A deletion that also removes the folder adds a key after the result was
// built, so its stored text is in order only because it is made canonical.
#[test]
fn a_journal_result_is_stored_as_canonical_text() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let apply = |target: &str, body: String| {
        let frame = [&(body.len() as u32).to_be_bytes()[..], body.as_bytes()].concat();
        let mut by = actor();
        by.bot = target.into();
        let request = waing_bots_wire::read_frame(&mut &frame[..]).unwrap();
        host.apply(waing_bots_wire::Command { actor: by, request }).unwrap();
    };
    let result = |operation: &str| -> String {
        host.connection()
            .unwrap()
            .query_row(
                "SELECT result FROM operations WHERE operation_id=?",
                [operation],
                |r| r.get(0),
            )
            .unwrap()
    };
    apply(
        "local",
        r#"{"action":"bots.create","name":"Other","operation_id":"new","major":1,"expected_revision":0,"target":"local"}"#.into(),
    );
    let made: Value = serde_json::from_str(&result("new")).unwrap();
    let bot = made["bot"]["id"].as_str().unwrap();
    apply(
        bot,
        format!(r#"{{"action":"bots.delete","delete_folder":true,"operation_id":"gone","major":1,"expected_revision":1,"target":"{bot}"}}"#),
    );
    let stored = result("gone");
    let value: Value = serde_json::from_str(&stored).unwrap();
    assert!(value.get("authorized_home").is_some(), "{stored}");
    assert!(value.as_object().is_some_and(|o| o.len() > 1), "{stored}");
    assert_eq!(stored, waing_bots_wire::canonical(&value));
}
