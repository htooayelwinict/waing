//! Host-published structured chat availability. Reading this catalog cannot
//! start a provider or search PATH. Version policy follows Orca 3036a454.
use super::{AGENTS,EXECUTOR,bound::Registry,choices::{self,Availability},structured::Endpoint};
use std::{collections::BTreeMap,sync::RwLock};

#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Backend { Waing, Claude, Codex, Pi, Acp }

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{identity::BotLaunch,session_adapter::structured::Endpoint};
    use waing_core::{SessionId,SessionKey};

    fn endpoint(agent:&str,image_budget:usize,live_steering:bool,cancellation:bool)->Endpoint {
        Endpoint {
            key:SessionKey {id:SessionId::new("provider").unwrap(),generation:1},
            launch:BotLaunch {agent:agent.into(),..BotLaunch::default()},
            provider_session:"provider".into(),
            generation:1,
            image_budget,
            max_line_bytes:1,
            live_steering,
            cancellation,
        }
    }

    #[test]
    fn controls_follow_host_advertised_endpoint_capabilities() {
        assert_eq!(supported_controls("codex",&endpoint("codex",1,true,true)),Some(vec![
            Control::Prompt,Control::InlineImages,Control::Steer,Control::Cancel,
        ]));
        assert_eq!(supported_controls("codex",&endpoint("codex",0,false,false)),
            Some(vec![Control::Prompt]));
    }

    #[test]
    fn controls_reject_mismatched_or_native_endpoints() {
        assert_eq!(supported_controls("codex",&endpoint("pi",1,true,true)),None);
        assert_eq!(supported_controls(EXECUTOR,&endpoint(EXECUTOR,1,true,true)),None);
    }

    #[test]
    fn version_admission_rejects_missing_or_prerelease_floor() {
        let missing=Advertisement {agent:"antigravity",backend:Backend::Acp,state:Availability::Ready,
            release:None,prerelease:false};
        let prerelease=Advertisement {agent:"antigravity",backend:Backend::Acp,state:Availability::Ready,
            release:Some([1,5,5]),prerelease:true};
        assert_eq!(missing.status(),Availability::CheckFailed);
        assert_eq!(prerelease.status(),Availability::TooOld);
    }
}

pub fn backend(agent:&str)->Option<Backend> {
    Some(match agent {
        EXECUTOR=>Backend::Waing,
        "claude"=>Backend::Claude,
        "codex"=>Backend::Codex,
        "pi"=>Backend::Pi,
        other if AGENTS.contains(&other)=>Backend::Acp,
        _=>return None,
    })
}

/// Controls are reported only from the host-advertised endpoint that belongs
/// to this agent. They describe the already-bound transport and never imply
/// that an inventory entry is installed, ready, or launchable.
#[derive(Clone,Copy,Debug,PartialEq,Eq)]
pub enum Control { Prompt, InlineImages, Steer, Cancel }

pub fn supported_controls(agent:&str,endpoint:&Endpoint)->Option<Vec<Control>> {
    let backend=backend(agent)?;
    if backend==Backend::Waing || endpoint.launch.agent!=agent {return None;}
    let mut controls=vec![Control::Prompt];
    if endpoint.image_budget>0 {controls.push(Control::InlineImages);}
    if endpoint.live_steering {controls.push(Control::Steer);}
    if endpoint.cancellation {controls.push(Control::Cancel);}
    Some(controls)
}

pub fn minimum_version(agent:&str,major:u32)->Option<[u32;3]> {
    Some(match agent {
        "antigravity"=>[1,5,5],
        "opencode" if major<2=>[1,18,31],
        "opencode"|"opencode2"=>[2,0,14],
        "omp"=>[17,0,5],
        "cursor" if (2..2000).contains(&major)=>[2,0,13],
        "cursor"=>[2026,10,21],
        "hermes"=>[0,23,0],
        "copilot"=>[1,0,88],
        "kimi"=>[2,5,0],
        "kiro"=>[3,1,0],
        "aug"=>[1,2,0],
        "goose"=>[1,42,0],
        "gemini"=>[0,68,0],
        "droid"=>[0,236,0],
        "qwen-code"=>[0,16,0],
        "cline"=>[3,0,66],
        "devin"=>[3000,14,30821],
        "codebuddy"=>[2,121,0],
        "dsh"=>[0,2,0],
        _=>return None,
    })
}

/// Host discovery supplies a parsed release, independently of model and
/// permission selection. A launch floor cannot authorize automatic approval.
pub struct Advertisement<'a> {
    pub agent:&'a str,
    pub backend:Backend,
    pub state:Availability,
    pub release:Option<[u32;3]>,
    pub prerelease:bool,
}

impl Advertisement<'_> {
    fn status(&self)->Availability {
        if backend(self.agent)!=Some(self.backend) {return Availability::Off;}
        if self.state!=Availability::Ready {return self.state;}
        let major=self.release.map_or(0,|v|v[0]);
        let Some(floor)=minimum_version(self.agent,major) else {return self.state};
        let Some(version)=self.release else {return Availability::CheckFailed};
        if version<floor || version==floor && self.prerelease {
            Availability::TooOld
        } else {Availability::Ready}
    }
}

#[derive(Default)]
struct Snapshot {
    revision:u64,
    states:BTreeMap<String,Availability>,
}

#[derive(Default)]
pub struct Inventory(RwLock<Snapshot>);
impl Inventory {
    /// Replace the whole inventory. Out-of-order frames and ambiguous
    /// duplicate providers must not revive an older ready adapter.
    pub fn publish(&self,revision:u64,rows:&[Advertisement<'_>])->bool {
        if rows.len()>128 {return false;}
        let Ok(mut current)=self.0.write() else {return false};
        if revision<=current.revision {return false;}
        let mut next=Snapshot {revision,..Snapshot::default()};
        for row in rows {
            if backend(row.agent).is_none() {continue;}
            next.states.entry(row.agent.to_owned())
                .and_modify(|state|*state=Availability::CheckFailed).or_insert_with(||row.status());
        }
        *current=next;
        true
    }

    pub fn choices(&self,current:Option<&str>,preferred:Option<&str>)->serde_json::Value {
        let Ok(snapshot)=self.0.read() else {return choices::project(current,None,&[])};
        let rows=snapshot.states.iter().map(|(key,value)|(key.as_str(),*value)).collect::<Vec<_>>();
        choices::project(current,preferred,&rows)
    }
}
impl Registry for Inventory {
    fn revision(&self)->u64 { self.0.read().map_or(0,|v|v.revision) }
    fn availability(&self,agent:&str)->Availability {
        self.0.read().ok().and_then(|v|v.states.get(agent).copied()).unwrap_or(Availability::Off)
    }
}
