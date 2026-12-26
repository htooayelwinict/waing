//! A private stdio channel for one approved package. No registry, discovery,
//! inherited environment, HTTP, fallback server, artifact writer or retries.
use super::{Authority, Client, LocalHost, MAX_FRAME, Server, Signal};
use rustix::fs::{Access, access};
use serde_json::{Value, json};
use std::{
    os::unix::fs::MetadataExt,
    path::Path,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

#[cfg(test)]
mod tests;

/// The installer verifies package provenance and approves the exact public
/// command arguments. The package must stay immutable while it is installed.
pub struct Facade {
    server: Server,
    identity: (u64, u64, i64, i64),
    host: Arc<dyn LocalHost>,
    allowed: &'static [&'static str],
    authority: Authority,
    client: Option<Client>,
}

fn executable(command: &Path) -> Result<(u64, u64, i64, i64), String> {
    let err = "Invalid packaged MCP executable";
    let info = command.symlink_metadata().map_err(|_| err)?;
    if !info.is_file()
        || command.canonicalize().map_err(|_| err)? != command
        || access(command, Access::EXEC_OK).is_err()
    {
        return Err(err.into());
    }
    Ok((info.dev(), info.ino(), info.ctime(), info.ctime_nsec()))
}

impl Facade {
    pub fn new(
        root: &Path,
        command: &Path,
        args: &[&str],
        server: &str,
        allowed: &'static [&'static str],
        host: Arc<dyn LocalHost>,
    ) -> Result<Self, String> {
        let invalid = "Invalid packaged MCP facade";
        if !root.is_absolute() || !command.is_absolute() || server.trim().is_empty()
            || server.trim() != server || allowed.is_empty()
        {
            return Err(invalid.into());
        }
        let relative = command.strip_prefix(root).map_err(|_| invalid)?;
        let root = root.canonicalize().map_err(|_| invalid)?;
        let command = root.join(relative);
        let identity = executable(&command)?;
        let descriptor = crate::mcp::config::server(
            &command, server,
            &json!({
                "command": command.to_str().ok_or(invalid)?,
                "args": args,
                "requestTimeoutMs": 60_000,
            }),
        ).map_err(|_| invalid)?;
        Ok(Self {
            server: descriptor,
            identity,
            host,
            allowed,
            authority: Authority::default(),
            client: None,
        })
    }

    /// The caller checks scope and arguments before dispatch. A transport
    /// failure after admission has an unknown outcome, so retire the channel.
    pub fn call(&mut self, name: &str, args: &Value, abort: &AtomicBool) -> Result<Value, ()> {
        let signal = Signal { abort, authority: &self.authority };
        if !self.allowed.contains(&name) || !args.is_object() || signal.check().is_err() {
            return Err(());
        }
        let params = json!({"name":name, "arguments":args});
        if params.to_string().len() > MAX_FRAME {
            return Err(());
        }
        let result = (|| {
            if self.client.is_none() {
                if executable(&self.server.source).map_err(|_| ())? != self.identity {
                    return Err(());
                }
                self.client = Some(Client::start(&self.server, &[], self.host.as_ref(), signal)
                    .map_err(|_| ())?);
            }
            let raw = self.client.as_mut().ok_or(())?
                .request("tools/call", params, "call_tool", signal).map_err(|_| ())?;
            signal.check().map_err(|_| ())?;
            public_result(raw)
        })();
        if result.is_err() {
            self.close();
        }
        result
    }

    fn close(&mut self) {
        self.authority.own.revoke();
        if let Some(mut client) = self.client.take() {
            client.child.finish(Duration::from_millis(200));
        }
    }
}

impl Drop for Facade {
    fn drop(&mut self) {
        self.close();
    }
}

// Client::receive limits the whole frame. Only pass the facade's public
// result fields through to the host for operation-specific projection and
// session-secret redaction. Never surface server metadata or transport errors.
fn public_result(mut result: Value) -> Result<Value, ()> {
    let fields = result.as_object_mut().ok_or(())?;
    fields.retain(|key, _| matches!(key.as_str(), "content" | "structuredContent" | "isError"));
    if fields.get("isError").is_some_and(|v| !v.is_boolean())
        || fields.get("structuredContent").is_some_and(|v| !v.is_null() && !v.is_object())
    {
        return Err(());
    }
    let content = fields.get_mut("content").and_then(Value::as_array_mut).ok_or(())?;
    for block in content {
        if block["type"] != "text" || !block["text"].is_string() {
            return Err(());
        }
        block.as_object_mut().ok_or(())?.retain(|key, _| key == "type" || key == "text");
    }
    Ok(result)
}
