//! Local controls for previously configured Discord routes.
use super::owner;
use serde_json::{Value,json};

#[cfg(test)]
#[path = "discord/tests.rs"]
mod tests;

fn snowflake(v: &Value) -> bool {
    v.as_str().is_some_and(|id| (17..=20).contains(&id.len())
        && id.parse::<u64>().is_ok_and(|n| n.to_string()==id))
}

fn fields(v: &Value, n: usize) -> bool {
    v.as_object().is_some_and(|m| m.len()==n)
}

fn parse(mut r: Value) -> Result<(String,Value), &'static str> {
    let bot = r.as_object_mut().and_then(|m| m.remove("botId")).filter(owner::id)
        .ok_or("invalid_request")?;
    let ok = match r["action"].as_str() {
        Some("state" | "guilds") => fields(&r,1),
        Some("join" | "disconnect") => fields(&r,2) && snowflake(&r["guildId"]),
        Some("unlink") => fields(&r,2) && snowflake(&r["userId"]),
        Some("people") => snowflake(&r["guildId"]) && (fields(&r,2) ||
            fields(&r,3) && r["query"].as_str().is_some_and(|s| s.len()<=128)),
        Some("setDefaultBot") => fields(&r,3) && (snowflake(&r["guildId"]) || snowflake(&r["userId"]))
            && r.get("defaultBotId").is_some_and(|id| id.is_null() || id==&bot),
        _ => false,
    };
    if !ok { return Err("invalid_request"); }
    Ok((bot.as_str().ok_or("invalid_request")?.to_owned(),r))
}

fn valid(bot: &str, request: &Value, data: &Value) -> bool {
    let default = |row: &Value| row.get("defaultBotId").is_some_and(|v| v.is_null() || v==bot);
    match request["action"].as_str() {
        Some("state") => fields(data,1) && data["installations"].as_array().is_some_and(|rows|
            rows.iter().all(|r| fields(r,6) && default(r)
                && snowflake(&r["channelId"]) && snowflake(&r["accountId"])
                && r.get("guildId").is_some_and(|id| id.is_null() || snowflake(id))
                && r["active"].is_boolean() && r["revision"].as_i64().is_some_and(|n| n>0))),
        Some("guilds") => fields(data,1) && data["guilds"].as_array().is_some_and(|rows|
            rows.iter().all(|r| fields(r,3) && default(r) && snowflake(&r["guildId"])
                && r["joined"].is_boolean())),
        Some("people") => fields(data,2) && data["complete"]==false
            && data["people"].as_array().is_some_and(|ids| ids.len()<=100 && ids.iter().all(snowflake)),
        Some("join" | "disconnect" | "unlink" | "setDefaultBot") =>
            data==&json!({"local":true,"saved":true}),
        _ => false,
    }
}

pub(super) fn run() -> Result<Value, &'static str> {
    let (bot,request) = parse(owner::discord_input().ok_or("invalid_request")?)?;
    let mut client = owner::Client::default();
    let (_,view) = owner::first_page(&mut client)?;
    client.instance = view["host"]["instance"].as_str().map(str::to_owned);
    let data = client.panel(&json!({"panel":"discord","bot":bot,
        "roster":view["roster_id"],"request":request}))?;
    valid(&bot,&request,&data).then_some(data).ok_or(owner::BAD)
}
