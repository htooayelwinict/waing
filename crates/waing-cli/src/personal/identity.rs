//! Local profile operations, with bounded transfer of the original avatar bytes.
use super::owner;
use waing_bots_wire::{PANEL_CHUNK,AVATAR_BASE64_LIMIT};
use serde_json::{Value,json};

fn exact(value: &Value, keys: &[&str]) -> bool {
    value.as_object().is_some_and(|object| object.len() == keys.len()
        && keys.iter().all(|key| object.contains_key(*key)))
}

fn bounded_text(value: &Value, limit: usize) -> bool {
    value.as_str().is_some_and(|text| !text.is_empty() && text.encode_utf16().count() <= limit)
}

fn project_id(value: &Value) -> bool {
    bounded_text(value, 512) && value.as_str().is_some_and(|id| {
        let lower = id.to_ascii_lowercase();
        id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
            && !["ghp_", "gho_", "ghu_", "ghs_", "ghr_", "github_pat_", "glpat-", "xoxb-", "xoxp-"]
                .iter().any(|prefix| lower.contains(prefix))
    })
}

fn optional_text(value: &Value, limit: usize) -> bool {
    value.is_null() || bounded_text(value, limit)
}

fn base64(value: &Value) -> bool {
    let Some(data) = value.as_str() else { return false };
    if data.is_empty() || data.len() > AVATAR_BASE64_LIMIT || data.len() % 4 != 0 || !data.is_ascii() {
        return false;
    }
    let padding = data.bytes().rev().take_while(|byte| *byte == b'=').count();
    padding <= 2 && data.bytes().enumerate().all(|(index, byte)| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/')
            || (byte == b'=' && index >= data.len() - padding)
    })
}

fn picture(value: &Value) -> bool {
    exact(value, &["avatar","outfit","color","avatarEpoch","avatarRevision"])
        && optional_text(&value["avatar"], 256)
        && optional_text(&value["outfit"], 256)
        && optional_text(&value["color"], 64)
        && value["avatarRevision"].is_u64()
        && owner::id(&value["avatarEpoch"])
}

fn launch(value: &Value) -> bool {
    exact(value, &["agent","model","effort","fastMode","serviceTier","template","skills","projects"])
        && bounded_text(&value["agent"], 64)
        && optional_text(&value["model"], 256)
        && optional_text(&value["effort"], 64)
        && (value["fastMode"].is_null() || value["fastMode"].is_boolean())
        && optional_text(&value["serviceTier"], 64)
        && optional_text(&value["template"], 256)
        && value["skills"].as_array().is_some_and(|skills|
            skills.len() <= 500 && skills.iter().all(|skill| bounded_text(skill, 512)))
        && value["projects"].as_array().is_some_and(|projects|
            projects.len() <= 20 && projects.iter().all(project_id))
}

fn skill(value: &Value) -> bool {
    exact(value, &["name","description","loadedBy"])
        && bounded_text(&value["name"], 256)
        && value["description"].as_str().is_some_and(|text| text.encode_utf16().count() <= 1200)
        && value["loadedBy"].as_array().is_some_and(|agents| agents.len() <= 2
            && agents.iter().all(|agent| matches!(agent.as_str(), Some("claude" | "agents"))))
}

fn project(value: &Value) -> bool {
    exact(value, &["repoId","name","status","skills"])
        && project_id(&value["repoId"])
        && bounded_text(&value["name"], 512)
        && matches!(value["status"].as_str(), Some("local" | "remote" | "missing"))
        && value["skills"].as_array().is_some_and(|skills| skills.len() <= 500 && skills.iter().all(skill))
}

fn admit_request(action: &str, request: &Value) -> bool {
    match action {
        "read" | "agentChoices" | "templates.suggest" | "skills" => exact(request, &["action"]),
        "skillProjects.scan" => exact(request, &["action"])
            || (exact(request, &["action","projects"]) && request["projects"].as_array()
                .is_some_and(|projects| projects.len() <= 20 && projects.iter().all(project_id))),
        "avatar.read" => exact(request, &["action"])
            || (exact(request, &["action","catalogRevision","catalogEpoch"])
                && request["catalogRevision"].is_u64() && owner::id(&request["catalogEpoch"])),
        "avatar.upload" => (exact(request, &["action","png"]) || exact(request,
            &["action","png","expectedAvatarRevision","expectedAvatarEpoch"]))
            && base64(&request["png"])
            && (request.get("expectedAvatarRevision").is_none()
                || (request["expectedAvatarRevision"].is_i64() && owner::id(&request["expectedAvatarEpoch"]))),
        "avatar.slackIcon.wanted" => exact(request, &["action","look"]) && bounded_text(&request["look"], 120),
        "avatar.slackIcon.upload" => exact(request, &["action","look","png"])
            && bounded_text(&request["look"], 120) && base64(&request["png"]),
        _ => true,
    }
}

fn admit_response(action: &str, request: &Value, value: Value) -> Result<Value, &'static str> {
    let valid = match action {
        "read" => exact(&value, &["launch","picture"]) && launch(&value["launch"]) && picture(&value["picture"]),
        "setup" => launch(&value),
        "skills" => exact(&value, &["skills","agentOnly"])
            && ["skills", "agentOnly"].iter().all(|key| value[*key].as_array()
                .is_some_and(|skills| skills.len() <= 500 && skills.iter().all(skill))),
        "skillProjects.scan" => exact(&value, &["projects"]) && value["projects"].as_array()
            .is_some_and(|projects| projects.len() <= 20 && projects.iter().all(project)),
        "avatar.read" if request.get("catalogRevision").is_some() => exact(&value, &["avatarRevision","avatarEpoch"])
            && value["avatarRevision"].is_u64() && owner::id(&value["avatarEpoch"]),
        "avatar.read" => exact(&value, &["png"]) && (value["png"].is_null() || base64(&value["png"])),
        "avatar.upload" => picture(&value) && value["avatar"].as_str().is_some_and(|avatar| avatar.starts_with("upload:")),
        "avatar.slackIcon.upload" => exact(&value, &["stored"]) && value["stored"].is_boolean(),
        "avatar.slackIcon.wanted" => exact(&value, &["current","wanted"])
            && value["current"].is_boolean() && value["wanted"].is_boolean(),
        "templates.suggest" => exact(&value, &[]),
        _ => true,
    };
    valid.then_some(value).ok_or(owner::BAD)
}

pub(super) fn run() -> Result<Value, &'static str> {
    let mut request = owner::identity_input(AVATAR_BASE64_LIMIT+1024).ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m| m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    let action=request["action"].as_str().ok_or("invalid_request")?.to_owned();
    if matches!(action.as_str(),"avatar.uploadPart"|"avatar.readPart"|"avatar.slackIcon.uploadPart") {return Err("invalid_request");}
    if !admit_request(&action, &request) { return Err("invalid_request"); }
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let mut send=|q:&Value| client.panel(&json!({
        "panel":"identity","bot":bot,"roster":view["roster_id"],"request":q
    }));
    let icon=action=="avatar.slackIcon.upload";
    if (icon || action=="avatar.upload") && request["png"].as_str().is_some_and(|s|s.len()>PANEL_CHUNK) {
        if request.as_object().unwrap().keys().any(|k|match k.as_str(){
            "action"|"png"=>false,
            "look"=>!icon,
            "expectedAvatarRevision"|"expectedAvatarEpoch"=>icon,
            _=>true,
        }) {return Err("invalid_request");}
        let png=request["png"].take();
        let data=png.as_str().ok_or("invalid_request")?;
        if !data.is_ascii() || data.len()>AVATAR_BASE64_LIMIT {return Err("bot_avatar_invalid");}
        let token=owner::nonce()?;
        request["action"]=json!(format!("{action}Part"));
        request["total"]=json!(data.len());
        request["transfer"]=json!(token);
        for offset in (0..data.len()).step_by(PANEL_CHUNK) {
            let end=(offset+PANEL_CHUNK).min(data.len());
            request["offset"]=json!(offset);
            request["png"]=json!(&data[offset..end]);
            let reply=send(&request)?;
            if end==data.len(){
                if icon {
                    if !reply["stored"].is_boolean() { return Err(owner::BAD); }
                    return admit_response(&action, &request, reply);
                }
                if !reply["avatarRevision"].is_u64() || !owner::id(&reply["avatarEpoch"]) ||
                    !reply["avatar"].as_str().is_some_and(|s|s.starts_with("upload:")) {return Err(owner::BAD);}
                return admit_response(&action, &request, reply);
            }
            if reply["next"]!=end || reply["transfer"]!=token {return Err(owner::BAD);}
        }
        return Err(owner::BAD);
    }
    if action=="agentChoices" {
        let result=send(&request)?;
        let names=result["unavailable"].as_object().ok_or(owner::BAD)?;
        let valid_name=|name:&str| !name.is_empty() && name.len()<=64 &&
            name.bytes().all(|b|b.is_ascii_lowercase() || b.is_ascii_digit() || b==b'-');
        if result.as_object().is_none_or(|o|o.len()!=4) || result["agents"]!=json!(["waing"]) ||
            result["defaultAgent"]!="waing" || names.len()>128 || names.contains_key("waing") ||
            names.iter().any(|(name,reason)|!valid_name(name) || reason!="off") {
            return Err(owner::BAD);
        }
        let rows=result["newChatAgents"].as_array().ok_or(owner::BAD)?;
        if !(1..=2).contains(&rows.len()) || rows.last()!=Some(&json!({"agent":"waing"})) {
            return Err(owner::BAD);
        }
        if rows.len()==2 {
            let saved=rows[0]["agent"].as_str().ok_or(owner::BAD)?;
            if !names.contains_key(saved) || rows[0]!=json!({"agent":saved,"unavailable":"off"}) {
                return Err(owner::BAD);
            }
        }
        return Ok(result);
    }
    match send(&request) {
        Err("frame_too_large") if action=="avatar.read" && request.as_object().unwrap().len()==1=>{},
        Ok(result) => return admit_response(&action, &request, result),
        Err(error) => return Err(error),
    }
    let mut next=json!({"action":"avatar.readPart","offset":0});
    let mut data=String::new();
    let mut expected=None;
    loop {
        let part=send(&next)?;
        let total=part["total"].as_u64().filter(|n|*n<=AVATAR_BASE64_LIMIT as u64)
            .ok_or(owner::BAD)? as usize;
        let chunk=part["png"].as_str().ok_or(owner::BAD)?;
        if total<=data.len() || part["offset"]!=data.len() ||
            chunk.len()!=(total-data.len()).min(PANEL_CHUNK) || !chunk.is_ascii() ||
            !part["avatarRevision"].is_u64() || !owner::id(&part["avatarEpoch"]) ||
            expected.is_some_and(|n|n!=total || next["avatarRevision"]!=part["avatarRevision"]
                || next["avatarEpoch"]!=part["avatarEpoch"]) {return Err(owner::BAD);}
        data.push_str(chunk);
        if data.len()==total {return Ok(json!({"png":data}));}
        expected=Some(total);
        next=json!({"action":"avatar.readPart","offset":data.len(),
            "avatarRevision":part["avatarRevision"],"avatarEpoch":part["avatarEpoch"]});
    }
}

#[cfg(test)]
mod identity_cases {
    use super::*;

    #[test]
    fn fresh_identity_allows_an_unset_avatar_only_on_read() {
        let request = json!({"action":"read"});
        let mut response = json!({
            "launch":{"agent":"waing","model":null,"effort":null,"fastMode":null,
                      "serviceTier":null,"template":null,"skills":[],"projects":[]},
            "picture":{"avatar":null,"outfit":null,"color":null,
                       "avatarEpoch":"a".repeat(32),"avatarRevision":0}
        });
        assert_eq!(admit_response("read", &request, response.clone()), Ok(response.clone()));
        assert_eq!(admit_response("avatar.upload", &json!({"action":"avatar.upload"}),
                                  response["picture"].clone()), Err(owner::BAD));
        for invalid in [json!(""), json!(false), json!("x".repeat(257))] {
            response["picture"]["avatar"] = invalid;
            assert_eq!(admit_response("read", &request, response.clone()), Err(owner::BAD));
        }
        response["picture"].as_object_mut().unwrap().remove("avatar");
        assert_eq!(admit_response("read", &request, response), Err(owner::BAD));
    }

    #[test]
    fn avatar_and_skill_responses_are_admitted_before_the_cli_returns_them() {
        assert!(admit_response("avatar.read", &json!({"action":"avatar.read"}),
            json!({"png":"not base64"})).is_err());
        assert!(admit_response("skills", &json!({"action":"skills"}),
            json!({"skills":[{"name":"safe","description":"text","loadedBy":["unknown"]}],"agentOnly":[]})).is_err());
        assert_eq!(admit_response("avatar.slackIcon.wanted", &json!({"action":"avatar.slackIcon.wanted"}),
            json!({"current":false,"wanted":true})).unwrap(), json!({"current":false,"wanted":true}));
    }
}
