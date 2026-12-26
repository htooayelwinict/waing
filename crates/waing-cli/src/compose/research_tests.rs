use super::*;

#[test]
fn research_tool_selection_preserves_explicit_subset_and_independent_mcp() {
    use waing_host::cli::{self, Request};
    use crate::features::{mcp::Mcp, research};
    use waing_host::integrations::proxy::Proxy;
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    let proxy = Proxy::new(root, root, false, None, Box::new(|_| None))
        .with_http(std::sync::Arc::new(|_, _, _| panic!("selection sent a request")));
    let evidence = research::bind(
        research::SERVER,
        true,
        |_, _| panic!("selection requested approval"),
        |_, _, _| panic!("selection launched research"),
    ).unwrap().unwrap();
    assert!(evidence.configured_proxy().is_none());
    let mut features = Features::default();
    features.parts.push(Box::new(Mcp { proxy: std::sync::Mutex::new(proxy) }));
    features.parts.push(evidence);
    for (index, feature) in features.parts.iter().enumerate() {
        features.tools.extend(feature.tools().into_iter().map(|tool| (index, tool)));
    }
    assert!(features.tool("research").is_some() && features.tool("mcp").is_some());
    let cases: &[(&[&str], &[&str])] = &[
        (&[], &["read", "bash", "edit", "write"]),
        (&["--no-tools"], &[]),
        (&["--research"], &["read", "bash", "edit", "write", "research"]),
        (&["--mcp"], &["read", "bash", "edit", "write", "mcp"]),
        (&["--tools", "research", "--research"], &["research"]),
        (&["--no-tools", "--research"], &["research"]),
        (&["--no-tools", "--research", "--mcp"], &["mcp", "research"]),
        (
            &["--tools", "read,bash", "--research"],
            &["read", "bash", "research"],
        ),
        (
            &["--mcp", "--research"],
            &["read", "bash", "edit", "write", "mcp", "research"],
        ),
        (
            &["--exclude-tools", "mcp", "--research"],
            &["read", "bash", "edit", "write", "research"],
        ),
    ];
    for &(argv, expected) in cases {
        let mut dispatched = false;
        let exit = cli::main(argv, env!("CARGO_PKG_VERSION"), |req| {
            let Request::Launch(_, _, o) = req else {
                panic!("expected launch")
            };
            dispatched = true;
            assert_eq!(
                tools(&o, true, &features, false),
                expected,
                "{argv:?}"
            );
            Exit {
                code: 0,
                stdout: String::new(),
                stderr: String::new(),
            }
        });
        assert!(dispatched, "{argv:?}: {}", exit.stderr);
    }
    let exit = cli::main(
        &["--research", "--exclude-tools", "research"],
        env!("CARGO_PKG_VERSION"),
        |_| panic!("conflicting flags reached the model"),
    );
    assert_ne!(exit.code, 0);
    assert!(exit.stderr.contains("--research cannot be combined with --exclude-tools research"));
}

#[test]
fn a_project_cannot_shadow_the_approved_research_skill() {
    let tmp = tempfile::tempdir().unwrap();
    let expected = tmp.path().join("installed.md");
    let other = tmp.path().join("other.md");
    for path in [&expected, &other] {
        std::fs::write(
            path,
            "---\nname: researching-with-evidence\ndescription: Guide\n---\n",
        )
        .unwrap();
    }
    let features = Features::default();
    let found = |p: &Path| skills(&[p.to_str().unwrap()], None, &features);
    assert!(research_skill_matches(&found(&expected), Some(&expected)));
    assert!(!research_skill_matches(&found(&other), Some(&expected)));
    assert!(!research_skill_matches(&[], Some(&expected)));
    assert!(!research_skill_matches(&found(&expected), None));
}
