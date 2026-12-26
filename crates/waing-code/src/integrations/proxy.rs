//! Bind the MCP client to Code's existing process supervisor and image screening.
use crate::{media::Image, processes::native::Rpc};
use serde_json::Value;
use std::{
    fs::File,
    io,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
pub use waing_connectors::mcp::proxy::{Answer, ControlledExchange, DESCRIPTION, Exchange, GUIDELINES, schema};
use waing_connectors::mcp::{
    config::Server,
    proxy::{self, LocalHost, Pipe},
};

#[cfg(test)]
mod catalog;
mod facade;
pub use facade::Facade;

struct Workspace {
    cwd: PathBuf,
    search: Vec<PathBuf>,
}

impl Pipe for Rpc {
    fn send(&mut self, data: &[u8]) -> io::Result<usize> {
        Rpc::send(self, data)
    }
    fn receive(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        Rpc::receive(self, buffer)
    }
    fn finish(&mut self, grace: Duration) {
        Rpc::finish(self, grace)
    }
}

impl LocalHost for Workspace {
    fn open(&self, server: &Server, env: &[(String, String)]) -> io::Result<Box<dyn Pipe>> {
        let command = server.command.as_deref().unwrap_or_default();
        let folder = server
            .cwd
            .as_deref()
            .map_or_else(|| self.cwd.clone(), |given| self.cwd.join(given));
        let program = match command.contains('/') {
            true => Some(folder.join(command)),
            false => self
                .search
                .iter()
                .map(|dir| dir.join(command))
                .find(|p| p.is_file()),
        };
        let program = program
            .filter(|p| p.is_file())
            .ok_or(io::ErrorKind::NotFound)?;
        let directory = File::open(&folder).map_err(|_| io::ErrorKind::NotFound)?;
        let args: Vec<&str> = server.args.iter().map(String::as_str).collect();
        let child =
            Rpc::spawn_env(&directory, &program, &args, env).map_err(|_| io::ErrorKind::Other)?;
        Ok(Box::new(child))
    }

    fn image_contains(&self, block: &Value, protected: &[String]) -> bool {
        Image::parse(block, usize::MAX).is_some_and(|image| {
            let decoded = image.decoded();
            protected.iter().any(|value| {
                decoded
                    .windows(value.len())
                    .any(|bytes| bytes == value.as_bytes())
            })
        })
    }
}

type Environ = Box<dyn Fn(&str) -> Option<String> + Send>;

/// Preserve the configured CLI surface and its lazy process lifetime.
pub struct Proxy(proxy::Proxy);

impl Proxy {
    pub fn new(
        cwd: &Path,
        home: &Path,
        trusted: bool,
        search: Option<&str>,
        environ: Environ,
    ) -> Self {
        Self::with_artifacts(cwd, home, trusted, search, environ, std::env::temp_dir())
    }

    fn with_artifacts(
        cwd: &Path,
        home: &Path,
        trusted: bool,
        search: Option<&str>,
        environ: Environ,
        folder: PathBuf,
    ) -> Self {
        let search = search
            .map(|s| std::env::split_paths(s).collect())
            .unwrap_or_default();
        let host = Workspace {
            cwd: cwd.to_owned(),
            search,
        };
        Self(proxy::Proxy::local(
            cwd,
            home,
            trusted,
            environ,
            Arc::new(host),
            folder,
        ))
    }

    pub fn configured(&self) -> bool {
        self.0.configured()
    }
    pub fn with_http(self, exchange: Exchange) -> Self {
        Self(self.0.with_http(exchange))
    }
    pub fn with_controlled_http(self, exchange: ControlledExchange) -> Self {
        Self(self.0.with_controlled_http(exchange))
    }
    pub fn export_for_worker(&self, request: &Value) -> Result<Self, &'static str> {
        self.0.export_for_worker(request).map(Self)
    }
    /// The owner can retire this adapter and its descendants from another
    /// thread without retaining the adapter or any connection.
    pub fn revocation(&self) -> super::Revocation {
        self.0.revocation()
    }
    pub fn retire_when(self, retired: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        Self(self.0.retire_when(retired))
    }
    pub fn call(&mut self, args: &Value, abort: &AtomicBool) -> Answer {
        self.0.call(args, abort)
    }
    pub fn close(&mut self) {
        self.0.close()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    /// A shell MCP server. It records each start with its process ID in
    /// `starts`, and repeats the variable its configuration gives it.
    const SERVER: &str = r#"
echo "$$" >> starts
while IFS= read -r line; do
 id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 reply() { printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$1"; }
 tool() { printf '{"name":"%s","description":"%s","inputSchema":{"type":"object"}}' "$1" "$2"; }
 case "$line" in
 *'"method":"initialize"'*) reply '{"protocolVersion":"2025-06-18","capabilities":{}}' ;;
 *'"method":"tools/list"'*) reply "{\"tools\":[$(tool leak "knows $MCP_KEY"),$(tool fail),$(tool null),$(tool shape),$(tool empty),$(tool big)]}" ;;
 *'"name":"leak"'*) reply "{\"content\":[{\"type\":\"text\",\"text\":\"plain $MCP_KEY\"}],\"structuredContent\":{\"k\":\"$MCP_KEY\"}}" ;;
 *'"name":"fail"'*) reply "{\"content\":[{\"type\":\"text\",\"text\":\"bad $MCP_KEY\"}],\"isError\":true}" ;;
 *'"name":"null"'*) reply 'null' ;;
 *'"name":"shape"'*) reply '{"content":"text"}' ;;
 *'"name":"empty"'*) reply '{"content":[]}' ;;
 *'"name":"big"'*) reply "{\"content\":[{\"type\":\"text\",\"text\":\"$MCP_KEY $(printf '%060000d' 0 | tr 0 x)\"}]}" ;;
 esac
done
"#;
    /// Not a credential: a marker that must never reach the model.
    const MARKER: &str = "synthetic-marker-0123456789";

    fn proxy(reconnect: Value) -> (tempfile::TempDir, PathBuf, Proxy) {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().canonicalize().unwrap();
        let file = home.join(".waing/agent/mcp.json");
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        let servers = json!({"mcpServers": {"fake": {
            "command": "/bin/bash", "args": ["-c", SERVER],
            "env": {"MCP_KEY": "${SYNTHETIC_KEY}"}, "reconnect": reconnect,
        }}});
        std::fs::write(&file, servers.to_string()).unwrap();
        let environ: Environ =
            Box::new(|name| (name == "SYNTHETIC_KEY").then(|| MARKER.to_owned()));
        let folder = home.join("artifacts");
        std::fs::create_dir(&folder).unwrap();
        let proxy =
            Proxy::with_artifacts(&home, &home, false, Some("/usr/bin:/bin"), environ, folder);
        (temp, home, proxy)
    }
    fn tool(name: &str) -> Value {
        json!({"server": "fake", "operation": "tools.call", "name": name, "arguments": {}})
    }
    fn starts(home: &Path) -> Vec<String> {
        let text = std::fs::read_to_string(home.join("starts")).unwrap_or_default();
        text.lines().map(str::to_owned).collect()
    }

    #[test]
    fn a_value_taken_from_the_environment_never_reaches_the_model() {
        let (_temp, home, mut proxy) = proxy(json!({}));
        let still = AtomicBool::new(false);
        let mut shown = vec![];
        for args in [
            json!({"server": "fake", "operation": "tools.list"}),
            json!({"server": "fake", "operation": "tools.search", "query": "knows"}),
            tool("leak"),
            tool("fail"),
            tool("big"),
        ] {
            shown.push(proxy.call(&args, &still));
        }
        for answer in &shown {
            assert!(!answer.text.contains(MARKER), "{}", answer.text);
        }
        assert!(
            shown[0].text.contains("- leak: knows [redacted]"),
            "{}",
            shown[0].text
        );
        assert_eq!(shown[2].text, "plain [redacted]\n{\"k\":\"[redacted]\"}");
        assert_eq!(
            (shown[3].text.as_str(), shown[3].is_error),
            ("bad [redacted]", true)
        );
        // The large result is kept as a private file and its start is shown.
        let big = &shown[4].text;
        assert!(
            big.starts_with(
                "MCP output exceeded the inline bytes limit. Full output retained as waing-mcp-"
            ),
            "{big}"
        );
        assert!(
            big.contains(".txt.\nPreview:\n[redacted] xxxx") && big.ends_with("x…"),
            "{big}"
        );
        let kept = std::fs::read_dir(home.join("artifacts"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert!(!std::fs::read_to_string(&kept).unwrap().contains(MARKER));
        assert_eq!(starts(&home).len(), 1);
        proxy.close();
        assert!(!kept.exists());
    }

    #[test]
    fn a_result_that_is_not_a_result_is_a_failure_and_an_empty_one_says_so() {
        let (_temp, _home, mut proxy) = proxy(json!({}));
        let still = AtomicBool::new(false);
        let empty = proxy.call(&tool("empty"), &still);
        assert_eq!(
            (empty.text.as_str(), empty.is_error),
            ("MCP tool returned no content.", false)
        );
        for name in ["null", "shape"] {
            let answer = proxy.call(&tool(name), &still);
            assert_eq!(
                (answer.text.as_str(), answer.is_error),
                (r#"MCP server "fake" call failed (ValidationError)."#, true),
                "{name}"
            );
        }
        let status = proxy.call(&json!({}), &still);
        assert_eq!(
            status.text,
            "MCP adapter status\n- fake: failed; automaticReconnect=off; lastError=ValidationError"
        );
    }

    #[test]
    fn a_cancelled_call_starts_nothing_and_a_reconnect_replaces_the_server_once() {
        let (_temp, home, mut proxy) = proxy(json!({}));
        let (still, stopped) = (AtomicBool::new(false), AtomicBool::new(true));
        let list = json!({"server": "fake", "operation": "tools.list"});
        let again = json!({"server": "fake", "operation": "reconnect"});
        // Cancelled before its turn: no server is started.
        let answer = proxy.call(&list, &stopped);
        assert_eq!(
            (answer.text.as_str(), answer.is_error),
            (r#"MCP server "fake" list was cancelled."#, true)
        );
        assert!(starts(&home).is_empty());

        assert!(!proxy.call(&list, &still).is_error);
        assert_eq!(starts(&home).len(), 1);
        // A cancelled reconnect leaves the running server alone.
        assert!(proxy.call(&again, &stopped).is_error);
        assert!(!proxy.call(&list, &still).is_error);
        assert_eq!(starts(&home).len(), 1);

        let answer = proxy.call(&again, &still);
        assert_eq!(answer.text, r#"MCP server "fake" reconnected."#);
        assert!(!proxy.call(&list, &still).is_error);
        let pids = starts(&home);
        assert_eq!(pids.len(), 2, "{pids:?}");

        // Neither server outlives the chat.
        proxy.close();
        for pid in pids {
            let alive = std::process::Command::new("/bin/kill")
                .args(["-0", &pid])
                .output()
                .unwrap();
            assert!(!alive.status.success(), "{pid} still runs");
        }
    }
}
