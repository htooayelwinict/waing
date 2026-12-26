use super::owner;
use serde_json::{Value,json};

#[test]
fn tracker_controls_reject_mixed_targets_and_non_boolean_clear() {
    assert!(valid("github",&json!({"action":"unlink","repoId":"42"})));
    assert!(!valid("github",&json!({"action":"unlink","repoId":"42","userId":"100"})));
    assert!(!valid("linear",&json!({"action":"unlink","repoId":"42"})));
    assert!(valid("github",&json!({"action":"setDefaultBot","userId":"100","clear":true})));
    assert!(valid("linear",&json!({"action":"setDefaultBot","workspaceId":"w","clear":true})));
    assert!(!valid("linear",&json!({"action":"setDefaultBot","workspaceId":"w","clear":"true"})));
    assert!(!valid("linear",&json!({"action":"setDefaultBot","workspaceId":"w",
        "clear":true,"defaultBotId":"another"})));
}

fn valid(kind:&str,q:&Value)->bool {
    let Some(fields)=q.as_object() else {return false;};
    let github=kind=="github";
    let target=match kind {"github"=>"userId","linear"=>"workspaceId",_=>return false};
    let allowed:&[&str]=match q["action"].as_str() {
        Some("state")=>&[],
        Some("users") if github=>&["query"],
        Some("members") if !github=>&["workspaceId","query"],
        Some("unlink") if github && fields.contains_key("repoId")=>&["repoId"],
        Some("unlink") if fields.contains_key(target)=>&[target],
        Some("setDefaultBot") if fields.contains_key(target)=>{
            if fields.get("clear").is_some_and(|v|!v.is_boolean() || fields.contains_key("defaultBotId")) {
                return false;
            }
            &[target,"defaultBotId","clear"]
        },
        _=>return false,
    };
    fields.keys().all(|k|k=="action" || allowed.contains(&k.as_str()))
}

pub(super) fn run(kind:&str)->Result<Value,&'static str>{
    let mut request=owner::input().ok_or("invalid_request")?;
    let bot=request.as_object_mut().and_then(|o|o.remove("botId")).filter(owner::id).ok_or("invalid_request")?;
    let action=request["action"].as_str().ok_or("invalid_request")?;
    if !valid(kind,&request) {return Err("invalid_request");}
    let mut c=owner::Client::default();
    let (_,view)=owner::first_page(&mut c)?;
    c.instance=view["host"]["instance"].as_str().map(str::to_owned);
    let data=c.panel(&json!({"panel":kind,"bot":bot,"roster":view["roster_id"],"request":request}))?;
    let ok=match action{
        "state"=>data["watches"].is_array() && data["more"].is_boolean(),
        "users"|"members"=>data["actors"].is_array(),
        "unlink"|"setDefaultBot"=>data["ok"]==true && data["scope"]=="local",
        _=>false,
    };
    ok.then_some(data).ok_or(owner::BAD)
}
