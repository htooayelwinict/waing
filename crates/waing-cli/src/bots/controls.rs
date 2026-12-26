//! Build navigable pages locally. Only a selected leaf can request a write.
pub(super) mod settings;
use super::{BAD, Client, id, nonce, text};
use serde_json::{Value, json};

fn client(input: &Value) -> Option<Client> {
    if !id(&input["bot"]) || !id(&input["roster"]) {
        return None;
    }
    Some(Client {
        roster: Some(input["roster"].as_str()?.into()),
        ..Default::default()
    })
}

fn read(base: &Value, mut fields: Value) -> Option<Value> {
    fields["bot"] = base["bot"].clone();
    fields["roster"] = base["roster"].clone();
    client(base)?.panel(&fields).ok()
}

pub(super) fn items(base: &Value, home: &Value, rows: &Value) -> Result<Value, &'static str> {
    let mut choices = vec![
        json!({"label":"New item","request":{"action":"itemControl","prompt":"Item title","input":{"base":base,"session":home["id"],"op":nonce()?}}}),
        json!({"label":"Closed items","open":{"view":"closed","base":base,"before":""}}),
        json!({"label":"Snoozed items","open":{"view":"snoozed","base":base,"before":""}}),
    ];
    for row in rows.as_array().ok_or(BAD)? {
        if row["id"].is_string() {
            choices.push(item_link(base, row));
        }
    }
    Ok(Value::Array(choices))
}

fn item_link(base: &Value, row: &Value) -> Value {
    json!({"label":text(&row["title"]),"open":{"view":"item","base":base,"item":row["id"]}})
}

pub(crate) fn read_page(query: &Value) -> Option<Value> {
    let base = &query["base"];
    match text(&query["view"]) {
        "settings"=>settings::page(query),
        "closed" | "snoozed" => {
            let closed = query["view"] == "closed";
            let page = read(
                base,
                json!({"panel":if closed{"closedItems"}else{"snoozedItems"},"before":query["before"].as_str()?}),
            )?;
            let mut choices = vec![];
            let mut lines = vec![];
            for item in page["items"].as_array()? {
                lines.push(format!(
                    "{} · {}",
                    text(&item["title"]),
                    text(&item["status"])
                ));
                if closed && !text(&item["body"]).is_empty() {
                    lines.push(text(&item["body"]).to_owned());
                }
                if !closed {
                    choices.push(item_link(base, item));
                }
            }
            if let Some(next) = page["next"].as_str() {
                let mut older = query.clone();
                older["before"] = json!(next);
                choices.push(json!({"label":"Older items","open":older}));
            }
            let title = if closed {
                "Closed items"
            } else {
                "Snoozed items"
            };
            Some(
                json!({"title":format!("{title} · {}",page["count"].as_u64()?),"body":lines.join("\n"),"choices":choices}),
            )
        }
        "item" => item(base, query["item"].as_str()?),
        _ => None,
    }
}

fn item(base: &Value, id: &str) -> Option<Value> {
    let view = read(base, json!({"panel":"itemView","item":id}))?;
    let stamp = view["stamp"].as_str()?;
    let choice = |label: &str, change: &str, value: &str, prompt: Option<&str>| {
        let mut req = json!({"action":"itemControl","input":{"base":base,"item":id,"stamp":stamp,"change":change,"value":value}});
        if let Some(prompt) = prompt {
            req["prompt"] = json!(prompt);
        }
        json!({"label":label,"request":req})
    };
    let mut choices = vec![];
    if view["snoozed"] == true {
        choices.push(choice("Bring back", "snooze", "clear", None));
    } else {
        if view["asking"] == true {
            choices.push(choice(
                "Answer question",
                "answer",
                "",
                Some("Answer question"),
            ));
        } else if view["commentable"] == true {
            choices.push(choice("Add comment", "comment", "", Some("Add comment")));
        }
        choices.push(json!({"label":"Snooze","title":"Snooze","choices":[
            choice("One hour","snooze","hour",None),choice("One day","snooze","day",None)
        ]}));
        let mut targets = vec![choice("Give to me", "assign", "owner", None)];
        let chats = read(base, json!({"panel":"itemTargets"}))?;
        for (i, chat) in chats["chats"].as_array()?.iter().enumerate() {
            let label = if chat["home"] == true {
                "Home".into()
            } else {
                format!("Side chat {} · {}", i, text(&chat["title"]))
            };
            targets.push(choice(&label, "assign", chat["id"].as_str()?, None));
        }
        choices.push(json!({"label":"Reassign","title":"Reassign","choices":targets}));
        choices.push(choice("Mark done", "done", "", Some("Completion note")));
        choices.push(choice(
            "Cancel item",
            "cancel",
            "",
            Some("Cancellation reason"),
        ));
        choices.push(choice("Mark read", "mark", "", None));
    }
    let mut lines = vec![text(&view["body"]).to_owned()];
    for blocker in view["blockers"].as_array()? {
        lines.push(text(blocker).to_owned());
    }
    Some(
        json!({"title":format!("Item · {}",text(&view["title"])),"body":lines.join("\n"),"choices":choices}),
    )
}

fn apply(request: &Value) -> Result<&'static str, &'static str> {
    let input = &request["input"];
    let base = &input["base"];
    let mut client = client(base).ok_or(BAD)?;
    let mut q = base.clone();
    if let Some(op) = input["op"].as_str() {
        q["panel"] = json!("newItem");
        q["op"] = json!(op);
        q["text"] = request["text"].clone();
        q["session"] = input["session"].clone();
        if client.panel(&q)?["id"] != op {
            return Err(BAD);
        }
        return Ok("Created item");
    }
    let change = text(&input["change"]);
    let saved = match change {
        "answer" => "Answer saved",
        "comment" => "Comment saved",
        "snooze" if input["value"] == "clear" => "Snooze cleared",
        "snooze" => "Item snoozed",
        "assign" => "Item reassigned",
        "done" => "Item done",
        "cancel" => "Item canceled",
        "mark" => "Marked read",
        _ => return Err(BAD),
    };
    q["panel"] = json!("itemEdit");
    q["change"] = json!(change);
    q["stamp"] = input["stamp"].clone();
    q["item"] = input["item"].clone();
    q["value"] = request.get("text").unwrap_or(&input["value"]).clone();
    let result = client.panel(&q)?;
    if change == "assign" && result["unchanged"] == true {
        return Ok("Already assigned");
    }
    if result["saved"] != true {
        return Err(BAD);
    }
    Ok(saved)
}

pub(super) fn act(request: &Value) -> String {
    match apply(request) {
        Ok(saved) => saved,
        Err("bots_disabled") => "Bots are off",
        Err("bot_paused") => "Bot is paused",
        Err("invalid_request") => "Check the item details and reopen Bots.",
        Err(_) => "Item change unconfirmed. Reopen Bots to check the saved state.",
    }
    .into()
}
