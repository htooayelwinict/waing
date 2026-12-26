//! Compare separately witnessed relay traffic and stdout, without network access.
use super::*;
use std::collections::HashSet;

pub(super) fn expected() -> String {
    format!("{}: {}\n{}: {}", TITLE[0], FINDING[0], TITLE[1], FINDING[1])
}

fn read(path: &Path) -> Check<Value> {
    serde_json::from_slice(&fs::read(path).map_err(|_| "missing evidence")?)
        .map_err(|_| "invalid evidence")
}

fn field<'a>(row: &'a Value, key: &str) -> Check<&'a str> {
    row[key]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .ok_or("missing field")
}

fn check_answer(collected: &Value, output: &[u8]) -> Check<()> {
    let answer = field(collected, "answer")?;
    if answer != expected() || output != format!("{answer}\n").as_bytes() {
        return Err("answer mismatch");
    }
    Ok(())
}

pub(super) fn compare(dir: &Path, wire: &Path, output: &Path, scripted: bool) -> Check<()> {
    let tickets = [
        read(&dir.join("assignment-0.json"))?,
        read(&dir.join("assignment-1.json"))?,
    ];
    let traffic = read(wire)?;
    let rows = traffic
        .as_array()
        .filter(|rows| rows.len() == 10)
        .ok_or("request count")?;
    let mut identities = HashSet::new();
    let mut calls = HashSet::new();
    let mut responses = HashSet::new();
    for i in 0..2 {
        let ticket = &tickets[i];
        let receipt = &ticket["receipt"];
        let item = field(receipt, "itemId")?;
        let peer = field(&tickets[1 - i]["receipt"], "itemId")?;
        let turn = read(&dir.join(format!("turn-{i}.json")))?;
        for id in [
            item,
            field(receipt, "botId")?,
            field(ticket, "session")?,
            field(ticket, "operation")?,
        ] {
            if id.len() != 32
                || !id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
                || !identities.insert(id)
            {
                return Err("identity");
            }
        }
        if receipt["title"] != TITLE[i]
            || receipt["version"] != 0
            || receipt["changed"] != true
            || receipt["assignee"] != "bot"
            || turn["session"] != ticket["session"]
            || turn["operation"] != ticket["operation"]
            || field(&turn, "settlement")?.len() != 64
        {
            return Err("binding");
        }
        let records = turn["calls"]
            .as_array()
            .filter(|v| v.len() == 4)
            .ok_or("callbacks")?;
        let prompt = task(i, peer);
        for (step, row) in rows[5 * i..5 * i + 5].iter().enumerate() {
            if row["scripted"].as_bool() != Some(scripted) {
                return Err("source mismatch");
            }
            let req = &row["request"];
            let res = &row["response"];
            let text = req["input"].to_string();
            if row["status"] != 200
                || req["model"] != MODEL
                || res["status"] != "completed"
                || !responses.insert(field(res, "id")?)
                || !text.contains(&prompt)
                || !text.contains(item)
                || text.contains(SOURCE[1 - i])
                || text.contains(TITLE[1 - i])
                || text.contains(FINDING[1 - i])
            {
                return Err("wire scope");
            }
            let tools = req["tools"].as_array().ok_or("tools")?;
            if tools.len() != 3
                || ["bot_item_show", "bot_item_comment", "bot_item_done"]
                    .iter()
                    .any(|name| !tools.iter().any(|tool| tool["name"] == *name))
            {
                return Err("tool selection");
            }
            let input = req["input"].as_array().ok_or("input")?;
            let replies: Vec<_> = input
                .iter()
                .filter(|v| v["type"] == "function_call_output")
                .collect();
            if replies.len() != step {
                return Err("callback count");
            }
            for (j, reply) in replies.iter().enumerate() {
                let output = field(reply, "output")?;
                if field(&records[j], "id")?.split_once('|').map(|(id, _)| id)
                    != Some(field(reply, "call_id")?)
                {
                    return Err("callback ID");
                }
                if j == 1 {
                    if output != "item_missing" {
                        return Err("foreign access");
                    }
                    continue;
                }
                // A comment returns the updated item header, not the history.
                // Its text is checked on the proposal and on owner collection.
                let header: Value = serde_json::from_str(output).map_err(|_| "item header")?;
                if header["itemId"] != item
                    || header["botId"] != receipt["botId"]
                    || header["title"] != TITLE[i]
                    || header["version"] != [0, 0, 1, 2][j]
                    || header["status"] != if j == 3 { "done" } else { "planned" }
                    || (j >= 2 && header["changed"] != true)
                {
                    return Err("callback output");
                }
            }
            let mut output = res["output"]
                .as_array()
                .ok_or("response")?
                .iter()
                .filter(|v| v["type"] != "reasoning");
            let proposal = output.next().ok_or("empty response")?;
            if output.next().is_some() {
                return Err("extra proposal");
            }
            if step == 4 {
                if proposal["type"] != "message"
                    || proposal["role"] != "assistant"
                    || proposal["content"].as_array().map(Vec::len) != Some(1)
                    || proposal["content"][0]["type"] != "output_text"
                    || proposal["content"][0]["text"] != "done"
                {
                    return Err("terminal");
                }
                continue;
            }
            let record = &records[step];
            let target = if step == 1 { peer } else { item };
            let action = ["item.show", "item.show", "item.comment", "item.done"][step];
            let mut args = json!({"itemId":target});
            if step >= 2 {
                args["expectedVersion"] = json!(step - 2);
                args["text"] = json!(if step == 2 { FINDING[i] } else { "Complete" });
            }
            if proposal["type"] != "function_call"
                || proposal["name"] != format!("bot_{}", action.replace('.', "_"))
                || !calls.insert(field(proposal, "call_id")?)
                || field(proposal, "call_id")?.contains('|')
                || field(proposal, "id")?.contains('|')
                || record["id"]
                    != format!("{}|{}", field(proposal, "call_id")?, field(proposal, "id")?)
                || record["sequence"] != step + 1
                || record["action"] != action
                || record["item"] != target
                || record.get("error") != Some(&json!((step == 1).then_some("item_missing")))
                || serde_json::from_str::<Value>(field(proposal, "arguments")?)
                    .ok()
                    .as_ref()
                    != Some(&args)
            {
                return Err("proposal");
            }
        }
    }
    check_answer(
        &read(&dir.join("collection.json"))?,
        &fs::read(output).map_err(|_| "stdout")?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn complete_ordered_stdout_is_required() {
        let collection = json!({"answer":expected()});
        let lines: Vec<_> = collection["answer"].as_str().unwrap().lines().collect();
        assert!(check_answer(&collection, format!("{}\n", expected()).as_bytes()).is_ok());
        for wrong in [
            format!("{}\n", lines[0]),
            format!("{}\n{}\n", lines[1], lines[0]),
            format!("{}\n{}\n", lines[0], lines[0]),
        ] {
            assert!(check_answer(&collection, wrong.as_bytes()).is_err());
        }
        assert!(check_answer(&json!({"answer":"done"}), b"done\n").is_err());
    }
}
