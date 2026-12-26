//! Single-owner process supervision. One state machine, `Process`, owns a
//! child's leader, the helpers it starts, its input queue, its output and every
//! deadline; a `Port` only reports facts and carries out effects. The caller
//! gives monotonic milliseconds since launch. `LocalTransport` is the native
//! pipe and terminal port; tmux sessions are ports too.
//! No process lookup or launch by command, PID or recovered record.
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

#[cfg(unix)]
pub mod managed;
#[cfg(unix)]
pub mod tmux;

const GRACE: u64 = 2000;
const DRAIN: u64 = 1000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Agent,
    User,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Owner {
    pub app: String,
    pub workspace: String,
    pub origin: Origin,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Signal {
    Terminate,
    Kill,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Foreground,
    Detached,
    Stopping,
    Draining,
    Exited(i32),
    TimedOut,
    Terminated,
    Failed,
}

impl State {
    fn terminal(self) -> bool {
        matches!(
            self,
            Self::Exited(_) | Self::TimedOut | Self::Terminated | Self::Failed
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Worker,
    Capacity,
    Unknown,
    Closed,
    Cursor,
    InputLimit,
    Input(usize),
    OutputLimit,
    WaitCancelled,
    Invalid,
}

/// What a scan found of the processes a job started besides its leader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Helpers {
    /// This port does not track helpers.
    Untracked,
    /// The scan saw every process, and nothing the job started is alive.
    None,
    /// Something the job started is alive.
    Live,
    /// The scan could not see every process.
    Unknown,
}

/// The process a `Process` supervises, as facts and effects only. It holds no
/// policy and no copy of the supervisor's state. Nothing here waits for the
/// child, except `wait`, which is bounded. A tmux port runs bounded tmux
/// commands: `exit` asks the pane at most every 50 ms, and each `write`,
/// `interrupt` and `resize` asks it again before it acts.
pub trait Port {
    /// The leader's exit, seen without reaping it. An error means the leader
    /// can no longer be proven ours.
    fn exit(&mut self) -> io::Result<Option<i32>>;
    /// None: nothing is ready. Some(0): every writer has closed.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>>;
    /// Whether the port can carry this entire proposed queue, including
    /// any partial character left by an earlier input. Native ports are binary.
    fn valid_input(&self, _queued: &[u8]) -> bool {
        true
    }
    /// `WouldBlock` writes nothing. Ok(0) is a failure.
    fn write(&mut self, data: &[u8]) -> io::Result<usize>;
    fn close_input(&mut self);
    /// The leader's group and every recorded helper. False when nothing was
    /// sent because the leader is no longer provably ours.
    fn signal(&mut self, s: Signal) -> bool;
    /// The keyboard interrupt. False when it was not delivered.
    fn interrupt(&mut self) -> bool {
        false
    }
    /// Record the processes the job has started, and report whether any lives.
    fn scan(&mut self) -> Helpers;
    /// Wait at most `ms` for the leader to exit, discarding its output.
    fn wait(&mut self, ms: u64) -> io::Result<Option<i32>>;
    /// Close every endpoint and reap the leader without waiting for it. A
    /// leader that has not exited yet is left to finish where it cannot
    /// block us. A tmux port ends its session here, one bounded command.
    fn release(&mut self);
    fn resize(&mut self, _rows: u16, _cols: u16) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
    /// A terminal has no separate end of input.
    fn tty(&self) -> bool {
        false
    }
}

fn valid_id(id: &str) -> bool {
    id.len() == 37
        && id.starts_with("proc_")
        && id[5..]
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

fn page(text: &str, cursor: usize, max: usize) -> Result<&str, Error> {
    if !text.is_char_boundary(cursor) {
        return Err(Error::Cursor);
    }
    if !(1..=51200).contains(&max) {
        return Err(Error::Invalid);
    }
    let end = text.floor_char_boundary(cursor.saturating_add(max).min(text.len()));
    if end == cursor && cursor < text.len() {
        return Err(Error::Capacity);
    }
    Ok(&text[cursor..end])
}

/// Metadata from a trusted completion store. A restored record never grants
/// access to a live transport. Workspace keys must already be canonical.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Completion {
    workspace: String,
    origin: Origin,
    id: String,
    state: State,
    size: usize,
    digest: [u8; 32],
    /// Absent unless set, so other records read as before.
    #[serde(default, skip_serializing_if = "is_false")]
    input_lost: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    helpers_stopped: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl Completion {
    pub fn recover(&self, owner: &Owner, id: &str, data: &[u8]) -> Result<State, Error> {
        if !valid_id(id)
            || id != self.id
            || owner.workspace.is_empty()
            || owner.workspace != self.workspace
            || owner.origin != self.origin
            || !self.state.terminal()
            || self.size != data.len()
            || Sha256::digest(data)[..] != self.digest
            || std::str::from_utf8(data).is_err()
        {
            return Err(Error::Unknown);
        }
        Ok(self.state)
    }

    /// Accepted input that was still queued when the child's input closed.
    pub fn input_lost(&self) -> bool {
        self.input_lost
    }

    /// Processes the command left behind were stopped when it finished.
    pub fn helpers_stopped(&self) -> bool {
        self.helpers_stopped
    }

    pub fn page<'a>(
        &self,
        o: &Owner,
        id: &str,
        s: &'a str,
        c: usize,
        n: usize,
    ) -> Result<&'a str, Error> {
        self.recover(o, id, s.as_bytes())?;
        page(s, c, n)
    }
}

#[derive(Clone)]
pub struct Budget {
    limit: usize,
    used: Arc<AtomicUsize>,
}

impl Budget {
    pub fn new(limit: usize) -> Self {
        Self {
            limit,
            used: Arc::default(),
        }
    }

    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }

    fn reserve(&self, n: usize) -> bool {
        self.used
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.checked_add(n).filter(|&x| x <= self.limit)
            })
            .is_ok()
    }
}

#[derive(Default)]
enum Control {
    #[default]
    Normal,
    Escape,
    Csi,
    String,
    StringEscape,
}

struct Output {
    text: String,
    cap: usize,
    budget: Budget,
    pending: Vec<u8>,
    control: Control,
    cr: bool,
}

impl Drop for Output {
    fn drop(&mut self) {
        self.budget
            .used
            .fetch_sub(self.text.len(), Ordering::Relaxed);
    }
}

impl Output {
    fn new(cap: usize) -> Self {
        Self {
            text: String::new(),
            cap,
            budget: Budget::new(cap),
            pending: Vec::new(),
            control: Control::Normal,
            cr: false,
        }
    }

    fn push(&mut self, c: char) -> Result<(), Error> {
        let n = c.len_utf8();
        if n > self.cap - self.text.len() || !self.budget.reserve(n) {
            return Err(Error::OutputLimit);
        }
        self.text.push(c);
        Ok(())
    }

    fn character(&mut self, c: char) -> Result<(), Error> {
        use Control::*;
        self.control = match self.control {
            Normal => {
                if std::mem::take(&mut self.cr) {
                    self.push('\n')?;
                    if c == '\n' {
                        return Ok(());
                    }
                }
                match c {
                    '\r' => {
                        self.cr = true;
                        Normal
                    }
                    '\x1b' => Escape,
                    '\u{9b}' => Csi,
                    '\u{90}' | '\u{98}' | '\u{9d}'..='\u{9f}' => String,
                    _ => {
                        if !c.is_control() || matches!(c, '\t' | '\n') {
                            self.push(c)?
                        }
                        Normal
                    }
                }
            }
            Escape => match c {
                '[' => Csi,
                ']' | 'P' | 'X' | '^' | '_' => String,
                _ => Normal,
            },
            Csi => {
                if ('@'..='~').contains(&c) {
                    Normal
                } else {
                    Csi
                }
            }
            String => match c {
                '\x07' | '\u{9c}' => Normal,
                '\x1b' => StringEscape,
                _ => String,
            },
            StringEscape => match c {
                '\\' => Normal,
                '\x1b' => StringEscape,
                _ => String,
            },
        };
        Ok(())
    }

    fn append(&mut self, data: &[u8]) -> Result<(), Error> {
        // Keep at most one incomplete scalar across reads, even for huge input.
        for chunk in data.chunks(4096) {
            let mut bytes = std::mem::take(&mut self.pending);
            bytes.extend_from_slice(chunk);
            let mut rest = bytes.as_slice();
            while !rest.is_empty() {
                match std::str::from_utf8(rest) {
                    Ok(s) => {
                        for c in s.chars() {
                            self.character(c)?
                        }
                        break;
                    }
                    Err(e) => {
                        let (valid, tail) = rest.split_at(e.valid_up_to());
                        for c in std::str::from_utf8(valid)
                            .expect("validated prefix")
                            .chars()
                        {
                            self.character(c)?
                        }
                        if let Some(n) = e.error_len() {
                            self.character(char::REPLACEMENT_CHARACTER)?;
                            rest = &tail[n..]
                        } else {
                            self.pending.extend_from_slice(tail);
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<(), Error> {
        if !self.pending.is_empty() {
            self.character(char::REPLACEMENT_CHARACTER)?
        }
        if self.cr {
            self.push('\n')?
        }
        Ok(())
    }
}
/// Input accepted in one call, and queued in total, at most.
const INPUT_CALL: usize = 16384;
const INPUT_QUEUE: usize = 65536;
/// How soon after its input breaks a child must exit for its own status to stand.
const EXITING: u64 = 50;
/// How often helpers are recorded while the job runs.
const SCAN: u64 = 100;
/// Two clean scans at least this far apart prove that nothing is left.
const RESCAN: u64 = 10;
/// How long a teardown inside a call keeps killing before it reports a loss.
const SETTLE: u64 = 500;

#[derive(Clone, Copy, PartialEq)]
enum Input {
    Open,
    Closed,
    Failed,
}

/// The child's input broke: not yet, in a call without time, or at a moment.
#[derive(Clone, Copy, PartialEq)]
enum Broken {
    No,
    Pending,
    Since(u64),
}

/// The leader has exited. Deadlines are absolute milliseconds.
struct Drain {
    /// When the exit was first seen.
    at: u64,
    seen: usize,
    /// Moves with each output; never past `limit`.
    quiet: u64,
    limit: u64,
}

/// Killing what is left and waiting for proof that nothing is.
struct Settle {
    /// KILL is sent from this moment; until then a TERM's grace runs.
    kill_from: u64,
    until: u64,
    clean: u8,
    last: Option<u64>,
}

/// The one supervisor of a child: the leader, the helpers it starts, its input
/// queue and its output. Every deadline is an absolute millisecond count given
/// by the caller. Stop and cancel act in every state until the job is done.
pub struct Process<P: Port> {
    port: P,
    owner: Owner,
    id: String,
    output: Output,
    limited: bool,
    state: State,
    yield_ms: u64,
    timeout: Option<u64>,
    detached: bool,
    queue: VecDeque<u8>,
    eof: bool,
    input: Input,
    lost: bool,
    broken: Broken,
    cause: Option<State>,
    /// A TERM was sent; KILL follows at this moment.
    kill_at: Option<u64>,
    killed: bool,
    exit: Option<i32>,
    /// The output has ended: every writer has closed.
    ended: bool,
    drain: Option<Drain>,
    settle: Option<Settle>,
    scan_at: u64,
    helpers_stopped: bool,
    incomplete: bool,
    /// Helpers are ended even after a clean exit, as for a server.
    strict: bool,
    closed: bool,
}

impl<P: Port> Process<P> {
    pub fn new(
        owner: Owner,
        id: &str,
        port: P,
        yield_ms: u64,
        timeout: Option<u64>,
        cap: usize,
    ) -> Result<Self, Error> {
        let p = Self {
            port,
            owner,
            id: id.into(),
            output: Output::new(cap),
            limited: false,
            state: State::Foreground,
            yield_ms,
            timeout,
            detached: false,
            queue: VecDeque::new(),
            eof: false,
            input: Input::Open,
            lost: false,
            broken: Broken::No,
            cause: None,
            kill_at: None,
            killed: false,
            exit: None,
            ended: false,
            drain: None,
            settle: None,
            scan_at: 0,
            helpers_stopped: false,
            incomplete: false,
            strict: false,
            closed: false,
        };
        if !valid_id(id)
            || p.owner.app.is_empty()
            || p.owner.workspace.is_empty()
            || timeout == Some(0)
        {
            return Err(Error::Invalid);
        }
        Ok(p)
    }

    /// End every helper even after a clean exit, as a server's are.
    pub(crate) fn strict(mut self) -> Self {
        self.strict = true;
        self
    }

    /// Register only after taking responsibility for teardown. Failed handoff
    /// drops the same guard used for shutdown, even during unwinding.
    pub fn handoff(self, register: impl FnOnce() -> Result<(), Error>) -> Result<Self, Error> {
        register()?;
        Ok(self)
    }

    /// Attach a shared live spool budget during setup, before any output.
    pub fn with_budget(mut self, budget: Budget) -> Self {
        assert!(self.output.text.is_empty(), "attach budget before output");
        self.output.budget = budget;
        self
    }

    fn authorize(&self, owner: &Owner) -> Result<(), Error> {
        if owner != &self.owner {
            return Err(Error::Unknown);
        }
        Ok(())
    }

    pub fn page(&self, owner: &Owner, cursor: usize, max: usize) -> Result<&str, Error> {
        self.authorize(owner)?;
        page(&self.output.text, cursor, max)
    }

    /// Output past its bound freezes the prefix and sends KILL immediately.
    /// Continue advancing until the supervisor observes exit and settles helpers.
    pub fn output(&mut self, data: &[u8]) -> Result<(), Error> {
        if self.closed || self.limited {
            return Err(Error::Closed);
        }
        if let Err(e) = self.output.append(data) {
            self.limit();
            return Err(e);
        }
        Ok(())
    }

    fn limit(&mut self) {
        self.limited = true;
        self.cause = Some(State::Failed);
        self.discard_input();
        self.kill();
        self.state = if self.exit.is_some() {
            State::Draining
        } else {
            State::Stopping
        };
    }

    /// Accept input into the queue and deliver what the child takes now.
    /// `Ok(n)` means n bytes were accepted. Accepted bytes that the child's
    /// input refuses later are reported by `input_lost`.
    pub fn input(&mut self, owner: &Owner, data: &[u8], eof: bool) -> Result<usize, Error> {
        self.authorize(owner)?;
        if self.input != Input::Open
            || self.eof
            || !matches!(self.state, State::Foreground | State::Detached)
        {
            return Err(Error::Closed);
        }
        if eof && self.port.tty() {
            return Err(Error::Invalid);
        }
        if data.len() > INPUT_CALL || data.len() > INPUT_QUEUE - self.queue.len() {
            return Err(Error::InputLimit);
        }
        let previous = self.queue.len();
        self.queue.extend(data);
        if !self.port.valid_input(self.queue.make_contiguous()) {
            self.queue.truncate(previous);
            return Err(Error::Invalid);
        }
        self.eof = eof;
        if self.flush().is_err() {
            self.break_input(Broken::Pending);
        }
        Ok(data.len())
    }

    /// Deliver queued input without blocking. An error is a broken input.
    fn flush(&mut self) -> Result<(), ()> {
        while !self.queue.is_empty() {
            // One contiguous slice, so a port never sees a character split
            // by where the queue happens to wrap.
            let chunk = &*self.queue.make_contiguous();
            match self.port.write(chunk) {
                Ok(n) if n > 0 && n <= chunk.len() => drop(self.queue.drain(..n)),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(()),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                _ => return Err(()),
            }
        }
        if self.eof && self.input == Input::Open {
            self.port.close_input();
            self.input = Input::Closed;
        }
        Ok(())
    }

    fn break_input(&mut self, when: Broken) {
        self.lost |= !self.queue.is_empty();
        self.queue.clear();
        self.input = Input::Failed;
        if self.exit.is_none() && self.broken == Broken::No {
            self.broken = when;
        }
    }

    /// A stop drops queued input; it was never delivered and never will be,
    /// so it is lost.
    fn discard_input(&mut self) {
        self.lost |= !self.queue.is_empty();
        self.queue.clear();
        if self.input == Input::Open {
            self.input = Input::Closed;
        }
    }

    pub fn stop(&mut self, owner: &Owner, s: Signal, ms: u64) -> Result<(), Error> {
        self.authorize(owner)?;
        if self.closed {
            return Err(Error::Closed);
        }
        if self.observe(ms).is_err() {
            self.fail();
            return Err(Error::Worker);
        }
        self.request(s, ms, State::Terminated);
        Ok(())
    }

    /// A stop reaches the leader while it runs, and its helpers after.
    fn request(&mut self, s: Signal, now: u64, cause: State) {
        if self.exit.is_none() {
            self.cause.get_or_insert(cause);
        } else if !self.ended {
            // Only helpers are left, and they still hold the output.
            self.helpers_stopped = true;
        }
        self.discard_input();
        match s {
            Signal::Kill => self.kill(),
            Signal::Terminate if self.killed || self.kill_at.is_some() => {}
            Signal::Terminate => {
                self.port.signal(Signal::Terminate);
                self.kill_at = Some(now.saturating_add(GRACE));
            }
        }
    }

    fn kill(&mut self) {
        if !self.killed {
            self.port.signal(Signal::Kill);
            self.killed = true;
            self.kill_at = None;
        }
    }

    fn observe(&mut self, now: u64) -> io::Result<()> {
        if self.exit.is_none()
            && let Some(code) = self.port.exit()?
        {
            self.exit = Some(code);
            self.drain = Some(Drain {
                at: now,
                seen: self.output.text.len(),
                quiet: now.saturating_add(DRAIN),
                limit: now.saturating_add(GRACE),
            });
        }
        Ok(())
    }

    /// The leader can no longer be watched: end everything now, bounded.
    fn fail(&mut self) {
        self.cause = Some(State::Failed);
        self.discard_input();
        self.teardown();
        self.finish(State::Failed);
    }

    /// Stop everything inside this call: TERM, a bounded wait, KILL, another,
    /// then kill helpers until two clean scans and the output's end, or the
    /// bound. A port without helper tracking waits for the output's end
    /// alone. Used where no later turn will come: a lost leader and a
    /// dropped job.
    fn teardown(&mut self) {
        if self.exit.is_none() && !self.killed {
            if self.kill_at.is_none() && !self.port.signal(Signal::Terminate) {
                self.incomplete = true;
            }
            self.exit = self.port.wait(GRACE).ok().flatten();
        }
        // KILL follows even when the leader ended on TERM: a helper that
        // ignores TERM may remain, and the group is still reserved by the
        // unreaped leader. A port without helper tracking sees no other way.
        if !self.killed || self.exit.is_none() {
            if !self.port.signal(Signal::Kill) {
                self.incomplete = true;
            }
            self.killed = true;
            if self.exit.is_none() {
                self.exit = self.port.wait(GRACE).ok().flatten();
            }
        }
        let start = std::time::Instant::now();
        let mut clean = 0;
        let mut buf = [0; 8192];
        loop {
            for _ in 0..8 {
                match self.port.read(&mut buf) {
                    Ok(Some(1..)) => {}
                    Ok(Some(0)) | Err(_) => {
                        self.ended = true;
                        break;
                    }
                    Ok(None) => break,
                }
            }
            match self.port.scan() {
                // Nothing is tracked, so the output's end is the only proof.
                Helpers::Untracked => {
                    if self.ended {
                        break;
                    }
                }
                Helpers::None => {
                    clean += 1;
                    if clean >= 2 && self.ended {
                        break;
                    }
                }
                Helpers::Live | Helpers::Unknown => {
                    clean = 0;
                    self.helpers_stopped = true;
                    if !self.port.signal(Signal::Kill) {
                        self.incomplete = true;
                        break;
                    }
                }
            }
            if start.elapsed().as_millis() as u64 >= SETTLE {
                self.incomplete = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(RESCAN));
        }
    }

    fn finish(&mut self, state: State) {
        // Accepted input still queued now will never reach the child.
        self.lost |= !self.queue.is_empty();
        self.queue.clear();
        let state = if self.output.finish().is_err() {
            State::Failed
        } else {
            state
        };
        self.port.release();
        self.closed = true;
        self.state = state;
    }

    fn enter_settle(&mut self, now: u64, kill_from: u64) {
        if self.settle.is_none() {
            self.settle = Some(Settle {
                kill_from,
                until: kill_from.max(now).saturating_add(DRAIN),
                clean: 0,
                last: None,
            });
        }
    }

    /// Call on each monitor turn, including after detachment. Drained means all
    /// reader sources have delivered their last chunk. A job that finishes in
    /// this turn reports its final state and ignores the cancel.
    pub fn tick(&mut self, ms: u64, drained: bool, cancel: bool) -> Result<State, Error> {
        if self.closed {
            return Ok(self.state);
        }
        self.ended |= drained;
        if self.observe(ms).is_err() {
            self.fail();
            return Ok(self.state);
        }
        if self.broken == Broken::Pending {
            self.broken = Broken::Since(ms);
        }
        if self.input == Input::Open
            && (!self.queue.is_empty() || self.eof)
            && self.flush().is_err()
        {
            self.break_input(Broken::Since(ms));
        }
        if ms >= self.scan_at {
            self.scan_at = ms.saturating_add(SCAN);
            self.port.scan();
        }
        let foreground = !self.detached && ms <= self.yield_ms;
        if self.exit.is_none() {
            self.run(ms, cancel, foreground);
            if self.observe(ms).is_err() {
                self.fail();
                return Ok(self.state);
            }
        }
        if let Some(code) = self.exit
            && self.drain(ms, cancel, foreground, code)
        {
            return Ok(self.state);
        }
        self.state = if self.exit.is_some() {
            State::Draining
        } else if self.cause.is_some() {
            State::Stopping
        } else if self.detached {
            State::Detached
        } else {
            State::Foreground
        };
        if cancel && !foreground {
            return Err(Error::WaitCancelled);
        }
        Ok(self.state)
    }

    /// The leader runs: deadlines, a broken input, a cancel, the yield.
    fn run(&mut self, ms: u64, cancel: bool, foreground: bool) {
        if self.kill_at.is_some_and(|at| ms >= at) {
            self.kill();
        } else if self.cause.is_none() {
            let broken = matches!(self.broken, Broken::Since(t) if ms >= t.saturating_add(DRAIN));
            if broken {
                self.request(Signal::Terminate, ms, State::Failed);
            } else if self.timeout.is_some_and(|at| ms >= at) {
                self.request(Signal::Terminate, ms, State::TimedOut);
            } else if cancel && foreground {
                self.request(Signal::Kill, ms, State::Terminated);
            } else if !cancel && ms >= self.yield_ms {
                self.detached = true;
            }
        } else if cancel && foreground {
            self.kill();
        }
    }

    /// The leader has exited. Returns true once the job is done.
    fn drain(&mut self, ms: u64, cancel: bool, foreground: bool, code: i32) -> bool {
        let Some(drain) = self.drain.as_mut() else {
            return false;
        };
        let size = self.output.text.len();
        if size != drain.seen {
            drain.seen = size;
            drain.quiet = ms.saturating_add(DRAIN).min(drain.limit.max(ms));
        }
        let (at, quiet, limit) = (drain.at, drain.quiet, drain.limit);
        // A child whose input broke must exit at once for its status to stand.
        if let Broken::Since(t) = self.broken
            && at > t.saturating_add(EXITING)
        {
            self.cause.get_or_insert(State::Failed);
        }
        // A timeout reached while helpers still hold the output stops them;
        // the leader's own status stands.
        if self.settle.is_none()
            && !self.ended
            && !self.killed
            && self.kill_at.is_none()
            && self.timeout.is_some_and(|at| ms >= at)
        {
            self.request(Signal::Terminate, ms, State::TimedOut);
        }
        if self.settle.is_none() {
            if self.killed {
                self.enter_settle(ms, ms);
            } else if ms >= limit && !self.ended {
                // The limit is absolute: a TERM sent while draining does not
                // extend it.
                self.helpers_stopped = true;
                self.kill();
                self.enter_settle(ms, ms);
            } else if let Some(kill_at) = self.kill_at {
                if ms >= kill_at || (cancel && foreground) {
                    self.kill();
                    self.enter_settle(ms, ms);
                } else if self.ended {
                    // Quiet helpers keep the rest of the TERM's grace.
                    self.enter_settle(ms, kill_at);
                }
            } else if self.ended && !self.strict {
                // A clean finish leaves quiet background work alone.
                let state = self.cause.unwrap_or(State::Exited(code));
                self.finish(state);
                return true;
            } else if self.ended || cancel && foreground {
                self.kill();
                self.enter_settle(ms, ms);
            } else if ms >= quiet.min(limit) {
                self.helpers_stopped = true;
                self.kill();
                self.enter_settle(ms, ms);
            }
        } else if cancel && foreground {
            // A foreground cancel cuts what is left of a TERM's grace.
            self.kill();
        }
        self.settle(ms, code)
    }

    /// Kill what is left, then finish on proof that nothing is, or at the bound.
    fn settle(&mut self, ms: u64, code: i32) -> bool {
        let Some(settle) = self.settle.as_mut() else {
            return false;
        };
        if ms >= settle.kill_from && !self.killed {
            self.killed = true;
            self.kill_at = None;
            self.port.signal(Signal::Kill);
        }
        let tracked = self.port.scan();
        let clean = match tracked {
            Helpers::Untracked => true,
            Helpers::None => {
                if settle
                    .last
                    .is_none_or(|last| ms >= last.saturating_add(RESCAN))
                {
                    settle.clean += 1;
                    settle.last = Some(ms);
                }
                settle.clean >= 2
            }
            Helpers::Live | Helpers::Unknown => {
                settle.clean = 0;
                if self.killed {
                    self.helpers_stopped = true;
                    self.port.signal(Signal::Kill);
                }
                false
            }
        };
        // The output's end is part of the proof for every port. For a port
        // without helper tracking it is all of the proof, so the job waits
        // for it after the kill, up to the bound.
        let done = clean && self.ended;
        if !done && ms < settle.until {
            return false;
        }
        // Without tracking, nothing proves that a TERM was enough, so the
        // pending KILL goes to whatever is left before the end. The leader
        // is still unreaped, so its group cannot belong to anyone else.
        if tracked == Helpers::Untracked && !self.killed {
            self.killed = true;
            self.port.signal(Signal::Kill);
        }
        // Output still open after everything was killed means a survivor.
        self.incomplete |= !clean || !self.ended;
        let state = self.cause.unwrap_or(State::Exited(code));
        self.finish(state);
        true
    }

    /// Accepted input never reached the child: it was still queued when the
    /// child's input closed. The state still reports how the child ended.
    pub fn input_lost(&self) -> bool {
        self.lost
    }

    /// Whether cleanup could not prove that every owned process has ended.
    pub fn cleanup_incomplete(&self) -> bool {
        self.incomplete
    }

    pub fn completion(&self) -> Option<Completion> {
        if !self.state.terminal() || self.exit.is_none() {
            return None;
        }
        Some(Completion {
            workspace: self.owner.workspace.clone(),
            origin: self.owner.origin.clone(),
            id: self.id.clone(),
            state: self.state,
            size: self.output.text.len(),
            digest: Sha256::digest(self.output.text.as_bytes()).into(),
            input_lost: self.lost,
            helpers_stopped: self.helpers_stopped,
        })
    }

    /// One bounded turn: collect ready output, then tick.
    pub fn advance(&mut self, ms: u64, cancel: bool) -> Result<State, Error> {
        if self.closed {
            return self.tick(ms, true, cancel);
        }
        let mut buf = [0; 8192];
        let mut drained = false;
        for _ in 0..8 {
            match self.port.read(&mut buf) {
                Ok(Some(0)) => {
                    drained = true;
                    break;
                }
                // Keep draining the pipe without changing the retained prefix.
                Ok(Some(_)) if self.limited => {}
                Ok(Some(n)) => self.output(&buf[..n])?,
                Ok(None) => break,
                Err(e) if e.kind() == io::ErrorKind::FileTooLarge => {
                    // A capped spool cannot deliver another byte, even after
                    // the port has stopped. Report its limit only once.
                    self.ended = true;
                    if self.limited {
                        break;
                    }
                    self.limit();
                    return Err(Error::OutputLimit);
                }
                Err(_) => {
                    self.fail();
                    return Ok(self.state);
                }
            }
        }
        self.tick(ms, drained, cancel)
    }

    fn control(&self, owner: &Owner) -> Result<(), Error> {
        self.authorize(owner)?;
        if !matches!(self.state, State::Foreground | State::Detached) {
            return Err(Error::Closed);
        }
        Ok(())
    }

    pub fn resize(&mut self, owner: &Owner, rows: u16, cols: u16) -> Result<(), Error> {
        self.control(owner)?;
        if !self.port.tty() || !(2..=200).contains(&rows) || !(20..=500).contains(&cols) {
            return Err(Error::Invalid);
        }
        self.port.resize(rows, cols).map_err(|_| Error::Worker)
    }

    /// Deliver the keyboard interrupt without requesting a stop.
    pub fn interrupt(&mut self, owner: &Owner) -> Result<(), Error> {
        self.control(owner)?;
        if !self.port.interrupt() {
            return Err(Error::Worker);
        }
        Ok(())
    }

    pub(crate) fn port(&mut self) -> &mut P {
        &mut self.port
    }

    pub(crate) fn closed(&self) -> bool {
        self.closed
    }

    pub(crate) fn exit_code(&self) -> Option<i32> {
        self.exit
    }

    /// Input bytes the queue takes now.
    pub(crate) fn room(&self) -> usize {
        if self.accepts_input() {
            INPUT_QUEUE - self.queue.len()
        } else {
            0
        }
    }

    pub(crate) fn accepts_input(&self) -> bool {
        !self.closed && self.input == Input::Open && !self.eof && self.exit.is_none()
    }

    pub(crate) fn text(&self) -> &str {
        &self.output.text
    }

    /// End the job now, inside this call, as a drop does.
    pub(crate) fn close(&mut self) {
        if !self.closed {
            self.discard_input();
            let state = self.cause.unwrap_or(State::Terminated);
            self.teardown();
            self.finish(state);
        }
    }
}

impl<P: Port> Drop for Process<P> {
    fn drop(&mut self) {
        if !self.closed {
            self.teardown();
            self.port.release();
            self.closed = true;
        }
    }
}

#[cfg(unix)]
pub use native::LocalTransport;

/// Native ports, and the shell and server drivers.
#[cfg(unix)]
pub(crate) mod native;
