use super::*;
use waing_bots_wire::{Actor, Command};
use std::{collections::BTreeMap, os::unix::fs::symlink};

fn owner_home() -> (tempfile::TempDir, Host, Scope) {
    let dir = crate::test_profile();
    let host = crate::open(&dir.path().join("profile")).unwrap();
    let bytes = br#"{"action":"bots.create","name":"Scout","major":1,"target":"local","operation_id":"create","expected_revision":0}"#;
    let request = waing_bots_wire::decode(&[&(bytes.len() as u32).to_be_bytes()[..], bytes].concat())
        .unwrap();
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
    let (_, created) = host.execute(Command { actor, request }).unwrap();
    let bot = created["bot"]["id"].as_str().unwrap().to_owned();
    let session = host.chats(&bot, Audience::Owner).home("claude").unwrap().id;
    let scope = Scope { bot, session, audience: Audience::Owner, host: "local".into() };
    (dir, host, scope)
}

#[test]
fn indirect_roster_creation_does_not_offer_the_personal_welcome() {
    let (_dir, host, scope) = owner_home();
    assert_eq!(host.owner_setup(&scope, "11111111111111111111111111111111").unwrap_err().code,
               "stale_revision");
    assert!(host.kickoff_status(&scope).unwrap().is_none());
}

#[test]
fn validate_choices_before_creating_or_replacing_a_launch() {
    let choices = BTreeMap::from([
        ("fastMode".into(), "false".into()),
        ("serviceTier".into(), "standard".into()),
        ("interactionMode".into(), "plan".into()),
        ("personality".into(), "short".into()),
        ("future".into(), "ignored".into()),
    ]);
    let valid = BotLaunch::from_choices("codex", Some("model"), &choices).unwrap();
    assert_eq!(valid.fast_mode, Some(false));
    assert_eq!(valid.service_tier.as_deref(), Some("standard"));
    assert_eq!(valid.model.as_deref(), Some("model"));
    assert!(BotLaunch::from_choices("unknown", None, &choices).is_err());
    assert!(BotLaunch::from_choices("codex", Some(&"😀".repeat(129)), &choices).is_err());
    for (key, value) in [
        ("effort", "x".repeat(65)),
        ("fastMode", "1".into()),
        ("personality", "a\0b".into()),
        ("interactionMode", "other".into()),
        ("permissionMode", "plan".into()),
        ("model", "hidden".into()),
        ("__proto__", "x".into()),
    ] {
        assert!(BotLaunch::from_choices("claude", None, &BTreeMap::from([(key.into(), value)])).is_err());
    }
    let many = (0..33).map(|i| (i.to_string(), "v".into())).collect();
    assert!(BotLaunch::from_choices("claude", None, &many).is_err());
    let (_dir, host, scope) = owner_home();
    host.update_bot_setup(&scope, &valid).unwrap();
    let bad = BotLaunch { effort: Some("".into()), ..valid.clone() };
    assert!(host.update_bot_setup(&scope, &bad).is_err());
    assert!(host.save_bot_launch(&scope, &valid, &TemplatePlan::default(), &["p"; 21]).is_err());
    assert_eq!(host.bot_launch(&scope.bot).unwrap(), valid);
}

#[test]
fn owner_setup_survives_reopen_and_never_transfers_options_to_another_agent() {
    let (dir, host, scope) = owner_home();
    assert!(host.configured_bot_launch(&scope.bot).unwrap().is_none());
    assert_eq!(host.bot_launch(&scope.bot).unwrap().agent, "claude");
    let launch = BotLaunch {
        agent: "claude".into(), model: Some("m".into()), effort: Some("small".into()),
        fast_mode: Some(true), service_tier: Some("fast".into()), ..Default::default()
    };
    let plan = TemplatePlan { template: Some("work"), skills: vec!["triage"], ..Default::default() };
    host.save_bot_launch(&scope, &launch, &plan, &["p"]).unwrap();
    let explicit = host.configured_bot_launch(&scope.bot).unwrap().unwrap();
    assert_eq!(explicit.agent, "claude");
    assert_eq!(explicit.fast_mode, Some(true));
    let mut changed = launch.clone();
    changed.model = Some("m2".into());
    let other = Scope { audience: Audience::Teammate("guest".into()), ..scope.clone() };
    assert!(host.update_bot_setup(&other, &changed).is_err());
    host.update_bot_setup(&scope, &changed).unwrap();
    drop(host);
    let host = crate::open(&dir.path().join("profile")).unwrap();
    let saved = host.bot_launch(&scope.bot).unwrap();
    assert_eq!(saved.model, changed.model);
    assert_eq!(saved.fast_mode, Some(true));
    assert_eq!(saved.service_tier, changed.service_tier);
    assert_eq!(saved.template.as_deref(), Some("work"));
    assert_eq!(saved.skills, ["triage"]);
    assert_eq!(saved.projects, ["p"]);
    let chats = host.chats(&scope.bot, Audience::Owner);
    let side = chats.side("claude", "codex", &[], false).unwrap();
    chats.adopt(&scope.session, &side.id, "claude", true).unwrap();
    let adopted = host.bot_launch(&scope.bot).unwrap();
    assert_eq!(adopted.agent, "codex");
    assert!(adopted.fast_mode.is_none() && adopted.service_tier.is_none());
    assert_eq!(adopted.skills, saved.skills);
}

#[test]
fn initial_look_and_generate_anchor_preserve_the_seen_revision() {
    assert!(validate_launch_look(Some("upload:fake"), None, None).is_err());
    assert!(validate_launch_look(None, Some("Bad Outfit"), None).is_err());
    assert!(validate_launch_look(None, None, Some("#abcdef0")).is_err());
    assert!(validate_launch_look(Some("mascot:S2"), Some("future"), Some("#abcdef")).is_ok());
    for index in 0..40 {
        let chosen = pick_mascot(Some("mascot:A1"), index);
        assert_ne!(chosen, "mascot:A1");
        assert_ne!(chosen, "mascot:S2");
        assert!(mascot(&chosen).is_some());
    }
    let (_dir, host, scope) = owner_home();
    let seen = host.picture(&scope.bot).unwrap().stamp;
    host.set_picture(&scope.bot, Some("mascot:B1"), None, None, None).unwrap();
    assert_eq!(host.generation_stamp(&scope.bot, &seen).unwrap(), seen);
    host.start_first_run(&scope, Some(START_SETUP)).unwrap();
    let job = host.claim_kickoff(&scope, Trigger::Created).unwrap().unwrap();
    assert_eq!(job.text, START_SETUP);
}

#[test]
fn skill_views_resolve_host_ids_in_order_and_attribute_real_folders_once() {
    let (dir, host, scope) = owner_home();
    let add = |folder: &Path, name: &str| {
        fs::create_dir_all(folder).unwrap();
        fs::write(folder.join("SKILL.md"), format!("---\nname: {name}\ndescription: help\n---\n")).unwrap();
    };
    let repo = dir.path().join("repo");
    add(&repo.join(".claude/skills/work"), "Project");
    let registry = [
        SkillRepository { id: "r", name: "Remote", source: Project::Remote },
        SkillRepository { id: "p", name: "Local", source: Project::Local(&repo) },
    ];
    let rows = scan_skill_projects(&["missing", "r", "p", "p"], &registry).unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0].status, "missing");
    assert_eq!(rows[0].name, "missing");
    assert_eq!(rows[1].status, "remote");
    assert!(rows[1].skills.is_empty() && rows[1].skills_dir.is_none());
    assert_eq!(rows[2].skills[0].name, "Project");
    assert_eq!(rows[2].skills_dir, Some(repo.join(".claude/skills")));
    assert_eq!(rows[3].repo_id, "p");
    assert!(scan_skill_projects(&["p"; 501], &registry).is_err());
    let home = dir.path().join("profile/bots/homes").join(&scope.bot);
    add(&home.join("skills/work"), "Own");
    add(&home.join(".agents/skills/other"), "Agent only");
    fs::create_dir_all(home.join(".claude/skills")).unwrap();
    symlink(home.join("skills/work"), home.join(".claude/skills/link")).unwrap();
    symlink(home.join("skills/work"), home.join(".agents/skills/link")).unwrap();
    symlink(home.join(".agents/skills/other"), home.join("skills/alias")).unwrap();
    let own = host.own_skill_view(&scope.bot).unwrap();
    assert_eq!(own.skills.len(), 1);
    assert_eq!(own.skills[0].name, "Own");
    assert_eq!(own.skills[0].loaded_by, ["claude", "agents"]);
    assert_eq!(own.agent_only.len(), 1);
    assert_eq!(own.agent_only[0].loaded_by, ["agents"]);
}
