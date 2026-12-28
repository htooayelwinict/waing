#![cfg(any(target_os = "macos", target_os = "linux"))]
//! Share, phone key and paired roster parity with Orca 3036a454. Synthetic peers only.
use waing_bots_host::{
    Host, open,
    pairing::*,
    turns::Audience::{Owner, Teammate},
};
use std::{marker::PhantomData, os::unix::fs::PermissionsExt};

fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    h.sharing(&Owner, true, true).unwrap();
    (d, h)
}
fn listed(id: &str) -> Share<'_> {
    Share {
        id,
        host_key: Some("host"),
        ready: false,
    }
}
fn kept() -> (tempfile::TempDir, Host) {
    let (d, h) = profile();
    h.apply_shares(&Owner, &[listed("s")]).unwrap();
    assert!(h.accept_share(&Owner, "s").unwrap());
    (d, h)
}
fn grant(h: &Host, phone: &str, key: &str) {
    assert_eq!(
        h.grant_phone(
            &Owner,
            "s",
            phone,
            &public(phone, key),
            Some("host"),
            &mut asks(|| Some((key.into(), ())))
        )
        .unwrap()
        .0,
        key
    );
}
/// The phone's device public key: one per key the host made, as the host binds them.
fn public(phone: &str, key: &str) -> String {
    format!("{phone}:{key}")
}
/// A host that must not be asked.
fn never() -> Option<(String, ())> {
    panic!("asked")
}
/// A host answering an end with the key bound to the public key: true ended it, false is a
/// failure. Deliberate difference from Orca 3036a454, which ends by device id: an end is by
/// the phone's public key under the final-answer contract (known-issues.md, WP8b).
fn by_key(mut ended: impl FnMut(&str) -> bool) -> impl FnMut(&str) -> Revoked {
    move |public| match public.split_once(':') {
        Some((_, k)) if ended(k) => Revoked::Ended,
        Some(_) => Revoked::Failed,
        None => panic!("not a public key {public}"),
    }
}
/// A host keeping the final-answer contract, made of two callbacks. None is a failure.
struct Link<O, P, E>(P, E, PhantomData<fn() -> O>);
impl<O, P: FnMut() -> Option<(String, O)>, E: FnMut(&str) -> Revoked> PhoneHost for Link<O, P, E> {
    type Offer = O;
    fn final_answers(&self) -> bool {
        true
    }
    fn provision(&mut self, share: &str, _: &str) -> Answer<O> {
        assert_eq!(share, "s");
        match (self.0)() {
            Some((key, offer)) => Answer::Key(key, offer),
            None => Answer::Failed,
        }
    }
    fn end(&mut self, share: &str, public: &str) -> Revoked {
        assert_eq!(share, "s");
        (self.1)(public)
    }
}
fn asks<O, P: FnMut() -> Option<(String, O)>>(provision: P) -> Link<O, P, fn(&str) -> Revoked> {
    Link(
        provision,
        |public| panic!("asked to end {public}"),
        PhantomData,
    )
}
type NoKeys = fn() -> Option<(String, ())>;
fn ends<E: FnMut(&str) -> Revoked>(end: E) -> Link<(), NoKeys, E> {
    Link(|| panic!("asked for a key"), end, PhantomData)
}
fn code<T>(r: waing_bots_host::Result<T>) -> Option<&'static str> {
    r.err().map(|e| e.code)
}
fn key(phone: &str, key: &str, removed: bool) -> (String, String, bool) {
    (phone.into(), key.into(), removed)
}

#[test]
fn offered_share_waits_for_its_answer() {
    let (_d, h) = profile();
    assert!(!h.accept_share(&Owner, "s").unwrap());
    h.apply_shares(&Owner, &[listed("s")]).unwrap();
    assert_eq!(h.share_state("s").unwrap(), ShareState::Offered);
    assert_eq!(
        code(h.grant_phone(
            &Owner,
            "s",
            "phone",
            "phone:k",
            Some("host"),
            &mut asks(never)
        )),
        Some("unknown_share")
    );
    assert!(h.accept_share(&Owner, "s").unwrap());
    assert_eq!(h.share_state("s").unwrap(), ShareState::Kept);
    // Accepted on another of the account's devices.
    let ready = Share {
        ready: true,
        ..listed("other")
    };
    h.apply_shares(&Owner, &[listed("s"), ready]).unwrap();
    assert_eq!(h.share_state("other").unwrap(), ShareState::Kept);
}
#[test]
fn declined_share_is_never_offered_again() {
    let (d, h) = profile();
    h.apply_shares(&Owner, &[listed("s")]).unwrap();
    assert!(h.decline_share(&Owner, "s").unwrap());
    assert!(!h.decline_share(&Owner, "s").unwrap());
    drop(h);
    let h = open(d.path()).unwrap();
    for ready in [false, true] {
        h.apply_shares(&Owner, &[]).unwrap();
        let again = Share {
            ready,
            ..listed("s")
        };
        h.apply_shares(&Owner, &[again]).unwrap();
        assert_eq!(h.share_state("s").unwrap(), ShareState::Declined);
        assert!(!h.accept_share(&Owner, "s").unwrap());
    }
}
#[test]
fn kept_share_cannot_be_declined() {
    let (_d, h) = kept();
    assert!(!h.decline_share(&Owner, "s").unwrap());
    assert_eq!(h.share_state("s").unwrap(), ShareState::Kept);
}
#[test]
fn share_revoked_while_offline_ends_after_restart() {
    let (d, h) = kept();
    grant(&h, "phone", "k1");
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.apply_shares(&Owner, &[]).unwrap(), ["s"]);
    assert_eq!(h.share_state("s").unwrap(), ShareState::Ended);
    assert_eq!(h.apply_shares(&Owner, &[]).unwrap(), Vec::<String>::new());
    // Nobody may use the key now, and its host is still to end it.
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", true)]);
    assert_eq!(
        code(h.grant_phone(
            &Owner,
            "s",
            "phone",
            "phone:k",
            Some("host"),
            &mut asks(never)
        )),
        Some("unknown_share")
    );
    // Shared again, it is a new offer with nothing carried over.
    h.apply_shares(
        &Owner,
        &[Share {
            host_key: Some("new"),
            ..listed("s")
        }],
    )
    .unwrap();
    assert_eq!(h.share_state("s").unwrap(), ShareState::Offered);
}
#[test]
fn pinned_host_key_refuses_another_machine() {
    let (_d, h) = kept();
    let swapped = Share {
        host_key: Some("intruder"),
        ..listed("s")
    };
    h.apply_shares(&Owner, &[swapped]).unwrap();
    assert_eq!(
        code(h.grant_phone(
            &Owner,
            "s",
            "phone",
            "phone:k",
            Some("intruder"),
            &mut asks(never)
        )),
        Some("wrong_host")
    );
    grant(&h, "phone", "k1");
    h.forget_phone(&Owner, "phone").unwrap();
    let left = h.end_removed(
        "s",
        Some("intruder"),
        &mut ends(by_key(|_| panic!("asked"))),
    );
    assert_eq!(left.unwrap(), 1);
}
#[test]
fn phone_key_needs_a_reachable_host_and_sharing() {
    let (_d, h) = kept();
    let ask =
        |h: &Host, host| h.grant_phone(&Owner, "s", "phone", "phone:k", host, &mut asks(never));
    assert_eq!(code(ask(&h, None)), Some("host_offline"));
    h.sharing(&Owner, true, false).unwrap();
    assert_eq!(code(ask(&h, Some("host"))), Some("denied"));
    assert!(h.phone_keys("s").unwrap().is_empty());
}
#[test]
fn refused_key_request_keeps_the_earlier_key() {
    let (_d, h) = kept();
    grant(&h, "phone", "k1");
    assert_eq!(
        code(h.grant_phone(
            &Owner,
            "s",
            "phone",
            "phone:k9",
            Some("host"),
            &mut asks(|| None::<(String, ())>)
        )),
        Some("phone_refused")
    );
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", false)]);
}
#[test]
fn new_key_retires_the_phones_earlier_one() {
    let (_d, h) = kept();
    grant(&h, "phone", "k1");
    grant(&h, "other", "k2");
    grant(&h, "phone", "k3");
    let mut ended = vec![];
    let left = h
        .end_removed(
            "s",
            Some("host"),
            &mut ends(by_key(|k| {
                ended.push(k.to_owned());
                true
            })),
        )
        .unwrap();
    assert_eq!((left, ended), (0, vec!["k1".into()]));
    assert_eq!(
        h.phone_keys("s").unwrap(),
        [key("other", "k2", false), key("phone", "k3", false)]
    );
}
#[test]
fn unpaired_phone_keeps_being_revoked_until_the_host_confirms() {
    let (d, h) = kept();
    grant(&h, "phone", "k1");
    h.forget_phone(&Owner, "phone").unwrap();
    assert_eq!(
        h.end_removed("s", None, &mut ends(by_key(|_| panic!("offline"))))
            .unwrap(),
        1
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", true)]);
    assert_eq!(
        h.end_removed("s", Some("host"), &mut ends(by_key(|_| false)))
            .unwrap(),
        1
    );
    assert_eq!(
        h.end_removed("s", Some("host"), &mut ends(by_key(|_| true)))
            .unwrap(),
        0
    );
    assert!(h.phone_keys("s").unwrap().is_empty());
}
#[test]
fn phone_unpaired_while_its_key_was_asked_for_gets_none() {
    let (_d, h) = kept();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "phone:k1",
        Some("host"),
        &mut asks(|| {
            h.forget_phone(&Owner, "phone").unwrap();
            Some(("k1".to_string(), ()))
        }),
    );
    assert_eq!(code(got), Some("phone_removed"));
    // The host did make the key, so it still has to end it.
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", true)]);
}
#[test]
fn share_revoked_while_a_key_was_asked_for_gives_none() {
    let (_d, h) = kept();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "phone:k1",
        Some("host"),
        &mut asks(|| {
            h.apply_shares(&Owner, &[]).unwrap();
            Some(("k1".to_string(), ()))
        }),
    );
    assert_eq!(code(got), Some("unknown_share"));
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", true)]);
}
#[test]
fn only_the_owner_changes_shares_and_phones() {
    let (_d, h) = kept();
    let p = Teammate("p".into());
    assert_eq!(code(h.apply_shares(&p, &[])), Some("denied"));
    assert_eq!(code(h.accept_share(&p, "s")), Some("denied"));
    assert_eq!(code(h.decline_share(&p, "s")), Some("denied"));
    assert_eq!(code(h.forget_phone(&p, "phone")), Some("denied"));
    assert_eq!(
        code(h.grant_phone(&p, "s", "phone", "phone:k", Some("host"), &mut asks(never))),
        Some("denied")
    );
    assert_eq!(h.share_state("s").unwrap(), ShareState::Kept);
}
#[test]
fn removed_key_is_never_handed_out_again() {
    let (d, h) = kept();
    let ask = |h: &Host, phone: &str| {
        code(h.grant_phone(
            &Owner,
            "s",
            phone,
            &public(phone, "k1"),
            Some("host"),
            &mut asks(|| Some(("k1".to_string(), ()))),
        ))
    };
    grant(&h, "phone", "k1");
    h.forget_phone(&Owner, "phone").unwrap();
    // The host would answer with the phone's old device; a forgotten phone is refused before
    // it is asked (T1), and another phone handed that device is refused (T5).
    assert_eq!(ask(&h, "phone"), Some("phone_removed"));
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", true)]);
    assert_eq!(
        h.end_removed("s", Some("host"), &mut ends(by_key(|_| true)))
            .unwrap(),
        0
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(ask(&h, "phone"), Some("phone_removed"));
    assert_eq!(ask(&h, "other"), Some("phone_refused"));
    assert!(h.phone_keys("s").unwrap().is_empty());
    // Deliberate difference from Orca 3036a454 and WP8: a forgotten phone id gets no new key
    // (T1). The phone pairs again under a new local id, as Orca's phones do.
    assert_eq!(
        code(h.grant_phone(
            &Owner,
            "s",
            "phone",
            "phone:k2",
            Some("host"),
            &mut asks(never)
        )),
        Some("phone_removed")
    );
    grant(&h, "phone2", "k2");
}
/// Deliberate difference from Orca 3036a454 and WP8: the phone is unpaired while its repeat
/// request is out, not before it. A request for a public key already ending is refused here
/// before the host is asked (T1), so it cannot reach the host at all.
#[test]
fn key_ended_while_it_was_asked_for_is_not_handed_out() {
    let (_d, h) = kept();
    grant(&h, "phone", "k1");
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "phone:k1",
        Some("host"),
        &mut asks(|| {
            h.forget_phone(&Owner, "phone").unwrap();
            assert_eq!(
                h.end_removed("s", Some("host"), &mut ends(by_key(|_| true)))
                    .unwrap(),
                0
            );
            assert!(h.phone_keys("s").unwrap().is_empty());
            Some(("k1".to_string(), ()))
        }),
    );
    assert_eq!(code(got), Some("phone_removed"));
    assert!(h.phone_keys("s").unwrap().is_empty());
    // The phone pairs again under a new local id: a forgotten one gets no new key (T1).
    grant(&h, "phone2", "k2");
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone2", "k2", false)]);
}
#[test]
fn key_stays_with_its_own_phone() {
    let (_d, h) = kept();
    grant(&h, "phone", "k1");
    assert_eq!(
        code(h.grant_phone(
            &Owner,
            "s",
            "other",
            "other:k1",
            Some("host"),
            &mut asks(|| { Some(("k1".to_string(), ())) })
        )),
        Some("phone_refused")
    );
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", false)]);
}
#[test]
fn sharing_turned_off_while_a_key_was_asked_for_gives_none() {
    let (_d, h) = kept();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "phone:k1",
        Some("host"),
        &mut asks(|| {
            h.sharing(&Owner, true, false).unwrap();
            Some(("k1".to_string(), ()))
        }),
    );
    assert_eq!(code(got), Some("denied"));
    // The host did make the key, so it still has to end it.
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone", "k1", true)]);
}
#[test]
fn share_listed_before_its_host_key_pins_the_first_one() {
    let (_d, h) = profile();
    for host_key in [None, Some(" "), Some("host"), Some("intruder")] {
        let share = Share {
            host_key,
            ..listed("s")
        };
        h.apply_shares(&Owner, &[share]).unwrap();
    }
    h.accept_share(&Owner, "s").unwrap();
    grant(&h, "phone", "k1");
}
#[test]
fn unreachable_server_keeps_its_last_roster_across_restart() {
    let (d, h) = profile();
    let bots = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
    let read = |server, bots| Roster {
        server,
        pairing: "one",
        bots,
    };
    h.remember_rosters(
        &[
            read("a", bots(&["Ann"])),
            read("b", bots(&[])),
            read("c", None),
        ],
        true,
    )
    .unwrap();
    h.remember_rosters(&[read("a", None)], false).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.known_roster("a", "one").unwrap(), bots(&["Ann"]));
    assert_eq!(h.known_roster("b", "one").unwrap(), bots(&[]));
    assert_eq!(h.known_roster("c", "one").unwrap(), None);
    // Paired again with another server, it starts with nothing.
    assert_eq!(h.known_roster("a", "two").unwrap(), None);
    // An empty full listing may be a failed one. A listing without b unpaired it.
    h.remember_rosters(&[], true).unwrap();
    assert!(h.known_roster("b", "one").unwrap().is_some());
    h.remember_rosters(&[read("a", None)], true).unwrap();
    assert!(h.known_roster("a", "one").unwrap().is_some());
    assert_eq!(h.known_roster("b", "one").unwrap(), None);
}
#[test]
fn signing_out_keeps_the_revocations_still_owed() {
    let (d, h) = kept();
    grant(&h, "lost", "k1");
    h.forget_phone(&Owner, "lost").unwrap();
    // Signed out, the account's list reads empty. Later the share returns.
    h.apply_shares(&Owner, &[]).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    let back = Share {
        ready: true,
        ..listed("s")
    };
    h.apply_shares(&Owner, &[back]).unwrap();
    let mut ended = vec![];
    let left = h.end_removed(
        "s",
        Some("host"),
        &mut ends(by_key(|k| {
            ended.push(k.to_owned());
            true
        })),
    );
    assert_eq!((left.unwrap(), ended), (0, vec!["k1".into()]));
}
fn move_share_to(h: &Host, host: &str) {
    h.apply_shares(&Owner, &[]).unwrap();
    let moved = Share {
        host_key: Some(host),
        ready: true,
        ..listed("s")
    };
    h.apply_shares(&Owner, &[moved]).unwrap();
}
#[test]
fn revocation_goes_only_to_the_host_that_made_the_key() {
    let (_d, h) = kept();
    grant(&h, "phone", "k1");
    h.forget_phone(&Owner, "phone").unwrap();
    let mut asked = vec![];
    // The share moves to another machine while the first one is being asked.
    h.end_removed(
        "s",
        Some("host"),
        &mut ends(by_key(|k| {
            asked.push(k.to_owned());
            move_share_to(&h, "new");
            // Deliberate change from WP8: another phone, since a forgotten id gets no key (T1).
            h.grant_phone(
                &Owner,
                "s",
                "phone2",
                "phone2:k2",
                Some("new"),
                &mut asks(|| Some(("k2".to_string(), ()))),
            )
            .unwrap();
            h.forget_phone(&Owner, "phone2").unwrap();
            true
        })),
    )
    .unwrap();
    assert_eq!(h.phone_keys("s").unwrap(), [key("phone2", "k2", true)]);
    let left = h.end_removed(
        "s",
        Some("host"),
        &mut ends(by_key(|_| panic!("wrong machine"))),
    );
    assert_eq!((left.unwrap(), asked), (1, vec!["k1".into()]));
    assert_eq!(
        h.end_removed("s", Some("new"), &mut ends(by_key(|k| k == "k2")))
            .unwrap(),
        0
    );
}
#[test]
fn late_key_from_a_replaced_host_is_ended_there() {
    let (_d, h) = kept();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "phone:k1",
        Some("host"),
        &mut asks(|| {
            move_share_to(&h, "new");
            Some(("k1".to_string(), ()))
        }),
    );
    assert_eq!(code(got), Some("unknown_share"));
    let left = h.end_removed(
        "s",
        Some("new"),
        &mut ends(by_key(|_| panic!("wrong machine"))),
    );
    assert_eq!(left.unwrap(), 1);
    assert_eq!(
        h.end_removed("s", Some("host"), &mut ends(by_key(|k| k == "k1")))
            .unwrap(),
        0
    );
}
