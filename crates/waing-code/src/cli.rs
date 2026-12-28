//! Command routing. argv excludes the executable name.
use crate::{contracts::*, r#loop::Callbacks, runtime};

#[derive(Debug, PartialEq, Eq)]
pub enum Bots {
    Home,
    List,
    Create,
    Update,
    Delete,
    Settings,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Package<'a> {
    Reserve,
    Status(&'a str),
    Abandon(&'a str),
    Install(&'a str),
    Remove(&'a str),
    Update(Option<&'a str>),
    List,
    Config,
    Add(&'a str),
    Drop(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Inspection<'a> {
    Status(&'a str),
    Peek(&'a str),
}

#[derive(Debug, PartialEq, Eq)]
pub enum Mode {
    Print,
    Json,
    Rpc,
    Interactive,
    Plain,
}

#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct Options<'a> {
    pub cwd: Option<&'a str>,
    pub offline: bool,
    pub trust: Option<bool>,
    pub allowed: Option<Vec<&'a str>>,
    pub excluded: Vec<&'a str>,
    pub additional: Vec<&'a str>,
    /// Remaining startup arguments in occurrence order for the session owner.
    pub flags: Vec<(&'a str, Option<&'a str>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Request<'a> {
    Initialize,
    Enroll(&'a str),
    Bots(Bots, bool),
    BotOrchestration(Vec<&'a str>),
    #[cfg(unix)]
    Orchestration(Vec<&'a str>),
    BotChat(&'a str, Option<&'a str>),
    BotService(&'a str),
    Package {
        action: Package<'a>,
        options: Options<'a>,
        local: bool,
        json: bool,
    },
    Coordination(Inspection<'a>, bool),
    Export(&'a str, Option<&'a str>),
    /// Record that the turns cut off in this chat file were looked at, with
    /// an optional note: every word after the chat, joined by one space.
    Resolve(&'a str, Option<String>),
    Providers(Options<'a>),
    Models(Options<'a>),
    Launch(Mode, String, Options<'a>),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Exit {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}
/// Submit one text prompt to the caller's admitted session. The caller owns
/// startup, operation identity, configured callbacks and receipt rendering.
pub fn execute(
    handle: &Handle,
    epoch: u64,
    operation: OperationId,
    prompt: String,
    callbacks: &dyn Callbacks,
) -> Result<Receipt, Error> {
    runtime::execute(
        handle,
        epoch,
        TurnRequest {
            operation,
            turn: Turn::Prompt {
                text: prompt,
                images: vec![],
            },
        },
        None,
        callbacks,
    )
}

fn output(stdout: String) -> Exit {
    Exit {
        code: 0,
        stdout,
        stderr: String::new(),
    }
}

fn usage(message: &str) -> Exit {
    Exit {
        code: 2,
        stdout: String::new(),
        stderr: format!("waing: error: {message}\n"),
    }
}

/// Only Launch requests require application startup. Dispatch receives the
/// selected action once and owns its output, status and any effects.
pub fn main<'a>(
    argv: &[&'a str],
    version: &str,
    dispatch: impl FnOnce(Request<'a>) -> Exit,
) -> Exit {
    match parse(argv, version) {
        Ok(request) => dispatch(request),
        Err(exit) => exit,
    }
}

/// Process a buffered --plain stdin stream, stopping at the first exit line.
pub fn plain(input: &str, mut turn: impl FnMut(&str) -> Exit) -> Exit {
    let mut result = output(String::new());
    let mut lines = input.lines();
    loop {
        result.stdout.push_str("waing> ");
        match lines.next().map(str::trim) {
            None | Some("/exit" | "/quit" | "exit" | "quit") => return result,
            Some("") => continue,
            Some(text) => {
                let reply = turn(text);
                result.stdout.push_str(&reply.stdout);
                result.stderr.push_str(&reply.stderr);
                if reply.code != 0 {
                    result.code = reply.code;
                    return result;
                }
            }
        }
    }
}

type Parsed<'a> = Result<Request<'a>, Exit>;

fn parse<'a>(args: &[&'a str], version: &str) -> Parsed<'a> {
    match args {
        ["package-enroll", "--cwd", dir] if !dir.is_empty() && !dir.starts_with('-') => {
            Ok(Request::Enroll(dir))
        }
        ["package-enroll", ..] => Err(usage("package-enroll requires --cwd DIR")),
        ["package-init"] => Ok(Request::Initialize),
        ["package-init", ..] => Err(usage("package-init takes no arguments")),
        ["bots", "orchestration", tail @ ..] => Ok(Request::BotOrchestration(tail.to_vec())),
        ["bots", "service", action @ ("start" | "stop" | "status" | "logs" | "remove")] =>
            Ok(Request::BotService(action)),
        ["bots", "service", ..] => Err(usage("usage: waing bots service start|stop|status|logs|remove")),
        ["bots", "chat", name] if valid_chat_arg(name) => Ok(Request::BotChat(name, None)),
        ["bots", "chat", name, "--approve", "--provider", "openai", "--model", model]
            if valid_chat_arg(name) && valid_chat_arg(model) => Ok(Request::BotChat(name, Some(model))),
        ["bots", "chat", ..] => Err(usage("usage: waing bots chat NAME [--approve --provider openai --model MODEL]")),
        ["bots"] => Ok(Request::Bots(Bots::Home, false)),
        ["bots", "--action", tail @ ..] => {
            let (action, json) = match tail {
                [a] => (*a, false),
                [a, "--json"] => (*a, true),
                _ => return Err(bots_usage()),
            };
            let kind = match action {
                "list" | "bots.list" => Bots::List,
                "bots.create" => Bots::Create,
                "bots.update" => Bots::Update,
                "bots.delete" => Bots::Delete,
                "settings.update" => Bots::Settings,
                _ => return Err(bots_usage()),
            };
            Ok(Request::Bots(kind, json))
        }
        #[cfg(unix)]
        ["orchestration", tail @ ..] => Ok(Request::Orchestration(tail.to_vec())),
        ["coordination", tail @ ..] => inspection(tail),
        [
            verb @ ("package-id" | "package-status" | "package-abandon" | "install" | "update"
            | "remove" | "list" | "config"),
            tail @ ..,
        ] => package(verb, tail),
        _ => launch(args, version),
    }
}

struct Args<'a, 'b>(&'b [&'a str]);
impl<'a> Args<'a, '_> {
    fn next(&mut self) -> Option<&'a str> {
        let (first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn value(&mut self, attached: Option<&'a str>) -> Result<&'a str, Exit> {
        attached
            .or_else(|| self.next().filter(|s| !is_flag(s)))
            .ok_or_else(|| usage("expected one argument"))
    }
}

fn is_flag(s: &str) -> bool {
    s.starts_with('-') && s != "-" && s.parse::<f64>().is_err()
}

fn split(s: &str) -> (&str, Option<&str>) {
    if is_flag(s)
        && let Some((k, v)) = s.split_once('=')
    {
        (k, Some(v))
    } else {
        (s, None)
    }
}

// coordination_runtime/cli.py:12-22 uses a separate argparse parser before
// bootstrap. Only a complete status or peek request may reach the store.
fn inspection<'a>(args: &[&'a str]) -> Parsed<'a> {
    const PROGRAM: &str = "waing coordination";
    const ROOT: &str = "[-h] {status,peek} ...";
    let error = |command: &str, syntax: &str, message: &str| Exit {
        code: 2,
        stdout: String::new(),
        stderr: format!("usage: {command} {syntax}\n{command}: error: {message}\n"),
    };
    let root_error = |message: &str| error(PROGRAM, ROOT, message);
    let long = |key: &str, option: &str| key.starts_with("--") && key.len() > 2 && option.starts_with(key);
    // argparse accepts a short help cluster, but an explicit value is
    // diagnosed immediately, even before a later subparser help request.
    let help = |arg: &str| {
        let (key, value) = split(arg);
        if key == "-h" || long(key, "--help") {
            match value {
                Some(value) => Err(format!("argument -h/--help: ignored explicit argument '{value}'")),
                None => Ok(true),
            }
        } else {
            Ok(arg.starts_with("-h"))
        }
    };
    // Python 3.13 argparse uses Unicode 15.1 decimal digits for \d.
    // Each block is ten digits. Generate its start with
    // [n for n in range(0x110000) if unicodedata.decimal(chr(n), -1) == 0].
    fn decimal(c: char) -> bool {
        const ZEROES: &[u32] = &[
            0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66,
            0xbe6, 0xc66, 0xce6, 0xd66, 0xde6, 0xe50, 0xed0, 0xf20, 0x1040,
            0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90, 0x1b50, 0x1bb0,
            0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0,
            0xff10, 0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450,
            0x114d0, 0x11650, 0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0,
            0x11f50, 0x16a60, 0x16ac0, 0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6,
            0x1e140, 0x1e2f0, 0x1e4f0, 0x1e950, 0x1fbf0,
        ];
        let n = c as u32;
        let end = ZEROES.partition_point(|&zero| zero <= n);
        end > 0 && n - ZEROES[end - 1] < 10
    }
    // argparse's negative number matcher accepts -digits and -digits*.digits,
    // while the general CLI float parser also accepts -inf, -NaN and -1e3.
    fn positional(arg: &str) -> bool {
        let Some(number) = arg.strip_prefix('-') else { return true };
        if number.is_empty() || arg.contains(' ') {
            return true;
        }
        let digits = |s: &str| s.chars().all(decimal);
        match number.split_once('.') {
            Some((whole, fraction)) => digits(whole) && !fraction.is_empty() && digits(fraction),
            None => digits(number),
        }
    }

    // The root parser consumes its own option terminator. The next
    // token is the action verbatim. Its subparser starts with fresh options.
    let mut args = Args(args);
    let mut unknown = Vec::new();
    let action = loop {
        match args.next() {
            Some("--") => break args.next(),
            Some(arg) if help(arg).map_err(|message| root_error(&message))? => {
                return Err(output(format!(
                    "usage: {PROGRAM} {ROOT}\n\npositional arguments:\n  {{status,peek}}\n\noptions:\n  -h, --help     show this help message and exit\n"
                )));
            }
            Some(arg) if positional(arg) => break Some(arg),
            Some(arg) => unknown.push(arg),
            None => break None,
        }
    };
    let (action, flag, metavar) = match action {
        Some("status") => ("status", "--run", "RUN"),
        Some("peek") => ("peek", "--worker", "WORKER"),
        Some(arg) => return Err(root_error(&format!(
            "argument action: invalid choice: '{arg}' (choose from status, peek)"
        ))),
        None => return Err(root_error("the following arguments are required: action")),
    };
    let command = format!("{PROGRAM} {action}");
    let syntax = format!("[-h] {flag} {metavar} [--json]");
    let problem = |message: &str| error(&command, &syntax, message);
    let mut id = None;
    let mut json = false;
    while let Some(arg) = args.next() {
        let (key, attached) = split(arg);
        if key == "--" {
            unknown.push(arg);
            unknown.extend_from_slice(args.0);
            break;
        } else if long(key, flag) {
            id = Some(attached.or_else(|| args.next().filter(|arg| positional(arg))).ok_or_else(|| {
                problem(&format!("argument {flag}: expected one argument"))
            })?);
        } else if help(arg).map_err(|message| problem(&message))? {
            let width = 10.max(flag.len() + 1 + metavar.len());
            return Err(output(format!(
                "usage: {command} {syntax}\n\noptions:\n  {:width$}  show this help message and exit\n  {flag} {metavar}\n  --json\n",
                "-h, --help"
            )));
        } else if long(key, "--json") {
            if let Some(value) = attached {
                return Err(problem(&format!("argument --json: ignored explicit argument '{value}'")));
            }
            json = true;
        } else {
            unknown.push(arg);
        }
    }
    let id = id.ok_or_else(|| problem(&format!("the following arguments are required: {flag}")))?;
    if !unknown.is_empty() {
        return Err(root_error(&format!("unrecognized arguments: {}", unknown.join(" "))));
    }
    Ok(Request::Coordination(
        if action == "status" { Inspection::Status(id) } else { Inspection::Peek(id) },
        json,
    ))
}

fn set_group<T: PartialEq>(group: &mut Option<T>, value: T) -> Result<(), Exit> {
    if group.as_ref().is_some_and(|old| old != &value) {
        return Err(usage("mutually exclusive options"));
    }
    *group = Some(value);
    Ok(())
}

fn package<'a>(verb: &str, args: &[&'a str]) -> Parsed<'a> {
    let mut args = Args(args);
    let mut opts = Options::default();
    let (mut local, mut json) = (false, false);
    let mut source = None;
    let mut edit = None;
    while let Some(arg) = args.next() {
        match split(arg) {
            ("--cwd", v) => opts.cwd = Some(args.value(v)?),
            ("--offline", None) => opts.offline = true,
            ("--local", None) => local = true,
            ("--approve" | "-a", None) => set_group(&mut opts.trust, true)?,
            ("--no-approve" | "-na", None) => set_group(&mut opts.trust, false)?,
            ("--json", None) if matches!(verb, "list" | "package-status") && !json => json = true,
            ("--operation-id", v) if opts.flags.is_empty() => {
                let id = args.value(v)?;
                if !crate::package_api::Service::valid_id(id) {
                    return Err(usage("invalid operation id"));
                }
                opts.flags.push(("--operation-id", Some(id)));
            }
            (key @ ("--add" | "--remove"), v) if verb == "config" => {
                set_group(&mut edit, key)?;
                source = Some(args.value(v)?)
            }
            _ if !is_flag(arg)
                && source.is_none()
                && matches!(
                    verb,
                    "install" | "remove" | "update" | "package-status" | "package-abandon"
                ) =>
            {
                source = Some(arg)
            }
            _ => return Err(usage("invalid package argument")),
        }
    }
    if source.is_some_and(|s| s.trim().is_empty()) {
        return Err(usage("missing package source"));
    }
    let action = match (verb, source) {
        ("package-id", None) => Package::Reserve,
        ("package-status", Some(id)) if crate::package_api::Service::valid_id(id) => {
            Package::Status(id)
        }
        ("package-abandon", Some(id)) if crate::package_api::Service::valid_id(id) => {
            Package::Abandon(id)
        }
        ("install", Some(s)) => Package::Install(s),
        ("remove", Some(s)) => Package::Remove(s),
        ("update", s) => Package::Update(s),
        ("list", _) => Package::List,
        ("config", None) => Package::Config,
        ("config", Some(s)) if edit == Some("--add") => Package::Add(s),
        ("config", Some(s)) => Package::Drop(s),
        _ => return Err(usage("missing package source")),
    };
    if !opts.flags.is_empty()
        && matches!(
            action,
            Package::Reserve
                | Package::Status(_)
                | Package::Abandon(_)
                | Package::Config
                | Package::List
        )
    {
        return Err(usage("operation id requires a mutation"));
    }
    Ok(Request::Package {
        action,
        options: opts,
        local,
        json,
    })
}

fn csv<'a>(values: &mut Vec<&'a str>, s: &'a str) {
    for item in s.split(',').map(str::trim) {
        if !item.is_empty() && !values.contains(&item) {
            values.push(item)
        }
    }
}

// Core help from the frozen parser, rendered for an 80-column terminal.
const HELP: &str = r#"usage: waing [-h] [--version] [--cwd CWD] [--dotenv DOTENV]
                 [--provider PROVIDER] [--model MODEL] [--models MODELS]
                 [--thinking THINKING] [--list-models] [--verbose-models]
                 [--list-providers] [--temperature TEMPERATURE]
                 [--top-p TOP_P] [--max-tokens MAX_TOKENS]
                 [--timeout-seconds TIMEOUT_SECONDS]
                 [--provider-sort PROVIDER_SORT] [--stop STOP] [-t NAMES]
                 [-nt] [-xt NAMES] [--mcp] [--research] [--extension PATH]
                 [--skill PATH] [--prompt-template PATH] [--theme PATH]
                 [--offline] [--image PATH] [-c | -r |
                 --session SESSION_TARGET | --no-session] [-a | -na] [--tui]
                 [--mode {interactive,print,json,rpc} | --plain]
                 [--export EXPORT] [--resolve-interrupted CHAT]
                 [--event-trace EVENT_TRACE]
                 [--conversation-log CONVERSATION_LOG]
                 [prompt ...]

Run the Waing terminal coding agent

positional arguments:
  prompt                Prompt to run. If omitted, starts the interactive TUI.

options:
  -h, --help            Show this help message and exit
  --version             Show the installed version and exit
  --cwd CWD             Working directory for tools
  --dotenv DOTENV       Use only OPENAI_API_KEY from this explicit file for
                        the selected built-in OpenAI model. No file discovery.
  --provider PROVIDER   Provider name for --model resolution
  --model MODEL         Model pattern or ID, including optional "provider/id"
                        form
  --models MODELS       Comma-separated model patterns for scoped cycling
  --thinking THINKING   Set thinking level: off, minimal, low, medium, high,
                        xhigh, max
  --list-models         List available provider/model IDs and exit
  --verbose-models      Show model metadata with --list-models and provider
                        links with --list-providers
  --list-providers      List available providers and exit
  --temperature TEMPERATURE
                        Override generation temperature
  --top-p TOP_P         Override nucleus sampling top_p
  --max-tokens MAX_TOKENS
                        Override generation max tokens
  --timeout-seconds TIMEOUT_SECONDS
                        Override provider request timeout
  --provider-sort PROVIDER_SORT
                        Override provider routing sort preference where
                        supported
  --stop STOP           Comma-separated or JSON-array stop sequences
  -t, --tools NAMES     Comma-separated tool allowlist; may be repeated
  -nt, --no-tools       Disable all tools unless --tools supplies an explicit
                        allowlist
  -xt, --exclude-tools NAMES
                        Comma-separated tools to subtract from the active set;
                        may be repeated
  --mcp                 Add MCP to the otherwise active tool set; requires
                        waing-mcp-adapter
  --research            Add an installed optional evidence tool to the active
                        set; does not install, search, connect, or modify
                        configuration
  --extension PATH      Load an operator-authorized extension path; may be
                        repeated
  --skill PATH          Load an operator-authorized skill path; may be
                        repeated
  --prompt-template PATH
                        Load an operator-authorized prompt-template path; may
                        be repeated
  --theme PATH          Load an operator-authorized theme path; may be
                        repeated
  --offline             Disable startup network refreshes and network package
                        acquisition
  --image PATH          Attach an operator-selected image path; may be
                        repeated
  -c, --continue        Continue the most recent session for --cwd
  -r, --resume          Browse and select a previous session
  --session SESSION_TARGET
                        Open a session path or ID
  --no-session          Run without session persistence
  -a, --approve         Allow sending prompts to the selected live provider
  -na, --no-approve     Do not load project-local configuration or executable
                        resources
  --tui                 Render live agent events with the ported differential
                        TUI
  --mode {interactive,print,json,rpc}
                        Select interactive, final-text, JSON Lines, or RPC
                        transport
  --plain               Compatibility alias for the interactive stdin loop;
                        planned for removal in 3.0
  --export EXPORT       Export a session JSONL file to standalone HTML and
                        exit
  --resolve-interrupted CHAT
                        Record that you checked the turns that were cut off
                        in a session JSONL file, with an optional note, and
                        exit
  --event-trace EVENT_TRACE
                        Write a sanitized evaluation lifecycle JSONL trace
  --conversation-log CONVERSATION_LOG
                        Write an authorized, secret-redacted turn transcript
"#;

fn valid_chat_arg(value: &str) -> bool {
    !value.trim().is_empty() && !value.starts_with('-') && !value.chars().any(char::is_control)
}

fn bots_usage() -> Exit {
    Exit{code:2,stdout:String::new(),stderr:"usage: waing bots [--action {list,bots.list,bots.create,bots.update,bots.delete,settings.update} [--json]]\n".into()}
}

fn expand(path: &str) -> std::path::PathBuf {
    let path = std::path::Path::new(path);
    if let Ok(rest) = path.strip_prefix("~")
        && let Some(home) = std::env::home_dir()
    {
        return home.join(rest);
    }
    path.to_owned()
}

fn validate_paths(opts: &Options<'_>) -> Result<(), Exit> {
    let mut cwd = expand(opts.cwd.unwrap_or("."));
    if cwd.is_relative() {
        if let Some(base) = std::env::var("INIT_CWD").ok().filter(|s| {
            !s.is_empty() && std::env::var_os("npm_lifecycle_event").is_some_and(|v| !v.is_empty())
        }) {
            cwd = expand(&base).join(cwd)
        }
        cwd = std::path::absolute(&cwd).unwrap_or(cwd)
    }
    if !cwd.is_dir() {
        let reason = if cwd.exists() {
            "is not a directory"
        } else {
            "does not exist"
        };
        return Err(Exit {
            code: 1,
            stdout: String::new(),
            stderr: format!("Error: working directory {reason}: {}\n", cwd.display()),
        });
    }
    for key in [
        "--extension",
        "--skill",
        "--prompt-template",
        "--theme",
        "--image",
    ] {
        for (_, value) in opts.flags.iter().filter(|(k, _)| *k == key) {
            if let Some(value) = value {
                let path = cwd.join(expand(value));
                if !path.exists() {
                    return Err(usage(&format!(
                        "{} path does not exist: {}",
                        &key[2..],
                        path.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

// argparse retains only the last occurrence of each scalar setting.
// Keep the original ordered flags for the session owner.
fn validate_generation(options: &Options<'_>) -> Result<(), Exit> {
    for name in [
        "--temperature",
        "--top-p",
        "--timeout-seconds",
        "--max-tokens",
        "--stop",
    ] {
        let Some((_, Some(raw))) = options.flags.iter().rev().find(|(key, _)| *key == name) else {
            continue;
        };
        let value = raw.trim();
        if value.is_empty()
            || value.eq_ignore_ascii_case("none")
            || value.eq_ignore_ascii_case("null")
        {
            continue;
        }
        let number = || value.parse::<f64>().ok().filter(|v| v.is_finite());
        let valid = match name {
            "--temperature" => number().is_some_and(|v| (0.0..=2.0).contains(&v)),
            "--top-p" => number().is_some_and(|v| (0.0..=1.0).contains(&v)),
            "--timeout-seconds" => number().is_some_and(|v| v > 0.0),
            "--max-tokens" => value.parse::<u64>().is_ok_and(|n| n > 0),
            "--stop" if value.starts_with('[') => {
                serde_json::from_str::<Vec<String>>(value).is_ok()
            }
            _ => true,
        };
        if !valid {
            return Err(usage(&format!("invalid value for {name}")));
        }
    }
    Ok(())
}

fn launch<'a>(argv: &[&'a str], version: &str) -> Parsed<'a> {
    let mut args = Args(argv);
    let mut opts = Options::default();
    let mut prompt = Vec::new();
    let mut mode = None;
    let mut session = None;
    let mut export = None;
    let mut resolve = None;
    let (mut models, mut providers, mut help, mut show_version) = (false, false, false, false);
    let (mut mcp, mut research, mut no_tools) = (false, false, false);
    while let Some(arg) = args.next() {
        match split(arg) {
            ("--", None) => {
                prompt.extend_from_slice(args.0);
                break;
            }
            ("--version", None) => show_version = true,
            ("--help" | "-h", None) => help = true,
            ("--list-providers", None) => providers = true,
            ("--list-models", None) => models = true,
            ("--export", v) => export = Some(args.value(v)?),
            ("--resolve-interrupted", v) => resolve = Some(args.value(v)?),
            ("--cwd", v) => opts.cwd = Some(args.value(v)?),
            ("--offline", None) => opts.offline = true,
            ("--approve" | "-a", None) => set_group(&mut opts.trust, true)?,
            ("--no-approve" | "-na", None) => set_group(&mut opts.trust, false)?,
            ("--mode", v) => {
                let value = args.value(v)?;
                if mode == Some("plain")
                    || !matches!(value, "print" | "json" | "interactive" | "rpc")
                {
                    return Err(usage("invalid or conflicting mode"));
                }
                mode = Some(value)
            }
            ("--plain", None) => set_group(&mut mode, "plain")?,
            ("--session", v) => {
                set_group(&mut session, "--session")?;
                opts.flags.push(("--session", Some(args.value(v)?)))
            }
            (key @ ("--no-session" | "-r" | "--resume" | "-c" | "--continue"), None) => {
                let key = match key {
                    "-r" => "--resume",
                    "-c" => "--continue",
                    _ => key,
                };
                set_group(&mut session, key)?;
                opts.flags.push((key, None))
            }
            ("-t" | "--tools", v) => csv(opts.allowed.get_or_insert_with(Vec::new), args.value(v)?),
            ("-xt" | "--exclude-tools", v) => csv(&mut opts.excluded, args.value(v)?),
            ("--no-tools" | "-nt", None) => no_tools = true,
            ("--mcp", None) => mcp = true,
            ("--research", None) => research = true,
            (key @ ("--verbose-models" | "--tui"), None) => opts.flags.push((key, None)),
            (
                key @ ("--dotenv" | "--provider" | "--model" | "--models" | "--thinking"
                | "--temperature" | "--top-p" | "--max-tokens" | "--timeout-seconds"
                | "--provider-sort" | "--stop" | "--extension" | "--skill"
                | "--prompt-template" | "--theme" | "--image" | "--event-trace"
                | "--conversation-log"),
                v,
            ) => {
                let value = args.value(v)?;
                opts.flags.push((key, Some(value)))
            }
            _ if !is_flag(arg) => prompt.push(arg),
            _ => return Err(usage("unrecognized argument")),
        }
    }
    if show_version {
        return Err(output(format!("waing {version}\n")));
    }
    let core = export.is_some() || resolve.is_some() || providers || models;
    if !core {
        validate_paths(&opts)?
    }
    if help {
        return Err(output(HELP.into()));
    }
    if prompt.is_empty()
        && let Some(selected @ ("print" | "json")) = mode
    {
        return Err(usage(&format!("--mode {selected} requires a prompt")));
    }
    if export.is_some() && resolve.is_some() {
        return Err(usage(
            "--export and --resolve-interrupted cannot be used together",
        ));
    }
    if let Some(source) = export {
        return Ok(Request::Export(source, prompt.first().copied()));
    }
    if let Some(chat) = resolve {
        let note = (!prompt.is_empty()).then(|| prompt.join(" "));
        return Ok(Request::Resolve(chat, note));
    }
    if core {
        validate_paths(&opts)?
    }
    validate_generation(&opts)?;
    if session == Some("--resume") && (mode == Some("plain") || !prompt.is_empty()) {
        return Err(usage(
            "--resume requires interactive TUI mode without an initial prompt",
        ));
    }
    if no_tools {
        opts.allowed.get_or_insert_with(Vec::new);
    }
    for (enabled, name) in [(mcp, "mcp"), (research, "research")] {
        if enabled {
            if opts.excluded.contains(&name) {
                return Err(usage(&format!(
                    "--{name} cannot be combined with --exclude-tools {name}"
                )));
            }
            opts.additional.push(name);
            if let Some(names) = &mut opts.allowed {
                csv(names, name)
            }
        }
    }
    if providers {
        return Ok(Request::Providers(opts));
    }
    if models {
        return Ok(Request::Models(opts));
    }
    let mut text = prompt.join(" ").trim().to_owned();
    let mode = match mode {
        Some("rpc") => {
            text.clear();
            Mode::Rpc
        }
        Some("json") => Mode::Json,
        Some("print") => Mode::Print,
        _ if !text.is_empty() => Mode::Print,
        Some("plain") => Mode::Plain,
        _ => Mode::Interactive,
    };
    Ok(Request::Launch(mode, text, opts))
}
