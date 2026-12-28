#![cfg(any(target_os = "macos", target_os = "linux"))]
//! WP8 and WP8b: a phone's key to a shared agent never outlives its unpairing, and a crash at
//! any durable step leaves a safe, recoverable state. The rows T1 to T9 are the state machine
//! in docs/superpowers/known-issues.md, WP8b. The agent's host is a synthetic machine kept in
//! a file, so it survives the death of the process that asked it.
use waing_bots_host::{Host, open, pairing::*, turns::Audience::Owner};
use serde_json::{Value, json};
use std::{
    marker::PhantomData,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};

/// The reference host for the final-answer contract (R20-H1). Like Orca's, it binds one key
/// to each share (Orca's bot) and phone public key, so asking again with them returns the
/// same key. Unlike Orca 3036a454, it keeps a tombstone for every share and public key whose
/// key it ended, for any reason, and refuses them for good. Its own helpers name a binding
/// by public key on share "s"; the `_in` forms take the share.
#[derive(Clone)]
struct Machine(PathBuf);
impl Machine {
    fn at(dir: &Path) -> Self {
        Machine(dir.join("machine.json"))
    }
    fn load(&self) -> Value {
        std::fs::read(&self.0)
            .map(|b| serde_json::from_slice(&b).unwrap())
            .unwrap_or_else(
                |_| json!({"keys": [], "tombs": [], "made": 0, "ended": 0, "asked": {}}),
            )
    }
    fn save(&self, v: &Value) {
        let tmp = self.0.with_extension("tmp");
        std::fs::write(&tmp, v.to_string()).unwrap();
        std::fs::rename(tmp, &self.0).unwrap();
    }
    fn provision(&self, public: &str) -> Option<String> {
        self.provision_in("s", public)
    }
    /// The key bound to this share and public key, made if there is none. None once they are
    /// tombstoned.
    fn provision_in(&self, share: &str, public: &str) -> Option<String> {
        let public: &str = &format!("{share}:{public}");
        let mut v = self.load();
        if v["tombs"].as_array().unwrap().contains(&json!(public)) {
            return None;
        }
        let keys = v["keys"].as_array_mut().unwrap();
        if let Some(k) = keys.iter().find(|k| k["public"] == public) {
            return Some(k["id"].as_str().unwrap().into());
        }
        let id = format!("d{}", keys.len() + 1);
        keys.push(json!({"id": id, "public": public, "live": true}));
        v["made"] = json!(v["made"].as_u64().unwrap() + 1);
        self.save(&v);
        Some(id)
    }
    /// A grant as a phone would get it: the key and its sealed offer.
    fn grant(&self, public: &str) -> Option<(String, String)> {
        self.grant_in("s", public)
    }
    fn grant_in(&self, share: &str, public: &str) -> Option<(String, String)> {
        self.provision_in(share, public)
            .map(|key| (key.clone(), format!("sealed:{key}")))
    }
    fn end_public(&self, public: &str) -> Revoked {
        self.end_in("s", public)
    }
    /// End by share and public key: tombstoned whether or not a key was bound.
    fn end_in(&self, share: &str, public: &str) -> Revoked {
        let public: &str = &format!("{share}:{public}");
        let mut v = self.load();
        let n = v["asked"][public].as_u64().unwrap_or(0);
        v["asked"][public] = json!(n + 1);
        let ended = Self::kill(&mut v, "public", public);
        self.save(&v);
        if ended {
            Revoked::Ended
        } else {
            Revoked::NotKnown
        }
    }
    /// The host's owner removes a device, out of band. It is tombstoned too.
    fn remove_device(&self, key: &str) {
        let mut v = self.load();
        assert!(Self::kill(&mut v, "id", key));
        self.save(&v);
    }
    fn kill(v: &mut Value, field: &str, value: &str) -> bool {
        let mut ended = None;
        for k in v["keys"].as_array_mut().unwrap() {
            if k[field] == value && k["live"] == true {
                k["live"] = json!(false);
                ended = Some(k["public"].clone());
                // An ended device no longer binds its public key: the tombstone answers.
                k["public"] = json!(null);
            }
        }
        if field == "public" || ended.is_some() {
            let public = ended.clone().unwrap_or(json!(value));
            v["tombs"].as_array_mut().unwrap().push(public);
        }
        if ended.is_some() {
            v["ended"] = json!(v["ended"].as_u64().unwrap() + 1);
        }
        ended.is_some()
    }
    fn usable(&self) -> Vec<String> {
        self.load()["keys"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|k| k["live"] == true)
            .map(|k| k["id"].as_str().unwrap().into())
            .collect()
    }
    fn asked(&self, public: &str) -> u64 {
        self.load()["asked"][format!("s:{public}")]
            .as_u64()
            .unwrap_or(0)
    }
    fn count(&self, what: &str) -> u64 {
        self.load()[what].as_u64().unwrap()
    }
}
impl PhoneHost for Machine {
    type Offer = String;
    fn final_answers(&self) -> bool {
        true
    }
    fn provision(&mut self, share: &str, public: &str) -> Answer<String> {
        match self.grant_in(share, public) {
            Some((key, offer)) => Answer::Key(key, offer),
            None => Answer::Refused,
        }
    }
    fn end(&mut self, share: &str, public: &str) -> Revoked {
        self.end_in(share, public)
    }
}

/// A host made of two callbacks on share "s", so a test can act while a request or an end is
/// out. A provision callback's None is a failure.
struct Link<O, P, E> {
    provision: P,
    end: E,
    finals: bool,
    offer: PhantomData<fn() -> O>,
}
impl<O, P, E> PhoneHost for Link<O, P, E>
where
    P: FnMut(&str) -> Option<(String, O)>,
    E: FnMut(&str) -> Revoked,
{
    type Offer = O;
    fn final_answers(&self) -> bool {
        self.finals
    }
    fn provision(&mut self, share: &str, public: &str) -> Answer<O> {
        assert_eq!(share, "s");
        match (self.provision)(public) {
            Some((key, offer)) => Answer::Key(key, offer),
            None => Answer::Failed,
        }
    }
    fn end(&mut self, share: &str, public: &str) -> Revoked {
        assert_eq!(share, "s");
        (self.end)(public)
    }
}
/// A host keeping the contract, asked for a key.
fn asking<O, P: FnMut(&str) -> Option<(String, O)>>(
    provision: P,
) -> Link<O, P, fn(&str) -> Revoked> {
    Link {
        provision,
        end: |public| panic!("asked to end {public}"),
        finals: true,
        offer: PhantomData,
    }
}
/// A host keeping the contract, asked to end a key.
type NoKeys = fn(&str) -> Option<(String, ())>;
fn ending<E: FnMut(&str) -> Revoked>(end: E) -> Link<(), NoKeys, E> {
    Link {
        provision: |public| panic!("asked for a key for {public}"),
        end,
        finals: true,
        offer: PhantomData,
    }
}

fn profile(d: &Path) -> Host {
    std::fs::set_permissions(d, std::fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d).unwrap();
    h.sharing(&Owner, true, true).unwrap();
    h.apply_shares(
        &Owner,
        &[Share {
            id: "s",
            host_key: Some("host"),
            ready: true,
        }],
    )
    .unwrap();
    h
}
fn code<T>(r: waing_bots_host::Result<T>) -> Option<&'static str> {
    r.err().map(|e| e.code)
}
fn ask(h: &Host, host: &Machine, phone: &str, public: &str) -> waing_bots_host::Result<String> {
    h.grant_phone(&Owner, "s", phone, public, Some("host"), &mut host.clone())
        .map(|(key, offer)| {
            assert_eq!(offer, format!("sealed:{key}"));
            key
        })
}
/// A request the host handles but whose answer never arrives here.
fn lost(h: &Host, host: &Machine, phone: &str, public: &str) -> Option<&'static str> {
    code(h.grant_phone(
        &Owner,
        "s",
        phone,
        public,
        Some("host"),
        &mut asking(|p: &str| {
            host.provision(p);
            None::<(String, ())>
        }),
    ))
}
fn end(h: &Host, host: &Machine) -> usize {
    h.end_removed("s", Some("host"), &mut host.clone()).unwrap()
}
fn keys(h: &Host) -> Vec<(String, String, bool)> {
    h.phone_keys("s").unwrap()
}
fn key(phone: &str, key: &str, removed: bool) -> (String, String, bool) {
    (phone.into(), key.into(), removed)
}
fn owed_here() -> Vec<(String, String)> {
    vec![("s".into(), "host".into())]
}

// The capability and T1.

/// A host that does not give final answers, such as Orca 3036a454, is refused before
/// anything is saved or asked. There is no fallback.
#[test]
fn host_without_final_answers_is_refused_before_anything() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    let mut orca = Link {
        provision: |_: &str| -> Option<(String, ())> { panic!("asked for a key") },
        end: |_: &str| -> Revoked { panic!("asked to end") },
        finals: false,
        offer: PhantomData,
    };
    let got = h.grant_phone(&Owner, "s", "phone", "P", Some("host"), &mut orca);
    assert_eq!(code(got), Some("host_unsupported"));
    assert!(keys(&h).is_empty());
    assert!(h.owed().unwrap().is_empty());
    // A key made through a host that gives final answers stays owed until one ends it.
    ask(&h, &host, "phone", "P").unwrap();
    h.forget_phone(&Owner, "phone").unwrap();
    let left = h.end_removed("s", Some("host"), &mut orca);
    assert_eq!(code(left), Some("host_unsupported"));
    assert_eq!(h.owed().unwrap(), owed_here());
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
}

/// T1: each refusal comes before the host is asked and saves nothing.
#[test]
fn t1_refusals_save_nothing_and_ask_nothing() {
    let d = tempfile::tempdir().unwrap();
    let h = profile(d.path());
    let try_ask = |public: &str, host: Option<&str>| {
        code(h.grant_phone(
            &Owner,
            "s",
            "phone",
            public,
            host,
            &mut asking(|_: &str| -> Option<(String, ())> { panic!("asked") }),
        ))
    };
    assert_eq!(try_ask(" ", Some("host")), Some("invalid_argument"));
    assert_eq!(try_ask("P", None), Some("host_offline"));
    assert_eq!(try_ask("P", Some("other")), Some("wrong_host"));
    h.sharing(&Owner, true, false).unwrap();
    assert_eq!(try_ask("P", Some("host")), Some("denied"));
    h.sharing(&Owner, true, true).unwrap();
    assert!(keys(&h).is_empty());
    assert!(h.owed().unwrap().is_empty());
}

// The WP8 round 2 findings, each failing on 431d2cf3.

/// W8-A. The host ended the phone's key out of band; a repeat request is handled but its
/// answer is lost. No key escapes: the tombstone refused the repeat.
#[test]
fn w8a_dead_recorded_key_does_not_cover_a_lost_request() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(ask(&h, &host, "phone", "P").unwrap(), "d1");
    host.remove_device("d1");
    assert_eq!(lost(&h, &host, "phone", "P"), Some("phone_refused"));
    h.forget_phone(&Owner, "phone").unwrap();
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
    assert_eq!(host.count("made"), 1);
}

/// W8-3. A request is out when the phone is unpaired and its public key ended. Whether the
/// host handled the request before the end or handles it after, its key does not escape.
#[test]
fn w83_request_retired_while_out_is_not_settled_by_an_earlier_answer() {
    use std::sync::mpsc::channel;
    for handled_first in [false, true] {
        let d = tempfile::tempdir().unwrap();
        let (h, host) = (profile(d.path()), Machine::at(d.path()));
        let (out, wait_out) = channel();
        let (go, wait_go) = channel::<()>();
        let (h, root) = (&h, d.path());
        std::thread::scope(|scope| {
            let request = scope.spawn(move || {
                let mut link = asking(|p: &str| {
                    let machine = Machine::at(root);
                    let early = if handled_first {
                        machine.grant(p)
                    } else {
                        None
                    };
                    out.send(()).unwrap();
                    wait_go.recv().unwrap();
                    // Handled after the end, the tombstone refuses it.
                    early.or_else(|| machine.grant(p))
                });
                h.grant_phone(&Owner, "s", "phone", "P", Some("host"), &mut link)
            });
            wait_out.recv().unwrap();
            h.forget_phone(&Owner, "phone").unwrap();
            let mut link = ending(|p| {
                let answer = host.end_public(p);
                go.send(()).unwrap();
                while !request.is_finished() {
                    std::thread::yield_now();
                }
                answer
            });
            let left = h.end_removed("s", Some("host"), &mut link);
            assert_eq!(left.unwrap(), 0, "handled first {handled_first}");
            let expected = if handled_first {
                "phone_removed"
            } else {
                "phone_refused"
            };
            assert_eq!(code(request.join().unwrap()), Some(expected));
        });
        assert_eq!(end(h, &host), 0);
        assert_eq!(host.usable(), Vec::<String>::new(), "first {handled_first}");
        assert_eq!(host.asked("P"), 1, "handled first {handled_first}");
    }
}

/// W8-B. A request that failed leaves its public key retired; a later request with that
/// public key is refused here, so no key the host ended is ever recorded in use.
#[test]
fn w8b_key_ended_by_a_public_key_end_is_not_recorded_in_use() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    let failed = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "P",
        Some("host"),
        &mut asking(|_: &str| None::<(String, ())>),
    );
    assert_eq!(code(failed), Some("phone_refused"));
    let late = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "P",
        Some("host"),
        &mut asking(|p: &str| {
            let grant = host.grant(p);
            end(&h, &host);
            grant
        }),
    );
    assert_eq!(code(late), Some("phone_removed"));
    let usable = host.usable();
    for (_, key, removed) in keys(&h) {
        assert!(
            removed || usable.contains(&key),
            "{key} recorded in use but ended"
        );
    }
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.count("made"), 0);
}

// P1 to P7.

/// P1 (T6). The host made the key, but its answer never arrived here, or a tampered phone
/// kept it after the request failed. Unpairing the phone must still end that key.
#[test]
fn p1_key_whose_answer_was_lost_ends_when_the_phone_is_unpaired() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(lost(&h, &host, "phone", "P1"), Some("phone_refused"));
    assert_eq!(h.owed().unwrap(), owed_here());
    h.forget_phone(&Owner, "phone").unwrap();
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
}

/// P1 (T4, T5). The answer arrived, but the key cannot be saved for this phone: the sealed
/// offer is dropped, never handed back, on every refusal.
#[test]
fn p1_sealed_offer_is_dropped_on_every_error() {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    static DROPPED: AtomicUsize = AtomicUsize::new(0);
    struct Offer;
    impl Drop for Offer {
        fn drop(&mut self) {
            DROPPED.fetch_add(1, SeqCst);
        }
    }
    type Cause = fn(&Host, &Machine);
    let causes: [(&str, Cause, &str); 5] = [
        (
            "unpaired",
            |h, _| h.forget_phone(&Owner, "phone").unwrap(),
            "phone_removed",
        ),
        (
            "unshared",
            |h, _| drop(h.apply_shares(&Owner, &[]).unwrap()),
            "unknown_share",
        ),
        (
            "sharing off",
            |h, _| h.sharing(&Owner, true, false).unwrap(),
            "denied",
        ),
        (
            "signed out",
            |h, _| h.sharing(&Owner, false, true).unwrap(),
            "unknown_share",
        ),
        ("bound elsewhere", |_, _| {}, "phone_refused"),
    ];
    for (n, (name, cause, expected)) in causes.into_iter().enumerate() {
        let d = tempfile::tempdir().unwrap();
        let (h, host) = (profile(d.path()), Machine::at(d.path()));
        let elsewhere = name == "bound elsewhere";
        if elsewhere {
            assert_eq!(ask(&h, &host, "other", "O").unwrap(), "d1");
        }
        let got = h.grant_phone(
            &Owner,
            "s",
            "phone",
            "P1",
            Some("host"),
            &mut asking(|p: &str| {
                cause(&h, &host);
                let key = if elsewhere {
                    "d1".into()
                } else {
                    host.provision(p)?
                };
                Some((key, Offer))
            }),
        );
        assert_eq!(code(got), Some(expected), "{name}");
        assert_eq!(DROPPED.load(SeqCst), n + 1, "{name}");
        assert_eq!(end(&h, &host), 0, "{name}");
        assert_eq!(host.usable().contains(&"d1".into()), elsewhere, "{name}");
    }
}

/// P2 (T8). Signing out retires every phone key by itself, with no second call that a crash
/// could lose.
#[test]
fn p2_signing_out_retires_phone_keys_by_itself() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "phone", "P1").unwrap();
    h.sharing(&Owner, false, true).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.share_state("s").unwrap(), ShareState::Ended);
    assert_eq!(keys(&h), [key("phone", "d1", true)]);
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
}

/// P3 (T9). A failed end settles nothing. Ended, or not known, settles it.
#[test]
fn p3_only_ended_or_not_known_settles_a_revocation() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "phone", "P1").unwrap();
    h.forget_phone(&Owner, "phone").unwrap();
    for _ in 0..2 {
        let left = h.end_removed("s", Some("host"), &mut ending(|_| Revoked::Failed));
        assert_eq!(left.unwrap(), 1);
    }
    assert_eq!(keys(&h), [key("phone", "d1", true)]);
    let left = h.end_removed("s", Some("host"), &mut ending(|_| Revoked::NotKnown));
    assert_eq!(left.unwrap(), 0);
    assert!(keys(&h).is_empty());
}

/// P4. A share that is gone or has moved is still listed while it has keys to end.
#[test]
fn p4_owed_lists_every_share_and_host_with_keys_to_end() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert!(h.owed().unwrap().is_empty());
    ask(&h, &host, "phone", "P1").unwrap();
    // A failed request leaves whatever the host made for P2 owed.
    assert_eq!(lost(&h, &host, "phone", "P2"), Some("phone_refused"));
    assert_eq!(h.owed().unwrap(), owed_here());
    h.forget_phone(&Owner, "phone").unwrap();
    h.apply_shares(&Owner, &[]).unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    assert_eq!(h.owed().unwrap(), owed_here());
    assert_eq!(end(&h, &host), 0);
    assert!(h.owed().unwrap().is_empty());
    assert_eq!(host.usable(), Vec::<String>::new());
}

/// P5 (T1, T5). The same phone, paired again here under a new local id, is told why before
/// the host is asked, and the documented recovery works. Deliberate change from WP8: once the
/// earlier pairing is forgotten its device key is retired for good (the tombstone), so the
/// recovery pairs with a new device key.
#[test]
fn p5_phone_paired_again_under_a_new_id_gets_its_own_code() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "old", "P").unwrap();
    let again = h.grant_phone(
        &Owner,
        "s",
        "new",
        "P",
        Some("host"),
        &mut asking(|_: &str| -> Option<(String, ())> { panic!("asked") }),
    );
    assert_eq!(code(again), Some("phone_paired_again"));
    assert!(h.owed().unwrap().is_empty());
    assert_eq!(host.usable(), ["d1"]);
    // Another phone handed the same key is refused (T5).
    let other = h.grant_phone(
        &Owner,
        "s",
        "other",
        "Q",
        Some("host"),
        &mut asking(|_: &str| Some(("d1".to_string(), ()))),
    );
    assert_eq!(code(other), Some("phone_refused"));
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d1"]);
    h.forget_phone(&Owner, "old").unwrap();
    assert_eq!(end(&h, &host), 0);
    assert_eq!(code(ask(&h, &host, "new", "P")), Some("phone_removed"));
    assert_eq!(ask(&h, &host, "new", "P2").unwrap(), "d2");
    assert_eq!(keys(&h), [key("new", "d2", false)]);
    assert_eq!(host.usable(), ["d2"]);
}

/// Two requests of one phone overlap; the older one's answer arrives first.
fn overlapping(h: &Host, root: &Path, older_key: &str, newer_key: &str) -> Option<String> {
    use std::sync::mpsc::channel;
    let (older_asked, wait_older_asked) = channel();
    let (newer_asked, wait_newer_asked) = channel();
    let (go_older, older_go) = channel::<()>();
    let (go_newer, newer_go) = channel::<()>();
    let (older_key, newer_key) = (older_key.to_owned(), newer_key.to_owned());
    std::thread::scope(|scope| {
        let older = scope.spawn(move || {
            let mut link = asking(|p: &str| {
                older_asked.send(()).unwrap();
                older_go.recv().unwrap();
                Machine::at(root).grant(p)
            });
            h.grant_phone(&Owner, "s", "phone", &older_key, Some("host"), &mut link)
        });
        wait_older_asked.recv().unwrap();
        let newer = scope.spawn(move || {
            let mut link = asking(|p: &str| {
                newer_asked.send(()).unwrap();
                newer_go.recv().unwrap();
                Machine::at(root).grant(p)
            });
            h.grant_phone(&Owner, "s", "phone", &newer_key, Some("host"), &mut link)
        });
        wait_newer_asked.recv().unwrap();
        go_older.send(()).unwrap();
        assert_eq!(code(older.join().unwrap()), Some("phone_removed"));
        go_newer.send(()).unwrap();
        newer.join().unwrap().ok().map(|(key, _)| key)
    })
}

/// P6 (T3, then T2). The older of two overlapping requests with one device key finishes
/// first; the newer one gets the same key.
#[test]
fn p6_newer_request_adopts_the_key_of_the_request_it_replaced() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(overlapping(&h, d.path(), "P", "P").as_deref(), Some("d1"));
    assert_eq!(keys(&h), [key("phone", "d1", false)]);
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d1"]);
}

/// P6 (T4, then T2). With a fresh device key the newer request gets its own key, and the
/// older key is ended.
#[test]
fn p6_key_of_a_replaced_request_is_ended_when_not_adopted() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(overlapping(&h, d.path(), "P", "Q").as_deref(), Some("d2"));
    assert_eq!(
        keys(&h),
        [key("phone", "d1", true), key("phone", "d2", false)]
    );
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d2"]);
}

/// P7 (T9). Two end_removed runs at once ask the host about one key once.
#[test]
fn p7_overlapping_end_removed_asks_the_host_once() {
    use std::sync::mpsc::channel;
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "phone", "P").unwrap();
    h.forget_phone(&Owner, "phone").unwrap();
    let (inside, wait_inside) = channel();
    let (go, wait_go) = channel::<()>();
    let (h, root) = (&h, d.path());
    std::thread::scope(|scope| {
        let first = scope.spawn(move || {
            let mut link = ending(|p| {
                inside.send(()).unwrap();
                wait_go.recv().unwrap();
                Machine::at(root).end_public(p)
            });
            h.end_removed("s", Some("host"), &mut link)
        });
        wait_inside.recv().unwrap();
        // The key is being asked about: still waiting, and not asked again.
        assert_eq!(end(h, &host), 1);
        go.send(()).unwrap();
        assert_eq!(first.join().unwrap().unwrap(), 0);
    });
    assert_eq!(host.asked("P"), 1);
    assert_eq!(end(h, &host), 0);
    assert_eq!(host.asked("P"), 1);
}

// T2 to T6 cases, several from review round 1.

/// T6. A phone asks again with the device key it holds a live key for, and that request
/// fails. The key it holds is the host's binding for that public key: it stays in use.
#[test]
fn failed_repeat_request_keeps_the_phones_live_key() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(ask(&h, &host, "phone", "P").unwrap(), "d1");
    assert_eq!(lost(&h, &host, "phone", "P"), Some("phone_refused"));
    assert!(h.owed().unwrap().is_empty());
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d1"]);
    assert_eq!(keys(&h), [key("phone", "d1", false)]);
}

/// T6 with no key known. Replaces WP8's lost_answer_does_not_lock_the_device_key_out, which
/// tested a fallback for Orca's host (now refused, see the capability test): a request whose
/// answer was lost retires its device key, and the phone pairs with a new one.
#[test]
fn lost_answer_retires_the_device_key_and_a_new_one_pairs() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(lost(&h, &host, "phone", "P"), Some("phone_refused"));
    assert_eq!(code(ask(&h, &host, "phone", "P")), Some("phone_removed"));
    assert_eq!(ask(&h, &host, "phone", "P2").unwrap(), "d2");
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d2"]);
    assert_eq!(keys(&h), [key("phone", "d2", false)]);
}

/// T4 on an ended binding. A request is out when its phone is unpaired, its key is ended and
/// the phone, paired again under a new id, gets a key. The late answer is refused and the
/// new pairing's key is kept.
#[test]
fn late_answer_for_a_request_ended_while_out_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    let late = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "P1",
        Some("host"),
        &mut asking(|p: &str| {
            let grant = host.grant(p);
            h.forget_phone(&Owner, "phone").unwrap();
            assert_eq!(end(&h, &host), 0);
            assert_eq!(ask(&h, &host, "phone2", "P2").unwrap(), "d2");
            grant
        }),
    );
    assert_eq!(code(late), Some("phone_removed"));
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d2"]);
    assert_eq!(keys(&h), [key("phone2", "d2", false)]);
}

/// T5. The host answers a bound public key with another key than before. That breaks the
/// contract, so the binding ends and nothing is handed out.
#[test]
fn host_answering_another_key_for_a_bound_public_key_is_refused() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(ask(&h, &host, "phone", "P").unwrap(), "d1");
    let other = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "P",
        Some("host"),
        &mut asking(|_: &str| Some(("d9".to_string(), ()))),
    );
    assert_eq!(code(other), Some("phone_refused"));
    assert_eq!(keys(&h), [key("phone", "d1", true)]);
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
}

/// T6 through the drop guard. The host made the key, then the call asking it panics: the
/// request is owed at once, not only after a restart.
#[test]
fn request_whose_callback_panicked_is_owed_at_once() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        h.grant_phone(
            &Owner,
            "s",
            "phone",
            "P",
            Some("host"),
            &mut asking(|p: &str| -> Option<(String, ())> {
                host.provision(p);
                panic!("adapter bug")
            }),
        )
    }));
    assert!(caught.is_err());
    assert_eq!(h.owed().unwrap(), owed_here());
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
}

// Crash cuts. The test runs itself again as a child, which dies at the named point.

/// A profile directory. In a child, which dies without cleaning up, it is made inside the
/// parent's own directory, so nothing is left behind.
fn scratch() -> tempfile::TempDir {
    match std::env::var_os("WP8_ROOT") {
        Some(root) => tempfile::tempdir_in(root).unwrap(),
        None => tempfile::tempdir().unwrap(),
    }
}

fn cut(point: &str) {
    if std::env::var("WP8_CUT").as_deref() == Ok(point) {
        std::process::exit(73);
    }
}
/// In the child, run `steps`, which must die at the cut. In the parent, run that child.
fn child(test: &str, point: &str, root: &Path, steps: impl FnOnce(&Path)) {
    if let Some(at) = std::env::var_os("WP8_ROOT") {
        steps(Path::new(&at));
        panic!("missed cut {}", std::env::var("WP8_CUT").unwrap());
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args([test, "--exact", "--test-threads=1", "--nocapture"])
        .env("WP8_CUT", point)
        .env("WP8_ROOT", root)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(73), "child missed cut {point}");
}

/// P1 (T1, T7): the process dies before asking the host, after the host made the key, and
/// after the key was saved but before the phone got its offer. Deliberate change from WP8:
/// after the first two cuts the device key is retired, so a retry with it is refused here
/// and the phone pairs with a new device key.
#[test]
fn p1_crash_between_key_creation_and_save() {
    for point in ["asked", "made", "saved"] {
        let d = scratch();
        child(
            "p1_crash_between_key_creation_and_save",
            point,
            d.path(),
            |root| {
                let (h, host) = (profile(root), Machine::at(root));
                let mut link = asking(|p: &str| {
                    cut("asked");
                    let grant = host.grant(p);
                    cut("made");
                    grant
                });
                h.grant_phone(&Owner, "s", "phone", "P1", Some("host"), &mut link)
                    .unwrap();
                cut("saved");
            },
        );
        let (h, host) = (open(d.path()).unwrap(), Machine::at(d.path()));
        let made = u64::from(point != "asked");
        assert_eq!(host.count("made"), made, "cut {point}");
        if point == "saved" {
            assert_eq!(keys(&h), [key("phone", "d1", false)], "cut {point}");
            assert!(h.owed().unwrap().is_empty(), "cut {point}");
            // A retry with the same public key gets the same key: no second key.
            assert_eq!(ask(&h, &host, "phone", "P1").unwrap(), "d1", "cut {point}");
            assert_eq!(host.count("made"), 1, "cut {point}");
        } else {
            // Owed by its public key, whatever the host made for it.
            assert!(keys(&h).is_empty(), "cut {point}");
            assert_eq!(h.owed().unwrap(), owed_here(), "cut {point}");
            assert_eq!(code(ask(&h, &host, "phone", "P1")), Some("phone_removed"));
            assert_eq!(host.count("made"), made, "cut {point}");
        }
        // The phone pairs with a fresh device key and gets exactly one usable key.
        let fresh = ask(&h, &host, "phone", "P2").unwrap();
        assert_eq!(end(&h, &host), 0, "cut {point}");
        assert_eq!(host.usable(), std::slice::from_ref(&fresh), "cut {point}");
        assert_eq!(keys(&h), [key("phone", &fresh, false)], "cut {point}");
        assert!(h.owed().unwrap().is_empty(), "cut {point}");
        // Unpaired, nothing it held still works, and each key was ended once.
        h.forget_phone(&Owner, "phone").unwrap();
        assert_eq!(end(&h, &host), 0, "cut {point}");
        assert_eq!(host.usable(), Vec::<String>::new(), "cut {point}");
        assert_eq!(host.count("ended"), host.count("made"), "cut {point}");
        assert_eq!(end(&h, &host), 0);
        assert_eq!(host.asked("P2"), 1, "cut {point}");
    }
}

/// P2 (T8): the process dies just before and just after signing out.
#[test]
fn p2_crash_between_sign_out_and_retire() {
    for point in ["before", "signed_out"] {
        let d = scratch();
        child(
            "p2_crash_between_sign_out_and_retire",
            point,
            d.path(),
            |root| {
                let (h, host) = (profile(root), Machine::at(root));
                ask(&h, &host, "phone", "P1").unwrap();
                cut("before");
                h.sharing(&Owner, false, true).unwrap();
                cut("signed_out");
            },
        );
        let (h, host) = (open(d.path()).unwrap(), Machine::at(d.path()));
        if point == "before" {
            // The sign-out never happened: the phone keeps its key, as it should.
            assert_eq!(h.share_state("s").unwrap(), ShareState::Kept);
            assert_eq!(keys(&h), [key("phone", "d1", false)]);
            h.sharing(&Owner, false, true).unwrap();
        }
        assert_eq!(
            h.share_state("s").unwrap(),
            ShareState::Ended,
            "cut {point}"
        );
        assert_eq!(keys(&h), [key("phone", "d1", true)], "cut {point}");
        assert_eq!(h.owed().unwrap(), owed_here(), "cut {point}");
        // Signing out again changes nothing and asks nothing.
        h.sharing(&Owner, false, true).unwrap();
        assert_eq!(end(&h, &host), 0, "cut {point}");
        assert_eq!(host.usable(), Vec::<String>::new(), "cut {point}");
        assert_eq!(end(&h, &host), 0);
        assert_eq!(host.asked("P1"), 1, "cut {point}");
    }
}

/// T7: the process dies while a request is out. At the next open the request is live if
/// its key is known and it is the phone's newest request ("repeat"), and ending if a newer
/// request of the phone came after it ("replaced").
#[test]
fn request_left_by_an_earlier_open_is_decided_at_the_next() {
    for point in ["repeat", "replaced"] {
        let d = scratch();
        child(
            "request_left_by_an_earlier_open_is_decided_at_the_next",
            point,
            d.path(),
            |root| {
                // The child runs this loop again: its cut is the one it was started for.
                let point = std::env::var("WP8_CUT").unwrap();
                let (h, host) = (profile(root), Machine::at(root));
                ask(&h, &host, "phone", "P").unwrap();
                let mut link = asking(|_: &str| -> Option<(String, ())> {
                    if point == "replaced" {
                        assert_eq!(lost(&h, &host, "phone", "Q"), Some("phone_refused"));
                    }
                    cut(&point);
                    None
                });
                let _ = h.grant_phone(&Owner, "s", "phone", "P", Some("host"), &mut link);
            },
        );
        let (h, host) = (open(d.path()).unwrap(), Machine::at(d.path()));
        let live = point == "repeat";
        assert_eq!(keys(&h), [key("phone", "d1", !live)], "cut {point}");
        assert_eq!(end(&h, &host), 0, "cut {point}");
        assert_eq!(host.usable().contains(&"d1".into()), live, "cut {point}");
        h.forget_phone(&Owner, "phone").unwrap();
        assert_eq!(end(&h, &host), 0, "cut {point}");
        assert_eq!(host.usable(), Vec::<String>::new(), "cut {point}");
    }
}

/// T9: the process dies while a host is asked to end a key, before and after it ended it.
#[test]
fn crash_while_ending_a_key() {
    for point in ["revoking", "revoked"] {
        let d = scratch();
        child("crash_while_ending_a_key", point, d.path(), |root| {
            let (h, host) = (profile(root), Machine::at(root));
            ask(&h, &host, "phone", "P1").unwrap();
            h.forget_phone(&Owner, "phone").unwrap();
            let mut link = ending(|p| {
                cut("revoking");
                let answer = host.end_public(p);
                cut("revoked");
                answer
            });
            h.end_removed("s", Some("host"), &mut link).unwrap();
        });
        let (h, host) = (open(d.path()).unwrap(), Machine::at(d.path()));
        assert_eq!(keys(&h), [key("phone", "d1", true)], "cut {point}");
        assert_eq!(end(&h, &host), 0, "cut {point}");
        assert_eq!(host.usable(), Vec::<String>::new(), "cut {point}");
        // The key was ended once; after "revoked" the retry is answered not known.
        assert_eq!(host.count("ended"), 1, "cut {point}");
        assert_eq!(end(&h, &host), 0);
        assert_eq!(host.asked("P1"), 1 + u64::from(point == "revoked"));
    }
}

// Review round 1 of WP8b.

/// T6 making a binding live ends the phone's older key, as T2 does. Two requests with a new
/// device key Q overlap: the older one's answer arrives first (T3), the newer one's is lost.
#[test]
fn t6_live_again_ends_the_phones_older_key() {
    use std::sync::mpsc::channel;
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(ask(&h, &host, "phone", "P").unwrap(), "d1");
    let (older_asked, wait_older) = channel();
    let (newer_asked, wait_newer) = channel();
    let (go_older, older_go) = channel::<()>();
    let (go_newer, newer_go) = channel::<()>();
    let (h, root) = (&h, d.path());
    std::thread::scope(|scope| {
        let older = scope.spawn(move || {
            let mut link = asking(|p: &str| {
                older_asked.send(()).unwrap();
                older_go.recv().unwrap();
                Machine::at(root).grant(p)
            });
            h.grant_phone(&Owner, "s", "phone", "Q", Some("host"), &mut link)
        });
        wait_older.recv().unwrap();
        let newer = scope.spawn(move || {
            let mut link = asking(|p: &str| {
                newer_asked.send(()).unwrap();
                newer_go.recv().unwrap();
                Machine::at(root).provision(p);
                None::<(String, String)>
            });
            h.grant_phone(&Owner, "s", "phone", "Q", Some("host"), &mut link)
        });
        wait_newer.recv().unwrap();
        go_older.send(()).unwrap();
        assert_eq!(code(older.join().unwrap()), Some("phone_removed"));
        go_newer.send(()).unwrap();
        assert_eq!(code(newer.join().unwrap()), Some("phone_refused"));
    });
    assert_eq!(
        keys(h),
        [key("phone", "d1", true), key("phone", "d2", false)]
    );
    assert_eq!(end(h, &host), 0);
    assert_eq!(host.usable(), ["d2"]);
}

/// T1. A phone forgotten here gets no new key, whatever device key it asks with, so a
/// request that was checked before the unpairing cannot key it after.
#[test]
fn forgotten_phone_gets_no_new_key() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "phone", "P").unwrap();
    h.forget_phone(&Owner, "phone").unwrap();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "Q",
        Some("host"),
        &mut asking(|_: &str| -> Option<(String, ())> { panic!("asked") }),
    );
    assert_eq!(code(got), Some("phone_removed"));
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
    assert!(keys(&h).is_empty());
}

/// T6, refused. The host's owner removed the phone's device, and the host refuses its next
/// request: the refusal is final, so the dead key is no longer recorded in use.
#[test]
fn refusal_from_the_host_ends_the_binding() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    assert_eq!(ask(&h, &host, "phone", "P").unwrap(), "d1");
    host.remove_device("d1");
    assert_eq!(code(ask(&h, &host, "phone", "P")), Some("phone_refused"));
    assert_eq!(keys(&h), [key("phone", "d1", true)]);
    assert_eq!(end(&h, &host), 0);
    assert!(keys(&h).is_empty());
    assert_eq!(ask(&h, &host, "phone", "P2").unwrap(), "d2");
}

/// Bindings and tombstones are per share. Two shares on one host each give the phone its own
/// key for one device key, and ending one share's key leaves the other's in use.
#[test]
fn two_shares_on_one_host_keep_their_own_keys() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    let listed = |id| Share {
        id,
        host_key: Some("host"),
        ready: true,
    };
    h.apply_shares(&Owner, &[listed("s"), listed("t")]).unwrap();
    let ask_in = |share: &str| {
        h.grant_phone(&Owner, share, "phone", "P", Some("host"), &mut host.clone())
            .map(|(key, _)| key)
    };
    assert_eq!(ask_in("s").unwrap(), "d1");
    assert_eq!(ask_in("t").unwrap(), "d2");
    h.apply_shares(&Owner, &[listed("s")]).unwrap();
    assert_eq!(h.owed().unwrap(), [("t".to_string(), "host".to_string())]);
    let left = h.end_removed("t", Some("host"), &mut host.clone());
    assert_eq!(left.unwrap(), 0);
    assert_eq!(host.usable(), ["d1"]);
    assert_eq!(keys(&h), [key("phone", "d1", false)]);
    assert_eq!(ask_in("s").unwrap(), "d1");
}

// Review round 2 of WP8b.

/// A host that runs a step, then refuses the request.
struct Refuses<F: FnMut()>(F);
impl<F: FnMut()> PhoneHost for Refuses<F> {
    type Offer = ();
    fn final_answers(&self) -> bool {
        true
    }
    fn provision(&mut self, _: &str, _: &str) -> Answer<()> {
        (self.0)();
        Answer::Refused
    }
    fn end(&mut self, _: &str, public: &str) -> Revoked {
        panic!("asked to end {public}")
    }
}

/// T6r for any request of the binding: a refusal that arrives after the binding was ended
/// leaves it ended, and one that arrives after a newer request made it live ends it.
#[test]
fn late_refusal_ends_the_binding_whatever_came_first() {
    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "phone", "P").unwrap();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "P",
        Some("host"),
        &mut Refuses(|| {
            h.forget_phone(&Owner, "phone").unwrap();
            assert_eq!(end(&h, &host), 0);
        }),
    );
    assert_eq!(code(got), Some("phone_refused"));
    assert!(keys(&h).is_empty());
    assert!(h.owed().unwrap().is_empty());
    assert_eq!(host.usable(), Vec::<String>::new());

    let d = tempfile::tempdir().unwrap();
    let (h, host) = (profile(d.path()), Machine::at(d.path()));
    ask(&h, &host, "phone", "P").unwrap();
    let got = h.grant_phone(
        &Owner,
        "s",
        "phone",
        "P",
        Some("host"),
        &mut Refuses(|| assert_eq!(ask(&h, &host, "phone", "P").unwrap(), "d1")),
    );
    assert_eq!(code(got), Some("phone_refused"));
    assert_eq!(keys(&h), [key("phone", "d1", true)]);
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), Vec::<String>::new());
}

/// T7 making a binding live ends the phone's older key, as T6 does. Two requests with a new
/// device key Q overlap; the older one's answer is recorded (T3), and the process dies
/// before the newer one is settled.
#[test]
fn t7_live_again_ends_the_phones_older_key() {
    use std::sync::mpsc::channel;
    let d = scratch();
    child(
        "t7_live_again_ends_the_phones_older_key",
        "t7",
        d.path(),
        |root| {
            let (h, host) = (profile(root), Machine::at(root));
            ask(&h, &host, "phone", "P").unwrap();
            let (asked, wait_asked) = channel();
            let (go, wait_go) = channel::<()>();
            let (done, wait_done) = channel();
            let h = &h;
            std::thread::scope(|scope| {
                scope.spawn(move || {
                    let mut link = asking(|p: &str| {
                        asked.send(()).unwrap();
                        wait_go.recv().unwrap();
                        Machine::at(root).grant(p)
                    });
                    let got = h.grant_phone(&Owner, "s", "phone", "Q", Some("host"), &mut link);
                    assert_eq!(code(got), Some("phone_removed"));
                    done.send(()).unwrap();
                });
                wait_asked.recv().unwrap();
                let mut link = asking(|_: &str| -> Option<(String, ())> {
                    go.send(()).unwrap();
                    wait_done.recv().unwrap();
                    cut("t7");
                    None
                });
                let _ = h.grant_phone(&Owner, "s", "phone", "Q", Some("host"), &mut link);
            });
        },
    );
    let (h, host) = (open(d.path()).unwrap(), Machine::at(d.path()));
    assert_eq!(
        keys(&h),
        [key("phone", "d1", true), key("phone", "d2", false)]
    );
    assert_eq!(end(&h, &host), 0);
    assert_eq!(host.usable(), ["d2"]);
}
