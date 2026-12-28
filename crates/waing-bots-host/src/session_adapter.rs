//! Host-side admission and launch decisions. No provider lookup or live dispatch.
pub mod choices;
pub mod bound;
pub mod native;
pub mod registry;
pub mod frames;
pub mod structured;
pub mod approval;
pub mod requests;
pub mod relay;
use crate::turns::Context;
use std::cell::Cell;
use std::cmp::{Ordering, Reverse};
use std::collections::HashSet;
/// Stable across deliveries in one conversation. The host supplies the
/// current binding, independent of message text and delivery identifiers.
pub(crate) fn personal_session(
    event: &crate::ingress::Event<'_>,
    thread: &str,
    rule: Option<&str>,
) -> Option<waing_core::SessionId> {
    use sha2::{Digest, Sha256};
    let identity = serde_json::json!([
        "personal",
        event.actor,
        event.room,
        event.account,
        event.installation,
        event.device,
        thread,
        rule
    ]);
    let digest = Sha256::digest(identity.to_string());
    waing_core::SessionId::new(&format!("bots-{digest:x}")).ok()
}

/// The adapter supplies SDK types and owns the only execution path.
#[allow(async_fn_in_trait)]
pub trait BotSession {
    type SessionId;
    type Cursor;
    type Receipt;
    type EventStream;
    type TurnRequest;
    type Error;
    async fn start(
        &mut self,
        context: Context,
        request: Self::TurnRequest,
    ) -> Result<Self::Receipt, Self::Error>;
    async fn resume(
        &mut self,
        id: Self::SessionId,
        cursor: Self::Cursor,
    ) -> Result<Self::EventStream, Self::Error>;
}
#[derive(Debug, PartialEq, Eq)]
pub enum Denied {
    Disabled,
    Shutdown,
    Unavailable,
    Agent,
}
#[derive(Clone, Copy, Debug, Default)]
pub struct Policy {
    pub enabled: Option<bool>,
    pub team_blocked: bool,
}
pub enum Action {
    Manage,
    Create,
    Chat,
    Schedule,
}
impl Policy {
    pub fn enabled(self) -> bool {
        !self.team_blocked && self.enabled.unwrap_or(true)
    }
    pub fn admit(self, a: Action) -> Result<(), Denied> {
        if self.enabled() || matches!(a, Action::Manage) {
            Ok(())
        } else {
            Err(Denied::Disabled)
        }
    }
}
/// In folded preview priority order, as in bot-collapsed-preview.ts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub enum SidebarSignal {
    Attention,
    Unread,
    Working,
    #[default]
    Idle,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Row<'a> {
    pub host: &'a str,
    pub viewer: &'a str,
    pub name: &'a str,
    pub paused: bool,
    /// The hosting computer belongs to someone sharing an agent with this viewer.
    pub shared: bool,
    pub room: bool,
    pub asleep: bool,
    pub popped_out: bool,
    pub signal: SidebarSignal,
    pub created_at: u64,
    pub activity_at: u64,
}

#[derive(Debug, PartialEq)]
pub struct SidebarHost<'a> {
    pub id: &'a str,
    pub aliases: &'a [&'a str],
}

/// A merged computer counts once even if only its alias has rows. Offline rows
/// keep their host, but a shared agent never reveals its host in this picker.
pub fn sidebar_host_options<'a>(
    hosts: &'a [SidebarHost<'a>],
    rows: &[Row<'_>],
    viewer: &str,
) -> Vec<&'a SidebarHost<'a>> {
    let running: HashSet<_> = rows
        .iter()
        .filter(|r| r.viewer == viewer && !r.shared)
        .map(|r| r.host)
        .collect();
    hosts
        .iter()
        .filter(|h| running.contains(h.id) || h.aliases.iter().any(|id| running.contains(id)))
        .collect()
}

pub fn show_host_filter(count: usize, selected: Option<&[&str]>) -> bool {
    selected.is_some() || count >= 2
}

#[derive(Debug, Default, PartialEq, Eq)]
pub enum SidebarSort {
    #[default]
    Manual,
    Smart,
    Recent,
    Name,
}

#[derive(Default)]
pub struct View {
    pub sort: SidebarSort,
    pub hide_paused: bool,
    pub hide_sleeping: bool,
    pub hide_shared: bool,
    pub hide_popped_out: bool,
    /// Applied by the worker list, never to a bot or room.
    pub hide_sleeping_workers: bool,
}
impl View {
    pub fn normalize(saved: &serde_json::Value) -> Self {
        Self {
            sort: match saved["sortBy"].as_str() {
                Some("smart") => SidebarSort::Smart,
                Some("recent") => SidebarSort::Recent,
                Some("name") => SidebarSort::Name,
                _ => SidebarSort::Manual,
            },
            hide_paused: saved["hidePausedBots"] == true,
            hide_sleeping: saved["hideSleepingBots"] == true,
            hide_shared: saved["hideSharedBots"] == true,
            hide_popped_out: saved["hidePoppedOutBots"] == true,
            hide_sleeping_workers: saved["hideSleepingWorkers"] == true,
        }
    }

    pub fn active_filters(&self) -> usize {
        [
            self.hide_paused,
            self.hide_sleeping,
            self.hide_shared,
            self.hide_popped_out,
            self.hide_sleeping_workers,
        ]
        .into_iter()
        .filter(|&on| on)
        .count()
    }

    fn visible(&self, row: &Row<'_>, viewer: &str) -> bool {
        row.viewer == viewer
            && !(self.hide_popped_out && row.popped_out)
            && (row.room
                || !((self.hide_shared && row.shared)
                    || (self.hide_paused && row.paused)
                    || (self.hide_sleeping && row.asleep)))
    }

    fn sort_rows(&self, rows: &mut [&Row<'_>], compare: impl Fn(&str, &str) -> Ordering) {
        // The input is in manual order. A stable sort preserves it on ties.
        match self.sort {
            SidebarSort::Manual => {}
            SidebarSort::Name => rows.sort_by(|a, b| compare(a.name, b.name)),
            SidebarSort::Smart => {
                rows.sort_by_key(|r| (r.signal, Reverse(r.created_at.max(r.activity_at))))
            }
            SidebarSort::Recent => rows.sort_by_key(|r| Reverse(r.created_at.max(r.activity_at))),
        }
    }

    /// Project already authorized rows for the sidebar. The UI supplies its
    /// locale's base-sensitivity comparator and the selected execution IDs.
    /// Shared agents are outside the computer filter, never the viewer check.
    pub fn arrange<'a>(
        &self,
        rows: &'a [Row<'a>],
        viewer: &str,
        selected: Option<&[&str]>,
        compare: impl Fn(&str, &str) -> Ordering,
    ) -> Vec<&'a Row<'a>> {
        let mut shown: Vec<_> = rows
            .iter()
            .filter(|r| {
                self.visible(r, viewer)
                    && (r.shared || selected.is_none_or(|ids| ids.contains(&r.host)))
            })
            .collect();
        self.sort_rows(&mut shown, compare);
        shown
    }

    /// Exact host page. Without a UI locale, compare names case-insensitively.
    pub fn page<'a>(
        &self,
        rows: &'a [Row<'a>],
        host: &str,
        viewer: &str,
        offset: usize,
        limit: usize,
    ) -> Vec<&'a Row<'a>> {
        let scoped = rows
            .iter()
            .filter(|r| r.host == host && self.visible(r, viewer));
        if self.sort == SidebarSort::Manual {
            return scoped.skip(offset).take(limit).collect();
        }
        let mut shown: Vec<_> = scoped.collect();
        self.sort_rows(&mut shown, |a, b| a.to_lowercase().cmp(&b.to_lowercase()));
        shown.into_iter().skip(offset).take(limit).collect()
    }
}
/// Activity of one visible workspace, after resolving the chat and viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkerActivity {
    Waiting,
    Running,
    Finished,
}

#[derive(Debug, PartialEq, Eq)]
pub struct WorkerPage {
    /// Indices into the caller's authorized workspaces, in display order.
    pub visible: Vec<usize>,
    /// Number of new rows the next step would reveal.
    pub more: usize,
}

/// Match Orca's per-chat sidebar. Keep the active line by position so that
/// two computers can use the same workspace ID without sharing selection.
pub fn worker_page(activity: &[WorkerActivity], steps: usize, active: Option<usize>) -> WorkerPage {
    use WorkerActivity::{Finished, Running, Waiting};
    let mut order = Vec::with_capacity(activity.len());
    for rank in [Waiting, Running, Finished] {
        order.extend((0..activity.len()).filter(|&i| activity[i] == rank));
    }
    let live = activity.iter().filter(|&&state| state != Finished).count();
    let active_rank = active.and_then(|i| order.iter().position(|&j| i == j));
    let shown = |step: usize| {
        let limit = live
            .saturating_add(2)
            .saturating_add(step.saturating_mul(8));
        let kept = usize::from(active_rank.is_some_and(|i| i >= limit));
        let count = limit.min(order.len()) + kept;
        if order.len() - count == 1 {
            order.len()
        } else {
            count
        }
    };
    let count = shown(steps);
    let more = shown(steps.saturating_add(1)) - count;
    let extra = active_rank.filter(|&i| i >= count).map(|i| order[i]);
    order.truncate(count - usize::from(extra.is_some()));
    order.extend(extra);
    WorkerPage {
        visible: order,
        more,
    }
}

pub struct StructuredHost<T>(Option<T>);
impl<T> Default for StructuredHost<T> {
    fn default() -> Self {
        Self(None)
    }
}
impl<T> StructuredHost<T> {
    /// Loading can yield. Installation must be synchronous after the last shutdown check.
    pub async fn require<F: FnOnce() -> Option<T>>(
        &mut self,
        background: bool,
        stop: &Cell<bool>,
        load: impl AsyncFnOnce() -> F,
    ) -> Result<&mut T, Denied> {
        let check = || {
            if background && stop.get() {
                Err(Denied::Shutdown)
            } else {
                Ok(())
            }
        };
        check()?;
        if self.0.is_none() {
            let install = load().await;
            check()?;
            self.0 = install();
        }
        self.0.as_mut().ok_or(Denied::Unavailable)
    }
}
pub enum Chat<'a> {
    NewHome,
    Existing(&'a str),
    SharedSide(&'a str),
}
/// Select conversation metadata. This never selects an executable.
pub fn route<'a>(default: &'a str, chat: Chat<'a>, offered: &[&str]) -> Result<&'a str, Denied> {
    let agent = match chat {
        Chat::NewHome => default,
        Chat::Existing(a) => a,
        Chat::SharedSide(a) if a == default || offered.contains(&a) => a,
        _ => return Err(Denied::Agent),
    };
    known_choice(agent).then_some(agent).ok_or(Denied::Agent)
}
#[derive(Debug, PartialEq)]
pub enum FollowUp {
    Steer,
    Queue,
}
pub fn follow_up(queue: bool, steer: bool) -> FollowUp {
    if steer && !queue {
        FollowUp::Steer
    } else {
        FollowUp::Queue
    }
}
/// Reference registry at Orca 3036a454, independent of model availability.
pub const AGENTS: &[&str] = &[
    "claude",
    "codex",
    "antigravity",
    "grok",
    "opencode",
    "omp",
    "pi",
    "cursor",
    "hermes",
    "copilot",
    "opencode2",
    "kimi",
    "kiro",
    "aug",
    "goose",
    "kilo",
    "mimo-code",
    "gemini",
    "droid",
    "qwen-code",
    "cline",
    "devin",
    "codebuddy",
    "dsh",
    "qoder-cn",
];
#[derive(Default, PartialEq, Clone, Copy, Debug)]
pub struct Launch<'a> {
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
}
impl Launch<'_> {
    /// Defaults here are explicit per-agent settings, never the last interactive pick.
    pub fn seed(self, defaults: Self, background: bool) -> Self {
        if background && self.model.is_none() {
            Self {
                model: defaults.model,
                effort: self.effort.or(defaults.effort),
            }
        } else {
            self
        }
    }
}
#[derive(Default, Copy, Clone, PartialEq)]
pub struct Stamp {
    pub revision: u64,
    pub epoch: Option<u128>,
}
#[derive(Default)]
pub struct Picture<'a> {
    pub stamp: Stamp,
    pub outfit: &'a str,
    pub color: &'a str,
    pub image: Option<&'a str>,
}
impl<'a> Picture<'a> {
    pub fn choose(&mut self, outfit: &'a str, color: &'a str) {
        self.outfit = outfit;
        self.color = color;
        self.stamp.revision += 1
    }
    /// Compare the revision of an already validated image before accepting its version.
    pub fn upload(&mut self, expected: Stamp, image: &'a str) -> bool {
        if self.stamp != expected {
            return false;
        }
        self.stamp.revision += 1;
        self.image = Some(image);
        true
    }
}
/// The only runtime the SDK adapter targets, including when replaying foreign choices.
pub const EXECUTOR: &str = "waing";
pub(crate) fn known_choice(agent: &str) -> bool {
    agent == EXECUTOR || AGENTS.contains(&agent)
}

#[cfg(feature = "extensions")]
pub use crate::runner::provider::plugins::ChatPlugins;

/// A trusted embedding supplies the factory catalog and grants on every open.
/// The detached runner never reconstructs a grant from chat data.
#[cfg(feature = "extensions")]
pub struct PluginSelection<'a> {
    pub principal: &'a str,
    pub generation: u64,
    pub registry: &'a waing_extensions::Registry,
    pub names: &'a [&'a str],
    pub grants: &'a [waing_extensions::Capability],
    pub workspace: Option<([u8; 32], crate::runner::provider::plugins::WorkspaceGrant)>,
}

#[cfg(feature = "extensions")]
impl crate::Host {
    /// Construct a provider for the local owner's chat-keyed runner session.
    /// Structured sessions use a distinct, roster-derived identity.
    pub fn bind_plugin_provider(
        self: &std::sync::Arc<Self>,
        client: waing_host::openai::OpenAi,
        handle: &waing_core::Handle,
        epoch: u64,
        chat: &crate::turns::Scope,
        selection: PluginSelection<'_>,
    ) -> Result<crate::runner::provider::Provider, waing_core::Error> {
        use crate::runner::provider::Provider;
        if chat.host != "local" || !matches!(chat.audience, crate::turns::Audience::Owner)
            || selection.generation == 0 {
            return Err(waing_core::Error::Revoked);
        }
        let mut scope = waing_extensions::Scope::new(
            selection.principal, &chat.session, selection.generation,
        );
        scope.bot_chat = Some((chat.bot.clone(), chat.session.clone()));
        let workspace = selection.workspace.map(|(key, grant)| {
            scope.workspace = Some(key);
            grant
        });
        let selected = ChatPlugins::bind(self, handle, epoch, selection.registry, scope,
            selection.names, selection.grants, workspace)?;
        let mut provider = Provider::new(client);
        provider.select_plugins(Some(selected))?;
        Ok(provider)
    }
}
