#![cfg(feature = "google-account")]
use std::time::{Duration, Instant};
use waing_connectors::google::consent::action_scopes;
use waing_host::google_account::*;

#[test]
fn profile_selection_survives_default_change_without_retargeting() {
    let m = AccountManager::default();
    let a = "first@example.invalid";
    let b = "second@example.invalid";
    let user = Consumer::Code("one".into());
    let bot = Consumer::Bot {
        id: "atlas".into(),
        revision: 1,
    };
    let until = Instant::now() + Duration::from_secs(60);
    let scopes = action_scopes(&[WATCH]).unwrap();
    for account in [a, b] {
        m.attach(
            InboxGrant::verify(account, account, &scopes).unwrap(),
            "app",
            1,
            until,
        )
        .unwrap();
        assert!(
            m.select(account, user.clone(), "google.gmail.search")
                .is_err()
        );
        m.allow(account, 1, user.clone()).unwrap();
    }
    let selected = m.select(a, user.clone(), "google.gmail.search").unwrap();
    assert_eq!(selected.email(), a);
    assert!(m.select(a, user.clone(), WATCH).is_err());
    assert!(m.select(a, bot.clone(), WATCH).is_err());
    m.allow(a, 1, bot.clone()).unwrap();
    let watching = m.select(a, bot.clone(), WATCH).unwrap();
    assert!(m.select(a, bot, "google.gmail.send").is_err());
    let other = m.select(b, user.clone(), "google.gmail.search").unwrap();
    assert!(m.revoke(a, 2).is_err());
    selected.check().unwrap();
    m.revoke(a, 1).unwrap();
    assert!(selected.check().is_err());
    assert!(watching.check().is_err());
    other.check().unwrap();
    assert!(
        m.attach(InboxGrant::verify(a, a, &scopes).unwrap(), "app", 1, until)
            .is_err()
    );
}

#[test]
fn isolated_session_rejects_broader_account_grant() {
    let mut scopes = action_scopes(&[WATCH]).unwrap();
    scopes.push("https://www.googleapis.com/auth/gmail.modify".into());
    assert!(InboxGrant::verify("subject", "reader@example.invalid", &scopes).is_err());
}

#[test]
fn concurrent_refresh_never_revives_revoked_account() {
    let m = AccountManager::default();
    let address = "reader@example.invalid";
    let scopes = action_scopes(&[WATCH]).unwrap();
    let grant = InboxGrant::verify("subject", address, &scopes).unwrap();
    let until = Instant::now() + Duration::from_secs(60);
    m.attach(grant.clone(), "client", 1, until).unwrap();
    assert!(m.attach(grant.clone(), "other", 2, until).is_err());
    let vault = FixtureVault(std::sync::Mutex::new(Fixture {
        grant: grant.clone(),
        calls: 0,
        saved: 0,
        quarantine: 0,
        fail: false,
        revoke: None,
        terminal: false,
    }));
    std::thread::scope(|scope| {
        let a = scope.spawn(|| m.renew(address, 1, 0, &vault));
        let b = scope.spawn(|| m.renew(address, 1, 0, &vault));
        assert_eq!(a.join().unwrap(), Ok(1));
        assert_eq!(b.join().unwrap(), Ok(1));
    });
    {
        let mut v = vault.0.lock().unwrap();
        assert_eq!((v.calls, v.saved), (1, 1));
        v.revoke = Some(m.clone());
    }
    assert_eq!(m.renew(address, 1, 1, &vault), Err(AccountError::Stale));
    assert_eq!(vault.0.lock().unwrap().saved, 1);
    assert_eq!(vault.0.lock().unwrap().quarantine, 1);
    m.attach(grant.clone(), "client", 2, until).unwrap();
    vault.0.lock().unwrap().fail = true;
    assert_eq!(
        m.renew(address, 2, 0, &vault),
        Err(AccountError::Unavailable)
    );
    assert_eq!(m.renew(address, 2, 0, &vault), Err(AccountError::Stale));
    m.attach(grant, "client", 3, until).unwrap();
    vault.0.lock().unwrap().terminal = true;
    assert_eq!(m.renew(address, 3, 0, &vault), Err(AccountError::Denied));
    assert_eq!(vault.0.lock().unwrap().saved, 1);
    assert!(
        m.select(
            address,
            Consumer::Code("chat".into()),
            "google.gmail.search"
        )
        .is_err()
    );
}

struct FixtureVault(std::sync::Mutex<Fixture>);
struct Fixture {
    grant: InboxGrant,
    calls: usize,
    saved: usize,
    quarantine: usize,
    fail: bool,
    revoke: Option<AccountManager>,
    terminal: bool,
}
impl RenewalVault for FixtureVault {
    type Guard<'a> = Guard<'a>;
    fn lock(&self, _: &str, _: &str, _: u64) -> Result<Self::Guard<'_>, AccountError> {
        self.0
            .lock()
            .map(Guard)
            .map_err(|_| AccountError::Unavailable)
    }
}
struct Guard<'a>(std::sync::MutexGuard<'a, Fixture>);
impl std::ops::Deref for Guard<'_> {
    type Target = Fixture;
    fn deref(&self) -> &Fixture {
        &self.0
    }
}
impl std::ops::DerefMut for Guard<'_> {
    fn deref_mut(&mut self) -> &mut Fixture {
        &mut self.0
    }
}
impl LockedRenewal for Guard<'_> {
    fn prepare(&mut self, _: u64) -> Renewal {
        self.calls += 1;
        if let Some(m) = self.revoke.take() {
            m.revoke(self.grant.email(), 1).unwrap();
        }
        if self.terminal {
            return Renewal::Reconnect;
        }
        Renewal::Renewed {
            grant: self.grant.clone(),
            client: "client".into(),
            lifetime: Duration::from_secs(120),
        }
    }
    fn commit(&mut self, _: u64, _: u64) -> Result<(), AccountError> {
        if self.fail {
            return Err(AccountError::Unavailable);
        }
        self.saved += 1;
        Ok(())
    }
    fn quarantine(&mut self) {
        self.quarantine += 1;
    }
}

#[cfg(feature = "google-code")]
#[test]
fn surviving_owners_and_replacements_keep_their_own_authority() {
    use waing_host::tools::google::{Workspace, Result as WorkspaceResult};
    struct Mail;
    impl Workspace for Mail {
        fn request(&self, _: &'static str, _: &'static str, _: &str, _: Option<&serde_json::Value>)
            -> WorkspaceResult<serde_json::Value> {
            unreachable!()
        }
    }
    let address = "reader@example.invalid";
    let scopes = action_scopes(&[WATCH]).unwrap();
    let grant = InboxGrant::verify("subject", address, &scopes).unwrap();
    let manager = AccountManager::default();
    let until = Instant::now() + Duration::from_secs(60);
    manager.attach(grant.clone(), "app", 1, until).unwrap();
    let surviving = manager.clone();
    let code = Consumer::Code("first".into());
    let other = Consumer::Code("second".into());
    let action = "google.gmail.search";
    manager.allow(address, 1, code.clone()).unwrap();
    manager.allow(address, 1, other.clone()).unwrap();
    let old = manager.select(address, code.clone(), action).unwrap().code_workspace(Mail).unwrap();
    let second = manager.select(address, other.clone(), action).unwrap();
    drop(manager);
    assert!(old.permits_action(address, action));
    surviving.allow(address, 1, code.clone()).unwrap();
    let fresh = surviving.select(address, code.clone(), action).unwrap().code_workspace(Mail).unwrap();
    drop(old);
    assert!(fresh.permits_action(address, action));
    second.check().unwrap();
    surviving.attach(grant, "app", 2, until).unwrap();
    surviving.allow(address, 2, code.clone()).unwrap();
    drop(fresh);
    let replacement = surviving.select(address, code.clone(), action).unwrap().code_workspace(Mail).unwrap();
    assert!(replacement.permits_action(address, action));
    assert!(second.check().is_err());
    drop(replacement);
    assert!(surviving.select(address, code, action).is_err());
}
