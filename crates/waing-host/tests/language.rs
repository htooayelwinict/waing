use serde_json::{Value, json};
use std::fs;
use waing_host::language::{self, Server, Session, select};

#[test]
fn selection() {
    let tmp = tempfile::tempdir().unwrap();
    let w = tmp.path().canonicalize().unwrap();
    let root = w.join("pkg");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("marker"), "").unwrap();
    fs::write(root.join("main.PY"), "one").unwrap();
    let servers = ["outer", "z", "a"].map(|name| Server {
        name,
        extensions: &[".py"],
        markers: if name == "outer" {
            &["missing"]
        } else {
            &["marker"]
        },
    });
    assert_eq!(
        select(&servers, &w, "pkg/main.PY".as_ref()),
        Ok(("z", root))
    );
    assert_eq!(
        select(&servers[..1], &w, "pkg/main.PY".as_ref()),
        Ok(("outer", w.clone()))
    );
    assert_eq!(
        select(&servers, &w, "pkg/main.txt".as_ref()),
        Err("no configured language server matches .txt".into())
    );
    assert_eq!(
        select(&servers, &w, "../escape.py".as_ref()),
        Err("language-service path escapes the workspace".into())
    );
}

// Disposable peer. Consume real outgoing JSON-RPC messages and respond by wire ID.
#[derive(Default)]
struct Peer {
    wire: Vec<Value>,
}
impl Peer {
    fn read(&mut self, c: &mut Session) {
        self.wire.extend(c.drain());
    }
    fn reply(
        &self,
        c: &mut Session,
        id: u64,
        result: Value,
    ) -> Option<(u64, Result<Value, language::RequestError>)> {
        assert!(self.wire.iter().any(|m| m["id"] == id));
        c.receive(json!({"jsonrpc":"2.0","id":id,"result":result}))
    }
}
#[test]
fn ids() {
    let mut c = Session::default();
    let mut peer = Peer::default();
    c.request("initialize", json!({}));
    c.request("hover", json!({"line":3}));
    peer.read(&mut c);
    assert_eq!(
        peer.wire,
        vec![
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
            json!({"jsonrpc":"2.0","id":2,"method":"hover","params":{"line":3}})
        ]
    );
    assert_eq!(
        peer.reply(&mut c, 2, json!("second")),
        Some((2, Ok(json!("second"))))
    );
    assert_eq!(
        peer.reply(&mut c, 1, json!("first")),
        Some((1, Ok(json!("first"))))
    );
    assert_eq!(peer.reply(&mut c, 1, json!("late")), None);
}
#[test]
fn cancellation() {
    let mut c = Session::default();
    let mut peer = Peer::default();
    c.request("hold", json!({}));
    peer.read(&mut c);
    c.cancel(1);
    c.cancel(1);
    peer.read(&mut c);
    assert_eq!(
        peer.wire.last(),
        Some(&json!({"jsonrpc":"2.0","method":"$/cancelRequest","params":{"id":1}}))
    );
    assert_eq!(peer.wire.len(), 2);
    assert_eq!(peer.reply(&mut c, 1, json!("late")), None);
    assert_eq!(c.request("hover", Value::Null), Some(2));
    // TL-9: a request cancelled before it was written is dropped; the server
    // never saw its ID, so it is told nothing.
    c.cancel(2);
    assert_eq!(c.drain(), Vec::<Value>::new());
    assert_eq!(c.receive(json!({"jsonrpc":"2.0","id":2,"result":"never"})), None);
    // A shutdown that was never written leaves the session usable.
    c.shutdown();
    let id = c.drain().last().unwrap()["id"].as_u64().unwrap();
    c.shutdown();
    assert_eq!(c.drain(), Vec::<Value>::new());
    assert_eq!(id, 3);
    let mut d = Session::default();
    d.shutdown();
    d.cancel(1);
    assert_eq!(d.drain(), Vec::<Value>::new());
    assert_eq!(d.request("hover", Value::Null), Some(2));
}
#[test]
fn versions() {
    let mut c = Session::default();
    for text in ["one", "one", "two"] {
        c.sync("file:///main.PY", "python", text);
    }
    assert_eq!(
        c.drain(),
        vec![
            json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":"file:///main.PY","languageId":"python","version":1,"text":"one"}}}),
            json!({"jsonrpc":"2.0","method":"textDocument/didChange","params":{"textDocument":{"uri":"file:///main.PY","version":2},"contentChanges":[{"text":"two"}]}})
        ]
    );
}
#[test]
fn diagnostics() {
    let mut c = Session::default();
    let mut peer = Peer::default();
    let params = json!({"textDocument":{"uri":"file:///main.PY"}});
    c.request("textDocument/diagnostic", params.clone());
    c.advance_generation();
    assert_eq!(c.receive(json!({"jsonrpc":"2.0","method":"textDocument/publishDiagnostics","params":{"version":1,"uri":"file:///main.PY","diagnostics":[{"message":"stale"}]}})),None);
    // TL-17: a reply from before the generation moved is refused and the
    // request is not sent again (Python manager.py:139-140).
    assert_eq!(
        c.receive(json!({"jsonrpc":"2.0","id":1,"result":"stale"})),
        Some((
            1,
            Err(language::RequestError {
                code: None,
                message: "stale language server generation".into()
            })
        ))
    );
    peer.read(&mut c);
    assert_eq!(peer.wire.len(), 1, "{:?}", peer.wire);
    c.request("textDocument/diagnostic", params.clone());
    peer.read(&mut c);
    assert_eq!(
        peer.reply(&mut c, 2, json!("fresh")),
        Some((2, Ok(json!("fresh"))))
    );
}
#[test]
fn shutdown() {
    let mut c = Session::default();
    let mut peer = Peer::default();
    for uri in ["file:///z", "file:///a"] {
        c.sync(uri, "python", "one");
    }
    c.drain();
    c.shutdown();
    c.shutdown();
    peer.read(&mut c);
    assert_eq!(
        peer.wire,
        vec![
            json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":"file:///a"}}}),
            json!({"jsonrpc":"2.0","method":"textDocument/didClose","params":{"textDocument":{"uri":"file:///z"}}}),
            json!({"jsonrpc":"2.0","method":"shutdown","params":null,"id":1})
        ]
    );
    peer.reply(&mut c, 1, Value::Null);
    c.shutdown();
    assert_eq!(c.request("hover", Value::Null), None);
    assert_eq!(
        c.drain(),
        vec![json!({"jsonrpc":"2.0","method":"exit","params":null})]
    );
}

#[test]
fn request_error() {
    let mut c = Session::default();
    c.request("hover", json!({}));
    let failure = |id: u64| json!({"jsonrpc":"2.0","id":id,"error":{"code":-32001,"message":"fixture failure"}});
    assert_eq!(
        c.receive(failure(1)),
        Some((
            1,
            Err(language::RequestError {
                code: Some(-32001),
                message: "fixture failure".into()
            })
        ))
    );
    c.shutdown();
    c.drain();
    c.receive(failure(2));
    assert_eq!(
        c.drain(),
        vec![json!({"jsonrpc":"2.0","method":"exit","params":null})]
    );
}

#[test]
fn initialized() {
    let mut c = Session::default();
    c.request("initialize", json!({}));
    c.drain();
    c.receive(json!({"jsonrpc":"2.0","id":1,"result":{"capabilities":{}}}));
    assert_eq!(
        c.drain(),
        vec![json!({"jsonrpc":"2.0","method":"initialized","params":{}})]
    );
    assert_eq!(c.request("hover", Value::Null), Some(2));
}

/// LSP-K5, Python `settings_manager.py:868-881`: a trusted project's server
/// replaces the person's of the same name in place; any other is added.
#[test]
fn a_projects_servers_are_laid_over_the_persons_by_name() {
    use serde_json::json;
    let entry = |name: &str, command: &str, suffix: &str| {
        json!({"name": name, "command": command, "languages": ["x"], "extensions": {suffix: "x"}})
    };
    let personal = json!([entry("python", "/bin/py", ".py"), entry("notes", "/bin/md", ".md"), {"name": "broken"}]);
    let project = json!([entry("rust", "/bin/rs", ".rs"), entry("python", "/bin/py-project", ".py"), {"name": "worse"}]);
    let names = |list: &[waing_host::language::ServerConfig]| -> Vec<(String, String)> {
        list.iter().map(|c| (c.name.clone(), c.command.clone())).collect()
    };
    let pair = |name: &str, command: &str| (name.to_owned(), command.to_owned());

    let (alone, errors) = waing_host::language::layered(&personal, None, None);
    assert_eq!(names(&alone), [pair("python", "/bin/py"), pair("notes", "/bin/md")]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    let (both, errors) = waing_host::language::layered(&personal, Some(&project), None);
    assert_eq!(names(&both), [pair("python", "/bin/py-project"), pair("notes", "/bin/md"), pair("rust", "/bin/rs")]);
    assert!(errors[0].starts_with("Invalid languageServers[2]") && errors[1].starts_with("Invalid languageServers[2]"), "{errors:?}");
    assert_eq!(errors.len(), 2);
}
