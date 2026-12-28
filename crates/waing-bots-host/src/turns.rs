//! Per-session context receipts and in-memory conversation transitions.
use crate::session_adapter::{BotSession, Policy};
use std::collections::HashMap;
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Audience {
    Owner,
    Teammate(String),
    Other,
}
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Scope {
    pub host: String,
    pub bot: String,
    pub session: String,
    pub audience: Audience,
}
#[derive(Clone, Debug)]
pub struct Context {
    pub scope: Scope,
    pub policy: Policy,
    pub text: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Section {
    Rules,
    First,
    Soul,
    Memory,
    Topics,
    Skills,
    Recent,
    Work,
    Question,
}
/// A pre-rendered section from a scoped read. First-run rules come from the designated Home only.
pub struct Note {
    pub scope: Scope,
    pub kind: Section,
    pub text: String,
}
#[derive(Clone, Copy, PartialEq)]
pub enum Input {
    Person,
    Mail,
    Automation,
}
#[derive(Default)]
pub struct Turns {
    given: HashMap<Scope, HashMap<Section, String>>,
}
#[derive(Debug, PartialEq)]
pub enum StartError<E> {
    Disabled,
    Sdk(E),
}
impl Turns {
    /// Commit section receipts only after SDK admission. A rejected prompt must see the same updates on retry.
    pub async fn start<S: BotSession>(
        &mut self,
        session: &mut S,
        scope: &Scope,
        policy: Policy,
        input: Input,
        notes: &[Note],
        request: S::TurnRequest,
    ) -> Result<S::Receipt, StartError<S::Error>> {
        if !policy.enabled() {
            return Err(StartError::Disabled);
        }
        use Section::*;
        let seen = self.given.entry(scope.clone()).or_default();
        let mut plan: Vec<_> = notes
            .iter()
            .filter(|note| {
                note.scope == *scope
                    && !note.text.is_empty()
                    && match note.kind {
                        Question => input != Input::Automation && scope.audience == Audience::Owner,
                        First => scope.audience == Audience::Owner,
                        Work => input != Input::Mail,
                        Recent => {
                            input == Input::Person
                                && !matches!(scope.audience, Audience::Teammate(_))
                                && seen.get(&Recent) != Some(&note.text)
                        }
                        _ => seen.get(&note.kind) != Some(&note.text),
                    }
            })
            .collect();
        plan.sort_by_key(|note| note.kind);
        let text = plan
            .iter()
            .map(|note| note.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        let receipt = session
            .start(
                Context {
                    scope: scope.clone(),
                    policy,
                    text,
                },
                request,
            )
            .await
            .map_err(StartError::Sdk)?;
        for note in plan {
            seen.insert(note.kind, note.text.clone());
        }
        Ok(receipt)
    }
    pub fn rewind(&mut self, scope: &Scope) {
        if let Some(files) = self.given.get_mut(scope) {
            files.remove(&Section::Soul);
            files.remove(&Section::Memory);
        }
    }
    pub async fn resume<S: BotSession>(
        &mut self,
        session: &mut S,
        scope: &Scope,
        id: S::SessionId,
        cursor: S::Cursor,
    ) -> Result<S::EventStream, S::Error> {
        let stream = session.resume(id, cursor).await?;
        self.given.remove(scope);
        Ok(stream)
    }
}
#[derive(Clone, Default, Debug, PartialEq)]
pub struct Card<'a> {
    pub id: &'a str,
    pub sender: &'a str,
    pub images: Vec<&'a str>,
    pub hold: Option<&'a str>,
    pub steer: bool,
    pub editing: bool,
    pub connector: bool,
    pub text: &'a str,
    pub mail: bool,
    pub returned: bool,
    pub effort: Option<&'a str>,
    pub model: Option<&'a str>,
    pub mode: Option<&'a str>,
}
#[derive(Default)]
pub struct Home<'a> {
    pub id: &'a str,
    pub agent: &'a str,
    pub unread: bool,
    pub cards: Vec<Card<'a>>,
    pub accepts_mode: bool,
    pub retired: bool,
}
impl<'a> Home<'a> {
    /// Transfer the unsettled queue after the old Home stops. Edited cards and mailbox work stay behind.
    pub fn replace(&mut self, expected: &str, next: &mut Self) -> bool {
        if self.retired || self.id != expected || self.id == next.id {
            return false;
        }
        self.retired = true;
        self.cards.retain_mut(|c| {
            if c.mail || c.editing {
                return true;
            }
            if !c.connector && !next.cards.iter().any(|x| x.id == c.id) {
                if c.returned {
                    c.returned = false;
                    c.hold = Some("send_failed")
                }
                if self.agent != next.agent {
                    c.model = None;
                    c.effort = None;
                    if !next.accepts_mode {
                        c.mode = None
                    }
                }
                c.steer = false;
                next.cards.push(c.clone())
            }
            false
        });
        self.unread = false;
        true
    }
}
impl Scope {
    fn same_viewer(&self, other: &Self) -> bool {
        self.host == other.host && self.bot == other.bot && self.audience == other.audience
    }
}
#[derive(Default)]
pub struct Chats<'a> {
    homes: Vec<(Scope, &'a str)>,
}
impl<'a> Chats<'a> {
    pub fn open(&mut self, h: Scope, agent: &'a str) {
        if self.home(&h).is_none() && h.audience != Audience::Other {
            self.homes.push((h, agent))
        }
    }
    pub fn home(&self, viewer: &Scope) -> Option<(&str, &str)> {
        self.homes
            .iter()
            .find(|(h, _)| h.same_viewer(viewer))
            .map(|(h, a)| (h.session.as_str(), *a))
    }
    /// The caller verifies workspace, membership, visibility and root eligibility before adoption.
    pub fn adopt(&mut self, old: &Scope, next: Scope, agent: &'a str, eligible: bool) -> bool {
        if !eligible
            || !old.same_viewer(&next)
            || !crate::session_adapter::known_choice(agent)
            || self
                .homes
                .iter()
                .any(|(h, _)| h.host == next.host && h.session == next.session)
        {
            return false;
        }
        let Some((current, a)) = self.homes.iter_mut().find(|(h, _)| h == old) else {
            return false;
        };
        if old.audience != Audience::Owner && agent != *a {
            return false;
        }
        *current = next;
        *a = agent;
        true
    }
}
#[derive(Clone)]
pub struct Listing<'a> {
    pub scope: Scope,
    pub title: &'a str,
    pub preview: &'a str,
    pub origin: &'a str,
    pub unread: bool,
    pub group: bool,
    pub content_match: bool,
}
pub fn search<'a>(
    list: &'a [Listing],
    viewer: &Scope,
    query: &str,
    limit: usize,
) -> (Vec<&'a str>, usize) {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return (vec![], 0);
    }
    let mut hits = list.iter().filter(|x| {
        x.scope.same_viewer(viewer)
            && !x.group
            && (x.content_match
                || [x.title, x.origin, x.preview]
                    .iter()
                    .any(|s| s.to_lowercase().contains(&needle)))
    });
    let page = hits
        .by_ref()
        .take(limit)
        .map(|x| x.scope.session.as_str())
        .collect();
    (page, hits.count())
}
pub fn mark_seen(list: &mut [Listing], who: &Scope) {
    for x in list {
        if x.scope == *who {
            x.unread = false
        }
    }
}
/// Select from pre-admitted project skills, in Orca discovery order.
pub fn project_skills<'a, T>(agents: &'a [T], claude: &'a [T]) -> &'a [T] {
    if agents.is_empty() { claude } else { agents }
}
