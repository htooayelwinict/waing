//! Single-owner interactive session. Feed decoded terminal events to Session::step
//! or lines to Session::run. Populate catalogs from the current authorized owner.
//! The UI reads SDK snapshots and returns requests. It never executes them.
//! Render panel bodies before accepting input, and validate every returned
//! action against the originating session before applying it.
use crate::{
    contracts,
    processes::State,
    terminal::{self, Event},
};

mod path_completion;
#[cfg(test)]
mod path_completion_tests;

#[derive(Debug, PartialEq)]
pub enum Action {
    Package {
        command: String,
        source: Option<String>,
        local: bool,
    },
    Model(String),
    Auth(Auth, String),
    Resume(String),
    Process(String, Control),
    Cancel(String),
    Interrupt(String),
    None,
    Exit,
    Notice(String),
    Local(String),
    Prompt(String),
    Steer(String, String),
    Queue(String, String),
    /// Shorten the history: `/compact` or `/compress`, with Python's options.
    Compact {
        focus: Option<String>,
        deep: bool,
    },
    /// A direct, session-scoped generation parameter request. The launcher
    /// owns persistence and provider routing; this parser never treats values
    /// as commands or settings-file input.
    Params {
        name: Option<String>,
        value: Option<String>,
        reset: bool,
    },
    /// Select a named terminal theme, or open its picker when absent.
    Theme(Option<String>),
    Bot(String),
}

/// An owner-supplied Bots setting or List panel. A missing request means
/// that the label explains why the owner cannot perform the action.
#[derive(Clone, Debug, PartialEq)]
pub struct Setting {
    pub label: String,
    pub request: Option<String>,
    /// Asked first, with Confirm and Cancel.
    pub confirm: Option<String>,
}

/// A field owns its whole editing state until it is sent or discarded.
/// In particular there is no shared undo stack or kill ring with the chat.
struct BotField {
    prompt: String,
    request: serde_json::Value,
    editor: Editor,
}

impl BotField {
    fn submit(mut self, text: String) -> Action {
        self.request["text"] = text.into();
        Action::Bot(self.request.to_string())
    }
}

#[derive(Default)]
pub struct Session {
    closed: bool,
    motion_off: bool,
    idle_interrupt: Option<std::time::Instant>,
    finished: Option<std::time::Instant>,
    pub templates: Vec<String>,
    pending: std::collections::VecDeque<(contracts::OperationId, contracts::DecisionId)>,
    detached: bool,
    after: contracts::Cursor,
    uncertain: std::collections::HashSet<String>,
    notified: std::collections::HashSet<String>,
    pub transcript: Vec<String>,
    handle: Option<contracts::Handle>,
    pub bots: Vec<String>,
    pub bot_settings: Vec<Setting>,
    /// Read a selected Bots page from this session's owner. No mutation requests.
    pub bot_page: Option<fn(&serde_json::Value) -> Option<serde_json::Value>>,
    bot_field: Option<BotField>,
    /// Commands the session's owner performs. Help lists only these.
    pub supported: Vec<String>,
    pub models: Vec<String>,
    /// Stable catalog order and display names. Only entries also present in
    /// the current selectable list may be returned to the session owner.
    pub model_names: Vec<(String,String)>,
    pub providers: Vec<String>,
    pub sessions: Vec<String>,
    /// True when the owner can open another saved chat in this process.
    pub switchable: bool,
    pub jobs: Vec<Job>,
    aborting: bool,
    editor: Editor,
    path_completion_directory: std::path::PathBuf,
    pub focused_job: Option<String>,
    pub id: String,
    pub model: String,
    pub compacting: bool,
    pub active: Option<String>,
    pub extensions: Vec<String>,
    pub skills: Vec<String>,
    /// A private view of the SDK session for tool approvals. Following its
    /// events never changes this chat's own state.
    reviewer: Option<Box<Session>>,
}

impl Session {
    pub fn new(id: &str) -> Self {
        Self {
            id: id.into(),
            // What this module does itself. The owner adds what it performs.
            supported: ["help", "session", "motion", "exit", "quit"]
                .map(String::from)
                .into(),
            ..Default::default()
        }
    }

    /// Resolve relative path completions from the active chat's directory.
    pub fn set_path_completion_directory(&mut self, directory: &std::path::Path) {
        self.path_completion_directory = directory.to_path_buf();
    }

    /// Python's help, limited to the commands that work in this session.
    pub fn help(&self) -> String {
        let mut text = String::from("TUI commands");
        for (key, line) in HELP {
            if self.supported.iter().any(|s| s == key) {
                text.push('\n');
                text.push_str(line);
            }
        }
        text
    }

    pub fn submit(&mut self, text: &str) -> Action {
        let p = text.trim();
        if self.closed || self.detached {
            return Action::None;
        }
        if let Some(field) = self.bot_field.take() {
            return field.submit(text.into());
        }
        self.transcript.push(p.into());
        match p {
            "" => return Action::None,
            "/exit" | "/quit" | "exit" | "quit" => return self.exit(),
            _ => {}
        }
        self.editor.remember(p);

        let (word, arg) = p.split_once(' ').unwrap_or((p, ""));
        let name = word.strip_prefix('/').unwrap_or("");
        let registered = |list: &[String]| !name.is_empty() && list.iter().any(|x| x == name);
        let skill = registered(&self.skills);
        let extra = !arg.is_empty()
            && matches!(
                name,
                "processes"
                    | "session"
                    | "resume"
                    | "new"
                    | "clone"
                    | "tree"
                    | "fork"
                    | "copy"
                    | "share"
                    | "reload"
                    | "trust"
                    | "login"
                    | "logout"
                    | "bots"
                    | "exit"
                    | "quit"
            );
        if extra || (name == "lsp" && arg != "status") {
            return Action::Notice(format!(
                "Unknown command: /{name}. Type /help for available commands."
            ));
        }
        match name {
            "help" => return Action::Notice(self.help()),
            "compact" | "compress" => {
                if self.active.is_some() || self.compacting {
                    return Action::Notice(
                        "Compression failed: Compaction deferred until the active run completes"
                            .into(),
                    );
                }
                // Python: `/compact deep [focus]` or `/compact [focus]`.
                let rest = arg.trim();
                let (first, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
                let deep = first.eq_ignore_ascii_case("deep");
                let focus = if deep { tail.trim() } else { rest };
                return Action::Compact {
                    focus: (!focus.is_empty()).then(|| focus.into()),
                    deep,
                };
            }
            "session" if arg.is_empty() => {
                return Action::Notice(format!("Session\nID: {}\nModel: {}", self.id, self.model));
            }
            "models" if arg.is_empty() => return Action::Local(p.into()),
            "resume" | "new" | "name" | "fork" | "clone" | "tree" | "import" | "model" | "models" => {
                if let Some(reason) = self
                    .active
                    .as_ref()
                    .map(|_| "turn")
                    .or(self.compacting.then_some("compaction"))
                {
                    return Action::Notice(format!(
                        "session command unavailable while {reason} is active"
                    ));
                }
                return Action::Local(p.into());
            }
            "memory" if arg != "status" => return Action::Notice("Usage: /memory status".into()),
            "operations" if arg.trim().contains(' ') => {
                return Action::Notice("Usage: /operations [operation-id]".into());
            }
            "motion" if !matches!(arg, "" | "on" | "off") => {
                return Action::Notice("Usage: /motion [on|off]".into());
            }
            "motion" => {
                if !arg.is_empty() {
                    self.motion_off = arg == "off";
                }
                let verb = if arg.is_empty() { "is " } else { "" };
                let state = if self.motion_off {
                    "disabled"
                } else {
                    "enabled"
                };
                return Action::Notice(format!("Motion {verb}{state} for this TUI process."));
            }
            _ if registered(&self.extensions) || COMMANDS.contains(&name) || p.starts_with('!') => {
                return Action::Local(p.into());
            }
            "" | "subagents" => {}
            _ if !name.contains('/') && !skill && !registered(&self.templates) => {
                return Action::Notice(format!(
                    "Unknown command: /{name}. Type /help for available commands."
                ));
            }
            _ => {}
        }
        if !self.uncertain.is_empty() {
            return Action::Notice("Reconciliation required".into());
        }
        match &self.active {
            Some(t) if skill => Action::Queue(t.clone(), p.into()),
            Some(t) => Action::Steer(t.clone(), p.into()),
            None => Action::Prompt(p.into()),
        }
    }

    pub fn complete(&self, text: &str) -> Vec<String> {
        if let Some(q) = text.strip_prefix("/params ") {
            let prefix = if q.starts_with("reset ") {
                "reset "
            } else {
                ""
            };
            return PARAMS
                .iter()
                .map(|x| format!("{prefix}{x}"))
                .filter(|x| x.starts_with(q))
                .collect();
        }
        let Some(q) = text.strip_prefix('/') else {
            return vec![];
        };
        COMMANDS
            .iter()
            .copied()
            .chain(
                self.extensions
                    .iter()
                    .chain(&self.skills)
                    .chain(&self.templates)
                    .map(String::as_str),
            )
            .filter(|x| x.starts_with(q))
            .map(String::from)
            .collect()
    }
}

const COMMANDS: &[&str] = &[
    "help",
    "bots",
    "exit",
    "quit",
    "resume",
    "new",
    "session",
    "name",
    "fork",
    "clone",
    "tree",
    "export",
    "import",
    "copy",
    "share",
    "theme",
    "memory",
    "operations",
    "motion",
    "lsp",
    "agents",
    "reload",
    "trust",
    "processes",
    "model",
    "models",
    "login",
    "logout",
    "params",
    "compact",
    "compress",
    "install",
    "remove",
    "update",
    "packages",
];

const PARAMS: &[&str] = &[
    "thinking",
    "temperature",
    "top_p",
    "max_tokens",
    "timeout_seconds",
    "frequency_penalty",
    "presence_penalty",
    "seed",
    "parallel_tool_calls",
    "tool_choice",
    "stop",
    "provider_sort",
];

fn params_action(raw: &str) -> Action {
    let value = raw.trim();
    if value.is_empty() { return Action::Params { name: None, value: None, reset: false }; }
    let (first, rest) = value.split_once(char::is_whitespace).unwrap_or((value, ""));
    if first.eq_ignore_ascii_case("reset") {
        let name = rest.trim();
        if name.is_empty() { return Action::Params { name: None, value: None, reset: true }; }
        if name.contains(char::is_whitespace) || !PARAMS.contains(&name.to_ascii_lowercase().as_str()) {
            return Action::Notice("Usage: /params reset <name>".into());
        }
        return Action::Params { name: Some(name.to_ascii_lowercase()), value: None, reset: true };
    }
    let name = first.to_ascii_lowercase();
    if !PARAMS.contains(&name.as_str()) {
        return Action::Notice(format!("Unknown parameter '{first}'. Supported: {}", PARAMS.join(", ")));
    }
    let rest = rest.trim();
    Action::Params { name: Some(name), value: (!rest.is_empty()).then(|| rest.into()), reset: false }
}

/// Python's help lines, keyed by the command that must be supported. /bots
/// is this port's own.
const HELP: &[(&str, &str)] = &[
    ("help", "/help - Show this help."),
    ("bots", "/bots - Open Bots and return to this session."),
    ("model", "/model - Switch model."),
    ("models", "/models - List available models."),
    (
        "params",
        "/params [name [value] | reset [name]] - Show or change session model parameters.",
    ),
    ("login", "/login - Configure provider authentication."),
    ("logout", "/logout - Remove provider authentication."),
    (
        "compact",
        "/compact or /compress - Safely compress conversation context.",
    ),
    (
        "compact-deep",
        "/compact deep [focus] - Create an aggressive bounded generational checkpoint.",
    ),
    ("resume", "/resume - Switch to a previous session."),
    ("new", "/new - Start a new persistent session."),
    ("session", "/session - Show active session details."),
    ("name", "/name <name> - Name the active session."),
    ("fork", "/fork - Fork before a selected user message."),
    ("clone", "/clone - Clone the complete active branch."),
    ("tree", "/tree - Navigate the active session tree."),
    ("export", "/export [path] - Export HTML or JSONL."),
    (
        "import",
        "/import <path.jsonl> - Import and switch session.",
    ),
    (
        "copy",
        "/copy - Copy the last agent message when a clipboard adapter is available.",
    ),
    ("share", "/share - Report configured sharing support."),
    ("theme", "/theme [name] - Select a discovered theme."),
    (
        "motion",
        "/motion [on|off] - Inspect or change restrained TUI motion for this process.",
    ),
    (
        "memory",
        "/memory status - Inspect explicit memory configuration and counts.",
    ),
    (
        "operations",
        "/operations [operation-id] - Inspect this session's operation journal.",
    ),
    (
        "trust",
        "/trust - View or change the project trust decision.",
    ),
    (
        "processes",
        "/processes - Inspect and control managed processes.",
    ),
    (
        "lsp",
        "/lsp status - Show configured and active language services.",
    ),
    (
        "reload",
        "/reload - Reload extensions, skills, prompts, and themes.",
    ),
    (
        "install",
        "/install <source> [--local] - Install a resource package.",
    ),
    (
        "remove",
        "/remove <source> [--local] - Remove a resource package.",
    ),
    (
        "update",
        "/update [source] [--local] - Update resource packages.",
    ),
    (
        "packages",
        "/packages [--local] - List installed resource packages.",
    ),
    ("agents", "/agents - List delegated subagents."),
    (
        "delegate",
        "/delegate <role> <task> - Spawn a subagent for explicit multi-agent work.",
    ),
    (
        "cancel-agent",
        "/cancel-agent <task-id> [reason] - Cancel a delegated subagent.",
    ),
    ("exit", "/exit or /quit - Exit the interactive session."),
    (
        "!",
        "!<command> - Run a shell command outside model context.",
    ),
];

/// Lines moved by a page key: the eight visible editor rows less one for context.
const PAGE: isize = 7;
const KILLS: usize = 32;

/// The previous edit decides whether typing shares an undo step and kills join.
#[derive(Default, Clone, Copy, PartialEq)]
enum Last {
    #[default]
    Other,
    Typed,
    Killed,
}

#[derive(Default)]
struct Editor {
    value: String,
    cursor: usize,
    sticky: Option<usize>,
    history: Vec<String>,
    browsing: Option<(usize, String, usize)>,
    undo: Vec<(String, usize)>,
    /// Newest first. Yank-pop rotates the ring.
    kills: std::collections::VecDeque<String>,
    /// Start of the text inserted by an immediately preceding yank.
    yank: Option<usize>,
    last: Last,
}

impl Editor {
    fn remember(&mut self, p: &str) {
        if self.history.first().map(String::as_str) != Some(p) {
            self.history.insert(0, p.into());
            self.history.truncate(100);
        }
    }

    fn snapshot(&mut self) {
        self.undo.push((self.value.clone(), self.cursor));
    }

    fn splice(&mut self, start: usize, end: usize, text: &str) {
        self.snapshot();
        self.put(start, end, text);
    }

    fn put(&mut self, start: usize, end: usize, text: &str) {
        let mut v: Vec<char> = self.value.chars().collect();
        v.splice(start..end, text.chars());
        self.value = v.into_iter().collect();
        self.cursor = start + text.chars().count();
        if self.cursor > 0 {
            self.cursor = terminal::horizontal(&self.value, self.cursor - 1, true);
        }
        self.browsing = None;
    }

    /// Remove a range into the ring. Adjacent kills join in reading order.
    fn kill(&mut self, start: usize, end: usize, previous: Last) {
        if start == end {
            self.last = previous;
            return;
        }
        let text: String = self.value.chars().skip(start).take(end - start).collect();
        match self.kills.front_mut() {
            Some(top) if previous == Last::Killed && end == self.cursor => top.insert_str(0, &text),
            Some(top) if previous == Last::Killed => top.push_str(&text),
            _ => self.kills.push_front(text),
        }
        self.kills.truncate(KILLS);
        self.splice(start, end, "");
        self.last = Last::Killed;
    }

    /// Offsets of the current logical line, excluding its newline.
    fn line(&self) -> (usize, usize) {
        let mut start = 0;
        for (i, c) in self.value.chars().enumerate() {
            if c == '\n' {
                if i >= self.cursor {
                    return (start, i);
                }
                start = i + 1;
            }
        }
        (start, self.value.chars().count())
    }

    /// Skip whitespace, then one run of word or symbol characters.
    fn word(&self, right: bool) -> usize {
        let class = |c: &char| {
            if c.is_whitespace() {
                0
            } else if *c == '_' || (c.is_alphanumeric() && !terminal::extends(*c)) {
                1
            } else {
                2
            }
        };
        fn run(chars: impl Iterator<Item = u8>) -> usize {
            let mut chars = chars.peekable();
            let mut n = 0;
            while chars.next_if_eq(&0).is_some() {
                n += 1;
            }
            let Some(kind) = chars.peek().copied() else {
                return n;
            };
            n + chars.take_while(|&c| c == kind).count()
        }
        let chars: Vec<char> = self.value.chars().collect();
        let (before, after) = chars.split_at(self.cursor);
        // Never rest inside a grapheme cluster.
        if right {
            match self.cursor + run(after.iter().map(class)) {
                0 => 0,
                at => terminal::horizontal(&self.value, at - 1, true),
            }
        } else {
            let at = self.cursor - run(before.iter().rev().map(class));
            terminal::horizontal(&self.value, at + 1, false)
        }
    }

    fn vertical(&mut self, up: bool) {
        let before = self.value.chars().take(self.cursor).any(|c| c == '\n');
        let after = self.value.chars().skip(self.cursor).any(|c| c == '\n');
        if (self.browsing.is_none() && (before || after)) || (if up { before } else { after }) {
            return self.rows(if up { -1 } else { 1 });
        }
        self.sticky = None;
        match &mut self.browsing {
            None if !up => {
                self.cursor = self.value.chars().count();
                return;
            }
            None if self.history.is_empty() => {
                self.cursor = 0;
                return;
            }
            None => {
                self.snapshot();
                self.browsing = Some((0, self.value.clone(), self.cursor));
            }
            Some((0, _, _)) if !up => {
                let (_, v, c) = self.browsing.take().unwrap();
                self.value = v;
                self.cursor = c;
                return;
            }
            Some((i, _, _)) if up && *i + 1 >= self.history.len() => return,
            Some((i, _, _)) => *i = if up { *i + 1 } else { *i - 1 },
        }
        self.value = self.history[self.browsing.as_ref().unwrap().0].clone();
        self.cursor = if up { 0 } else { self.value.chars().count() };
    }

    fn rows(&mut self, delta: isize) {
        self.cursor = terminal::vertical(&self.value, self.cursor, delta, &mut self.sticky);
    }

    fn edit(&mut self, event: Event) {
        let k = match event {
            Event::Paste(p) => {
                self.yank = None;
                self.last = Last::Other;
                self.sticky = None;
                self.splice(
                    self.cursor,
                    self.cursor,
                    &p.replace("\r\n", "\n")
                        .replace('\r', "\n")
                        .replace('\t', "    "),
                );
                return;
            }
            Event::Key(k) => k,
        };
        let c = self.cursor;
        if !k.contains(char::is_control) {
            self.yank = None;
            self.sticky = None;
            let mut typed = k.chars();
            let single = typed.next().is_some_and(|c| !c.is_whitespace()) && typed.next().is_none();
            if !single || self.last != Last::Typed {
                self.snapshot();
            }
            self.put(c, c, &k);
            self.last = Last::Typed;
            return;
        }
        let (chord, kind) = terminal::chord(&k);
        const RELEASE: u8 = 3;
        if kind == RELEASE {
            return;
        }
        let yanked = self.yank.take();
        let previous = std::mem::take(&mut self.last);
        match chord.as_str() {
            "up" | "down" => return self.vertical(chord == "up"),
            "pageUp" | "pageDown" => {
                if self.value.contains('\n') {
                    self.rows(if chord == "pageUp" { -PAGE } else { PAGE });
                }
                return;
            }
            _ => self.sticky = None,
        }
        match chord.as_str() {
            "left" | "ctrl+b" => self.cursor = terminal::horizontal(&self.value, c, false),
            "right" | "ctrl+f" => self.cursor = terminal::horizontal(&self.value, c, true),
            "alt+left" | "ctrl+left" | "alt+b" => self.cursor = self.word(false),
            "alt+right" | "ctrl+right" | "alt+f" => self.cursor = self.word(true),
            "home" | "ctrl+a" => self.cursor = self.line().0,
            "end" | "ctrl+e" => self.cursor = self.line().1,
            "backspace" | "ctrl+h" if c > 0 => {
                self.splice(terminal::horizontal(&self.value, c, false), c, "")
            }
            "delete" | "ctrl+d" if c < self.value.chars().count() => {
                self.splice(c, terminal::horizontal(&self.value, c, true), "")
            }
            "ctrl+w" | "\x1b\x7f" | "\x1b\x08" => self.kill(self.word(false), c, previous),
            "alt+d" | "alt+delete" => self.kill(c, self.word(true), previous),
            "ctrl+u" => self.kill(self.line().0, c, previous),
            "ctrl+k" => self.kill(c, self.line().1, previous),
            "ctrl+-" | "\x1f" => {
                if let Some((v, n)) = self.undo.pop() {
                    self.value = v;
                    self.cursor = n;
                    self.browsing = None
                }
            }
            "ctrl+y" if !self.kills.is_empty() => {
                self.splice(c, c, &self.kills[0].clone());
                self.yank = Some(c);
            }
            "alt+y" if self.kills.len() > 1 => {
                if let Some(from) = yanked {
                    self.kills.rotate_left(1);
                    self.splice(from, c, &self.kills[0].clone());
                    self.yank = Some(from);
                }
            }
            "alt+y" => self.yank = yanked,
            _ if matches!(
                k.as_str(),
                "\x1b[13;2u" | "\x1b[13;3u" | "\x1b\r" | "\x1b\n"
            ) =>
            {
                self.splice(c, c, "\n")
            }
            _ => {}
        }
    }
}

impl Session {
    /// Read a complete submission from a canonical terminal or pipe. A pasted
    /// newline belongs to the draft, even when it spans separate reads.
    pub(crate) fn read_command(
        &mut self,
        input: &mut impl std::io::BufRead,
        output: &mut impl std::io::Write,
    ) -> std::io::Result<Option<String>> {
        let bot = self.bot_field.is_some();
        if let Some(field) = &self.bot_field {
            write!(output, "{}", field.prompt)?;
            output.flush()?;
        }
        let mut decoder = terminal::Input::default();
        let mut raw = String::new();
        loop {
            raw.clear();
            if input.read_line(&mut raw)? == 0 {
                if self.bot_field.take().is_none() {
                    self.replace("");
                }
                return Ok(None);
            }
            let line = raw.strip_suffix('\n').unwrap_or(&raw);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if bot && !decoder.incomplete() && line == "\x1b" {
                self.bot_field = None;
                return Ok(Some(String::new()));
            }
            // Most canonical input is already edited. Avoid one undo snapshot
            // per scalar for large lines and preserve unmodified Unicode.
            if !decoder.incomplete()
                && (bot || self.draft().is_empty())
                && !line.contains(char::is_control)
            {
                return Ok(Some(line.to_owned()));
            }
            let mut text = String::new();
            for event in decoder.feed(raw.as_bytes()) {
                if let Event::Key(key) = &event
                    && !key.contains(char::is_control)
                {
                    text.push_str(key);
                    continue;
                }
                if !text.is_empty() {
                    self.input(Event::Key(std::mem::take(&mut text)));
                }
                if let Event::Key(key) = &event
                    && matches!(key.as_str(), "\r" | "\n")
                {
                    break;
                }
                match self.input_event(event, false) {
                    Action::Notice(message) => {
                        writeln!(output, "{message}")?;
                        output.flush()?;
                    }
                    Action::Exit => return Ok(None),
                    // Discard the rest of the field's line on cancellation.
                    _ if bot && self.bot_field.is_none() => return Ok(Some(String::new())),
                    _ => {}
                }
            }
            if !text.is_empty() {
                self.input(Event::Key(text));
            }
            if !decoder.incomplete() {
                if let Some(field) = &mut self.bot_field {
                    return Ok(Some(std::mem::take(&mut field.editor).value));
                }
                let result = std::mem::take(&mut self.editor.value);
                self.replace("");
                self.editor.undo.clear();
                return Ok(Some(result));
            }
        }
    }

    pub fn draft(&self) -> &str {
        &self.editor.value
    }

    pub fn cursor(&self) -> usize {
        self.editor.cursor
    }

    pub fn rows(&self, w: usize, h: usize) -> Vec<String> {
        if let Some(field) = &self.bot_field {
            return terminal::editor_rows(
                &format!("{}{}", field.prompt, terminal::inert(&field.editor.value)),
                field.prompt.chars().count() + field.editor.cursor,
                w,
                h,
            );
        }
        let prompt = "waing> ";
        terminal::editor_rows(
            &format!("{prompt}{}", terminal::inert(self.draft())),
            self.cursor() + prompt.chars().count(),
            w,
            h,
        )
    }

    pub fn replace(&mut self, text: &str) {
        let e = &mut self.editor;
        e.value = text.into();
        e.cursor = text.chars().count();
        e.browsing = None;
        e.sticky = None;
        e.yank = None;
        e.last = Last::Other;
    }

    /// A turn now owns interruption keys and plain submissions.
    pub(crate) fn begin(&mut self, id: &str) {
        self.active = Some(id.into());
        self.aborting = false;
    }

    /// A Ctrl-C just after a turn ends was meant for that turn.
    pub(crate) fn settle(&mut self) {
        self.active = None;
        self.aborting = false;
        self.finished = Some(std::time::Instant::now());
    }

    pub fn step(&mut self, event: Event, choose: impl FnMut(&Panel) -> Option<usize>) -> Action {
        let action = self.input(event);
        self.resolve(action, choose)
    }

    pub fn input(&mut self, event: Event) -> Action {
        self.input_event(event, true)
    }

    fn input_event(&mut self, event: Event, complete_paths: bool) -> Action {
        if self.closed || self.detached {
            return Action::None;
        }
        if let Some(mut field) = self.bot_field.take() {
            match &event {
                Event::Key(k) if matches!(k.as_str(), "\x03" | "\x1b") => {}
                Event::Key(k) if matches!(k.as_str(), "\r" | "\n") => {
                    let text = std::mem::take(&mut field.editor.value);
                    return field.submit(text);
                }
                _ => {
                    field.editor.edit(event);
                    self.bot_field = Some(field);
                }
            }
            return Action::None;
        }
        if let Event::Key(k) = &event {
            match k.as_str() {
                "\r" | "\n" => {
                    let v = std::mem::take(&mut self.editor.value);
                    self.replace("");
                    self.editor.undo.clear();
                    return self.submit(&v);
                }
                "\x03" | "\x1b" => {
                    if k == "\x03" && self.focused_job.is_none() && self.active.is_none() {
                        let previous = self.idle_interrupt.replace(std::time::Instant::now());
                        if self
                            .finished
                            .is_some_and(|t| t.elapsed().as_millis() <= 1000)
                        {
                            return Action::Notice("Idle".into());
                        }
                        if previous.is_some_and(|t| t.elapsed().as_millis() <= 1500) {
                            return self.exit();
                        }
                        return Action::Notice("Press Ctrl-C again to exit".into());
                    }
                    self.idle_interrupt = None;
                    if let Some(job) = &self.focused_job {
                        return Action::Interrupt(job.clone());
                    }
                    if let Some(t) = &self.active {
                        if self.aborting {
                            return Action::None;
                        }
                        self.aborting = true;
                        return Action::Cancel(t.clone());
                    }
                    self.replace("");
                    return Action::None;
                }
                "\t" => {
                    let choices = self.complete(self.draft());
                    if let [choice] = choices.as_slice() {
                        let prefix = if self.draft().starts_with("/params ") {
                            "/params "
                        } else {
                            "/"
                        };
                        self.replace(&format!("{prefix}{choice} "));
                    } else if complete_paths
                        && choices.is_empty()
                        && !self.draft().starts_with("/params ")
                    {
                        self.editor.complete_path(&self.path_completion_directory);
                    }
                    return Action::None;
                }
                _ => {}
            }
        }
        self.editor.edit(event);
        Action::None
    }
}

#[derive(Debug, PartialEq)]
pub enum Control {
    Refresh {
        cursor: u64,
        max_bytes: usize,
        wait_ms: u64,
    },
    Interrupt {
        wait_ms: u64,
    },
    Terminate {
        wait_ms: u64,
    },
    Kill,
}

#[derive(Debug, PartialEq)]
pub enum Auth {
    Subscription,
    Key,
    Logout,
}

pub struct Job {
    pub id: String,
    pub state: State,
    pub cursor: u64,
}

pub struct Panel {
    pub body: String,
    pub title: String,
    pub items: Vec<String>,
    /// The person answers by typing an item's number or its name and then
    /// Enter, as in Python's panel. Enter alone, or an entry that names no
    /// item, dismisses the panel, which every caller reads as a refusal
    /// (UI-19). Approvals, confirmations and questions a running turn asks
    /// are typed. A list the person opened is not: it has a selection, and
    /// Enter takes the selected item.
    pub typed: bool,
}

/// Commands for a bot come from the same owner snapshot as its label and
/// transcript. Back traverses that snapshot without sending any command.
fn bot_menu(
    title:String, body:String, roots: Vec<serde_json::Value>,
    read: Option<fn(&serde_json::Value) -> Option<serde_json::Value>>,
    choose: &mut impl FnMut(&Panel) -> Option<usize>,
) -> Option<Setting> {
    let mut pages = vec![(title,body,roots)];
    while let Some((title, body, choices)) = pages.last() {
        let labels = choices
            .iter()
            .map(|choice| choice["label"].as_str())
            .collect::<Option<Vec<_>>>()?;
        let mut page = Panel::new(&visible(title), &labels);
        page.body = body.split('\n').map(visible).collect::<Vec<_>>().join("\n");
        page.items.push("Back".into());
        let index = choose(&page)?;
        if index == choices.len() {
            pages.pop();
            continue;
        }
        let choice = choices.get(index)?;
        let loaded;
        let choice = if let Some(query) = choice.get("open") {
            loaded = read.and_then(|reader| reader(query)).unwrap_or_else(|| serde_json::json!({
                "title":"Page unavailable", "body":"Reopen Bots to check the saved state.", "choices":[]
            }));
            &loaded
        } else {
            choice
        };
        if let Some(children) = choice.get("choices") {
            pages.push((
                choice["title"].as_str()?.to_owned(),
                choice["body"].as_str().unwrap_or_default().to_owned(),
                children.as_array()?.clone(),
            ));
            continue;
        }
        return Some(Setting {
            label: labels[index].into(),
            request: choice
                .get("request")
                .filter(|r| r.is_object())
                .map(ToString::to_string),
            confirm: match choice.get("confirm") {
                None | Some(serde_json::Value::Null) => None,
                Some(question) => Some(question.as_str()?.into()),
            },
        });
    }
    None
}

impl Session {
    fn bot_choice(&self, choose: &mut impl FnMut(&Panel) -> Option<usize>) -> Option<Setting> {
        let page = choose(&Panel::new("Bots", &["List", "Settings", "Back"]))?;
        let mut settings = vec![];
        let mut panels = vec![];
        for setting in &self.bot_settings {
            let menu = setting
                .request
                .as_deref()
                .and_then(|s| serde_json::from_str::<serde_json::Value>(s).ok())
                .filter(|v| v["panel"] == true);
            if let Some(menu) = menu {
                panels.push(menu);
            } else {
                settings.push(setting);
            }
        }
        match page {
            0 if panels.is_empty() => {
                let mut list = Panel::new("Bots · List", &self.bots);
                list.items.push("Back".into());
                choose(&list);
                None
            }
            0 => bot_menu("Bots · List".into(),String::new(),panels, self.bot_page, choose),
            1 => {
                let labels = settings.iter().map(|s| &s.label).collect::<Vec<_>>();
                let mut view = Panel::new("Bots · Settings", &labels);
                view.items.push("Back".into());
                let setting=settings.get(choose(&view)?).copied()?.clone();
                if let Some(value)=setting.request.as_deref()
                    .and_then(|s|serde_json::from_str::<serde_json::Value>(s).ok())
                    && let Some(query)=value.get("settingsPage") {
                    let Some(page)=self.bot_page.and_then(|reader|reader(query)) else {
                        return Some(Setting{label:"Page unavailable. Reopen Bots to refresh.".into(),request:None,confirm:None});
                    };
                    return bot_menu(page["title"].as_str()?.into(),page["body"].as_str()?.into(),
                        page["choices"].as_array()?.clone(),self.bot_page,choose);
                }
                Some(setting)
            }
            _ => None,
        }
    }

    /// Host supplies session-scoped snapshots and renders each panel synchronously.
    /// None means dismissal. Only the caller may execute an intent.
    pub fn run(&mut self, text: &str, choose: impl FnMut(&Panel) -> Option<usize>) -> Action {
        let action = self.submit(text);
        self.resolve(action, choose)
    }

    pub(crate) fn resolve(
        &mut self,
        action: Action,
        mut choose: impl FnMut(&Panel) -> Option<usize>,
    ) -> Action {
        let Action::Local(p) = &action else {
            return action;
        };
        let (cmd, q) = p.split_once(' ').unwrap_or((p, ""));
        match cmd {
            "/packages" | "/install" | "/remove" | "/update" => package(&cmd[1..], q, &mut choose),
            "/bots" if q.is_empty() => {
                let Some(setting) = self.bot_choice(&mut choose) else {
                    return Action::None;
                };
                let Some(request) = setting.request else {
                    return Action::Notice(visible(&setting.label));
                };
                if let Some(question) = &setting.confirm
                    && choose(&Panel::typed(&visible(question), &["Confirm", "Cancel"])) != Some(0)
                {
                    return Action::None;
                }
                if let Ok(value) = serde_json::from_str::<serde_json::Value>(&request)
                    && let Some(prompt) = value["prompt"].as_str()
                {
                    self.bot_field = Some(BotField {
                        prompt: format!("{}> ", visible(prompt)),
                        request: value,
                        editor: Editor::default(),
                    });
                    return Action::None;
                }
                Action::Bot(request)
            }
            "/resume" => {
                if self.sessions.is_empty() {
                    let text = if self.switchable {
                        "No previous sessions available."
                    } else {
                        "Opening a saved chat from inside a chat is not available yet. Exit, then start again with --resume."
                    };
                    return Action::Notice(text.into());
                }
                let panel = Panel::new("Resume session", &self.sessions);
                while let Some(i) = choose(&panel) {
                    if let Some(id) = self.sessions.get(i) {
                        return Action::Resume(id.clone());
                    }
                }
                Action::None
            }
            "/params" => {
                let change = params_action(q);
                if (self.active.is_some() || self.compacting)
                    && matches!(&change, Action::Params { reset: true, .. }
                        | Action::Params { value: Some(_), .. })
                {
                    return Action::Notice("Wait for the current turn to finish before changing parameters.".into());
                }
                change
            }
            "/theme" => {
                let names=crate::terminal::Display::themes();
                let name=if q.trim().is_empty() {
                    let Some(name)=choose(&Panel::new("Theme",names)).and_then(|i| names.get(i)) else {
                        return Action::Notice("Theme unchanged.".into());
                    };
                    *name
                } else { q.trim() };
                if !names.contains(&name) { return Action::Notice("Unknown theme.".into()); }
                Action::Theme(Some(name.to_owned()))
            }
            "/login" | "/logout" => {
                if self.providers.is_empty() {
                    return Action::Notice("No authentication providers are available in this session.".into());
                }
                let (method, title) = if cmd == "/logout" {
                    (Auth::Logout, "Select provider to logout:")
                } else {
                    let method = match choose(&Panel::new(
                        "Select authentication method:",
                        &["Use a subscription", "Use an API key"],
                    )) {
                        Some(0) => Auth::Subscription,
                        Some(1) => Auth::Key,
                        _ => return Action::None,
                    };
                    (method, "Select provider to configure:")
                };
                choose(&Panel::typed(title, &self.providers))
                    .and_then(|i| self.providers.get(i))
                    .map_or(Action::None, |id| Action::Auth(method, id.clone()))
            }
            "/model" | "/models" => {
                let q = q.trim().to_lowercase();
                if (cmd == "/models" && q.is_empty()) || matches!(q.as_str(), "list" | "ls") {
                    return Action::Notice(self.models.iter().map(|id| {
                        if id == &self.model { format!("{id} (current)") } else { id.clone() }
                    }).collect::<Vec<_>>().join("\n"));
                }
                if matches!(q.as_str(),"next"|"forward"|"previous"|"prev"|"back"|"backward"){
                    let mut choices:Vec<_>=self.model_names.iter().map(|(id,_)|id)
                        .filter(|id|self.models.contains(id)).collect();
                    for id in &self.models {
                        if !choices.contains(&id){choices.push(id);}
                    }
                    if choices.len()<2 {
                        return Action::Notice("No alternate models available. Configure --models or models.json to enable switching.".into());
                    }
                    let current=choices.iter().position(|id|*id==&self.model).unwrap_or(0);
                    let step=if matches!(q.as_str(),"next"|"forward"){1}else{choices.len()-1};
                    return Action::Model(choices[(current+step)%choices.len()].clone());
                }
                let named=|id:&str,exact:bool|!q.is_empty() && self.model_names.iter().any(|(label,name)|{
                    label==id && if exact {name.to_lowercase()==q} else {name.to_lowercase().contains(&q)}
                });
                if let Some(id) = self.models.iter().find(|id| {
                    id.to_lowercase() == q || named(id,true)
                        || id
                            .split_once('/')
                            .is_some_and(|(_, short)| short.to_lowercase() == q)
                }) {
                    return Action::Model(id.clone());
                }
                let matches: Vec<_> = self
                    .models
                    .iter()
                    .filter(|x| x.to_lowercase().contains(&q) || named(x,false))
                    .take(50)
                    .collect();
                if matches.is_empty() {
                    return Action::Notice(
                        "No models available. Configure WAING_WORKER_LLM_MODEL or models.json."
                            .into(),
                    );
                }
                if cmd=="/models"{
                    return Action::Notice(matches.into_iter().map(|id| {
                        if id == &self.model { format!("{id} (current)") } else { id.clone() }
                    }).collect::<Vec<_>>().join("\n"));
                }
                let labels: Vec<_> = matches
                    .iter()
                    .map(|&id| {
                        if id == &self.model {
                            format!("{id} (current)")
                        } else {
                            id.clone()
                        }
                    })
                    .collect();
                choose(&Panel::new("Select model:", &labels))
                    .and_then(|i| matches.get(i))
                    .map_or(Action::None, |id| Action::Model((*id).clone()))
            }
            "/processes" => {
                if self.jobs.is_empty() {
                    return Action::Notice("No managed processes for this workspace.".into());
                }
                let labels: Vec<_> = self.jobs.iter().map(|j| &j.id).collect();
                let Some(job) = choose(&Panel::new("Managed processes", &labels))
                    .and_then(|i| self.jobs.get(i))
                else {
                    return Action::None;
                };
                let labels: &[&str] = match job.state {
                    State::Foreground | State::Detached => {
                        &["Refresh", "Interrupt", "Terminate", "Kill"]
                    }
                    State::Stopping => &["Refresh", "Kill"],
                    _ => &["Refresh"],
                };
                let control = match choose(&Panel::new("Process action", labels))
                    .and_then(|i| labels.get(i))
                    .copied()
                {
                    Some("Refresh") => Control::Refresh {
                        cursor: job.cursor,
                        max_bytes: 8192,
                        wait_ms: 0,
                    },
                    Some("Interrupt") => Control::Interrupt { wait_ms: 0 },
                    Some("Terminate") => Control::Terminate { wait_ms: 250 },
                    Some("Kill") => Control::Kill,
                    _ => return Action::None,
                };
                Action::Process(job.id.clone(), control)
            }
            _ => action,
        }
    }
}

impl Panel {
    fn new(title: &str, items: &[impl AsRef<str>]) -> Self {
        Self {
            body: String::new(),
            title: title.into(),
            items: items.iter().map(|s| visible(s.as_ref())).collect(),
            typed: false,
        }
    }
    /// A panel answered by a typed number or name, never by Enter alone.
    pub(crate) fn typed(title: &str, items: &[impl AsRef<str>]) -> Self {
        Self {
            typed: true,
            ..Self::new(title, items)
        }
    }
}

fn visible(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        if c.is_control()
            || matches!(c,'\u{200b}'..='\u{200f}'|'\u{202a}'..='\u{202e}'|'\u{2060}'..='\u{206f}'|'\u{feff}')
            // Separators some terminals break lines at, and invisible marks.
            || matches!(c,'\u{2028}'|'\u{2029}'|'\u{ad}'|'\u{34f}'|'\u{180e}'|'\u{fe00}'..='\u{fe0f}'|'\u{e0000}'..='\u{e007f}')
        {
            out.push_str(&format!("\\u{:04x}", c as u32))
        } else {
            out.push(c)
        }
    }
    out
}

impl Session {
    pub fn resume(
        owner: &contracts::Owner,
        key: contracts::SessionKey,
    ) -> Result<Self, contracts::Error> {
        let mut s = Self::new(key.id.as_str());
        s.handle = Some(owner.session(contracts::SessionSpec::Resume(key))?);
        s.reconnect()?;
        Ok(s)
    }

    pub fn detach(&mut self) {
        self.detached = true
    }

    /// Follow the same SDK handle across attachment changes. A failed lookup
    /// leaves the cursor before that result, so reconnect can retry the read.
    pub fn reconnect(&mut self) -> Result<(), contracts::Error> {
        use contracts::{Error, EventKind::*, OperationState};
        self.detached = true;
        let h = self.handle.as_ref().ok_or(Error::Invalid)?;
        loop {
            let mut page = h.events(self.after)?.peekable();
            if page.peek().is_none() {
                break;
            }
            for event in page {
                let event = event?;
                let id = event.operation.as_str();
                match event.kind {
                    DecisionRequested => self.pending.push_back((
                        event.operation.clone(),
                        contracts::DecisionId::new(&event.payload)?,
                    )),
                    DecisionConsumed | DecisionRejected => {
                        self.pending.retain(|(_, d)| d.as_str() != event.payload)
                    }
                    Accepted if self.active.is_none() => self.active = Some(id.into()),
                    Running => {
                        self.active = Some(id.into());
                        self.aborting = false;
                    }
                    CancelRequested if self.active.as_deref() == Some(id) => self.aborting = true,
                    Uncertain => {
                        self.uncertain.insert(id.into());
                    }
                    Settled => {
                        let text = if event.result_in_lookup {
                            match h.lookup(event.operation.clone())? {
                                OperationState::Terminal { result, cursor }
                                    if cursor == event.cursor =>
                                {
                                    result
                                }
                                _ => return Err(Error::Invalid),
                            }
                        } else {
                            event.payload
                        };
                        self.transcript.push(text);
                        self.uncertain.remove(id);
                        if self.active.as_deref() == Some(id) {
                            self.finished = Some(std::time::Instant::now());
                            self.active = None;
                            self.aborting = false;
                        }
                    }
                    _ => {}
                }
                self.after = event.cursor;
            }
        }
        self.detached = false;
        Ok(())
    }

    /// The caller filters by workspace and owner before publishing job snapshots.
    pub fn process_event(&mut self, id: &str, state: State) {
        if self.closed {
            return;
        }
        let Some(job) = self.jobs.iter_mut().find(|j| j.id == id) else {
            return;
        };
        if self.notified.contains(id) {
            return;
        }
        job.state = state;
        let label = match state {
            State::Exited(code) => format!("exited ({code})"),
            State::TimedOut => "timed_out".into(),
            State::Failed => "failed".into(),
            State::Terminated => "terminated".into(),
            _ => return,
        };
        self.notified.insert(id.into());
        self.transcript.push(format!("Process {id} {label}"));
    }
}

pub enum Review {
    Tool {
        tool: String,
        effects: Vec<String>,
        context: String,
        task: bool,
        /// Key-file approval is valid for this call only.
        guarded: bool,
        /// The child session that asks, as "role (task id)". The panel names
        /// it under the effects, as the reference does.
        child: Option<String>,
    },
    Start(Vec<String>),
    Send(Vec<String>),
    Stop(Vec<String>),
}

#[derive(Debug, PartialEq)]
pub enum Scope {
    Once,
    Session,
    Task,
    Deny,
}

impl Session {
    /// Resolve a displayed decision on the attached session. The SDK validates
    /// the binding again under its lock after the dialog returns. This records
    /// only the current operation, never a grant for a future operation.
    pub fn review_and_decide(
        &mut self,
        mut d: contracts::Decision,
        review: &Review,
        size: (usize, usize),
        mut choose: impl FnMut(&Panel) -> Option<usize>,
    ) -> Result<(Scope, contracts::Receipt), contracts::Error> {
        let mut shown = false;
        let scope = self.review(&d, review, size, |panel| {
            shown = true;
            choose(panel)
        });
        if !shown {
            return Err(contracts::Error::Invalid);
        }
        d.allow = scope != Scope::Deny;
        let receipt = self
            .handle
            .as_ref()
            .ok_or(contracts::Error::Invalid)?
            .decide(d)?;
        Ok((scope, receipt))
    }

    /// Present only owner-supplied safe metadata. The SDK remains responsible
    /// for verifying the digest, policy and identity and consuming the decision.
    pub fn review(
        &mut self,
        d: &contracts::Decision,
        review: &Review,
        size: (usize, usize),
        mut choose: impl FnMut(&Panel) -> Option<usize>,
    ) -> Scope {
        if self.closed
            || self.detached
            || self.aborting
            || self.active.as_deref() != Some(d.operation.as_str())
        {
            return Scope::Deny;
        }
        let Some(h) = &self.handle else {
            return Scope::Deny;
        };
        if h.check_pending(d).is_err() {
            return Scope::Deny;
        }
        let pending = |id: &contracts::DecisionId| {
            h.decision(id.clone()) == Ok(contracts::DecisionState::Pending)
        };
        let Some(head) = self.pending.iter().position(|(_, id)| pending(id)) else {
            return Scope::Deny;
        };
        let (op, id) = &self.pending[head];
        if op != &d.operation || id != &d.id {
            return Scope::Deny;
        }
        let response = match review {
            Review::Tool {
                tool,
                effects,
                context,
                task,
                guarded,
                child,
            } => {
                let mut effects = effects.clone();
                effects.sort();
                let effects = if effects.is_empty() {
                    "undeclared".into()
                } else {
                    effects.join(", ")
                };
                let fingerprint: String = d.arguments_digest[..6]
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let child = match child {
                    Some(child) => format!("\nChild: {}", visible(child)),
                    None => String::new(),
                };
                let title = format!(
                    "Tool approval: {}\nEffects: {}{child}\nContext: {}\nFingerprint: {fingerprint}",
                    visible(tool),
                    visible(&effects),
                    visible(context)
                );
                let choices: &[&str] = if *guarded {
                    &["allow once", "deny"]
                } else if *task {
                    &["allow once", "allow for task", "deny"]
                } else {
                    &["allow once", "allow for session", "deny"]
                };
                match choose(&Panel::typed(&title, choices)) {
                    Some(0) => Scope::Once,
                    Some(1) if *guarded => Scope::Deny,
                    Some(1) if *task => Scope::Task,
                    Some(1) => Scope::Session,
                    _ => Scope::Deny,
                }
            }
            Review::Start(lines) | Review::Stop(lines) | Review::Send(lines) => {
                let (question, label) = match review {
                    Review::Send(_) => ("Send this message?", "Send message"),
                    Review::Stop(_) => ("Stop this handoff?", "Stop handoff"),
                    _ => ("Start this handoff?", "Start handoff"),
                };
                let Some(wrapped) = preview(lines, size.0.saturating_sub(8).max(20)) else {
                    return Scope::Deny;
                };
                let pages = wrapped.chunks(size.1.saturating_sub(12).max(1));
                let count = pages.len();
                let mut scope = Scope::Once;
                for (i, page) in pages.enumerate() {
                    if !pending(&d.id) {
                        return Scope::Deny;
                    }
                    let header = if matches!(review, Review::Start(_)) {
                        format!("Handoff setup ({}/{count})\n", i + 1)
                    } else {
                        String::new()
                    };
                    self.transcript.push(header + &page.join("\n"));
                    let mut panel = if i + 1 == count {
                        Panel::typed(question, &[label, "Cancel"])
                    } else {
                        Panel::typed("Show the next page?", &["Next page", "Cancel"])
                    };
                    panel.body = self.transcript.last().unwrap().clone();
                    if choose(&panel) != Some(0) {
                        scope = Scope::Deny;
                        break;
                    }
                }
                scope
            }
        };
        // Only a displayed review retires the head and its stale predecessors.
        self.pending.drain(..=head);
        if pending(&d.id) {
            response
        } else {
            Scope::Deny
        }
    }
}

/// A tool call that waits for the person at the terminal. The turn builds it
/// after the SDK recorded the pending decision; the screen's owner shows it.
pub struct ToolRequest {
    pub decision: contracts::Decision,
    pub review: Review,
    pub handle: contracts::Handle,
    /// The call as one line, shown above the panel.
    pub call: String,
}

/// Carries tool approvals from a running turn to the thread that owns the
/// terminal, as Python's approval broker does. A turn is answered only while
/// a terminal is attached. Without one, nobody can approve and it is refused.
#[derive(Default)]
pub struct Approvals {
    desk: std::sync::Mutex<Desk>,
    changed: std::sync::Condvar,
}
#[derive(Default)]
struct Desk {
    attached: bool,
    next: u64,
    waiting: Option<(u64, ToolRequest)>,
    taken: Option<u64>,
    answer: Option<(u64, Scope)>,
}
impl Approvals {
    /// A terminal can now show panels.
    pub fn attach(&self) {
        if let Ok(mut desk) = self.desk.lock() {
            desk.attached = true;
        }
    }
    /// The terminal is gone. Every waiting and later request is refused.
    pub fn detach(&self) {
        if let Ok(mut desk) = self.desk.lock() {
            desk.attached = false;
            desk.waiting = None;
            desk.taken = None;
        }
        self.changed.notify_all();
    }
    /// Wait for the terminal's answer. None means that nobody answered: no
    /// terminal, it went away, or `cancelled` turned true before it took the
    /// request. The caller treats None as a refusal.
    pub fn ask(&self, request: ToolRequest, cancelled: impl Fn() -> bool) -> Option<Scope> {
        let mut desk = self.desk.lock().ok()?;
        if !desk.attached {
            return None;
        }
        desk.next = desk.next.wrapping_add(1);
        let ticket = desk.next;
        (desk.waiting, desk.taken, desk.answer) = (Some((ticket, request)), None, None);
        loop {
            if desk.answer.as_ref().is_some_and(|(t, _)| *t == ticket) {
                desk.taken = None;
                return desk.answer.take().map(|(_, scope)| scope);
            }
            let shown = desk.taken == Some(ticket);
            let queued = desk.waiting.as_ref().is_some_and(|(t, _)| *t == ticket);
            // Once shown, the panel itself ends on cancellation or hangup.
            if !desk.attached || (!shown && (!queued || cancelled())) {
                if queued {
                    desk.waiting = None;
                }
                return None;
            }
            desk = self
                .changed
                .wait_timeout(desk, std::time::Duration::from_millis(20))
                .ok()?
                .0;
        }
    }
    /// The next request to show, with the ticket that answers it.
    pub fn take(&self) -> Option<(u64, ToolRequest)> {
        let mut desk = self.desk.lock().ok()?;
        let (ticket, request) = desk.waiting.take()?;
        desk.taken = Some(ticket);
        Some((ticket, request))
    }
    /// Deliver an answer. One for another ticket is dropped.
    pub fn answer(&self, ticket: u64, scope: Scope) {
        if let Ok(mut desk) = self.desk.lock()
            && desk.taken == Some(ticket)
        {
            desk.answer = Some((ticket, scope));
        }
        self.changed.notify_all();
    }
}
impl Session {
    /// Show a turn's tool request and record the answer with the SDK, which
    /// checks the operation, arguments and policy again. Anything but a
    /// recorded allow is a denial.
    pub fn approve_tool(
        &mut self,
        request: &ToolRequest,
        size: (usize, usize),
        mut choose: impl FnMut(&Panel) -> Option<usize>,
    ) -> Scope {
        if self.closed {
            return Scope::Deny;
        }
        // The panel itself shows the call, so nothing above it can scroll away.
        let choose = |panel: &Panel| {
            choose(&Panel {
                body: call_body(&request.call, panel, size),
                title: panel.title.clone(),
                items: panel.items.clone(),
                typed: panel.typed,
            })
        };
        let id = self.id.clone();
        let reviewer = self
            .reviewer
            .get_or_insert_with(|| Box::new(Session::new(&id)));
        if reviewer.handle.is_none() {
            reviewer.handle = Some(request.handle.clone());
        }
        let followed = reviewer.reconnect();
        // Only decisions and the running operation matter here.
        reviewer.transcript.clear();
        if followed.is_err() {
            return Scope::Deny;
        }
        match reviewer.review_and_decide(request.decision.clone(), &request.review, size, choose) {
            Ok((scope, _)) => scope,
            Err(_) => Scope::Deny,
        }
    }
}

/// A call as its panel shows it: every character visible, and never cut
/// without saying how much is left out. With its title, its choices and the
/// status line, the panel fits on the screen.
fn call_body(call: &str, panel: &Panel, (width, height): (usize, usize)) -> String {
    let text = visible(call);
    let screen = |s: &str| terminal::wrap(s, width).len();
    // A typed panel has one more row, where the entry is shown.
    let around = 1 + screen(&panel.title) + panel.items.len() + 1 + usize::from(panel.typed);
    let Some(rows) = preview(std::slice::from_ref(&text), width.saturating_sub(2).max(20)) else {
        return "This call cannot be shown on this screen. Deny unless you trust it.".into();
    };
    let room = height.saturating_sub(around).max(2);
    if rows.len() <= room {
        return text;
    }
    let notice = |hidden: usize| {
        format!(
            "… {hidden} more characters are not shown. Deny unless you trust the whole command."
        )
    };
    let total = text.chars().count();
    let shown = &rows[..room.saturating_sub(screen(&notice(total))).max(1)];
    let hidden = total - shown.iter().map(|r| r.chars().count()).sum::<usize>();
    format!("{}\n{}", shown.join("\n"), notice(hidden))
}

fn preview(lines: &[String], width: usize) -> Option<Vec<String>> {
    let mut rows = vec![];
    for raw in lines {
        for line in raw.split('\n') {
            let (prefix, mut body) = line.strip_prefix("│ ").map_or(("", line), |s| ("│ ", s));
            let limit = width - terminal::visible_width(prefix);
            let mut row = prefix.to_owned();
            let mut used = 0;
            while !body.is_empty() {
                // Find the boundary before escaping joiners, then measure the displayed text.
                let end = terminal::horizontal(body, 0, true);
                let bytes = body.char_indices().nth(end).map_or(body.len(), |(i, _)| i);
                let (glyph, rest) = body.split_at(bytes);
                body = rest;
                let glyph = visible(glyph);
                let cells = terminal::visible_width(&glyph);
                if cells > limit {
                    return None;
                }
                if used + cells > limit {
                    rows.push(row);
                    row = prefix.to_owned();
                    used = 0;
                }
                row.push_str(&glyph);
                used += cells;
            }
            rows.push(row);
        }
    }
    (!rows.is_empty()).then_some(rows)
}
/// Parse only package arguments. Ordinary prompts never enter this parser.
fn package(cmd: &str, args: &str, choose: &mut impl FnMut(&Panel) -> Option<usize>) -> Action {
    let mut fields = vec![];
    let mut buf = String::new();
    let mut quote = None;
    let mut started = false;
    let mut chars = args.chars();
    while let Some(ch) = chars.next() {
        if quote == Some(ch) {
            quote = None;
            continue;
        }
        if quote.is_none() && ch.is_ascii_whitespace() {
            if started {
                fields.push(std::mem::take(&mut buf));
                started = false
            }
            continue;
        }
        started = true;
        if quote.is_none() && matches!(ch, '\'' | '"') {
            quote = Some(ch)
        } else if ch == '\\' && quote != Some('\'') {
            let Some(next) = chars.next() else {
                return Action::Notice("Invalid package command: No escaped character".into());
            };
            if quote.is_some() && !matches!(next, '"' | '\\') {
                buf.push(ch)
            }
            buf.push(next)
        } else {
            buf.push(ch)
        }
    }
    if quote.is_some() {
        return Action::Notice("Invalid package command: No closing quotation".into());
    }
    if started {
        fields.push(buf)
    }
    let local = fields.iter().any(|x| x == "--local");
    fields.retain(|x| x != "--local");
    match cmd {
        "packages" if !fields.is_empty() => {
            return Action::Notice("Usage: /packages [--local]".into());
        }
        "install" | "remove" if fields.len() != 1 => {
            return Action::Notice(format!("Usage: /{cmd} <source> [--local]"));
        }
        "update" if fields.len() > 1 => {
            return Action::Notice("Usage: /update [source] [--local]".into());
        }
        _ => {}
    }
    let source = fields.pop();
    if cmd != "packages" {
        let target = source.as_deref().unwrap_or(if local {
            "all project packages"
        } else {
            "all global packages"
        });
        let title = format!(
            "{}{} {}?",
            cmd[..1].to_uppercase(),
            &cmd[1..],
            visible(target)
        );
        if choose(&Panel::typed(&title, &["Confirm", "Cancel"])) != Some(0) {
            return Action::Notice(format!("Package {cmd} cancelled."));
        }
    }
    Action::Package {
        command: cmd.into(),
        source,
        local,
    }
}

impl Session {
    fn exit(&mut self) -> Action {
        self.closed = true;
        self.pending.clear();
        Action::Exit
    }

    pub fn startup_resume(&mut self, choose: impl FnMut(&Panel) -> Option<usize>) -> Action {
        match self.resolve(Action::Local("/resume".into()), choose) {
            selected @ Action::Resume(_) => selected,
            Action::Notice(message) => {
                self.transcript.push(message);
                self.exit()
            }
            _ => self.exit(),
        }
    }

    /// Setup answers are data only. They never become policy grants.
    pub fn setup(
        &self,
        origin: &str,
        title: &str,
        choices: &[String],
        mut choose: impl FnMut(&Panel) -> Option<usize>,
    ) -> Option<String> {
        if self.closed || self.detached || self.id != origin || choices.is_empty() {
            return None;
        }
        let mut panel = Panel::typed(&visible(title), choices);
        if panel
            .items
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            != panel.items.len()
        {
            for (i, label) in panel.items.iter_mut().enumerate() {
                *label = format!("{}: {label}", i + 1)
            }
        }
        choose(&panel).and_then(|i| choices.get(i)).cloned()
    }

    /// Publish only a fully read replacement. Refill scoped catalogs after success.
    pub fn rebind(
        &mut self,
        owner: &contracts::Owner,
        key: contracts::SessionKey,
    ) -> Result<(), contracts::Error> {
        if self.closed || self.active.is_some() || self.compacting {
            return Err(contracts::Error::Invalid);
        }
        let mut next = Self::resume(owner, key)?;
        next.motion_off = self.motion_off;
        next.editor.history = std::mem::take(&mut self.editor.history);
        *self = next;
        Ok(())
    }
}

#[cfg(test)]
mod bots_panel_tests {
    use super::*;
    use serde_json::{Value, json};

    fn session() -> Session {
        let mut s = Session::new("parent");
        let send = json!({"action":"send","input":{"session":"home"},"prompt":"Message for Atlas"});
        let menu = json!({
            "panel":true,"label":"Atlas · Ready","title":"Bots · Atlas","body":"status",
            "choices":[
                {"label":"Open Home","title":"Home · Atlas","body":"a\nb\u{001b}[2J","choices":[
                    {"label":"Send message","request":send}
                ]},
                {"label":"Delete","confirm":"Delete Atlas?","request":{"action":"delete"}}
            ]
        });
        let rename = json!({"action":"rename","input":{"id":"atlas"},"prompt":"New name"});
        for (label, request) in [("hidden metadata", menu), ("Rename Atlas", rename)] {
            s.bot_settings.push(Setting {
                label: label.into(),
                request: Some(request.to_string()),
                confirm: None,
            });
        }
        s
    }

    #[test]
    fn bot_paste_is_data_even_during_an_active_main_turn() {
        let mut s = session();
        s.active = Some("working".into());
        s.replace("parent draft");
        let mut picks = [0, 0, 0, 0].into_iter();
        assert_eq!(s.run("/bots", |_| picks.next()), Action::None);
        assert!(s.rows(80, 8)[0].contains("Message for Atlas"));
        let paste = "/exit\nhello";
        assert_eq!(s.input(Event::Paste(paste.into())), Action::None);
        assert_eq!(s.draft(), "parent draft");
        let Action::Bot(request) = s.input(Event::Key("\r".into())) else {
            panic!("message did not return to the bot");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap(),
            json!({"action":"send","input":{"session":"home"},"prompt":"Message for Atlas","text":paste})
        );
        assert_eq!(s.transcript, ["/bots"]);
        assert_eq!(s.editor.history, ["/bots"]);
        assert_eq!(s.draft(), "parent draft");
        assert_eq!(s.active.as_deref(), Some("working"));
    }

    #[test]
    fn canonical_bot_paste_uses_only_the_field_editor() {
        let mut s = session();
        s.replace("parent draft");
        let mut picks = [0, 0, 0, 0].into_iter();
        assert_eq!(s.run("/bots", |_| picks.next()), Action::None);
        let mut input = &b"\x1b[200~bot\n/exit\x1b[201~\n"[..];
        let mut output = vec![];
        let text = s.read_command(&mut input, &mut output).unwrap().unwrap();
        assert_eq!(text, "bot\n/exit");
        assert!(
            String::from_utf8(output)
                .unwrap()
                .contains("Message for Atlas")
        );
        let Action::Bot(request) = s.run(&text, |_| panic!()) else {
            panic!("canonical bot submission became an ordinary prompt");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap()["text"],
            text
        );
        assert_eq!(s.draft(), "parent draft");
        assert_eq!(s.transcript, ["/bots"]);
    }

    #[test]
    fn cancelled_setting_drops_private_undo_and_kill_history() {
        let mut s = session();
        let open = |s: &mut Session| {
            let mut picks = [1, 0].into_iter();
            assert_eq!(
                s.run("/bots", |panel| {
                    if panel.title == "Bots · Settings" {
                        assert_eq!(panel.items, ["Rename Atlas", "Back"]);
                    }
                    picks.next()
                }),
                Action::None
            );
        };
        open(&mut s);
        for k in ["private", "\x15", "\x03"] {
            assert_eq!(s.input(Event::Key(k.into())), Action::None);
        }
        assert!(s.rows(80, 8)[0].starts_with("waing>"));
        assert!(s.editor.kills.is_empty() && s.editor.undo.is_empty());
        open(&mut s);
        for k in ["\x19", "\x1f"] {
            assert_eq!(s.input(Event::Key(k.into())), Action::None);
        }
        assert!(!s.rows(80, 8)[0].contains("private"));
        let Action::Bot(request) = s.run("/exit", |_| panic!()) else {
            panic!("submitted field became a main-chat command");
        };
        assert_eq!(
            serde_json::from_str::<Value>(&request).unwrap()["text"],
            "/exit"
        );
        assert_eq!(s.transcript, ["/bots", "/bots"]);
    }

    #[test]
    fn nested_back_and_cancel_choose_no_action_and_escape_transcript_controls() {
        let mut s = session();
        let mut path = [
            ("Bots", 0),
            ("Bots · List", 0),
            ("Bots · Atlas", 0),
            ("Home · Atlas", 1),
            ("Bots · Atlas", 1),
            ("Delete Atlas?", 1),
        ]
        .into_iter();
        let action = s.run("/bots", |panel| {
            let (title, i) = path.next().unwrap();
            assert_eq!(panel.title, title);
            if title == "Bots · List" {
                assert_eq!(panel.items, ["Atlas · Ready", "Back"]);
            }
            if title == "Home · Atlas" {
                assert_eq!(panel.body, "a\nb\\u001b[2J");
                assert_eq!(panel.items[i], "Back");
            }
            Some(i)
        });
        assert!(path.next().is_none());
        assert_eq!(action, Action::None);
    }
}

#[cfg(test)]
mod model_picker_cases {
    use super::*;

    fn local_models() -> Session {
        let mut session = Session::new("model-picker");
        session.models = vec!["local/alpha".into(), "local/beta".into()];
        session.model = "local/alpha".into();
        session.model_names = vec![
            ("local/alpha".into(), "Tree One".into()),
            ("local/beta".into(), "Tree Two".into()),
            ("remote/hidden".into(), "Tree Hidden".into()),
        ];
        session
    }

    #[test]
    fn plural_model_switches_share_the_busy_guard_but_listing_remains_available() {
        let mut session = local_models();
        session.active = Some("turn".into());
        assert_eq!(
            session.run("/models next", |_| panic!()),
            Action::Notice("session command unavailable while turn is active".into())
        );
        assert_eq!(
            session.run("/models", |_| panic!()),
            Action::Notice("local/alpha (current)\nlocal/beta".into())
        );
        session.active = None;
        session.compacting = true;
        assert_eq!(
            session.run("/models Tree Two", |_| panic!()),
            Action::Notice("session command unavailable while compaction is active".into())
        );
        session.compacting = false;
        assert_eq!(
            session.run("/models Tree Two", |_| panic!()),
            Action::Model("local/beta".into())
        );
    }

    #[test]
    fn models_lists_only_filtered_locally_offered_models() {
        let mut session = local_models();
        assert_eq!(session.run("/models tree", |_| panic!()),
            Action::Notice("local/alpha (current)\nlocal/beta".into()));
        assert_eq!(session.run("/models hidden", |_| panic!()), Action::Notice(
            "No models available. Configure WAING_WORKER_LLM_MODEL or models.json.".into()));
    }

    #[test]
    fn exact_model_name_selects_directly_but_an_ambiguous_query_uses_the_picker() {
        let mut session = local_models();
        assert_eq!(session.run("/model TREE ONE", |_| panic!()), Action::Model("local/alpha".into()));
        assert_eq!(session.run("/model tree", |panel| {
            assert_eq!(panel.title, "Select model:");
            assert_eq!(panel.items, ["local/alpha (current)", "local/beta"]);
            Some(1)
        }), Action::Model("local/beta".into()));
    }
}

#[test]
fn editor_cursor_follows_the_actual_prompt_width() {
    let mut session = Session::new("test");
    session.replace("abc");
    let rows = session.rows(80, 4);
    assert!(rows[0].contains("\x1b[7m \x1b[27m"));
    let rows = session.rows(12, 4);
    assert_eq!(rows.len(), 1);
    assert!(rows[0].starts_with("waing> abc"));
}
