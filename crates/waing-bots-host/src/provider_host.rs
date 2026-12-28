//! One provider account on a locked Bots profile. The launcher supplies one
//! bounded JSON document over stdin. Credentials never go into argv or the profile.
use crate::{
    Result,
    bridge::{Binding, Bridge, StepError},
    fault,
    telegram_host::{OpenAiAgent, Pacing},
};
use waing_bots_transport::{Origin, Provider, github, linear, slack, discord, lark};
use serde_json::Value;
use std::{
    io::Read,
    path::Path,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use waing_host::openai::OpenAi;
pub mod slack_actions;

fn invalid() -> waing_bots_wire::Fault {
    fault("invalid_config")
}
fn text<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or_else(invalid)
}
fn port(v: &Value) -> Result<Option<u16>> {
    v.get("loopback")
        .map(|p| {
            p.as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|p| *p > 0)
                .ok_or_else(invalid)
        })
        .transpose()
}
pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as i64
}
pub fn serve(root: &Path) -> Result<()> {
    const LIMIT: u64 = 1 << 20;
    let mut input = vec![];
    std::io::stdin()
        .lock()
        .take(LIMIT + 1)
        .read_to_end(&mut input)
        .map_err(|_| invalid())?;
    if input.len() as u64 > LIMIT {
        return Err(invalid());
    }
    let config: Value = serde_json::from_slice(&input).map_err(|_| invalid())?;
    drop(input);
    run(crate::open(root)?, &config)
}

pub fn run(host: crate::Host, config: &Value) -> Result<()> {
    let p = &config["provider"];
    let m = &config["model"];
    let model = match port(m)? {
        Some(port) => OpenAi::loopback(text(m, "name")?, port),
        None => OpenAi::new(text(m, "name")?, text(m, "api_key")?),
    }
    .map_err(|_| invalid())?;
    let mut agent = OpenAiAgent::for_host(model, &host)?;
    let people = config["people"]
        .as_object()
        .filter(|o| !o.is_empty())
        .ok_or_else(invalid)?
        .iter()
        .map(|(id, person)| {
            let person = person
                .as_str()
                .filter(|s| !s.trim().is_empty() && !id.trim().is_empty())
                .ok_or_else(invalid)?;
            Ok((id.clone(), person.into()))
        })
        .collect::<Result<Vec<_>>>()?;
    let binding = Binding {
        room: text(config, "room")?.into(),
        bot: text(config, "bot")?.into(),
        host: text(config, "host")?.into(),
        device: text(config, "device")?.into(),
        people,
    };
    let token = text(p, "token")?;
    let local = port(p)?.map(Origin::Loopback);
    let interval = Duration::from_secs(config["poll_seconds"].as_u64().unwrap_or(60).clamp(1, 300));
    match text(p, "kind")? {
        "lark" => {
            let endpoint=match text(p,"region")? {
                "feishu"=>lark::FEISHU, "lark"=>lark::LARK, _=>return Err(invalid()),
            };
            let ids:Vec<_>=binding.people.iter().map(|(id,_)|id.as_str()).collect();
            let provider=lark::Lark::new(text(p,"app_id")?,token,text(p,"tenant")?,&ids,
                local.unwrap_or(endpoint)).and_then(|c| c.with_bot_open_id(p["bot_open_id"].as_str()?))
                .ok_or_else(invalid)?;
            crate::ipc::lark::configure(&host,&binding.bot,p)?;
            crate::ipc::lark::principals(&host,&binding.bot,provider.account(),&binding.people)?;
            pump(Bridge::new(host,provider,binding,vec![],now())?,&mut agent,Duration::ZERO)
        }
        "slack" => {
            let ids:Vec<_>=binding.people.iter().map(|(id,_)|id.as_str()).collect();
            let grant=slack_actions::Search::configured(p,text(p,"app_id")?,text(p,"team_id")?,&ids)?;
            if grant.is_some() && local.is_some(){return Err(invalid());}
            let search=match grant {
                Some(grant)=>Some((grant,slack::Slack::new(text(p,"app_token")?,token,text(p,"app_id")?,
                    text(p,"team_id")?,text(p,"bot_id")?,&ids,slack::OFFICIAL).ok_or_else(invalid)?)),
                None=>None,
            };
            let mut provider=slack::Slack::new(text(p,"app_token")?,token,text(p,"app_id")?,
                text(p,"team_id")?,text(p,"bot_id")?,&ids,local.unwrap_or(slack::OFFICIAL))
                .ok_or_else(invalid)?;
            host.check_bot_start(&binding.bot)?;
            provider.verify_account().map_err(|_|fault("provider_unverified"))?;
            crate::ipc::slack::configure(&host,&binding.bot,p,&binding.people)?;
            let mut bridge=Bridge::new(host,provider,binding,vec![],now())?;
            bridge.slack_search=search;
            pump(bridge,&mut agent,Duration::ZERO)
        }
        "discord" => {
            let ids:Vec<_>=binding.people.iter().map(|(id,_)|id.as_str()).collect();
            let guild=p.get("guild").map(|v| v.as_str().ok_or_else(invalid)).transpose()?;
            let mut provider=discord::Discord::new(token,text(p,"bot_id")?,guild,text(p,"channel")?,
                &ids,local.unwrap_or(discord::OFFICIAL)).ok_or_else(invalid)?;
            crate::ipc::discord::configure(&host,&binding.bot,p)?;
            crate::ipc::discord::bind(&host,&binding.bot,&mut provider,&binding.people)?;
            pump(Bridge::new(host,provider,binding,vec![],now())?,&mut agent,Duration::ZERO)
        }
        "github" => {
            let actors = binding
                .people
                .iter()
                .map(|(id, _)| {
                    id.parse::<u64>()
                        .ok()
                        .filter(|n| *n > 0 && n.to_string() == *id)
                        .ok_or_else(invalid)
                })
                .collect::<Result<Vec<_>>>()?;
            let rule=PrWatch::read(p,&actors)?;
            let github = github::GitHub::new(
                token,
                local.unwrap_or(github::OFFICIAL),
                text(p, "repo")?,
                p["repo_id"].as_u64().ok_or_else(invalid)?,
                &actors,
            )
            .ok_or_else(invalid)?;
            crate::ipc::trackers::configure(&host,&binding.bot,p,&binding.people)?;
            let active = crate::ipc::trackers::send_guard(&host, &binding.bot, &github);
            pump(
                Bridge::new(host, github.with_review_threads().with_open_filter(move |id|rule.accepts(id)).with_send_scope(active), binding, vec![], now())?,
                &mut agent,
                interval,
            )
        }
        "linear" => {
            let author = text(p, "author")?;
            if !binding.people.iter().any(|(id, _)| id == author) {
                return Err(invalid());
            }
            let linear = linear::Linear::new(
                token,
                text(p, "workspace")?,
                text(p, "issue")?,
                author,
                local.unwrap_or(linear::OFFICIAL),
            )
            .ok_or_else(invalid)?;
            let selection=|k:&str|p.get(k).map(|v|v.as_str().ok_or_else(invalid)).transpose();
            let linear=linear.with_selection(selection("team_id")?,selection("project_id")?).ok_or_else(invalid)?;
            let linear=linear_watch(p,linear)?;
            crate::ipc::trackers::configure(&host,&binding.bot,p,&binding.people)?;
            let active = crate::ipc::trackers::send_guard(&host, &binding.bot, &linear);
            pump(
                Bridge::new(host, linear.with_send_scope(active), binding, vec![], now())?,
                &mut agent,
                interval,
            )
        }
        _ => Err(invalid()),
    }
}

struct PrWatch {
    owner:Option<u64>,
    from_owner:bool,
    from:Vec<String>,
    except:Vec<String>,
}

impl PrWatch {
    fn read(config:&Value,actors:&[u64])->Result<Self>{
        fn id(v:&Value)->Result<u64>{
            let n=v.as_u64().or_else(||v.as_str()?.parse().ok()).filter(|n|*n>0).ok_or_else(invalid)?;
            if v.as_str().is_some_and(|s|s!=n.to_string()){return Err(invalid());}
            Ok(n)
        }
        let owner=config.get("user_id").map(id).transpose()?;
        let rule=&config["pr_opened"];
        if config.get("pr_opened").is_some() && rule.as_object().is_none_or(|m|
            m.keys().any(|k|!matches!(k.as_str(),"fromOwner"|"from"|"except"))){return Err(invalid());}
        let from_owner=rule.get("fromOwner").map(|v|v.as_bool().ok_or_else(invalid)).transpose()?.unwrap_or(false);
        if from_owner && owner.is_none_or(|n|!actors.contains(&n)){return Err(invalid());}
        let people=|field:&str|->Result<Vec<String>>{
            let Some(v)=rule.get(field) else{return Ok(vec![])};
            let mut out=vec![];
            for entry in v.as_array().filter(|a|!a.is_empty() && a.len()<=actors.len()).ok_or_else(invalid)? {
                let n=id(entry)?;
                let key=n.to_string();
                if !actors.contains(&n) || out.contains(&key){return Err(invalid());}
                out.push(key);
            }
            Ok(out)
        };
        Ok(Self{owner,from_owner,from:people("from")?,except:people("except")?})
    }

    fn accepts(&self,id:u64)->bool {
        let from:Vec<_>=self.from.iter().map(String::as_str).collect();
        let except:Vec<_>=self.except.iter().map(String::as_str).collect();
        crate::ingress::pr_opened(&id.to_string(),self.owner==Some(id),self.from_owner,&from,&except)
    }
}

fn linear_watch(config:&Value,client:linear::Linear)->Result<linear::Linear>{
    let Some(raw)=config.get("issue_events") else{return Ok(client)};
    let events=raw.as_array().filter(|events|(1..=2).contains(&events.len()))
        .ok_or_else(invalid)?.iter().map(|v|v.as_str().ok_or_else(invalid)).collect::<Result<Vec<_>>>()?;
    client.with_issue_events(&events).ok_or_else(invalid)
}

fn pump<P: Provider>(
    mut bridge: Bridge<P>,
    agent: &mut OpenAiAgent,
    interval: Duration,
) -> Result<()> {
    bridge.recover()?;
    let mut pacing = Pacing::new(Instant::now());
    let mut next = Instant::now();
    loop {
        // Held work remains eligible even when reads are throttled or offline.
        bridge.tick(agent, now())?;
        let time = Instant::now();
        if time >= next && pacing.poll_due(time) {
            let result = bridge.step(agent, now(), Duration::from_secs(25));
            if let Err(StepError::Host(code)) = &result {
                eprintln!("delivery: {code}");
            }
            let time = Instant::now();
            if let Some(stop) = pacing.after(&result, time) {
                return Err(stop);
            }
            if result.is_ok() {
                next = time + interval;
            }
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn issue_watch_is_opt_in_and_does_not_infer_owner_identity() {
        let read=|p:Value|linear_watch(&p,linear::Linear::new("fixture","workspace-1","issue-1","user-1",
            Origin::Loopback(1)).unwrap());
        assert!(read(json!({})).is_ok());
        assert!(read(json!({"issue_events":["issue_moved","issue_created"]})).is_ok());
        for events in [json!(null),json!([]),json!([false]),json!(["assigned"]),
            json!(["mentioned"]),json!(["issue_created","issue_created"])] {
            assert!(read(json!({"issue_events":events})).is_err());
        }
    }
}

#[test]
fn only_explicit_owner_openings_can_trigger_a_linked_watch() {
    use serde_json::json;
    let actors=[100,101];
    let policy=|p:Value|PrWatch::read(&p,&actors);
    let legacy=policy(json!({})).unwrap();
    assert!(legacy.accepts(100));
    let regular=policy(json!({"user_id":"100"})).unwrap();
    assert!(!regular.accepts(100));
    assert!(regular.accepts(101));
    let owner=policy(json!({"user_id":100,"pr_opened":{"fromOwner":true}})).unwrap();
    assert!(owner.accepts(100));
    assert!(!owner.accepts(101));
    let except=policy(json!({"user_id":100,"pr_opened":{"fromOwner":true,"from":[101],"except":[100]}})).unwrap();
    assert!(!except.accepts(100));
    assert!(except.accepts(101));
    for invalid in [
        json!({"pr_opened":{"fromOwner":true}}),
        json!({"user_id":100,"pr_opened":{"fromOwner":"true"}}),
        json!({"user_id":100,"pr_opened":{"from":[102]}}),
        json!({"user_id":100,"pr_opened":{"from":["0100"]}}),
        json!({"user_id":100,"pr_opened":{"owner":true}}),
    ] { assert!(policy(invalid).is_err()); }
}
