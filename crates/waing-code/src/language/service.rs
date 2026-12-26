//! The `lsp` tool's work: configured servers, one client per server and
//! root, and the read actions with their results normalized as the Python
//! reference does (`language_services/tool.py`, `manager.py`, `config.py`,
//! `documents.py`). Positions the model gives and gets are zero-based lines
//! and UTF-16 offsets, whatever unit the server negotiated.
use super::{
    Client, Server,
    edits::{Action, Preview, find, keep},
    file_uri, select,
};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use std::{
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

/// Python `LanguageServiceLimits`: three servers, twenty seconds a request.
const MAX_ACTIVE: usize = 3;
const REQUEST: Duration = Duration::from_secs(20);
/// How long a server gets to answer `shutdown`, and again to exit, when the
/// chat ends.
const CLOSE: Duration = Duration::from_secs(1);
/// Python `max_inline_output_bytes`.
pub const MAX_INLINE: usize = 256 * 1024;

/// One entry of `languageServers` in the settings.
#[derive(Debug, Clone, PartialEq)]
pub struct ServerConfig {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    pub languages: Vec<String>,
    /// Lower-case suffix with its dot, and the language it means.
    pub extensions: Vec<(String, String)>,
    pub markers: Vec<String>,
    pub options: Value,
}

/// Python config.py:24-27,51-71: options go to a program the person
/// manages, so a key that looks like a credential refuses the entry.
fn sensitive(value: &Value, path: &str) -> Result<(), String> {
    const WORDS: [&str; 8] = [
        "token", "key", "secret", "password", "passwd", "auth", "cookie", "credential",
    ];
    match value {
        Value::Array(items) => items.iter().enumerate().try_for_each(|(index, item)| {
            let dotted = if path.is_empty() { index.to_string() } else { format!("{path}.{index}") };
            sensitive(item, &dotted)
        }),
        Value::Object(map) => map.iter().try_for_each(|(key, item)| {
            let dotted = if path.is_empty() { key.clone() } else { format!("{path}.{key}") };
            let lower = key.to_lowercase();
            if WORDS.iter().any(|word| lower.contains(word)) {
                return Err(format!(
                    "languageServers initializationOptions contains sensitive key '{dotted}'"
                ));
            }
            sensitive(item, &dotted)
        }),
        _ => Ok(()),
    }
}

fn nonblank(value: Option<&Value>, field: &str) -> Result<String, String> {
    let text = value.and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let text = text.ok_or(format!("languageServers {field} must be a non-blank string"))?;
    if text.contains('\0') {
        return Err(format!("languageServers {field} contains a NUL byte"));
    }
    Ok(text.trim().into())
}
fn strings(value: Option<&Value>) -> Option<Vec<&str>> {
    value?.as_array()?.iter().map(Value::as_str).collect()
}
fn unique(list: &[String]) -> bool {
    list.iter().enumerate().all(|(i, a)| !list[..i].contains(a))
}

/// Python `config.py:146-169`, one entry.
fn parse_one(raw: &Value, home: Option<&Path>) -> Result<ServerConfig, String> {
    let entry = raw.as_object().ok_or("languageServers entries must be objects")?;
    const KEYS: [&str; 7] = [
        "args", "command", "extensions", "initializationOptions", "languages", "name", "rootMarkers",
    ];
    let unknown: Vec<&str> = entry.keys().map(String::as_str).filter(|k| !KEYS.contains(k)).collect();
    if !unknown.is_empty() {
        return Err(format!("languageServers entry has unknown keys: {}", unknown.join(", ")));
    }
    let name = nonblank(entry.get("name"), "name")?;
    let mut command = nonblank(entry.get("command"), "command")?;
    if let (Some(rest), Some(home)) = (command.strip_prefix("~/"), home) {
        command = home.join(rest).to_string_lossy().into_owned();
    }
    if !Path::new(&command).is_absolute()
        && (command.contains('/') || command.chars().any(char::is_whitespace))
    {
        return Err("languageServers command must be one bare or absolute single executable".into());
    }
    let none = json!([]);
    let args = strings(Some(entry.get("args").unwrap_or(&none)))
        .filter(|args| args.iter().all(|a| !a.contains('\0')))
        .ok_or("languageServers args must be a string list")?;
    let languages: Vec<String> = strings(entry.get("languages"))
        .filter(|l| !l.is_empty() && l.iter().all(|s| !s.trim().is_empty()))
        .ok_or("languageServers languages must be a non-empty string list")?
        .iter()
        .map(|l| l.trim().to_owned())
        .collect();
    if !unique(&languages) {
        return Err("languageServers languages must not contain duplicates".into());
    }
    let table = entry.get("extensions").and_then(Value::as_object).filter(|t| !t.is_empty());
    let table = table.ok_or("languageServers extensions must be a non-empty object")?;
    let mut extensions: Vec<(String, String)> = Vec::new();
    for (suffix, language) in table {
        let suffix = nonblank(Some(&json!(suffix)), "extensions key")?.to_lowercase();
        if suffix.contains(['/', '\\']) || suffix == "." || suffix == ".." {
            return Err("languageServers extensions must be file suffixes".into());
        }
        let suffix = if suffix.starts_with('.') { suffix } else { format!(".{suffix}") };
        let language = language.as_str().filter(|l| languages.iter().any(|known| known == l));
        let language = language.ok_or("languageServers extensions must map to a declared language")?;
        if extensions.iter().any(|(known, _)| *known == suffix) {
            return Err("languageServers extensions normalize to a duplicate suffix".into());
        }
        extensions.push((suffix, language.into()));
    }
    let mut markers = Vec::new();
    for marker in strings(Some(entry.get("rootMarkers").unwrap_or(&none)))
        .ok_or("languageServers rootMarkers must be a string list")?
    {
        let marker = marker.trim();
        let path = Path::new(marker);
        if marker.is_empty()
            || path.is_absolute()
            || path.components().any(|c| c == Component::ParentDir)
            || marker.contains('\0')
        {
            return Err("languageServers rootMarkers must stay within the workspace".into());
        }
        markers.push(marker.to_owned());
    }
    if !unique(&markers) {
        return Err("languageServers rootMarkers must not contain duplicates".into());
    }
    let options = entry.get("initializationOptions").cloned().unwrap_or_else(|| json!({}));
    if !options.is_object() {
        return Err("languageServers initializationOptions must be a JSON object".into());
    }
    sensitive(&options, "")?;
    Ok(ServerConfig {
        name,
        command,
        args: args.into_iter().map(str::to_owned).collect(),
        languages,
        extensions,
        markers,
        options,
    })
}

/// The usable entries of `languageServers` and why each other one was left
/// out (Python `parse_language_server_entries`, `config.py:187-204`).
pub fn parse(raw: &Value, home: Option<&Path>) -> (Vec<ServerConfig>, Vec<String>) {
    let (mut configs, mut errors) = (Vec::<ServerConfig>::new(), vec![]);
    let entries = match raw {
        Value::Null => return (configs, errors),
        Value::Array(entries) => entries,
        _ => return (configs, vec!["languageServers must be a list".into()]),
    };
    for (index, entry) in entries.iter().enumerate() {
        let parsed = parse_one(entry, home).and_then(|config| {
            match configs.iter().any(|c| c.name == config.name) {
                true => Err(format!("languageServers contains duplicate name '{}'", config.name)),
                false => Ok(config),
            }
        });
        match parsed {
            Ok(config) => configs.push(config),
            Err(e) => errors.push(format!("Invalid languageServers[{index}]: {e}")),
        }
    }
    (configs, errors)
}

/// The person's servers with a trusted project's over them: a project's
/// entry takes the place of the person's of the same name, where that one
/// stood, and any other is added after (Python
/// `get_language_server_configs`, `settings_manager.py:868-881`). `project`
/// is None for a folder that is not trusted.
pub fn layered(personal: &Value, project: Option<&Value>, home: Option<&Path>) -> (Vec<ServerConfig>, Vec<String>) {
    let (mut ordered, mut errors) = parse(personal, home);
    let (added, more) = parse(project.unwrap_or(&Value::Null), home);
    for config in added {
        match ordered.iter().position(|known| known.name == config.name) {
            Some(index) => ordered[index] = config,
            None => ordered.push(config),
        }
    }
    errors.extend(more);
    (ordered, errors)
}

// ---------------------------------------------------------------- positions

fn units(c: char, encoding: &str) -> usize {
    match encoding {
        "utf-8" => c.len_utf8(),
        "utf-32" => 1,
        _ => c.len_utf16(),
    }
}
/// Python `documents.py:29-78`: a position in one unit, in the other.
pub(super) fn convert(text: &str, line: u64, character: u64, from: &str, to: &str) -> Result<u64, String> {
    let row = usize::try_from(line).ok().and_then(|n| text.split('\n').nth(n));
    let row = row.ok_or("document position line is out of range")?;
    let row = row.strip_suffix('\r').unwrap_or(row);
    let (mut consumed, mut out) = (0u64, 0u64);
    for c in row.chars() {
        if consumed == character {
            return Ok(out);
        }
        consumed += units(c, from) as u64;
        if character < consumed {
            return Err("document position is not on a character boundary".into());
        }
        out += units(c, to) as u64;
    }
    match consumed == character {
        true => Ok(out),
        false => Err("document position character is out of range".into()),
    }
}
fn whole(value: Option<&Value>) -> Option<u64> {
    value?.as_u64()
}
/// A server's range in the model's units, read against the file as it is
/// now; None when the file or the range cannot be used (`tool.py:166-184`).
fn range(path: &Path, value: Option<&Value>, encoding: &str) -> Option<Value> {
    let value = value?;
    let text = std::fs::read_to_string(path).ok()?;
    // Python's Path.read_text translates CRLF and lone CR to LF for ranges.
    let text = if text.contains('\r') {
        text.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        text
    };
    let mut ends = Map::new();
    for end in ["start", "end"] {
        let (line, character) = (whole(value[end].get("line"))?, whole(value[end].get("character"))?);
        let character = convert(&text, line, character, encoding, "utf-16").ok()?;
        ends.insert(end.into(), json!({"line": line, "character": character}));
    }
    Some(Value::Object(ends))
}

// -------------------------------------------------------------------- paths

/// `path` without `.` and `..`, as Python's `Path.resolve()` leaves a path
/// that does not exist.
fn lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => (),
            other => out.push(other),
        }
    }
    out
}
pub(super) fn resolve(path: &Path) -> PathBuf {
    let path = lexical(path);
    if let Ok(real) = path.canonicalize() {
        return real;
    }
    let parent = path.parent().and_then(|p| p.canonicalize().ok());
    match (parent, path.file_name()) {
        (Some(parent), Some(name)) => parent.join(name),
        _ => path,
    }
}
pub(super) fn percent_decode(text: &str) -> String {
    let (bytes, mut out, mut i) = (text.as_bytes(), Vec::new(), 0);
    while i < bytes.len() {
        let hex = bytes.get(i + 1..i + 3).and_then(|h| std::str::from_utf8(h).ok());
        match (bytes[i], hex.and_then(|h| u8::from_str_radix(h, 16).ok())) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}
/// The workspace file a `file:` URI names, or None for anything else
/// (`tool.py:134-146`).
fn uri_path(workspace: &Path, uri: Option<&Value>) -> Option<PathBuf> {
    let rest = uri?.as_str()?.strip_prefix("file://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    if !host.is_empty() && host != "localhost" {
        return None;
    }
    let path = path.split(['?', '#']).next()?;
    let path = resolve(Path::new(&percent_decode(path)));
    path.starts_with(workspace).then_some(path)
}
pub(super) fn relative(workspace: &Path, path: &Path) -> String {
    let rest = path.strip_prefix(workspace).unwrap_or(path);
    let parts: Vec<_> = rest.components().map(|c| c.as_os_str().to_string_lossy()).collect();
    match parts.is_empty() {
        true => ".".into(),
        false => parts.join("/"),
    }
}

// -------------------------------------------------------------- normalizers

fn first<'a>(value: &'a Value, keys: &[&str]) -> Option<&'a Value> {
    keys.iter().find_map(|k| value.get(k))
}
/// `tool.py:187-217`.
fn locations(raw: &Value, workspace: &Path, encoding: &str) -> (Vec<Value>, usize) {
    let values: Vec<&Value> = match raw {
        Value::Array(list) => list.iter().collect(),
        Value::Null => vec![],
        one => vec![one],
    };
    let (mut found, mut omitted) = (vec![], 0);
    for value in values.into_iter().filter(|v| v.is_object()) {
        let Some(path) = uri_path(workspace, first(value, &["uri", "targetUri"])) else {
            omitted += 1;
            continue;
        };
        let span = first(value, &["range", "targetSelectionRange", "targetRange"]);
        if let Some(span) = range(&path, span, encoding) {
            found.push(json!({"path": relative(workspace, &path), "range": span}));
        }
    }
    found.sort_by_cached_key(|item| {
        let start = &item["range"]["start"];
        let path = item["path"].as_str().unwrap_or_default().to_owned();
        (path, start["line"].as_u64(), start["character"].as_u64())
    });
    (found, omitted)
}
/// `tool.py:220-228`.
fn hover(raw: &Value) -> Value {
    let unwrap = |item: &Value| match item {
        Value::Object(map) => map.get("value").unwrap_or(item).clone(),
        other => other.clone(),
    };
    match raw.get("contents") {
        Some(text @ Value::String(_)) => text.clone(),
        Some(map @ Value::Object(_)) => match map["value"].is_string() {
            true => map["value"].clone(),
            false => map.clone(),
        },
        Some(Value::Array(list)) => list.iter().map(unwrap).collect(),
        _ => Value::Null,
    }
}
/// `tool.py:243-275`.
fn symbols(raw: &Value, workspace: &Path, encoding: &str, default: Option<&Path>) -> Vec<Value> {
    let items: Vec<&Value> = match raw {
        Value::Array(list) => list
            .iter()
            .flat_map(|item| match item {
                Value::Array(inner) => inner.iter().collect::<Vec<_>>(),
                one => vec![one],
            })
            .collect(),
        Value::Null => vec![],
        one => vec![one],
    };
    let mut found = vec![];
    for item in items {
        let Some(name) = item.get("name").and_then(Value::as_str) else {
            continue;
        };
        let mut out = Map::new();
        out.insert("name".into(), json!(name));
        if let Some(kind) = item.get("kind").filter(|k| k.is_i64() || k.is_u64()) {
            out.insert("kind".into(), kind.clone());
        }
        if let Some(container) = item.get("containerName").filter(|c| c.is_string()) {
            out.insert("containerName".into(), container.clone());
        }
        let (path, span) = match item.get("location").filter(|l| l.is_object()) {
            Some(location) => (uri_path(workspace, location.get("uri")), location.get("range")),
            None => (default.map(Path::to_owned), first(item, &["selectionRange", "range"])),
        };
        if let Some(path) = path {
            out.insert("path".into(), json!(relative(workspace, &path)));
            if let Some(span) = range(&path, span, encoding) {
                out.insert("range".into(), span);
            }
        }
        found.push(Value::Object(out));
    }
    found.sort_by_cached_key(|item| {
        let text = |key: &str| item[key].as_str().unwrap_or_default().to_owned();
        // Python sorts on json.dumps(range, sort_keys=True); for two ranges
        // that is the order of their text with ", " and ": " separators.
        let span = match item.get("range") {
            Some(span) => crate::contracts::sorted(span).to_string().replace(',', ", ").replace(':', ": "),
            None => "null".into(),
        };
        (text("name").to_lowercase(), text("path"), span)
    });
    found
}
/// `tool.py:345-360`.
fn diagnostics(raw: &Value, path: &Path, encoding: &str) -> Vec<Value> {
    let mut found = vec![];
    for item in raw.get("items").and_then(Value::as_array).into_iter().flatten() {
        let (Some(span), Some(message)) = (
            range(path, item.get("range"), encoding),
            item.get("message").filter(|m| m.is_string()),
        ) else {
            continue;
        };
        let mut out = Map::new();
        out.insert("range".into(), span);
        out.insert("message".into(), message.clone());
        for key in ["severity", "source", "code"] {
            if let Some(value) = item.get(key).filter(|v| v.is_string() || v.is_i64() || v.is_u64()) {
                out.insert(key.into(), value.clone());
            }
        }
        found.push(Value::Object(out));
    }
    found.sort_by_cached_key(|item| {
        let start = &item["range"]["start"];
        let message = item["message"].as_str().unwrap_or_default().to_owned();
        (start["line"].as_u64(), start["character"].as_u64(), message)
    });
    found
}

// ------------------------------------------------------------------ service

struct Active {
    config: usize,
    root: PathBuf,
    client: Client,
    used: Instant,
}

/// The configured servers of one workspace and the ones now running. The
/// host calls it for one tool call at a time.
pub struct Service {
    workspace: PathBuf,
    configs: Vec<ServerConfig>,
    /// The `PATH` a bare command is looked up on.
    search: Vec<PathBuf>,
    active: Vec<Active>,
    /// Code actions offered and edits previewed, by token.
    actions: Vec<Action>,
    previews: Vec<Preview>,
}

/// A document opened on its server for one request.
struct Opened {
    path: PathBuf,
    /// Its place in `active`.
    client: usize,
    uri: String,
    bytes: Vec<u8>,
    encoding: String,
}

const ACTIONS: [&str; 10] = [
    "status",
    "diagnostics",
    "symbols",
    "hover",
    "definition",
    "references",
    "code_actions",
    "rename_preview",
    "code_action_preview",
    "apply",
];

/// Python `_validate_args`, `tool.py:89-127`: the action, or why not.
pub fn validate(args: &Value) -> Result<&str, String> {
    let map = args.as_object().ok_or("lsp arguments must be an object")?;
    let action = map.get("action").and_then(Value::as_str);
    let action = action.filter(|a| ACTIONS.contains(a)).ok_or("lsp action is unsupported")?;
    let text = |key: &str| map.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let count = |value: Option<&Value>, name: &str| match whole(value) {
        Some(_) => Ok(()),
        None => Err(format!("lsp {name} must be a nonnegative integer")),
    };
    match action {
        "status" => return Ok(action),
        "symbols" => {
            return match text("path").is_some() == text("query").is_some() {
                true => Err("lsp symbols requires exactly one of path or query".into()),
                false => Ok(action),
            };
        }
        "code_action_preview" | "apply" => {
            let (field, prefix) = match action {
                "apply" => ("previewToken", "lsp-preview-"),
                _ => ("actionToken", "lsp-action-"),
            };
            let token = map.get(field).and_then(Value::as_str);
            return match token.is_some_and(|t| t.starts_with(prefix)) {
                true => Ok(action),
                false => Err(format!("lsp {action} requires a {field}")),
            };
        }
        _ => (),
    }
    text("path").ok_or("lsp path must be a non-blank string")?;
    if matches!(action, "hover" | "definition" | "references" | "rename_preview") {
        count(map.get("line"), "line")?;
        count(map.get("character"), "character")?;
    }
    if action == "rename_preview" && text("newName").is_none() {
        return Err("lsp rename_preview requires a non-blank newName".into());
    }
    if action == "code_actions" {
        for name in ["start", "end"] {
            let position = map.get(name).filter(|p| p.is_object());
            let position = position.ok_or(format!("lsp code_actions {name} must be a position"))?;
            count(position.get("line"), &format!("{name}.line"))?;
            count(position.get("character"), &format!("{name}.character"))?;
        }
    }
    Ok(action)
}

impl Service {
    /// `workspace` is the chat's folder; `search` is the `PATH` value a bare
    /// command is found on.
    pub fn new(workspace: &Path, configs: Vec<ServerConfig>, search: Option<&str>) -> Self {
        Self {
            workspace: resolve(workspace),
            configs,
            search: search.map(|s| std::env::split_paths(s).collect()).unwrap_or_default(),
            active: vec![],
            actions: vec![],
            previews: vec![],
        }
    }

    fn program(&self, command: &str) -> Result<PathBuf, String> {
        if Path::new(command).is_absolute() {
            return Ok(command.into());
        }
        let found = self.search.iter().map(|dir| dir.join(command)).find(|p| p.is_file());
        found.ok_or(format!("language server command {command:?} was not found"))
    }

    /// The running client of `config` at `root`, started if need be. With
    /// three running, the one unused longest is shut down first
    /// (`manager.py:99-123,214-222`).
    fn client(&mut self, config: usize, root: &Path, abort: &AtomicBool) -> Result<usize, String> {
        let now = Instant::now();
        if let Some(i) = self.active.iter().position(|a| a.config == config && a.root == root) {
            self.active[i].used = now;
            return Ok(i);
        }
        if self.active.len() >= MAX_ACTIVE {
            let oldest = (0..self.active.len()).min_by_key(|i| self.active[*i].used);
            // The call's cancel also ends the wait for a server that is stuck.
            let _ = self.active.remove(oldest.unwrap_or(0)).client.shutdown_within(REQUEST, abort);
        }
        let entry = &self.configs[config];
        let program = self.program(&entry.command)?;
        let args: Vec<&str> = entry.args.iter().map(String::as_str).collect();
        let client = Client::start_with(root, &program, &args, entry.options.clone(), REQUEST, abort)?;
        self.active.push(Active {
            config,
            root: root.to_owned(),
            client,
            used: now,
        });
        Ok(self.active.len() - 1)
    }

    /// `manager.py:321-346`.
    fn status(&mut self) -> Value {
        let mut order: Vec<usize> = (0..self.active.len()).collect();
        order.sort_by_key(|i| (self.configs[self.active[*i].config].name.clone(), self.active[*i].root.clone()));
        let mut servers = vec![];
        for i in order {
            let name = self.configs[self.active[i].config].name.clone();
            let client = &mut self.active[i].client;
            servers.push(json!({
                "name": name,
                "running": client.running(),
                "generation": client.generation(),
                "positionEncoding": client.position_encoding(),
                "restartExhausted": client.exhausted(),
            }));
        }
        json!({
            "configured": self.configs.len(),
            "active": self.active.len(),
            "configGeneration": 1,
            "servers": servers,
            "limits": {
                "maxActiveServers": MAX_ACTIVE,
                "startupSeconds": 10.0,
                "requestSeconds": 20.0,
                "maxRestarts": 2,
                "restartWindowSeconds": 60.0,
            },
        })
    }

    /// Run one validated call and give the result as Python's compact JSON
    /// with sorted keys.
    pub fn call(&mut self, args: &Value, abort: &AtomicBool) -> Result<String, String> {
        let action = validate(args)?;
        let payload = match action {
            "status" => self.status(),
            "symbols" if args["query"].is_string() => self.workspace_symbols(&args["query"], abort)?,
            "rename_preview" => {
                let (opened, raw) = self.ask(action, args, abort)?;
                if !raw.is_object() {
                    return Err("language server did not return a workspace edit".into());
                }
                self.preview(&raw, opened.client, &opened.path)?
            }
            "code_action_preview" => self.action_preview(args, abort)?,
            "apply" => self.apply(args, abort)?,
            _ => self.read(action, args, abort)?,
        };
        // tool.py:537: sort_keys, whatever order the server or the code wrote.
        Ok(crate::contracts::sorted(&payload).to_string())
    }

    /// `manager.py:125-148` and `tool.py:409-411`: every configured server
    /// is asked at the workspace root.
    fn workspace_symbols(&mut self, query: &Value, abort: &AtomicBool) -> Result<Value, String> {
        let (root, mut results) = (self.workspace.clone(), vec![]);
        for config in 0..self.configs.len() {
            let i = self.client(config, &root, abort)?;
            let client = &mut self.active[i].client;
            results.push(client.request("workspace/symbol", json!({"query": query}), abort)?);
        }
        let found = symbols(&Value::Array(results), &self.workspace, "utf-16", None);
        Ok(json!({"symbols": found}))
    }

    /// The configured server of a path and the folder it runs in.
    fn server(&self, path: &Path) -> Result<(usize, PathBuf), String> {
        let servers: Vec<(Vec<&str>, Vec<&str>)> = self
            .configs
            .iter()
            .map(|c| {
                let extensions = c.extensions.iter().map(|(suffix, _)| suffix.as_str()).collect();
                (extensions, c.markers.iter().map(String::as_str).collect())
            })
            .collect();
        let servers: Vec<Server> = (self.configs.iter().zip(&servers))
            .map(|(c, (extensions, markers))| Server {
                name: &c.name,
                extensions,
                markers,
            })
            .collect();
        let (name, root) = select(&servers, &self.workspace, path)?;
        Ok((self.configs.iter().position(|c| c.name == name).unwrap_or(0), root))
    }

    /// The running server of a path, without starting one
    /// (`manager.py:167-178`).
    fn running(&self, path: &Path) -> Result<usize, String> {
        let (config, root) = self.server(path)?;
        let at = self.active.iter().position(|a| a.config == config && a.root == root);
        at.ok_or("language server is not active".into())
    }

    /// Start the server of a workspace path if need be and give it the file
    /// as it is now.
    fn open(&mut self, given: &str, abort: &AtomicBool) -> Result<Opened, String> {
        let path = resolve(&self.workspace.join(given));
        if !path.starts_with(&self.workspace) {
            return Err("lsp path escapes the workspace".into());
        }
        let (config, root) = self.server(&path)?;
        let i = self.client(config, &root, abort)?;
        if !path.is_file() {
            return Err("document path must be an existing regular file".into());
        }
        let bytes = std::fs::read(&path).map_err(|_| "document path must be an existing regular file")?;
        let text = std::str::from_utf8(&bytes).map_err(|_| "language-service documents must be UTF-8")?;
        let entry = &self.configs[config];
        let suffix = path.extension().map(|x| format!(".{}", x.to_string_lossy().to_lowercase()));
        let language = entry.extensions.iter().find(|(known, _)| Some(known) == suffix.as_ref());
        let language = language.map_or(entry.languages[0].as_str(), |(_, language)| language);
        let client = &mut self.active[i].client;
        let uri = file_uri(&path);
        client.sync(&uri, language, text, abort)?;
        Ok(Opened {
            encoding: client.position_encoding().to_owned(),
            path,
            client: i,
            uri,
            bytes,
        })
    }

    /// One request about a document (`tool.py:289-335`).
    fn ask(&mut self, action: &str, args: &Value, abort: &AtomicBool) -> Result<(Opened, Value), String> {
        let opened = self.open(args["path"].as_str().unwrap_or_default(), abort)?;
        let text = String::from_utf8_lossy(&opened.bytes);
        let document = json!({"uri": opened.uri});
        let position = |at: &Value| -> Result<Value, String> {
            let (line, character) = (at["line"].as_u64().unwrap_or(0), at["character"].as_u64().unwrap_or(0));
            let character = convert(&text, line, character, "utf-16", &opened.encoding)?;
            Ok(json!({"line": line, "character": character}))
        };
        let (method, params) = match action {
            "diagnostics" => ("textDocument/diagnostic", json!({"textDocument": document})),
            "symbols" => ("textDocument/documentSymbol", json!({"textDocument": document})),
            "code_actions" => (
                "textDocument/codeAction",
                json!({
                    "textDocument": document,
                    "range": {"start": position(&args["start"])?, "end": position(&args["end"])?},
                    "context": {"diagnostics": []},
                }),
            ),
            _ => {
                let mut params = json!({"textDocument": document, "position": position(args)?});
                let method = match action {
                    "hover" => "textDocument/hover",
                    "definition" => "textDocument/definition",
                    "rename_preview" => {
                        params["newName"] = args["newName"].clone();
                        "textDocument/rename"
                    }
                    _ => {
                        params["context"] = json!({"includeDeclaration": true});
                        "textDocument/references"
                    }
                };
                (method, params)
            }
        };
        let client = &mut self.active[opened.client].client;
        let raw = match client.request(method, params.clone(), abort) {
            // A server that died under the request, and not by running out
            // of time or by a cancel, is started again with its documents
            // and asked once more (Python manager.py:228-238, LSP-K4).
            Err(error) if !abort.load(Ordering::SeqCst) && !error.contains("timed out") && !client.running() => {
                client.request(method, params, abort)?
            }
            other => other?,
        };
        Ok((opened, raw))
    }

    /// `tool.py:402-442`.
    fn read(&mut self, action: &str, args: &Value, abort: &AtomicBool) -> Result<Value, String> {
        let (opened, raw) = self.ask(action, args, abort)?;
        let (path, encoding) = (&opened.path, opened.encoding.as_str());
        let generation = self.active[opened.client].client.generation();
        let mut out = json!({
            "generation": generation,
            "documentHash": format!("{:x}", Sha256::digest(&opened.bytes)),
        });
        match action {
            "hover" => out["contents"] = hover(&raw),
            "symbols" => out["symbols"] = symbols(&raw, &self.workspace, encoding, Some(path)).into(),
            "diagnostics" => out["diagnostics"] = diagnostics(&raw, path, encoding).into(),
            "code_actions" => {
                // `tool.py:371-399`: each offer is kept under a token.
                let mut offers = vec![];
                let given = args["path"].as_str().unwrap_or_default();
                for item in raw.as_array().map_or(&[][..], Vec::as_slice) {
                    let Some(title) = item.get("title").and_then(Value::as_str) else {
                        continue;
                    };
                    let kept = Action::new(item, given, generation)?;
                    offers.push(json!({
                        "title": title,
                        "kind": item.get("kind").cloned().unwrap_or(Value::Null),
                        "hasEdit": item["edit"].is_object(),
                        "hasCommand": item["command"].is_object(),
                        "actionToken": kept.token,
                    }));
                    keep(&mut self.actions, kept);
                }
                let key = |offer: &Value| {
                    let kind = match &offer["kind"] {
                        Value::Null => "None".to_owned(),
                        Value::String(kind) => kind.clone(),
                        other => other.to_string(),
                    };
                    (offer["title"].as_str().unwrap_or_default().to_lowercase(), kind)
                };
                offers.sort_by_key(key);
                out["actions"] = offers.into();
            }
            _ => {
                let (found, omitted) = locations(&raw, &self.workspace, encoding);
                out["locations"] = found.into();
                out["omittedOutsideWorkspace"] = omitted.into();
            }
        }
        Ok(out)
    }

    /// Check an edit from the server `client` and keep it under a token.
    fn preview(&mut self, edit: &Value, client: usize, source: &Path) -> Result<Value, String> {
        let server = &self.active[client].client;
        let version = |path: &Path, text: &str| server.version(&file_uri(path), text);
        let (encoding, generation) = (server.position_encoding(), server.generation());
        let made = Preview::new(edit, &self.workspace, encoding, generation, source, &version)?;
        let payload = made.payload();
        keep(&mut self.previews, made);
        Ok(payload)
    }

    /// `tool.py:485-527`: the edit of a code action offered before.
    fn action_preview(&mut self, args: &Value, abort: &AtomicBool) -> Result<Value, String> {
        const STALE: &str = "code-action token generation is stale";
        let token = args["actionToken"].as_str().unwrap_or_default();
        let at = find(&mut self.actions, token, "code-action")?;
        let kept = self.actions[at].clone();
        let path = resolve(&self.workspace.join(&kept.path));
        let client = self.running(&path)?;
        if self.active[client].client.generation() != kept.generation {
            return Err(STALE.into());
        }
        let mut action = kept.action;
        if !action["edit"].is_object() && action.get("data").is_some() {
            let opened = self.open(&kept.path, abort)?;
            let server = &mut self.active[opened.client].client;
            action = server.request("codeAction/resolve", action, abort)?;
            if !action.is_object() {
                return Err("selected code action did not resolve to an edit".into());
            }
        }
        if action["command"].is_object() {
            return Err("command-only and edit-plus-command code actions are unsupported".into());
        }
        if !action["edit"].is_object() {
            return Err("selected code action does not contain a workspace edit".into());
        }
        let client = self.running(&path)?;
        if self.active[client].client.generation() != kept.generation {
            return Err(STALE.into());
        }
        let payload = self.preview(&action["edit"], client, &path)?;
        self.actions.retain(|kept| kept.token != token);
        Ok(payload)
    }

    /// `tool.py:585-609`: write a previewed edit, once, if the server that
    /// proposed it is still the one running and the files are unchanged.
    fn apply(&mut self, args: &Value, abort: &AtomicBool) -> Result<Value, String> {
        let token = args["previewToken"].as_str().unwrap_or_default();
        let at = find(&mut self.previews, token, "workspace edit preview")?;
        let client = self.running(&self.previews[at].source)?;
        if self.active[client].client.generation() != self.previews[at].generation {
            return Err("workspace edit preview generation is stale".into());
        }
        if abort.load(Ordering::SeqCst) {
            return Err("workspace edit apply was aborted before locking".into());
        }
        let modes = self.previews[at].stage(&self.workspace, abort)?;
        if abort.load(Ordering::SeqCst) {
            return Err("workspace edit apply was aborted before mutation".into());
        }
        Ok(self.previews.remove(at).write(&modes, abort))
    }

    /// Close every document and stop every server.
    pub fn close(&mut self) {
        // Python gives a server half a second to leave and then stops it
        // (jsonrpc.py:376-387).
        for active in self.active.drain(..) {
            let _ = active.client.shutdown_within(CLOSE, &AtomicBool::new(false));
        }
    }
}
impl Drop for Service {
    fn drop(&mut self) {
        self.close();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Each expectation below was captured from the Python reference
    // (language_services/config.py, documents.py, tool.py) with the same input.
    #[test]
    fn settings_entries_are_parsed_as_the_reference_parses_them() {
        let raw = json!([
            {"name":" py ","command":"pylsp","args":["--stdio"],"languages":["python"],
             "extensions":{"PY":"python",".pyi":"python"},"rootMarkers":["pyproject.toml"],
             "initializationOptions":{"a":1}},
            {"name":"py","command":"other","languages":["python"],"extensions":{".py":"python"}},
            {"name":"bad","command":"a b","languages":["x"],"extensions":{".x":"x"}},
            {"name":"rel","command":"bin/server","languages":["x"],"extensions":{".x":"x"}},
            {"name":"ext","command":"s","languages":["x"],"extensions":{".x":"y"}},
            {"name":"dup","command":"s","languages":["x"],"extensions":{"x":"x",".X":"x"}},
            {"name":"up","command":"s","languages":["x"],"extensions":{".x":"x"},"rootMarkers":["../m"]},
            {"name":"key","command":"s","languages":["x"],"extensions":{".x":"x"},"env":{}},
            {"name":"opt","command":"s","languages":["x"],"extensions":{".x":"x"},"initializationOptions":[]},
            {"name":"","command":"s","languages":["x"],"extensions":{".x":"x"}},
            "text",
            {"name":"home","command":"~/bin/s","languages":["x"],"extensions":{".x":"x"}},
        ]);
        let (configs, errors) = parse(&raw, Some(Path::new("/home/me")));
        assert_eq!(
            configs[0],
            ServerConfig {
                name: "py".into(),
                command: "pylsp".into(),
                args: vec!["--stdio".into()],
                languages: vec!["python".into()],
                // In the order the settings wrote them, as the reference's
                // dict is (config.py:105-116).
                extensions: vec![(".py".into(), "python".into()), (".pyi".into(), "python".into())],
                markers: vec!["pyproject.toml".into()],
                options: json!({"a":1}),
            }
        );
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[1].command, "/home/me/bin/s");
        assert_eq!(
            errors,
            [
                "Invalid languageServers[1]: languageServers contains duplicate name 'py'",
                "Invalid languageServers[2]: languageServers command must be one bare or absolute single executable",
                "Invalid languageServers[3]: languageServers command must be one bare or absolute single executable",
                "Invalid languageServers[4]: languageServers extensions must map to a declared language",
                "Invalid languageServers[5]: languageServers extensions normalize to a duplicate suffix",
                "Invalid languageServers[6]: languageServers rootMarkers must stay within the workspace",
                "Invalid languageServers[7]: languageServers entry has unknown keys: env",
                "Invalid languageServers[8]: languageServers initializationOptions must be a JSON object",
                "Invalid languageServers[9]: languageServers name must be a non-blank string",
                "Invalid languageServers[10]: languageServers entries must be objects",
            ]
        );
        assert_eq!(parse(&json!({}), None).1, ["languageServers must be a list"]);
        assert_eq!(parse(&Value::Null, None), (vec![], vec![]));
    }

    #[test]
    fn positions_convert_between_units_as_the_reference_does() {
        // "a😀é" then a CRLF line: 😀 is 2 UTF-16 units, 4 UTF-8 bytes.
        let text = "a😀éz\r\nsecond";
        assert_eq!(convert(text, 0, 3, "utf-16", "utf-8"), Ok(5));
        assert_eq!(convert(text, 0, 3, "utf-16", "utf-32"), Ok(2));
        assert_eq!(convert(text, 0, 7, "utf-8", "utf-16"), Ok(4));
        assert_eq!(convert(text, 0, 5, "utf-16", "utf-8"), Ok(8));
        assert_eq!(convert(text, 1, 6, "utf-16", "utf-8"), Ok(6));
        assert_eq!(
            convert(text, 0, 2, "utf-16", "utf-8"),
            Err("document position is not on a character boundary".into())
        );
        assert_eq!(
            convert(text, 0, 6, "utf-16", "utf-8"),
            Err("document position character is out of range".into())
        );
        assert_eq!(
            convert(text, 2, 0, "utf-16", "utf-8"),
            Err("document position line is out of range".into())
        );
    }

    #[test]
    fn ranges_after_lone_carriage_returns_keep_utf16_columns() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("input.txt");
        std::fs::write(&path, "first\r😀é\r").unwrap();
        let raw = json!({
            "uri": file_uri(&path),
            "range": {"start":{"line":1,"character":4},"end":{"line":1,"character":6}}
        });

        let expected = vec![json!({
            "path": "input.txt",
            "range": {"start":{"line":1,"character":2},"end":{"line":1,"character":3}}
        })];
        assert_eq!(locations(&raw, &root, "utf-8"), (expected, 0));
        let inside_emoji = json!({"start":{"line":1,"character":2},"end":{"line":1,"character":6}});
        assert_eq!(range(&path, Some(&inside_emoji), "utf-8"), None);
    }

    #[test]
    fn ranges_count_each_mixed_line_boundary_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.txt");
        std::fs::write(&path, "first\r\n\r😀é\nlast\r").unwrap();
        let raw = json!({"start":{"line":2,"character":1},"end":{"line":3,"character":4}});

        assert_eq!(
            range(&path, Some(&raw), "utf-32"),
            Some(json!({"start":{"line":2,"character":2},"end":{"line":3,"character":4}}))
        );
        let empty = json!({"start":{"line":1,"character":0},"end":{"line":1,"character":0}});
        assert_eq!(range(&path, Some(&empty), "utf-16"), Some(empty));
        let past_empty = json!({"start":{"line":1,"character":0},"end":{"line":1,"character":1}});
        assert_eq!(range(&path, Some(&past_empty), "utf-16"), None);
        let eof = json!({"start":{"line":4,"character":0},"end":{"line":4,"character":0}});
        assert_eq!(range(&path, Some(&eof), "utf-16"), Some(eof));
        let past_eof = json!({"start":{"line":4,"character":0},"end":{"line":5,"character":0}});
        assert_eq!(range(&path, Some(&past_eof), "utf-16"), None);
    }

    #[test]
    fn ranges_treat_unicode_separators_as_line_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.txt");
        std::fs::write(&path, "x\u{2028}😀\r\n").unwrap();
        let raw = json!({"start":{"line":0,"character":4},"end":{"line":0,"character":8}});

        assert_eq!(
            range(&path, Some(&raw), "utf-8"),
            Some(json!({"start":{"line":0,"character":2},"end":{"line":0,"character":4}}))
        );
        let eof = json!({"start":{"line":1,"character":0},"end":{"line":1,"character":0}});
        assert_eq!(range(&path, Some(&eof), "utf-8"), Some(eof));
    }

    #[test]
    fn arguments_are_refused_with_the_reference_messages() {
        let refused = |args: Value| validate(&args).unwrap_err();
        assert_eq!(refused(json!([])), "lsp arguments must be an object");
        assert_eq!(refused(json!({"action":"format"})), "lsp action is unsupported");
        assert_eq!(
            refused(json!({"action":"symbols"})),
            "lsp symbols requires exactly one of path or query"
        );
        assert_eq!(
            refused(json!({"action":"symbols","path":"a","query":"b"})),
            "lsp symbols requires exactly one of path or query"
        );
        assert_eq!(refused(json!({"action":"hover","path":" "})), "lsp path must be a non-blank string");
        assert_eq!(
            refused(json!({"action":"hover","path":"a","line":-1,"character":0})),
            "lsp line must be a nonnegative integer"
        );
        assert_eq!(
            refused(json!({"action":"hover","path":"a","line":1,"character":"0"})),
            "lsp character must be a nonnegative integer"
        );
        assert_eq!(
            refused(json!({"action":"rename_preview","path":"a","line":1,"character":0})),
            "lsp rename_preview requires a non-blank newName"
        );
        assert_eq!(
            refused(json!({"action":"code_actions","path":"a","start":{"line":0,"character":0}})),
            "lsp code_actions end must be a position"
        );
        assert_eq!(
            refused(json!({"action":"code_actions","path":"a","start":{"line":0},"end":{}})),
            "lsp start.character must be a nonnegative integer"
        );
        assert_eq!(refused(json!({"action":"apply"})), "lsp apply requires a previewToken");
        assert_eq!(
            refused(json!({"action":"code_action_preview","actionToken":"x"})),
            "lsp code_action_preview requires a actionToken"
        );
        assert_eq!(validate(&json!({"action":"status","junk":1})), Ok("status"));
        assert_eq!(validate(&json!({"action":"diagnostics","path":"a.py"})), Ok("diagnostics"));
    }

    #[test]
    fn server_results_are_normalized_as_the_reference_does() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "a😀b\nsecond\n").unwrap();
        std::fs::create_dir(root.join("sp ace")).unwrap();
        std::fs::write(root.join("sp ace/b.txt"), "one\n").unwrap();
        let uri = |name: &str| file_uri(&root.join(name));
        let span = |a: u64, b: u64, c: u64, d: u64| json!({"start":{"line":a,"character":b},"end":{"line":c,"character":d}});

        // Python compares the sorted range JSON (end before start) for ties.
        let tied = json!([
            {"name":"same","range":span(0, 0, 0, 4)},
            {"name":"same","range":span(0, 1, 0, 3)},
        ]);
        let ordered = symbols(&tied, &root, "utf-16", Some(&root.join("a.txt")));
        assert_eq!(ordered[0]["range"], span(0, 1, 0, 3));

        // Locations: one object, links, a file outside, a bad range; sorted.
        let raw = json!([
            {"uri": uri("sp ace/b.txt"), "range": span(0, 1, 0, 3)},
            {"targetUri": uri("a.txt"), "targetRange": span(1, 0, 1, 6), "targetSelectionRange": span(0, 5, 0, 6)},
            {"uri": "file:///etc/hosts", "range": span(0, 0, 0, 1)},
            {"uri": "https://example.test/a.txt", "range": span(0, 0, 0, 1)},
            {"uri": uri("a.txt"), "range": span(9, 0, 9, 1)},
            {"uri": uri("a.txt"), "range": span(0, 0, 0, 1)},
            "text",
        ]);
        let (found, omitted) = locations(&raw, &root, "utf-8");
        assert_eq!(omitted, 2);
        assert_eq!(
            crate::contracts::sorted(&Value::Array(found)).to_string(),
            r#"[{"path":"a.txt","range":{"end":{"character":1,"line":0},"start":{"character":0,"line":0}}},{"path":"a.txt","range":{"end":{"character":4,"line":0},"start":{"character":3,"line":0}}},{"path":"sp ace/b.txt","range":{"end":{"character":3,"line":0},"start":{"character":1,"line":0}}}]"#
        );
        assert_eq!(locations(&Value::Null, &root, "utf-16"), (vec![], 0));
        let one = json!({"uri": uri("a.txt"), "range": span(1, 0, 1, 6)});
        assert_eq!(locations(&one, &root, "utf-16").0.len(), 1);

        // Hover.
        assert_eq!(hover(&json!({"contents":"text"})), json!("text"));
        assert_eq!(hover(&json!({"contents":{"kind":"markdown","value":"**b**"}})), json!("**b**"));
        assert_eq!(hover(&json!({"contents":{"language":"py"}})), json!({"language":"py"}));
        assert_eq!(
            hover(&json!({"contents":["a",{"language":"py","value":"x = 1"},{"other":1}]})),
            json!(["a","x = 1",{"other":1}])
        );
        assert_eq!(hover(&Value::Null), Value::Null);
        assert_eq!(hover(&json!({"contents":5})), Value::Null);

        // Symbols: document symbols use the asked file; workspace ones their URI.
        let raw = json!([
            {"name":"zeta","kind":12,"range":span(1, 0, 1, 6),"selectionRange":span(1, 0, 1, 3)},
            {"name":"Alpha","kind":5,"containerName":"mod","location":{"uri":uri("sp ace/b.txt"),"range":span(0, 0, 0, 3)}},
            {"name":"alpha","kind":"x","location":{"uri":"file:///etc/hosts","range":span(0, 0, 0, 1)}},
            {"kind":1},
            [{"name":"nested","range":span(9, 9, 9, 9)}],
        ]);
        assert_eq!(
            crate::contracts::sorted(&Value::Array(symbols(&raw, &root, "utf-16", Some(&root.join("a.txt"))))).to_string(),
            r#"[{"name":"alpha"},{"containerName":"mod","kind":5,"name":"Alpha","path":"sp ace/b.txt","range":{"end":{"character":3,"line":0},"start":{"character":0,"line":0}}},{"name":"nested","path":"a.txt"},{"kind":12,"name":"zeta","path":"a.txt","range":{"end":{"character":3,"line":1},"start":{"character":0,"line":1}}}]"#
        );

        // Diagnostics: sorted by position then message; unusable ones left out.
        let raw = json!({"items":[
            {"range":span(1, 0, 1, 2),"message":"later","severity":2,"source":"lint","code":"E1","extra":true},
            {"range":span(0, 5, 0, 6),"message":"b","code":7},
            {"range":span(0, 5, 0, 6),"message":"a","severity":true},
            {"range":span(0, 2, 0, 3),"message":"inside a character"},
            {"range":span(0, 0, 0, 1)},
            "text",
        ]});
        assert_eq!(
            crate::contracts::sorted(&Value::Array(diagnostics(&raw, &root.join("a.txt"), "utf-8"))).to_string(),
            r#"[{"message":"a","range":{"end":{"character":4,"line":0},"start":{"character":3,"line":0}}},{"code":7,"message":"b","range":{"end":{"character":4,"line":0},"start":{"character":3,"line":0}}},{"code":"E1","message":"later","range":{"end":{"character":2,"line":1},"start":{"character":0,"line":1}},"severity":2,"source":"lint"}]"#
        );
        assert_eq!(diagnostics(&json!([]), &root.join("a.txt"), "utf-8"), Vec::<Value>::new());
    }

    /// LSP-K4, Python `manager.py:228-238`: a server that dies under a
    /// request is started again and asked once more within the same call; a
    /// server that dies again fails the call.
    #[cfg(unix)]
    #[test]
    fn a_server_that_dies_under_a_request_is_asked_once_more() {
        const SERVER: &str = r#"
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
echo start >> starts
while IFS= read -r header; do
 n=$(printf %s "$header" | tr -cd '0-9')
 IFS= read -r empty
 body=$(dd bs=1 count="$n" 2>/dev/null)
 id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 case "$body" in
 *'"method":"initialize"'*) send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}" ;;
 *'"method":"textDocument/didOpen"'*) echo open >> starts ;;
 *'"method":"textDocument/hover"'*)
  echo hover >> starts
  if [ "$(grep -c hover starts)" -le "$(cat deaths)" ]; then exit 9; fi
  send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"contents\":\"alive\"}}" ;;
 *'"method":"shutdown"'*) send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":null}" ;;
 *'"method":"exit"'*) exit 0 ;;
 esac
done
"#;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "text\n").unwrap();
        let raw = json!([{"name": "fake", "command": "/bin/bash", "args": ["-c", SERVER], "languages": ["plaintext"], "extensions": {".txt": "plaintext"}}]);
        let (configs, errors) = parse(&raw, None);
        assert!(errors.is_empty(), "{errors:?}");
        let log = || std::fs::read_to_string(root.join("starts")).unwrap_or_default().split_whitespace().map(str::to_owned).collect::<Vec<_>>();
        let hover = json!({"action": "hover", "path": "a.txt", "line": 0, "character": 0});
        let still = AtomicBool::new(false);

        // Dies once: the same call gets its answer from the new server,
        // which was given the document again.
        std::fs::write(root.join("deaths"), "1").unwrap();
        let mut service = Service::new(&root, configs.clone(), Some("/usr/bin:/bin"));
        let answer = service.call(&hover, &still).unwrap();
        assert!(answer.contains("alive"), "{answer}");
        assert_eq!(log(), ["start", "open", "hover", "start", "open", "hover"]);
        drop(service);

        // Dies twice: asked twice and no more; the call fails.
        std::fs::remove_file(root.join("starts")).unwrap();
        std::fs::write(root.join("deaths"), "2").unwrap();
        let mut service = Service::new(&root, configs, Some("/usr/bin:/bin"));
        assert!(service.call(&hover, &still).is_err());
        assert_eq!(log().iter().filter(|word| *word == "hover").count(), 2);
    }

    /// LSP-3: a server that never answers `shutdown` holds the end of a chat
    /// for a moment, not for the request limit twice over, and is killed.
    #[cfg(unix)]
    #[test]
    fn a_stuck_server_does_not_hold_the_end_of_a_chat() {
        const SERVER: &str = r#"
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
echo "$$" > pid
while IFS= read -r header; do
 n=$(printf %s "$header" | tr -cd '0-9')
 IFS= read -r empty
 body=$(dd bs=1 count="$n" 2>/dev/null)
 id=$(printf %s "$body" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 case "$body" in
 *'"method":"initialize"'*) send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"capabilities\":{}}}" ;;
 *'"method":"textDocument/hover"'*) send "{\"jsonrpc\":\"2.0\",\"id\":$id,\"result\":{\"contents\":\"alive\"}}" ;;
 esac
done
sleep 300
"#;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("a.txt"), "text\n").unwrap();
        let raw = json!([{"name": "stuck", "command": "/bin/bash", "args": ["-c", SERVER], "languages": ["plaintext"], "extensions": {".txt": "plaintext"}}]);
        let (configs, _) = parse(&raw, None);
        let mut service = Service::new(&root, configs, Some("/usr/bin:/bin"));
        let hover = json!({"action": "hover", "path": "a.txt", "line": 0, "character": 0});
        assert!(service.call(&hover, &AtomicBool::new(false)).unwrap().contains("alive"));
        let pid = std::fs::read_to_string(root.join("pid")).unwrap();
        let began = Instant::now();
        service.close();
        assert!(began.elapsed() < Duration::from_secs(8), "{:?}", began.elapsed());
        let alive = std::process::Command::new("/bin/kill").args(["-0", pid.trim()]).output().unwrap();
        assert!(!alive.status.success(), "the server still runs");
    }
}
