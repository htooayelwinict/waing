//! One app session's managed shell. A foreground launch owns the supervisor
//! until it yields. Only detached jobs need a driver between tool calls.
use super::{Budget, Error, LocalTransport, Origin, Owner, Process, Signal, State, valid_id};
use crate::r#loop::ToolExecution;
use serde_json::Value;
use std::{
    collections::VecDeque,
    fs::File,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, OnceLock,
        atomic::AtomicBool,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

mod checkpoint;
mod completions;
pub type Keys = Box<dyn Fn() -> Vec<String> + Send + Sync>;

const STEP: Duration = Duration::from_millis(5);
const PAGE: usize = 51_200;
const UNAVAILABLE: &str = "Process service unavailable";
const UNKNOWN: &str = "Unknown process session";

pub(crate) struct Launch<'a> {
    command: &'a str,
    yield_ms: u64,
    timeout: Option<u64>,
    tty: Option<(u16, u16)>,
    input: bool,
}

impl<'a> Launch<'a> {
    pub(crate) fn parse(args: &'a Value) -> Result<Self, String> {
        let command = args["command"]
            .as_str()
            .filter(|s| !s.trim().is_empty() && !s.contains('\0'))
            .ok_or("Invalid command")?;
        let number = |key: &str, default: u64, min, max| match args.get(key) {
            None => Ok(default),
            Some(v) => v
                .as_u64()
                .filter(|n| (min..=max).contains(n))
                .ok_or_else(|| format!("{key} must be an integer between {min} and {max}")),
        };
        let timeout = args
            .get("timeout")
            .map(|value| {
                let duration = value
                    .as_f64()
                    .and_then(|s| Duration::try_from_secs_f64(s).ok())
                    .filter(|d| !d.is_zero())
                    .ok_or("timeout must be a positive number")?;
                u64::try_from(duration.as_millis().max(1)).map_err(|_| "Invalid timeout")
            })
            .transpose()?;
        let input = match args.get("stdin") {
            None => false,
            Some(s) if s == "closed" => false,
            Some(s) if s == "open" => true,
            _ => return Err("stdin must be either 'closed' or 'open'".into()),
        };
        let tty = args
            .get("tty")
            .unwrap_or(&Value::Bool(false))
            .as_bool()
            .ok_or("tty must be a boolean")?;
        if !tty && (args.get("rows").is_some() || args.get("cols").is_some()) {
            return Err("rows and cols require tty=true".into());
        }
        Ok(Self {
            command,
            yield_ms: number("yield_time_ms", 10_000, 0, 30_000)?,
            timeout,
            tty: tty.then_some((
                number("rows", 24, 2, 200)? as u16,
                number("cols", 80, 20, 500)? as u16,
            )),
            input: input || tty,
        })
    }
}

/// A bounded observation. Cursor positions are bytes of sanitized UTF-8.
#[derive(Debug)]
pub struct Snapshot {
    pub state: State,
    pub durable_output: bool,
    pub exit: Option<i32>,
    pub output: String,
    pub size: usize,
    pub next: usize,
    pub limited: bool,
    pub input_lost: bool,
    pub recovered: Option<usize>,
}

/// tools/truncate.py counts a trailing newline as part of the last line.
/// Preserve it on an exact fit. A truncated page contains joined complete
/// lines, except when even the last line exceeds the byte limit.
fn terminal_tail(text: &str) -> &str {
    let body = text.strip_suffix('\n').unwrap_or(text);
    let start = body.ceil_char_boundary(body.len().saturating_sub(PAGE));
    let page = &body[start..];
    if let Some((i, _)) = page.rmatch_indices('\n').nth(1999) {
        return &page[i + 1..];
    }
    if text.len() <= PAGE {
        return text;
    }
    if start > 0
        && body.as_bytes()[start - 1] != b'\n'
        && let Some((_, rest)) = page.split_once('\n')
    {
        return rest;
    }
    page
}

fn observe(
    text: &str,
    cursor: usize,
    max: usize,
    tail: bool,
    closed: bool,
) -> (&str, usize, Option<usize>) {
    let size = text.len();
    let recovered = (!text.is_char_boundary(cursor)).then_some(cursor);
    let start = if recovered.is_some() { 0 } else { cursor };
    let (output, next) = if closed && (tail || recovered.is_some()) {
        (terminal_tail(text), size)
    } else {
        let end = text.floor_char_boundary((start + max).min(size));
        (&text[start..end], end)
    };
    (output, next, recovered)
}

type Child = Process<LocalTransport>;
struct Entry {
    process: Child,
    start: Instant,
    ended: Option<Instant>,
    save: Option<completions::Save>,
    persisted: bool,
}

impl Entry {
    fn now(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn step(&mut self, abort: bool) {
        let now = self.now();
        // Until the initial handoff the caller still owns cancellation, even
        // if the clock passed yield_ms between two supervisor turns. Detached
        // drivers never receive an observer's cancellation.
        if abort {
            self.process.close();
        } else {
            // OutputLimit initiates shutdown. Keep advancing through settlement.
            match self.process.advance(now, false) {
                Ok(_) | Err(Error::OutputLimit) => {}
                Err(_) => self.process.close(),
            }
        }
        if self.process.closed() {
            self.finish();
        }
    }

    fn finish(&mut self) {
        self.ended.get_or_insert_with(Instant::now);
        if let Some(save) = self.save.take() {
            // A storage failure must not turn a completed command into a retry.
            self.persisted = save.persist(&self.process, self.now()).is_ok();
        }
    }

    fn snapshot(&self, cursor: usize, max: usize, tail: bool) -> Snapshot {
        let p = &self.process;
        let text = p.text();
        let size = text.len();
        let (output, next, recovered) = observe(text, cursor, max, tail, p.closed());
        Snapshot {
            state: p.state,
            durable_output: self.persisted,
            exit: p.exit_code(),
            output: output.into(),
            size,
            next,
            limited: p.limited,
            input_lost: p.input_lost(),
            recovered,
        }
    }
}

struct Job {
    id: String,
    owner: Owner,
    command: String,
    entry: Arc<Mutex<Entry>>,
    driver: Option<JoinHandle<()>>,
}

impl Job {
    fn lock(&self) -> MutexGuard<'_, Entry> {
        self.entry.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn detach(&mut self) -> Result<(), String> {
        let entry = Arc::clone(&self.entry);
        self.driver = Some(
            thread::Builder::new()
                .name("waing-process".into())
                .spawn(move || {
                    loop {
                        {
                            let mut item = entry.lock().unwrap_or_else(|e| e.into_inner());
                            if item.ended.is_some() {
                                break;
                            }
                            item.step(false);
                            if item.ended.is_some() {
                                break;
                            }
                        }
                        thread::park_timeout(STEP);
                    }
                })
                .map_err(|_| UNAVAILABLE)?,
        );
        Ok(())
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        {
            let mut item = self.lock();
            item.process.close();
            item.finish();
        }
        if let Some(driver) = self.driver.take() {
            driver.thread().unpark();
            let _ = driver.join();
        }
    }
}

/// A chat's sequential tool calls share this service. Drivers take only their
/// own job lock, so an observer waiting on one job never stalls another.
pub struct Service {
    jobs: Mutex<VecDeque<Job>>,
    budget: Budget,
    cwd: File,
    workspace: String,
    shell: PathBuf,
    results: OnceLock<PathBuf>,
}

impl Service {
    pub fn new(cwd: &Path, shell: &Path) -> Result<Self, String> {
        Ok(Self {
            jobs: Mutex::default(),
            budget: Budget::new(512 * 1024 * 1024),
            cwd: File::open(cwd).map_err(|_| UNAVAILABLE)?,
            workspace: cwd
                .canonicalize()
                .map_err(|_| UNAVAILABLE)?
                .to_str()
                .ok_or(UNAVAILABLE)?
                .to_owned(),
            shell: shell.into(),
            results: OnceLock::new(),
        })
    }

    /// Feature registration also runs during CLI validation and unsaved chats.
    /// Bind storage only when the first saved tool call actually needs it.
    pub fn enable_completions(&self, agent: &Path) {
        if self.results.get().is_none()
            && let Ok(root) = completions::initialize(agent)
        {
            let _ = self.results.set(root);
        }
    }

    #[cfg(test)]
    fn with_completions(self, agent: &Path) -> Self {
        self.enable_completions(agent);
        self
    }

    fn owner(&self, app: &str) -> Owner {
        Owner {
            app: app.into(),
            workspace: self.workspace.clone(),
            origin: Origin::Agent,
        }
    }

    fn jobs(&self) -> Result<MutexGuard<'_, VecDeque<Job>>, String> {
        let mut jobs = self.jobs.lock().map_err(|_| UNAVAILABLE)?;
        let mut retained = 0;
        jobs.retain(|j| match j.lock().ended {
            None => true,
            Some(t) if t.elapsed().as_secs() >= 900 => false,
            Some(_) => {
                retained += 1;
                retained <= 64
            }
        });
        Ok(jobs)
    }

    /// Copy the completed spool for its owner. Release both locks before
    /// the caller redacts or persists the bytes.
    pub fn completed_output(&self, app: &str, id: &str) -> Option<String> {
        let owner = self.owner(app);
        let jobs = self.jobs().ok()?;
        let Some(job) = jobs.iter().find(|j| j.id == id) else {
            drop(jobs);
            return Some(
                completions::load(self.results.get()?, &owner, id, None)
                    .ok()?
                    .output,
            );
        };
        if job.owner != owner {
            return None;
        }
        let item = job.lock();
        item.ended.map(|_| item.process.text().to_owned())
    }

    pub fn list(&self, app: &str) -> Result<Vec<(String, String)>, String> {
        let owner = self.owner(app);
        Ok(self
            .jobs()?
            .iter()
            .filter(|j| j.owner == owner && j.lock().ended.is_none())
            .map(|j| (j.id.clone(), j.command.clone()))
            .collect())
    }

    pub fn launch(
        &self,
        app: &str,
        id: &str,
        args: &Value,
        abort: &AtomicBool,
    ) -> Result<Snapshot, String> {
        self.launch_with_keys(app, id, args, abort, Box::new(Vec::new))
    }

    pub fn launch_with_keys(
        &self,
        app: &str,
        id: &str,
        args: &Value,
        abort: &AtomicBool,
        keys: Keys,
    ) -> Result<Snapshot, String> {
        self.launch_with_keys_typed(app, id, args, &ToolExecution::new(abort), keys)
    }

    pub fn launch_with_keys_typed(
        &self,
        app: &str,
        id: &str,
        args: &Value,
        execution: &ToolExecution<'_>,
        keys: Keys,
    ) -> Result<Snapshot, String> {
        let launch = Launch::parse(args)?;
        let owner = self.owner(app);
        let mut jobs = self.jobs()?;
        if app.is_empty() || !valid_id(id) || jobs.iter().any(|j| j.id == id) {
            return Err("Invalid process identity".into());
        }
        let active = || jobs.iter().filter(|j| j.lock().ended.is_none());
        if active().count() >= 16 || active().filter(|j| j.owner == owner).count() >= 4 {
            return Err("Too many active managed processes".into());
        }
        if execution.stop_if_cancelled() {
            return Err("Operation aborted".into());
        }
        let start = Instant::now();
        let port =
            LocalTransport::spawn(&self.cwd, &self.shell, &["-c", launch.command], launch.tty)
                .map_err(|_| "Shell launch failed")?;
        let mut process = Process::new(
            owner.clone(),
            id,
            port,
            launch.yield_ms,
            launch.timeout,
            64 * 1024 * 1024,
        )
        .map_err(|_| UNAVAILABLE)?
        .with_budget(self.budget.clone());
        if !launch.input {
            process
                .input(&owner, &[], true)
                .map_err(|_| "Could not close stdin")?;
        }
        let mut item = Entry {
            persisted: false,
            process,
            start,
            ended: None,
            save: self.results.get().cloned().map(|root| completions::Save {
                root,
                keys,
                tty: launch.tty.is_some(),
            }),
        };
        loop {
            item.step(execution.stop_if_cancelled());
            if item.ended.is_some() || item.process.detached {
                break;
            }
            thread::sleep(STEP);
        }
        if item.ended.is_none() && execution.stop_if_cancelled() {
            item.step(true);
        }
        let snapshot = item.snapshot(0, PAGE, true);
        let mut job = Job {
            id: id.into(),
            owner,
            command: launch.command.chars().take(200).collect(),
            entry: Arc::new(Mutex::new(item)),
            driver: None,
        };
        if !snapshot.state.terminal() {
            job.detach()?;
        }
        jobs.push_front(job);
        Ok(snapshot)
    }

    /// Commands are already validated against the provider schema. Check
    /// ownership again before reading output or sending anything to the port.
    pub fn control(&self, app: &str, args: &Value, abort: &AtomicBool) -> Result<Snapshot, String> {
        self.control_typed(app, args, &ToolExecution::new(abort))
    }

    pub fn control_typed(&self, app: &str, args: &Value, execution: &ToolExecution<'_>) -> Result<Snapshot, String> {
        let id = args["session_id"].as_str().ok_or(UNKNOWN)?;
        let owner = self.owner(app);
        let jobs = self.jobs()?;
        let job = jobs.iter().find(|j| j.id == id);
        if job.is_some_and(|j| j.owner != owner) {
            return Err(UNKNOWN.into());
        }
        let action = args["action"].as_str().ok_or("Missing action")?;
        let number = |key: &str, default| args[key].as_u64().unwrap_or(default);
        let wait = action == "wait";
        let limit = match action {
            "wait" => number("wait_time_ms", 60_000).min(60_000),
            "kill" | "resize" => 0,
            _ => number(
                "yield_time_ms",
                if action == "terminate" { 2000 } else { 1000 },
            )
            .min(30_000),
        };
        let max = number("max_bytes", PAGE as u64).clamp(1024, PAGE as u64) as usize;
        let start = Instant::now();
        if execution.stop_if_cancelled() {
            return Err("Operation aborted".into());
        }
        let Some(job) = job else {
            drop(jobs);
            if !matches!(action, "poll" | "wait") {
                return Err(UNKNOWN.into());
            }
            let cursor = args["cursor"].as_u64().ok_or("Missing cursor")? as usize;
            return completions::load(
                self.results.get().ok_or(UNKNOWN)?,
                &owner,
                id,
                Some((cursor, max, wait)),
            )
            .map_err(|_| UNKNOWN.into());
        };
        let mut item = job.lock();
        let cursor = match action {
            "wait" | "poll" => args["cursor"].as_u64().ok_or("Missing cursor")? as usize,
            _ => item.process.text().len(),
        };
        let now = item.now();
        let p = &mut item.process;
        match action {
            "poll" | "wait" => Ok(()),
            "write" | "write_raw" => {
                let mut input = args["input"].as_str().ok_or("Missing input")?.to_owned();
                if action == "write" {
                    input.push('\n');
                }
                p.input(&owner, input.as_bytes(), args["eof"] == true)
                    .map(|_| ())
            }
            "resize" => p.resize(
                &owner,
                number("rows", 0).try_into().unwrap_or(0),
                number("cols", 0).try_into().unwrap_or(0),
            ),
            "interrupt" => p.interrupt(&owner),
            "terminate" => p.stop(&owner, Signal::Terminate, now),
            "kill" => p.stop(&owner, Signal::Kill, now),
            _ => return Err("Invalid action".into()),
        }
        .map_err(|e| format!("Cannot {action} process: {e:?}"))?;
        if let Some(driver) = &job.driver {
            driver.thread().unpark();
        }
        loop {
            if execution.stop_if_cancelled() {
                return Err("Operation aborted".into());
            }
            let writing = matches!(action, "write" | "write_raw");
            if writing && item.process.input_lost() {
                return Err("Process stdin write failed: BrokenPipeError".into());
            }
            let delivered = !writing || item.process.queue.is_empty();
            let text = item.process.text();
            if item.ended.is_some()
                || !text.is_char_boundary(cursor)
                || (!wait && delivered && text.len() > cursor)
                || start.elapsed() >= Duration::from_millis(limit)
            {
                return Ok(item.snapshot(cursor, max, wait));
            }
            drop(item);
            thread::sleep(STEP);
            item = job.lock();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    const ID: &str = "proc_1234567890abcdef1234567890abcdef";

    #[test]
    fn durable_foreground_survives_ttl_and_capacity_eviction() {
        let root = tempfile::tempdir().unwrap();
        let service = Service::new(root.path(), Path::new("/bin/bash")).unwrap();
        let service = service.with_completions(root.path());
        let abort = AtomicBool::new(false);
        let mut evicted = Vec::new();
        for index in 0..66 {
            let id = format!("proc_{index:032x}");
            let reply = service
                .launch(
                    "app",
                    &id,
                    &json!({"command":"printf 'final\\n'; exit 7"}),
                    &abort,
                )
                .unwrap();
            assert_eq!(reply.state, State::Exited(7));
            if index == 0 {
                service.jobs.lock().unwrap().front().unwrap().lock().ended =
                    Some(Instant::now() - Duration::from_secs(900));
            }
            if index < 2 {
                evicted.push(id);
            }
        }
        service.list("app").unwrap();
        assert_eq!(service.jobs.lock().unwrap().len(), 64);
        for id in evicted {
            assert!(!service.jobs.lock().unwrap().iter().any(|j| j.id == id));
            let args = json!({"action":"poll","session_id":id,"cursor":2});
            let reply = service.control("app", &args, &abort).unwrap();
            assert_eq!(reply.state, State::Exited(7));
            assert_eq!(
                (reply.output.as_str(), reply.next, reply.size),
                ("nal\n", 6, 6)
            );
            assert_eq!(
                service.completed_output("app", &id).as_deref(),
                Some("final\n")
            );
            assert!(
                service
                    .control("app", &json!({"action":"kill","session_id":id}), &abort)
                    .is_err()
            );
        }
    }

    #[test]
    fn cancel_between_first_tick_and_handoff_stops_the_child_even_past_yield() {
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(dir.path(), Path::new("/bin/bash")).unwrap();
        // A bounded child and a deterministic crossing, regardless of scheduler delays.
        let child = LocalTransport::spawn(
            &service.cwd,
            &service.shell,
            &["-c", "read -t 3 line"],
            None,
        )
        .unwrap();
        let process = Process::new(service.owner("app"), ID, child, 1, None, PAGE).unwrap();
        let mut item = Entry {
            persisted: false,
            process,
            start: Instant::now() - Duration::from_millis(5),
            ended: None,
            save: None,
        };
        let deadline = Instant::now() + Duration::from_secs(1);
        while item.ended.is_none() && Instant::now() < deadline {
            item.step(true);
            thread::sleep(STEP);
        }
        assert_eq!(item.process.state, State::Terminated);
        assert!(item.process.closed());
        assert!(!item.process.detached);
    }

    // macOS head -c 1 can read ahead through the whole pipe. Limit the
    // read itself to one byte so pending writes cannot drain before close.
    // Keep dd's transfer statistics out of the observed child output.
    const ONE_BYTE: &str = "dd bs=1 count=1 2>/dev/null";

    #[test]
    fn partial_input_reader_leaves_the_rest_of_the_pipe_unread() {
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new("/bin/bash")
            .current_dir(dir.path())
            .args(["-c", &format!("printf ab | {{ {ONE_BYTE} > first; cat; }}")])
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(std::fs::read(dir.path().join("first")).unwrap(), b"a");
        assert_eq!(output.stdout, b"b");
    }

    #[test]
    fn a_partially_consumed_input_queue_is_not_acknowledged_again_after_failure() {
        let dir = tempfile::tempdir().unwrap();
        let service = Service::new(dir.path(), Path::new("/bin/bash")).unwrap();
        let run = AtomicBool::new(false);
        let command = format!(
            "while [ ! -f go ]; do sleep 0.02; done; {ONE_BYTE} > first; exec 0<&-; sleep 3"
        );
        service
            .launch(
                "app",
                ID,
                &json!({"command":command,"yield_time_ms":0,"stdin":"open","timeout":8}),
                &run,
            )
            .unwrap();
        // Fill the native pipe before allowing one byte through. Capacity varies by OS.
        for _ in 0..128 {
            service.control("app",&json!({"action":"write_raw","session_id":ID,"input":"a".repeat(16384),"yield_time_ms":0}),&run).unwrap();
            if !service.jobs().unwrap()[0].lock().process.queue.is_empty() {
                break;
            }
        }
        assert!(!service.jobs().unwrap()[0].lock().process.queue.is_empty());
        let go = dir.path().join("go");
        let release = thread::spawn(move || {
            thread::sleep(Duration::from_millis(100));
            std::fs::write(go, "").unwrap();
        });
        let result = service.control(
            "app",
            &json!({"action":"write_raw","session_id":ID,"input":"b","yield_time_ms":1000}),
            &run,
        );
        release.join().unwrap();
        assert_eq!(std::fs::read(dir.path().join("first")).unwrap(), b"a");
        assert!(result.unwrap_err().contains("stdin write failed"));
    }
}
