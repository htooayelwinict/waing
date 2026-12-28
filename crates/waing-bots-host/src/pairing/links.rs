//! Resolve a navigation request against an authenticated machine's current
//! inventory. A link is never an instruction to create a tab or run a command.
use super::{Host,Result,Audience,owner};

#[derive(Clone,Copy,PartialEq,Eq)]
pub enum Surface { Editor, Browser, Terminal }

pub struct Tab<'a> {
    pub kind: Surface,
    pub workspace: &'a str,
    pub tab: &'a str,
    pub pane: Option<&'a str>,
}

pub struct Chat<'a> {
    pub workspace: &'a str,
    pub session: &'a str,
    pub parent: Option<&'a str>,
    pub local: bool,
}

pub struct Inventory<'a> {
    pub environment: &'a str,
    pub pairing: &'a str,
    pub bot: &'a str,
    pub chats: &'a [Chat<'a>],
    pub tabs: &'a [Tab<'a>],
}

pub enum Destination<'a> {
    Home,
    Board(u64),
    Chat { session:&'a str,workspace:&'a str,item:Option<&'a str> },
    Tab(&'a Tab<'a>),
}

pub struct Link<'a> {
    pub environment:&'a str,
    pub bot:&'a str,
    pub board_item:Option<u64>,
    pub session:Option<&'a str>,
    pub timeline_item:Option<&'a str>,
    pub tab:Option<Tab<'a>>,
}

fn valid(s:&str) -> bool {
    !s.is_empty() && s.len()<=128 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b))
}

impl Host {
    /// The caller supplies a live inventory scoped to the authenticated Bot,
    /// including only tabs and chats the owner may see. The root session is
    /// resolved from the stored conversation, never from the incoming link.
    pub fn resolve_paired_link<'a>(&self,a:&Audience,inventory:&'a Inventory<'a>,
        link:&'a Link<'a>,root:Option<&str>) -> Result<Destination<'a>> {
        owner(a)?;
        let denied=|| crate::fault("access_denied");
        if link.environment!=inventory.environment || link.bot!=inventory.bot || !valid(link.bot) ||
            link.session.is_some_and(|s| !valid(s)) ||
            link.timeline_item.is_some_and(|s| link.session.is_none() || s.is_empty() ||
                s.len()>128 || !s.bytes().all(|b| b.is_ascii_graphic())) {
            return Err(denied());
        }
        self.lifecycle(|t| {
            super::roster_schema(t)?;
            let allowed:bool=t.query_row("SELECT EXISTS(SELECT 1 FROM roster_targets m
                JOIN rosters r ON m.server=r.server AND r.pairing=m.pairing
                JOIN json_each(r.bots) b WHERE m.server=? AND m.pairing=? AND m.reached=? AND b.value=?)",
                rusqlite::params![inventory.environment,inventory.pairing,self.instance,link.bot],
                |row| row.get(0)).map_err(super::db)?;
            if allowed { Ok(()) } else { Err(denied()) }
        })?;
        if let Some(n)=link.board_item {
            if !(1..=9_999_999_999).contains(&n) { return Err(denied()); }
            return Ok(Destination::Board(n));
        }
        if let Some(target)=&link.tab {
            if target.tab.is_empty() || target.workspace.is_empty() ||
                target.pane.is_some_and(|s| s.is_empty() || target.kind!=Surface::Terminal) {
                return Err(denied());
            }
            let mut found=inventory.tabs.iter().filter(|tab| tab.kind==target.kind &&
                tab.workspace==target.workspace && tab.tab==target.tab && tab.pane==target.pane);
            let tab=found.next().ok_or_else(denied)?;
            if found.next().is_some() { return Err(denied()); }
            return Ok(Destination::Tab(tab));
        }
        let Some(root)=root else { return Ok(Destination::Home); };
        let mut roots=inventory.chats.iter().filter(|s| s.session==root && s.parent.is_none());
        let Some(parent)=roots.next() else { return Ok(Destination::Home); };
        if roots.next().is_some() { return Err(denied()); }
        let mut children=inventory.chats.iter().filter(|s| s.parent==Some(root) && s.local &&
            !s.workspace.is_empty() && Some(s.session)==link.session);
        let selected=children.next().unwrap_or(parent);
        if children.next().is_some() { return Err(denied()); }
        Ok(Destination::Chat { session:selected.session,workspace:selected.workspace,
            item:link.timeline_item.filter(|_| link.session==Some(selected.session)) })
    }
}
