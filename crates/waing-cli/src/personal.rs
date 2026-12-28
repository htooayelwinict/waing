//! Minimal owner commands. No workspace discovery, task launcher, or connector setup.
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    process::ExitCode,
};
use waing_host::openai::OpenAi;

#[path = "bots/owner.rs"]
mod owner;
#[path = "personal/chats.rs"]
mod chats;
#[path = "personal/sharing.rs"]
mod sharing;
#[path = "personal/identity.rs"]
mod identity;
#[path = "personal/rooms.rs"]
mod rooms;
#[path = "personal/owner_items.rs"]
mod owner_items;
#[path = "personal/composio.rs"]
mod composio;
#[path = "personal/tools.rs"]
mod tools;
#[path = "personal/devices.rs"]
mod devices;
#[path = "personal/webhooks.rs"]
mod webhooks;
#[path = "personal/google.rs"]
mod google;
#[path = "personal/trackers.rs"]
mod trackers;
#[path = "personal/discord.rs"]
mod discord;
#[path = "personal/slack.rs"]
mod slack;
#[path = "personal/lark.rs"]
mod lark;
#[path = "personal/telegram.rs"]
mod telegram;
#[path = "personal/schedules.rs"]
mod schedules;
#[path = "personal/memory.rs"]
mod memory;
#[path = "personal/work.rs"]
mod work;
#[path = "bots/orchestration.rs"]
mod orchestration;
#[path = "personal/sidebar.rs"]
mod sidebar;
const STANDARD_CLIENT: bool = false;

#[derive(PartialEq)]
enum Bots {
    Home,
    List,
    Create,
    Update,
    Delete,
    Settings,
}

struct Exit {
    code: i32,
    stdout: String,
    stderr: String,
}

fn agent_dir() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from);
    waing_host::credentials::agent_dir(
        home.as_deref(), std::env::var("WAING_CODING_AGENT_DIR").ok().as_deref()
    )
}

fn launch_binding(_: &Path) -> (&'static str, Option<std::fs::File>) {
    ("serve-personal", None)
}

const HELP: &str = r#"Waing personal Bots
  waing-bots bots list
  waing-bots bots sidebar                            Read a JSON filter object from stdin
  waing-bots bots status BOT_ID                      Check pause state and unfinished work
  waing-bots bots sharing                            Review local invitations and packages
  waing-bots bots identity                           Read a Bot identity action from stdin
  waing-bots bots work                               Read an owner work action from stdin
  waing-bots bots memory                             Read an owner memory action from stdin
  waing-bots bots schedules                          Read an owner schedules action from stdin
  waing-bots bots telegram                           Read an owner telegram action from stdin
  waing-bots bots lark                               Read an owner lark action from stdin
  waing-bots bots slack                              Read an owner slack action from stdin
  waing-bots bots discord                            Read an owner discord action from stdin
  waing-bots bots github|linear                     Read a local watch action from stdin
  waing-bots bots google                             Read an owner google action from stdin
  waing-bots bots webhooks                           Read an owner webhooks action from stdin
  waing-bots bots devices                            Read an owner devices action from stdin
  waing-bots bots tools --approve                    Call one approved remote tool from stdin
  waing-bots bots tools                              Read an owner tools action from stdin
  waing-bots bots composio                           Read an owner composio action from stdin
  waing-bots bots items                              Read an owner Item action from stdin
  waing-bots bots orchestration item list|show|add|set|comment|reassign|done|cancel
  waing-bots bots orchestration send|reply|inbox|check
  waing-bots bots chats                              Read a chat action from stdin
  waing-bots bots rooms                              Read a local group action from stdin
  waing-bots bots create|update|delete|settings       Read an action object from stdin
  waing-bots bots home BOT_ID                        Get a Home message envelope
  waing-bots bots send --approve --provider openai --model MODEL
  waing-bots bots resume --approve --provider openai --model MODEL
  waing-bots bots deliver --approve --provider openai --model MODEL [--mail-tools]
  waing-bots bots room-run --approve --provider openai --model MODEL
  waing-bots bots schedule-run --approve --provider openai --model MODEL
  waing-bots bots schedule-approve --approve --provider openai --model MODEL
  waing-bots bots schedule-revoke
  waing-bots bots handoff-approve --approve --provider openai --model MODEL --mail-tools
  waing-bots bots memory-run --approve --provider openai --model MODEL
  waing-bots bots kickoff --approve --provider openai --model MODEL

Pass one JSON object on stdin. Replace BOT_ID with the id from bots list.
For a busy owner chat, pass action queue with botId, chatId, op and text to
bots chats. Save its reply for an explicit bots resume after the active turn.
Use steer only for an active owner turn. Set chatId, the running turnId,
a fresh op and text. Acceptance places text in that turn's inbox. It never
queues a second turn. Use identity agentChoices to see unavailable agents.
Use followUpMode with botId to read the preference or add mode (steer or
queue) to change it. Use followUp with botId, chatId, turnId, op and text
to apply it. Reuse the same op and inputs after a lost reply.
Kickoff accepts a fresh Bot's original Home envelope without text. Save
that envelope and reuse it if the request is interrupted.
  create   {"name":"Atlas"}
  update   {"botId":"BOT_ID","updates":{"name":"Blue"}}
  delete   {"botId":"BOT_ID"}
  settings {"botsEnabled":false}
Use {"paused":true} in updates to pause one Bot. The settings switch affects
all Bots. Set botsEnabled to true to enable them again.
If an edit returns operation_id, expected_revision and roster_id, include
all three in the original input when retrying that edit.

For bots chats, start with {"action":"list","botId":"BOT_ID"}. Use all=true
to include closed chats. The own action lists side chats. The tree action
shows linked work. Add chatId to tree for recent history. Search accepts
{"action":"search","botId":"BOT_ID","query":"river"}. Page with offset and
limit (1 to 100). Use seen with sessionIds to clear unread marks.

The side action starts or reuses a blank Waing chat. Use open with chatId
for a fresh message envelope. To replace Home, use reset with its chatId or
adoptContinuedHome with replacedSessionId and nextSessionId. These actions
return envelopes without sending a message.

For bots rooms, use the same local botId to manage a group's rooms.
  {"action":"create","botId":"BOT_ID","name":"Work","botIds":["BOT_ID"]}
Use list to find groups. Pass groupId to read, update, reorder, newThread
or delete. Use renameThread with threadId and title. To queue a send, pass
groupId, revision, a fresh UUID as messageId, and text. Include threadId
for a side thread. Reuse the identical input on retry. Use turnRows with
operationId to inspect a reservation. Stop takes an optional targetBotId.
Pending messages stay local. These actions never start a model.

Use OPENAI_API_KEY for a live turn. Save the Home envelope privately. Add a
text field for send and pass the result on stdin. Keep the same model and
endpoint for this Home session. A timeout can leave a turn running. Retry
send with the identical input. To resume an unsent message already held by
the host, pass the original envelope without text to resume. Use home again
for a new message."#;

fn args() -> Option<Vec<String>> {
    std::env::args_os()
        .skip(1)
        .map(|v| v.into_string().ok())
        .collect()
}

fn selected<'a>(args: &[&'a str]) -> Option<(&'a str, &'a str)> {
    let args = match args {
        [base @ .., "--mail-tools"] if base.len() == 7 && matches!(base[1], "deliver" | "handoff-approve") => base,
        [_, "handoff-approve", ..] => return None,
        _ => args,
    };
    match args {
        [
            "bots",
            action,
            "--approve",
            "--provider",
            "openai",
            "--model",
            model,
        ] if matches!(*action, "send" | "resume" | "kickoff" | "deliver" | "memory-run" | "room-run" | "schedule-run" | "schedule-approve" | "handoff-approve")
            && !model.is_empty()
            && !model.starts_with('-')
            && !model.chars().any(char::is_control) =>
        {
            Some((*action, *model))
        }
        _ => None,
    }
}

fn provider() -> Option<OpenAi> {
    let args = args()?;
    let (_, model) = selected(&args.iter().map(String::as_str).collect::<Vec<_>>())?;
    owner::openai(model)
}

/// A grant belongs to a running managed owner. Never autostart a replacement
/// while looking up the roster or transmitting the provider bootstrap.
fn managed() -> Result<(owner::Client, Value), &'static str> {
    let root = agent_dir().ok_or(owner::DOWN)?;
    let helper = waing_bots_wire::native::sibling("waing-bots-host").map_err(|_| owner::DOWN)?;
    let result = std::process::Command::new(helper).env_clear().arg("service-status").arg(root)
        .stdin(std::process::Stdio::null()).output().map_err(|_| owner::DOWN)?;
    if !result.status.success() { return Err(owner::DOWN); }
    let status: Value = serde_json::from_slice(&result.stdout).map_err(|_| owner::BAD)?;
    if !owner::id(&status["instance"]) || status["ready"] != true { return Err(owner::DOWN); }
    let mut client = owner::Client { instance:status["instance"].as_str().map(str::to_owned), ..Default::default() };
    let (_, view) = owner::first_page(&mut client)?;
    if view["host"]["instance"] != status["instance"] { return Err("stale_revision"); }
    Ok((client, view))
}

fn handoff() -> Result<Value, &'static str> {
    let input = owner::input().ok_or("invalid_request")?;
    if input.as_object().is_none_or(|m| m.len() != 4)
        || !["botId", "sessionId", "messageId", "itemId"].iter().all(|k| owner::id(&input[*k])) {
        return Err("invalid_request");
    }
    let (mut client, view) = managed()?;
    let q = json!({"panel":"handoff-approve", "instance":view["host"]["instance"],
        "roster":view["roster_id"], "bot":input["botId"], "session":input["sessionId"],
        "message_id":input["messageId"], "item":input["itemId"]});
    let provider = provider().ok_or("provider_required")?;
    let data = client.panel_with(&q, Some(provider))?;
    if data != json!({"message_id":q["message_id"],"delivery":"reserved"}) {
        return Err(owner::BAD);
    }
    Ok(data)
}

fn bot_panel(bot: &str, panel: &str) -> Result<Value, &'static str> {
    if !owner::id(&json!(bot)) {
        return Err("invalid_request");
    }
    let mut client = owner::Client::default();
    let (revision, view) = owner::first_page(&mut client)?;
    let roster = &view["roster_id"];
    let data = client.panel(&json!({"panel":panel,"bot":bot,"roster":roster}))?;
    if panel == "status" {
        if data.as_object().is_none_or(|m| m.len() != 4)
            || !data["enabled"].is_boolean()
            || !data["paused"].is_boolean()
            || data["unfinished"].as_u64().is_none()
            || data["revision"].as_u64().is_none()
        {
            return Err(owner::BAD);
        }
        if data["revision"] != revision || data["enabled"] != view["enabled"] {
            return Err("stale_revision");
        }
        return Ok(data);
    }
    if !owner::id(&data["id"]) {
        return Err(owner::BAD);
    }
    Ok(json!({"bot":bot,"roster":roster,"session":data["id"],"op":owner::nonce()?}))
}

#[test]
fn delivery_requires_the_known_shape_for_the_requested_message() {
    let id = json!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
    let valid = |response: Value| delivery_result(response, &id).is_ok();
    for state in ["checked", "pending", "uncertain", "admitted"] {
        assert!(valid(json!({"message_id":id,"delivery":state})));
        assert!(!valid(json!({"message_id":id,"delivery":state,"cursor":1})));
    }
    for state in ["failed", "canceled"] {
        assert!(valid(json!({"message_id":id,"delivery":state,"cursor":1})));
        assert!(!valid(json!({"message_id":id,"delivery":state,"cursor":1,"reply":"done"})));
    }
    let settled = json!({"message_id":id,"delivery":"settled","cursor":1,"reply":"done"});
    assert!(valid(settled.clone()));
    for (field, value) in [
        ("message_id",json!("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")),
        ("delivery",json!("ok")), ("cursor",json!(0)), ("cursor",json!("1")),
        ("reply",json!(" ")), ("extra",json!(false)),
    ] {
        let mut changed = settled.clone();
        changed[field] = value;
        assert!(!valid(changed));
    }
}

fn delivery_result(result: Value, id: &Value) -> Result<Value, &'static str> {
    let fields = result.as_object().ok_or(owner::BAD)?.len();
    let cursor = result["cursor"].as_i64().is_some_and(|n| n > 0);
    let valid = match result["delivery"].as_str() {
        Some("checked" | "pending" | "uncertain" | "admitted") => fields == 2,
        Some("canceled" | "failed") => fields == 3 && cursor,
        Some("settled") => fields == 4 && cursor
            && result["reply"].as_str().is_some_and(|text| !text.trim().is_empty()),
        _ => false,
    };
    if &result["message_id"] != id || !valid {
        return Err(owner::BAD);
    }
    Ok(result)
}

fn turn(action: &str, mail_tools: bool) -> Result<Value, &'static str> {
    let mut q = owner::input().ok_or("invalid_request")?;
    let send = action == "send";
    if q.as_object().is_none_or(|m| m.len() != 4 + usize::from(send))
        || ["bot", "roster", "session", if action == "deliver" { "message_id" } else { "op" }]
            .iter()
            .any(|key| !owner::id(&q[*key]))
        || (send && q["text"].as_str().is_none_or(|s| s.trim().is_empty()))
    {
        return Err("invalid_request");
    }
    let mut client = owner::Client {
        roster: q["roster"].as_str().map(str::to_owned),
        ..Default::default()
    };
    q["panel"] = json!(action);
    if mail_tools { q["mail_tools"] = json!(true); }
    let result = client.panel(&q)?;
    if action == "deliver" {
        return delivery_result(result, &q["message_id"]);
    }
    if action=="room-run" {
        if result["op"]!=q["op"] || result.as_object().is_none_or(|m|m.len()!=3)
            || !match result["state"].as_str() {
                Some("completed")=>result["reply"].as_str().is_some_and(|s|!s.trim().is_empty()),
                Some("uncertain"|"admitted"|"stopping"|"stopped"|"cancelled"|"failed")=>result["reply"].is_null(),
                _=>false
            } {return Err(owner::BAD);}
        return Ok(result);
    }
    let reply = result["reply"].as_str().ok_or(owner::BAD)?;
    Ok(json!({"op":q["op"],"reply":reply}))
}

fn message(result: Result<Value, &'static str>) -> Exit {
    let (code, body) = match result {
        Ok(body) => (0, body),
        Err(e) => (
            if e == "invalid_request" { 2 } else { 1 },
            json!({"error":e}),
        ),
    };
    Exit {
        code,
        stdout: format!("{body}\n"),
        stderr: String::new(),
    }
}

fn channel_command(args:&[&str])->bool {
    matches!(args,["bots","orchestration",..])
}

fn run(args: &[&str]) -> Exit {
    if std::env::var_os("WAING_BOT_CHANNEL").is_some() && !channel_command(args) {
        return message(Err("access_denied"));
    }
    match args {
        ["bots", "list"] => owner::run(Bots::List, true),
        ["bots", "sidebar"] => message(sidebar::read()),
        ["bots", "sharing"] => message(sharing::run()),
        ["bots", "identity"] => message(identity::run()),
        ["bots", "work"] => message(work::run()),
        ["bots", "memory"] => message(memory::run()),
        ["bots", "schedules"] => message(schedules::run()),
        ["bots", "schedule-revoke"] => message(schedules::grant(false)),
        ["bots", "telegram"] => message(telegram::run()),
        ["bots", "lark"] => message(lark::run()),
        ["bots", "slack"] => message(slack::run()),
        ["bots", "discord"] => message(discord::run()),
        ["bots", kind @ ("github" | "linear")] => message(trackers::run(kind)),
        ["bots", "google"] => message(google::run()),
        ["bots", "webhooks"] => message(webhooks::run()),
        ["bots", "devices"] => message(devices::run()),
        ["bots", "tools"] => message(tools::run(false)),
        ["bots", "tools", "--approve"] => message(tools::run(true)),
        ["bots", "composio"] => message(composio::run()),
        ["bots", "items"] => message(owner_items::run()),
        ["bots", "orchestration", tail @ ..] => message(orchestration::run(tail)),
        ["bots", "chats"] => message(chats::run()),
        ["bots", "rooms"] => message(rooms::run()),
        ["bots", "create"] => owner::run(Bots::Create, true),
        ["bots", "update"] => owner::run(Bots::Update, true),
        ["bots", "delete"] => owner::run(Bots::Delete, true),
        ["bots", "settings"] => owner::run(Bots::Settings, true),
        ["bots", panel @ ("home" | "status"), bot] => message(bot_panel(bot, panel)),
        _ => message(
            selected(args)
                .ok_or("invalid_request")
                .and_then(|(action, _)| match action {
                    "memory-run"=>memory::manual(),
                    "schedule-run"=>schedules::execute(),
                    "schedule-approve"=>schedules::grant(true),
                    "handoff-approve"=>handoff(),
                    _=>turn(action,args.last()==Some(&"--mail-tools")),
                }),
        ),
    }
}

fn main() -> ExitCode {
    let args = args().unwrap_or_default();
    let argv: Vec<_> = args.iter().map(String::as_str).collect();
    match argv.as_slice() {
        ["--help"] | ["bots", "--help"] => println!("{HELP}"),
        ["--version"] => println!("Waing {} (personal Bots)", env!("CARGO_PKG_VERSION")),
        command => {
            let result = run(command);
            print!("{}", result.stdout);
            eprint!("{}", result.stderr);
            return ExitCode::from(result.code as u8);
        }
    }
    ExitCode::SUCCESS
}

#[test]
fn mail_tools_require_explicit_delivery_approval() {
    let mut argv=["bots","deliver","--approve","--provider","openai","--model","fixture","--mail-tools"];
    assert_eq!(selected(&argv),Some(("deliver","fixture")));
    assert_eq!(selected(&argv[..7]),Some(("deliver","fixture")));
    for action in ["send","kickoff","resume","memory-run"] {
        argv[1]=action;
        assert!(selected(&argv).is_none());
    }
}

#[test]
fn group_delivery_requires_approval_and_has_no_mail_tools() {
    let args = ["bots","room-run","--approve","--provider","openai","--model","fixture","--mail-tools"];
    assert_eq!(selected(&args[..7]),Some(("room-run","fixture")));
    assert_eq!(selected(&args),None);
    assert_eq!(selected(&["bots","room-run"]),None);
}

#[test]
fn bot_channel_is_limited_to_orchestration() {
    assert!(channel_command(&["bots","orchestration","inbox"]));
    assert!(!channel_command(&["bots","sharing"]));
    assert!(!channel_command(&["bots","room-run"]));
    assert!(!channel_command(&["bots","list"]));
}
