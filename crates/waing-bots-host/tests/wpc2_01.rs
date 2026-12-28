#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{
    Host,
    identity::*,
    turns::{Audience, Scope},
};
use waing_bots_wire::{Actor, Command};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::symlink, path::Path};

fn cmd(action: &str, target: &str, revision: u64, mut body: Value) -> Command {
    body["action"] = action.into();
    body["target"] = target.into();
    body["major"] = 1.into();
    body["operation_id"] = format!("op{revision}").into();
    body["expected_revision"] = revision.into();
    let data = serde_json::to_vec(&body).unwrap();
    let request =
        waing_bots_wire::decode(&[&(data.len() as u32).to_be_bytes()[..], &data].concat()).unwrap();
    let actor = Actor {
        bot: target.into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    };
    Command { actor, request }
}
fn profile() -> (tempfile::TempDir, Host, Scope) {
    let dir = tempfile::tempdir().unwrap();
    let h = waing_bots_host::open(&dir.path().join("profile")).unwrap();
    h.apply(cmd("bots.create", "local", 0, json!({"name":" One "})))
        .unwrap();
    let bot = fs::read_dir(dir.path().join("profile/bots/homes"))
        .unwrap()
        .filter_map(|f| f.ok()?.file_name().into_string().ok())
        .find(|id| id.len() == 32)
        .unwrap();
    let session_id = h.chats(&bot, Audience::Owner).home("claude").unwrap().id;
    let home = Scope {
        bot,
        host: "local".into(),
        session: session_id,
        audience: Audience::Owner,
    };
    (dir, h, home)
}

fn png(width: u32, height: u32) -> Vec<u8> {
    [
        b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".as_slice(),
        &width.to_be_bytes(),
        &height.to_be_bytes(),
    ]
    .concat()
}

#[test]
fn rename_preserves_edits_and_generation_stamp_but_a_b_a_invalidates_it() {
    let (dir, h, s) = profile();
    let b = &s.bot;
    let home = dir.path().join("profile/bots/homes").join(b);
    fs::write(home.join("SOUL.md"), "soul").unwrap();
    fs::write(home.join("MEMORY.md"), "memory").unwrap();
    let a = h
        .set_picture(b, Some("mascot:A1"), None, None, None)
        .unwrap();
    h.apply(cmd("bots.update", b, 1, json!({"name":" ONE "})))
        .unwrap();
    assert_eq!(fs::read_to_string(home.join("SOUL.md")).unwrap(), "soul");
    assert_eq!(
        fs::read_to_string(home.join("MEMORY.md")).unwrap(),
        "memory"
    );
    assert_eq!(h.picture(b).unwrap(), a);
    h.set_picture(b, Some("mascot:B1"), None, None, None)
        .unwrap();
    h.set_picture(b, Some("mascot:A1"), None, None, None)
        .unwrap();
    let current = h
        .set_picture(b, Some("mascot:A1"), None, None, None)
        .unwrap();
    assert_eq!(current.stamp.revision, a.stamp.revision + 3);
    drop(h);
    let h = waing_bots_host::open(&dir.path().join("profile")).unwrap();
    assert_eq!(
        h.upload_picture(b, Some(&a.stamp), &png(512, 512))
            .unwrap_err()
            .code,
        "bot_avatar_changed"
    );
    for bytes in [vec![], png(511, 511), png(512, 513), png(2001, 2001), {
        let mut p = png(512, 512);
        p.resize(2 * 1024 * 1024 + 1, 0);
        p
    }] {
        assert_eq!(
            h.upload_picture(b, None, &bytes).unwrap_err().code,
            "bot_avatar_invalid"
        );
    }
    std::thread::scope(|scope| {
        let try_upload = || h.upload_picture(b, Some(&current.stamp), &png(512, 512));
        let other = scope.spawn(try_upload);
        let one = try_upload();
        let two = other.join().unwrap();
        assert_ne!(one.is_ok(), two.is_ok());
    });
    assert_eq!(h.picture(b).unwrap().png, Some(png(512, 512)));
    let look = h
        .set_picture(b, None, Some("tie"), Some("#ffffff"), Some(&current.stamp))
        .unwrap();
    assert_eq!(look.avatar.as_deref(), Some("mascot:A1"));
    assert!(look.png.is_none());
    h.upload_picture(b, Some(&look.stamp), &png(512, 512))
        .unwrap();
    h.upload_picture(b, None, &png(600, 600)).unwrap();
    let manual = h
        .set_picture(b, None, Some("tie"), None, Some(&look.stamp))
        .unwrap();
    assert_eq!(manual.png, Some(png(600, 600)));
    let repaired = h.repair_picture(b, Some("mascot:G1")).unwrap();
    assert_ne!(repaired.stamp.epoch, manual.stamp.epoch);
    assert!(
        h.upload_picture(b, Some(&manual.stamp), &png(512, 512))
            .is_err()
    );
    fs::write(home.join("bot.json"), r#"{"id":"other"}"#).unwrap();
    assert!(h.picture(b).is_err());
    assert!(h.repair_picture(b, None).is_err());
}

#[test]
fn slack_icon_checks_current_look_enabled_switch_and_decoded_pixels() {
    let (_dir, h, s) = profile();
    let b = &s.bot;
    h.set_picture(
        b,
        Some("mascot:G1"),
        Some("hard-hat"),
        Some("#b3dbf4"),
        None,
    )
    .unwrap();
    let look = "v2-G1-plain-hard-hat";
    assert!(h.icon_wanted(b, look).unwrap().wanted);
    assert!(
        !h.store_icon(b, "v1-A1-plain-none", &[], |_| panic!())
            .unwrap()
    );
    assert!(h.store_icon(b, look, &png(512, 512), |_| false).is_err());
    let image = png(512, 512);
    assert!(h.store_icon(b, look, &image, |_| true).unwrap());
    assert_eq!(h.slack_icon(b).unwrap(), Some(image));
    assert!(!h.icon_wanted(b, look).unwrap().wanted);
    h.apply(cmd("settings.update", "local", 1, json!({"enabled":false})))
        .unwrap();
    assert!(!h.icon_wanted(b, look).unwrap().current);
    assert!(!h.store_icon(b, look, &[], |_| panic!()).unwrap());
}

#[test]
fn project_skills_scan_local_roots_metadata_and_case_safe_links() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let skill = |path: &str, name: &str| {
        let folder = root.join(path);
        fs::create_dir_all(&folder).unwrap();
        fs::write(
            folder.join("SKILL.md"),
            format!("---\nname: '{name}'\ndescription: >-\n  for   project\n  only\n---\nbody"),
        )
        .unwrap();
        folder
    };
    let fallback = skill(".claude/skills/a", "fallback");
    let agents = root.join(".agents/skills");
    fs::create_dir_all(agents.join("invalid")).unwrap();
    symlink(fallback.join("SKILL.md"), agents.join("invalid/SKILL.md")).unwrap();
    assert_eq!(
        scan_project(Project::Local(root)).skills[0].name,
        "fallback"
    );
    let first = skill(".agents/skills/src/deploy", "First");
    symlink(first, agents.join("alias")).unwrap();
    skill(".agents/skills/other/Deploy", "Second");
    skill(".agents/skills/disabled", "Disabled");
    let local = scan_project(Project::Local(root));
    assert_eq!(local.skills.len(), 3);
    assert_eq!(local.skills[0].description, "for project only");
    assert_eq!(scan_project(Project::Remote).status, "remote");
    assert_eq!(scan_project(Project::Missing).status, "missing");
    let links = skill_links(&[local], &["Disabled"]);
    assert_eq!(
        links.iter().map(|(l, _)| l.as_str()).collect::<Vec<_>>(),
        ["deploy", "Deploy-2"]
    );
}

#[test]
fn template_defaults_owner_launch_and_cross_scope_isolation() {
    let (dir, h, s) = profile();
    let catalog = [Template {
        id: "pr-review",
        skills: &["check", "triage"],
        schedules: &["daily"],
        first_steps: "pick repo",
        connectors: &["github"],
    }];
    let plan = template_plan(&catalog, "pr-review", &["triage", "unknown"]);
    assert_eq!(plan.skills, ["triage"]);
    assert_eq!(plan.paused_schedules, ["daily"]);
    assert_eq!(plan.first_steps, "pick repo");
    assert!(
        template_plan(&catalog, "newer", &["check"])
            .template
            .is_none()
    );
    assert!(template_suggestions().is_err());
    h.start_first_run(&s, Some("setup")).unwrap();
    let launch = BotLaunch {
        agent: "codex".into(),
        model: Some("model".into()),
        effort: Some("high".into()),
        ..Default::default()
    };
    h.save_bot_launch(&s, &launch, &plan, &["local-project"])
        .unwrap();
    assert!(
        h.save_bot_launch(
            &s,
            &BotLaunch {
                agent: "bad".into(),
                ..Default::default()
            },
            &plan,
            &[]
        )
        .is_err()
    );
    for other in [
        Scope {
            session: "side".into(),
            ..s.clone()
        },
        Scope {
            audience: Audience::Teammate("p".into()),
            ..s.clone()
        },
        Scope {
            host: "remote".into(),
            ..s.clone()
        },
    ] {
        assert!(!h.in_first_run(&other).unwrap());
        assert!(
            h.save_bot_launch(&other, &BotLaunch::default(), &plan, &[])
                .is_err()
        );
        assert!(h.claim_kickoff(&other, Trigger::Created).is_err());
        assert!(!h.first_reply(&other, true).unwrap());
    }
    assert!(!h.first_reply(&s, false).unwrap());
    drop(h);
    let h = waing_bots_host::open(&dir.path().join("profile")).unwrap();
    let found = h.bot_launch(&s.bot).unwrap();
    assert_eq!(found.agent, "codex");
    assert_eq!(found.model, launch.model);
    assert_eq!(found.template.as_deref(), Some("pr-review"));
    assert_eq!(found.skills, ["triage"]);
    assert_eq!(found.projects, ["local-project"]);
    assert!(h.in_first_run(&s).unwrap());
    assert!(h.first_reply(&s, true).unwrap());
    drop(h);
    let h = waing_bots_host::open(&dir.path().join("profile")).unwrap();
    assert!(!h.in_first_run(&s).unwrap());
    h.start_first_run(&s, Some("setup")).unwrap();
    assert!(h.claim_kickoff(&s, Trigger::Created).unwrap().is_none());
}

#[test]
fn takeover_skip_and_other_submissions_never_admit_automatic_kickoff() {
    let (_d, h, s) = profile();
    h.start_first_run(&s, None).unwrap();
    assert!(h.claim_kickoff(&s, Trigger::Created).unwrap().is_none());
    assert!(h.start_first_run(&s, Some("setup")).is_err());
    let (_d, h, s) = profile();
    h.start_first_run(&s, Some("setup")).unwrap();
    h.apply(cmd("settings.update", "local", 1, json!({"enabled":false})))
        .unwrap();
    assert_eq!(
        h.claim_kickoff(&s, Trigger::Created).unwrap_err().code,
        "bots_disabled"
    );
    h.apply(cmd("settings.update", "local", 2, json!({"enabled":true})))
        .unwrap();
    let job = h.claim_kickoff(&s, Trigger::Created).unwrap().unwrap();
    assert!(h.claim_kickoff(&s, Trigger::Created).unwrap().is_none());
    assert!(
        h.chats(&s.bot, Audience::Owner)
            .reset(&s.session, "pi", None, false)
            .is_err()
    );
    h.kickoff_observed(&s, &job.id, JobState::Rejected).unwrap();
    h.other_submission(&s, true).unwrap();
    assert!(h.claim_kickoff(&s, Trigger::Open).unwrap().is_none());
    let next = h.claim_kickoff(&s, Trigger::TryAgain).unwrap().unwrap();
    assert!(
        !h.kickoff_observed(&s, &job.id, JobState::EndedSilent)
            .unwrap()
    );
    h.kickoff_observed(&s, &next.id, JobState::EndedSilent)
        .unwrap();
    h.other_submission(&s, false).unwrap();
    assert!(h.claim_kickoff(&s, Trigger::TryAgain).unwrap().is_none());
}

fn crash_child(root: &Path, bot: String, phase: &str) {
    let h = waing_bots_host::open(&root.join("profile")).unwrap();
    let session_id = h.chats(&bot, Audience::Owner).home("claude").unwrap().id;
    let s = Scope {
        host: "local".into(),
        bot,
        session: session_id,
        audience: Audience::Owner,
    };
    let job = h.claim_kickoff(&s, Trigger::Created).unwrap().unwrap();
    if phase == "accepted" {
        h.kickoff_observed(&s, &job.id, JobState::Accepted).unwrap();
    }
    // The parent can kill us the instant it observes the marker.
    fs::write(root.join("ready.tmp"), job.id).unwrap();
    fs::rename(root.join("ready.tmp"), root.join("ready")).unwrap();
    loop {
        std::thread::park()
    }
}

#[test]
fn killed_kickoff_never_replays_pending_or_accepted_and_retries_silent_once() {
    if let Some(root) = std::env::var_os("WPC2_CHILD_DIR") {
        return crash_child(
            Path::new(&root),
            std::env::var("WPC2_BOT").unwrap(),
            &std::env::var("WPC2_PHASE").unwrap(),
        );
    }
    for phase in ["pending", "accepted"] {
        let (dir, h, s) = profile();
        h.start_first_run(&s, Some("setup")).unwrap();
        drop(h);
        let mut child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "killed_kickoff_never_replays_pending_or_accepted_and_retries_silent_once",
            ])
            .env("WPC2_CHILD_DIR", dir.path())
            .env("WPC2_BOT", &s.bot)
            .env("WPC2_PHASE", phase)
            .spawn()
            .unwrap();
        for _ in 0..500 {
            if dir.path().join("ready").exists() || child.try_wait().unwrap().is_some() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let _ = child.kill();
        child.wait().unwrap();
        let h = waing_bots_host::open(&dir.path().join("profile")).unwrap();
        let id = fs::read_to_string(dir.path().join("ready")).unwrap();
        assert_eq!(h.kickoff_status(&s).unwrap().unwrap().id, id);
        for trigger in [Trigger::Created, Trigger::Open, Trigger::TryAgain] {
            assert!(h.claim_kickoff(&s, trigger).unwrap().is_none());
        }
        assert_eq!(
            h.apply(cmd("bots.delete", &s.bot, 1, json!({"delete_folder":true})))
                .unwrap_err()
                .code,
            "work_active"
        );
        assert!(h.kickoff_observed(&s, &id, JobState::EndedSilent).unwrap());
        assert!(!h.kickoff_observed(&s, &id, JobState::EndedSilent).unwrap());
        let next = h.claim_kickoff(&s, Trigger::Open).unwrap().unwrap();
        assert_ne!(next.id, id);
        assert_eq!(next.text, "setup");
        h.kickoff_observed(&s, &next.id, JobState::EndedSilent)
            .unwrap();
        assert!(h.claim_kickoff(&s, Trigger::Open).unwrap().is_none());
        let manual = h.claim_kickoff(&s, Trigger::TryAgain).unwrap().unwrap();
        h.kickoff_observed(&s, &manual.id, JobState::Answered)
            .unwrap();
        assert!(h.claim_kickoff(&s, Trigger::TryAgain).unwrap().is_none());
        h.apply(cmd("bots.delete", &s.bot, 1, json!({"delete_folder":true})))
            .unwrap();
        assert!(h.picture(&s.bot).is_err());
    }
}
