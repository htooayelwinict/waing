//! In-process admission for a single owner. The caller's durable store
//! remains authoritative for intent, settlement and crash reconciliation.
use std::{collections::HashSet, sync::Mutex};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refusal {
    Duplicate,
    Busy,
    Draining,
}

#[derive(Debug, Default)]
struct State {
    draining: bool,
    active: HashSet<String>,
}

#[derive(Debug)]
pub struct Dispatch {
    limit: usize,
    state: Mutex<State>,
}

impl Dispatch {
    pub fn new(limit: usize) -> Self {
        Self { limit, state: Mutex::default() }
    }

    pub fn reserve(&self, id: &str) -> Result<Reservation<'_>, Refusal> {
        let mut state = self.state.lock().map_err(|_| Refusal::Draining)?;
        if state.draining { return Err(Refusal::Draining); }
        if state.active.contains(id) { return Err(Refusal::Duplicate); }
        if id.is_empty() || state.active.len() >= self.limit { return Err(Refusal::Busy); }
        state.active.insert(id.to_owned());
        Ok(Reservation { dispatch: self, id: id.to_owned() })
    }

    pub fn drain(&self) {
        if let Ok(mut state) = self.state.lock() { state.draining = true; }
    }

    pub fn active(&self) -> usize {
        self.state.lock().map_or(usize::MAX, |state| state.active.len())
    }
}

#[derive(Debug)]
pub struct Reservation<'a> {
    dispatch: &'a Dispatch,
    id: String,
}

impl Reservation<'_> {
    pub fn current(&self) -> bool {
        self.dispatch.state.lock().is_ok_and(|state| !state.draining && state.active.contains(&self.id))
    }
}

impl Drop for Reservation<'_> {
    fn drop(&mut self) {
        if let Ok(mut state) = self.dispatch.state.lock() {
            state.active.remove(&self.id);
        }
    }
}
