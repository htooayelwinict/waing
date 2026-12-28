//! Session-owned bash and process tools (session_tooling.py and tools/process.py).
use crate::compose::{Chat, Context, Feature, Registered, Tool};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{
        LazyLock,
        atomic::AtomicBool,
    },
};
use waing_host::{
    r#loop::{ToolExecution, ToolResult},
    policy::Effect,
    processes::{
        State,
        managed::{Service, Snapshot},
    },
    validation,
};

// The provider-facing shape is the flat Python PROCESS_SCHEMA. The allowed
// combinations are checked separately, before approval and before execution.
static DEFINITION: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("process.json")).expect("process definition")
});

struct Jobs {
    agent: Option<std::path::PathBuf>,
    service: Service,
    prefix: Option<String>,
}

pub(crate) fn register(session: &Context<'_>) -> Registered {
    if session.confined {
        return Ok(None);
    }
    let shell = session
        .settings
        .get("shellPath")
        .as_str()
        .map(str::to_owned)
        .or_else(|| (session.env)("SHELL"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/bash".into());
    Ok(Some(Box::new(Jobs {
        agent: session.agent.map(Path::to_owned),
        service: Service::new(session.cwd, Path::new(&shell))?,
        prefix: session
            .settings
            .get("shellCommandPrefix")
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    })))
}

impl Feature for Jobs {
    fn checkpoint_processes(&self, app: &str, history: &[waing_host::contracts::Message]) -> Vec<Value> {
        self.service.saved_checkpoint_records(app, history, self.agent.as_deref())
    }

    fn defaults(&self) -> &'static [&'static str] {
        &["process"]
    }
    fn tools(&self) -> Vec<Tool> {
        vec![Tool {
            definition: DEFINITION.clone(),
            snippet: "Poll and control managed background commands",
            guidelines: &[
                "Use the exact nextCursor returned by bash/process so output is neither repeated nor skipped.",
                "Use wait when a command result is required; use poll only for interactive input, quick status, or intentionally incremental output. A wait observation never changes bash.timeout or kills the command.",
                "If wait returns running, wait again from that result's exact nextCursor.",
                "Use write to submit one line; use write_raw for exact bytes, control sequences, partial input, or PTY Ctrl-D. eof is valid only for pipe stdin.",
                "Continue independent work before waiting, but do not repeat unchanged file reads around process checks.",
                "Leave a process detached only for a requested server/watcher or when its result is not required.",
                "Set bash.timeout only when an actual execution deadline is intended.",
            ],
            effects: &[
                Effect::Read,
                Effect::Write,
                Effect::Execute,
                Effect::Network,
            ],
        }]
    }

    fn check(&self, call: &Value) -> Result<(), String> {
        arguments(&call["arguments"]).map(|_| ())
    }

    fn execute(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        self.execute_typed(chat, call, &ToolExecution::new(abort))
    }

    fn execute_typed(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        execution: &ToolExecution<'_>,
    ) -> ToolResult {
        self.open_saved(chat);
        result(self.control(chat.id, &call["arguments"], execution, |id| {
            self.promote(chat, call, id, "process-output")
        }))
    }

    fn answer(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> Option<ToolResult> {
        self.answer_typed(chat, call, &ToolExecution::new(abort))
    }

    fn answer_typed(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        execution: &ToolExecution<'_>,
    ) -> Option<ToolResult> {
        (call["name"] == "bash").then(|| {
            self.open_saved(chat);
            let held = chat.held.map(std::sync::Arc::clone);
            let secret = chat.secret.map(str::to_owned);
            let keys = Box::new(move || {
                let mut keys = crate::compose::known(&held[0]);
                keys.extend(crate::compose::known(&held[1]));
                keys.extend(secret.clone());
                keys
            });
            match self.launch(chat.id, &call["arguments"], execution, keys, |id| {
                self.promote(chat, call, id, "bash-output")
            }) {
                Ok((text, details)) => ToolResult::Detailed { text, details, terminate: false },
                Err(reason) => ToolResult::Error(reason),
            }
        })
    }
}

fn result(output: Result<(String, Option<Value>), String>) -> ToolResult {
    match output {
        Ok((text, Some(details))) => ToolResult::Detailed {
            text,
            details,
            terminate: false,
        },
        Ok((text, None)) => ToolResult::Success {
            text,
            terminate: false,
        },
        Err(reason) => ToolResult::Error(reason),
    }
}

fn scalar(field: &str, value: Value) -> Value {
    if let Some(s) = value.as_str() {
        if field == "session_id" {
            if let Some(id) = s.strip_prefix("proc")
                && id.len() == 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return json!(format!("proc_{id}"));
            }
        } else if matches!(
            field,
            "cursor" | "yield_time_ms" | "wait_time_ms" | "max_bytes" | "rows" | "cols"
        ) && let Ok(n) = s.trim().parse::<i64>()
        {
            return json!(n);
        }
    }
    value
}

fn arguments(raw: &Value) -> Result<Value, String> {
    let mut fields = serde_json::Map::new();
    for (key, value) in raw
        .as_object()
        .ok_or("process arguments must be an object")?
    {
        let field = match key.replace(['-', '_'], "").to_ascii_lowercase().as_str() {
            "sessionid" | "processid" => "session_id",
            "cursor" | "nextcursor" => "cursor",
            "yieldtimems" => "yield_time_ms",
            "waittimems" => "wait_time_ms",
            "maxbytes" => "max_bytes",
            _ => key,
        };
        let value = scalar(field, value.clone());
        if fields.get(field).is_some_and(|other| other != &value) {
            return Err(format!("conflicting process fields: {field} and {key}"));
        }
        fields.insert(field.to_owned(), value);
    }
    let mut action = fields
        .get("action")
        .and_then(Value::as_str)
        .ok_or("Missing process action")?
        .to_owned();
    match action.as_str() {
        "start"=>return Err("process has no start action; start the command with bash using yield_time_ms and stdin=open, then control the returned session_id with process".into()),
        "write_line"=>action="write".into(),
        "wait" if fields.contains_key("yield_time_ms")=>{
            let ms=fields.remove("yield_time_ms").unwrap();
            if fields.insert("wait_time_ms".into(),ms).is_some(){return Err("wait action received both wait_time_ms and yield_time_ms".into());}
        }
        "poll" if fields.contains_key("wait_time_ms")=>{
            action="wait".into();
            fields.remove("yield_time_ms");
        }
        _=>{}
    }
    if action == "wait"
        && let Some(ms) = fields.get("wait_time_ms").and_then(Value::as_u64)
    {
        fields.insert("wait_time_ms".into(), json!(ms.min(60_000)));
    }
    if matches!(action.as_str(), "write" | "write_raw") {
        for alias in ["content", "data"] {
            if let Some(value) = fields.remove(alias)
                && fields.insert("input".into(), value).is_some()
            {
                return Err(
                    "process write received multiple stdin payload fields; use only input".into(),
                );
            }
        }
        if fields
            .get("input")
            .and_then(Value::as_str)
            .is_some_and(|s| s.contains(['\r', '\n']))
        {
            action = "write_raw".into();
        }
    }
    fields.insert("action".into(), json!(action));
    let allowed: &[&str] = match action.as_str() {
        "list" | "kill" => &[],
        "poll" => &["cursor", "yield_time_ms", "max_bytes"],
        "wait" => &["cursor", "wait_time_ms", "max_bytes"],
        "write" | "write_raw" => &["input", "eof", "yield_time_ms"],
        "resize" => &["rows", "cols"],
        "interrupt" | "terminate" => &["yield_time_ms"],
        _ => return Err("Invalid process action".into()),
    };
    for key in fields.keys() {
        if key != "action"
            && !(action != "list" && key == "session_id")
            && !allowed.contains(&key.as_str())
        {
            return Err(format!("{action} does not accept {key}"));
        }
    }
    if action != "list"
        && fields
            .get("session_id")
            .and_then(Value::as_str)
            .is_none_or(str::is_empty)
    {
        return Err(format!("{action} requires session_id"));
    }
    let required: &[&str] = match action.as_str() {
        "wait" | "poll" => &["cursor"],
        "write" | "write_raw" => &["input"],
        "resize" => &["rows", "cols"],
        _ => &[],
    };
    for &field in required {
        if !fields.contains_key(field) {
            return Err(format!("{action} requires {field}"));
        }
    }
    validation::arguments("process", &DEFINITION["parameters"], &Value::Object(fields))
}

fn wait(id: &str, cursor: usize) -> String {
    format!(
        r#"Call the process tool with {{"action":"wait","session_id":"{id}","cursor":{cursor},"wait_time_ms":60000}}. Do not pass yield_time_ms to the wait action."#
    )
}
fn poll(id: &str, cursor: usize) -> String {
    format!(
        r#"For a quick status check, call the process tool with {{"action":"poll","session_id":"{id}","cursor":{cursor},"yield_time_ms":1000}}."#
    )
}
fn append(text: String, status: String) -> String {
    if text.is_empty() {
        status
    } else {
        format!("{text}\n\n{status}")
    }
}

impl Jobs {
    fn open_saved(&self, chat: &Chat<'_>) {
        if chat.file.is_some()
            && let Some(agent) = self.agent.as_deref()
        {
            self.service.enable_completions(agent);
        }
    }

    /// Resolve the profile independently of the chat path, as the read tool
    /// does. Only catalog sessions can promote artifacts. External saved
    /// chats can recover process results, while unsaved chats stay in memory.
    fn promote(
        &self,
        chat: &Chat<'_>,
        call: &Value,
        id: &str,
        kind: &str,
    ) -> Option<(usize, String)> {
        use std::time::{SystemTime, UNIX_EPOCH};
        use waing_host::artifacts::{Limits, Producer, Store};
        let agent = self.agent.as_deref()?;
        let catalog = agent.join("sessions").canonicalize().ok()?;
        let file = chat.file?.canonicalize().ok()?;
        let session = file.strip_prefix(&catalog).ok()?.to_str()?;
        let mut output = self.service.completed_output(chat.id, id)?;
        let lines = output.split_terminator('\n').count();
        let mut keys = chat.keys();
        if let Some(key) = chat.secret {
            keys.push(key.to_owned());
        }
        keys.sort_by_key(|k| std::cmp::Reverse(k.len()));
        for key in keys.iter().filter(|k| !k.is_empty()) {
            output = output.replace(key, "[redacted]");
        }
        // Overlapping keys, or a key contained in the mask itself, must
        // never leave a known key in the object store.
        let contains_key = |text: &str| keys.iter().any(|k| !k.is_empty() && text.contains(k));
        if contains_key(&output) {
            return None;
        }
        let producer = Producer {
            session_entry_id: None,
            tool_call_id: call["id"]
                .as_str()
                .filter(|id| !id.is_empty() && !contains_key(id))
                .map(str::to_owned),
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()?
            .as_millis() as u64;
        let store = Store::new(agent, &catalog, Limits::default()).ok()?;
        let notice = match store.promote(session, output.as_bytes(), kind, producer, false, now) {
            Ok(id) => format!(
                "Full output artifact: {id}. Use read with path={id}, byte_offset=0, byte_limit=51200."
            ),
            Err(_) => "Full output artifact unavailable.".to_owned(),
        };
        Some((lines, notice))
    }

    fn launch(
        &self,
        app: &str,
        args: &Value,
        execution: &ToolExecution<'_>,
        keys: waing_host::processes::managed::Keys,
        promote: impl FnOnce(&str) -> Option<(usize, String)>,
    ) -> Result<(String, Value), String> {
        let mut args = args.clone();
        if let Some(prefix) = &self.prefix
            && let Some(command) = args["command"].as_str()
        {
            args["command"] = json!(format!("{prefix}\n{command}"));
        }
        let id = format!("proc_{}", crate::bots::nonce()?);
        let s = self
            .service
            .launch_with_keys_typed(app, &id, &args, execution, keys)?;
        let details = s.details(&id);
        let mut text = s.output;
        let shown = text.len();
        if shown < s.size && s.next == s.size {
            let notice = if let Some((total, notice)) = promote(&id) {
                let first = total.saturating_sub(text.split_terminator('\n').count()) + 1;
                format!("[Showing lines {first}-{total} of {total}. {notice}]")
            } else {
                format!(
                    "[Showing last {shown} bytes of {}. Use process poll with session_id {id} from cursor 0 for earlier output.]",
                    s.size
                )
            };
            text = append(text, notice);
        }
        let status = match s.state {
            State::Exited(0) => return Ok((text, details)),
            State::Exited(code) => format!("Command exited with code {code}"),
            State::TimedOut => format!("Command timed out after {} seconds", args["timeout"]),
            State::Terminated if execution.was_aborted() => "Command aborted".into(),
            State::Terminated => "Command terminated".into(),
            State::Failed if s.limited => {
                "Command stopped after reaching the sanitized-output budget (not a timeout)".into()
            }
            State::Failed => "Command failed to execute".into(),
            _ => {
                let instruction = if args["tty"] == true || args["stdin"] == "open" {
                    let kind = if args["tty"] == true {
                        "PTY input"
                    } else {
                        "Pipe stdin"
                    };
                    format!(
                        r#"{kind} is open. To submit one line, call the process tool with {{"action":"write","session_id":"{id}","input":"<line>"}}. After that write, use the exact wait call returned by its result and its nextCursor."#
                    )
                } else {
                    wait(&id, s.next)
                };
                let notice = format!(
                    "Process {id} is running; command continues in the background. {instruction} {}",
                    poll(&id, s.next)
                );
                return Ok((append(text, notice), details));
            }
        };
        Err(append(text, status))
    }

    fn control(
        &self,
        app: &str,
        raw: &Value,
        execution: &ToolExecution<'_>,
        promote: impl FnOnce(&str) -> Option<(usize, String)>,
    ) -> Result<(String, Option<Value>), String> {
        let args = arguments(raw)?;
        if execution.stop_if_cancelled() {
            return Err("Operation aborted".into());
        }
        if args["action"] == "list" {
            let rows = self.service.list(app)?;
            if rows.is_empty() {
                return Ok(("No active managed processes for this workspace.".into(), None));
            }
            let text = rows
                .into_iter()
                .map(|(id, command)| format!("{id}  running  {command}"))
                .collect::<Vec<_>>()
                .join("\n");
            return Ok((text, None));
        }
        let snapshot = self.service.control_typed(app, &args, execution)?;
        let id = args["session_id"].as_str().unwrap();
        let wait = args["action"] == "wait";
        let save = (wait || snapshot.recovered.is_some())
            && matches!(
                snapshot.state,
                State::Exited(_) | State::TimedOut | State::Terminated | State::Failed
            );
        let details = snapshot.details(id);
        let mut text = render(id, snapshot, !wait);
        if save && let Some((_, notice)) = promote(id) {
            text = append(text, format!("[{notice}]"));
        }
        Ok((text, Some(details)))
    }
}

fn render(id: &str, s: Snapshot, hint: bool) -> String {
    let pos = format!("next cursor {}, output size {}", s.next, s.size);
    let exit = s
        .exit
        .map(|e| e.to_string())
        .unwrap_or_else(|| "None".into());
    let line = match s.state {
        State::Exited(code) => format!("exited with code {code}; {pos}."),
        State::TimedOut => format!("timed out (exit {exit}); {pos}."),
        State::Terminated => format!("was terminated (exit {exit}); {pos}."),
        State::Failed if s.limited => format!(
            "was stopped after reaching the sanitized-output budget; {pos}. This was not a command timeout."
        ),
        State::Failed => format!("failed; {pos}."),
        state => {
            let name = match state {
                State::Stopping => "stopping",
                State::Draining => "draining",
                _ => "running",
            };
            let mut message = format!("is {name}; {pos}. {}", wait(id, s.next));
            if hint {
                message.push(' ');
                message.push_str(&poll(id, s.next));
            }
            message
        }
    };
    let mut text = append(s.output, format!("Process {id} {line}"));
    if s.input_lost {
        text.push_str("\n\nProcess stdin closed before all queued input was delivered.");
    }
    match s.recovered {
        None => text,
        Some(cursor) => format!(
            "Recovered from invalid cursor {cursor}; current output size was {}. Returned available output from cursor 0.\n\n{text}",
            s.size
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reference_process_aliases_and_conflicts() {
        let id = "proc_0123456789abcdef0123456789abcdef";
        let collapsed = id.replace('_', "");
        let wait = arguments(
            &json!({"action":"poll","processId":collapsed,"nextCursor":"0","waitTimeMs":90000}),
        )
        .unwrap();
        assert_eq!(
            wait,
            json!({"action":"wait","session_id":id,"cursor":0,"wait_time_ms":60000})
        );
        let write =
            arguments(&json!({"action":"write_line","sessionId":id,"data":"one\ntwo"})).unwrap();
        assert_eq!(
            write,
            json!({"action":"write_raw","session_id":id,"input":"one\ntwo"})
        );
        for bad in [
            json!({"action":"start","command":"true"}),
            json!({"action":"list","session_id":id}),
            json!({"action":"write","session_id":id,"input":"a","content":"b"}),
            json!({"action":"wait","session_id":id,"cursor":0,"nextCursor":1}),
            json!({"action":"wait","session_id":id,"cursor":0,"wait_time_ms":1000,"yield_time_ms":1}),
            json!({"action":"resize","session_id":id,"rows":20}),
            json!({"action":"resize","session_id":id,"rows":20,"cols":10}),
            json!({"action":"poll","session_id":id}),
            json!({"action":"kill","session_id":id,"yield_time_ms":5}),
        ] {
            assert!(arguments(&bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn managed_execution_distinguishes_invalid_arguments_from_cancellation() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs {
            agent: None,
            service: Service::new(dir.path(), Path::new("/bin/bash")).unwrap(),
            prefix: None,
        };
        let signal = AtomicBool::new(true);
        for (args, stopped) in [
            (json!({"action":"unknown"}), false),
            (json!({"action":"list"}), true),
        ] {
            let execution = ToolExecution::new(&signal);
            assert!(jobs.control("app", &args, &execution, |_| None).is_err());
            assert_eq!(execution.was_aborted(), stopped);
        }
        let execution = ToolExecution::new(&signal);
        assert!(jobs.launch(
            "app",
            &json!({"command":"true"}),
            &execution,
            Box::new(Vec::new),
            |_| None,
        ).is_err());
        assert!(execution.was_aborted());
    }

    #[test]
    fn reference_process_tools_list_write_wait_and_cursor_recovery() {
        let dir = tempfile::tempdir().unwrap();
        let jobs = Jobs {
            agent: None,
            service: Service::new(dir.path(), Path::new("/bin/bash")).unwrap(),
            prefix: None,
        };
        let signal = AtomicBool::new(false);
        let run = ToolExecution::new(&signal);
        let call = |args: Value| jobs.control("app", &args, &run, |_| None).unwrap().0;
        let empty = "No active managed processes for this workspace.";
        assert_eq!(call(json!({"action":"list"})), empty);
        let command = "read line; printf 'got %s' \"$line\"";
        let (started, details) = jobs
            .launch(
                "app",
                &json!({"command":command,"yield_time_ms":0,"stdin":"open"}),
                &run,
                Box::new(Vec::new),
                |_| None,
            )
            .unwrap();
        let id = started.split_whitespace().nth(1).unwrap();
        assert_eq!(details["sessionId"], id);
        assert_eq!(details["status"], "running");
        assert_eq!(details["nextCursor"], 0);
        assert!(details.get("command").is_none());
        assert_eq!(
            call(json!({"action":"list"})),
            format!("{id}  running  {command}")
        );
        let (written, details) = jobs
            .control(
                "app",
                &json!({"action":"write","input":"snow","session_id":id}),
                &run,
                |_| None,
            )
            .unwrap();
        let details = details.unwrap();
        assert_eq!(details["sessionId"], id);
        assert_eq!(details["nextCursor"], 8);
        assert!(written.starts_with("got snow\n\nProcess "), "{written}");
        // Output can become readable before the worker observes the exit.
        // A write reports the current state. Wait from its actual cursor.
        let details = if details["status"] == "exited" {
            details
        } else {
            assert!(matches!(details["status"].as_str(), Some("running" | "draining")));
            assert!(written.contains(&wait(id, 8)));
            jobs.control("app", &json!({"action":"wait","cursor":details["nextCursor"],
                "session_id":id,"wait_time_ms":5000}), &run, |_| None).unwrap().1.unwrap()
        };
        assert_eq!(details["status"], "exited");
        assert_eq!(details["sessionId"], id);
        assert_eq!(details["nextCursor"], 8);
        assert_eq!(details["outputSize"], 8);
        assert_eq!(details["exitCode"], 0);
        assert_eq!(details["durableOutput"], false);
        let expected =
            format!("got snow\n\nProcess {id} exited with code 0; next cursor 8, output size 8.");
        assert_eq!(
            call(json!({"action":"wait","cursor":8,"session_id":id})),
            expected
        );
        assert_eq!(
            call(json!({"action":"poll","cursor":0,"session_id":id})),
            expected
        );
        assert_eq!(
            call(json!({"action":"poll","cursor":1234,"session_id":id})),
            format!(
                "Recovered from invalid cursor 1234; current output size was 8. Returned available output from cursor 0.\n\n{expected}"
            )
        );
        assert_eq!(call(json!({"action":"list"})), empty);
    }
}

#[cfg(test)]
mod artifacts;
