use super::{
    registry::{Entry, Selected},
    *,
};
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, Ordering},
    },
};

/// Bounded session diagnostics. Never store arguments, progress or result bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Receipt {
    pub plugin: String,
    pub version: String,
    pub call: String,
    pub result: Result<(), Error>,
}
type Journal = Arc<Mutex<std::collections::VecDeque<Receipt>>>;
struct Live {
    journal: Journal,
    scope: Scope,
    selected: BTreeMap<String, Selected>,
    revoked: AtomicBool,
}
type Slot = Mutex<Option<Arc<Live>>>;

/// The host owns this guard. Cloning a handle cannot retain plugin state.
pub struct Binding(Arc<Slot>, Journal);
#[derive(Clone)]
pub struct Handle(Weak<Slot>);

impl Binding {
    pub(crate) fn new(scope: Scope, selected: BTreeMap<String, Selected>) -> Self {
        let journal = Journal::default();
        let live = Live {
            journal: journal.clone(),
            scope,
            selected,
            revoked: AtomicBool::new(false),
        };
        Self(Arc::new(Mutex::new(Some(Arc::new(live)))), journal)
    }
    pub fn receipts(&self) -> Vec<Receipt> {
        self.1
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
    // Transferring ownership to Core retires all previously issued standalone handles.
    #[cfg(feature = "core")]
    pub(crate) fn transfer(self) -> Result<Self, Error> {
        let mut slot = self.0.lock().map_err(|_| Error::Denied)?;
        if !slot
            .as_ref()
            .is_some_and(|live| Arc::strong_count(live) == 1)
        {
            return Err(Error::Denied);
        }
        Ok(Self(Arc::new(Mutex::new(slot.take())), self.1.clone()))
    }
    pub fn handle(&self) -> Handle {
        Handle(Arc::downgrade(&self.0))
    }
    pub fn revoke(&self) {
        let mut slot = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let prior = slot.take();
        if let Some(live) = &prior {
            live.revoked.store(true, Ordering::Release);
        }
        drop(slot);
        // User destructors may re-enter a host. Run them outside the slot.
        drop(prior);
    }
}
impl Drop for Binding {
    fn drop(&mut self) {
        self.revoke();
    }
}

pub struct Context<'a> {
    entry: &'a Entry,
    call: &'a str,
    stopped: &'a dyn Fn() -> bool,
    update: &'a mut dyn FnMut(&str),
    remaining: usize,
    frames: usize,
    fault: Option<Error>,
}

impl Context<'_> {
    pub fn name(&self) -> &str {
        &self.entry.tool.name
    }
    pub fn plugin(&self) -> (&str, &str) {
        (&self.entry.id, &self.entry.version)
    }
    pub fn call_id(&self) -> &str {
        self.call
    }
    pub fn cancelled(&self) -> bool {
        (self.stopped)()
    }
    pub fn progress(&mut self, text: &str) -> Result<(), Error> {
        if let Some(e) = self.fault {
            return Err(e);
        }
        if self.cancelled() {
            return Err(Error::Cancelled);
        }
        if !self.entry.tool.capabilities.contains(&Capability::Progress) {
            self.fault = Some(Error::Denied);
            return Err(Error::Denied);
        }
        if self.frames == 0 || text.len() > self.remaining {
            self.fault = Some(Error::Limit);
            return Err(Error::Limit);
        }
        self.frames -= 1;
        self.remaining -= text.len();
        (self.update)(text);
        Ok(())
    }
}

fn bounded(value: &Value, max: usize) -> Result<(), Error> {
    struct Budget(usize);
    impl std::io::Write for Budget {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_sub(buf.len())
                .ok_or(std::io::ErrorKind::InvalidData)?;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    serde_json::to_writer(Budget(max), value).map_err(|_| Error::Limit)
}

fn validate(entry: &Entry, args: &Value) -> Result<(), Error> {
    bounded(args, entry.tool.max_bytes)?;
    if !entry.input.is_valid(args) {
        return Err(Error::Input);
    }
    Ok(())
}

impl Handle {
    fn live(&self) -> Result<Arc<Live>, Error> {
        let owner = self.0.upgrade().ok_or(Error::Denied)?;
        let slot = owner.lock().map_err(|_| Error::Denied)?;
        slot.clone().ok_or(Error::Denied)
    }
    #[cfg(feature = "core")]
    pub(crate) fn scope(&self) -> Result<Scope, Error> {
        Ok(self.live()?.scope.clone())
    }
    pub fn definitions(&self) -> Vec<Value> {
        let Ok(live) = self.live() else {
            return Vec::new();
        };
        live.selected
            .values()
            .map(|s| {
                let t = &s.entry.tool;
                json!({"name":t.name,"description":t.description,"parameters":t.input})
            })
            .collect()
    }
    pub fn validate(&self, scope: &Scope, name: &str, args: &Value) -> Result<(), Error> {
        let live = self.live()?;
        if live.scope != *scope {
            return Err(Error::Denied);
        }
        validate(&live.selected.get(name).ok_or(Error::Denied)?.entry, args)
    }
    pub fn sequential(&self, name: &str) -> bool {
        self.live().map_or(true, |s| {
            s.selected.get(name).is_none_or(|t| t.entry.tool.sequential)
        })
    }
    pub fn invoke(
        &self,
        scope: &Scope,
        name: &str,
        call: &str,
        input: &Value,
        cancel: &AtomicBool,
        update: &mut dyn FnMut(&str),
    ) -> Result<Value, Error> {
        self.invoke_checked(
            scope,
            name,
            call,
            input,
            &|| cancel.load(Ordering::Acquire),
            update,
        )
    }
    pub(crate) fn invoke_checked(
        &self,
        scope: &Scope,
        name: &str,
        call: &str,
        input: &Value,
        cancelled: &dyn Fn() -> bool,
        update: &mut dyn FnMut(&str),
    ) -> Result<Value, Error> {
        let live = self.live()?;
        if live.scope != *scope {
            return Err(Error::Denied);
        }
        let selected = live.selected.get(name).ok_or(Error::Denied)?;
        if call.trim().is_empty() || call.len() > 256 || call.contains(char::is_control) {
            return Err(Error::Input);
        }
        let entry = &selected.entry;
        let stopped = || live.revoked.load(Ordering::Acquire) || cancelled();
        validate(entry, input)?;
        let mut ctx = Context {
            entry,
            call,
            stopped: &stopped,
            update,
            remaining: entry.tool.max_bytes,
            frames: 128,
            fault: None,
        };
        if stopped() {
            return Err(Error::Cancelled);
        }
        let result = (|| {
            let result = selected.plugin.invoke(&mut ctx, input);
            if stopped() {
                return Err(Error::Cancelled);
            }
            if let Some(error) = ctx.fault {
                return Err(error);
            }
            let output = result?;
            bounded(&output, entry.tool.max_bytes)?;
            if !entry.output.is_valid(&output) {
                return Err(Error::Output);
            }
            if stopped() {
                return Err(Error::Cancelled);
            }
            Ok(output)
        })();
        let mut journal = live.journal.lock().unwrap_or_else(|e| e.into_inner());
        if journal.len() == 128 {
            journal.pop_front();
        }
        journal.push_back(Receipt {
            plugin: entry.id.clone(),
            version: entry.version.clone(),
            call: call.to_owned(),
            result: result.as_ref().map(|_| ()).map_err(|e| *e),
        });
        result
    }
}
