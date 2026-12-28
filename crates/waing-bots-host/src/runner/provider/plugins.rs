//! Explicit, local-owner bindings for embedded runners. No durable factory discovery.
use super::{Arc, Error, Handle, Provider, Value};
use crate::{Host, session_adapter::EXECUTOR, turns::Audience};
use waing_extensions::{Capability, Registry, Scope, core::CoreTools};

pub type WorkspaceGrant = Arc<dyn Fn([u8; 32]) -> bool + Send + Sync>;
pub struct ChatPlugins {
    bot: String,
    chat: String,
    generation: u64,
    tools: CoreTools,
}
impl ChatPlugins {
    pub fn bind(
        host: &Arc<Host>,
        handle: &Handle,
        epoch: u64,
        registry: &Registry,
        scope: Scope,
        names: &[&str],
        grants: &[Capability],
        workspace: Option<WorkspaceGrant>,
    ) -> Result<Self, Error> {
        let (bot, chat) = scope.bot_chat.clone().ok_or(Error::Invalid)?;
        if chat != scope.session || scope.workspace.is_some() != workspace.is_some() {
            return Err(Error::Invalid);
        }
        let actor = crate::ipc::owner(&bot);
        let revision = host
            .bot_status(&actor)
            .map_err(|_| Error::Revoked)?
            .revision;
        let weak = Arc::downgrade(host);
        let (b, c, key, generation) =
            (bot.clone(), chat.clone(), scope.workspace, scope.generation);
        let check = move || {
            if let Some(key) = key {
                if !workspace.as_ref().is_some_and(|check| check(key)) {
                    return false;
                }
            }
            let Some(host) = weak.upgrade() else {
                return false;
            };
            host.bot_status(&actor)
                .is_ok_and(|x| x.enabled && !x.paused && x.revision == revision)
                && host.check_bot_start(&b).is_ok()
                && host
                    .chats(&b, Audience::Owner)
                    .list(true)
                    .is_ok_and(|rows| {
                        rows.iter().any(|row| {
                            row.id == c
                                && row.visible
                                && !row.retired
                                && !row.linked
                                && !row.background
                                && row.agent == EXECUTOR
                        })
                    })
        };
        if !check() {
            return Err(Error::Revoked);
        }
        let key = waing_core::SessionKey {
            id: waing_core::SessionId::new(&chat)?,
            generation,
        };
        handle.scoped_tool_lease(epoch, &scope.principal, &key)?;
        let binding = registry
            .bind(scope, names, grants)
            .map_err(|_| Error::Invalid)?;
        let tools = CoreTools::new(handle, epoch, binding)?.with_authority(check);
        if tools.definitions().is_empty() {
            return Err(Error::Revoked);
        }
        Ok(Self {
            bot,
            chat,
            generation,
            tools,
        })
    }
    pub fn tools(&self) -> &CoreTools {
        &self.tools
    }
    pub(super) fn permits(&self, handle: &Handle, epoch: u64, context: &Value) -> bool {
        context["actor"]["bot"] == self.bot
            && context["session"] == self.chat
            && context["request"]["target"] == self.bot
            && context["request"]["generation"] == self.generation
            && self.tools.bound_to(handle, epoch)
    }
}
impl Provider {
    pub fn select_plugins(&mut self, next: Option<ChatPlugins>) -> Result<(), Error> {
        if self.active.as_ref().is_some_and(|job| !job.is_finished()) {
            return Err(Error::QueueFull);
        }
        if next.is_some() && !self.supports_owner_steer() {
            return Err(Error::Invalid);
        }
        if let Some(old) = self.plugins.take() {
            old.tools.revoke()
        }
        self.plugins = next.map(Arc::new);
        Ok(())
    }
}
