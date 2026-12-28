//! Named conversations stay bound to the selected roster and Home.
use super::{owner, Client, Exit, BAD};
use serde_json::{Value, json};
use std::io::{self, BufRead, IsTerminal, Write};

pub(crate) fn chat(name: &str, model: Option<&str>) -> Exit {
    let error = match run(name, model) {
        Ok(()) => return Exit { code: 0, stdout: String::new(), stderr: String::new() },
        Err("provider_required") => "Sending requires explicit approval. Use --approve --provider openai --model MODEL.",
        Err("bot_missing") => "Bot not found.",
        Err("ambiguous_recipient") => "More than one Bot has this name.",
        Err("bot_paused") => "Bot is paused.",
        Err("bots_disabled") => "Bots are disabled.",
        Err("chat_replaced" | "stale_revision") => "The Bot or Home changed. Reopen the chat before sending.",
        Err("recovery_required") => "Turn unconfirmed. Reopen the chat to check its history before continuing.",
        Err(_) => "Bot chat unavailable.",
    };
    Exit { code: 1, stdout: String::new(), stderr: format!("{error}\n") }
}

fn run(name: &str, model: Option<&str>) -> Result<(), &'static str> {
    let mut client = Client::default();
    let roster = owner::list(&mut client, false)?;
    if roster["enabled"] != true { return Err("bots_disabled"); }
    let mut matches = roster["bots"].as_array().ok_or(BAD)?.iter()
        .filter(|bot| bot["name"].as_str().is_some_and(|n| n.eq_ignore_ascii_case(name.trim())));
    let bot = matches.next().ok_or("bot_missing")?;
    if matches.next().is_some() { return Err("ambiguous_recipient"); }
    if bot["paused"] == true { return Err("bot_paused"); }
    let mut request = json!({"panel":"namedHome", "roster":roster["roster_id"],
        "bot":bot["id"], "revision":roster["revision"]});
    let home = client.panel(&request)?;
    if !owner::id(&home["id"]) || !home["generation"].is_u64() { return Err(BAD); }
    request["session"] = home["id"].clone();
    request["generation"] = home["generation"].clone();
    let mut pending = home.get("pending").filter(|op| owner::id(op)).cloned();
    let mut out = io::stdout().lock();
    let display = |value: &Value| -> Result<String, &'static str> {
        Ok(value.as_str().ok_or(BAD)?.chars()
            .filter(|c| !c.is_control() || *c == '\n').collect())
    };
    writeln!(out, "Home · {}\n{}", display(&bot["name"])?, display(&home["history"])?)
        .map_err(|_| BAD)?;
    if pending.is_some() {
        writeln!(out, "A turn is held. Use /resume to request recovery.").map_err(|_| BAD)?;
    }
    let input = io::stdin();
    let mut lines = input.lock().lines();
    loop {
        if input.is_terminal() { write!(out, "Bot> ").map_err(|_| BAD)?; }
        out.flush().map_err(|_| BAD)?;
        let Some(line) = lines.next() else { return Ok(()) };
        let line = line.map_err(|_| BAD)?;
        match line.trim() {
            "/exit" => return Ok(()),
            "" => continue,
            "/resume" => {
                request["panel"] = json!("namedResume");
                request["op"] = pending.take().ok_or("stale_revision")?;
            }
            _ if pending.is_some() => return Err("recovery_required"),
            _ => {
                request["panel"] = json!("namedSend");
                request["op"] = json!(owner::nonce()?);
                request["text"] = json!(line);
            }
        }
        let provider = model.and_then(owner::openai).ok_or("provider_required")?;
        let result = client.panel_with(&request, Some(provider))?;
        if result["op"] != request["op"] || !result["generation"].is_u64() { return Err(BAD); }
        request["generation"] = result["generation"].clone();
        writeln!(out, "{}", display(&result["reply"])?).map_err(|_| BAD)?;
    }
}
