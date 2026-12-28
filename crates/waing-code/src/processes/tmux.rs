//! Detached tmux sessions and handoff windows in an existing session.
//!
//! A target is ours only while it carries the random token written when it was
//! started. Every action names the session or window by server ID or pane ID and
//! checks that token first, so a reused name, an ID reused after a server
//! restart, or a session somebody else started is never touched. Ending is a
//! single server command that checks the token and kills in the same step.
//!
//! tmux copies the pane's output into a private spool file whose size is
//! bounded. It is read in order through the same terminal filter and cursors
//! as a local process. The command runs with the tmux server's environment.
//!
//! A dropped handle ends its session, and so does the death of the engine: the
//! engine holds one end of a private FIFO, and a waiter that tmux runs ends the
//! session, after the same token check, when that end closes. `keep` hands back
//! a record instead, for a session that must outlive the engine, as a handoff
//! does; `reattach` takes it back. The record holds only the session's
//! identity: the tmux program, server and spool directory always come from the
//! host, never from a stored record. Ending a session hangs up its terminal; a
//! helper that ignores the hangup or has left the pane's session is not
//! tracked here.
mod workspace;
pub use workspace::WorkspaceTool;

use super::{Error, Helpers, Output, Port, Signal, page};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    io::Write,
    io::{self, Read, Seek, SeekFrom},
    os::unix::{
        ffi::OsStrExt,
        fs::{OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const OPTION: &str = "@waing_owner";
// Session and window options use different names so a window cannot inherit
// its parent session's ownership. tmux IDs encode the scope in their sigil,
// including in saved records from before window placement was supported.
#[derive(Clone, Copy)]
enum Placement {
    Session,
    Window,
}

impl Placement {
    fn option(self) -> &'static str {
        match self {
            Self::Session => OPTION,
            Self::Window => "@waing_window_owner",
        }
    }

    fn id_format(self) -> &'static str {
        match self {
            Self::Session => "#{session_id}",
            Self::Window => "#{window_id}",
        }
    }

    fn kill(self) -> &'static str {
        match self {
            Self::Session => "kill-session",
            Self::Window => "kill-window",
        }
    }

    fn accepts(self, id: &str) -> bool {
        numbered(
            id,
            match self {
                Self::Session => '$',
                Self::Window => '@',
            },
        )
    }
}

/// How long one tmux client command may take before it is killed.
const COMMAND_LIMIT: Duration = Duration::from_secs(10);
const REPLY_LIMIT: u64 = 1 << 20;
const ERROR_BYTES: usize = 4000;
pub const CAPTURE_LINES: u16 = 2000;
pub const CAPTURE_BYTES: usize = 50 * 1024;
/// tmux refuses a client command of about 16 KiB or more, so typed text stays
/// well below that with room for the rest of the command.
pub const INPUT_LIMIT: usize = 8192;
/// The holder runs until the command replaces it, and never reads or prints.
/// It ends by itself, so a session left by an engine that died before the
/// engine-death waiter was armed does not outlast the holder.
const HOLDER: [&str; 3] = ["/bin/sh", "-c", "exec sleep 30"];
/// How long after the pane is seen dead its last output may still arrive.
const SETTLE: Duration = Duration::from_millis(250);
/// How often a supervised session's pane is probed at most.
const PROBE: Duration = Duration::from_millis(50);
/// How long starting the engine-death waiter may take.
const ARM_LIMIT: Duration = Duration::from_secs(5);

#[cfg(target_os = "macos")]
type FileMode = u16;
#[cfg(not(target_os = "macos"))]
type FileMode = u32;
unsafe extern "C" {
    fn geteuid() -> u32;
    fn mkfifo(path: *const std::ffi::c_char, mode: FileMode) -> i32;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TmuxError {
    /// The name, size, directory, program, spool or text is not acceptable.
    Invalid,
    /// A session of that name already exists. It was not touched.
    Exists,
    /// The session no longer exists.
    Gone,
    /// The command has exited, so it takes no more input.
    Closed,
    /// The target exists but was not started by this handle. Nothing was done.
    NotOurs,
    /// tmux failed or did not answer in time. The text is its bounded error.
    Command(String),
    /// The spool or the tmux client could not be used.
    Io(io::ErrorKind),
    /// Output passed its bound. Everything before it can still be paged.
    OutputLimit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Running,
    Exited(i32),
    /// Ended by a signal, named as tmux names it.
    Signalled(String),
    Gone,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stopped {
    Ended,
    AlreadyGone,
}

/// The tmux program and server. Only a trusted host chooses them, so they are
/// never read from a stored record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tmux {
    program: PathBuf,
    /// None is the user's own server, where a handoff opens. A path is a
    /// private server, started without the user's configuration.
    socket: Option<PathBuf>,
}

#[derive(Default)]
struct CaptureTotals {
    bytes: usize,
    lines: usize,
}

struct Reply {
    totals: CaptureTotals,
    ok: bool,
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn capture_bytes(mut pipe: impl Read, kept: &mut Vec<u8>) -> CaptureTotals {
    let mut totals = CaptureTotals::default();
    let mut unterminated = false;
    // Capture asks for the end, even on a very wide pane.
    let mut buf = [0u8; 8192];
    while let Ok(n) = pipe.read(&mut buf) {
        if n == 0 {
            break;
        }
        totals.bytes += n;
        totals.lines += buf[..n].iter().filter(|&&b| b == b'\n').count();
        unterminated = buf[n - 1] != b'\n';
        kept.extend_from_slice(&buf[..n]);
        if kept.len() > 2 * CAPTURE_BYTES {
            // Keep the byte before the tail, a possible final newline and
            // room for a split UTF-8 scalar. Otherwise a trim on the last
            // read would make a partial first row look like a complete one.
            const LOOKBEHIND: usize = 2 + char::MAX.len_utf8();
            kept.drain(..kept.len() - (CAPTURE_BYTES + LOOKBEHIND));
        }
    }
    totals.lines += usize::from(unterminated);
    totals
}

fn gone(stderr: &str) -> bool {
    [
        "can't find",
        "no server running",
        "error connecting",
        "no such session",
    ]
    .iter()
    .any(|text| stderr.contains(text))
}

/// Visible, single-line and bounded, for an error message.
fn bounded(text: &str) -> String {
    bounded_to(text, ERROR_BYTES)
}

fn bounded_to(text: &str, limit: usize) -> String {
    let mut out = String::new();
    for c in text.trim().chars() {
        let piece = if c.is_control() {
            format!("\\u{{{:04x}}}", c as u32)
        } else {
            c.to_string()
        };
        if out.len() + piece.len() > limit {
            break;
        }
        out.push_str(&piece);
    }
    out
}

fn random_hex() -> Result<String, TmuxError> {
    let mut bytes = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| TmuxError::Io(e.kind()))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn valid_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    (1..=64).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

fn valid_size(rows: u16, cols: u16) -> bool {
    (2..=200).contains(&rows) && (20..=500).contains(&cols)
}

/// Spool paths are quoted for the shell tmux uses and expanded as a tmux
/// format, so only plain path characters are accepted.
fn plain_path(path: &Path) -> Option<&str> {
    let text = path.to_str()?;
    (path.is_absolute()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b'+')))
    .then_some(text)
}

/// tmux expands formats in a working directory, so each `#` is doubled.
fn literal_dir(dir: &Path) -> OsString {
    let mut out = Vec::new();
    for &b in dir.as_os_str().as_bytes() {
        out.push(b);
        if b == b'#' {
            out.push(b'#');
        }
    }
    OsStr::from_bytes(&out).into()
}

/// The token is in the spool's name, so only its owner may list or change it.
fn private(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { geteuid() };
    fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && m.uid() == me && m.mode() & 0o077 == 0)
}

fn numbered(text: &str, sigil: char) -> bool {
    text.strip_prefix(sigil)
        .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

impl Tmux {
    /// The program path is quoted for the shell that tmux runs the
    /// engine-death waiter in, so only plain path characters are accepted.
    pub fn new(program: &Path, socket: Option<&Path>) -> Result<Self, TmuxError> {
        if plain_path(program).is_none() || socket.is_some_and(|s| plain_path(s).is_none()) {
            return Err(TmuxError::Invalid);
        }
        Ok(Self {
            program: program.into(),
            socket: socket.map(Into::into),
        })
    }

    /// The first executable `tmux` in a PATH-style list.
    pub fn find(path: &OsStr) -> Option<PathBuf> {
        std::env::split_paths(path)
            .map(|dir| dir.join("tmux"))
            .find(|candidate| {
                candidate.is_absolute()
                    && fs::metadata(candidate)
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
    }

    /// Run one client command with a time limit and bounded replies.
    fn run<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Reply, TmuxError> {
        self.run_client(args, false)
    }

    fn run_client<S: AsRef<OsStr>>(&self, args: &[S], workspace: bool) -> Result<Reply, TmuxError> {
        let mut command = Command::new(&self.program);
        if workspace {
            // A new server inherits only tool paths and terminal settings.
            // Keep credentials out of the client and newly created panes.
            command.env_clear();
            for name in [
                "PATH",
                "HOME",
                "TMPDIR",
                "TMUX",
                "TMUX_TMPDIR",
                "SHELL",
                "TERM",
                "LANG",
                "LC_ALL",
                "USER",
            ] {
                if let Some(value) = std::env::var_os(name) {
                    command.env(name, value);
                }
            }
        }
        if let Some(socket) = &self.socket {
            command.arg("-f").arg("/dev/null").arg("-S").arg(socket);
        }
        // tmux reads an argument ending in `;` as the end of a command, and
        // `\;` there as a literal `;`. Every argument is data.
        command
            .args(args.iter().map(|arg| {
                let bytes = arg.as_ref().as_bytes();
                match bytes.split_last() {
                    Some((b';', head)) => OsStr::from_bytes(&[head, b"\\;"].concat()).to_owned(),
                    _ => arg.as_ref().to_owned(),
                }
            }))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().map_err(|e| TmuxError::Io(e.kind()))?;
        let keep_tail = workspace
            && args
                .first()
                .is_some_and(|arg| arg.as_ref() == "capture-pane");
        let collect = |pipe: Option<Box<dyn Read + Send>>| {
            std::thread::spawn(move || {
                let mut kept = Vec::new();
                let mut totals = CaptureTotals::default();
                if let Some(mut pipe) = pipe {
                    if keep_tail {
                        totals = capture_bytes(&mut pipe, &mut kept);
                    } else {
                        let _ = (&mut pipe).take(REPLY_LIMIT).read_to_end(&mut kept);
                        let _ = io::copy(&mut pipe, &mut io::sink());
                    }
                }
                (String::from_utf8_lossy(&kept).into_owned(), totals)
            })
        };
        let stdout = collect(child.stdout.take().map(|p| Box::new(p) as _));
        let stderr = collect(child.stderr.take().map(|p| Box::new(p) as _));
        let start = Instant::now();
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) if start.elapsed() < COMMAND_LIMIT => {
                    std::thread::sleep(Duration::from_millis(2))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    break None;
                }
            }
        };
        let ((stdout, totals), (stderr, _)) = (
            stdout.join().unwrap_or_default(),
            stderr.join().unwrap_or_default(),
        );
        let Some(status) = status else {
            return Err(TmuxError::Command("tmux did not answer in time".into()));
        };
        Ok(Reply {
            totals,
            ok: status.success(),
            code: status.code(),
            stdout,
            stderr,
        })
    }

    fn checked<S: AsRef<OsStr>>(&self, args: &[S]) -> Result<Reply, TmuxError> {
        let reply = self.run(args)?;
        if reply.ok {
            Ok(reply)
        } else if gone(&reply.stderr) {
            Err(TmuxError::Gone)
        } else {
            Err(TmuxError::Command(bounded(&reply.stderr)))
        }
    }

    /// Names of the sessions on this server that some engine started. Other
    /// sessions are never listed, and a missing server has none.
    pub fn sessions(&self) -> Result<Vec<String>, TmuxError> {
        let format = format!("#{{session_name}}\t#{{{OPTION}}}");
        // Without -u a C-locale client can replace field separators with '_'.
        let reply = self.run(&["-u", "list-sessions", "-F", &format])?;
        if !reply.ok {
            return if gone(&reply.stderr) {
                Ok(Vec::new())
            } else {
                Err(TmuxError::Command(bounded(&reply.stderr)))
            };
        }
        Ok(reply
            .stdout
            .lines()
            .filter_map(|line| line.split_once('\t'))
            .filter(|(_, owner)| !owner.is_empty())
            .map(|(name, _)| name.to_owned())
            .collect())
    }

    /// Open a detached window in the current tmux session. The session
    /// supplies its dimensions and stays under the user's control. As with
    /// `start`, use an absolute program and a private spool directory.
    pub fn start_window(&self, spec: &Start<'_>) -> Result<TmuxSession, TmuxError> {
        self.start_at(spec, Placement::Window)
    }

    /// Start `argv` in a new detached session named `name`. `argv[0]` must be
    /// an absolute program. The spool directory must be private to the caller.
    pub fn start(&self, spec: &Start<'_>) -> Result<TmuxSession, TmuxError> {
        self.start_at(spec, Placement::Session)
    }

    fn start_at(&self, spec: &Start<'_>, placement: Placement) -> Result<TmuxSession, TmuxError> {
        let spool_dir = plain_path(spec.spool).ok_or(TmuxError::Invalid)?;
        if !private(spec.spool) {
            return Err(TmuxError::Invalid);
        }
        if !valid_name(spec.name)
            || !valid_size(spec.rows, spec.cols)
            || spec.cap == 0
            || !spec.dir.is_absolute()
            || !spec.dir.is_dir()
            || spec
                .argv
                .first()
                .is_none_or(|p| !Path::new(p).is_absolute())
        {
            return Err(TmuxError::Invalid);
        }
        let token = random_hex()?;
        let spool = PathBuf::from(format!("{spool_dir}/tmux-{token}.out"));
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&spool)
            .map_err(|e| TmuxError::Io(e.kind()))?;
        let mut removal = Removal(Some(spool.clone()));
        let (cols, rows) = (spec.cols.to_string(), spec.rows.to_string());
        let command: &[&str] = match placement {
            Placement::Session => &[
                "new-session",
                "-d",
                "-s",
                spec.name,
                "-x",
                &cols,
                "-y",
                &rows,
                "-c",
            ],
            Placement::Window => &["new-window", "-d", "-n", spec.name, "-c"],
        };
        let mut args: Vec<OsString> = command.iter().map(OsString::from).collect();
        args.push(literal_dir(spec.dir));
        let format = format!("{} #{{pane_id}}", placement.id_format());
        args.extend(["-P", "-F", &format, "--"].map(OsString::from));
        args.extend(HOLDER.map(OsString::from));
        let reply = self.run(&args)?;
        if !reply.ok {
            return Err(if reply.stderr.contains("duplicate session") {
                TmuxError::Exists
            } else {
                TmuxError::Command(bounded(&reply.stderr))
            });
        }
        // Until the token is set nothing proves the session is ours, so a
        // failure here never ends it: the holder ends it by itself.
        let ids: Vec<_> = reply.stdout.split_whitespace().collect();
        let [id, pane] = ids[..] else {
            return Err(TmuxError::Command(bounded(&reply.stdout)));
        };
        if !placement.accepts(id) || !numbered(pane, '%') {
            return Err(TmuxError::Command(bounded(&reply.stdout)));
        }
        let set = match placement {
            Placement::Session => "set-option",
            Placement::Window => "set-window-option",
        };
        self.checked(&[set, "-t", id, placement.option(), &token])?;
        let limit = (spec.cap as u64).saturating_mul(4).max(4096);
        let mut session = TmuxSession {
            record: Record {
                name: spec.name.into(),
                id: id.into(),
                pane: pane.into(),
                token,
                limit,
            },
            tmux: self.clone(),
            spool,
            output: Output::new(spec.cap),
            file,
            read_to: 0,
            limited: false,
            ended: false,
            kept: false,
            dead: None,
            settled: false,
            live: None,
            code: None,
            probed: None,
        };
        removal.0.take();
        // From here a failure drops the session, which ends it and its spool.
        session.arm()?;
        session.setup(spec)?;
        Ok(session)
    }
}

/// Removes a spool file that never got an owner.
struct Removal(Option<PathBuf>);
impl Drop for Removal {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

pub struct Start<'a> {
    pub name: &'a str,
    pub dir: &'a Path,
    pub argv: &'a [&'a str],
    pub rows: u16,
    pub cols: u16,
    /// A private directory for the output spool.
    pub spool: &'a Path,
    /// Bound on the filtered output kept in memory, in bytes.
    pub cap: usize,
}

/// The identity of a kept session: enough to find it again and prove it is
/// ours. It names no program and no path; the host supplies those again.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    name: String,
    id: String,
    pane: String,
    token: String,
    limit: u64,
}

impl Record {
    fn placement(&self) -> Placement {
        if self.id.starts_with('@') {
            Placement::Window
        } else {
            Placement::Session
        }
    }

    /// The address returned by the tmux handoff launcher for peek and send.
    pub fn pane_id(&self) -> &str {
        &self.pane
    }
    pub fn name(&self) -> &str {
        &self.name
    }
}

pub struct TmuxSession {
    record: Record,
    tmux: Tmux,
    /// Always `<spool directory>/tmux-<token>.out`.
    spool: PathBuf,
    output: Output,
    file: File,
    read_to: u64,
    limited: bool,
    ended: bool,
    kept: bool,
    /// When the pane was first seen dead.
    dead: Option<Instant>,
    /// The end of the output has been settled.
    settled: bool,
    /// The current arming of the engine-death waiter.
    live: Option<Arm>,
    /// The command's exit, once seen; it never changes after that.
    code: Option<i32>,
    /// When the supervisor last probed the pane.
    probed: Option<Instant>,
}

/// One arming of the engine-death waiter. Each has its own FIFO and marker,
/// so a waiter from an earlier arming can never open a later one's FIFO.
struct Arm {
    /// This engine's end of the FIFO.
    file: File,
    fifo: PathBuf,
    up: PathBuf,
}

impl TmuxSession {
    fn setup(&mut self, spec: &Start<'_>) -> Result<(), TmuxError> {
        let (r, tmux) = (&self.record, &self.tmux);
        tmux.checked(&["set-option", "-w", "-t", &r.pane, "remain-on-exit", "on"])?;
        // cat copies without buffering, and the file size limit stops it. A
        // block is 512 bytes, or 1024 in some shells, so the spool on disk
        // stays below twice the limit; reading stops at the limit itself.
        let blocks = r.limit.div_ceil(512);
        let copy = format!(
            "ulimit -f {blocks} && exec cat >> '{}'",
            self.spool.display()
        );
        tmux.checked(&["pipe-pane", "-O", "-t", &r.pane, &copy])?;
        let mut args: Vec<OsString> = ["respawn-pane", "-k", "-t", &r.pane, "-c"]
            .map(OsString::from)
            .into();
        args.push(literal_dir(spec.dir));
        args.push("--".into());
        let guard = self.exit_guard(&mut args)?;
        if guard.is_none() && spec.argv.len() == 1 {
            // A single word would be run by the shell; two or more are executed.
            args.push("/usr/bin/env".into());
        }
        args.extend(spec.argv.iter().map(OsString::from));
        tmux.checked(&args)?;
        if let Some(guard) = guard {
            tmux.checked(&["run-shell", "-b", "-t", &r.pane, &guard])?;
        }
        Ok(())
    }

    /// On Linux with tmux 3.3a or 3.4, PTY EOF before SIGCHLD can leave a dead
    /// pane with no status or signal, even in later list-panes replies.
    /// Have the server hold a slave descriptor until it reaps the leader.
    /// The holder is a tmux job outside the pane's process group, so even a
    /// group KILL leaves it alive for the exit and tmux reaps it afterwards.
    fn exit_guard(&self, args: &mut Vec<OsString>) -> Result<Option<String>, TmuxError> {
        if !cfg!(target_os = "linux") {
            return Ok(None);
        }
        let reply = self.tmux.checked(&[
            "display-message",
            "-p",
            "-t",
            &self.record.pane,
            "#{version} #{socket_path}",
        ])?;
        let Some((version, socket)) = reply.stdout.trim_end_matches('\n').split_once(' ') else {
            return Ok(None);
        };
        if !matches!(version, "3.3a" | "3.4") {
            return Ok(None);
        }
        let socket = plain_path(Path::new(socket)).ok_or(TmuxError::Invalid)?;
        let program = plain_path(&self.tmux.program).ok_or(TmuxError::Invalid)?;
        let channel = random_hex()?;
        // wait-for remembers a signal sent before the waiter starts. Bound
        // startup if the holder fails. The user's argv stays literal, and
        // exec preserves the pane PID and the distinction between 143 and TERM.
        let wait = format!("'{program}' -S '{socket}' wait-for");
        let launch = format!(r#"/usr/bin/timeout 5 {wait} {channel} && exec "$@""#);
        args.extend(["/bin/sh", "-c", &launch, "waing-tmux"].map(OsString::from));
        Ok(Some(format!(
            "exec 3> '#{{pane_tty}}' && {wait} -S {channel} && exec /usr/bin/tail --pid=#{{pane_pid}} -s 0.1 -f /dev/null"
        )))
    }

    /// Take back a kept session after proving that it is still ours. `tmux`
    /// and `spool` are the host's own, as given to `start`. A session that has
    /// gone is returned too, so its output can still be read.
    pub fn reattach(
        tmux: &Tmux,
        spool: &Path,
        record: Record,
        cap: usize,
    ) -> Result<Self, TmuxError> {
        // Every field reaches tmux or a shell, so all are checked as at start.
        let spool_dir = plain_path(spool).ok_or(TmuxError::Invalid)?;
        if cap == 0
            || !private(spool)
            || !valid_name(&record.name)
            || !record.placement().accepts(&record.id)
            || !numbered(&record.pane, '%')
            || record.token.len() != 32
            || !record
                .token
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || record.limit == 0
        {
            return Err(TmuxError::Invalid);
        }
        let spool = PathBuf::from(format!("{spool_dir}/tmux-{}.out", record.token));
        let file = File::open(&spool).map_err(|e| TmuxError::Io(e.kind()))?;
        let mut session = Self {
            record,
            tmux: tmux.clone(),
            spool,
            output: Output::new(cap),
            file,
            read_to: 0,
            limited: false,
            ended: false,
            kept: true,
            dead: None,
            settled: false,
            live: None,
            code: None,
            probed: None,
        };
        match session.probe() {
            Ok(_) => {
                if let Err(error) = session.arm() {
                    // A waiter that starts late must still leave it running.
                    session.disarm(true);
                    return Err(error);
                }
            }
            Err(TmuxError::Gone) => session.ended_now(),
            Err(error) => return Err(error),
        }
        session.kept = false;
        Ok(session)
    }

    pub fn name(&self) -> &str {
        &self.record.name
    }

    /// The command and its output have ended, so the output can be settled.
    fn ended_now(&mut self) {
        self.ended = true;
        self.dead.get_or_insert_with(Instant::now);
    }

    /// Start the waiter that ends this session when the engine's end of the
    /// FIFO closes, for any reason. It reads one byte: `k` means the session
    /// was kept, and anything else, including the end of the FIFO, ends it.
    /// Returns only once the waiter holds the FIFO, so no moment exists in
    /// which the engine could die unnoticed.
    fn arm(&mut self) -> Result<(), TmuxError> {
        let io = |e: io::Error| TmuxError::Io(e.kind());
        self.disarm(true);
        let nonce = random_hex()?;
        let base = self.spool.display();
        let fifo = PathBuf::from(format!("{base}.{nonce}.live"));
        let up = PathBuf::from(format!("{base}.{nonce}.up"));
        let name =
            std::ffi::CString::new(fifo.as_os_str().as_bytes()).map_err(|_| TmuxError::Invalid)?;
        // SAFETY: the path is a valid C string for the duration of the call.
        if unsafe { mkfifo(name.as_ptr(), 0o600) } != 0 {
            return Err(io(io::Error::last_os_error()));
        }
        // Reading and writing, so opening never waits for the other side.
        let file = match OpenOptions::new().read(true).write(true).open(&fifo) {
            Ok(file) => file,
            Err(error) => {
                let _ = fs::remove_file(&fifo);
                return Err(io(error));
            }
        };
        self.live = Some(Arm {
            file,
            fifo: fifo.clone(),
            up: up.clone(),
        });
        let (r, tmux) = (&self.record, &self.tmux);
        let program = plain_path(&tmux.program).ok_or(TmuxError::Invalid)?;
        let reply = tmux.checked(&["display-message", "-p", "-t", &r.pane, "#{socket_path}"])?;
        let socket = PathBuf::from(reply.stdout.trim_end_matches('\n'));
        let socket = plain_path(&socket).ok_or(TmuxError::Invalid)?.to_owned();
        // tmux expands formats in the command once, so the check is escaped.
        // A waiter that finds its FIFO already removed has nothing to guard.
        let waiter = format!(
            "exec 3< '{fifo}' || exit 0; : > '{up}'; v=$(head -c 1 <&3); [ \"$v\" = k ] || \
             exec '{program}' -S '{socket}' if-shell -F -t '{id}' \
             '##{{==:##{{{option}}},{token}}}' '{kill} -t {id}'",
            fifo = fifo.display(),
            up = up.display(),
            id = r.id,
            option = r.placement().option(),
            kill = r.placement().kill(),
            token = r.token,
        );
        tmux.checked(&["run-shell", "-b", "-t", &r.pane, &waiter])?;
        let start = Instant::now();
        while !up.exists() {
            if start.elapsed() >= ARM_LIMIT {
                return Err(TmuxError::Command(
                    "the engine-death waiter did not start".into(),
                ));
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let _ = fs::remove_file(&up);
        Ok(())
    }

    /// Tell the waiter to leave the session running, then let it go. The
    /// FIFO is removed first, so a waiter that has not opened it yet never
    /// can; one that has reads the answer before this end closes.
    fn disarm(&mut self, keep: bool) {
        if let Some(mut arm) = self.live.take() {
            let _ = fs::remove_file(&arm.fifo);
            let _ = fs::remove_file(&arm.up);
            if keep {
                let _ = arm.file.write_all(b"k");
            }
        }
    }

    /// The pane's state, after checking that it is still ours.
    fn probe(&self) -> Result<Status, TmuxError> {
        let r = &self.record;
        let format = format!(
            "{}\t#{{pane_dead}}\t#{{pane_dead_status}}\t#{{pane_dead_signal}}\t#{{{}}}",
            r.placement().id_format(),
            r.placement().option(),
        );
        let reply = self
            .tmux
            .checked(&["-u", "display-message", "-p", "-t", &r.pane, &format])?;
        let fields: Vec<_> = reply.stdout.trim_end_matches('\n').split('\t').collect();
        let [id, dead, code, signal, token] = fields[..] else {
            return Err(TmuxError::Command(bounded(&reply.stdout)));
        };
        // While other sessions remain, tmux answers for a pane that no longer
        // exists with empty fields instead of an error.
        if id.is_empty() {
            return Err(TmuxError::Gone);
        }
        if id != r.id || token != r.token {
            return Err(TmuxError::NotOurs);
        }
        Ok(match (dead, code.parse(), signal) {
            ("1", Ok(code), _) => Status::Exited(code),
            ("1", _, signal) if !signal.is_empty() => Status::Signalled(bounded(signal)),
            ("1", _, _) => Status::Exited(-1),
            _ => Status::Running,
        })
    }

    pub fn status(&mut self) -> Result<Status, TmuxError> {
        let status = if self.ended {
            Status::Gone
        } else {
            match self.probe() {
                Err(TmuxError::Gone) => {
                    self.ended_now();
                    Status::Gone
                }
                other => other?,
            }
        };
        // Whatever asked, the supervisor's next look at the exit sees this.
        match status {
            Status::Running => {}
            Status::Exited(code) => {
                self.code.get_or_insert(code);
            }
            // As for a local process ended by a signal; a session ended by
            // us or from outside has no exit status of its own.
            Status::Signalled(_) | Status::Gone => {
                self.code.get_or_insert(-1);
            }
        }
        if status != Status::Running {
            self.dead.get_or_insert_with(Instant::now);
        }
        Ok(status)
    }

    /// Type `text` exactly as given, then Enter if asked. tmux never treats the
    /// text as key names, and no shell sees it.
    pub fn send(&mut self, text: &str, enter: bool) -> Result<(), TmuxError> {
        if text.len() > INPUT_LIMIT || text.contains('\0') {
            return Err(TmuxError::Invalid);
        }
        match self.status()? {
            Status::Running => {}
            Status::Gone => return Err(TmuxError::Gone),
            _ => return Err(TmuxError::Closed),
        }
        let (r, tmux) = (&self.record, &self.tmux);
        if !text.is_empty() {
            tmux.checked(&["send-keys", "-t", &r.pane, "-l", "--", text])?;
        }
        if enter {
            tmux.checked(&["send-keys", "-t", &r.pane, "Enter"])?;
        }
        Ok(())
    }

    pub fn resize(&mut self, rows: u16, cols: u16) -> Result<(), TmuxError> {
        if !valid_size(rows, cols) {
            return Err(TmuxError::Invalid);
        }
        if self.status()? != Status::Running {
            return Err(TmuxError::Closed);
        }
        let pane = &self.record.pane;
        let (cols, rows) = (cols.to_string(), rows.to_string());
        self.tmux
            .checked(&["resize-window", "-t", pane, "-x", &cols, "-y", &rows])?;
        Ok(())
    }

    /// Move new output from the spool into the ordered buffer. Returns the
    /// number of spool bytes taken.
    /// Once the command has ended and its output has stopped, the end is
    /// settled as for a local process: a trailing carriage return becomes a
    /// line end and an incomplete character a replacement character.
    pub fn read(&mut self) -> Result<usize, TmuxError> {
        if self.limited {
            return Err(TmuxError::OutputLimit);
        }
        if self.settled {
            return Ok(0);
        }
        let io = |e: io::Error| TmuxError::Io(e.kind());
        self.file.seek(SeekFrom::Start(self.read_to)).map_err(io)?;
        let mut taken = 0;
        let mut buf = [0u8; 8192];
        loop {
            let n = self.file.read(&mut buf).map_err(io)?;
            if n == 0 {
                break;
            }
            self.read_to += n as u64;
            taken += n;
            if self.output.append(&buf[..n]).is_err() {
                self.limited = true;
                return Err(TmuxError::OutputLimit);
            }
        }
        if self.read_to >= self.record.limit {
            self.limited = true;
            return Err(TmuxError::OutputLimit);
        }
        if taken == 0 && self.dead.is_some_and(|at| at.elapsed() >= SETTLE) {
            self.settled = true;
            if self.output.finish().is_err() {
                self.limited = true;
                return Err(TmuxError::OutputLimit);
            }
        }
        Ok(taken)
    }

    /// Ordered output by byte cursor, as for a local process.
    pub fn page(&self, cursor: usize, max: usize) -> Result<&str, Error> {
        page(&self.output.text, cursor, max)
    }

    /// The last `lines` lines of the screen and its history, filtered.
    pub fn capture(&mut self, lines: u16) -> Result<String, TmuxError> {
        if !(1..=CAPTURE_LINES).contains(&lines) {
            return Err(TmuxError::Invalid);
        }
        if self.status()? == Status::Gone {
            return Err(TmuxError::Gone);
        }
        let start = format!("-{lines}");
        let pane = &self.record.pane;
        let reply = self
            .tmux
            .checked(&["capture-pane", "-p", "-J", "-t", pane, "-S", &start])?;
        let mut screen = Output::new(REPLY_LIMIT as usize);
        screen
            .append(reply.stdout.as_bytes())
            .and_then(|_| screen.finish())
            .map_err(|_| TmuxError::OutputLimit)?;
        let mut text = std::mem::take(&mut screen.text);
        // As the Python tool does, keep only the last `lines` lines.
        let body = text.strip_suffix('\n').unwrap_or(&text);
        let ends: Vec<_> = body.match_indices('\n').collect();
        if ends.len() >= lines as usize {
            text = text[ends[ends.len() - lines as usize].0 + 1..].to_owned();
        }
        let mut from = text.len().saturating_sub(CAPTURE_BYTES);
        while !text.is_char_boundary(from) {
            from += 1;
        }
        Ok(text[from..].to_owned())
    }

    /// End the session if it is still ours, in one server step. The output
    /// read so far stays available until the handle is dropped.
    pub fn stop(&mut self) -> Result<Stopped, TmuxError> {
        let result = self.end();
        if self.ended {
            // Nothing is left for the waiter to end.
            self.disarm(true);
        }
        result
    }

    fn end(&mut self) -> Result<Stopped, TmuxError> {
        if self.ended {
            return Ok(Stopped::AlreadyGone);
        }
        let r = &self.record;
        let placement = r.placement();
        let same = format!("#{{==:#{{{}}},{}}}", placement.option(), r.token);
        let kill = format!("{} -t '{}'", placement.kill(), r.id);
        // While other sessions remain, tmux answers for a session that no
        // longer exists with empty fields instead of an error.
        let other = format!(
            "display-message -p -t '{}' 'not-ours {}'",
            r.id,
            placement.id_format()
        );
        let reply = self
            .tmux
            .run(&["if-shell", "-F", "-t", &r.id, &same, &kill, &other])?;
        if !reply.ok {
            return if gone(&reply.stderr) {
                self.ended_now();
                Ok(Stopped::AlreadyGone)
            } else {
                Err(TmuxError::Command(bounded(&reply.stderr)))
            };
        }
        if let Some(holder) = reply.stdout.trim().strip_prefix("not-ours") {
            self.ended_now();
            return if holder.trim().is_empty() {
                Ok(Stopped::AlreadyGone)
            } else {
                // Whatever has this ID now is not ours, so ours has gone.
                Err(TmuxError::NotOurs)
            };
        }
        self.ended_now();
        Ok(Stopped::Ended)
    }

    /// Leave the session running past this handle and return what is needed,
    /// with the host's `Tmux` and spool directory, to take it back. The spool
    /// is kept too.
    pub fn keep(mut self) -> Record {
        self.kept = true;
        self.disarm(true);
        self.record.clone()
    }
}

impl Drop for TmuxSession {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let _ = self.stop();
        self.disarm(false);
        let _ = fs::remove_file(&self.spool);
    }
}

fn io_error(error: TmuxError) -> io::Error {
    match error {
        TmuxError::Gone | TmuxError::Closed => io::ErrorKind::BrokenPipe.into(),
        TmuxError::Invalid => io::ErrorKind::InvalidData.into(),
        TmuxError::Io(kind) => kind.into(),
        other => io::Error::other(format!("{other:?}")),
    }
}

/// A session is one more transport of the supervisor. Its leader is the
/// pane's command; ending it is the token-checked session or window kill, for either
/// signal, which hangs up the pane's terminal. Helpers are not tracked.
impl Port for TmuxSession {
    fn exit(&mut self) -> io::Result<Option<i32>> {
        if let Some(code) = self.code {
            return Ok(Some(code));
        }
        // One tmux client per probe, so the pane is asked at most every
        // `PROBE`; a turn that comes sooner sees it still running.
        if self.probed.is_some_and(|at| at.elapsed() < PROBE) && !self.ended {
            return Ok(None);
        }
        self.probed = Some(Instant::now());
        // `status` records the exit it sees, here and for every other caller.
        self.status().map_err(io_error)?;
        Ok(self.code)
    }

    /// Raw spool bytes; the supervisor filters them. The end comes once the
    /// command has ended and the spool has stayed quiet for `SETTLE`.
    fn read(&mut self, buf: &mut [u8]) -> io::Result<Option<usize>> {
        if self.settled {
            return Ok(Some(0));
        }
        if self.read_to >= self.record.limit {
            // The supervisor reports this as the output limit.
            return Err(io::ErrorKind::FileTooLarge.into());
        }
        let room = (self.record.limit - self.read_to).min(buf.len() as u64) as usize;
        self.file.seek(SeekFrom::Start(self.read_to))?;
        let n = self.file.read(&mut buf[..room])?;
        if n > 0 {
            self.read_to += n as u64;
            return Ok(Some(n));
        }
        if self.dead.is_some_and(|at| at.elapsed() >= SETTLE) {
            self.settled = true;
            return Ok(Some(0));
        }
        Ok(None)
    }

    fn valid_input(&self, queued: &[u8]) -> bool {
        // A trailing partial character can be completed on the next write.
        !queued.contains(&0)
            && match std::str::from_utf8(queued) {
                Ok(_) => true,
                Err(e) => e.error_len().is_none(),
            }
    }

    /// Types the longest whole-character prefix, at most `INPUT_LIMIT`
    /// bytes, as literal text. Bytes that are not text, and NUL, which no
    /// tmux argument can carry, cannot be typed.
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let take = &data[..data.len().min(INPUT_LIMIT)];
        let valid = match std::str::from_utf8(take) {
            Ok(_) => take.len(),
            // A character not yet complete, cut by the limit or by the
            // caller, waits for the rest.
            Err(e) if e.error_len().is_none() => e.valid_up_to(),
            Err(_) => return Err(io::ErrorKind::InvalidData.into()),
        };
        if valid == 0 {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        let text = std::str::from_utf8(&take[..valid]).map_err(|_| io::ErrorKind::InvalidData)?;
        if text.contains('\0') {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.send(text, false).map_err(io_error)?;
        Ok(text.len())
    }

    fn close_input(&mut self) {}

    fn signal(&mut self, _: Signal) -> bool {
        self.stop().is_ok()
    }

    fn interrupt(&mut self) -> bool {
        if !matches!(self.status(), Ok(Status::Running)) {
            return false;
        }
        let pane = &self.record.pane;
        self.tmux.checked(&["send-keys", "-t", pane, "C-c"]).is_ok()
    }

    fn scan(&mut self) -> Helpers {
        Helpers::Untracked
    }

    fn wait(&mut self, ms: u64) -> io::Result<Option<i32>> {
        let end = Instant::now() + Duration::from_millis(ms);
        loop {
            if let Some(code) = self.exit()? {
                return Ok(Some(code));
            }
            if Instant::now() >= end {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// The job is over, so its session ends; the spool goes with the handle.
    fn release(&mut self) {
        let _ = self.stop();
    }

    fn resize(&mut self, rows: u16, cols: u16) -> io::Result<()> {
        TmuxSession::resize(self, rows, cols).map_err(io_error)
    }

    fn tty(&self) -> bool {
        true
    }
}
