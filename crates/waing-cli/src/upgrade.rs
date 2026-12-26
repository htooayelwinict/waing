//! Read-only profile review. K11-9 blocks implicit migration and rollback.
//! The admission probe owns a shared hold only for this command.
use serde_json::{Value, json};
use waing_host::cli::Exit;

fn output(code: i32, value: Value) -> Exit {
    Exit { code, stdout: format!("{value}\n"), stderr: String::new() }
}

enum Action { Inspect, Admit, Plan }

#[test]
fn literal_prompts_and_option_values_do_not_select_profile_commands() {
    for args in [
        vec!["--offline", "--", "upgrade", "inspect"],
        vec!["--offline", "explain", "rollback"],
        vec!["--model", "upgrade", "inspect"],
        vec!["--offline", "upgrade the tool"],
    ] {
        assert!(command(&args).is_none());
    }
    assert_eq!(command(&["--mode", "rpc", "upgrade", "inspect"]).unwrap().code, 2);
}

/// An upgrade verb after launch options must not fall through to a model
/// prompt or start RPC. Only --offline is meaningful for profile review.
/// Stop at the first positional argument or an explicit prompt delimiter.
pub(crate) fn command(mut args: &[&str]) -> Option<Exit> {
    let mut incompatible = false;
    while let Some((flag, rest)) = args.split_first() {
        match *flag {
            "--offline" => {
                args = rest;
                continue;
            }
            "--" | "--version" | "--help" | "--export" | "--resolve-interrupted"
            | "--list-models" | "--list-providers" => return None,
            "--approve" | "-a" | "--no-approve" | "-na" | "--plain" | "--no-session"
            | "--resume" | "-r" | "--continue" | "-c" | "--no-tools" | "-nt"
            | "--mcp" | "--research" | "--verbose-models" | "--tui" => args = rest,
            "--cwd" | "--mode" | "--session" | "-t" | "--tools" | "-xt" | "--exclude-tools"
            | "--dotenv" | "--provider" | "--model" | "--models" | "--thinking"
            | "--temperature" | "--top-p" | "--max-tokens" | "--timeout-seconds"
            | "--provider-sort" | "--stop" | "--extension" | "--skill" | "--prompt-template"
            | "--theme" | "--image" | "--event-trace" | "--conversation-log" => args = rest.get(1..)?,
            arg if arg.starts_with('-') && arg.contains('=') => args = rest,
            _ => break,
        }
        incompatible = true;
    }
    let action = match args {
        ["upgrade" | "rollback", ..] if incompatible =>
            return Some(output(2, json!({"error":"invalid_request"}))),
        ["upgrade", "inspect"] => Action::Inspect,
        ["upgrade", "admit"] => Action::Admit,
        ["rollback"] => Action::Plan,
        ["rollback", "--keep"] | ["rollback", "--restore"] => {
            let mut holds = vec!["K11-1", "K11-9"];
            if args[1] == "--restore" {
                holds.push("K11-4");
            }
            return Some(output(1, json!({"error":"rollback_held","holds":holds})));
        }
        ["upgrade" | "rollback", "--help"] => {
            return Some(output(0, json!({
                "commands":["upgrade inspect","upgrade admit","rollback"],
                "readOnly":true,"applyEnabled":false,"holds":["K11-1","K11-4","K11-9"]
            })));
        }
        ["upgrade" | "rollback", ..] => return Some(output(2, json!({"error":"invalid_request"}))),
        _ => return None,
    };
    Some(review(action))
}

#[cfg(not(unix))]
fn review(_: Action) -> Exit {
    output(1, json!({"error":"unsupported_platform"}))
}

#[cfg(unix)]
fn review(action: Action) -> Exit {
    use waing_host::contracts::upgrade::{self, Refusal, Report, State};

    // File names, settings, session contents and package sources can be private.
    // Only aggregate counts and stable refusal codes cross the CLI boundary.
    fn summary(result: Result<Report, Vec<String>>) -> Value {
        match result {
            Err(paths) => json!({"compatible":false,"conflictingFiles":paths.len()}),
            Ok(report) => json!({
                "compatible":true,
                "keptFiles":report.kept.len(),
                "keptRecords":report.kept.iter().map(|c|c.records.len()).sum::<usize>(),
                "droppedFiles":report.dropped.len(),
                "droppedRecords":report.dropped.iter().map(|c|c.records.len()).sum::<usize>(),
                "newFiles":report.new.len(),"removedFiles":report.removed.len()
            }),
        }
    }
    if std::env::var_os("WAING_CODING_AGENT_SESSION_DIR").is_some_and(|v| !v.is_empty()) {
        return output(1, json!({"error":"custom_session_directory"}));
    }
    if std::env::var_os("WAING_CODING_AGENT_DIR").is_some_and(|v| v.to_str().is_none()) {
        return output(1, json!({"error":"profile_unavailable"}));
    }
    let Some(agent) = crate::compose::agent_dir() else {
        return output(1, json!({"error":"profile_unavailable"}));
    };
    let result = (|| -> Result<Value, Refusal> {
        match action {
            Action::Inspect => {
                let state = match upgrade::state(&agent)? {
                    State::Original => "original",
                    State::Staging => "staging",
                    State::Upgraded => "upgraded",
                    State::RollingBack => "rolling_back",
                };
                let inventory = upgrade::inspect(&agent)?;
                Ok(json!({"state":state,"sessions":inventory.sessions.len(),
                    "unreadableSessions":inventory.unreadable_sessions.len(),
                    "packages":inventory.packages.len(),"applyEnabled":false}))
            }
            Action::Admit => {
                let _held = upgrade::admit_existing(&agent)?;
                Ok(json!({"probe":"available","scope":"this_command","applyEnabled":false}))
            }
            Action::Plan => {
                let plan = upgrade::plan(&agent)?;
                Ok(json!({"preview":true,"applyEnabled":false,
                    "keep":summary(plan.keep),"restore":summary(plan.restore),
                    "holds":["K11-1","K11-4","K11-9"]}))
            }
        }
    })();
    match result {
        Ok(data) => output(0, data),
        Err(reason) => {
            let code = match reason {
                Refusal::Missing => "profile_missing",
                Refusal::Newer(_) => "newer_format",
                Refusal::Foreign(_) => "foreign_profile_entry",
                Refusal::PartlyUpgraded(_) => "invalid_upgrade_marker",
                Refusal::NotOwned(_) => "not_owned",
                Refusal::Damaged(_) => "damaged",
                Refusal::Busy => "busy",
                Refusal::ActiveWork(_) => "active_work",
                Refusal::NotUpgraded => "not_upgraded",
                Refusal::RollbackUnfinished => "rollback_unfinished",
                Refusal::CannotKeep(_) => "cannot_keep",
                Refusal::RestoreUnavailable => "restore_unavailable",
                Refusal::Io(_) => "storage_error",
            };
            output(1, json!({"error":code}))
        }
    }
}
