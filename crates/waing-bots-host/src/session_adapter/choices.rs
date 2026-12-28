//! Agent-choice projection for personal hosts and embedding callers.
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Availability {
    Ready,
    Off,
    NotInstalled,
    TooOld,
    CheckFailed,
    Windows,
}

fn known(agent: &str) -> bool { agent == super::EXECUTOR || super::AGENTS.contains(&agent) }
fn unavailable(state: Availability) -> Option<&'static str> {
    match state {
        Availability::Ready => None,
        Availability::Off => Some("off"),
        Availability::NotInstalled => Some("not-installed"),
        Availability::TooOld => Some("too-old"),
        Availability::CheckFailed => Some("check-failed"),
        Availability::Windows => Some("windows"),
    }
}
fn entry(agent: &str, state: Availability) -> Value {
    match unavailable(state) {
        Some(reason) => json!({"agent":agent,"unavailable":reason}),
        None => json!({"agent":agent}),
    }
}

/// The personal host owns only the native Waing executor. A remembered
/// foreign choice remains visible but explicitly unavailable; it is never
/// probed or silently substituted.
pub fn personal(current: Option<&str>) -> Value {
    let saved = current.filter(|agent| known(agent) && *agent != super::EXECUTOR);
    let mut new_chat = vec![entry(super::EXECUTOR, Availability::Ready)];
    if let Some(agent) = saved { new_chat.insert(0, entry(agent, Availability::Off)); }
    let unavailable: BTreeMap<_, _> = super::AGENTS.iter().copied()
        .filter(|agent| *agent != super::EXECUTOR)
        .map(|agent| (agent, "off"))
        .collect();
    json!({"agents":[super::EXECUTOR],"defaultAgent":super::EXECUTOR,
        "newChatAgents":new_chat,"unavailable":unavailable})
}

/// Project an embedding host's explicit inventory. The current saved choice is
/// retained first when recognized, including an unavailable choice. Preference
/// applies only to a new chat and only when it is currently ready.
pub fn project(current: Option<&str>, preferred: Option<&str>, inventory: &[(&str, Availability)]) -> Value {
    let mut states: BTreeMap<&str, Availability> = BTreeMap::new();
    for &(agent, state) in inventory {
        if known(agent) { states.entry(agent).and_modify(|old| *old=Availability::CheckFailed).or_insert(state); }
    }
    if let Some(agent)=current.filter(|agent|known(agent)) {
        states.entry(agent).or_insert(Availability::Off);
    }
    let current = current.filter(|agent| known(agent));
    let preferred = preferred.filter(|agent| states.get(*agent) == Some(&Availability::Ready));
    let default = preferred.or_else(|| states.iter().find_map(|(&agent, state)| (*state == Availability::Ready).then_some(agent)));
    let mut seen = BTreeSet::new();
    let mut choices = Vec::new();
    if let Some(agent) = current { let state = states.get(agent).copied().unwrap_or(Availability::Off); choices.push(entry(agent,state)); seen.insert(agent); }
    for (&agent,&state) in &states {
        if seen.contains(agent) || state == Availability::NotInstalled { continue; }
        choices.push(entry(agent,state));
    }
    let unavailable: BTreeMap<_,_> = states.iter().filter_map(|(&agent,&state)| unavailable(state).map(|reason|(agent,reason))).collect();
    let agents: Vec<_> = states.iter().filter_map(|(&agent,&state)|(state == Availability::Ready).then_some(agent)).collect();
    json!({"agents":agents,"defaultAgent":default,"newChatAgents":choices,"unavailable":unavailable})
}
