#![cfg(any(target_os = "macos", target_os = "linux"))]
//! One synthetic profile, with the host reopened after every step and every input repeated.
//! Each effect must happen exactly once.
use waing_bots_host::{
    Host, ingress, open,
    outbox::{Reply, Submission},
    pairing::{Answer, PhoneHost, Revoked, Share},
    provider_routing::{Delivery, Message, Order, Poll, Step},
    schedules::{self, Admission, Rule},
    turns::Audience::Owner,
};
use std::{cell::Cell, os::unix::fs::PermissionsExt, path::Path};

const NOW: i64 = 1797552000000;
const HOUR: i64 = 3600000;

/// Run `step` on a freshly opened host, three times.
fn repeat(at: &Path, step: impl Fn(&Host)) {
    for _ in 0..3 {
        step(&open(at).unwrap());
    }
}
#[test]
fn every_effect_happens_once_across_restarts() {
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    {
        let h = open(d.path()).unwrap();
        h.create_room("room", "b").unwrap();
        h.sharing(&Owner, true, true).unwrap();
        h.membership("room", &Owner, "p", true, 0).unwrap();
        h.save_rule(
            &Rule {
                id: "a",
                schedule: Some("0 * * * *"),
                zone: Some("UTC"),
                grace: HOUR,
                enabled: true,
            },
            NOW + 1,
        )
        .unwrap();
    }
    // Delivery: the answer has no route yet and the completion ACK is lost twice.
    let event = ingress::Event {
        actor: waing_bots_wire::Actor {
            bot: "b".into(),
            grant_revision: 1,
            host: "machine".into(),
            origin: "slack".into(),
            person: "p".into(),
            policy_revision: 1,
            role: "member".into(),
            tenant: "team".into(),
        },
        room: "room",
        account: "acct",
        installation: "app",
        device: "d",
        thread: "thread",
        id: "e",
        body: "hello",
        expires: 20000,
    };
    let (turns, handoffs, tries) = (Cell::new(0), Cell::new(0), Cell::new(0));
    repeat(d.path(), |h| {
        tries.set(tries.get() + 1);
        let now = tries.get() * 100;
        let mut poll = Poll::claim(h, &event, Order::Contiguous, now, now + 10)
            .unwrap()
            .unwrap();
        let delivery = Delivery {
            event: &event,
            current: &event,
            message: Message::Slack {
                muted: false,
                mentioned: false,
                app: false,
                via: false,
                resume: false,
            },
            offset: 0,
            now,
        };
        let step = poll
            .deliver(delivery, || {
                turns.set(turns.get() + 1);
                Submission::Held("answer".into())
            })
            .unwrap();
        assert!(matches!(step, Step::Done(_, Some(Reply::Held))));
    });
    repeat(d.path(), |h| {
        let (_, error) = h.drain_replies(&event, 200, |_| {
            handoffs.set(handoffs.get() + 1);
            Submission::Accepted("r".into())
        });
        assert!(error.is_none());
    });
    assert_eq!((turns.get(), handoffs.get()), (1, 1));

    // Schedule: one launch for the occurrence and one for the resent event.
    let launches = Cell::new(0);
    let count =
        |a: Admission| launches.set(launches.get() + u8::from(matches!(a, Admission::Launch(_))));
    repeat(d.path(), |h| {
        count(h.run_due("a", NOW + HOUR + HOUR / 2).unwrap())
    });
    assert_eq!(launches.get(), 1);
    repeat(d.path(), |h| {
        let resent = schedules::Event {
            rule: "a",
            key: "x",
            subject: Some("pr"),
            at: NOW + HOUR,
        };
        count(h.admit_event(resent, NOW + HOUR).unwrap());
    });
    assert_eq!(launches.get(), 2);

    // Pairing: the share stays kept, and the phone ends with one key and one revocation.
    let listed = Share {
        id: "s",
        host_key: Some("host"),
        ready: false,
    };
    repeat(d.path(), |h| {
        h.apply_shares(&Owner, std::slice::from_ref(&listed))
            .unwrap();
        h.accept_share(&Owner, "s").unwrap();
    });
    let (asked, ended) = (Cell::new(0), Cell::new(0));
    // A host keeping the final-answer contract. The phone's public key is the key's name.
    struct Phones<'a>(&'a str, &'a Cell<u32>, &'a Cell<u32>);
    impl PhoneHost for Phones<'_> {
        type Offer = ();
        fn final_answers(&self) -> bool {
            true
        }
        fn provision(&mut self, _: &str, _: &str) -> Answer<()> {
            self.1.set(self.1.get() + 1);
            Answer::Key(self.0.into(), ())
        }
        fn end(&mut self, share: &str, public: &str) -> Revoked {
            assert_eq!((share, public), ("s", "k1"));
            self.2.set(self.2.get() + 1);
            Revoked::Ended
        }
    }
    for key in ["k1", "k2"] {
        repeat(d.path(), |h| {
            let mut link = Phones(key, &asked, &ended);
            h.grant_phone(&Owner, "s", "phone", key, Some("host"), &mut link)
                .unwrap();
        });
    }
    repeat(d.path(), |h| {
        h.end_removed("s", Some("host"), &mut Phones("", &asked, &ended))
            .unwrap();
    });
    let h = open(d.path()).unwrap();
    assert_eq!((asked.get(), ended.get()), (6, 1));
    assert_eq!(
        h.phone_keys("s").unwrap(),
        [("phone".into(), "k2".into(), false)]
    );
    assert_eq!(h.pending("room", &Owner).unwrap().len(), 1);
}
