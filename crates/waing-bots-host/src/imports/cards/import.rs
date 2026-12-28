//! Pinned Orca bot-import-cards.ts shapes and plain-text fallbacks.
use super::{CardCall, Result, Supervisor, Value, invalid, json, line, strict};

fn entries(value: &Value, max: usize) -> Result<&[Value]> {
    value.as_array().filter(|v| v.len() <= max).map(Vec::as_slice).ok_or_else(invalid)
}

fn import(input: &Value, bot: &str, keys: &[&str]) -> Result<Value> {
    strict(input, keys).ok_or_else(invalid)?;
    Ok(json!({
        "app":line(&input["app"], 60)?,
        "name":line(&input["name"], 120)?,
        "botId":bot,
    }))
}

fn plan(input: &Value, bot: &str) -> Result<Value> {
    let mut record = import(input, bot, &["app","name","again","items"])?;
    if let Some(again) = input.get("again") {
        record["again"] = json!(again.as_bool().ok_or_else(invalid)?);
    }
    let app = record["app"].as_str().ok_or_else(invalid)?;
    let name = record["name"].as_str().ok_or_else(invalid)?;
    let mut text = vec![format!("Import plan: {name} from {app}")];
    let titles = [
        ("comes", "Comes over:".to_owned()),
        ("changed", "Comes over with changes:".to_owned()),
        ("already", "Already here:".to_owned()),
        ("stays", format!("Stays in {app}:")),
    ];
    let mut groups = [const { Vec::new() }; 4];
    let mut items = Vec::new();
    for item in entries(&input["items"], 40)? {
        strict(item, &["group","what","why","to"]).ok_or_else(invalid)?;
        let group = item["group"].as_str().ok_or_else(invalid)?;
        let index = titles.iter().position(|(key,_)| *key == group).ok_or_else(invalid)?;
        let what = line(&item["what"], 120)?;
        let why = line(&item["why"], 240)?;
        let mut detail = json!({"group":group,"what":what,"why":why});
        let target = if let Some(value) = item.get("to") {
            let to = line(value, 80)?;
            detail["to"] = json!(to);
            format!(" → {to}")
        } else {
            String::new()
        };
        groups[index].push(format!("- {what}{target}: {why}"));
        items.push(detail);
    }
    if items.is_empty() {
        return Err(invalid());
    }
    for ((_, title), lines) in titles.into_iter().zip(groups) {
        if !lines.is_empty() {
            text.push(title);
            text.extend(lines);
        }
    }
    text.push("Answer in this chat: import, or what to leave out.".into());
    record["items"] = Value::Array(items);
    Ok(json!({"kind":"status","presentation":"bot-import-plan",
        "text":text.join("\n"),"botImportPlan":record}))
}

fn done(input: &Value, bot: &str) -> Result<Value> {
    let mut record = import(input, bot, &["app","name","created","stayed","paused"])?;
    let app = record["app"].as_str().ok_or_else(invalid)?;
    let name = record["name"].as_str().ok_or_else(invalid)?;
    let mut text = vec![format!("{name} came over from {app}.")];
    let mut created = Vec::new();
    for item in entries(&input["created"], 12)? {
        strict(item, &["kind","what","detail"]).ok_or_else(invalid)?;
        let kind = item["kind"].as_str().ok_or_else(invalid)?;
        if !matches!(kind, "soul" | "memory" | "abilities" | "automations" | "tools" | "other") {
            return Err(invalid());
        }
        let what = line(&item["what"], 80)?;
        let mut entry = json!({"kind":kind,"what":what});
        let suffix = if let Some(value) = item.get("detail") {
            let detail = line(value, 200)?;
            entry["detail"] = json!(detail);
            format!(": {detail}")
        } else {
            String::new()
        };
        created.push(entry);
        text.push(format!("- {what}{suffix}"));
    }
    let stayed = entries(&input["stayed"], 12)?.iter()
        .map(|item| line(item, 80)).collect::<Result<Vec<_>>>()?;
    let paused = input["paused"].as_u64().filter(|n| *n <= 500).ok_or_else(invalid)?;
    if !stayed.is_empty() {
        text.push(format!("Stayed in {app}: {}.", stayed.join(", ")));
    }
    if paused > 0 {
        text.push(format!("Turn the automations on once the old bot is switched off in {app}."));
    }
    record["created"] = Value::Array(created);
    record["stayed"] = json!(stayed);
    record["paused"] = json!(paused);
    Ok(json!({"kind":"status","presentation":"bot-import-done",
        "text":text.join("\n"),"botImportDone":record}))
}

impl Supervisor {
    pub fn import_plan_card(&self, call: &CardCall<'_>, input: &Value) -> Result<Value> {
        let body = plan(input, &call.actor.bot)?;
        self.append_card(call, "bot-import-plan", &body, |_, _| Ok(Some(body.clone())))?
            .ok_or_else(invalid)
    }

    pub fn import_done_card(&self, call: &CardCall<'_>, input: &Value) -> Result<Value> {
        let body = done(input, &call.actor.bot)?;
        self.append_card(call, "bot-import-done", &body, |_, _| Ok(Some(body.clone())))?
            .ok_or_else(invalid)
    }
}
