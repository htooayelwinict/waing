#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Row 02 sharing with people: the owner's share list, the live team-sharing flag, revocation
//! and each person's own Home. Ported from Orca 3036a454 `src/shared/bots/bot-team-shares.ts`,
//! `src/main/runtime/rpc/methods/bots-team-shares.ts` (and its test),
//! `src/main/bots/team-share/bot-share-access.ts` and `team-sharing-switch.ts` (and its test).

#[path = "support/row02.rs"]
mod row02;

use waing_bots_host::open;
use waing_bots_host::sharing::*;
use waing_bots_host::turns::Audience::{self, Other, Owner, Teammate};
use row02::*;

fn alice() -> Audience {
    Teammate("acct-alice".into())
}
fn bob() -> Audience {
    Teammate("acct-bob".into())
}

macro_rules! denied {
    ($e:expr, $code:literal) => {
        assert_eq!($e.unwrap_err().code, $code)
    };
}

/// The owner shares with Alice and Bob, and the cloud resolves both invites to accounts.
fn shared() -> (tempfile::TempDir, waing_bots_host::Host, String) {
    let (d, h) = profile();
    let bot = create(&h, "Ivy");
    h.sharing(&Owner, true, true).unwrap();
    let added = h
        .share_add(
            &Owner,
            &bot,
            &["Alice@Example.com ", "bob@example.com"],
            100,
        )
        .unwrap();
    assert_eq!(added.len(), 2);
    assert_eq!(added[0].email, "alice@example.com");
    assert_eq!(added[0].kind, ShareKind::Invite);
    for (share, account) in added.iter().zip(["acct-alice", "acct-bob"]) {
        assert!(
            h.share_resolve(&bot, &share.share_id, &share.email, account, None)
                .unwrap()
        );
    }
    (d, h, bot)
}

#[test]
fn only_the_owner_shares_and_only_while_team_sharing_is_on() {
    // Orca bots-team-shares.test.ts 46 and 65.
    let (_d, h) = profile();
    let bot = create(&h, "Ivy");
    denied!(
        h.share_add(&Owner, &bot, &["x@example.com"], 1),
        "sharing_off"
    );
    h.sharing(&Owner, true, false).unwrap();
    denied!(
        h.share_add(&Owner, &bot, &["x@example.com"], 1),
        "sharing_off"
    );
    h.sharing(&Owner, false, true).unwrap();
    denied!(
        h.share_add(&Owner, &bot, &["x@example.com"], 1),
        "sharing_off"
    );
    h.sharing(&Owner, true, true).unwrap();
    let [share] = &h.share_add(&Owner, &bot, &["x@example.com"], 1).unwrap()[..] else {
        panic!()
    };
    for a in [alice(), Other] {
        denied!(h.share_add(&a, &bot, &["y@example.com"], 2), "denied");
        denied!(h.share_remove(&a, &bot, &share.share_id), "denied");
        denied!(h.share_renew(&a, &bot, &share.share_id, 2), "denied");
        denied!(h.shares(&a, &bot), "denied");
    }
    h.sharing(&Owner, true, false).unwrap();
    denied!(h.share_remove(&Owner, &bot, &share.share_id), "sharing_off");
    denied!(
        h.share_renew(&Owner, &bot, &share.share_id, 2),
        "sharing_off"
    );
    h.sharing(&Owner, true, true).unwrap();
    assert_eq!(h.shares(&Owner, &bot).unwrap().len(), 1);
    denied!(
        h.share_add(&Owner, "missing", &["y@example.com"], 2),
        "bot_missing"
    );
    denied!(
        h.share_add(&Owner, &bot, &["not an email"], 2),
        "invalid_email"
    );
}

#[test]
fn adding_the_same_people_again_keeps_one_share_each_up_to_the_limit() {
    let (_d, h, bot) = shared();
    assert!(
        h.share_add(&Owner, &bot, &["alice@example.com", "BOB@example.com"], 200)
            .unwrap()
            .is_empty()
    );
    assert_eq!(h.shares(&Owner, &bot).unwrap().len(), 2);
    let many: Vec<String> = (0..48).map(|i| format!("p{i}@example.com")).collect();
    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
    assert_eq!(h.share_add(&Owner, &bot, &refs, 300).unwrap().len(), 48);
    denied!(
        h.share_add(&Owner, &bot, &["one-more@example.com"], 301),
        "shares_full"
    );
    assert_eq!(h.shares(&Owner, &bot).unwrap().len(), 50);
}

#[test]
fn a_shared_person_uses_their_own_home_and_never_sees_anothers() {
    let (_d, h, bot) = shared();
    assert!(h.shared_with(&bot, "acct-alice").unwrap());
    assert!(!h.shared_with(&bot, "acct-carol").unwrap());
    let owner_home = h.open_home(&Owner, &bot, "owner-home", 300).unwrap();
    let alice_home = h.open_home(&alice(), &bot, "alice-home", 300).unwrap();
    let bob_home = h.open_home(&bob(), &bot, "bob-home", 300).unwrap();
    assert_eq!(
        (owner_home.as_str(), alice_home.as_str(), bob_home.as_str()),
        ("owner-home", "alice-home", "bob-home")
    );
    // Opening again finds the same Home, whatever new session is offered.
    assert_eq!(
        h.open_home(&alice(), &bot, "another", 300).unwrap(),
        "alice-home"
    );
    denied!(
        h.open_home(&Teammate("acct-carol".into()), &bot, "c", 300),
        "denied"
    );
    denied!(h.open_home(&Other, &bot, "o", 300), "denied");

    // A teammate's view holds their own Home only: no owner Home, no share list, no emails.
    let view = h.shared_view(&alice(), &bot).unwrap();
    assert_eq!(view.name, "Ivy");
    assert_eq!(view.home.as_deref(), Some("alice-home"));
    let text = format!("{view:?}");
    for leak in [
        "owner-home",
        "bob-home",
        "bob@example.com",
        "acct-bob",
        "alice@example.com",
    ] {
        assert!(!text.contains(leak), "{leak} leaked: {text}");
    }
    // The owner's private memory stays the owner's.
    h.edit_memory(&bot, &Owner, 0, "owner only", 160).unwrap();
    denied!(h.memory(&bot, &alice()), "denied");
    denied!(h.shared_view(&Owner, &bot), "denied");
}

#[test]
fn a_declined_share_gives_no_access_and_is_offered_again_only_under_a_new_id() {
    let (_d, h, bot) = shared();
    let alice_share = h.shares(&Owner, &bot).unwrap()[0].clone();
    h.share_answer(&bot, &alice_share.share_id, "acct-alice", false, 150)
        .unwrap();
    // The first answer stands.
    h.share_answer(&bot, &alice_share.share_id, "acct-alice", true, 151)
        .unwrap();
    assert!(!h.shared_with(&bot, "acct-alice").unwrap());
    denied!(h.open_home(&alice(), &bot, "a", 300), "denied");
    let renewed = h
        .share_renew(&Owner, &bot, &alice_share.share_id, 160)
        .unwrap();
    assert_ne!(renewed, alice_share.share_id);
    assert!(h.shared_with(&bot, "acct-alice").unwrap());
    // The declined id is never answered again.
    h.share_answer(&bot, &alice_share.share_id, "acct-alice", true, 161)
        .unwrap();
    let listed = h.shares(&Owner, &bot).unwrap();
    assert!(listed.iter().all(|s| s.share_id != alice_share.share_id));
}

#[test]
fn a_revoked_share_refuses_the_next_open_and_stays_revoked_after_restart() {
    let (d, h, bot) = shared();
    h.open_home(&alice(), &bot, "alice-home", 300).unwrap();
    let alice_share = h
        .shares(&Owner, &bot)
        .unwrap()
        .into_iter()
        .find(|s| s.account.as_deref() == Some("acct-alice"))
        .unwrap();
    let removed = h.share_remove(&Owner, &bot, &alice_share.share_id).unwrap();
    assert_eq!(removed.as_deref(), Some("acct-alice"));
    assert_eq!(
        h.share_remove(&Owner, &bot, &alice_share.share_id).unwrap(),
        None
    );
    assert!(!h.shared_with(&bot, "acct-alice").unwrap());
    denied!(h.open_home(&alice(), &bot, "alice-home", 300), "denied");
    denied!(h.shared_view(&alice(), &bot), "denied");
    // Bob's share is untouched.
    assert_eq!(
        h.open_home(&bob(), &bot, "bob-home", 300).unwrap(),
        "bob-home"
    );
    assert!(h.shared_with(&bot, "acct-bob").unwrap());
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(!h.shared_with(&bot, "acct-alice").unwrap());
    denied!(h.open_home(&alice(), &bot, "alice-home", 300), "denied");
    // Shared again, she starts afresh: the old Home is not handed back.
    let [again] = &h
        .share_add(&Owner, &bot, &["alice@example.com"], 400)
        .unwrap()[..]
    else {
        panic!()
    };
    assert_ne!(again.share_id, alice_share.share_id);
    // Her old session is nobody's to claim again: not the owner's, not her own.
    denied!(h.open_home(&Owner, &bot, "alice-home", 300), "home_taken");
    h.share_resolve(
        &bot,
        &again.share_id,
        &again.email,
        "acct-alice",
        Some("Alice"),
    )
    .unwrap();
    denied!(h.open_home(&alice(), &bot, "alice-home", 300), "home_taken");
    assert_eq!(h.open_home(&alice(), &bot, "fresh", 300).unwrap(), "fresh");
}

#[test]
fn team_sharing_off_denies_everyone_and_keeps_the_shares_for_when_it_is_back() {
    // Orca team-sharing-switch.test.ts 95 and 160.
    let (d, h, bot) = shared();
    h.open_home(&alice(), &bot, "alice-home", 300).unwrap();
    for (signed_in, enabled) in [(true, false), (false, true), (false, false)] {
        h.sharing(&Owner, signed_in, enabled).unwrap();
        assert!(!h.shared_with(&bot, "acct-alice").unwrap());
        denied!(h.open_home(&alice(), &bot, "alice-home", 300), "denied");
        assert!(h.shares(&Owner, &bot).unwrap().is_empty());
        // The owner keeps their own Home.
        assert_eq!(
            h.open_home(&Owner, &bot, "owner-home", 300).unwrap(),
            "owner-home"
        );
    }
    drop(h);
    let h = open(d.path()).unwrap();
    assert!(!h.shared_with(&bot, "acct-alice").unwrap());
    h.sharing(&Owner, true, true).unwrap();
    assert_eq!(h.shares(&Owner, &bot).unwrap().len(), 2);
    assert_eq!(
        h.open_home(&alice(), &bot, "other", 300).unwrap(),
        "alice-home"
    );
}

#[test]
fn an_invite_resolves_only_for_its_own_email_and_never_twice_for_one_account() {
    let (_d, h) = profile();
    let bot = create(&h, "Ivy");
    h.sharing(&Owner, true, true).unwrap();
    let added = h
        .share_add(&Owner, &bot, &["a@example.com", "a2@example.com"], 1)
        .unwrap();
    assert!(
        !h.share_resolve(
            &bot,
            &added[0].share_id,
            "other@example.com",
            "acct-a",
            None
        )
        .unwrap()
    );
    assert!(!h.shared_with(&bot, "acct-a").unwrap());
    assert!(
        h.share_resolve(&bot, &added[0].share_id, "a@example.com", "acct-a", None)
            .unwrap()
    );
    // The same account through a second invite keeps its first share; the invite goes.
    assert!(
        h.share_resolve(&bot, &added[1].share_id, "a2@example.com", "acct-a", None)
            .unwrap()
    );
    let listed = h.shares(&Owner, &bot).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].share_id, added[0].share_id);
}

#[test]
fn a_package_copy_grants_no_team_access() {
    let (_d, h) = profile();
    h.sharing(&Owner, true, true).unwrap();
    let package = waing_bots_host::imports::write_package(
        &waing_bots_host::imports::PackageMeta {
            package_id: "p",
            version_id: "1",
            name: "bot-ivy",
            display_name: "Ivy",
            description: "",
            created_at: "2026-11-08T00:00:00.000Z",
        },
        &[
            (
                waing_bots_host::imports::MANIFEST_PATH,
                br#"{"schemaVersion":1,"name":"Ivy","purpose":"","agentHint":"claude","skills":[],"tools":[],"connectors":[],"schedules":[],"eventSuggestions":[],"memory":[]}"#,
            ),
            ("SOUL.md", b"# Ivy\n"),
        ],
    )
    .unwrap();
    let digest = waing_bots_host::imports::preview(&package, &Default::default())
        .unwrap()
        .archive_sha256;
    let made = h
        .import_package(
            &Owner,
            "copy",
            &package,
            &Default::default(),
            &digest,
            &waing_bots_host::imports::Choice {
                agent: "claude",
                tool_ids: &[],
            },
        )
        .unwrap();
    assert!(h.shares(&Owner, &made.bot).unwrap().is_empty());
    assert!(!h.shared_with(&made.bot, "acct-alice").unwrap());
}

#[test]
fn a_session_already_someones_home_is_never_handed_to_another_person() {
    let (_d, h, bot) = shared();
    assert_eq!(
        h.open_home(&alice(), &bot, "alice-home", 250).unwrap(),
        "alice-home"
    );
    denied!(h.open_home(&Owner, &bot, "alice-home", 300), "home_taken");
    assert_eq!(
        h.open_home(&Owner, &bot, "owner-home", 300).unwrap(),
        "owner-home"
    );
    denied!(h.open_home(&bob(), &bot, "owner-home", 300), "home_taken");
    denied!(h.open_home(&bob(), &bot, "alice-home", 300), "home_taken");
    assert_eq!(
        h.open_home(&bob(), &bot, "bob-home", 300).unwrap(),
        "bob-home"
    );
    // Her own session is hers to open again.
    assert_eq!(
        h.open_home(&alice(), &bot, "alice-home", 300).unwrap(),
        "alice-home"
    );
    // The first open counts as accepting, at the time the caller gives.
    let alice_share = h
        .shares(&Owner, &bot)
        .unwrap()
        .into_iter()
        .find(|s| s.account.as_deref() == Some("acct-alice"))
        .unwrap();
    assert_eq!(alice_share.accepted_at, Some(250));
}

#[test]
fn a_share_gives_nothing_once_its_bot_is_deleted() {
    let (_d, h, bot) = shared();
    h.open_home(&alice(), &bot, "alice-home", 300).unwrap();
    delete(&h, &bot);
    assert!(!h.shared_with(&bot, "acct-alice").unwrap());
    denied!(h.open_home(&alice(), &bot, "alice-home", 300), "denied");
    denied!(h.shared_view(&alice(), &bot), "denied");
}
