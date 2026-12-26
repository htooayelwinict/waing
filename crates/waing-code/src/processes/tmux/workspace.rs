//! The app's durable, named tmux sessions. The Python workspace namespace
//! is shared between chats. Supervised worker ports use separate records,
//! spools and ownership tokens, never a workspace name as their authority.
use super::{
    CAPTURE_BYTES, CAPTURE_LINES, ERROR_BYTES, HOLDER, Reply, Tmux, bounded_to, literal_dir,
    numbered, valid_name,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    path::{Path, PathBuf},
};

pub struct WorkspaceTool {
    root: PathBuf,
    home: Option<PathBuf>,
    prefix: String,
    tmux: Option<Tmux>,
}

fn handoff(name: &str) -> Option<&str> {
    name.strip_prefix("waing-handoff-").filter(|id| {
        id.len() == 24
            && id
                .bytes()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
    })
}

impl WorkspaceTool {
    pub fn new(root: &Path, home: Option<&Path>, tmux: Option<Tmux>) -> Result<Self, String> {
        let root = root.canonicalize().map_err(|e| e.to_string())?;
        let digest = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
        Ok(Self {
            root,
            home: home.map(Path::to_owned),
            tmux,
            prefix: format!("waing-{}-", &digest[..12]),
        })
    }

    fn identity<'a>(&self, name: &'a str) -> Result<(&'a str, String), String> {
        let short = name.strip_prefix(&self.prefix).unwrap_or(name);
        if short == name
            && name.strip_prefix("waing-").is_some_and(|rest| {
                rest.as_bytes().get(12) == Some(&b'-')
                    && rest
                        .bytes()
                        .take(12)
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
        {
            return Err("tmux session name belongs to another workspace".into());
        }
        if !valid_name(short) || short.len() > 48 {
            return Err("tmux name must match [A-Za-z0-9][A-Za-z0-9_-]{0,47}".into());
        }
        Ok((short, format!("{}{short}", self.prefix)))
    }

    pub fn check(&self, args: &Value) -> Result<(), String> {
        let fields = args.as_object().ok_or("tmux arguments must be an object")?;
        let action = args["action"].as_str().ok_or("Missing tmux action")?;
        let allowed: &[&str] = match action {
            "list" => &[],
            "start" => &["name", "command", "cwd"],
            "stop" => &["name"],
            "send" => &["name", "input", "enter"],
            "capture" => &["name", "lines"],
            _ => return Err(format!("unknown tmux action: {action}")),
        };
        for field in fields.keys() {
            if field != "action" && !allowed.contains(&field.as_str()) {
                return Err(format!("{action} does not accept {field}"));
            }
        }
        if action != "list" {
            self.identity(args["name"].as_str().unwrap_or_default())?;
        }
        match action {
            "start"
                if args["command"]
                    .as_str()
                    .is_none_or(|s| s.trim().is_empty() || s.contains('\0')) =>
            {
                Err("tmux start requires command".into())
            }
            "start" if args.get("cwd").is_some_and(|v| !v.is_string()) => {
                Err("tmux start cwd must be a string".into())
            }
            "send" if args["input"].as_str().is_none_or(|s| s.contains('\0')) => {
                Err("tmux send requires input as a string".into())
            }
            "send" if args.get("enter").is_some_and(|v| !v.is_boolean()) => {
                Err("tmux send enter must be a boolean".into())
            }
            "capture"
                if args.get("lines").is_some_and(|v| {
                    v.as_u64()
                        .is_none_or(|n| !(1..=CAPTURE_LINES as u64).contains(&n))
                }) =>
            {
                Err("tmux capture lines must be an integer from 1 to 2000".into())
            }
            _ => Ok(()),
        }
    }

    fn directory(&self, requested: &str) -> Result<PathBuf, String> {
        let path = requested
            .replace(['\u{a0}', '\u{202f}', '\u{205f}', '\u{3000}'], " ")
            .replace(|c| ('\u{2000}'..='\u{200a}').contains(&c), " ");
        let path = path.strip_prefix('@').unwrap_or(&path);
        let candidate = if let Ok(relative) = Path::new(path).strip_prefix("~") {
            self.home
                .as_ref()
                .ok_or("No home directory")?
                .join(relative)
        } else {
            self.root.join(path)
        };
        let cwd = candidate
            .canonicalize()
            .map_err(|_| format!("tmux cwd does not exist: {}", candidate.display()))?;
        if !cwd.is_dir() {
            return Err(format!("tmux cwd is not a directory: {}", cwd.display()));
        }
        Ok(cwd)
    }

    fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Reply, String> {
        self.tmux
            .as_ref()
            .ok_or("tmux executable not found; install tmux and retry")?
            .run_client(args, true)
            .map_err(|e| format!("tmux client failed: {e:?}"))
    }

    fn command<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<String, String> {
        let reply = self.run(args)?;
        if reply.ok {
            Ok(reply.stdout)
        } else {
            Err(failure(reply))
        }
    }

    fn names(&self) -> Result<Vec<String>, String> {
        let reply = self.run(&["list-sessions", "-F", "#{session_name}"])?;
        Self::parse_names(reply)
    }

    fn parse_names(reply: Reply) -> Result<Vec<String>, String> {
        if !reply.ok {
            let stderr = reply.stderr.to_ascii_lowercase();
            if reply.code == Some(1)
                && (stderr.contains("no server running") || stderr.contains("error connecting to"))
            {
                return Ok(Vec::new());
            }
            return Err(failure(reply));
        }
        Ok(reply
            .stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect())
    }

    fn list(&self) -> Result<(String, Value), String> {
        let names = self.names()?;
        let sessions = names
            .iter()
            .filter(|name| name.starts_with(&self.prefix))
            .cloned()
            .collect::<Vec<_>>();
        let mut text = sessions.join("\n");
        let mut details = json!({"action":"list","sessions":sessions});
        if text.is_empty() {
            text="No tmux sessions started by this tool in this workspace. Handoffs are never listed here: use handoff list.".into();
        }
        let count = names.iter().filter(|n| handoff(n).is_some()).count();
        if count > 0 {
            details["handoffSessions"] = json!(count);
            let noun = if count == 1 {
                "1 handoff session is".into()
            } else {
                format!("{count} handoff sessions are")
            };
            text.push_str(&format!("\n{noun} running. This tool does not manage handoffs and this list says nothing about them: use handoff list and handoff stop."));
        }
        Ok((text, details))
    }

    fn start(&self, args: &Value, short: &str, name: &str, cwd: &Path) -> Result<String, String> {
        // Keep a temporary pane until remain-on-exit is armed, including for
        // commands that exit immediately. Never respawn a partial name match.
        let mut create = vec![
            "new-session",
            "-d",
            "-s",
            name,
            "-P",
            "-F",
            "#{session_id} #{pane_id}",
            "-c",
        ]
        .into_iter()
        .map(OsString::from)
        .collect::<Vec<_>>();
        create.push(literal_dir(cwd));
        create.push("--".into());
        create.extend(HOLDER.map(OsString::from));
        let reply = self.run(&create)?;
        if !reply.ok {
            if reply.stderr.contains("duplicate session") {
                return Err(format!("tmux session already exists: {name}"));
            }
            return Err(failure(reply));
        }
        let ids = reply.stdout.split_whitespace().collect::<Vec<_>>();
        let [id, pane] = ids[..] else {
            return Err("Invalid tmux launch response".into());
        };
        if !numbered(id, '$') || !numbered(pane, '%') {
            return Err("Invalid tmux identity".into());
        }
        let setup = || {
            self.command(&["set-option", "-w", "-t", pane, "remain-on-exit", "on"])?;
            let mut spawn = ["respawn-pane", "-k", "-t", pane, "-c"]
                .map(OsString::from)
                .to_vec();
            spawn.push(literal_dir(cwd));
            spawn.push("--".into());
            spawn.push(args["command"].as_str().unwrap().into());
            self.command(&spawn)
        };
        if let Err(error) = setup() {
            let same = format!("#{{==:#{{session_name}},{name}}}");
            let _ = self.run(&[
                "if-shell",
                "-F",
                "-t",
                id,
                &same,
                &format!("kill-session -t '{id}'"),
            ]);
            return Err(error);
        }
        Ok(format!(
            "Started durable tmux session. Logical name: {short}. Resolved native name: {name}. Output remains capturable after command exit; stop the session explicitly."
        ))
    }

    pub fn execute(&self, args: &Value) -> Result<String, String> {
        self.execute_with_details(args).map(|(text, _)| text)
    }

    /// Execute once. Metadata describes the same server observation as the text.
    pub fn execute_with_details(&self, args: &Value) -> Result<(String, Value), String> {
        self.check(args)?;
        let action = args["action"].as_str().unwrap();
        if action == "list" {
            return self.list();
        }
        let supplied = args["name"].as_str().unwrap();
        let (short, name) = self.identity(supplied)?;
        let mut details = json!({"action":action,"name":short,"sessionName":name});
        if action == "start" {
            let cwd = self.directory(args["cwd"].as_str().unwrap_or("."))?;
            let text = self.start(args, short, &name, &cwd)?;
            details["cwd"] = json!(cwd.to_string_lossy());
            return Ok((text, details));
        }
        let exact = format!("={name}");
        let reply = self.run(&["has-session", "-t", &exact])?;
        if !reply.ok {
            if reply.code != Some(1) {
                return Err(failure(reply));
            }
            if action != "stop" {
                return Err(format!("tmux session is not running: {name}"));
            }
            if let Some(id) = handoff(short) {
                return Err(format!(
                    "This tool does not manage handoffs, so nothing was stopped and this says nothing about whether it is running: a handoff may be a tmux session, a window in another session or a terminal tab. End it with handoff stop with handoff_id handoff_{id}, and check it with handoff list."
                ));
            }
            details["alreadyAbsent"] = json!(true);
            if supplied == short && self.names()?.iter().any(|n| n == short) {
                details["unmanagedSessionWithSameName"] = json!(true);
                return Ok((
                    format!(
                        "No session {name} is managed by this tool. tmux session {short} exists but was not started by this tool, so it was not stopped and is still running. This tool only manages sessions it started."
                    ),
                    details,
                ));
            }
            return Ok((
                format!("No tmux session named {short} or {name} exists."),
                details,
            ));
        }
        let pane = format!("{exact}:");
        match action {
            "stop" => {
                self.command(&["kill-session", "-t", &exact])?;
                details["alreadyAbsent"] = json!(false);
                Ok((format!("Stopped tmux session {name}."), details))
            }
            "send" => {
                self.command(&[
                    "send-keys",
                    "-t",
                    &pane,
                    "-l",
                    "--",
                    args["input"].as_str().unwrap(),
                ])?;
                let enter = args["enter"] != false;
                details["enter"] = json!(enter);
                if enter {
                    self.command(&["send-keys", "-t", &pane, "Enter"])?;
                }
                Ok((format!("Sent input to tmux session {name}."), details))
            }
            _ => {
                let lines = args["lines"].as_u64().unwrap_or(200) as usize;
                let reply = self.run(&[
                    "capture-pane",
                    "-p",
                    "-t",
                    &pane,
                    "-S",
                    &format!("-{lines}"),
                ])?;
                if !reply.ok {
                    return Err(failure(reply));
                }
                let output = capture_details(&reply, lines, &mut details);
                Ok((
                    if output.is_empty() {
                        "(no tmux output)"
                    } else {
                        output
                    }
                    .into(),
                    details,
                ))
            }
        }
    }
}

fn capture_details<'a>(reply: &'a Reply, lines: usize, details: &mut Value) -> &'a str {
    let text = &reply.stdout;
    let output = tail(text, lines, CAPTURE_BYTES);
    details["lines"] = json!(lines);
    let totals = &reply.totals;
    // Python counts the trailing newline in the input bytes but omits it
    // from a reassembled tail, even if all the rows fit without it.
    let body_bytes = totals.bytes - usize::from(text.ends_with('\n'));
    if totals.lines > lines || body_bytes > CAPTURE_BYTES {
        let kept = output.split('\n').count();
        let body = text.strip_suffix('\n').unwrap_or(text);
        let partial = body.rsplit('\n').next().unwrap_or_default().len() > CAPTURE_BYTES;
        let by_lines = !partial && kept == lines && totals.lines > lines;
        details["truncation"] = json!({
            "content":output, "truncated":true,
            "truncatedBy":if by_lines {"lines"} else {"bytes"},
            "totalLines":totals.lines,"totalBytes":totals.bytes,
            "outputLines":kept,"outputBytes":output.len(),
            "lastLinePartial":partial,"firstLineExceedsLimit":false,
            "maxLines":lines,"maxBytes":CAPTURE_BYTES
        });
    }
    output
}

fn failure(reply: Reply) -> String {
    let prefix = format!("tmux command failed ({}): ", reply.code.unwrap_or(-1));
    let detail = if !reply.stderr.is_empty() {
        &reply.stderr
    } else if !reply.stdout.is_empty() {
        &reply.stdout
    } else {
        "unknown tmux error"
    };
    let budget = ERROR_BYTES - prefix.len();
    let message = bounded_to(tail(detail.trim(), 20, budget), budget);
    format!("{prefix}{message}").trim_end().to_owned()
}

fn tail(text: &str, lines: usize, bytes: usize) -> &str {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let first = body.ceil_char_boundary(body.len().saturating_sub(bytes));
    let suffix = &body[first..];
    if let Some((i, _)) = suffix.rmatch_indices('\n').nth(lines - 1) {
        return &suffix[i + 1..];
    }
    if text.len() <= bytes {
        return text;
    }
    if first > 0
        && body.as_bytes()[first - 1] != b'\n'
        && let Some((_, rest)) = suffix.split_once('\n')
    {
        return rest;
    }
    suffix
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{self, Read};

    struct Chunks<'a>(&'a [u8], usize);
    impl Read for Chunks<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = buf.len().min(self.1);
            self.0.read(&mut buf[..n])
        }
    }

    #[test]
    fn capture_preserves_full_rows_across_native_read_splits() {
        let row = "x".repeat(103);
        let source = format!("{row}\n").repeat(1024);
        let expected = vec![row.as_str(); 492].join("\n");
        assert_eq!(expected.len(), 51167);
        for size in [8192, 4096, 237, 3] {
            let mut collected = Vec::new();
            let totals =
                super::super::capture_bytes(Chunks(source.as_bytes(), size), &mut collected);
            assert_eq!((totals.lines, totals.bytes), (1024, source.len()));
            assert!(collected.len() <= 2 * CAPTURE_BYTES);
            let text = String::from_utf8_lossy(&collected);
            let got = tail(&text, 2000, CAPTURE_BYTES);
            assert_eq!(got.len(), expected.len(), "read size {size}");
            assert_eq!(got, expected, "read size {size}");
        }
    }

    fn failed(code: i32, stderr: &str) -> Reply {
        Reply {
            totals: Default::default(),
            ok: false,
            code: Some(code),
            stderr: stderr.into(),
            stdout: String::new(),
        }
    }

    #[test]
    fn final_command_error_including_escaped_controls_fits_four_thousand_bytes() {
        let error = failure(failed(2, &"a\t".repeat(1995)));
        assert!(error.starts_with("tmux command failed (2): "));
        assert!(!error.contains('\t'));
        assert!(error.len() <= 4000, "{}", error.len());
    }

    #[test]
    fn empty_server_requires_specific_message_and_status_one() {
        for empty in [
            "no server running on /some/path",
            "error connecting to /some/path",
            "No server running",
        ] {
            assert!(
                WorkspaceTool::parse_names(failed(1, empty))
                    .unwrap()
                    .is_empty()
            );
            assert!(WorkspaceTool::parse_names(failed(2, empty)).is_err());
        }
        assert!(WorkspaceTool::parse_names(failed(1, "can't find client")).is_err());
    }
}
