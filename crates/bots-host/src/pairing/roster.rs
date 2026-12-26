//! Paired server reads. A server never recursively asks its own peers.
//! Only the authenticated pairing layer may provide the inventory.
use super::{Host,Result,Roster,Audience,owner};
use serde_json::{Value,json};
use std::{collections::HashSet,time::Duration};

#[derive(Clone,Eq,PartialEq)]
pub struct Server {
    pub environment: String,
    pub name: String,
    pub pairing: String,
}

pub trait PairedServers: Sync {
    fn list(&self) -> Result<Vec<Server>>;
    /// Verify both machine and pairing, then request bots.roster with
    /// withoutChats=true and allComputers absent. Honor the supplied deadline.
    fn local_roster(&self, server:&Server,timeout:Duration) -> Result<Value>;
}

fn selector<'a>(server:&'a Server,all:&[Server]) -> &'a str {
    let name=server.name.as_str();
    if name.is_empty() || name.trim()!=name ||
        name.chars().any(|c| c.is_control() || matches!(c,'\u{2028}'|'\u{2029}'|'\''|'\\'|'`')) ||
        all.iter().any(|s| s.environment!=server.environment && (s.name==name || s.environment==name)) {
        &server.environment
    } else { name }
}

fn visible(value:&str) -> bool {
    !value.trim().is_empty() && value.len()<=256 && !value.chars().any(char::is_control)
}

fn entry(row:&Value,server:&Value) -> Option<Value> {
    let id=row["id"].as_str().filter(|s| visible(s))?;
    let name=row["name"].as_str().filter(|s| visible(s))?;
    let agent=row["agent"].as_str().filter(|s| crate::session_adapter::AGENTS.contains(s))?;
    let paused=row["paused"].as_bool()?;
    let specialty=row.get("specialty")?;
    if !specialty.is_null() && !specialty.is_string() { return None; }
    let linked=row["linked"].as_array()?;
    if !linked.iter().all(Value::is_string) { return None; }
    Some(json!({"id":id,"name":name,"agent":agent,"paused":paused,"specialty":specialty,
        "linked":linked,"server":server}))
}

impl Host {
    /// Return fresh answers only. A stale cache remains available to the
    /// offline owner view under the exact same pairing, never as authority.
    pub fn refresh_paired_rosters(&self,a:&Audience,source:&dyn PairedServers,
        only:Option<&[&str]>) -> Result<Vec<Value>> {
        self.read_paired_rosters(a,source,only,|read,complete|self.remember_rosters(read,complete))
    }

    pub(crate) fn read_paired_rosters(&self,a:&Audience,source:&dyn PairedServers,
        only:Option<&[&str]>, publish:impl FnOnce(&[Roster<'_>],bool)->Result<()>) -> Result<Vec<Value>> {
        owner(a)?;
        self.with_recovery("paired-roster-refresh",|| {
            let all=source.list()?;
            let mut seen=HashSet::new();
            if all.iter().any(|s| !visible(&s.environment) || !visible(&s.pairing) ||
                !seen.insert(s.environment.as_str())) { return Err(crate::fault("invalid_request")); }
            let selected=all.iter().filter(|s| only.is_none_or(|ids| ids.contains(&s.environment.as_str())))
                .collect::<Vec<_>>();
            let mut answers=Vec::new();
            for batch in selected.chunks(4) {
                std::thread::scope(|scope| {
                    let mut jobs=Vec::new();
                    for &server in batch {
                        jobs.push(std::thread::Builder::new().spawn_scoped(scope,move ||
                            source.local_roster(server,Duration::from_secs(4)).ok()));
                    }
                    for job in jobs {
                        answers.push(job.ok().and_then(|j| j.join().ok()).flatten());
                    }
                });
            }
            // A late response from a removed or replaced pairing is discarded.
            if source.list()?!=all { return Err(crate::fault("stale_revision")); }
            let mut saved=Vec::new();
            let mut output=Vec::new();
            for (server,answer) in selected.into_iter().zip(answers) {
                let descriptor=json!({"name":server.name,"on":selector(server,&all)});
                let mut row=json!({"environmentId":server.environment,"server":descriptor});
                let bots=if let Some(values)=answer.as_ref().and_then(|v| v["bots"].as_array()) {
                    let entries=values.iter().filter_map(|v| entry(v,&descriptor)).collect::<Vec<_>>();
                    let ids=entries.iter().filter_map(|v| v["id"].as_str().map(str::to_owned)).collect();
                    row["bots"]=Value::Array(entries);
                    Some(ids)
                } else {
                    row["unreachable"]=json!(true);
                    None
                };
                saved.push(Roster { server:&server.environment,pairing:&server.pairing,bots });
                output.push(row);
            }
            publish(&saved,only.is_none())?;
            Ok(output)
        })
    }
}
