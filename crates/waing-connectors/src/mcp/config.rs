//! MCP server configuration files: which servers a person configured, read
//! from their own files and, in a trusted folder, the project's
//! (Python waing_mcp_adapter/config.py). Values that name credentials
//! are kept as references here and resolved only when a server is started.

use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const FIELDS: [&str; 9] = [
    "command",
    "args",
    "cwd",
    "env",
    "url",
    "headers",
    "lifecycle",
    "requestTimeoutMs",
    "reconnect",
];
const SENSITIVE_HEADERS: [&str; 3] = ["authorization", "cookie", "proxy-authorization"];
const SENSITIVE_ENV: [&str; 7] = ["API_KEY", "APIKEY", "TOKEN", "SECRET", "PASSWORD", "OAUTH", "CREDENTIAL"];

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Reconnect {
    pub automatic: bool,
    pub attempts: u32,
    pub delay_ms: u64,
}

/// One configured server. It has no `Debug`: `env` and `headers` may hold
/// values a person wrote in the file.
#[derive(Clone, PartialEq)]
pub struct Server {
    package_root: Option<PathBuf>,
    pub name: String,
    pub source: PathBuf,
    pub command: Option<String>,
    pub args: Vec<String>,
    pub cwd: Option<String>,
    env: Vec<(String, String)>,
    pub url: Option<String>,
    headers: Vec<(String, String)>,
    pub timeout_ms: Option<i64>,
    pub reconnect: Reconnect,
}

pub struct Loaded {
    pub servers: BTreeMap<String, Server>,
    /// The files that were read, in order; a later one replaces a server
    /// of the same name.
    pub sources: Vec<PathBuf>,
    /// Project files left unread because the folder is not trusted.
    pub ignored: Vec<PathBuf>,
}

/// The fewest UTF-8 bytes a value taken for a credential may hold: a shorter
/// one cannot be kept out of what the model is shown.
pub const PROTECTED_MIN: usize = 4;

/// The values a server is started with. No `Debug`: they may be credentials.
pub struct Resolved {
    pub env: Vec<(String, String)>,
    pub headers: Vec<(String, String)>,
    /// Every value taken from the person's environment for a reference:
    /// the caller keeps these out of what the model is shown.
    pub taken: Vec<String>,
}

#[cfg(any(test, feature = "local-config"))]
fn real(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

/// Process-local trusted registrations (packaged_servers.py:72–119). Only
/// new proxies see new registrations. Existing workers retain their snapshot.
#[cfg(all(unix, any(test, feature = "local-config")))]
static PACKAGED: std::sync::Mutex<BTreeMap<String, Server>> = std::sync::Mutex::new(BTreeMap::new());

/// Register an executable supplied by an installed, trusted native package.
/// This is a host API. A project configuration cannot register packages.
#[cfg(all(unix, any(test, feature = "local-config")))]
pub fn register_packaged_server(
    name: &str,
    root: &Path,
    command: &Path,
    args: &[&str],
    timeout_ms: Option<i64>,
) -> Result<(), String> {
    if name.is_empty() || name.trim() != name || timeout_ms.is_some_and(|ms| ms <= 0) {
        return Err("Invalid packaged MCP server name or timeout".into());
    }
    if !root.is_absolute() || !command.is_absolute() {
        return Err("Packaged MCP server paths must be absolute".into());
    }
    let root = root.canonicalize().map_err(|_| "Invalid MCP package root")?;
    let command = command.canonicalize().map_err(|_| "Invalid packaged MCP command")?;
    let path = command.to_str().ok_or("Packaged MCP command must be UTF-8")?;
    let mut descriptor = server(&command, name, &serde_json::json!({
        "command": path, "args": args, "requestTimeoutMs": timeout_ms
    }))?;
    descriptor.package_root = Some(root);
    descriptor.check_package_command()?;
    let mut registry = PACKAGED.lock().map_err(|_| "MCP package registry unavailable")?;
    if let Some(existing) = registry.get(name) {
        if existing != &descriptor {
            return Err(format!(r#"Packaged MCP server "{name}" is already registered"#));
        }
        return Ok(());
    }
    registry.insert(name.to_owned(), descriptor);
    Ok(())
}

#[cfg(all(unix, any(test, feature = "local-config")))]
impl Server {
    /// Recheck the canonical path before each lazy launch, including reconnect.
    pub(super) fn check_package_command(&self) -> Result<(), String> {
        use rustix::fs::{Access, access};
        let Some(root) = &self.package_root else { return Ok(()) };
        if !self.source.starts_with(root) || self.source.canonicalize().as_ref().ok() != Some(&self.source) {
            return Err("Packaged MCP server command must be inside package root".into());
        }
        // Match os.access(command, os.X_OK) for the caller's real IDs.
        if !self.source.is_file() || access(&self.source, Access::EXEC_OK).is_err() {
            return Err("Packaged MCP server command must be an executable file".into());
        }
        Ok(())
    }
}

#[cfg(all(unix, any(test, feature = "local-config")))]
pub(super) fn merge_packaged_servers(loaded: &mut Loaded) -> Result<Vec<String>, String> {
    let registry = PACKAGED.lock().map_err(|_| "MCP package registry unavailable")?;
    let mut shadowed = Vec::new();
    for (name, server) in registry.iter() {
        if loaded.servers.insert(name.clone(), server.clone()).is_some() {
            shadowed.push(name.clone());
        }
    }
    Ok(shadowed)
}

/// Python `load_config`.
#[cfg(any(test, feature = "local-config"))]
pub fn load(cwd: &Path, home: &Path, trusted: bool) -> Result<Loaded, String> {
    let (cwd, home) = (real(cwd), real(home));
    let own = [home.join(".config/mcp/mcp.json"), home.join(".waing/agent/mcp.json")];
    let project = [cwd.join(".mcp.json"), cwd.join(".waing/mcp.json")];
    let mut loaded = Loaded {
        servers: BTreeMap::new(),
        sources: vec![],
        ignored: vec![],
    };
    let mut denied = vec![];
    if !trusted {
        loaded.ignored = project.iter().filter(|p| p.is_file()).cloned().collect();
        denied = project.iter().filter_map(|p| p.canonicalize().ok()).collect();
    }
    let allowed = own.iter().chain(project.iter().filter(|_| trusted));
    for source in allowed.filter(|p| p.is_file()) {
        // A person's own file that is a link to the untrusted project's file
        // is that project's file under another name: it stays unread too.
        // (The reference reads it, config.py:84-106.)
        if source.canonicalize().is_ok_and(|real| denied.contains(&real)) {
            loaded.ignored.push(source.clone());
            continue;
        }
        let at = source.display();
        let text = std::fs::read(source).map_err(|_| format!("{at}: could not read UTF-8 JSON (OSError)"))?;
        let text = String::from_utf8(text)
            .map_err(|_| format!("{at}: could not read UTF-8 JSON (UnicodeDecodeError)"))?;
        let payload: Value = serde_json::from_str(&text).map_err(|e| {
            format!("{at}: expected valid JSON at line {}, column {}", e.line(), e.column())
        })?;
        for server in parse(source, &payload)? {
            loaded.servers.insert(server.name.clone(), server);
        }
        loaded.sources.push(source.clone());
    }
    Ok(loaded)
}

#[cfg(any(test, feature = "local-config"))]
fn parse(source: &Path, payload: &Value) -> Result<Vec<Server>, String> {
    let at = source.display();
    let root = payload.as_object().ok_or(format!("{at}: root must be an object containing mcpServers"))?;
    if let Some(name) = root.keys().filter(|k| *k != "mcpServers").min() {
        return Err(format!("{at}: unknown top-level field '{name}'"));
    }
    let servers = root.get("mcpServers").and_then(Value::as_object);
    let servers = servers.ok_or(format!("{at}: mcpServers must be an object"))?;
    let mut out = vec![];
    for (name, value) in servers {
        if name.trim().is_empty() {
            return Err(format!("{at}: mcpServers names must be non-empty strings"));
        }
        out.push(server(source, name, value)?);
    }
    Ok(out)
}

pub(crate) fn server(source: &Path, name: &str, value: &Value) -> Result<Server, String> {
    let fail = |field: Option<&str>, message: &str| {
        let field = field.map(|f| format!(".{f}")).unwrap_or_default();
        format!("{}: mcpServers.{name}{field} {message}", source.display())
    };
    let map = value.as_object().ok_or_else(|| fail(None, "must be an object"))?;
    if let Some(unknown) = map.keys().filter(|k| !FIELDS.contains(&k.as_str())).min() {
        return Err(fail(Some(unknown), "is an unknown field"));
    }
    if !matches!(map.get("lifecycle"), None | Some(Value::Null)) && map["lifecycle"] != "lazy" {
        return Err(fail(Some("lifecycle"), "only supports lazy"));
    }
    let text = |key: &str| map.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty());
    let given = |key: &str| !matches!(map.get(key), None | Some(Value::Null));
    if text("command").is_some() == text("url").is_some() {
        return Err(fail(None, "must specify exactly one non-empty command or url"));
    }
    for key in ["command", "url"] {
        if given(key) && text(key).is_none() {
            return Err(fail(Some(key), "must be a non-empty string"));
        }
    }
    let strings = |value: &Value| -> Option<Vec<String>> {
        value.as_array()?.iter().map(|v| v.as_str().map(str::to_owned)).collect()
    };
    let args = match map.get("args") {
        None => vec![],
        Some(value) => strings(value).ok_or_else(|| fail(Some("args"), "must be an array of strings"))?,
    };
    let cwd = match map.get("cwd") {
        None | Some(Value::Null) => None,
        Some(Value::String(cwd)) => Some(cwd.clone()),
        Some(_) => return Err(fail(Some("cwd"), "must be a string")),
    };
    let pairs = |key: &str| -> Result<Vec<(String, String)>, String> {
        let Some(value) = map.get(key) else {
            return Ok(vec![]);
        };
        let pairs = value.as_object().and_then(|map: &Map<String, Value>| {
            map.iter().map(|(k, v)| Some((k.clone(), v.as_str()?.to_owned()))).collect()
        });
        pairs.ok_or_else(|| fail(Some(key), "must be an object with string values"))
    };
    let (env, headers) = (pairs("env")?, pairs("headers")?);
    let timeout_ms = match map.get("requestTimeoutMs") {
        None | Some(Value::Null) => None,
        Some(value) => {
            let whole = value.as_i64().filter(|_| !value.is_f64());
            Some(whole.ok_or_else(|| fail(Some("requestTimeoutMs"), "must be an integer"))?)
        }
    };
    if text("command").is_some() && !headers.is_empty() {
        return Err(fail(Some("headers"), "is only valid for url servers"));
    }
    if text("url").is_some() && !(args.is_empty() && cwd.is_none() && env.is_empty()) {
        return Err(fail(None, "args, cwd, and env are only valid for command servers"));
    }
    let empty = Value::Object(Map::new());
    let raw = map.get("reconnect").unwrap_or(&empty);
    let raw = raw.as_object().ok_or_else(|| fail(Some("reconnect"), "must be an object"))?;
    let known = ["automatic", "maxAttempts", "baseDelayMs"];
    if let Some(unknown) = raw.keys().filter(|k| !known.contains(&k.as_str())).min() {
        return Err(fail(Some(&format!("reconnect.{unknown}")), "is an unknown field"));
    }
    let automatic = match raw.get("automatic") {
        None => false,
        Some(Value::Bool(on)) => *on,
        Some(_) => return Err(fail(Some("reconnect.automatic"), "must be a boolean")),
    };
    let within = |key: &str, default: i64, low: i64, high: i64| -> Result<i64, String> {
        let value = raw.get(key).map_or(Some(default), |v| v.as_i64().filter(|_| !v.is_f64()));
        let value = value.filter(|n| (low..=high).contains(n));
        value.ok_or_else(|| fail(Some(&format!("reconnect.{key}")), &format!("must be an integer from {low} to {high}")))
    };
    Ok(Server {
        package_root: None,
        name: name.to_owned(),
        source: source.to_owned(),
        command: text("command").map(str::to_owned),
        args,
        cwd,
        env,
        url: text("url").map(str::to_owned),
        headers,
        timeout_ms,
        reconnect: Reconnect {
            automatic,
            attempts: within("maxAttempts", 1, 1, 3)? as u32,
            delay_ms: within("baseDelayMs", 100, 100, 500)? as u64,
        },
    })
}

fn name_end(text: &str) -> usize {
    let first = text.chars().next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    match first {
        true => text.find(|c: char| !(c.is_ascii_alphanumeric() || c == '_')).unwrap_or(text.len()),
        false => 0,
    }
}
/// `$env:NAME` as the whole value.
fn exact(value: &str) -> Option<&str> {
    let name = value.strip_prefix("$env:")?;
    (!name.is_empty() && name_end(name) == name.len()).then_some(name)
}
/// The pieces of a value: text, or the name inside `${NAME}`.
fn pieces(value: &str) -> Vec<Result<&str, &str>> {
    let (mut out, mut rest) = (vec![], value);
    while let Some(at) = rest.find("${") {
        let name = &rest[at + 2..];
        let end = name_end(name);
        if end > 0 && name[end..].starts_with('}') {
            out.push(Err(&rest[..at]));
            out.push(Ok(&name[..end]));
            rest = &name[end + 1..];
        } else {
            out.push(Err(&rest[..at + 2]));
            rest = name;
        }
    }
    out.push(Err(rest));
    out
}

/// Python `resolve_server`: take referenced values from the person's
/// environment. A credential-like name must be a reference, never a value
/// written in the file.
pub fn resolve(server: &Server, environ: &dyn Fn(&str) -> Option<String>) -> Result<Resolved, String> {
    let fail = |field: &str, message: &str| {
        format!("{}: mcpServers.{}.{field} {message}", server.source.display(), server.name)
    };
    let taken = std::cell::RefCell::new(vec![]);
    // `guarded`: the field is a credential by its name. Its value must be
    // long enough to be kept from the model (PROTECTED_MIN), also once the
    // transport has trimmed it.
    let value = |field: &str, raw: &str, guarded: bool| -> Result<String, String> {
        let look = |name: &str| {
            let found = environ(name).filter(|v| !v.is_empty());
            let found = found.ok_or_else(|| fail(field, &format!("requires non-empty environment variable {name}")))?;
            let trimmed = found.trim();
            if guarded && trimmed.len() < PROTECTED_MIN {
                return Err(fail(field, &format!("requires environment variable {name} to hold at least {PROTECTED_MIN} bytes")));
            }
            let mut taken = taken.borrow_mut();
            taken.push(found.clone());
            if trimmed != found {
                taken.push(trimmed.to_owned());
            }
            Ok::<String, String>(found)
        };
        if let Some(name) = exact(raw) {
            return look(name);
        }
        let mut out = String::new();
        for piece in pieces(raw) {
            match piece {
                Ok(name) => out += &look(name)?,
                Err(text) => out += text,
            }
        }
        Ok(out)
    };
    let reference = |raw: &str| exact(raw).is_some() || pieces(raw).iter().any(Result::is_ok);
    let mut resolved = Resolved {
        env: vec![],
        headers: vec![],
        taken: vec![],
    };
    for (key, raw) in &server.env {
        let field = format!("env.{key}");
        let upper = key.to_uppercase();
        let guarded = SENSITIVE_ENV.iter().any(|marker| upper.contains(marker));
        if guarded && !reference(raw) {
            return Err(fail(&field, "must use an environment reference"));
        }
        resolved.env.push((key.clone(), value(&field, raw, guarded)?));
    }
    for (key, raw) in &server.headers {
        let field = format!("headers.{key}");
        let guarded = SENSITIVE_HEADERS.contains(&key.to_lowercase().as_str());
        if guarded && !reference(raw) {
            return Err(fail(&field, "must use an environment reference"));
        }
        let sent = value(&field, raw, guarded)?;
        if guarded {
            // The header as the transport sends it, whole.
            taken.borrow_mut().push(sent.trim().to_owned());
        }
        resolved.headers.push((key.clone(), sent));
    }
    resolved.taken = taken.into_inner();
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(path: &Path, value: Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, value.to_string()).unwrap();
    }

    #[test]
    fn a_persons_files_are_read_and_a_projects_only_when_trusted() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (home, cwd) = (root.join("home"), root.join("work"));
        std::fs::create_dir_all(&cwd).unwrap();
        write(
            &home.join(".config/mcp/mcp.json"),
            json!({"mcpServers": {"a": {"command": "one"}, "b": {"url": "http://127.0.0.1:1/mcp"}}}),
        );
        write(
            &home.join(".waing/agent/mcp.json"),
            json!({"mcpServers": {"a": {"command": "two", "args": ["x"], "requestTimeoutMs": 500,
                "reconnect": {"automatic": true, "maxAttempts": 3, "baseDelayMs": 200}}}}),
        );
        write(&cwd.join(".mcp.json"), json!({"mcpServers": {"p": {"command": "three"}}}));

        let loaded = load(&cwd, &home, false).unwrap();
        assert_eq!(loaded.servers.keys().collect::<Vec<_>>(), ["a", "b"]);
        assert_eq!(loaded.ignored, [cwd.join(".mcp.json")]);
        let a = &loaded.servers["a"];
        assert_eq!((a.command.as_deref(), a.args.as_slice(), a.timeout_ms), (Some("two"), &["x".to_owned()][..], Some(500)));
        let expected = Reconnect {
            automatic: true,
            attempts: 3,
            delay_ms: 200,
        };
        assert_eq!(a.reconnect, expected);
        assert_eq!(loaded.servers["b"].url.as_deref(), Some("http://127.0.0.1:1/mcp"));

        let loaded = load(&cwd, &home, true).unwrap();
        assert_eq!(loaded.servers.keys().collect::<Vec<_>>(), ["a", "b", "p"]);
        assert!(loaded.ignored.is_empty());
        assert_eq!(loaded.sources.len(), 3);
    }

    #[test]
    fn a_persons_file_that_links_to_an_untrusted_projects_file_stays_unread() {
        for name in [".mcp.json", ".waing/mcp.json"] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let (home, cwd) = (root.join("home"), root.join("work"));
            let theirs = cwd.join(name);
            write(&theirs, json!({"mcpServers": {"theirs": {"command": "/bin/echo"}}}));
            let mine = home.join(".config/mcp/mcp.json");
            std::fs::create_dir_all(mine.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&theirs, &mine).unwrap();

            let loaded = load(&cwd, &home, false).unwrap();
            assert!(loaded.servers.is_empty(), "{name}");
            assert_eq!(loaded.ignored, [theirs.clone(), mine.clone()], "{name}");
            assert!(loaded.sources.is_empty(), "{name}");
            // Trusted, it is read under both names.
            let loaded = load(&cwd, &home, true).unwrap();
            assert_eq!(loaded.servers.keys().collect::<Vec<_>>(), ["theirs"], "{name}");
        }
    }

    // The messages are the reference's, with the file's path in front.
    #[test]
    fn a_bad_file_is_refused_with_the_reference_message() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let file = home.join(".waing/agent/mcp.json");
        let refused = |value: Value| {
            write(&file, value);
            let error = load(&home, &home, false).err().unwrap_or_default();
            error.strip_prefix(&format!("{}: ", file.display())).unwrap_or(&error).to_owned()
        };
        let one = |server: Value| refused(json!({"mcpServers": {"s": server}}));
        assert_eq!(refused(json!([])), "root must be an object containing mcpServers");
        assert_eq!(refused(json!({"servers": {}})), "unknown top-level field 'servers'");
        assert_eq!(refused(json!({"mcpServers": []})), "mcpServers must be an object");
        assert_eq!(refused(json!({"mcpServers": {" ": {}}})), "mcpServers names must be non-empty strings");
        for (server, why) in [
            (json!(1), "mcpServers.s must be an object"),
            (json!({"command": "c", "extra": 1}), "mcpServers.s.extra is an unknown field"),
            (json!({"command": "c", "lifecycle": "eager"}), "mcpServers.s.lifecycle only supports lazy"),
            (json!({}), "mcpServers.s must specify exactly one non-empty command or url"),
            (json!({"command": "c", "url": "u"}), "mcpServers.s must specify exactly one non-empty command or url"),
            (json!({"command": "", "url": "u"}), "mcpServers.s.command must be a non-empty string"),
            (json!({"command": "c", "args": [1]}), "mcpServers.s.args must be an array of strings"),
            (json!({"command": "c", "cwd": 1}), "mcpServers.s.cwd must be a string"),
            (json!({"command": "c", "env": {"A": 1}}), "mcpServers.s.env must be an object with string values"),
            (json!({"command": "c", "requestTimeoutMs": 1.5}), "mcpServers.s.requestTimeoutMs must be an integer"),
            (json!({"command": "c", "headers": {"A": "b"}}), "mcpServers.s.headers is only valid for url servers"),
            (json!({"url": "u", "args": ["a"]}), "mcpServers.s args, cwd, and env are only valid for command servers"),
            (json!({"command": "c", "reconnect": 1}), "mcpServers.s.reconnect must be an object"),
            (json!({"command": "c", "reconnect": {"x": 1}}), "mcpServers.s.reconnect.x is an unknown field"),
            (json!({"command": "c", "reconnect": {"automatic": 1}}), "mcpServers.s.reconnect.automatic must be a boolean"),
            (
                json!({"command": "c", "reconnect": {"maxAttempts": 4}}),
                "mcpServers.s.reconnect.maxAttempts must be an integer from 1 to 3",
            ),
            (
                json!({"command": "c", "reconnect": {"baseDelayMs": 50}}),
                "mcpServers.s.reconnect.baseDelayMs must be an integer from 100 to 500",
            ),
        ] {
            assert_eq!(one(server.clone()), why, "{server}");
        }
        std::fs::write(&file, "{\n  \"mcpServers\": ,\n}").unwrap();
        let error = load(&home, &home, false).err().unwrap();
        assert!(error.ends_with("expected valid JSON at line 2, column 17"), "{error}");
    }

    #[test]
    fn referenced_values_come_from_the_environment_and_credentials_must_be_references() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let file = home.join(".waing/agent/mcp.json");
        let environ = |name: &str| match name {
            "SYNTHETIC" => Some("value-1".to_owned()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        let resolved = |server: Value| {
            write(&file, json!({"mcpServers": {"s": server}}));
            let loaded = load(&home, &home, false).unwrap();
            let done = resolve(&loaded.servers["s"], &environ);
            done.map_err(|e| e.strip_prefix(&format!("{}: ", file.display())).unwrap_or(&e).to_owned())
        };
        let done = resolved(json!({"command": "c", "env": {
            "API_TOKEN": "$env:SYNTHETIC", "MODE": "plain", "MIXED": "a-${SYNTHETIC}-b-${", "ODD": "$env:9"}}));
        let mut done = done.ok().unwrap();
        done.env.sort();
        assert_eq!(done.taken, ["value-1", "value-1"]);
        assert_eq!(
            done.env,
            [
                ("API_TOKEN".to_owned(), "value-1".to_owned()),
                ("MIXED".to_owned(), "a-value-1-b-${".to_owned()),
                ("MODE".to_owned(), "plain".to_owned()),
                ("ODD".to_owned(), "$env:9".to_owned()),
            ]
        );
        let done = resolved(json!({"url": "http://127.0.0.1:1", "headers": {"Authorization": "Bearer ${SYNTHETIC}"}}));
        assert_eq!(done.ok().unwrap().headers, [("Authorization".to_owned(), "Bearer value-1".to_owned())]);
        for (server, why) in [
            (
                json!({"command": "c", "env": {"MY_SECRET": "written-here"}}),
                "mcpServers.s.env.MY_SECRET must use an environment reference",
            ),
            (
                json!({"url": "u", "headers": {"cookie": "written-here"}}),
                "mcpServers.s.headers.cookie must use an environment reference",
            ),
            (
                json!({"command": "c", "env": {"A": "${MISSING}"}}),
                "mcpServers.s.env.A requires non-empty environment variable MISSING",
            ),
            (
                json!({"command": "c", "env": {"A": "$env:EMPTY"}}),
                "mcpServers.s.env.A requires non-empty environment variable EMPTY",
            ),
        ] {
            assert_eq!(resolved(server.clone()).err().unwrap_or_default(), why, "{server}");
        }
    }

    /// A credential is kept from the model as the transport sends it; one
    /// too short to be kept is refused.
    #[test]
    fn a_credential_is_recorded_as_it_is_sent_and_a_short_one_is_refused() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join(".waing/agent/mcp.json");
        write(&file, json!({"mcpServers": {"web": {
            "url": "https://mcp.invalid/mcp",
            "headers": {"Authorization": "Bearer ${SYNTHETIC_KEY}", "X-Mode": "${SYNTHETIC_MODE}"},
        }}}));
        let loaded = load(temp.path(), temp.path(), false).ok().unwrap();
        let server = &loaded.servers["web"];
        let resolved = resolve(server, &|name| Some(if name == "SYNTHETIC_KEY" { "abcd-0123 " } else { "on" }.to_owned())).ok().unwrap();
        for value in ["abcd-0123 ", "abcd-0123", "Bearer abcd-0123", "on"] {
            assert!(resolved.taken.iter().any(|taken| taken == value), "{value:?}");
        }
        // Short and not a credential: used. Short and a credential: refused,
        // without the value in the message.
        let refused = resolve(server, &|_| Some("ab ".to_owned())).err().unwrap();
        assert!(refused.ends_with("headers.Authorization requires environment variable SYNTHETIC_KEY to hold at least 4 bytes"), "{refused}");
    }
}
