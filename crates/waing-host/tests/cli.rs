use cli::{Bots, Exit, Inspection, Mode, Package, Request};
use contracts::*;
use waing_host::runtime;
use waing_host::{cli, contracts};
fn exit(code: i32) -> Exit {
    Exit {
        code,
        stdout: String::new(),
        stderr: String::new(),
    }
}
fn run(argv: &[&str]) -> Exit {
    cli::main(argv, "3.3.2", |_| exit(41))
}
fn check(argv: &[&str], want: Request<'_>, code: i32) {
    let mut dispatched = false;
    assert_eq!(
        cli::main(argv, "3.3.2", |got| {
            dispatched = true;
            assert_eq!(got, want);
            exit(code)
        }),
        exit(code)
    );
    assert!(dispatched)
}

#[test]
fn reserved() {
    for (action, kind) in [
        ("list", Bots::List),
        ("bots.list", Bots::List),
        ("bots.create", Bots::Create),
        ("bots.update", Bots::Update),
        ("bots.delete", Bots::Delete),
        ("settings.update", Bots::Settings),
    ] {
        check(
            &["bots", "--action", action, "--json"],
            Request::Bots(kind, true),
            0,
        )
    }
    check(&["bots"], Request::Bots(Bots::Home, false), 0)
}

#[test]
fn literals() {
    for (args, text) in [
        (&["--", "bots"][..], "bots"),
        (&["bots", "list"], "bots list"),
        (&["bots list"], "bots list"),
        (&["--mode", "print", "bots"], "bots"),
        (&["--", "--version"], "--version"),
        (&["--", "list"], "list"),
    ] {
        check(
            args,
            Request::Launch(Mode::Print, text.into(), Default::default()),
            41,
        )
    }
}

#[test]
fn packages() {
    for (argv, action) in [
        (&["list", "--json"][..], Package::List),
        (&["remove", "sample"], Package::Remove("sample")),
        (&["update"], Package::Update(None)),
        (&["config", "--add", "sample"], Package::Add("sample")),
        (&["config", "--remove", "sample"], Package::Drop("sample")),
        (&["config"], Package::Config),
    ] {
        check(
            argv,
            Request::Package {
                action,
                options: Default::default(),
                local: false,
                json: argv[0] == "list",
            },
            17,
        )
    }
    check(
        &["install", "sample", "--local", "--offline"],
        Request::Package {
            action: Package::Install("sample"),
            options: cli::Options {
                offline: true,
                ..Default::default()
            },
            local: true,
            json: false,
        },
        1,
    )
}

#[test]
fn inspections() {
    check(
        &["coordination", "status", "--run", "r", "--json"],
        Request::Coordination(Inspection::Status("r"), true),
        1,
    );
    check(
        &["coordination", "peek", "--worker", "w"],
        Request::Coordination(Inspection::Peek("w"), false),
        0,
    )
}

#[test]
fn version() {
    assert_eq!(
        run(&["--help", "--version"]),
        Exit {
            stdout: "waing 3.3.2\n".into(),
            ..exit(0)
        }
    )
}

#[test]
fn help() {
    let out = run(&["--help", "--list-models"]);
    assert_eq!(out.code, 0);
    assert!(
        out.stdout.contains("usage: waing")
            && out.stdout.contains("--mode")
            && !out.stdout.contains("coordination-worker")
    )
}

#[test]
fn resolve_interrupted() {
    check(
        &["--resolve-interrupted", "chat.jsonl", "checked by hand"],
        Request::Resolve("chat.jsonl", Some("checked by hand".into())),
        1,
    );
    // A note that is not quoted keeps every word (R1A-18).
    check(
        &["--resolve-interrupted", "chat.jsonl", "checked", "by", "hand"],
        Request::Resolve("chat.jsonl", Some("checked by hand".into())),
        1,
    );
    let both = run(&["--export", "a.jsonl", "--resolve-interrupted", "b.jsonl"]);
    assert_eq!(both.code, 2, "{both:?}");
    assert!(
        both.stderr.contains("--export") && both.stderr.contains("--resolve-interrupted"),
        "{both:?}"
    );
    check(
        &["--resolve-interrupted=chat.jsonl"],
        Request::Resolve("chat.jsonl", None),
        0,
    );
    let help = run(&["-h"]).stdout;
    assert!(help.contains("--resolve-interrupted CHAT"), "{help}");
}

#[test]
fn export() {
    check(
        &["--export", "a", "b", "--list-models"],
        Request::Export("a", Some("b")),
        1,
    )
}

#[test]
fn lists() {
    check(
        &["--list-models", "--list-providers"],
        Request::Providers(Default::default()),
        0,
    );
    check(&["--list-models"], Request::Models(Default::default()), 0)
}

#[test]
fn modes() {
    for (args, mode, text, code) in [
        (&["--mode=json", "hello"][..], Mode::Json, "hello", 42),
        (&["--mode", "rpc", "hello"], Mode::Rpc, "", 43),
        (&[], Mode::Interactive, "", 44),
        (
            &["--mode", "interactive", "hello"],
            Mode::Print,
            "hello",
            41,
        ),
        (&["--plain", "hello"], Mode::Print, "hello", 41),
        (
            &["--mode", "json", "--mode", "print", "hello"],
            Mode::Print,
            "hello",
            41,
        ),
    ] {
        check(
            args,
            Request::Launch(mode, text.into(), Default::default()),
            code,
        )
    }
}

#[test]
fn options() {
    check(
        &[
            "--no-tools",
            "-t",
            "read,research",
            "--research",
            "--mcp",
            "-xt",
            "other",
            "hello",
        ],
        Request::Launch(
            Mode::Print,
            "hello".into(),
            cli::Options {
                allowed: Some(vec!["read", "research", "mcp"]),
                excluded: vec!["other"],
                additional: vec!["mcp", "research"],
                ..Default::default()
            },
        ),
        41,
    )
}
macro_rules! invalid {($($name:ident:[$($arg:literal),*]),*)=>{$(#[test]fn $name(){let out=run(&[$($arg),*]);assert_eq!(out.code,2);assert!(!out.stderr.is_empty()&&out.stdout.is_empty())})*}}
invalid!(bad_bot:["bots","--action","invalid"],extra_bot:["bots","--action","list","extra"],missing_source:["install"],missing_run:["coordination","status"],missing_print:["--mode","print"],missing_json:["--mode","json"],resume:["-r","inspect"],conflict:["--mode","print","--plain","hello"],session:["--no-session","-r"],unknown:["--unknown"],tokens:["--max-tokens","0"],excluded:["--mcp","--exclude-tools","mcp","hello"]);

#[test]
fn pipe() {
    let mut seen = vec![];
    let out = cli::plain(" hi \n\nbye\n/quit\nignored\n", |p| {
        seen.push(p.to_owned());
        Exit {
            stdout: "done\n".into(),
            ..exit(0)
        }
    });
    assert_eq!(seen, ["hi", "bye"]);
    assert_eq!(
        out,
        Exit {
            stdout: "waing> done\nwaing> waing> done\nwaing> ".into(),
            ..exit(0)
        }
    );
    check(
        &["--plain"],
        Request::Launch(Mode::Plain, String::new(), Default::default()),
        0,
    )
}

#[test]
fn ordinary() {
    let owner = Owner::open(Config {
        version: (1, 0),
        principal: "member".into(),
        policy_revision: 1,
        required: vec![],
    })
    .unwrap();
    let h = owner
        .session(SessionSpec::Create(SessionKey {
            id: SessionId::new("session").unwrap(),
            generation: 1,
        }))
        .unwrap();
    let driver = runtime::Offline::default();
    let out = cli::main(&["--offline", "hello"], "3.3.2", |req| {
        let Request::Launch(Mode::Print, text, _) = req else {
            panic!()
        };
        let r = cli::execute(&h, 1, OperationId::new("op").unwrap(), text, &driver).unwrap();
        let OperationState::Terminal { result, .. } = h.lookup(r.operation).unwrap() else {
            panic!()
        };
        let trace: serde_json::Value = serde_json::from_str(&result).unwrap();
        let fixtures: serde_json::Value =
            serde_json::from_str(include_str!("../../../tests/parity/fixtures/traces.json"))
                .unwrap();
        let approval = &fixtures["approval"];
        assert_eq!(trace["transcript"][0]["content"], approval["input"]);
        assert_eq!(trace["result"], approval["messages"][3][2][0]);
        assert_eq!(trace["result"], "done");
        exit(0)
    });
    assert_eq!(out.code, 0);
    assert_eq!(driver.calls(), 1)
}

#[test]
fn full_help() {
    let text = run(&["-h"]).stdout;
    assert!(text.starts_with("usage: waing [-h] [--version] [--cwd CWD]"));
    for flag in [
        "--no-session",
        "--conversation-log",
        "--image PATH",
        "--thinking THINKING",
        "--exclude-tools",
        "--no-approve",
    ] {
        assert!(text.contains(flag), "{flag}")
    }
}

#[test]
fn mode_diagnostic() {
    for mode in ["print", "json"] {
        assert!(
            run(&["--mode", mode])
                .stderr
                .contains(&format!("--mode {mode} requires a prompt"))
        )
    }
}

#[test]
fn bots_diagnostic() {
    assert!(
        run(&["bots", "--action"])
            .stderr
            .starts_with("usage: waing bots [--action")
    )
}

#[test]
fn cwd_errors() {
    let cwd = std::env::current_dir().unwrap();
    for (name, reason) in [
        ("absent-dir-26-17", "does not exist"),
        ("Cargo.toml", "is not a directory"),
    ] {
        let path = cwd.join(name);
        assert_eq!(
            run(&["--cwd", path.to_str().unwrap(), "--plain", "inspect"]),
            Exit {
                stderr: format!("Error: working directory {reason}: {}\n", path.display()),
                ..exit(1)
            }
        )
    }
}

#[test]
fn resources() {
    for key in ["extension", "skill", "prompt-template", "theme", "image"] {
        let out = run(&[&format!("--{key}"), "absent-resource-26-17", "inspect"]);
        assert_eq!(out.code, 2);
        assert!(out.stderr.contains(&format!("{key} path does not exist: ")))
    }
}
