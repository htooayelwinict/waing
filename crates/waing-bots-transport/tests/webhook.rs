//! Hook, actor, call and JSON body from Orca's webhook-contract.json.
//! Signatures generated independently using Python hmac.digest and bytes(range(32)).
use waing_bots_transport::{
    Sender,
    webhook::{Signed, parse},
};

const HOOK: &str = "wh_7Kx2pQ9mZbV4tL1r";
const NOW: i64 = 1800000000;
const FIXTURE: &str = "whsec_AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=";
const SIG: &str = "v1,VO2giuplFI5OFU/aPqERuEU6FlxgqLmCQ3mfSqwg0s0=";
fn sample() -> Signed<'static> {
    Signed {
        id: "call_0123456789abcdefABCD",
        timestamp: "1800000000",
        signature: SIG,
        body: br#"{"action":"opened"}"#,
    }
}

#[test]
fn standard_signing_keys_are_checked_before_installation() {
    assert!(waing_bots_transport::webhook::valid_secret(FIXTURE));
    for invalid in ["","whsec_","whsec_!","YQ=="] {
        assert!(!waing_bots_transport::webhook::valid_secret(invalid));
    }
}

#[test]
fn orca_hook_actor_and_event_survive_a_new_offset() {
    let call = sample();
    let first = parse(&call, FIXTURE, HOOK, NOW, 7).unwrap();
    let duplicate = parse(&call, FIXTURE, HOOK, NOW + 299, 8).unwrap();
    assert_eq!((first.id, duplicate.id), (7, 8));
    assert_eq!(first.message, duplicate.message);
    let message = first.message.unwrap();
    assert_eq!(message.event, call.id);
    assert_eq!(
        message.sender,
        Some(Sender {
            id: format!("webhook:{HOOK}"),
            bot: true
        })
    );
    assert_eq!(message.thread, HOOK);
    assert_eq!(message.sent_at, NOW);
    assert_eq!(message.text, r#"{"action":"opened"}"#);
    assert!(!message.direct);
}

#[test]
fn only_configured_hook_can_speak() {
    let call = Signed {
        body: br#"{"sender":"admin","text":"ping"}"#,
        signature: "v1,ksjuA0oX3jupJhPxOXbPz/aQkWCmt9bZyZxrgo+ErFM=",
        ..sample()
    };
    let msg = parse(&call, FIXTURE, HOOK, NOW, 1)
        .unwrap()
        .message
        .unwrap();
    assert_eq!(msg.text, "ping");
    assert_eq!(msg.sender.unwrap().id, format!("webhook:{HOOK}"));
    for invalid in [
        "",
        "wh_short",
        "call_7Kx2pQ9mZbV4tL1r",
        "wh_7Kx2pQ9mZbV4tL1ra",
    ] {
        assert!(parse(&call, FIXTURE, invalid, NOW, 1).is_none());
    }
}

#[test]
fn signature_covers_exact_bytes_id_and_timestamp() {
    let calls = [
        Signed {
            id: "call_99999999999999999999",
            ..sample()
        },
        Signed {
            timestamp: "1800000001",
            ..sample()
        },
        Signed {
            body: br#"{"action": "opened"}"#,
            ..sample()
        },
        Signed {
            signature: "",
            ..sample()
        },
        Signed {
            signature: "v1,",
            ..sample()
        },
        Signed {
            signature: "v1,not-valid-encoding",
            ..sample()
        },
        Signed {
            signature: "v1,VO2giuplFI5OFU/aPqERuEU6FlxgqLmCQ3mfSqwAAAA=",
            ..sample()
        },
        Signed {
            signature: "v2,VO2giuplFI5OFU/aPqERuEU6FlxgqLmCQ3mfSqwg0s0=",
            ..sample()
        },
        Signed {
            body: b"{",
            signature: "v1,eCwldtzC44wQVjbqiHHQGby35SBnIgQPo5VBe7gezaU=",
            ..sample()
        },
    ];
    for call in calls {
        assert!(parse(&call, FIXTURE, HOOK, NOW, 1).is_none());
    }
    for wrong in ["", "whsec_", "whsec_A=", "whsec_!!!!", "whsec_c2VjcmV0"] {
        assert!(sample().verify(wrong, NOW).is_none());
    }
}

#[test]
fn accepts_a_rotating_v1_key_only_within_the_window() {
    let signatures = format!("v1,Bi/cEIeohyHAgbjxyesZNKgTD4NIdFOgN+zMa3lkUD8= v2,ignored {SIG}");
    let call = Signed {
        signature: &signatures,
        ..sample()
    };
    for now in [NOW - 300, NOW, NOW + 300] {
        assert!(call.verify(FIXTURE, now).is_some())
    }
    for now in [i64::MIN, NOW - 301, NOW + 301, i64::MAX] {
        assert!(call.verify(FIXTURE, now).is_none())
    }
}

#[test]
fn reject_oversize_even_with_valid_mac() {
    let mut body = vec![b' '; (1 << 20) + 1];
    body[..2].copy_from_slice(b"{}");
    let call = Signed {
        body: &body,
        signature: "v1,hCIOMHbuw+a0WVuhN5xp7RqvkWFfQFkKCF2e0K4YztA=",
        ..sample()
    };
    assert!(call.verify(FIXTURE, NOW).is_none());
    let sigs = format!("{}{SIG}", " ".repeat(9000));
    let call = Signed {
        signature: &sigs,
        ..sample()
    };
    assert!(call.verify(FIXTURE, NOW).is_none());
}

#[test]
fn noncanonical_padding_is_not_an_alternative_signature() {
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut altered = SIG.as_bytes().to_vec();
    let i = altered.len() - 2;
    let index = alphabet.iter().position(|&b| b == altered[i]).unwrap();
    altered[i] = alphabet[index + 1];
    let call = Signed {
        signature: std::str::from_utf8(&altered).unwrap(),
        ..sample()
    };
    assert!(call.verify(FIXTURE, NOW).is_none());
}
