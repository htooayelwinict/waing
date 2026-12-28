//! Native entry for qualified local commands. No implicit provider or Python fallback.
mod bots;
mod google;
mod compose;
mod coordination;
#[cfg(unix)]
mod orchestration;
mod features;
mod launch;
mod logs;
mod recovery;
mod service;
#[cfg(feature="managed-runs")]
mod waingd;
mod upgrade;
use compose::agent_dir;
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt::Write,
    process::ExitCode,
};
use waing_host::cli::{self, Exit, Request};

fn catalog(providers: bool, verbose: bool) -> String {
    let mut entries = compose::registry::catalog(agent_dir().as_deref());
    let mut out = String::new();
    if providers {
        let links: BTreeMap<String, [String; 2]> = serde_json::from_str(waing_host::models::PROVIDER_LINKS)
        .expect("bundled provider metadata");
        for name in entries
            .into_iter()
            .map(|entry| entry.provider)
            .collect::<BTreeSet<_>>()
        {
            if verbose && let Some([site, docs]) = links.get(&name) {
                writeln!(out, "{name} site={site} models={docs}").unwrap();
            } else {
                writeln!(out, "{name}").unwrap();
            }
        }
    } else {
        entries.sort_by(|a, b| (&a.provider, &a.id).cmp(&(&b.provider, &b.id)));
        for model in entries {
            write!(out, "{}/{}", model.provider, model.id).unwrap();
            if verbose {
                let reasoning = model
                    .extra
                    .get("reasoning")
                    .and_then(|r| r.as_bool())
                    .unwrap_or(false);
                let input = if model.input.is_empty() {
                    "text".into()
                } else {
                    model.input.join(",")
                };
                write!(
                    out,
                    " context={} max_tokens={} reasoning={reasoning} input={input}",
                    model.context_window, model.max_tokens
                )
                .unwrap();
            }
            out.push('\n');
        }
    }
    out
}

fn package_failure() -> Exit {
    Exit {
        code: 1,
        stdout: String::new(),
        stderr: "Package storage unavailable.\n".into(),
    }
}

#[cfg(unix)]
fn initialize() -> Exit {
    use waing_host::package_api::{LocalHost, Service};
    if std::env::var_os("WAING_PACKAGE_PROFILE_ID").is_some() {
        return package_failure();
    }
    let Some(agent) = std::env::var_os("WAING_CODING_AGENT_DIR") else {
        return package_failure();
    };
    let agent = std::path::PathBuf::from(agent);
    let Some(name) = agent.to_str() else {
        return package_failure();
    };
    eprintln!("Type the full path to initialize {name}");
    let mut input = String::new();
    if std::io::stdin().read_line(&mut input).is_err()
        || input.trim_end_matches(['\r', '\n']) != name
    {
        return package_failure();
    }
    match Service::initialize(&agent, std::sync::Arc::new(LocalHost)) {
        Ok(profile) => Exit {
            code: 0,
            stdout: format!("{profile}\n"),
            stderr: String::new(),
        },
        Err(_) => package_failure(),
    }
}

enum Action<'a> {
    Operation(cli::Package<'a>, Option<&'a str>, bool),
    #[cfg(unix)]
    Enroll,
    Config,
    List {
        json: bool,
    },
}
/// The sentence for a fully applied change. Anything else, and any caller that
/// names its own operation, gets the receipt instead.
fn settled(
    service: &waing_host::package_api::Service,
    scope: waing_host::package_api::Scope,
    verb: &str,
    source: &str,
    receipt: &serde_json::Value,
) -> Option<String> {
    let outcomes = receipt["outcomes"].as_array()?;
    if receipt["state"] != "completed" || outcomes.iter().any(|o| o != "applied") {
        return None;
    }
    Some(match verb {
        "install" => {
            let rows = service.inventory(scope).ok()?;
            let row = rows.iter().find(|r| r.source == source)?;
            format!("Installed {source}: {}\n", row.path.display())
        }
        "remove" => format!("Removed {source}\n"),
        "update" => {
            let suffix = if outcomes.len() == 1 { "" } else { "s" };
            format!("Updated {} package{suffix}\n", outcomes.len())
        }
        _ => {
            let label = if scope == waing_host::package_api::Scope::Global {
                "global"
            } else {
                "project"
            };
            let count = service.config(scope).ok()?.len();
            format!("Configured {count} {label} package source(s)\n")
        }
    })
}
fn package_command(cwd: Option<&str>, action: Action, local: bool, trust: Option<bool>) -> Exit {
    use waing_host::package_api::{LocalHost, Profile, Scope, Service};
    let unavailable = || Exit {
        code: 1,
        stdout: String::new(),
        stderr: "Package storage unavailable.\n".into(),
    };
    let Some(agent) = std::env::var_os("WAING_CODING_AGENT_DIR") else {
        return unavailable();
    };
    let Ok(current) = std::env::current_dir() else {
        return unavailable();
    };
    let expected_profile = match std::env::var("WAING_PACKAGE_PROFILE_ID") {
        Ok(id) => Some(id),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => return unavailable(),
    };
    let dir = match cwd {
        Some("~") | Some("~/") => std::env::var_os("HOME").map(std::path::PathBuf::from),
        Some(dir) if dir.starts_with("~/") => std::env::var_os("HOME").map(|h| {
            std::path::PathBuf::from(h).join(dir.trim_start_matches('~').trim_start_matches('/'))
        }),
        Some(dir) => Some(current.join(dir)),
        None => Some(current),
    };
    let Some(dir) = dir.filter(|p| p.is_dir()) else {
        return unavailable();
    };
    let profile = Profile {
        agent: agent.into(),
        cwd: dir,
        expected_profile,
        trusted: false,
        offline: match &action {
            Action::Operation(_, _, offline) => *offline,
            _ => true,
        },
    };
    let scope = if local { Scope::Project } else { Scope::Global };
    let records = Service::open_with_trust(profile, std::sync::Arc::new(LocalHost::new()), trust)
        .and_then(|service| match action {
            #[cfg(unix)]
            Action::Enroll => {
                service.enroll_project(std::path::Path::new(cwd.unwrap_or_default()))?;
                Ok(String::new())
            }
            Action::Operation(action, operation, _) => {
                use cli::Package::*;
                let mut plain = None;
                let result = match action {
                    Reserve => return Ok(format!("{}\n", service.reserve(scope)?)),
                    Status(id) => service.lookup(scope, id)?,
                    Abandon(id) => service.abandon(scope, id)?,
                    other => {
                        let (verb, source) = match other {
                            Add(s) => ("add", Some(s)),
                            Drop(s) => ("drop", Some(s)),
                            Install(s) => ("install", Some(s)),
                            Remove(s) => ("remove", Some(s)),
                            Update(s) => ("update", s),
                            _ => return Err(PackageError::Unsupported),
                        };
                        let id = match operation {
                            Some(id) => id.to_string(),
                            None => service.reserve(scope)?,
                        };
                        eprintln!("Operation ID: {id}");
                        if operation.is_none() {
                            plain = Some((verb, source.unwrap_or_default()));
                        }
                        let done = service.execute(scope, &id, verb, source);
                        // Nobody else knows this ID, so a definite failure would
                        // block later commands. An unknown outcome stays open.
                        if done.is_err()
                            && operation.is_none()
                            && service
                                .lookup(scope, &id)
                                .is_ok_and(|r| r["state"] == "failed")
                        {
                            let _ = service.abandon(scope, &id);
                        }
                        done?
                    }
                };
                if let Some(text) =
                    plain.and_then(|(verb, source)| settled(&service, scope, verb, source, &result))
                {
                    return Ok(text);
                }
                Ok(format!("{result}\n"))
            }
            Action::Config => Ok(service
                .config(scope)?
                .into_iter()
                .map(|v| format!("{v}\n"))
                .collect::<String>()),
            Action::List { json } => {
                let rows = service.inventory(scope)?;
                if json {
                    return Ok(format!("{}\n", serde_json::to_string_pretty(&rows)?));
                }
                if rows.is_empty() {
                    return Ok("No installed packages\n".into());
                }
                Ok(rows
                    .into_iter()
                    .map(|row| {
                        let version = row
                            .version
                            .filter(|v| !v.is_empty())
                            .map(|v| format!(" ({v})"))
                            .unwrap_or_default();
                        let label = if row.scope == Scope::Global {
                            "global"
                        } else {
                            "project"
                        };
                        format!("{}{version} [{label}] {}\n", row.source, row.path.display())
                    })
                    .collect())
            }
        });
    use waing_host::package_api::PackageError;
    if let Err(reason @ (PackageError::Unknown | PackageError::Pending)) = &records {
        let label = if matches!(reason, PackageError::Pending) {
            "committed-pending"
        } else {
            "unknown"
        };
        return Exit {
            code: 1,
            stdout: String::new(),
            stderr: format!("Package outcome {label}.\n"),
        };
    }
    if let Err(PackageError::InProgress(id)) = &records {
        return Exit {
            code: 1,
            stdout: String::new(),
            stderr: format!(
                "Package operation {id} is unfinished. Repeat it with --operation-id {id}, \
                 or drop it with: waing package-abandon {id}\n"
            ),
        };
    }
    if matches!(records, Err(waing_host::package_api::PackageError::Busy)) {
        return Exit {
            code: 1,
            stdout: String::new(),
            stderr: "Package storage busy.\n".into(),
        };
    }
    match records.ok() {
        Some(json) => Exit {
            code: 0,
            stdout: json,
            stderr: String::new(),
        },
        None => unavailable(),
    }
}

fn dispatch(request: Request<'_>) -> Exit {
    let providers = matches!(request, Request::Providers(_));
    match request {
        #[cfg(unix)]
        Request::Orchestration(args) => orchestration::run(&args),
        Request::BotOrchestration(args) => {
            let (code, output) = match bots::orchestration::run(&args) {
                Ok(data) => (0, data),
                Err(error) => (if error == "invalid_request" { 2 } else { 1 }, serde_json::json!({"error":error})),
            };
            Exit { code, stdout: format!("{output}\n"), stderr: String::new() }
        }
        Request::Bots(action, json) => bots::run(action,json),
        Request::BotService(action) => service::run(action),
        Request::BotChat(name, model) => bots::interactive::chat(name, model),
        Request::Coordination(inspection, json) => {
            coordination::inspect(agent_dir().as_deref(), inspection, json)
        }
        #[cfg(unix)]
        Request::Initialize => initialize(),
        #[cfg(unix)]
        Request::Enroll(dir) => {
            eprintln!("Type the full path to enroll {dir}");
            let mut input = String::new();
            if std::io::stdin().read_line(&mut input).is_err()
                || input.trim_end_matches(['\r', '\n']) != dir
            {
                return package_failure();
            }
            package_command(Some(dir), Action::Enroll, false, None)
        }
        Request::Package {
            action: cli::Package::List,
            options,
            local,
            json,
        } => package_command(options.cwd, Action::List { json }, local, options.trust),
        Request::Package {
            action: cli::Package::Config,
            options,
            local,
            ..
        } => package_command(options.cwd, Action::Config, local, options.trust),
        Request::Package {action,options,local,..}=>{
            let op=options.flags.iter().find(|(k,_)|*k=="--operation-id").and_then(|(_,id)|*id);
            package_command(options.cwd,Action::Operation(action,op,options.offline),local,options.trust)
        }
        Request::Launch(cli::Mode::Interactive, text, opts)
            if text.is_empty() && opts == (cli::Options { offline: true, ..Default::default() }) =>
        {
            let result = local_session(std::io::stdin().lock(), std::io::stdout().lock());
            match result {
                Ok(()) => Exit {code:0, stdout:String::new(), stderr:String::new()},
                Err(err) => Exit {code:1, stdout:String::new(), stderr:format!("{err}\n")},
            }
        }
        Request::Export(source,dest) => launch::export(source,dest),
        Request::Resolve(chat,note) => launch::resolve(chat,note.as_deref()),
        Request::Launch(mode,text,opts) => launch::launch(mode,text,opts),
        // Like cli._hydrate_models_for_list, list the registry locally.
        // The profile's optional remote catalog is never queried here.
        Request::Providers(opts) | Request::Models(opts) if !providers || opts.offline => {
            let verbose = opts.flags.iter().any(|(k, _)| *k == "--verbose-models");
            Exit {
                code: 0,
                stdout: catalog(providers, verbose),
                stderr: String::new(),
            }
        }
        _ => Exit {
            code: 1,
            stdout: String::new(),
            stderr:
                "This native build supports help, version, offline catalogs and local offline interaction.\n"
                    .into(),
        },
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    let result = if args.is_empty() {
        launch::first_run(env!("CARGO_PKG_VERSION"))
    } else {
        service::managed(&args).or_else(||google::command(&args)).or_else(|| upgrade::command(&args))
            .unwrap_or_else(|| cli::main(&args, env!("CARGO_PKG_VERSION"), dispatch))
    };
    print!("{}", result.stdout);
    eprint!("{}", result.stderr);
    ExitCode::from(u8::try_from(result.code).unwrap_or(1))
}

/// The offline session has a bundled model catalog and no host credentials.
/// Do not open an effectful dialog or accept authority from terminal input.
fn local_session(
    input: impl std::io::BufRead,
    mut out: impl std::io::Write,
) -> std::io::Result<()> {
    use waing_host::interactive::{Action, Session};
    let mut ui = Session::new("offline");
    ui.models = catalog(false, false).lines().map(String::from).collect();
    let denied = || {
        std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Access denied in offline session",
        )
    };
    let mut lines = input.lines();
    while let Some(line) = lines.next() {
        let line = line?;
        if line.chars().any(char::is_control) {
            writeln!(out, "Invalid input")?;
            continue;
        }
        let command = line.split_whitespace().next().unwrap_or("");
        if !matches!(
            command,
            "" | "quit"
                | "exit"
                | "/quit"
                | "/exit"
                | "/help"
                | "/bots"
                | "/session"
                | "/model"
                | "/models"
                | "/motion"
        ) {
            return Err(denied());
        }
        let mut error = None;
        let action = ui.run(&line, |panel| {
            let choice = (|| -> std::io::Result<Option<usize>> {
                writeln!(out, "{}", panel.title)?;
                for (index, label) in panel.items.iter().enumerate() {
                    writeln!(out, "{}. {}", index + 1, label)?;
                }
                out.flush()?;
                let selected = lines
                    .next()
                    .transpose()?
                    .and_then(|v| v.trim().parse::<usize>().ok())
                    .and_then(|n| n.checked_sub(1));
                if command == "/bots" && panel.title == "Bots" && selected == Some(1) {
                    return Err(denied());
                }
                Ok(selected)
            })();
            choice.unwrap_or_else(|err| {
                error = Some(err);
                None
            })
        });
        if let Some(err) = error {
            return Err(err);
        }
        match action {
            Action::Exit => break,
            Action::None => (),
            Action::Notice(text) => writeln!(out, "{text}")?,
            Action::Model(id) if ui.models.contains(&id) => ui.model = id,
            _ => return Err(denied()),
        }
        out.flush()?;
    }
    Ok(())
}
