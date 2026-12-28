#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Row 02 proposals: a bot proposed by another bot (or a template) is held until its owner
//! confirms it. Ported from Orca 3036a454 `src/main/bots/bot-offer-creation.ts`,
//! `src/main/bots/bot-remote-offer-journal.ts`, `src/main/bots/bot-remote-offer-creation.ts`
//! and `src/main/runtime/rpc/methods/bots-remote-offers.test.ts`.

#[path = "support/row02.rs"]
mod row02;

use waing_bots_host::open;
use waing_bots_host::proposals::*;
use waing_bots_host::turns::Audience::{Other, Owner, Teammate};
use row02::*;

fn proposal(expires: i64) -> Proposal<'static> {
    Proposal {
        name: "Release reader",
        purpose: "Reads release notes",
        agent: Some("codex"),
        mascot: Some("H1"),
        template: None,
        expires,
    }
}

macro_rules! denied {
    ($e:expr, $code:literal) => {
        assert_eq!($e.unwrap_err().code, $code)
    };
}

#[test]
fn a_proposal_creates_nothing_until_its_owner_confirms_it_once() {
    let (d, h) = profile();
    let proposer = create(&h, "Scout");
    let digest = h
        .propose(&proposer, "offer-1", &proposal(1_000), 10)
        .unwrap();
    // Proposing the same card again is the same proposal; another body under its id is not.
    assert_eq!(
        h.propose(&proposer, "offer-1", &proposal(1_000), 11)
            .unwrap(),
        digest
    );
    denied!(
        h.propose(
            &proposer,
            "offer-1",
            &Proposal {
                name: "Other",
                ..proposal(1_000)
            },
            12
        ),
        "offer_conflict"
    );
    denied!(
        h.propose("no-such-bot", "offer-2", &proposal(1_000), 10),
        "bot_missing"
    );
    let held = h.offer(&Owner, &proposer, "offer-1").unwrap();
    assert_eq!(held.state, "open");
    assert_eq!(held.digest, digest);
    assert_eq!(roster(&h).len(), 1);
    assert_eq!(homes(d.path()).len(), 1);

    // Only the owner answers, and only for the proposal they reviewed.
    for a in [Teammate("alice".into()), Other] {
        denied!(
            h.confirm_offer(&a, &proposer, "offer-1", &digest, None, 20),
            "denied"
        );
    }
    denied!(
        h.confirm_offer(&Owner, &proposer, "offer-1", &"0".repeat(64), None, 20),
        "proposal_changed"
    );
    assert_eq!(roster(&h).len(), 1);

    let made = h
        .confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 20)
        .unwrap();
    assert!(!made.existing);
    assert_eq!(made.name, "Release reader");
    let again = h
        .confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 21)
        .unwrap();
    assert_eq!(again.bot, made.bot);
    assert!(again.existing);
    drop(h);
    let h = open(d.path()).unwrap();
    let after = h
        .confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 22)
        .unwrap();
    assert_eq!(after.bot, made.bot);
    assert_eq!(roster(&h).len(), 2);
    assert_eq!(homes(d.path()).len(), 2);
    assert_eq!(
        h.offer(&Owner, &proposer, "offer-1").unwrap().state,
        "created"
    );
    // An answered card is never proposed afresh.
    denied!(
        h.propose(&proposer, "offer-1", &proposal(1_000), 30),
        "offer_answered"
    );
}

#[test]
fn a_cancelled_or_expired_proposal_leaves_nothing_and_cannot_be_confirmed() {
    let (d, h) = profile();
    let proposer = create(&h, "Scout");
    let cancelled = h.propose(&proposer, "c", &proposal(1_000), 10).unwrap();
    denied!(
        h.cancel_offer(&Teammate("alice".into()), &proposer, "c"),
        "denied"
    );
    h.cancel_offer(&Owner, &proposer, "c").unwrap();
    h.cancel_offer(&Owner, &proposer, "c").unwrap();
    denied!(
        h.confirm_offer(&Owner, &proposer, "c", &cancelled, None, 20),
        "offer_cancelled"
    );
    let expiring = h.propose(&proposer, "e", &proposal(100), 10).unwrap();
    denied!(
        h.confirm_offer(&Owner, &proposer, "e", &expiring, None, 100),
        "offer_expired"
    );
    assert_eq!(h.offer(&Owner, &proposer, "e").unwrap().state, "expired");
    // A held proposal survives a restart unanswered and still makes nothing.
    let held = h.propose(&proposer, "h", &proposal(1_000), 10).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.offer(&Owner, &proposer, "h").unwrap().state, "open");
    assert_eq!(h.offer(&Owner, &proposer, "c").unwrap().state, "cancelled");
    assert_eq!(roster(&h).len(), 1);
    assert_eq!(homes(d.path()).len(), 1);
    // A proposal that outlives its proposer is never confirmed.
    delete(&h, &proposer);
    denied!(
        h.confirm_offer(&Owner, &proposer, "h", &held, None, 20),
        "bot_missing"
    );
    assert!(roster(&h).is_empty());
}

#[test]
fn a_confirmed_template_proposal_applies_its_package_or_leaves_nothing() {
    let (d, h) = profile();
    let proposer = create(&h, "Scout");
    let template = Proposal {
        name: "Crafted",
        template: Some("ci-failures"),
        ..proposal(1_000)
    };
    let digest = h.propose(&proposer, "t", &template, 10).unwrap();
    // A template proposal is made only from its template's package.
    denied!(
        h.confirm_offer(&Owner, &proposer, "t", &digest, None, 20),
        "package_required"
    );
    // A package naming another bot is refused before anything is made.
    let bad = waing_bots_host::imports::write_package(
        &waing_bots_host::imports::PackageMeta {
            package_id: "tpl",
            version_id: "1",
            name: "bot-other",
            display_name: "Other",
            description: "",
            created_at: "2026-11-08T00:00:00.000Z",
        },
        &[
            (
                waing_bots_host::imports::MANIFEST_PATH,
                br#"{"schemaVersion":1,"name":"Other","purpose":"","agentHint":"claude","skills":[],"tools":[],"connectors":[],"schedules":[],"eventSuggestions":[],"memory":[]}"#,
            ),
            ("SOUL.md", b"# Other\n"),
        ],
    )
    .unwrap();
    denied!(
        h.confirm_offer(&Owner, &proposer, "t", &digest, Some(&bad), 20),
        "package_identity_mismatch"
    );
    assert_eq!(roster(&h).len(), 1);
    assert_eq!(h.offer(&Owner, &proposer, "t").unwrap().state, "open");
    let crafted = |package_id| {
        waing_bots_host::imports::write_package(
            &waing_bots_host::imports::PackageMeta {
                package_id,
                version_id: "1",
                name: "bot-crafted",
                display_name: "Crafted",
                description: "",
                created_at: "2026-11-08T00:00:00.000Z",
            },
            &[
                (
                    waing_bots_host::imports::MANIFEST_PATH,
                    br#"{"schemaVersion":1,"name":"Crafted","purpose":"","agentHint":"claude","skills":[],"tools":[],"connectors":[],"schedules":[],"eventSuggestions":[],"memory":[]}"#,
                ),
                ("SOUL.md", b"# Crafted\nAnother template.\n"),
            ],
        )
        .unwrap()
    };
    denied!(
        h.confirm_offer(&Owner, &proposer, "t", &digest, Some(&crafted("tpl")), 20),
        "package_identity_mismatch"
    );
    // A plain proposal takes no package at all: the owner reviewed no package.
    let plain = h.propose(&proposer, "p", &template_less(), 10).unwrap();
    denied!(
        h.confirm_offer(
            &Owner,
            &proposer,
            "p",
            &plain,
            Some(&crafted("ci-failures")),
            20
        ),
        "package_identity_mismatch"
    );
    assert_eq!(roster(&h).len(), 1);
    let good = waing_bots_host::imports::write_package(
        &waing_bots_host::imports::PackageMeta {
            package_id: "ci-failures",
            version_id: "1",
            name: "bot-crafted",
            display_name: "Crafted",
            description: "",
            created_at: "2026-11-08T00:00:00.000Z",
        },
        &[
            (
                waing_bots_host::imports::MANIFEST_PATH,
                br#"{"schemaVersion":1,"name":"Crafted","purpose":"","agentHint":"claude","skills":[],"tools":[],"connectors":[],"schedules":[{"id":"s1","name":"Daily","prompt":"p","rrule":"FREQ=DAILY;BYHOUR=9","results":"chat"}],"eventSuggestions":[],"memory":[]}"#,
            ),
            ("SOUL.md", b"# Crafted\nTemplate soul.\n"),
        ],
    )
    .unwrap();
    let made = h
        .confirm_offer(&Owner, &proposer, "t", &digest, Some(&good), 20)
        .unwrap();
    let home = d.path().join("bots/homes").join(&made.bot);
    assert_eq!(
        std::fs::read_to_string(home.join("SOUL.md")).unwrap(),
        "# Crafted\nTemplate soul.\n"
    );
    assert!(
        h.imported_schedules(&Owner, &made.bot)
            .unwrap()
            .iter()
            .all(|s| s.paused)
    );
}

fn template_less() -> Proposal<'static> {
    Proposal {
        name: "Crafted",
        ..proposal(1_000)
    }
}

fn remote() -> RemoteCreate<'static> {
    RemoteCreate {
        name: "Release reader",
        agent: "codex",
        purpose: "Reads release notes",
    }
}

#[test]
fn a_remote_proposal_survives_either_host_restarting_and_a_lost_create_reply() {
    // Orca bots-remote-offers.test.ts 174. The owner relays each answer between the hosts.
    let (sd, source) = profile();
    let (dd, destination) = profile();
    let proposer = create(&source, "Scout");
    let digest = source
        .propose(&proposer, "offer-1", &proposal(1_000), 10)
        .unwrap();
    let to = destination.installation_id().unwrap();
    assert_ne!(to, source.installation_id().unwrap());
    denied!(
        source.reserve_offer(
            &Teammate("alice".into()),
            &proposer,
            "offer-1",
            &to,
            &remote(),
            11
        ),
        "denied"
    );
    denied!(
        source.reserve_offer(
            &Owner,
            &proposer,
            "offer-1",
            &source.installation_id().unwrap(),
            &remote(),
            11
        ),
        "offer_same_host"
    );
    let reservation = source
        .reserve_offer(&Owner, &proposer, "offer-1", &to, &remote(), 11)
        .unwrap();
    let duplicate = source
        .reserve_offer(&Owner, &proposer, "offer-1", &to, &remote(), 12)
        .unwrap();
    assert_eq!(duplicate, reservation);
    drop(source);
    let source = open(sd.path()).unwrap();
    assert_eq!(
        source
            .offer_reservation(&Owner, &proposer, "offer-1")
            .unwrap(),
        Some(reservation.clone())
    );
    // Reserved for another computer: this one no longer creates it.
    denied!(
        source.confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 13),
        "offer_reserved"
    );

    // The details must be the reviewed ones, on the computer they were reserved for.
    denied!(
        destination.create_offered(
            &Owner,
            &reservation,
            &RemoteCreate {
                name: "Other",
                ..remote()
            }
        ),
        "proposal_changed"
    );
    denied!(
        source.create_offered(&Owner, &reservation, &remote()),
        "offer_other_host"
    );
    let receipt = destination
        .create_offered(&Owner, &reservation, &remote())
        .unwrap();
    // The first reply is lost; the owner presses Create again.
    let duplicate_click = destination
        .create_offered(&Owner, &reservation, &remote())
        .unwrap();
    assert_eq!(duplicate_click, receipt);
    let OfferResult::Created(created) = receipt.result.clone() else {
        panic!("{receipt:?}")
    };
    assert_eq!(
        roster(&destination),
        vec![(created.clone(), "Release reader".into())]
    );
    drop(destination);
    let destination = open(dd.path()).unwrap();
    assert_eq!(
        destination.lookup_offered(&Owner, &reservation).unwrap(),
        Some(receipt.clone())
    );
    assert_eq!(
        source.settle_offer(&Owner, &receipt).unwrap(),
        Some(receipt.clone())
    );
    assert_eq!(roster(&source).len(), 1);
    assert_eq!(
        source.offer(&Owner, &proposer, "offer-1").unwrap().state,
        "created"
    );
    // The bot was made on the other computer: confirming here never answers with it.
    denied!(
        source.confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 14),
        "offer_reserved"
    );

    delete(&destination, &created);
    let deleted = OfferReceipt {
        reservation: reservation.clone(),
        result: OfferResult::Deleted(created.clone()),
    };
    // A deleted bot is never made again from the same reservation.
    assert_eq!(
        destination
            .create_offered(&Owner, &reservation, &remote())
            .unwrap(),
        deleted
    );
    assert!(roster(&destination).is_empty());
    assert_eq!(
        source.settle_offer(&Owner, &deleted).unwrap(),
        Some(deleted.clone())
    );
    // A late "created" never reopens a settled deletion.
    assert_eq!(
        source.settle_offer(&Owner, &receipt).unwrap(),
        Some(deleted)
    );
}

#[test]
fn an_abandoned_remote_proposal_reopens_for_this_computer_once() {
    let (_sd, source) = profile();
    let (_dd, destination) = profile();
    let proposer = create(&source, "Scout");
    let digest = source
        .propose(&proposer, "offer-1", &proposal(1_000), 10)
        .unwrap();
    let to = destination.installation_id().unwrap();
    let reservation = source
        .reserve_offer(&Owner, &proposer, "offer-1", &to, &remote(), 11)
        .unwrap();
    let abandoned = destination.abandon_offered(&Owner, &reservation).unwrap();
    assert_eq!(abandoned.result, OfferResult::Abandoned);
    // A delayed create after the abandon makes nothing.
    assert_eq!(
        destination
            .create_offered(&Owner, &reservation, &remote())
            .unwrap(),
        abandoned
    );
    assert!(roster(&destination).is_empty());
    assert_eq!(source.settle_offer(&Owner, &abandoned).unwrap(), None);
    assert_eq!(source.settle_offer(&Owner, &abandoned).unwrap(), None);
    let local = source
        .confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 20)
        .unwrap();
    let again = source
        .confirm_offer(&Owner, &proposer, "offer-1", &digest, None, 21)
        .unwrap();
    assert_eq!(local.bot, again.bot);
    assert_eq!(roster(&source).len(), 2);
    // Once created here, the card cannot be reserved for another computer.
    denied!(
        source.reserve_offer(&Owner, &proposer, "offer-1", &to, &remote(), 30),
        "offer_answered"
    );
}

#[test]
fn proposals_are_bounded_in_number_and_lifetime() {
    let (_d, h) = profile();
    let proposer = create(&h, "Scout");
    const DAY: i64 = 24 * 60 * 60 * 1000;
    denied!(
        h.propose(&proposer, "far", &proposal(10 + 31 * DAY), 10),
        "invalid_request"
    );
    h.propose(&proposer, "near", &proposal(10 + 30 * DAY), 10)
        .unwrap();
    for n in 1..32 {
        h.propose(&proposer, &format!("o{n}"), &proposal(1_000), 10)
            .unwrap();
    }
    denied!(
        h.propose(&proposer, "o32", &proposal(1_000), 10),
        "offers_full"
    );
    // An answered card frees its place.
    h.cancel_offer(&Owner, &proposer, "o1").unwrap();
    h.propose(&proposer, "o32", &proposal(1_000), 10).unwrap();
    denied!(
        h.propose(&proposer, "o33", &proposal(1_000), 10),
        "offers_full"
    );
    // So does a card past its expiry, though nobody answered it.
    h.propose(&proposer, "later", &proposal(3_000), 2_000)
        .unwrap();
    // A caller's clock at the far end of the range is refused, not overflowed.
    denied!(
        h.propose(&proposer, "edge", &proposal(1_000), i64::MIN),
        "invalid_request"
    );
    assert_eq!(roster(&h).len(), 1);
}
