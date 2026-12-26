use integrations::*;
use policy::{Mode, Policy, Scope};
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    rc::Rc,
    sync::atomic::{AtomicBool, Ordering},
};
use waing_host::integrations;
use waing_host::policy;

#[derive(Default)]
struct Server {
    log: Rc<RefCell<Vec<String>>>,
    second: &'static str,
    cycle: bool,
    fail: bool,
    interrupt: bool,
    output: Output,
}
impl McpServer for Server {
    fn list_tools(&mut self, cursor: Option<&str>, _: &AtomicBool) -> Result<Page, Error> {
        self.log.borrow_mut().push(format!("list:{cursor:?}"));
        let name = if cursor.is_none() {
            "echo"
        } else {
            self.second
        };
        Ok(Page {
            tools: vec![Tool {
                name: name.into(),
                input_schema: json!({"type":"object","properties":{"query":{"type":"string"}}}),
            }],
            next: (self.cycle || cursor.is_none()).then(|| "next".into()),
        })
    }
    fn call_tool(
        &mut self,
        name: &str,
        args: &Value,
        signal: &AtomicBool,
    ) -> Result<Output, Error> {
        self.log.borrow_mut().push(format!("{name}:{args}"));
        if self.fail {
            return Err(Error::Disconnected);
        }
        if self.interrupt {
            signal.store(true, Ordering::SeqCst)
        }
        Ok(self.output.clone())
    }
    fn shutdown(&mut self) {
        self.log.borrow_mut().push("close".into())
    }
}
fn server() -> Server {
    Server {
        second: "lookup",
        output: Output {
            text: "ok".into(),
            ..Default::default()
        },
        ..Default::default()
    }
}
fn connect(s: Server) -> Boundary<Server> {
    Boundary::new("docs", Some(s), true).unwrap()
}
fn call(name: &str) -> Request<'_> {
    Request::Call(name, json!({"query":"hi"}))
}
fn run(b: &mut Boundary<Server>, r: Request) -> Result<Reply, Error> {
    b.dispatch(
        r,
        &mut Policy::new(Mode::Enforce, []),
        &AtomicBool::new(false),
        |_| Some(Scope::Once),
    )
}

#[test]
fn discovery() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    assert_eq!(
        run(&mut b, Request::List),
        Ok(Reply::Names(vec!["echo".into(), "lookup".into()]))
    );
    assert_eq!(
        run(&mut b, Request::Describe("lookup")),
        Ok(Reply::Schema(
            json!({"type":"object","properties":{"query":{"type":"string"}}})
        ))
    );
    assert_eq!(log.borrow().len(), 2);
}

#[test]
fn cycle() {
    let mut s = server();
    s.cycle = true;
    let mut b = connect(s);
    for _ in 0..2 {
        assert_eq!(run(&mut b, Request::List), Err(Error::Catalog))
    }
}

#[test]
fn unknown() {
    let mut b = connect(server());
    assert_eq!(run(&mut b, call("missing")), Err(Error::Unknown))
}

#[test]
fn invalid_arguments() {
    let mut b = connect(server());
    assert_eq!(
        run(&mut b, Request::Call("echo", json!(1))),
        Err(Error::Arguments)
    )
}

#[test]
fn denial() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    let mut p = Policy::new(
        Mode::Enforce,
        [
            policy::Effect::Read,
            policy::Effect::Write,
            policy::Effect::Execute,
        ],
    );
    for r in [Request::List, call("echo")] {
        assert_eq!(
            b.dispatch(r, &mut p, &AtomicBool::new(false), |_| Some(Scope::Deny)),
            Err(Error::Denied)
        );
    }
    assert!(log.borrow().is_empty())
}

#[test]
fn approved() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    let mut digest = String::new();
    let result = b.dispatch(
        call("echo"),
        &mut Policy::new(Mode::Enforce, []),
        &AtomicBool::new(false),
        |d| {
            digest = d.into();
            Some(Scope::Once)
        },
    );
    assert_eq!(
        digest,
        policy::fingerprint(
            &json!({"server":"docs","operation":"tools.call","name":"echo","arguments":{"query":"hi"}})
        )
    );
    assert_eq!(result, Ok(Reply::Result(server().output)));
    assert_eq!(
        &*log.borrow(),
        &[
            "list:None",
            "list:Some(\"next\")",
            "echo:{\"query\":\"hi\"}"
        ]
    );
}

#[test]
fn namespace() {
    let mut p = Policy::new(Mode::Enforce, []);
    let signal = AtomicBool::new(false);
    let mut b = connect(server());
    let mut other = Boundary::new("other", Some(server()), true).unwrap();
    b.dispatch(call("echo"), &mut p, &signal, |_| Some(Scope::Session))
        .unwrap();
    b.dispatch(call("echo"), &mut p, &signal, |_| None).unwrap();
    assert_eq!(
        other.dispatch(call("echo"), &mut p, &signal, |_| None),
        Err(Error::Denied)
    );
    assert_eq!(
        b.dispatch(call("lookup"), &mut p, &signal, |_| None),
        Err(Error::Denied)
    );
}

#[test]
fn filtered() {
    let mut b = connect(server());
    b.restrict("docs", &["tools.list", "tools.call:lookup"])
        .unwrap();
    assert_eq!(
        run(&mut b, Request::List),
        Ok(Reply::Names(vec!["lookup".into()]))
    );
    run(&mut b, call("lookup")).unwrap();
}

#[test]
fn hidden() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    b.restrict("docs", &["tools.call:echo"]).unwrap();
    for r in [call("lookup"), Request::List, Request::Describe("echo")] {
        assert_eq!(run(&mut b, r), Err(Error::Denied))
    }
    assert!(log.borrow().is_empty());
}

#[test]
fn narrowing() {
    let mut b = connect(server());
    b.restrict("docs", &["tools.list", "tools.call:echo"])
        .unwrap();
    for (id, op) in [
        ("other", "tools.list"),
        ("docs", "tools.call:*"),
        ("docs", "tools.call:lookup"),
    ] {
        assert_eq!(b.restrict(id, &[op]), Err(Error::Denied))
    }
    b.restrict("docs", &["tools.list"]).unwrap();
    assert_eq!(run(&mut b, call("echo")), Err(Error::Denied));
}

#[test]
fn failure() {
    let mut s = server();
    s.fail = true;
    let log = s.log.clone();
    let mut b = connect(s);
    assert_eq!(run(&mut b, call("echo")), Err(Error::Disconnected));
    assert_eq!(run(&mut b, Request::List), Err(Error::Disconnected));
    assert_eq!(
        log.borrow()
            .iter()
            .filter(|v| v.starts_with("echo:"))
            .count(),
        1
    );
    b.reconnect(server());
    run(&mut b, call("echo")).unwrap();
}

#[test]
fn replacement() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    run(&mut b, Request::List).unwrap();
    let mut next = server();
    next.second = "new";
    b.reconnect(next);
    assert_eq!(run(&mut b, call("lookup")), Err(Error::Unknown));
    run(&mut b, call("new")).unwrap();
    assert_eq!(log.borrow().last().unwrap(), "close");
}

#[test]
fn cancelled() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    assert_eq!(
        b.dispatch(
            call("echo"),
            &mut Policy::new(Mode::Disabled, []),
            &AtomicBool::new(true),
            |_| None
        ),
        Err(Error::Cancelled)
    );
    assert!(log.borrow().is_empty());
}

#[test]
fn interrupted() {
    let mut s = server();
    s.interrupt = true;
    assert_eq!(run(&mut connect(s), call("echo")), Err(Error::Cancelled))
}

#[test]
fn shutdown() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    b.disconnect();
    b.disconnect();
    drop(b);
    assert_eq!(&*log.borrow(), &["close"]);
}

#[test]
fn unavailable() {
    assert!(matches!(
        Boundary::<Server>::new("docs", None, true),
        Err(Error::Unavailable)
    ))
}

#[test]
fn untrusted() {
    assert!(matches!(
        Boundary::new("docs", Some(server()), false),
        Err(Error::Unavailable)
    ))
}

#[test]
fn output() {
    for text in ["é".repeat(26000), "a\n".repeat(2001)] {
        let mut s = server();
        s.output.text = text;
        assert_eq!(run(&mut connect(s), call("echo")), Err(Error::Output))
    }
}

#[test]
fn spill() {
    let mut s = server();
    s.output.source_bytes = 60000;
    s.output.artifact_id = Some("invalid".into());
    assert_eq!(run(&mut connect(s), call("echo")), Err(Error::Output));
    let mut s = server();
    s.output.source_bytes = 60000;
    s.output.artifact_id = Some(format!("artifact-{}", "a".repeat(32)));
    run(&mut connect(s), call("echo")).unwrap();
}

#[test]
fn secret() {
    let mut s = server();
    s.output.text = "echo synthetic-marker".into();
    assert_eq!(
        run(
            &mut connect(s),
            Request::Call("echo", json!({"secret":"synthetic-marker"}))
        ),
        Err(Error::Output)
    )
}

#[test]
fn revoked_during_approval() {
    let s = server();
    let log = s.log.clone();
    let mut b = connect(s);
    b.restrict("docs", &["tools.list", "tools.call:echo"])
        .unwrap();
    let revoked = b.revocation();
    let reply = b.dispatch(
        call("echo"),
        &mut Policy::new(Mode::Enforce, []),
        &AtomicBool::new(false),
        |_| {
            revoked.revoke();
            Some(Scope::Once)
        },
    );
    assert_eq!(reply, Err(Error::Denied));
    assert!(log.borrow().is_empty());
}

#[test]
fn cancelled_connection_is_discarded() {
    let mut s = server();
    s.interrupt = true;
    let mut b = connect(s);
    let _ = run(&mut b, call("echo"));
    assert_eq!(run(&mut b, Request::List), Err(Error::Disconnected));
}

#[test]
fn line_boundaries() {
    for sep in ["\r", "\u{2028}", "\r\n"] {
        for count in [2000, 2001] {
            let mut s = server();
            s.output.text = format!("a{sep}").repeat(count);
            assert_eq!(
                run(&mut connect(s), call("echo")).map(|_| ()),
                if count == 2000 {
                    Ok(())
                } else {
                    Err(Error::Output)
                }
            );
        }
    }
}

#[test]
fn metadata_secret() {
    let mut s = server();
    s.output.artifact_id = Some("synthetic-marker".into());
    assert_eq!(
        run(
            &mut connect(s),
            Request::Call("echo", json!({"secret":"synthetic-marker"}))
        ),
        Err(Error::Output)
    );
}
