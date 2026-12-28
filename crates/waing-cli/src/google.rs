//! Google controls are reserved even in builds without the optional adapter.
use waing_host::cli::Exit;

pub fn command(args: &[&str]) -> Option<Exit> {
    if !matches!(
        args,
        ["google", ..] | ["bots", "watch" | "google" | "activity", ..]
    ) {
        return None;
    }
    #[cfg(not(feature = "google-owner"))]
    let result: Result<String, &str> = Err("google_unavailable");
    #[cfg(feature = "google-owner")]
    let result = owner::run(args);
    Some(match result {
        Ok(stdout) => Exit {
            stdout,
            stderr: String::new(),
            code: 0,
        },
        Err(reason) => Exit {
            stdout: String::new(),
            stderr: format!("{reason}\n"),
            code: 1,
        },
    })
}

#[cfg(feature = "google-owner")]
mod owner {
    use serde_json::{Value, json};
    use std::{
        fs::OpenOptions,
        io::{Read, Write},
        os::unix::fs::OpenOptionsExt,
        process::{Command, Stdio},
    };
    use waing_bots_wire::google_owner::{Action, Request::*};
    const BAD: &str = "invalid_request";
    const HELD: &str = "google_unavailable";

    pub(super) fn run(args: &[&str]) -> Result<String, &'static str> {
        let query = match args {
            ["google", "connect", "--account", account, "--purpose", "inbox-read",
             "--setup", setup, "--remember", "--approve"] => Remember {
                account:account.to_string(), setup:setup.to_string(),
            },
            ["google", "status"] => Status,
            ["google", "search", "--account", account, "--approve"] => {
                let mut query = String::new();
                std::io::stdin()
                    .take(2049)
                    .read_to_string(&mut query)
                    .map_err(|_| BAD)?;
                if query.len() > 2048 || query.trim().is_empty() {
                    return Err(BAD);
                }
                Search {
                    account: account.to_string(),
                    query: query.trim().into(),
                }
            }
            [
                "google",
                "setup",
                "--client-file",
                file,
                "--project",
                project,
                "--approve",
            ] => Setup {
                file: std::fs::canonicalize(file)
                    .map_err(|_| BAD)?
                    .to_str()
                    .ok_or(BAD)?
                    .into(),
                project: project.to_string(),
            },
            [
                "google",
                "connect",
                "--account",
                account,
                "--purpose",
                "inbox-read",
                "--setup",
                setup,
                "--approve",
            ] => Connect {
                account: account.to_string(),
                setup: setup.to_string(),
            },
            ["google", "disconnect", "--account", account, "--approve"] => Disconnect {
                account: account.to_string(),
            },
            [
                "bots",
                "google",
                "allow",
                "--bot",
                bot,
                "--account",
                account,
                "--purpose",
                "inbox-read",
                "--approve",
            ] => Allow {
                bot: bot.to_string(),
                account: account.to_string(),
            },
            [
                "bots",
                "watch",
                "create",
                "--bot",
                bot,
                "--account",
                account,
                "--rule-file",
                file,
                "--approve",
            ] => {
                let mut bytes = vec![];
                let f = OpenOptions::new()
                    .read(true)
                    .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                    .open(file)
                    .map_err(|_| BAD)?;
                if !f.metadata().is_ok_and(|m| m.is_file() && m.len() <= 2048) {
                    return Err(BAD);
                }
                f.take(2049).read_to_end(&mut bytes).map_err(|_| BAD)?;
                #[derive(serde::Deserialize)]
                #[serde(deny_unknown_fields)]
                struct Rule {
                    sender: String,
                    request: String,
                }
                let Rule { sender, request } = serde_json::from_slice(&bytes).map_err(|_| BAD)?;
                Create {
                    bot: bot.to_string(),
                    account: account.to_string(),
                    sender,
                    request,
                }
            }
            ["bots", "activity", "show", "--item", item] => Activity {
                item: item.to_string(),
            },
            ["bots", "watch", verb, "--watch", watch, tail @ ..] => Watch {
                watch: watch.to_string(),
                action: match (*verb, tail) {
                    ("status", []) => Action::Status,
                    ("enable", ["--unattended", "--approve"]) => Action::EnableUnattended,
                    ("reconcile", ["--continue", "--unattended", "--approve"]) => Action::ContinueUnattended,
                    ("enable", ["--approve"]) => Action::Enable,
                    ("pause", ["--approve"]) => Action::Pause,
                    ("remove", ["--approve"]) => Action::Remove,
                    ("reconcile", ["--continue", "--approve"]) => Action::Continue,
                    ("reconcile", ["--new-baseline", "--approve"]) => Action::Baseline,
                    _ => return Err(BAD),
                },
            },
            _ => return Err(BAD),
        };
        let root = crate::compose::agent_dir().ok_or(HELD)?;
        if !root.join("bots/host.sock").try_exists().map_err(|_| HELD)? {
            return Err("service_offline");
        }
        let helper = waing_bots_wire::native::sibling("waing-bots-host").map_err(|_| HELD)?;
        let bytes =
            waing_bots_wire::canonical(&json!({"version":waing_host::VERSION,"request":query}));
        if bytes.len() > 4096 {
            return Err(BAD);
        }
        let mut child = Command::new(helper)
            .env_clear()
            .arg("google-owner")
            .arg(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| HELD)?;
        let sent = child.stdin.take().ok_or(HELD)?.write_all(bytes.as_bytes());
        let output = child.wait_with_output().map_err(|_| HELD)?;
        if sent.is_err() || !output.status.success() || output.stdout.len() > 4096 {
            return Err(HELD);
        }
        let data: Value = serde_json::from_slice(&output.stdout).map_err(|_| HELD)?;
        if data["version"] != waing_host::VERSION || !data["data"].is_object() {
            return Err(HELD);
        }
        let data = &data["data"];
        if data.get("error").is_some() {
            return Err(match data["error"].as_str() {
                Some("needs_sign_in") => "needs_sign_in",
                Some("stale_revision") => "stale_revision",
                Some("google_history_gap") => "google_history_gap",
                Some("host_busy") => "host_busy",
                Some("invalid_request") => BAD,
                _ => "admission_refused",
            });
        }
        Ok(format!("{data}\n"))
    }
}
