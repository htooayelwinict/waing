//! Account-specific credential rotation. No ambient credentials or disk access.
use super::{Error, Scope};
use std::{
    collections::HashMap,
    sync::{
        Arc, Condvar, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// Opaque to diagnostics. Only trusted adapters and stores receive the value.
#[derive(Clone)]
pub struct Grant {
    secret: Arc<str>,
    expires: Option<Instant>,
}
impl Grant {
    pub fn new(secret: &str, expires: Option<Instant>) -> Result<Self, Error> {
        if secret.trim().is_empty() || secret.chars().any(char::is_control) {
            return Err(Error::Invalid);
        }
        Ok(Self {
            secret: secret.into(),
            expires,
        })
    }
    pub fn expose(&self) -> &str {
        &self.secret
    }
    fn expired(&self) -> bool {
        self.expires.is_some_and(|t| Instant::now() >= t)
    }
}

#[derive(Clone)]
pub struct Snapshot {
    pub version: u64,
    pub grant: Grant,
}

/// Versions must never be reused, even across logout and reinstallation.
/// Compare the version and deadline atomically with publication. Stores that
/// cannot do so must return Isolation rather than attempt a best-effort write.
pub trait GrantStore: Send + Sync {
    fn load(&self, scope: &Scope) -> Result<Snapshot, Error>;
    fn rotate(
        &self,
        scope: &Scope,
        expected: u64,
        next: Grant,
        deadline: Instant,
    ) -> Result<Snapshot, Error>;
}

#[derive(Default)]
struct Records {
    version: u64,
    entries: HashMap<Scope, Snapshot>,
}
impl Records {
    fn save(&mut self, scope: &Scope, grant: Grant) -> Result<Snapshot, Error> {
        self.version = self.version.checked_add(1).ok_or(Error::Isolation)?;
        let current = Snapshot {
            version: self.version,
            grant,
        };
        self.entries.insert(scope.clone(), current.clone());
        Ok(current)
    }
}
#[derive(Default)]
pub struct MemoryStore(Mutex<Records>);
impl MemoryStore {
    pub fn install(&self, scope: &Scope, grant: Grant) -> Result<(), Error> {
        self.0
            .lock()
            .map_err(|_| Error::Isolation)?
            .save(scope, grant)
            .map(|_| ())
    }
    pub fn logout(&self, scope: &Scope) -> Result<(), Error> {
        self.0
            .lock()
            .map_err(|_| Error::Isolation)?
            .entries
            .remove(scope);
        Ok(())
    }
}
impl GrantStore for MemoryStore {
    fn load(&self, scope: &Scope) -> Result<Snapshot, Error> {
        self.0
            .lock()
            .map_err(|_| Error::Isolation)?
            .entries
            .get(scope)
            .cloned()
            .ok_or(Error::MissingGrant)
    }
    fn rotate(
        &self,
        scope: &Scope,
        expected: u64,
        next: Grant,
        deadline: Instant,
    ) -> Result<Snapshot, Error> {
        let mut records = self.0.lock().map_err(|_| Error::Isolation)?;
        if records.entries.get(scope).map(|s| s.version) != Some(expected) {
            return Err(Error::StaleGrant);
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout);
        }
        if next.expired() {
            return Err(Error::StaleGrant);
        }
        records.save(scope, next)
    }
}

type Refresh = dyn Fn(&Scope, &Grant, Instant) -> Result<Grant, Error> + Send + Sync;
struct Flight {
    version: u64,
    deadline: Instant,
    result: Mutex<Option<Result<Snapshot, Error>>>,
    ready: Condvar,
}
impl Flight {
    fn wait(&self, abort: &AtomicBool) -> Result<Snapshot, Error> {
        let mut result = self.result.lock().map_err(|_| Error::Isolation)?;
        loop {
            check_cancel(abort)?;
            if let Some(value) = result.as_ref() {
                return value.clone();
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Error::Timeout);
            }
            result = self
                .ready
                .wait_timeout(result, left.min(Duration::from_millis(5)))
                .map_err(|_| Error::Isolation)?
                .0;
        }
    }
}

pub(super) fn check_cancel(abort: &AtomicBool) -> Result<(), Error> {
    if abort.load(Ordering::Acquire) {
        Err(Error::Cancelled)
    } else {
        Ok(())
    }
}

// Readers reserve a slot before reading the host store. A delayed reader
// therefore retains the result even if rotation finishes during its load.
// Only live readers and the worker keep the slot (and its grant) alive.
type Slot = Mutex<Option<Arc<Flight>>>;

/// Share this coordinator across bindings that use the same store.
/// The refresher receives an absolute deadline for its own I/O. A slow
/// refresher cannot publish after expiry or start a second worker in parallel.
pub struct Credentials {
    store: Arc<dyn GrantStore>,
    refresh: Option<Arc<Refresh>>,
    timeout: Duration,
    flights: Mutex<HashMap<Scope, Weak<Slot>>>,
}
impl Default for Credentials {
    fn default() -> Self {
        Self::new(Arc::new(MemoryStore::default()))
    }
}
impl Credentials {
    pub fn new(store: Arc<dyn GrantStore>) -> Self {
        Self {
            store,
            refresh: None,
            timeout: Duration::ZERO,
            flights: Mutex::default(),
        }
    }
    pub fn with_refresh(
        mut self,
        timeout: Duration,
        refresh: impl Fn(&Scope, &Grant, Instant) -> Result<Grant, Error> + Send + Sync + 'static,
    ) -> Self {
        self.refresh = Some(Arc::new(refresh));
        self.timeout = timeout;
        self
    }
    pub(super) fn acquire(
        self: &Arc<Self>,
        scope: &Scope,
        abort: &AtomicBool,
    ) -> Result<Snapshot, Error> {
        check_cancel(abort)?;
        let slot = {
            let mut slots = self.flights.lock().map_err(|_| Error::Isolation)?;
            if let Some(existing) = slots.get(scope).and_then(Weak::upgrade) {
                existing
            } else {
                slots.retain(|_, s| s.strong_count() != 0);
                let new = Arc::new(Slot::default());
                slots.insert(scope.clone(), Arc::downgrade(&new));
                new
            }
        };
        let original = self.store.load(scope)?;
        if !original.grant.expired() {
            return Ok(original);
        }
        let refresh = self.refresh.clone().ok_or(Error::StaleGrant)?;
        let mut active = slot.lock().map_err(|_| Error::Isolation)?;
        if let Some(flight) = active.clone() {
            drop(active);
            if flight.version != original.version {
                return Err(Error::StaleGrant);
            }
            return flight.wait(abort);
        }
        let deadline = Instant::now()
            .checked_add(self.timeout)
            .ok_or(Error::Invalid)?;
        let flight = Arc::new(Flight {
            version: original.version,
            deadline,
            result: Mutex::new(None),
            ready: Condvar::new(),
        });
        let worker = flight.clone();
        let keep_alive = slot.clone();
        let this = self.clone();
        let key = scope.clone();
        check_cancel(abort)?;
        std::thread::Builder::new()
            .spawn(move || {
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let current = this.store.load(&key)?;
                    if current.version != original.version {
                        return Err(Error::StaleGrant);
                    }
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout);
                    }
                    let next = refresh(&key, &current.grant, deadline)?;
                    if Instant::now() >= deadline {
                        return Err(Error::Timeout);
                    }
                    this.store.rotate(&key, current.version, next, deadline)
                }))
                .unwrap_or(Err(Error::Isolation));
                // Finish discovery and publication together. Reserved readers
                // keep their slot, but a new caller can retry immediately.
                // Only the worker retires a slot, never a cancelled waiter.
                if let Ok(mut result) = worker.result.lock() {
                    *result = Some(outcome);
                    if let Ok(mut slots) = this.flights.lock() {
                        if slots
                            .get(&key)
                            .is_some_and(|slot| slot.ptr_eq(&Arc::downgrade(&keep_alive)))
                        {
                            slots.remove(&key);
                        }
                    }
                }
                worker.ready.notify_all();
            })
            .map_err(|_| Error::Isolation)?;
        *active = Some(flight.clone());
        drop(active);
        flight.wait(abort)
    }
    pub(super) fn validate(&self, scope: &Scope, snapshot: &Snapshot) -> Result<(), Error> {
        let live = self.store.load(scope)?;
        if live.version != snapshot.version || live.grant.expired() {
            Err(Error::StaleGrant)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, mpsc};
    use std::thread;
    #[test]
    fn cancelled_waiter_leaves_another_waiter_on_the_same_refresh() {
        let scope = Scope {
            provider: "example".into(),
            destination: "https://example.invalid".into(),
            account: "a".into(),
            principal: "p".into(),
        };
        let store = Arc::new(MemoryStore::default());
        store
            .install(&scope, Grant::new("expired", Some(Instant::now())).unwrap())
            .unwrap();
        let (started, ready) = mpsc::channel();
        let (resume, release) = mpsc::channel();
        let release = Mutex::new(release);
        let count = Arc::new(AtomicUsize::new(0));
        let timeout = Duration::from_secs(3);
        let calls = count.clone();
        let c = Arc::new(
            Credentials::new(store).with_refresh(timeout, move |_, _, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                started.send(()).unwrap();
                release.lock().unwrap().recv_timeout(timeout).unwrap();
                Grant::new("new", None)
            }),
        );
        let keep = AtomicBool::new(false);
        let cancel = AtomicBool::new(false);
        thread::scope(|s| {
            let owner = s.spawn(|| c.acquire(&scope, &keep));
            ready.recv_timeout(timeout).unwrap();
            let waiter = s.spawn(|| c.acquire(&scope, &cancel));
            let other = s.spawn(|| c.acquire(&scope, &keep));
            let slot = c.flights.lock().unwrap()[&scope].upgrade().unwrap();
            let end = Instant::now() + timeout;
            // The slot, worker and three readers must all own this exact flight.
            while slot
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|f| Arc::strong_count(f) < 5)
            {
                assert!(Instant::now() < end, "waiters did not join");
                thread::yield_now();
            }
            cancel.store(true, Ordering::Release);
            let cancelled = waiter.join().unwrap();
            resume.send(()).unwrap();
            assert_eq!(cancelled.err(), Some(Error::Cancelled));
            for result in [owner, other] {
                assert_eq!(result.join().unwrap().unwrap().grant.expose(), "new");
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }
}
