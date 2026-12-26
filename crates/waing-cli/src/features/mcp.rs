//! The `mcp` tool: the Model Context Protocol servers a person configured
//! in their mcp.json files, behind one tool (Python package
//! waing-mcp-adapter: extension.py, proxy_tool.py).
//!
//! The tool is there when a configuration file is: the person's
//! `~/.config/mcp/mcp.json` or `~/.waing/agent/mcp.json`, or the
//! project's `.mcp.json` or `.waing/mcp.json`, which is read only in a
//! trusted folder. Every call needs the person's approval, because a
//! server is a program of theirs that can do anything.
use crate::compose::{Chat, Context, Feature, Registered, Tool};
use serde_json::{Value, json};
use std::{
    path::Path,
    sync::{Arc, Mutex, atomic::AtomicBool},
};
use waing_host::{
    credentials::{HttpRequest, Method},
    integrations::proxy::{self, Proxy},
    policy::Effect,
    r#loop::{ToolContent, ToolExecution, ToolOutcome, ToolResult},
};
use waing_host::openai::CredentialHttp;

pub(crate) struct Mcp {
    /// One call at a time: a server answers one request at a time.
    pub(crate) proxy: Mutex<Proxy>,
}

pub(crate) fn register(session: &Context<'_>) -> Registered {
    // A confined session starts no programs of its own.
    let Some(home) = (session.env)("HOME").filter(|_| !session.confined) else {
        return Ok(None);
    };
    let search = (session.env)("PATH");
    let environ = Box::new(session.env);
    let proxy = Proxy::new(session.cwd, Path::new(&home), session.trusted, search.as_deref(), environ);
    let proxy = proxy.with_controlled_http(Arc::new(post));
    if !proxy.configured() {
        return Ok(None);
    }
    Ok(Some(Box::new(Mcp {
        proxy: Mutex::new(proxy),
    })))
}

/// One POST to a server with a URL, over the program's one HTTP transport:
/// an HTTPS address, or the person's own server on this machine at
/// `http://127.0.0.1:<port>`. No redirect, no proxy, no log; the answer is
/// at most 1 MiB. The configured deadline and abort signal can stop the
/// exchange before the transport's one-minute ceiling.
fn post(
    url: &str, headers: &[(String, String)], body: &[u8], stop: &dyn Fn() -> bool,
) -> Option<(u16, Vec<(String, String)>, Vec<u8>)> {
    let local = url.strip_prefix("http://127.0.0.1:");
    let port = local.and_then(|rest| rest.split(['/', '?', '#']).next()?.parse::<u16>().ok());
    let http = match port {
        Some(port) => CredentialHttp::loopback(port).ok()?,
        None => CredentialHttp::new(),
    };
    let request = HttpRequest {
        method: Method::Post,
        url: url.to_owned(),
        headers: headers.to_vec(),
        body: body.to_vec(),
    };
    http.send_controlled(&request, stop).ok().map(|answer| (answer.status, answer.headers, answer.body))
}

pub(crate) fn definition() -> Value {
    json!({"name":"mcp", "description":proxy::DESCRIPTION, "parameters":proxy::schema()})
}

pub(crate) const EFFECTS: &[Effect] = &[Effect::Read, Effect::Write, Effect::Execute, Effect::Network];

impl Feature for Mcp {
    fn configured_proxy(&self) -> Option<&Mutex<Proxy>> {
        Some(&self.proxy)
    }

    fn tools(&self) -> Vec<Tool> {
        vec![Tool {
            definition: definition(),
            snippet: "",
            guidelines: &proxy::GUIDELINES,
            effects: EFFECTS,
        }]
    }
    fn execute(&self, chat: &Chat<'_>, call: &Value, abort: &AtomicBool) -> ToolResult {
        let outcome = self.execute_outcome(chat, call, &ToolExecution::new(abort));
        self.after_tool_outcome(outcome).into_result()
    }

    fn execute_outcome(&self, _: &Chat<'_>, call: &Value, execution: &ToolExecution<'_>) -> ToolOutcome {
        let mut proxy = self.proxy.lock().unwrap_or_else(|e| e.into_inner());
        let answer = proxy.call(&call["arguments"], execution.signal);
        // Adapter markers describe returned content. Only unmarked errors
        // (including cancelled requests) are errors before the result hook.
        let is_error = answer.is_error && marker_status(answer.details.as_ref()).is_none();
        ToolOutcome {
            content: match answer.blocks {
                Some(blocks) => ToolContent::Blocks(blocks),
                None => ToolContent::Text(answer.text),
            },
            details: answer.details,
            is_error,
            terminate: false,
        }
    }

    fn after_tool_outcome(&self, mut outcome: ToolOutcome) -> ToolOutcome {
        // Python's MCP tool_result hook applies only a Boolean marker.
        if let Some(is_error) = marker_status(outcome.details.as_ref()) {
            outcome.is_error = is_error;
        }
        outcome
    }
}

fn marker_status(details: Option<&Value>) -> Option<bool> {
    details?["waingMcp"]["isError"].as_bool()
}

#[cfg(test)]
#[path = "mcp_outcome_tests.rs"]
mod outcome_tests;

#[cfg(test)]
#[test]
fn configured_http_returns_session_headers_and_interrupts_a_partial_response() {
    use std::{
        io::{BufRead, BufReader, Read, Write},
        net::TcpListener,
        sync::atomic::Ordering::SeqCst,
        time::Duration,
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/mcp", listener.local_addr().unwrap());
    let abort = Arc::new(AtomicBool::new(false));
    let stop = abort.clone();
    let server = std::thread::spawn(move || {
        for last in [false, true] {
            let (mut socket, _) = listener.accept().unwrap();
            socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut input = BufReader::new(&socket);
            let mut header = String::new();
            loop {
                header.clear();
                assert_ne!(input.read_line(&mut header).unwrap(), 0);
                if header == "\r\n" { break; }
            }
            let mut body = [0; 2];
            input.read_exact(&mut body).unwrap();
            assert_eq!(&body, b"{}");
            socket.write_all(b"HTTP/1.1 200 OK\r\nMcp-Session-Id: synthetic\r\nContent-Length: 2\r\n\r\n{").unwrap();
            if last {
                stop.store(true, SeqCst);
                match socket.read(&mut body) {
                    Ok(0) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => (),
                    _ => panic!("client kept a cancelled request open"),
                }
            } else {
                socket.write_all(b"}").unwrap();
            }
        }
    });
    let headers = [("Content-Type".into(), "application/json".into())];
    let stopped = || abort.load(SeqCst);
    let (status, received, body) = post(&url, &headers, b"{}", &stopped).unwrap();
    assert_eq!(status, 200);
    assert!(received.contains(&("mcp-session-id".into(), "synthetic".into())));
    assert_eq!(&body[..], b"{}");
    assert!(post(&url, &headers, b"{}", &stopped).is_none());
    server.join().unwrap();
}
