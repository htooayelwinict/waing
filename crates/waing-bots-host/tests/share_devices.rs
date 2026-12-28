#![cfg(any(target_os = "macos", target_os = "linux"))]
//! WP8c: the host peer for phone keys. Rows H1 to H9 are the state table in
//! docs/superpowers/known-issues.md, WP8c.
use waing_bots_host::{
    Host, open,
    pairing::Revoked,
    share_devices::{CAPABILITIES, Grant},
    turns::Audience::{Owner, Teammate},
};
use std::os::unix::fs::PermissionsExt;

fn host() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    (d, h)
}
/// The bot shared with the account, and the teammate's computer admitted: (share, parent).
fn shared(h: &Host) -> (String, String) {
    let share = h.grant_bot_share(&Owner, "b", "acct").unwrap();
    let parent = key(h.admit_share_computer("b", "acct", "C").unwrap());
    (share, parent)
}
fn key(grant: Grant) -> String {
    match grant {
        Grant::Key(key) => key,
        Grant::Refused => panic!("refused"),
    }
}
fn phones(h: &Host) -> Vec<(String, String)> {
    h.share_devices(&Owner)
        .unwrap()
        .into_iter()
        .filter_map(|d| d.parent.map(|parent| (parent, d.public)))
        .collect()
}

#[test]
fn declares_final_answers() {
    assert!(CAPABILITIES.contains(&"bot-share-phone-final-answers"));
}

/// H1, H2: one row per parent and public key; asking again returns the same key.
#[test]
fn provision_finds_or_adds_one_phone_row() {
    let (_d, h) = host();
    let (share, parent) = shared(&h);
    let first = key(h.provision_share_phone(&parent, &share, "P").unwrap());
    assert_eq!(
        h.provision_share_phone(&parent, &share, "P").unwrap(),
        Grant::Key(first.clone())
    );
    assert_ne!(first, parent);
    assert_eq!(phones(&h), [(parent.clone(), "P".to_string())]);
    let other = key(h.provision_share_phone(&parent, &share, "Q").unwrap());
    assert_ne!(other, first);
}

/// H3: each refusal is final and adds nothing.
#[test]
fn provision_refuses_what_can_never_be_granted() {
    let (_d, h) = host();
    let (share, parent) = shared(&h);
    let phone = key(h.provision_share_phone(&parent, &share, "P").unwrap());
    let refused = |parent: &str, share: &str, public: &str| {
        h.provision_share_phone(parent, share, public).unwrap() == Grant::Refused
    };
    assert!(refused("unknown", &share, "Q"), "unknown parent");
    assert!(refused(&phone, &share, "Q"), "a phone asking for a phone");
    assert!(refused(&parent, "another share", "Q"), "another share id");
    assert!(refused(&parent, &share, " "), "empty public key");
    assert_eq!(phones(&h), [(parent.clone(), "P".to_string())]);
}

/// H4, H5: an end is final, whether or not a key was bound, and survives a restart.
#[test]
fn end_by_public_key_is_final() {
    let (d, h) = host();
    let (share, parent) = shared(&h);
    key(h.provision_share_phone(&parent, &share, "P").unwrap());
    // The same phone key under another of the teammate's computers is not touched.
    let other = key(h.admit_share_computer("b", "acct", "C3").unwrap());
    key(h.provision_share_phone(&other, &share, "P").unwrap());
    assert_eq!(
        h.end_share_phone(&parent, &share, "P").unwrap(),
        Revoked::Ended
    );
    assert_eq!(phones(&h), [(other.clone(), "P".to_string())]);
    assert_eq!(
        h.end_share_phone(&other, &share, "P").unwrap(),
        Revoked::Ended
    );
    assert!(phones(&h).is_empty());
    assert_eq!(
        h.end_share_phone(&parent, &share, "Q").unwrap(),
        Revoked::NotKnown
    );
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(
        h.end_share_phone(&parent, &share, "P").unwrap(),
        Revoked::NotKnown
    );
    for public in ["P", "Q"] {
        let again = h.provision_share_phone(&parent, &share, public).unwrap();
        assert_eq!(again, Grant::Refused, "{public}");
    }
    assert!(phones(&h).is_empty());
    // Another of the teammate's computers may still pair the same phone.
    let second = key(h.admit_share_computer("b", "acct", "C2").unwrap());
    key(h.provision_share_phone(&second, &share, "P").unwrap());
}

/// H6: an end by device id ends only the caller's own phone, and is final too.
#[test]
fn revoke_by_device_id_ends_only_the_callers_phone() {
    let (_d, h) = host();
    let (share, parent) = shared(&h);
    let other = key(h.admit_share_computer("b", "acct", "C2").unwrap());
    let phone = key(h.provision_share_phone(&other, &share, "P").unwrap());
    assert_eq!(
        h.revoke_share_phone(&parent, &phone).unwrap(),
        Revoked::NotKnown
    );
    assert_eq!(phones(&h), [(other.clone(), "P".to_string())]);
    assert_eq!(
        h.revoke_share_phone(&other, &phone).unwrap(),
        Revoked::Ended
    );
    assert!(phones(&h).is_empty());
    assert_eq!(
        h.revoke_share_phone(&other, &phone).unwrap(),
        Revoked::NotKnown
    );
    assert_eq!(
        h.provision_share_phone(&other, &share, "P").unwrap(),
        Grant::Refused
    );
}

/// H7, H8, H9: removing the share ends every device of that bot and account, and its phones
/// stay refused; a new grant gets a new share id and a re-admitted computer a new device id.
#[test]
fn share_removal_ends_every_device_for_good() {
    let (_d, h) = host();
    let (share, parent) = shared(&h);
    assert_eq!(h.grant_bot_share(&Owner, "b", "acct").unwrap(), share);
    key(h.provision_share_phone(&parent, &share, "P").unwrap());
    let kept = h.grant_bot_share(&Owner, "b", "other").unwrap();
    let kept_parent = key(h.admit_share_computer("b", "other", "C").unwrap());
    key(h.provision_share_phone(&kept_parent, &kept, "P").unwrap());
    // A tombstone under the computer goes with it; its id still gets nothing again.
    assert_eq!(
        h.end_share_phone(&parent, &share, "Q").unwrap(),
        Revoked::NotKnown
    );
    assert_eq!(h.remove_bot_share(&Owner, "b", "acct").unwrap(), 2);
    assert_eq!(phones(&h), [(kept_parent.clone(), "P".to_string())]);
    assert_eq!(
        h.provision_share_phone(&parent, &share, "P").unwrap(),
        Grant::Refused
    );
    assert_eq!(
        h.admit_share_computer("b", "acct", "C").unwrap(),
        Grant::Refused
    );
    let again = h.grant_bot_share(&Owner, "b", "acct").unwrap();
    assert_ne!(again, share);
    let readmitted = key(h.admit_share_computer("b", "acct", "C").unwrap());
    assert_ne!(readmitted, parent);
    assert_eq!(
        h.provision_share_phone(&parent, &again, "P").unwrap(),
        Grant::Refused
    );
    key(h.provision_share_phone(&readmitted, &again, "P").unwrap());
    assert_eq!(h.remove_bot_share(&Owner, "b", "missing").unwrap(), 0);
}

/// An end is final only for the share it names. A share id that is no longer granted holds no
/// phone (H7 removed them all), so NotKnown is true; a share id that is granted to another bot
/// or account is a wrong caller, which is never a final answer.
#[test]
fn end_is_final_only_for_its_own_share() {
    let (_d, h) = host();
    // The same computer key, admitted for two bots, has a parent for each.
    let (first, first_parent) = shared(&h);
    let second = h.grant_bot_share(&Owner, "b2", "acct").unwrap();
    let second_parent = key(h.admit_share_computer("b2", "acct", "C").unwrap());
    let phone = key(h.provision_share_phone(&first_parent, &first, "K").unwrap());
    for wrong in [second_parent.as_str(), "", phone.as_str()] {
        let ended = h.end_share_phone(wrong, &first, "K");
        assert_eq!(
            ended.err().map(|e| e.code),
            Some("wrong_share"),
            "{wrong:?}"
        );
    }
    assert_eq!(
        h.provision_share_phone(&first_parent, &first, "K").unwrap(),
        Grant::Key(phone)
    );
    // The share is removed and granted again; the phone pairs again under the new share.
    h.remove_bot_share(&Owner, "b", "acct").unwrap();
    let again = h.grant_bot_share(&Owner, "b", "acct").unwrap();
    let parent = key(h.admit_share_computer("b", "acct", "C").unwrap());
    let phone = key(h.provision_share_phone(&parent, &again, "K").unwrap());
    // A late end for the removed share leaves the new share's phone alone.
    assert_eq!(
        h.end_share_phone(&parent, &first, "K").unwrap(),
        Revoked::NotKnown
    );
    assert_eq!(
        h.provision_share_phone(&parent, &again, "K").unwrap(),
        Grant::Key(phone)
    );
    assert_eq!(
        h.end_share_phone(&second_parent, &second, "K").unwrap(),
        Revoked::NotKnown
    );
}

#[test]
fn only_the_owner_grants_removes_and_lists_shares() {
    let (_d, h) = host();
    let p = Teammate("p".into());
    fn code<T>(r: waing_bots_host::Result<T>) -> Option<&'static str> {
        r.err().map(|e| e.code)
    }
    assert_eq!(code(h.grant_bot_share(&p, "b", "acct")), Some("denied"));
    assert_eq!(code(h.remove_bot_share(&p, "b", "acct")), Some("denied"));
    assert_eq!(code(h.share_devices(&p)), Some("denied"));
}
