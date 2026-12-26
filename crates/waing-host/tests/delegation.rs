use waing_host::delegation::*;

#[test]
fn disabled() {
    let mut session = Session::new(false);
    assert_eq!(
        session.spawn(Request::new("a", "reviewer", "inspect")),
        Err(Error::Disabled)
    );
    assert_eq!(session.active(), 0);
}

#[test]
fn denied() {
    let mut session = Session::new(true);
    let mut req = Request::new("a", "reviewer", "inspect");
    req.backend = "unknown";
    assert_eq!(session.spawn(req), Err(Error::UnregisteredBackend));
    assert_eq!(session.active(), 0);
}
fn request<'a>(id: &'a str) -> Request<'a> {
    Request::new(id, "reviewer", id)
}

#[test]
fn invalid_role() {
    assert_eq!(
        Session::new(true).spawn(Request::new("a", "bad/name", "inspect")),
        Err(Error::Invalid)
    );
}
#[test]
fn invalid_id() {
    assert_eq!(
        Session::new(true).spawn(request("a/b")),
        Err(Error::Invalid)
    );
}
#[test]
fn normalized_role() {
    let mut s = Session::new(true);
    s.spawn(Request::new("a", " provider-loop__ reviewer ", "inspect"))
        .unwrap();
    assert_eq!(s.task("a").unwrap().role, "provider-loop-reviewer");
}
#[test]
fn depth() {
    let mut r = request("a");
    r.depth = 2;
    assert_eq!(Session::new(true).spawn(r), Err(Error::Depth));
}
#[test]
fn timeout() {
    for seconds in [301, 0] {
        let mut r = request("a");
        r.seconds = seconds;
        assert_eq!(Session::new(true).spawn(r), Err(Error::Timeout));
    }
}
#[test]
fn role_timeout() {
    let mut r = request("a");
    r.role_seconds = 12;
    let mut s = Session::new(true);
    s.spawn(r).unwrap();
    assert_eq!(s.task("a").unwrap().seconds, 12);
}
#[test]
fn narrow_tools() {
    let parent = [
        Tool {
            name: "read",
            effects: &["read"],
        },
        Tool {
            name: "edit",
            effects: &["read", "write"],
        },
        Tool {
            name: "unknown",
            effects: &[],
        },
        Tool {
            name: "spawn_subagent",
            effects: &["read"],
        },
        Tool {
            name: "other",
            effects: &["read"],
        },
    ];
    let mut r = request("a");
    r.parent = &parent;
    r.tools = Some(&["read", "edit", "unknown", "spawn_subagent", "missing"]);
    r.effects = Some(&["read"]);
    let mut s = Session::new(true);
    s.spawn(r).unwrap();
    assert_eq!(s.task("a").unwrap().tools, ["read"]);
}
#[test]
fn empty_tools() {
    let mut r = request("a");
    r.parent = &[Tool {
        name: "read",
        effects: &["read"],
    }];
    r.tools = Some(&[]);
    let mut s = Session::new(true);
    s.spawn(r).unwrap();
    assert!(s.task("a").unwrap().tools.is_empty());
}
#[test]
fn duplicate_id() {
    let mut s = Session::new(true);
    s.spawn(request("a")).unwrap();
    assert_eq!(
        s.spawn(Request::new("a", "other", "new")),
        Err(Error::DuplicateId)
    );
    assert_eq!(s.task("a").unwrap().role, "reviewer");
}
#[test]
fn duplicate_signature() {
    let mut s = Session::new(true);
    let mut a = Request::new("a", "Code Reviewer", "read docs");
    a.context = "Part A";
    s.spawn(a).unwrap();
    let mut b = Request::new("b", "code_reviewer", " READ  docs ");
    b.context = "part   a";
    assert_eq!(s.spawn(b), Err(Error::DuplicateSpawn));
    s.begin_turn(true);
    s.spawn(b).unwrap();
}
#[test]
fn wave() {
    let mut s = Session::new(true);
    for id in ["a", "b", "c"] {
        s.spawn(request(id)).unwrap();
        s.finish(id, Output::new(id, "reviewer", "done")).unwrap();
    }
    assert_eq!(s.spawn(request("d")), Err(Error::TurnLimit));
    s.begin_turn(true);
    s.spawn(request("d")).unwrap();
}
#[test]
fn capacity() {
    let mut s = Session::new(true);
    for id in ["a", "b", "c"] {
        s.spawn(request(id)).unwrap();
    }
    s.begin_turn(true);
    assert_eq!(s.spawn(request("d")), Err(Error::Capacity));
    s.finish("a", Output::new("a", "reviewer", "done")).unwrap();
    s.spawn(request("d")).unwrap();
}
fn running() -> Session {
    let mut s = Session::new(true);
    s.spawn(request("a")).unwrap();
    s
}
#[test]
fn observation() {
    let mut s = running();
    assert_eq!(s.wait("a", false), Ok(Status::Running));
    assert_eq!(s.active(), 1);
}
#[test]
fn abort() {
    let mut s = running();
    assert_eq!(s.wait("a", true), Ok(Status::Cancelled));
    assert_eq!(s.active(), 1);
}
#[test]
fn cancellation_holds_capacity() {
    let mut s = running();
    s.spawn(request("b")).unwrap();
    s.spawn(request("c")).unwrap();
    s.cancel("a").unwrap();
    s.begin_turn(true);
    assert_eq!(s.spawn(request("d")), Err(Error::Capacity));
    s.finish("a", Output::new("a", "reviewer", "late")).unwrap();
    s.spawn(request("d")).unwrap();
}
#[test]
fn one_stop() {
    let mut s = running();
    s.cancel("a").unwrap();
    s.cancel("a").unwrap();
    s.finish("a", Output::new("a", "reviewer", "late")).unwrap();
    assert_eq!(s.stops(), &[("a".to_owned(), Status::Cancelled)]);
    assert_eq!(s.wait("a", false), Ok(Status::Cancelled));
    assert_eq!(s.active(), 0);
}
#[test]
fn deadline() {
    let mut s = running();
    s.advance(299);
    assert_eq!(s.wait("a", false), Ok(Status::Running));
    s.advance(1);
    assert_eq!(s.wait("a", false), Ok(Status::Timeout));
    assert_eq!(s.active(), 1);
    s.finish("a", Output::new("a", "reviewer", "late")).unwrap();
    assert_eq!(s.wait("a", true), Ok(Status::Timeout));
    assert_eq!(s.active(), 0);
}
#[test]
fn shutdown() {
    let mut s = running();
    s.shutdown();
    assert_eq!(s.wait("a", false), Ok(Status::Cancelled));
    s.begin_turn(true);
    assert_eq!(s.spawn(request("b")), Err(Error::Closed));
}
#[test]
fn closed() {
    let mut s = Session::new(true);
    s.shutdown();
    assert_eq!(s.spawn(request("b")), Err(Error::Closed));
}
#[test]
fn identity() {
    let mut s = running();
    s.finish("a", Output::new("b", "reviewer", "private"))
        .unwrap();
    assert_eq!(s.wait("a", false), Ok(Status::Failed));
}
#[test]
fn ownership() {
    let mut s = running();
    let mut other = Session::new(true);
    assert_eq!(other.wait("a", false), Err(Error::Unknown));
    assert_eq!(other.cancel("a"), Err(Error::Unknown));
    assert_eq!(s.wait("a", false), Ok(Status::Running));
}
#[test]
fn observation_timeout() {
    let mut s = running();
    assert!(s.observe("a").unwrap().timed_out);
    assert_eq!(s.active(), 1);
    s.finish("a", Output::new("a", "reviewer", "done")).unwrap();
    assert!(!s.observe("a").unwrap().timed_out);
    assert_eq!(s.cancel("a"), Ok(Status::Completed));
}
#[test]
fn role_identity() {
    let mut s = running();
    let mut o = Output::new("a", "reviewer", "private");
    o.role = "other".into();
    s.finish("a", o).unwrap();
    assert_eq!(s.wait("a", false), Ok(Status::Failed));
}
#[test]
fn backend_identity() {
    let mut s = running();
    let mut o = Output::new("a", "reviewer", "private");
    o.backend = "other".into();
    s.finish("a", o).unwrap();
    assert_eq!(s.wait("a", false), Ok(Status::Failed));
}
#[test]
fn preview() {
    let mut s = running();
    let mut o = Output::new("a", "reviewer", &"é".repeat(1001));
    o.failed = true;
    o.response = "private".into();
    s.finish("a", o).unwrap();
    let p = s.preview("a").unwrap();
    assert_eq!(p.summary, format!("{}\n... [truncated]", "é".repeat(982)));
    assert_eq!(p.status, Status::Failed);
}
#[test]
fn failed_output() {
    let mut s = running();
    let mut o = Output::new("a", "reviewer", "failed");
    o.failed = true;
    s.finish("a", o).unwrap();
    assert_eq!(s.preview("a").unwrap().status, Status::Failed);
}
#[test]
fn trace() {
    let mut s = running();
    let mut o = Output::new("a", "reviewer", "done");
    o.trace = (0..12)
        .map(|i| Trace {
            args: format!("{i}{}", "x".repeat(100)),
            result: "界".repeat(150),
        })
        .collect();
    s.finish("a", o).unwrap();
    let p = s.preview("a").unwrap();
    assert_eq!(p.trace_count, 12);
    assert_eq!(p.trace.len(), 3);
    assert_eq!(p.trace[0].args, format!("9{}...", "x".repeat(76)));
    assert_eq!(p.trace[2].result, format!("{}...", "界".repeat(117)));
}
#[test]
fn pages() {
    let mut s = running();
    let mut o = Output::new("a", "reviewer", "summary");
    o.response = "界".repeat(12000) + "TAIL";
    s.finish("a", o).unwrap();
    for (budget, n) in [
        (Budget::Short, 1200),
        (Budget::Medium, 6000),
        (Budget::Long, 12000),
    ] {
        let first = s.expand("a", Section::FinalResponse, budget, 0).unwrap();
        assert_eq!(first.next, Some(n));
        assert_eq!(first.text, "界".repeat(n));
        assert_eq!(first.total, 12004);
        let last = s
            .expand("a", Section::FinalResponse, budget, 12000)
            .unwrap();
        assert_eq!(last.text, "TAIL");
        assert_eq!(last.next, None);
    }
    assert_eq!(
        s.expand("a", Section::Summary, Budget::Short, 0)
            .unwrap()
            .text,
        "summary"
    );
    assert_eq!(
        s.expand("a", Section::FinalResponse, Budget::Long, usize::MAX)
            .unwrap()
            .text,
        ""
    );
    assert_eq!(Session::new(true).preview("a").err(), Some(Error::Unknown));
}
#[test]
fn fallback() {
    let mut s = running();
    s.finish("a", Output::new("a", "reviewer", " summary "))
        .unwrap();
    assert_eq!(
        s.expand("a", Section::FinalResponse, Budget::Short, 0)
            .unwrap()
            .text,
        "summary"
    );
}
#[test]
fn terminal_summary() {
    let mut s = running();
    s.cancel("a").unwrap();
    s.finish("a", Output::new("a", "reviewer", "late")).unwrap();
    assert_eq!(
        s.preview("a").map(|p| p.summary),
        Ok("Subagent cancelled.".into())
    );
}
#[test]
fn expired_summary() {
    let mut s = running();
    s.advance(300);
    assert_eq!(
        s.preview("a").map(|p| p.summary),
        Ok("Subagent timed out.".into())
    );
}
#[test]
fn mismatch_summary() {
    let mut s = running();
    s.finish("a", Output::new("b", "reviewer", "private"))
        .unwrap();
    assert_eq!(
        s.expand("a", Section::FinalResponse, Budget::Short, 0)
            .map(|p| p.text),
        Ok("Subagent backend failed: Subagent backend returned mismatched task_id: b".into())
    );
}
#[test]
fn pending() {
    assert_eq!(running().preview("a").err(), Some(Error::Unavailable));
}

#[test]
fn denied_model_overrides() {
    let args = serde_json::json!({"role":"reviewer","goal":"inspect docs","wait":false,"contextPack":"docs","timeoutSeconds":42,"backend":"internal"});
    let parsed: ModelArgs = serde_json::from_value(args.clone()).unwrap();
    assert!(!parsed.wait);
    let r = parsed.request("a");
    assert_eq!((r.seconds, r.context), (42, "docs"));
    let mut accepted = Vec::new();
    for field in ["allowedTools", "sandbox", "cwd", "id", "parent", "depth"] {
        let mut input = args.clone();
        input[field] = serde_json::json!("override");
        if serde_json::from_value::<ModelArgs>(input).is_ok() {
            accepted.push(field);
        }
    }
    assert!(accepted.is_empty(), "accepted {accepted:?}");
}

#[test]
fn a_validated_role_narrows_active_grants_preserving_parent_order_and_deadline() {
    let parent = [
        Tool { name: "grep", effects: &["read"] },
        Tool { name: "edit", effects: &["read", "write"] },
        Tool { name: "read", effects: &["read"] },
        Tool { name: "grep", effects: &["read"] },
        Tool { name: "spawn_subagent", effects: &["read"] },
        Tool { name: "unknown", effects: &[] },
    ];
    for (tools, effects, expected) in [
        (None, Some(&["read"][..]), vec!["grep", "read"]),
        (Some(&["read", "grep", "ls"][..]), None, vec!["grep", "read"]),
        (Some(&[][..]), None, vec![]),
        (None, Some(&[][..]), vec![]),
        (None, None, vec!["grep", "edit", "read"]),
    ] {
        let mut session = Session::new(true);
        let mut r = request("a");
        let active = ["grep", "edit", "read", "grep", "spawn_subagent", "unknown"].map(String::from);
        r.active = Some(&active);
        r.parent = &parent;
        r.tools = tools;
        r.effects = effects;
        r.role_seconds = 12;
        r.seconds = 20;
        session.spawn(r).unwrap();
        let task = session.task("a").unwrap();
        assert_eq!(task.tools, expected);
        assert_eq!(task.seconds, 12);
    }
}
