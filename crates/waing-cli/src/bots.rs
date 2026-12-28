//! Interactive controls for the standard CLI. The personal build uses the
//! same framed owner protocol with a separate entry point and launch policy.
use waing_bots_wire::MAX_BODY;
use serde_json::{Value, json};
use std::io::Read;
mod owner;
pub(crate) mod interactive;
pub(crate) mod orchestration;
use owner::{BAD, DOWN, Client, Unique, id, list, request, send};
pub(crate) use owner::{nonce, run};
pub(crate) fn valid_id(value: &Value) -> bool { owner::id(value) }
const STANDARD_CLIENT: bool = true;
use waing_host::{
    cli::{Bots, Exit},
    interactive::Setting,
};

mod controls;
pub(crate) use controls::read_page;

// Use exactly the explicit interactive provider choice admitted by the app.
// Do not relay the process environment to any helper or reuse another app's key.
fn provider() -> Option<waing_host::openai::OpenAi> {
    use waing_host::cli::{self, Mode, Request};
    let args: Vec<_> = std::env::args().skip(1).collect();
    let mut selected = None;
    cli::main(
        &args.iter().map(String::as_str).collect::<Vec<_>>(),
        env!("CARGO_PKG_VERSION"),
        |req| {
            if let Request::Launch(Mode::Interactive, _, opts) = req
                && opts.trust == Some(true)
                && !opts.offline
            {
                let flag = |key: &str| {
                    opts.flags
                        .iter()
                        .rev()
                        .find(|(k, _)| *k == key)
                        .and_then(|(_, v)| *v)
                };
                if flag("--provider") == Some("openai")
                    && let Some(model) = flag("--model")
                {
                    selected = owner::openai(model);
                }
            }
            Exit {
                code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }
        },
    );
    selected
}

// The profile must already contain an explicit, private account binding.
// Never resolve a stored key for a custom or loopback endpoint.
fn configure_telegram(root: &std::path::Path) -> Option<std::fs::File> {
    use std::fs::{File, Permissions};
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    use waing_host::credentials::{RefreshFailed, Request, Store};
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let dir = root.symlink_metadata().ok()?;
    if !dir.is_dir() || dir.uid() != uid || dir.mode() & 0o022 != 0 {
        return None;
    }
    let path = root.join("telegram.json");
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .ok()?;
    let m = file.metadata().ok()?;
    if !m.is_file()
        || m.uid() != uid
        || m.nlink() != 1
        || m.mode() & 0o7777 != 0o600
        || m.len() > MAX_BODY as u64
    {
        return None;
    }
    let Unique(mut cfg) = serde_json::from_reader(file.take((MAX_BODY + 1) as u64)).ok()?;
    if cfg["from_store"] != true
        || cfg["telegram"].as_object()?.keys().any(|k| k != "token")
        || cfg["model"]
            .as_object()?
            .keys()
            .any(|k| !matches!(k.as_str(), "name" | "api_key"))
    {
        return None;
    }
    let store = Store::new(root);
    let telegram = store
        .resolve(
            Request {
                provider: "telegram",
                offline: true,
                ..Default::default()
            },
            || 0,
            |_| Err(RefreshFailed),
        )
        .ok();
    let model = store.openai(None, None).ok();
    // Remove materialized keys if the source has been revoked.
    cfg["telegram"].as_object_mut()?.shift_remove("token");
    cfg["model"].as_object_mut()?.shift_remove("api_key");
    if let (Some(token), Some(key)) = (
        telegram.as_ref().and_then(|s| s.secret()),
        model.as_ref().and_then(|s| s.secret()),
    ) {
        cfg["telegram"]["token"] = json!(token.expose());
        cfg["model"]["api_key"] = json!(key.expose());
    }
    let mut tmp = tempfile::NamedTempFile::new_in(root).ok()?;
    tmp.as_file()
        .set_permissions(Permissions::from_mode(0o600))
        .ok()?;
    serde_json::to_writer(&mut tmp, &cfg).ok()?;
    tmp.as_file().sync_all().ok()?;
    let latest = path.symlink_metadata().ok()?;
    if (m.dev(), m.ino()) != (latest.dev(), latest.ino()) {
        return None;
    }
    let fresh = tmp.persist(path).ok()?;
    File::open(root).ok()?.sync_all().ok()?;
    Some(fresh)
}

fn launch_binding(root: &std::path::Path) -> (&'static str, Option<std::fs::File>) {
    ("serve-app", configure_telegram(root))
}

pub fn names() -> Result<Vec<String>, &'static str> {
    let v = list(&mut Client::default(), true)?;
    if v["enabled"] == false {
        return Ok(vec![]);
    }
    Ok(v["bots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["name"].as_str().unwrap().into())
        .collect())
}
fn choice(label: String, request: Value, confirm: Option<String>) -> Setting {
    Setting {
        label,
        request: Some(request.to_string()),
        confirm,
    }
}

fn snapshot(view: &Value, action: &str, mut input: Value) -> Result<Value, &'static str> {
    input["operation_id"] = json!(nonce()?);
    input["expected_revision"] = view["revision"].clone();
    input["roster_id"] = view["roster_id"].clone();
    Ok(json!({"action":action,"input":input}))
}

fn text(v: &Value) -> &str {
    v.as_str().unwrap_or_default()
}

fn activity_pages(name: &str, data: &Value) -> Vec<Value> {
    let mut pages = Vec::new();
    for (key, label) in [
        ("items", "Items"),
        ("work", "Work"),
        ("history", "History"),
        ("replies", "Replies"),
        ("memory", "Memory"),
        ("rooms", "Rooms"),
    ] {
        let mut lines = Vec::new();
        if key == "replies" && data["telegram"].is_string() {
            lines.push(format!("Telegram · {}", text(&data["telegram"])))
        }
        if key == "memory" {
            if let Some(note) = data["memory"]["text"].as_str().filter(|s| !s.is_empty()) {
                lines.push(note.into());
            }
            if let Some(changes) = data["memory"]["changes"].as_array() {
                for c in changes {
                    lines.push(format!(
                        "{} · +{} −{}",
                        text(&c["by"]),
                        c["added"],
                        c["removed"]
                    ))
                }
            }
        }
        if let Some(rows) = data[key].as_array() {
            for row in rows {
                lines.push(match key {
                    "rooms" => format!("{} · {} pending", text(&row["name"]), row["pending"]),
                    "items" => format!(
                        "{}{} · {}",
                        if row["unread"] == true {
                            "Unread · "
                        } else {
                            ""
                        },
                        text(&row["title"]),
                        text(&row["status"])
                    ),
                    "work" => format!(
                        "{} · {} · generation {}",
                        text(&row["title"]),
                        text(&row["state"]),
                        row["generation"]
                    ),
                    "history" => format!(
                        "{} · {} · {} events",
                        text(&row["rule"]),
                        text(&row["status"]),
                        row["events"]
                    ),
                    _ => text(&row["state"]).into(),
                });
            }
        }
        if lines.is_empty() {
            lines.push(
                if data.is_null() {
                    "Unavailable"
                } else {
                    "No entries"
                }
                .into(),
            )
        }
        pages.push(json!({"label":label,"title":format!("{label} · {name}"),"body":lines.join("\n"),"choices":[]}));
    }
    pages
}

fn bot_menu(
    name: &str,
    base: &Value,
    detail: &Value,
    activity: &Value,
) -> Result<Setting, &'static str> {
    let active = detail["enabled"] == true && detail["paused"] == false;
    let state = if detail["enabled"] == false {
        "Off"
    } else if !active {
        "Paused"
    } else {
        "On"
    };
    let summary = format!(
        "{state} · {} unfinished",
        detail["unfinished"].as_u64().ok_or(BAD)?
    );
    let roots = detail["chats"].as_array().ok_or(BAD)?;
    let home = roots
        .iter()
        .find(|root| root["home"] == true)
        .unwrap_or(&Value::Null);
    let conversation = |root: &Value, is_home: bool| -> Result<Value, &'static str> {
        let mut choices = vec![];
        let mut input = base.clone();
        input["session"] = json!(text(&root["id"]));
        if active && id(&root["id"]) {
            if id(&root["resume"]) {
                let mut resume = input.clone();
                resume["op"] = root["resume"].clone();
                choices.push(json!({"label":"Resume unsent message","confirm":"Send this unsent message now?","request":{"action":"resume","input":resume}}));
            }
            let mut send = input.clone();
            send["op"] = json!(nonce()?);
            choices.push(json!({"label":"Send message","request":{"action":"send","input":send,"prompt":format!("Message for {name}")}}));
            if id(&home["id"]) {
                if is_home {
                    choices.push(json!({"label":"Reset Home","confirm":"Replace this Home with a new conversation?","request":{"action":"reset","input":input}}));
                } else {
                    input["next"] = root["id"].clone();
                    input["session"] = home["id"].clone();
                    choices.push(json!({"label":"Make Home","confirm":"Replace the current Home with this conversation?","request":{"action":"adopt","input":input}}));
                }
            }
        }
        let title = if is_home { "Home" } else { "Side chat" };
        let label = if is_home {
            "Open Home".into()
        } else {
            format!(
                "Side chat · {} {}",
                text(&root["title"]),
                if root["unread"] == true {
                    "(unread)"
                } else {
                    ""
                }
            )
        };
        Ok(
            json!({"label":label,"title":format!("{title} · {name}"),"body":text(&root["history"]),"choices":choices}),
        )
    };
    let mut choices = vec![conversation(home, true)?];
    if active {
        choices.push(json!({"label":"New side chat","request":{"action":"side","input":base}}))
    }
    for root in roots.iter().filter(|r| r["home"] == false) {
        choices.push(conversation(root, false)?)
    }
    let mut pages = activity_pages(name, activity);
    if active && id(&home["id"]) && activity["items"].is_array() {
        pages[0]["choices"] = controls::items(base, home, &activity["items"])?;
    }
    choices.extend(pages);
    let label = format!("{name} · {summary}");
    let body = format!(
        "{summary}\nAvatar · {}   Outfit · {}",
        text(&detail["avatar"]),
        text(&detail["outfit"])
    );
    Ok(choice(
        label.clone(),
        json!({"panel":true,"label":label,"title":format!("Bots · {name}"),"body":body,"choices":choices}),
        None,
    ))
}

pub fn settings() -> Result<Vec<Setting>, &'static str> {
    let mut client = Client::default();
    let view = list(&mut client, false)?;
    let on = view["enabled"] == true;
    let mut page = vec![choice(
        if on {
            "Bots are on. Turn them off (Skip)"
        } else {
            "Bots are off. Turn them on"
        }
        .into(),
        snapshot(&view, "settings.update", json!({"botsEnabled":!on}))?,
        on.then(|| "Turn Bots off? Bots stop working until you turn them on.".into()),
    )];
    if on {
        page.push(choice(
            "New bot".into(),
            snapshot(&view, "bots.create", json!({"name":""}))?,
            None,
        ))
    }
    let bots = view["bots"].as_array().ok_or(BAD)?;
    if on && bots.is_empty() {
        page.push(Setting {
            label: "Bot settings unavailable until you create a bot.".into(),
            request: None,
            confirm: None,
        });
    }
    for b in bots {
        let (id, name) = (&b["id"], b["name"].as_str().ok_or(BAD)?);
        let paused = b["paused"] == true;
        let base = json!({"bot":id,"roster":view["roster_id"]});
        let mut q = base.clone();
        q["panel"] = json!("detail");
        let detail = match client.panel(&q) {
            Ok(d) => d,
            Err(_) => {
                q["panel"] = json!("status");
                client.panel(&q)?
            }
        };
        if detail["revision"] != view["revision"]
            || detail["paused"] != b["paused"]
            || detail["enabled"] != view["enabled"]
        {
            return Err("stale_revision");
        }
        if on {
            page.push(choice(
                format!(
                    "{} {name} · {} unfinished",
                    if paused { "Resume" } else { "Pause" },
                    detail["unfinished"].as_u64().ok_or(BAD)?
                ),
                snapshot(
                    &view,
                    "bots.update",
                    json!({"botId":id,"updates":{"paused":!paused}}),
                )?,
                None,
            ));
            let mut rename = snapshot(&view, "bots.update", json!({"botId":id,"updates":{}}))?;
            rename["prompt"] = json!("New name");
            page.push(choice(format!("Rename {name}"), rename, None));
            page.push(choice(
                format!("Delete {name}"),
                snapshot(
                    &view,
                    "bots.delete",
                    json!({"botId":id,"deleteFolder":false}),
                )?,
                Some(format!("Delete {name}? Its folder is kept.")),
            ));
        }
        if !detail["chats"].is_array() {
            page.push(Setting {
                label: format!("{name} · details unavailable"),
                request: None,
                confirm: None,
            });
            continue;
        }
        if on {
            for (action, label) in [("avatar", "Avatar"), ("outfit", "Outfit")] {
                page.push(choice(
                    format!("{label} · {name} · {}", text(&detail[action])),
                    json!({"action":action,"input":base,"prompt":format!("New {action}")}),
                    None,
                ));
            }
        }
        q["panel"] = json!("activity");
        let activity = client.panel(&q).unwrap_or(Value::Null);
        page.push(bot_menu(name, &base, &detail, &activity)?);
        if on {
            let home=detail["chats"].as_array().and_then(|rows|rows.iter().find(|row|row["home"]==true))
                .and_then(|row|row.get("id")).filter(|v|owner::id(v));
            for (section,label) in [("launch","Agent and launch defaults"),("permissions","Permissions and abilities"),
                ("connectors","Connectors"),("schedules","Schedules and automations")] {
                if section=="permissions" && home.is_none(){continue;}
                page.push(choice(format!("{label} · {name}"),json!({"settingsPage":{
                    "view":"settings","section":section,"base":base,"session":home}}),None));
            }
            if !paused && let Some(session)=home {
                page.push(choice(format!("First job · {name}"),json!({"action":"kickoff","input":{
                    "bot":id,"roster":view["roster_id"],"session":session,"op":nonce()?}}),
                    Some(format!("Send the first job for {name} using the approved chat provider?"))));
            }
        }
    }
    Ok(page)
}

fn panel_action(action: &str, mut input: Value, typed: &Value) -> Result<String, &'static str> {
    let mut client = Client {
        roster: input["roster"].as_str().map(str::to_owned),
        ..Default::default()
    };
    if matches!(action, "avatar" | "outfit" | "send") {
        input["text"] = typed.clone()
    }
    if matches!(action, "send" | "resume" | "kickoff") && !id(&input["session"]) {
        return Err("chat_replaced");
    }
    input["panel"] = json!(action);
    let result = client.panel(&input)?;
    Ok(match action {
        "send" | "resume" | "kickoff" => result["reply"].as_str().ok_or(BAD)?.to_owned(),
        "side" if id(&result["id"]) => "Created side chat".into(),
        "reset" | "adopt" if id(&result["id"]) => "Updated Home".into(),
        "avatar" | "outfit" if result[action].is_string() => format!("Updated {action}"),
        _ => return Err(BAD),
    })
}

pub fn act(raw: &str) -> String {
    let Ok(r) = serde_json::from_str::<Value>(raw) else {
        return "Bots request failed".into();
    };
    let name = text(&r["action"]);
    let mut input = r["input"].clone();
    let action = match name {
        "itemControl" => return controls::act(&r),
        "settingsControl" => return controls::settings::act(&r),
        "bots.create" => Bots::Create,
        "bots.update" => {
            if r["text"].is_string() {
                input["updates"]["name"] = r["text"].clone()
            }
            Bots::Update
        }
        "bots.delete" => Bots::Delete,
        "settings.update" => Bots::Settings,
        "send" | "resume" | "kickoff" | "side" | "reset" | "adopt" | "avatar" | "outfit" => {
            return panel_action(name, input, &r["text"]).unwrap_or_else(|e| match e {
                "bots_disabled" => "Bots are off".into(),
                "bot_paused" => "Bot is paused".into(),
                "provider_required" => "Sending needs an approved OpenAI chat with a model.".into(),
                "provider_error" => "The provider did not return a reply.".into(),
                _ => format!(
                    "Bots request unconfirmed ({e}). Reopen the panel to check saved state."
                ),
            });
        }
        _ => return "Bots request failed".into(),
    };
    let Some((q, roster)) = request(&action, input.clone()) else {
        return "Bots request failed".into();
    };
    let mut c = Client {
        roster,
        ..Default::default()
    };
    let mut retry=c.roster.as_ref().map(|_|json!({"expected_revision":input["expected_revision"],"operation_id":input["operation_id"],"roster_id":input["roster_id"]}));
    let gone = if action == Bots::Delete {
        list(&mut Client::default(), false).ok().and_then(|v| {
            v["bots"]
                .as_array()?
                .iter()
                .find(|b| b["id"] == input["botId"])
                .and_then(|b| b["name"].as_str().map(String::from))
        })
    } else {
        None
    };
    let result = send(&mut c, q, &mut retry);
    told(
        &action,
        name,
        &input,
        result,
        c.committed,
        retry.as_ref(),
        gone.as_deref(),
    )
}
/// What the panel says about a Settings choice. A choice that may have been
/// carried out is never offered again, because a new request would be a new
/// operation; the exact command that finishes it is shown instead.
fn told(
    action: &Bots,
    name: &str,
    input: &Value,
    result: Result<Value, &'static str>,
    committed: bool,
    retry: Option<&Value>,
    gone: Option<&str>,
) -> String {
    match result {
        Ok(v) => {
            let bot = v["bot"]["name"].as_str().unwrap_or("bot");
            match action {
                Bots::Create => format!("Created {bot}"),
                Bots::Update if input["updates"]["name"].is_string() => format!("Renamed {bot}"),
                Bots::Update if v["bot"]["paused"] == true => format!("Paused {bot}"),
                Bots::Update => format!("Resumed {bot}"),
                Bots::Delete => format!("Deleted {}", gone.unwrap_or("the bot")),
                _ if v["enabled"] == true => "Bots are on".into(),
                _ => "Bots are off".into(),
            }
        }
        // As in `run`: the operation may have been carried out, so only the
        // same operation may finish it.
        Err(code)
            if committed
                || matches!(
                    code,
                    DOWN | BAD | "host_error" | "storage_error" | "home_error" | "host_busy"
                ) =>
        {
            let what = if code == DOWN {
                "Bots host unavailable".to_owned()
            } else {
                format!("Bots request failed: {code}")
            };
            let Some(retry) = retry.and_then(Value::as_object) else {
                return what;
            };
            let mut again = input.clone();
            if let Some(fields) = again.as_object_mut() {
                fields.extend(retry.clone());
            }
            format!(
                "{what}. It may have been carried out, and a new choice would repeat it. To finish it, run waing bots --action {name} with this input: {again}"
            )
        }
        Err(DOWN) => "Bots host unavailable".into(),
        Err(code) => format!("Bots request failed: {code}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cleared_note_still_shows_the_edit_that_cleared_it() {
        let pages = activity_pages(
            "Atlas",
            &json!({"memory":{"text":"","revision":2,
            "changes":[{"by":"owner","added":0,"removed":1}]}}),
        );
        let note = pages.iter().find(|p| p["label"] == "Memory").unwrap();
        assert!(text(&note["body"]).contains("owner · +0 −1"));
    }

    /// A Settings choice that may have been carried out is finished with the
    /// same operation, never sent again as a new one.
    #[test]
    fn an_unfinished_choice_shows_the_command_that_finishes_it() {
        let retry = json!({"expected_revision":4,"operation_id":"op-7","roster_id":"r-1"});
        let input = json!({"name":""});
        for (code, committed) in [("home_error", true), (DOWN, false), (BAD, false)] {
            let text = told(
                &Bots::Create,
                "bots.create",
                &input,
                Err(code),
                committed,
                Some(&retry),
                None,
            );
            assert!(!text.contains("choose it again"), "{text}");
            assert!(
                text.contains("waing bots --action bots.create"),
                "{text}"
            );
            let shown: Value =
                serde_json::from_str(text.rsplit_once("input: ").unwrap().1).unwrap();
            assert_eq!(
                shown,
                json!({"name":"","expected_revision":4,"operation_id":"op-7","roster_id":"r-1"})
            );
        }
        // Refused outright: nothing happened, so it can simply be chosen again.
        let text = told(
            &Bots::Create,
            "bots.create",
            &input,
            Err("bot_name_taken"),
            false,
            Some(&retry),
            None,
        );
        assert_eq!(text, "Bots request failed: bot_name_taken");
    }
}
