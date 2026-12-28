//! E19 installed runner caller. See e19.md for the separate observation boundary.
use waing_bots_host::{Host, session_adapter::EXECUTOR, supervisor::Supervisor, turns::Audience};
use waing_bots_wire::{Actor, Command};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::Path,
    process::Child,
    time::{Duration, Instant},
};
use waing_host::openai::Bedrock;

type Check<T> = Result<T, &'static str>;
#[path = "../../e19_fixture.rs"] mod e19_fixture;
use e19_fixture::*;

fn owner(bot: &str) -> Actor {
    Actor {
        bot: bot.into(),
        host: "local".into(),
        tenant: "local".into(),
        person: "owner".into(),
        role: "owner".into(),
        origin: "terminal".into(),
        grant_revision: 0,
        policy_revision: 0,
    }
}

fn create(host: &Host, name: &str, revision: usize) -> Check<(String, String)> {
    let body = json!({"major":1,"action":"bots.create","target":"local","name":name,
        "operation_id":format!("make-{name}"),"expected_revision":revision})
    .to_string();
    let frame = [&(body.len() as u32).to_be_bytes()[..], body.as_bytes()].concat();
    let request = waing_bots_wire::decode(&frame).map_err(|_| "command")?;
    host.apply(Command {
        actor: owner("local"),
        request,
    })
    .map_err(|_| "create")?;
    let roster = host.roster(&Audience::Owner).map_err(|_| "roster")?;
    let (bot, _) = roster.into_iter().find(|(_, n)| n == name).ok_or("bot")?;
    let session = host
        .chats(&bot, Audience::Owner)
        .home(EXECUTOR)
        .map_err(|_| "home")?
        .id;
    Ok((bot, session))
}

struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn save(path: &Path, value: Value) -> Check<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| "receipt path")?;
    file.write_all(value.to_string().as_bytes())
        .and_then(|_| file.sync_all())
        .map_err(|_| "receipt write")
}

#[cfg(debug_assertions)]
fn run(model: &str, runner: &Path, port: u16, dir: &Path) -> Check<()> {
    if !runner.is_absolute() || !runner.is_file() || !dir.is_absolute() {
        return Err("paths");
    }
    let client = Bedrock::loopback(model, port)
        .map_err(|_| "relay")?
        .with_generation_params(json!({"max_tokens":2048}))
        .map_err(|_| "cap")?;
    fs::DirBuilder::new()
        .mode(0o700)
        .create(dir)
        .map_err(|_| "fresh directory required")?;
    let profile = dir.join(".waing");
    fs::DirBuilder::new()
        .mode(0o700)
        .create(&profile)
        .map_err(|_| "profile")?;
    let host = waing_bots_host::open(&profile).map_err(|_| "host")?;
    let actors = [create(&host, "Atlas", 0)?, create(&host, "Iris", 1)?];
    if actors[0].0 == actors[1].0 || actors[0].1 == actors[1].1 {
        return Err("isolation");
    }
    let id = || {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).map_err(|_| "id")?;
        Ok::<_, &'static str>(format!("{:032x}", u128::from_be_bytes(bytes)))
    };
    let items = [id()?, id()?];
    let ops = [id()?, id()?];
    if items[0] == items[1] || ops[0] == ops[1] {
        return Err("duplicate");
    }
    let assign = |i: usize| {
        let (bot, session) = &actors[i];
        let ticket = host
            .assign_board_item(bot, session, &items[i], TITLE[i])
            .map_err(|_| "assign")?;
        save(
            &dir.join(format!("assignment-{i}.json")),
            json!({
                "receipt":ticket.receipt(),"session":session,"operation":ops[i]
            }),
        )?;
        Ok::<_, &'static str>(ticket)
    };
    let tickets = [assign(0)?, assign(1)?];
    let mut complete = Vec::new();
    for i in 0..2 {
        let (bot, session) = &actors[i];
        let supervisor = Supervisor::bedrock(&host, client.clone()).map_err(|_| "provider")?;
        let (attempt, child) = supervisor
            .launch_chat(runner, &owner(bot), session)
            .map_err(|_| "launch")?;
        let mut guard = Runner(child);
        let mut turn = supervisor
            .submit_board_assignment(&attempt, &tickets[i], &ops[i], &task(i, &items[1 - i]))
            .map_err(|_| "admission")?;
        let deadline = Instant::now() + Duration::from_secs(120);
        let result = loop {
            if Instant::now() >= deadline || guard.0.try_wait().map_err(|_| "runner")?.is_some() {
                return Err("unsettled");
            }
            if let Some(done) = turn.advance(&attempt).map_err(|_| "advance")? {
                break done;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let raw = Supervisor::bedrock(&host, client.clone())
            .map_err(|_| "reader")?
            .settlement(&attempt, &ops[i])
            .map_err(|_| "settlement")?
            .ok_or("missing")?;
        if result.admission()["operation_id"] != ops[i]
            || result.admission()["status"] != "accepted"
            || format!("{:x}", Sha256::digest(raw.as_bytes())) != result.settlement_sha256()
        {
            return Err("settlement mismatch");
        }
        let calls: Vec<_> = result
            .observations()
            .iter()
            .map(|c| {
                json!({
                    "sequence":c.sequence,"action":c.action,"item":c.item_id,
                    "id":c.call_id,"error":c.error
                })
            })
            .collect();
        save(
            &dir.join(format!("turn-{i}.json")),
            json!({
                "session":attempt.session,"generation":attempt.generation,
                "operation":ops[i],"settlement":result.settlement_sha256(),"calls":calls
            }),
        )?;
        complete.push(result);
    }
    let answer = host
        .collect_board_findings(&tickets, [&complete[0], &complete[1]])
        .map_err(|_| "collection")?;
    save(&dir.join("collection.json"), json!({"answer":answer}))?;
    if answer != format!("{}: {}\n{}: {}", TITLE[0], FINDING[0], TITLE[1], FINDING[1]) {
        return Err("unexpected finding");
    }
    writeln!(std::io::stdout().lock(), "{answer}").map_err(|_| "output")
}

#[cfg(not(debug_assertions))]
fn main() -> Check<()> {
    Err("This diagnostic requires a debug build with loopback support")
}

#[cfg(debug_assertions)]
fn main() -> Check<()> {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let [mode, model, runner, port, dir] = args.as_slice() else {
        return Err("args");
    };
    if mode != "--run"
        || !matches!(
            model.as_str(),
            "global.xai.grok-4.7" | "us.amazon.nova-pro-v1:0"
        )
    {
        return Err("route");
    }
    run(
        model,
        Path::new(runner),
        port.parse().map_err(|_| "port")?,
        Path::new(dir),
    )
}
