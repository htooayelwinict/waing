//! Identity operations for the authenticated local owner. No arbitrary file
//! paths, runner selection, network service or model access cross this panel.
use crate::{
    Host, Result, fault,
    identity::{self, BotLaunch, BotPicture, PictureStamp},
    session_adapter::EXECUTOR,
    turns::{Audience, Scope},
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub(crate) mod transfer;
pub(crate) mod projects;
#[cfg(test)]
use projects::SkillProjectRegistration;
#[cfg(test)]
mod transfer_cases;
#[cfg(test)]
mod look_cases;
#[cfg(test)]
mod projects_cases;

fn decode(png:&str)->Result<Vec<u8>> {
            let block = json!({"type":"image","mime_type":"image/png","data":png});
            let image = waing_core::media::Image::parse(&block, 2 * 1024 * 1024)
                .filter(|image| image.payload() == block["data"].as_str().unwrap_or_default())
                .ok_or_else(|| fault("bot_avatar_invalid"))?;
            Ok(image.decoded())
}

fn picture(p: &BotPicture) -> Value {
    json!({"avatar":p.avatar,"outfit":p.outfit,"color":p.color,
        "avatarEpoch":p.stamp.epoch,"avatarRevision":p.stamp.revision})
}

fn launch(settings: &BotLaunch) -> Value {
    json!({"agent":settings.agent,"model":settings.model,"effort":settings.effort,
        "fastMode":settings.fast_mode,"serviceTier":settings.service_tier,
        "template":settings.template,"skills":settings.skills,"projects":settings.projects})
}

// Project paths stay in the per-host registry. The panel can select opaque
// registered IDs, never provide a filesystem root or receive one in response.
fn skill_projects(host: &Host, ids: &[&str]) -> Result<Value> {
    let projects = host.scan_skill_projects(ids)?;
    Ok(json!({"projects":projects.into_iter().map(|project| json!({
        "repoId":project.repo_id,"name":project.name,"status":project.status,
        "skills":project.skills.into_iter().map(|skill| json!({
            "name":skill.name,"description":super::visible_text(&skill.description)
        })).collect::<Vec<_>>()
    })).collect::<Vec<_>>() }))
}

fn stamp(request: &Value, revision: &str, epoch: &str) -> Result<Option<PictureStamp>> {
    if request.get(revision).is_none() && request.get(epoch).is_none() {
        return Ok(None);
    }
    let invalid = || fault("invalid_request");
    let revision = request[revision].as_i64().filter(|r| *r >= 0).ok_or_else(invalid)?;
    let epoch = request[epoch].as_str().filter(|s| s.len() == 32 &&
        s.bytes().all(|b| b.is_ascii_hexdigit())).ok_or_else(invalid)?;
    Ok(Some(PictureStamp { revision, epoch:epoch.to_owned() }))
}

// Use the standard PNG alphabet used by BotAvatarRead, not URL-safe tokens.
fn encode_png(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let mut group = [0; 4];
        group[1..=chunk.len()].copy_from_slice(chunk);
        let bits = u32::from_be_bytes(group);
        for index in 0..4 {
            encoded.push(if index <= chunk.len() {
                ALPHABET[((bits >> (18 - 6 * index)) & 63) as usize] as char
            } else {
                '='
            });
        }
    }
    encoded
}

pub(super) fn handle(host: &Host, q: &Value) -> Result<Value> {
    let invalid = || fault("invalid_request");
    let bot = q["bot"].as_str().ok_or_else(invalid)?;
    let request = &q["request"];
    let fields = request.as_object().ok_or_else(invalid)?;
    let action = request["action"].as_str().ok_or_else(invalid)?;
    let keys: &[&str] = match action {
        "read" | "agentChoices" | "templates.suggest" | "skills" => &[],
        "skillProjects.scan" => &["projects"],
        "look" => &["avatar","outfit","color","lookAtRevision","lookAtEpoch"],
        "avatar.read" => &["catalogRevision","catalogEpoch"],
        "avatar.uploadPart" => &["png","transfer","offset","total","expectedAvatarRevision","expectedAvatarEpoch"],
        "avatar.readPart" => &["offset","avatarRevision","avatarEpoch"],
        "avatar.upload" => &["png","expectedAvatarRevision","expectedAvatarEpoch"],
        "avatar.slackIcon.wanted" => &["look"],
        "avatar.slackIcon.upload" => &["look","png"],
        "avatar.slackIcon.uploadPart" => &["look","png","transfer","offset","total"],
        "setup" => &["session","agent","model","options"],
        _ => return Err(invalid()),
    };
    if fields.keys().any(|k| k != "action" && !keys.contains(&k.as_str())) {
        return Err(invalid());
    }
    let text = |key: &str| request[key].as_str().ok_or_else(invalid);
    let optional = |key: &str| match fields.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value.as_str().map(Some).ok_or_else(invalid),
    };
    let projects = match fields.get("projects") {
        None => Vec::new(),
        Some(Value::Array(values)) if values.len() <= projects::MAX_SKILL_PROJECTS => values.iter()
            .map(|value| value.as_str().ok_or_else(invalid)).collect::<Result<Vec<_>>>()?,
        _ => return Err(invalid()),
    };
    host.bot_status(&super::owner(bot))?;
    let data = match action {
        "agentChoices" => {
            let launch=host.configured_bot_launch(bot)?;
            crate::session_adapter::choices::personal(launch.as_ref().map(|l|l.agent.as_str()))
        },
        "read" => {
            let defaults = host.configured_bot_launch(bot)?.unwrap_or_else(|| BotLaunch {
                agent: EXECUTOR.into(), ..BotLaunch::default()
            });
            json!({"launch":launch(&defaults),"picture":picture(&host.picture(bot)?)})
        }
        "setup" => {
            let agent = text("agent")?;
            if agent != EXECUTOR {
                return Err(fault("unsupported_agent"));
            }
            let options: BTreeMap<String,String> = match fields.get("options") {
                None => BTreeMap::new(),
                Some(value) => serde_json::from_value(value.clone()).map_err(|_| invalid())?,
            };
            let defaults = BotLaunch::from_choices(agent, optional("model")?, &options)?;
            let scope = Scope { bot:bot.into(), host:"local".into(), audience:Audience::Owner,
                session:text("session")?.to_owned() };
            host.with_recovery(&format!("launch:{bot}"), || {
                host.update_bot_setup(&scope, &defaults)?;
                Ok(launch(&host.bot_launch(bot)?))
            })?
        }
        "look" => host.with_recovery(&format!("picture:{bot}"), || {
            if !["avatar", "outfit", "color"].iter().any(|key| fields.contains_key(*key))
                || fields.get("avatar").is_some_and(Value::is_null)
            {
                return Err(invalid());
            }
            let look_at = stamp(request, "lookAtRevision", "lookAtEpoch")?;
            let prior = host.picture(bot)?;
            let outfit = if fields.contains_key("outfit") { optional("outfit")? } else { prior.outfit.as_deref() };
            let color = if fields.contains_key("color") { optional("color")? } else { prior.color.as_deref() };
            Ok(picture(&host.set_picture(bot, optional("avatar")?, outfit, color, look_at.as_ref())?))
        })?,
        "avatar.read" => match stamp(request,"catalogRevision","catalogEpoch")? {
            Some(seen) => {
                let anchor = host.generation_stamp(bot, &seen)?;
                json!({"avatarRevision":anchor.revision,"avatarEpoch":anchor.epoch})
            }
            None => {
                let saved = host.picture(bot)?;
                if saved.png.as_ref().is_some_and(|p| p.len().div_ceil(3) * 4 + 128 > waing_bots_wire::MAX_BODY) {
                    return Err(fault("frame_too_large"));
                }
                json!({"png":saved.png.as_deref().map(encode_png)})
            }
        },
        "avatar.uploadPart"|"avatar.slackIcon.uploadPart"=>transfer::upload(host,bot,request)?,
        "avatar.readPart"=>transfer::read(host,bot,request)?,
        "avatar.upload" => {
            let seen = stamp(request, "expectedAvatarRevision", "expectedAvatarEpoch")?;
            let bytes=decode(text("png")?)?;
            host.with_recovery(&format!("picture:{bot}"), || {
                Ok(picture(&host.upload_picture(bot, seen.as_ref(), &bytes)?))
            })?
        }
        "avatar.slackIcon.upload" => {
            let look=text("look")?;
            if !(1..=120).contains(&look.encode_utf16().count()) {return Err(invalid());}
            let bytes=decode(text("png")?)?;
            json!({"stored":host.store_icon(bot,look,&bytes,identity::icon::whole)?})
        }
        "avatar.slackIcon.wanted" => {
            let look = text("look")?;
            if !(1..=120).contains(&look.encode_utf16().count()) {
                return Err(invalid());
            }
            let check = host.icon_wanted(bot, look)?;
            json!({"current":check.current,"wanted":check.wanted})
        }
        "skills" => {
            let skills = host.own_skill_view(bot)?;
            let summary = |skill: &identity::OwnSkill| json!({"name":skill.name,
                "description":super::visible_text(&skill.description),"loadedBy":skill.loaded_by});
            json!({"skills":skills.skills.iter().map(summary).collect::<Vec<_>>(),
                "agentOnly":skills.agent_only.iter().map(summary).collect::<Vec<_>>()})
        }
        "skillProjects.scan" => skill_projects(host, &projects)?,
        "templates.suggest" => {
            identity::template_suggestions()?;
            json!({})
        }
        _ => return Err(invalid()),
    };
    Ok(json!({"panel":"identity","data":data}))
}

#[cfg(test)]
mod identity_cases {
    use super::*;

    fn profile(host: &Host) -> String {
        host.roster_change("local", json!({
            "action":"bots.create","target":"local","operation_id":"identity-default","name":"Atlas"
        })).unwrap()["bot"]["id"].as_str().unwrap().to_owned()
    }

    #[test]
    fn identity_defaults_and_skill_project_admission_never_activate_a_foreign_agent() {
        let dir = crate::test_profile();
        let host = crate::open(dir.path()).unwrap();
        let bot = profile(&host);
        let call = |request| handle(&host, &json!({"bot":bot,"request":request})).map(|v| v["data"].clone());

        assert_eq!(call(json!({"action":"read"})).unwrap()["launch"]["agent"], EXECUTOR);
        assert_eq!(call(json!({"action":"skillProjects.scan"})).unwrap()["projects"], json!([]));
        assert_eq!(call(json!({"action":"skillProjects.scan","path":"/outside"})).unwrap_err().code,
            "invalid_request");
    }
}
