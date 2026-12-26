//! Owner chat views and message envelopes. Only send and resume select a provider.
use super::owner;
use serde_json::{Value, json};

#[test]
fn queue_preserves_the_requested_address_and_operation_for_resume_only() {
    let (bot, roster) = (json!("1".repeat(32)),json!("2".repeat(32)));
    let q = json!({"action":"queue","chatId":"3".repeat(32),"op":"4".repeat(32),"text":"later"});
    let reply = json!({"id":q["chatId"],"op":q["op"]});
    assert_eq!(queued(&bot,&roster,&q,&reply).unwrap(),
        json!({"bot":bot,"roster":roster,"session":q["chatId"],"op":q["op"]}));
    for other in [
        json!({"id":bot,"op":q["op"]}), json!({"id":q["chatId"],"op":roster}),
        json!({"id":q["chatId"],"op":q["op"],"steer":true}),
    ] {
        assert_eq!(queued(&bot,&roster,&q,&other).unwrap_err(),owner::BAD);
    }
}

fn queued(bot: &Value, roster: &Value, request: &Value, data: &Value) -> Result<Value, &'static str> {
    if !owner::id(&data["id"]) || !owner::id(&data["op"])
        || data != &json!({"id":request["chatId"],"op":request["op"]})
    {
        return Err(owner::BAD);
    }
    Ok(json!({"bot":bot,"roster":roster,"session":data["id"],"op":data["op"]}))
}

fn follow_receipt(q:&Value,data:&Value)->bool {
    ["chatId","turnId","op"].iter().all(|k|owner::id(&q[*k])) &&
        matches!(data["mode"].as_str(),Some("steer"|"queue")) &&
        data==&json!({"id":q["chatId"],"turnId":q["turnId"],"op":q["op"],"mode":data["mode"]})
}

pub(super) fn run() -> Result<Value, &'static str> {
    let mut request = owner::input().ok_or("invalid_request")?;
    let bot = request.as_object_mut().and_then(|m| m.remove("botId"))
        .filter(owner::id).ok_or("invalid_request")?;
    let action = request["action"].as_str().ok_or("invalid_request")?;
    let mut client = owner::Client::default();
    let (_, view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let roster = &view["roster_id"];
    let data = client.panel(&json!({"panel":"chats","bot":bot,"roster":roster,"request":request}))?;
    match action {
        "followUp" if follow_receipt(&request,&data)=>Ok(data),
        "followUpMode" if matches!(data["mode"].as_str(),Some("steer"|"queue")) &&
            data==json!({"mode":data["mode"]}) && request.get("mode").is_none_or(|v|v==&data["mode"])=>Ok(data),
        "steer" => {
            if !["chatId","turnId","op"].iter().all(|k|owner::id(&request[*k])) ||
                data!=json!({"id":request["chatId"],"turnId":request["turnId"],
                    "op":request["op"],"accepted":true}) { return Err(owner::BAD); }
            Ok(data)
        }
        "queue" => queued(&bot, roster, &request, &data),
        "open" | "side" | "reset" | "adoptContinuedHome" => {
            let session = &data["id"];
            if data.as_object().is_none_or(|m| m.len() != 1)
                || !owner::id(session)
                || (action == "open" && session != &request["chatId"])
                || (action == "reset" && session == &request["chatId"])
                || (action == "adoptContinuedHome" && session != &request["nextSessionId"])
            {
                return Err(owner::BAD);
            }
            Ok(json!({"bot":bot,"roster":roster,"session":session,"op":owner::nonce()?}))
        }
        "seen" if data == json!({"ok":true}) => Ok(data),
        "unseen" if data == json!({"unseen":{}}) => Ok(data),
        "list" | "own" | "search" | "tree" => {
            let rows = data["chats"].as_array().ok_or(owner::BAD)?;
            let focus = request.get("chatId");
            if data.as_object().is_none_or(|m| m.len() != 2) || !data["more"].is_u64()
                || rows.len() as u64 > request["limit"].as_u64().unwrap_or(50)
                || (focus.is_some() && rows.len() != 1)
            {
                return Err(owner::BAD);
            }
            for row in rows {
                let tree = action == "tree";
                let fields = 8 + 2 * usize::from(tree) + usize::from(focus.is_some());
                if row.as_object().is_none_or(|m| m.len() != fields)
                    || !owner::id(&row["id"]) || !row["title"].is_string() || !row["agent"].is_string()
                    || ["home", "unread", "closed", "retired", "supported"].iter()
                        .any(|key| !row[*key].is_boolean())
                    || focus.is_some_and(|id| id != &row["id"] || !row["history"].is_string())
                    || (action == "own" && row["home"] == true)
                    || (tree && (!row["workersMore"].is_u64() || !valid_workers(&row["workers"])))
                {
                    return Err(owner::BAD);
                }
            }
            Ok(data)
        }
        _ => Err(owner::BAD),
    }
}

fn valid_workers(value: &Value) -> bool {
    value.as_array().is_some_and(|workers| workers.len() <= 20 && workers.iter().all(|w| {
        w.as_object().is_some_and(|m| m.len() == 2)
            && w["generation"].as_u64().is_some_and(|n| n > 0)
            && w["current"].is_boolean()
    }))
}

#[cfg(test)]
#[test]
fn follow_up_receipts_require_the_exact_turn_and_operation() {
    let q=json!({"chatId":"a".repeat(32),"op":"b".repeat(32),"turnId":"c".repeat(32)});
    let mut receipt=json!({"id":q["chatId"],"op":q["op"],"turnId":q["turnId"],"mode":"queue"});
    assert!(follow_receipt(&q,&receipt));
    receipt["turnId"]=q["op"].clone();
    assert!(!follow_receipt(&q,&receipt));
}
