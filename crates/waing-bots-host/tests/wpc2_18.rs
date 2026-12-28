#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{
    Host,
    bot_mcp::*,
    ingress::Caller,
    open,
    turns::{Audience, Scope},
};
use waing_bots_wire::{Actor, Command, decode};
use serde_json::json;
use std::{fs, os::unix::fs::PermissionsExt};

fn profile() -> (tempfile::TempDir, Host, Scope) {
    let d = tempfile::tempdir().unwrap();
    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    let data=br#"{"action":"bots.create","target":"local","expected_revision":0,"major":1,"operation_id":"mcp","name":"Scout"}"#;
    let frame = [&(data.len() as u32).to_be_bytes()[..], data].concat();
    let actor = Actor {
        bot: "local".into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    };
    h.apply(Command {
        actor,
        request: decode(&frame).unwrap(),
    })
    .unwrap();
    let bot = fs::read_dir(d.path().join("bots/homes"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .file_name()
        .into_string()
        .unwrap();
    let scope = Scope {
        host: "local".into(),
        session: h.chats(&bot, Audience::Owner).home("claude").unwrap().id,
        bot,
        audience: Audience::Owner,
    };
    (d, h, scope)
}
fn owner<'a>(h: &'a Host, s: &'a Scope) -> BotMcp<'a> {
    BotMcp::open(h, s, Some(Caller::Person), false).unwrap()
}
use Catalog::{Bot, Host as Shared};
#[test]
fn preview_allocates_free_names_and_refuses_to_save_credentials_without_a_vault() {
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    m.add(Bot, "linear", &json!({"command":"dummy"})).unwrap();
    let paste = r#"{"mcpServers":{"linear":{"url":"https://mcp.linear.app/mcp","headers":{"Authorization":"sentinel-secret"}},"linear-2":{"command":"npx","env":{"TOKEN":"sentinel-secret"}},"skip":{"type":"sse","url":"https://example.org"}}}"#;
    let p = m.preview(Bot, paste).unwrap();
    assert_eq!(
        p.iter()
            .map(|v| (v.name.as_str(), v.transport))
            .collect::<Vec<_>>(),
        [
            ("linear-2", Transport::Http),
            ("linear-2-2", Transport::Command)
        ]
    );
    assert!(!format!("{p:?}").contains("sentinel-secret"));
    assert_eq!(
        m.preview(
            Bot,
            "https://mcp.linear.app/mcp\nFOO=1 npx -y @scope/server-postgres"
        )
        .unwrap()[1]
            .name,
        "postgres"
    );
    assert_eq!(
        m.preview(Bot, "codex mcp add ctx --url https://mcp.context7.com/mcp")
            .unwrap()[0]
            .name,
        "ctx"
    );
    assert_eq!(
        m.preview(Bot, "claude mcp add fs -- npx server-filesystem")
            .unwrap()[0]
            .name,
        "fs"
    );
    assert_eq!(m.list(Bot).unwrap().len(), 1);
    for bad in [
        json!({"url":"https://user:sentinel-secret@host/"}),
        json!({"command":"run","env":{"TOKEN":"sentinel-secret"}}),
        json!({"url":"https://host/","headers":{"X-Key":"sentinel-secret"}}),
    ] {
        let err = m.add(Bot, "bad", &bad).unwrap_err();
        assert!(!format!("{err:?}").contains("sentinel-secret"));
    }
    let bytes = fs::read(d.path().join("bots/bots.sqlite3")).unwrap();
    assert!(!bytes.windows(15).any(|x| x == b"sentinel-secret"));
}

#[test]
fn consent_is_origin_bound_and_commands_stay_inert_until_the_exact_revision_is_approved() {
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    let marker = d.path().join("invoked");
    let cfg = json!({"command":"/usr/bin/touch","args":[marker]});
    let entry = m.add(Bot, "files", &cfg).unwrap();
    assert!(m.launch("claude").unwrap().servers().is_empty());
    assert!(!marker.exists());
    for (actor, look) in [
        (None, false),
        (Some(Caller::PairedAgent), false),
        (Some(Caller::LocalCli), false),
        (Some(Caller::Person), true),
    ] {
        if let Ok(other) = BotMcp::open(&h, &s, actor, look) {
            assert!(other.set_host_servers(true).is_err());
            assert!(other.approve(&entry, true).is_err());
            assert!(other.remove(&entry).is_err());
        }
    }
    let foreign = Scope {
        audience: Audience::Teammate("Eve".into()),
        ..s.clone()
    };
    assert!(BotMcp::open(&h, &foreign, Some(Caller::Person), false).is_err());
    let unknown = Scope {
        bot: "absent".into(),
        ..s.clone()
    };
    assert!(BotMcp::open(&h, &unknown, Some(Caller::Person), false).is_err());
    m.approve(&entry, true).unwrap();
    let launch = m.launch("claude").unwrap();
    assert_eq!(launch.servers()[0].name, "files");
    let side = Scope {
        session: h
            .chats(&s.bot, Audience::Owner)
            .side("claude", "claude", &[], false)
            .unwrap()
            .id,
        ..s.clone()
    };
    assert!(owner(&h, &side).connect(&launch, "files").is_err());
    assert!(!marker.exists());
    let Endpoint::Command { program, args } = m.connect(&launch, "files").unwrap() else {
        panic!()
    };
    assert!(
        std::process::Command::new(program)
            .args(args)
            .status()
            .unwrap()
            .success()
    );
    assert!(marker.exists());
    let edited = m.update(&entry, &json!({"command":"changed"})).unwrap();
    assert!(m.approve(&entry, true).is_err());
    assert!(m.remove(&entry).is_err());
    assert!(m.connect(&launch, "files").is_err());
    assert!(m.launch("claude").unwrap().servers().is_empty());
    m.approve(&edited, true).unwrap();
    let updated = m.launch("claude").unwrap();
    m.remove(&edited).unwrap();
    assert!(m.stale(&updated).unwrap());
    assert!(m.launch("claude").unwrap().servers().is_empty());
}

#[test]
fn revoked_opt_in_cannot_be_restored_by_a_stale_home_or_restarted_host() {
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    let entry = m
        .add(Shared, "web", &json!({"url":"https://example.org/mcp"}))
        .unwrap();
    m.approve(&entry, true).unwrap();
    assert!(m.launch("claude").unwrap().servers().is_empty());
    let first = m.set_host_servers(true).unwrap();
    assert_eq!(m.set_host_servers(true).unwrap(), first);
    let launch = m.launch("claude").unwrap();
    assert!(matches!(
        m.connect(&launch, "web").unwrap(),
        Endpoint::Http(_)
    ));
    assert!(m.set_host_servers(false).unwrap() > first);
    assert!(m.connect(&launch, "web").is_err());
    m.set_host_servers(true).unwrap();
    assert!(m.connect(&launch, "web").is_err());
    let latest = m.launch("claude").unwrap();
    drop(h);
    let h = open(d.path()).unwrap();
    let m = owner(&h, &s);
    assert!(m.connect(&latest, "web").is_err());
    assert_eq!(m.launch("claude").unwrap().servers().len(), 1);
}

#[test]
fn scoped_discovery_prefers_own_tools_and_only_restarts_affected_sessions() {
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    let own = m.add(Bot, "same", &json!({"command":"own"})).unwrap();
    let shadow = m.add(Shared, "same", &json!({"command":"host"})).unwrap();
    let scoped = m.add(Shared, "docs", &json!({"command":"docs"})).unwrap();
    m.visibility(
        &scoped,
        &Visibility {
            agents_off: vec!["codex".into()],
            workspaces: Some(vec!["repo1".into()]),
            shared_process: true,
        },
    )
    .unwrap();
    for server in [&own, &shadow, &scoped] {
        m.approve(server, true).unwrap();
    }
    m.set_host_servers(true).unwrap();
    let before = m.launch("claude").unwrap();
    assert_eq!(before.servers().len(), 1);
    let Endpoint::Command { program, .. } = m.connect(&before, "same").unwrap() else {
        panic!()
    };
    assert_eq!(program, "own");
    m.remove(&shadow).unwrap();
    assert!(!m.stale(&before).unwrap());
    m.bind_workspace(Some("repo1")).unwrap();
    assert!(m.stale(&before).unwrap());
    let current = m.launch("claude").unwrap();
    assert_eq!(current.servers()[1].name, "docs");
    assert!(current.servers()[1].shared_process);
    let side = Scope {
        session: h
            .chats(&s.bot, Audience::Owner)
            .side("claude", "codex", &[], false)
            .unwrap()
            .id,
        ..s.clone()
    };
    let m2 = owner(&h, &side);
    let codex = m2.launch("codex").unwrap();
    assert_eq!(codex.servers().len(), 1);
    let changed = m.update(&scoped, &json!({"command":"docs2"})).unwrap();
    m.approve(&changed, true).unwrap();
    assert!(!m2.stale(&codex).unwrap());
    assert!(m.stale(&current).unwrap());
    assert!(m.launch("claude").unwrap().servers()[1].shared_process);
    m.bind_workspace(None).unwrap();
    assert_eq!(m.launch("claude").unwrap().servers().len(), 1);
    assert!(!m.agent_files_allowed("codex").unwrap());
    m.allow_agent_files("codex", true).unwrap();
    assert!(m.agent_files_allowed("codex").unwrap());
}

#[test]
fn sign_out_during_start_settles_and_late_callback_never_reopens_an_attempt() {
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    let web = m
        .add(Bot, "docs", &json!({"url":"https://example.com/mcp"}))
        .unwrap();
    assert!(m.sign_in(&web).is_err());
    m.approve(&web, true).unwrap();
    let start = m.sign_in(&web).unwrap();
    m.sign_out(&web).unwrap();
    assert_eq!(m.status(&start).unwrap(), SignIn::Failed);
    assert!(m.ready(&start).is_err());
    let next = m.sign_in(&web).unwrap();
    m.ready(&next).unwrap();
    let side = Scope {
        session: h
            .chats(&s.bot, Audience::Owner)
            .side("claude", "claude", &[], false)
            .unwrap()
            .id,
        ..s.clone()
    };
    assert!(owner(&h, &side).finish(&next).is_err());
    let last = m.sign_in(&web).unwrap();
    assert_eq!(m.status(&next).unwrap(), SignIn::Failed);
    assert!(m.finish(&next).is_err());
    m.cancel(&last).unwrap();
    assert_eq!(m.status(&last).unwrap(), SignIn::Failed);
    let ok = m.sign_in(&web).unwrap();
    m.ready(&ok).unwrap();
    assert_eq!(m.status(&ok).unwrap(), SignIn::Waiting);
    let old = m.launch("claude").unwrap();
    m.finish(&ok).unwrap();
    assert_eq!(m.status(&ok).unwrap(), SignIn::Done);
    assert!(m.finish(&ok).is_err());
    assert!(m.stale(&old).unwrap());
    let removed = m.sign_in(&web).unwrap();
    m.remove(&web).unwrap();
    assert!(m.finish(&removed).is_err());
    assert_eq!(m.status(&removed).unwrap(), SignIn::Failed);
}

#[test]
fn diagnostics_join_by_scope_cancel_only_the_last_waiter_and_bound_results() {
    use std::time::Duration;
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    let a = m.problems("claude", true).unwrap();
    let b = m.problems("claude", true).unwrap();
    let all = m.problems("claude", false).unwrap();
    assert!(a.leader());
    assert!(!b.leader());
    assert!(all.leader());
    assert!(!m.cancel_problems(&a).unwrap());
    m.set_host_servers(true).unwrap();
    let changed = m.problems("claude", true).unwrap();
    assert!(changed.leader());
    assert!(m.cancel_problems(&b).unwrap());
    assert!(m.cancel_problems(&changed).unwrap());
    let limits = CheckBudget::new(Duration::from_secs(1)).unwrap();
    assert!(limits.accept(2 * 1024 * 1024 + 1).is_err());
    assert!(limits.accept(1024).is_ok());
    let expired = CheckBudget::new(Duration::from_millis(1)).unwrap();
    std::thread::sleep(Duration::from_millis(3));
    assert!(expired.accept(1).is_err());
}

#[test]
fn killed_host_keeps_the_revoke_and_does_not_restart_a_server() {
    const CHILD: &str = "WPC2_18_REVOKE_CHILD";
    if let Some(root) = std::env::var_os(CHILD) {
        let root = std::path::PathBuf::from(root);
        let h = open(&root).unwrap();
        let s = Scope {
            host: "local".into(),
            bot: fs::read_to_string(root.join("id")).unwrap(),
            session: fs::read_to_string(root.join("session")).unwrap(),
            audience: Audience::Owner,
        };
        let m = owner(&h, &s);
        m.set_host_servers(false).unwrap();
        fs::write(root.join("revoked"), "ok").unwrap();
        loop {
            std::thread::park()
        }
    }
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    let marker = d.path().join("invoked");
    let entry = m
        .add(
            Shared,
            "local",
            &json!({"command":"/usr/bin/touch","args":[marker]}),
        )
        .unwrap();
    m.approve(&entry, true).unwrap();
    m.set_host_servers(true).unwrap();
    assert_eq!(m.launch("claude").unwrap().servers().len(), 1);
    fs::write(d.path().join("id"), &s.bot).unwrap();
    fs::write(d.path().join("session"), &s.session).unwrap();
    drop(h);
    let mut child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "killed_host_keeps_the_revoke_and_does_not_restart_a_server",
        ])
        .env(CHILD, d.path())
        .spawn()
        .unwrap();
    for _ in 0..500 {
        if d.path().join("revoked").exists() || child.try_wait().unwrap().is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    let _ = child.kill();
    let status = child.wait().unwrap();
    assert!(d.path().join("revoked").exists());
    assert_eq!(status.code(), None);
    let h = open(d.path()).unwrap();
    assert!(owner(&h, &s).launch("claude").unwrap().servers().is_empty());
    assert!(!marker.exists());
}

#[test]
fn unknown_and_ambiguous_config_is_never_silently_converted_to_a_command() {
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    for src in [
        "",
        "https://user:secret@host/path",
        "claude mcp add x --transport sse https://example.com",
        "npx $(echo fail)",
        "node \"unterminated",
        "codex mcp add x --url ${SECRET}",
    ] {
        assert!(m.preview(Bot, src).is_err());
    }
    let jsonc = r#"{
 // host config
 "mcpServers": {
 "my.server": {"httpUrl": "https://example.com/mcp"},
 },
 }"#;
    assert_eq!(m.preview(Bot, jsonc).unwrap()[0].name, "my-server");
    for cfg in [
        json!({"command":"abc","url":"https://example.org"}),
        json!({"command":"program","args":[1]}),
        json!({"command":"program","unexpected":"field"}),
        json!({"url":"https://example.com/?api_key=secret"}),
    ] {
        assert!(m.add(Bot, "bad", &cfg).is_err());
    }
}

#[test]
fn bot_cannot_inspect_or_revoke_another_bots_private_catalog() {
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    let own = m.add(Bot, "mine", &json!({"command":"local"})).unwrap();
    m.approve(&own, true).unwrap();
    let launch = m.launch("claude").unwrap();
    let data=br#"{"action":"bots.create","target":"local","expected_revision":1,"major":1,"operation_id":"mcp2","name":"Other"}"#;
    let frame = [&(data.len() as u32).to_be_bytes()[..], data].concat();
    let actor = Actor {
        bot: "local".into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    };
    h.apply(Command {
        actor,
        request: decode(&frame).unwrap(),
    })
    .unwrap();
    let id = fs::read_dir(d.path().join("bots/homes"))
        .unwrap()
        .filter_map(|f| f.ok()?.file_name().into_string().ok())
        .find(|v| v.len() == 32 && *v != s.bot)
        .unwrap();
    let other = Scope {
        session: h.chats(&id, Audience::Owner).home("claude").unwrap().id,
        bot: id,
        ..s.clone()
    };
    let m2 = owner(&h, &other);
    assert!(m2.list(Bot).unwrap().is_empty());
    assert!(m2.connect(&launch, "mine").is_err());
    assert!(m2.remove(&own).is_err());
    assert!(m2.approve(&own, false).is_err());
    assert!(m.connect(&launch, "mine").is_ok());
    m.approve(&own, false).unwrap();
    m.approve(&own, true).unwrap();
    assert!(m.connect(&launch, "mine").is_err());
}

#[test]
fn session_must_be_the_durable_owner_chat_with_its_real_agent() {
    let (_d, h, s) = profile();
    let foreign = h
        .chats(&s.bot, Audience::Teammate("eve".into()))
        .home("claude")
        .unwrap();
    let forged = Scope {
        session: foreign.id,
        ..s.clone()
    };
    assert!(BotMcp::open(&h, &forged, Some(Caller::Person), false).is_err());
    let m = owner(&h, &s);
    assert!(m.launch("codex").is_err());
    let active = m.launch("claude").unwrap();
    h.set_team_blocked(true).unwrap();
    assert!(m.launch("claude").is_err());
    assert!(m.connect(&active, "web").is_err());
    m.set_host_servers(false).unwrap();
}

#[test]
fn owner_can_review_the_candidate_and_consumers_share_only_their_own_check_result() {
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    let e = m
        .add(
            Bot,
            "docs",
            &json!({"command":"stdio","args":["--path","documents"]}),
        )
        .unwrap();
    let details = m.details(&e).unwrap();
    assert_eq!(details.target, "stdio");
    assert_eq!(details.argument_count, 2);
    assert!(m.launch("claude").unwrap().servers().is_empty());
    m.approve(&e, true).unwrap();
    let first = m.problems("claude", false).unwrap();
    let second = m.problems("claude", false).unwrap();
    let remote = m.problems("claude", true).unwrap();
    assert!(m.result(&second).unwrap().is_none());
    assert!(m.complete(&second, &["docs"]).is_err());
    assert!(m.complete(&first, &["unknown"]).is_err());
    assert!(m.complete(&remote, &["docs"]).is_err());
    m.complete(&first, &["docs"]).unwrap();
    assert_eq!(m.result(&second).unwrap().unwrap(), ["docs"]);
    assert!(m.result(&remote).unwrap().is_none());
    assert!(m.problems("claude", false).unwrap().leader());
    assert!(m.complete(&first, &[]).is_err());
}

#[test]
fn command_credentials_are_rejected_before_storage_and_never_become_preview_names() {
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    let saved = m.add(Bot, "safe", &json!({"command":"dummy"})).unwrap();
    for args in [
        json!(["--api-key", "sentinel-secret"]),
        json!(["--token=sentinel-secret"]),
        json!(["-H", "Authorization: Bearer sentinel-secret"]),
        json!(["https://example.com?key=sentinel-secret"]),
    ] {
        let cfg = json!({"command":"npx","args":args});
        assert!(m.add(Bot, "bad", &cfg).is_err());
        assert!(m.update(&saved, &cfg).is_err());
    }
    for value in [
        "npx --token sentinel-secret my-package",
        r#"{"command":"uvx","args":["--api-key","sentinel-secret"]}"#,
    ] {
        let preview = m.preview(Bot, value);
        assert!(!format!("{preview:?}").contains("sentinel"));
    }
    for file in fs::read_dir(d.path().join("bots")).unwrap().flatten() {
        if file
            .file_name()
            .to_string_lossy()
            .starts_with("bots.sqlite3")
        {
            assert!(
                !fs::read(file.path())
                    .unwrap()
                    .windows(15)
                    .any(|x| x == b"sentinel-secret")
            );
        }
    }
}

#[test]
fn revocation_invalidates_pending_and_completed_diagnostics() {
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    let e = m
        .add(Bot, "docs", &json!({"url":"https://example.com"}))
        .unwrap();
    m.approve(&e, true).unwrap();
    let done = m.problems("claude", false).unwrap();
    m.complete(&done, &["docs"]).unwrap();
    let pending = m.problems("claude", false).unwrap();
    m.approve(&e, false).unwrap();
    assert!(m.complete(&pending, &["docs"]).is_err());
    assert!(m.result(&done).is_err());
}

#[test]
fn positional_credentials_are_not_public_command_configuration() {
    let (d, h, s) = profile();
    let m = owner(&h, &s);
    let saved = m
        .add(
            Bot,
            "safe",
            &json!({"command":"npx","args":["-y","@scope/server-filesystem","/tmp"]}),
        )
        .unwrap();
    for cfg in [
        json!({"command":"redis-cli","args":["AUTH","sentinel-secret"]}),
        json!({"command":"custom","args":["sentinel-secret"]}),
        json!({"command":"uvx","args":["server","sentinel-secret"]}),
    ] {
        assert!(m.add(Bot, "bad", &cfg).is_err());
        assert!(m.update(&saved, &cfg).is_err());
    }
    for file in fs::read_dir(d.path().join("bots")).unwrap().flatten() {
        if file
            .file_name()
            .to_string_lossy()
            .starts_with("bots.sqlite3")
        {
            assert!(
                !fs::read(file.path())
                    .unwrap()
                    .windows(15)
                    .any(|x| x == b"sentinel-secret")
            );
        }
    }
}

#[cfg(feature = "connectors")]
#[test]
fn remote_schema_is_scoped_to_an_approved_connector_and_live_launch() {
    let (_d, h, s) = profile();
    let m = owner(&h, &s);
    let remote = m.add(Bot, "notes", &json!({"url":"https://example.org/mcp"})).unwrap();
    let local = m.add(Bot, "files", &json!({"command":"dummy"})).unwrap();
    let before = m.launch("claude").unwrap();
    assert!(m.remote_schema(&before, "notes").is_err());
    m.approve(&remote, true).unwrap();
    m.approve(&local, true).unwrap();
    let approved = m.launch("claude").unwrap();
    assert!(m.remote_schema(&approved, "files").is_err());
    let schema = m.remote_schema(&approved, "notes").unwrap();
    assert_eq!(schema["properties"]["server"]["enum"], json!(["notes"]));
    assert!(!schema.to_string().contains("example.org"));
    m.remove(&remote).unwrap();
    assert!(m.remote_schema(&approved, "notes").is_err());
}

#[cfg(feature="connectors")]
#[test]
fn remote_dispatch_is_bound_to_one_session_and_rechecks_during_discovery() {
    use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}};
    let (_d,h,s)=profile();
    let m=owner(&h,&s);
    let entry=m.add(Bot,"docs",&json!({"url":"https://example.org/mcp"})).unwrap();
    m.approve(&entry,true).unwrap();
    let launch=m.launch("claude").unwrap();
    let calls=Arc::new(AtomicUsize::new(0));
    let count=calls.clone();
    let h2=h.clone();
    let scope=s.clone();
    let mut session=m.remote(launch,"docs",Arc::new(move |_,_,bytes,stopped|{
        assert!(!stopped());
        count.fetch_add(1,Ordering::SeqCst);
        let v:serde_json::Value=serde_json::from_slice(bytes).unwrap();
        let other=owner(&h2,&scope);
        other.approve(&other.list(Bot).unwrap()[0],false).unwrap();
        assert!(stopped());
        Some((200,vec![],json!({"jsonrpc":"2.0","id":v["id"],"result":{}}).to_string().into_bytes()))
    }),|r|r["operation"]=="tools.list").unwrap();
    let op="a".repeat(32);
    let request=json!({"server":"docs","operation":"tools.list"});
    assert!(session.call(&op,&request,&AtomicBool::new(false)).is_err());
    assert_eq!(calls.load(Ordering::SeqCst),1);
    assert!(session.call(&op,&request,&AtomicBool::new(false)).is_err());
    assert_eq!(calls.load(Ordering::SeqCst),1);
}

#[cfg(feature="connectors")]
#[test]
fn lost_tool_reply_requires_reconciliation_but_an_explicit_tool_error_settles() {
    use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering::SeqCst}};
    let (_d,h,s)=profile();
    let m=owner(&h,&s);
    let entry=m.add(Bot,"docs",&json!({"url":"https://example.org/mcp"})).unwrap();
    m.approve(&entry,true).unwrap();
    let effects=Arc::new(AtomicUsize::new(0));
    let request=json!({"server":"docs","operation":"tools.call","name":"record","arguments":{}});
    let stop=AtomicBool::new(false);
    for (lost,id,expected) in [(true,"a","recovery_required"),(false,"b","operation_settled")] {
        let count=effects.clone();
        let mut session=m.remote(m.launch("claude").unwrap(),"docs",Arc::new(move |_,_,bytes,_|{
            let v:serde_json::Value=serde_json::from_slice(bytes).unwrap();
            let result=match v["method"].as_str().unwrap(){
                "initialize"=>json!({"protocolVersion":"2025-06-18","capabilities":{"tools":{}}}),
                "notifications/initialized"=>return Some((202,vec![],vec![])),
                "tools/list"=>json!({"tools":[{"name":"record","inputSchema":{"type":"object"}}]}),
                "tools/call"=>{
                    count.fetch_add(1,SeqCst);
                    if lost {return None;}
                    json!({"content":[{"type":"text","text":"ConnectError"}],"isError":true})
                }
                _=>panic!("unexpected exchange"),
            };
            Some((200,vec![],json!({"jsonrpc":"2.0","id":v["id"],"result":result}).to_string().into_bytes()))
        }),|_|true).unwrap();
        let op=id.repeat(32);
        assert!(session.call(&op,&request,&stop).unwrap().is_error);
        assert_eq!(session.call(&op,&request,&stop).err().unwrap().code,expected);
        session.close();
    }
    assert_eq!(effects.load(SeqCst),2);
}
