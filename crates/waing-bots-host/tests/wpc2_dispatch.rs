#![cfg(any(target_os = "macos", target_os = "linux"))]
use waing_bots_host::{
    Host,
    supervisor::{Attempt, Supervisor},
};
use waing_bots_wire::{Actor, Command};
use serde_json::{Value, json};
use std::{os::unix::fs::PermissionsExt, path::PathBuf, process::Child};

#[path = "support/observation.rs"]
mod observation;
struct Runner(Child);
impl Drop for Runner {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn runner() -> PathBuf {
    std::env::var_os("WAING_TEST_RUNNER").unwrap().into()
}
fn actor(bot: &str) -> Actor {
    Actor {
        bot: bot.into(),
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        tenant: "local".into(),
        role: "owner".into(),
        grant_revision: 1,
        policy_revision: 1,
    }
}
fn cmd(action: &str, target: &str, n: u64, mut fields: Value) -> Command {
    fields["major"] = 1.into();
    fields["operation_id"] = format!("manage{n}").into();
    fields["expected_revision"] = n.into();
    fields["target"] = target.into();
    fields["action"] = action.into();
    let body = serde_json::to_vec(&fields).unwrap();
    Command {
        actor: actor(target),
        request: waing_bots_wire::decode(&[&(body.len() as u32).to_be_bytes()[..], &body].concat())
            .unwrap(),
    }
}
fn settings(host: &Host, n: u64, on: bool) {
    host.apply(cmd("settings.update", "local", n, json!({"enabled":on})))
        .unwrap();
}
fn profile() -> (tempfile::TempDir, Host, String) {
    let dir = tempfile::tempdir_in(crate::socket_scratch::root()).unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = waing_bots_host::open(dir.path()).unwrap();
    host.apply(cmd("bots.create", "local", 0, json!({"name":"One"})))
        .unwrap();
    let bot = dir
        .path()
        .join("bots/homes")
        .read_dir()
        .unwrap()
        .filter_map(|p| p.ok()?.file_name().into_string().ok())
        .find(|n| n.len() == 32)
        .unwrap();
    (dir, host, bot)
}
fn launch(host: &Host) -> (Supervisor, Attempt, Runner) {
    let s = Supervisor::offline_fixture(host).unwrap();
    let (a, c) = s.launch(&runner()).unwrap();
    (s, a, Runner(c))
}
fn turn(bot: &str, n: u64) -> Value {
    json!({"major":1,"target":bot,"generation":1,"operation_id":format!("op{n}"),"turn_id":format!("turn{n}"),"method":"submit","expected_revision":n-1,"payload":"hi"})
}
#[test]
fn management_never_accepts_foreign_person_or_tenant() {
    let (_dir, h, _) = profile();
    for foreign_person in [true, false] {
        let mut c = cmd("bots.list", "local", 1, json!({}));
        if foreign_person {
            c.actor.person = "other".into()
        } else {
            c.actor.tenant = "other".into()
        }
        assert_eq!(h.apply(c).unwrap_err().code, "access_denied");
    }
}
#[test]
fn skip_stops_new_work_but_keeps_receipts_and_terminal() {
    let (dir, h, bot) = profile();
    let (s, a, _child) = launch(&h);
    let receipt = s.admit(&a, &actor(&bot), &turn(&bot, 1)).unwrap();
    settings(&h, 1, false);
    s.reconcile(&a).unwrap();
    assert!(s.settlement(&a, "op1").unwrap().is_some());
    assert_eq!(s.admit(&a, &actor(&bot), &turn(&bot, 1)).unwrap(), receipt);
    assert_eq!(
        s.admit(&a, &actor(&bot), &turn(&bot, 2)).unwrap_err().code,
        "bots_disabled"
    );
    assert_eq!(
        observation::fixture_observation(dir.path(), &a.session)["fixture_calls"],
        1
    );
}
#[test]
fn session_principal_survives_restart() {
    let (dir, h, bot) = profile();
    let (s, a, child) = launch(&h);
    s.admit(&a, &actor(&bot), &turn(&bot, 1)).unwrap();
    s.reconcile(&a).unwrap();
    drop((child, s, h));
    let h = waing_bots_host::open(dir.path()).unwrap();
    let s = Supervisor::offline_fixture(&h).unwrap();
    let a = s.attach(&a.session).unwrap();
    let _live = Runner(s.recover_detached(&a, &runner()).unwrap());
    for field in ["person", "tenant", "host", "bot", "role", "origin"] {
        let mut other = actor(&bot);
        match field {
            "person" => other.person = "Ada".into(),
            "tenant" => other.tenant = "another".into(),
            "host" => other.host = "remote".into(),
            "bot" => other.bot = "f".repeat(32),
            "role" => other.role = "member".into(),
            _ => other.origin = "connector".into(),
        }
        assert_eq!(
            s.admit(&a, &other, &turn(&other.bot, 2)).unwrap_err().code,
            "access_denied"
        );
    }
    assert_eq!(
        observation::fixture_observation(dir.path(), &a.session)["fixture_calls"],
        0
    );
}
#[test]
fn skip_after_offline_enqueue_blocks_recovery_dispatch_and_delete() {
    let (dir, h, bot) = profile();
    let (s, a, child) = launch(&h);
    drop(child);
    assert!(s.admit(&a, &actor(&bot), &turn(&bot, 1)).is_err());
    settings(&h, 1, false);
    drop((s, h));
    let h = waing_bots_host::open(dir.path()).unwrap();
    let s = Supervisor::offline_fixture(&h).unwrap();
    let a = s.attach(&a.session).unwrap();
    let _live = Runner(s.recover_detached(&a, &runner()).unwrap());
    assert_eq!(s.reconcile(&a).unwrap_err().code, "bots_disabled");
    assert_eq!(
        observation::fixture_observation(dir.path(), &a.session)["fixture_calls"],
        0
    );
    assert_eq!(
        h.apply(cmd("bots.delete", &bot, 2, json!({"delete_folder":true})))
            .unwrap_err()
            .code,
        "work_active"
    );
    settings(&h, 2, true);
    s.reconcile(&a).unwrap();
    s.reconcile(&a).unwrap();
    assert_eq!(
        observation::fixture_observation(dir.path(), &a.session)["fixture_calls"],
        1
    );
    h.apply(cmd("bots.delete", &bot, 3, json!({"delete_folder":false})))
        .unwrap();
    assert_eq!(
        s.admit(&a, &actor(&bot), &turn(&bot, 2)).unwrap_err().code,
        "bot_missing"
    );
}
#[test]
fn no_delete_before_durable_terminal() {
    let (_dir, h, bot) = profile();
    let (s, a, _child) = launch(&h);
    s.admit(&a, &actor(&bot), &turn(&bot, 1)).unwrap();
    assert_eq!(
        h.apply(cmd("bots.delete", &bot, 1, json!({"delete_folder":true})))
            .unwrap_err()
            .code,
        "work_active"
    );
}

#[test]
fn durable_status_keeps_unfinished_work_visible_through_skip() {
    let (dir, h, bot) = profile();
    let (s, a, child) = launch(&h);
    drop(child);
    assert!(s.admit(&a, &actor(&bot), &turn(&bot, 1)).is_err());
    settings(&h, 1, false);
    drop((s, h));
    let h = waing_bots_host::open(dir.path()).unwrap();
    let status = h.bot_status(&actor(&bot)).unwrap();
    assert!(!status.enabled);
    assert_eq!(status.unfinished, 1);
    let mut other = actor(&bot);
    other.person = "another".into();
    assert_eq!(h.bot_status(&other).unwrap_err().code, "access_denied");
}

#[test]
fn team_policy_overrides_preference_without_destroying_it() {
    let (dir, h, bot) = profile();
    h.set_team_blocked(true).unwrap();
    drop(h);
    let h = waing_bots_host::open(dir.path()).unwrap();
    assert!(!h.bot_status(&actor(&bot)).unwrap().enabled);
    assert_eq!(
        h.apply(cmd("bots.create", "local", 1, json!({"name":"Denied"})))
            .unwrap_err()
            .code,
        "bots_disabled"
    );
    assert_eq!(h.check_bot_start(&bot).unwrap_err().code, "bots_disabled");
    assert!(
        matches!(Supervisor::offline_fixture(&h).unwrap().launch(&runner()),Err(e) if e.code=="bots_disabled")
    );
    h.apply(cmd("bots.update", &bot, 1, json!({"name":"Kept"})))
        .unwrap();
    h.set_team_blocked(false).unwrap();
    assert!(h.bot_status(&actor(&bot)).unwrap().enabled);
    h.check_bot_start(&bot).unwrap();
    h.apply(cmd("bots.update", &bot, 2, json!({"paused":true})))
        .unwrap();
    assert_eq!(h.check_bot_start(&bot).unwrap_err().code, "bot_paused");
    h.apply(cmd("bots.update", &bot, 3, json!({"paused":false})))
        .unwrap();
    std::fs::rename(
        dir.path().join("bots/homes").join(&bot),
        dir.path().join("moved"),
    )
    .unwrap();
    assert!(h.check_bot_start(&bot).is_err());
}

#[test]
fn restored_receipt_keeps_principal_after_intent_body_is_compacted() {
    let (dir, h, bot) = profile();
    let (s, a, _child) = launch(&h);
    let original = s.admit(&a, &actor(&bot), &turn(&bot, 1)).unwrap();
    let db = rusqlite::Connection::open(dir.path().join("bots/bots.sqlite3")).unwrap();
    let before: String = db.query_row(
        "SELECT body FROM engine_intents WHERE op='op1'", [], |row| row.get(0)
    ).unwrap();
    assert_ne!(before, "{}");
    assert_eq!(
        db.execute(
            "UPDATE engine_intents SET receipt=NULL,proof=NULL WHERE op='op1'",
            []
        )
        .unwrap(),
        1
    );
    s.reconcile(&a).unwrap();
    // Restoring a missing receipt preserves a surviving owner request.
    // Only a lost row is reconstructed from the receipt alone.
    assert_eq!(db.execute(
        "DELETE FROM engine_intents WHERE session=? AND generation=? AND op='op1'
         AND body=? AND receipt IS NOT NULL AND proof IS NOT NULL",
        rusqlite::params![a.session, a.generation, before],
    ).unwrap(), 1);
    s.reconcile(&a).unwrap();
    assert_eq!(
        db.query_row("SELECT body FROM engine_intents WHERE op='op1'", [], |r| {
            r.get::<_, String>(0)
        })
        .unwrap(),
        "{}"
    );
    assert_eq!(s.admit(&a, &actor(&bot), &turn(&bot, 1)).unwrap(), original);
    let mut stranger = actor(&bot);
    stranger.person = "another".into();
    assert_eq!(
        s.admit(&a, &stranger, &turn(&bot, 2)).unwrap_err().code,
        "access_denied"
    );
    assert_eq!(
        observation::fixture_observation(dir.path(), &a.session)["fixture_calls"],
        1
    );
}

#[test]
fn continued_home_uses_its_own_runner_and_counts_one_claim_across_crash() {
    use waing_bots_host::turns::{Audience, Card};
    let (dir, host, bot) = profile();
    let owner = actor(&bot);
    let chats = host.chats(&bot, Audience::Owner);
    let old = chats.home("pi").unwrap();
    let next = chats.side("pi", "codex", &[], false).unwrap();
    let foreign = host
        .chats(&bot, Audience::Teammate("someone".into()))
        .home("pi")
        .unwrap();
    chats
        .enqueue(
            &old.id,
            &Card {
                id: "op1",
                text: "hi",
                ..Default::default()
            },
            false,
            true,
        )
        .unwrap();
    chats.adopt(&old.id, &next.id, "pi", true).unwrap();
    let s = Supervisor::offline_fixture(&host).unwrap();
    for id in [&old.id, &foreign.id] {
        assert!(s.launch_chat(&runner(), &owner, id).is_err());
    }
    let (attempt, child) = s.launch_chat(&runner(), &owner, &next.id).unwrap();
    let live = Runner(child);
    assert_eq!(attempt.session, next.id);
    assert!(chats.claim(&next.id, "op1").unwrap().is_some());
    let receipt = s.admit(&attempt, &owner, &turn(&bot, 1)).unwrap();
    assert_eq!(host.bot_status(&owner).unwrap().unfinished, 1);
    assert_eq!(
        observation::fixture_observation(dir.path(), &next.id)["fixture_calls"],
        1
    );
    drop((live, s, host));
    let host = waing_bots_host::open(dir.path()).unwrap();
    let s = Supervisor::offline_fixture(&host).unwrap();
    let a = s.attach(&next.id).unwrap();
    let _live = Runner(s.recover_detached(&a, &runner()).unwrap());
    let chats = host.chats(&bot, Audience::Owner);
    assert!(chats.claim(&next.id, "op1").unwrap().is_none());
    assert_eq!(s.admit(&a, &owner, &turn(&bot, 1)).unwrap(), receipt);
    s.reconcile(&a).unwrap();
    let result = s.settlement(&a, "op1").unwrap().unwrap();
    assert!(chats.finish(&next.id, "op1", &result).unwrap());
    assert!(!chats.finish(&next.id, "op1", &result).unwrap());
    assert_eq!(host.bot_status(&owner).unwrap().unfinished, 0);
    assert_eq!(
        observation::fixture_observation(dir.path(), &next.id)["fixture_calls"],
        0
    );
    assert_eq!(chats.messages(&next.id).unwrap().len(), 1);
    assert!(chats.messages(&old.id).unwrap().is_empty());
    let _new = chats.reset(&next.id, "pi", None, false).unwrap();
    assert!(s.admit(&a, &owner, &turn(&bot, 2)).is_err());
    assert_eq!(
        observation::fixture_observation(dir.path(), &next.id)["fixture_calls"],
        0
    );
}

#[test]
fn managed_runner_cannot_bypass_the_chat_queue_or_replace_its_payload() {
    use waing_bots_host::turns::{Audience, Card};
    let (dir, host, bot) = profile();
    let owner = actor(&bot);
    let chats = host.chats(&bot, Audience::Owner);
    let chat = chats.home("pi").unwrap();
    let s = Supervisor::offline_fixture(&host).unwrap();
    let (a, child) = s.launch_chat(&runner(), &owner, &chat.id).unwrap();
    let _live = Runner(child);
    let request = turn(&bot, 1);
    assert!(s.admit(&a, &owner, &request).is_err());
    chats
        .enqueue(
            &chat.id,
            &Card {
                id: "op1",
                text: "hi",
                ..Default::default()
            },
            false,
            true,
        )
        .unwrap();
    assert!(s.admit(&a, &owner, &request).is_err());
    chats.claim(&chat.id, "op1").unwrap().unwrap();
    let mut changed = request.clone();
    changed["payload"] = json!("changed");
    assert!(s.admit(&a, &owner, &changed).is_err());
    assert_eq!(
        observation::fixture_observation(dir.path(), &chat.id)["fixture_calls"],
        0
    );
    s.admit(&a, &owner, &request).unwrap();
    assert!(chats.reset(&chat.id, "pi", None, false).is_err());
    assert_eq!(
        observation::fixture_observation(dir.path(), &chat.id)["fixture_calls"],
        1
    );
}

#[test]
fn disabled_before_intent_releases_only_a_provably_unsent_claim() {
    use waing_bots_host::turns::{Audience, Card};
    let (dir, host, bot) = profile();
    let owner = actor(&bot);
    let chats = host.chats(&bot, Audience::Owner);
    let chat = chats.home("pi").unwrap();
    let s = Supervisor::offline_fixture(&host).unwrap();
    let (a, child) = s.launch_chat(&runner(), &owner, &chat.id).unwrap();
    let live = Runner(child);
    chats
        .enqueue(
            &chat.id,
            &Card {
                id: "op1",
                text: "hi",
                ..Default::default()
            },
            false,
            true,
        )
        .unwrap();
    chats.claim(&chat.id, "op1").unwrap().unwrap();
    settings(&host, 1, false);
    assert_eq!(
        s.admit(&a, &owner, &turn(&bot, 1)).unwrap_err().code,
        "bots_disabled"
    );
    drop((live, s, host));
    let h = waing_bots_host::open(dir.path()).unwrap();
    let chats = h.chats(&bot, Audience::Owner);
    assert_eq!(chats.messages(&chat.id).unwrap()[0].state, "queued");
    assert_eq!(h.bot_status(&owner).unwrap().unfinished, 0);
    settings(&h, 2, true);
    assert!(chats.resume_card(&chat.id, "op1").unwrap());
    assert!(chats.claim(&chat.id, "op1").unwrap().is_some());
}

#[test]
fn authenticated_refusal_does_not_leave_a_claim_blocking_reset() {
    use waing_bots_host::turns::{Audience, Card};
    let (_dir, host, bot) = profile();
    let owner = actor(&bot);
    let chats = host.chats(&bot, Audience::Owner);
    let chat = chats.home("pi").unwrap();
    let s = Supervisor::offline_fixture(&host).unwrap();
    let (a, child) = s.launch_chat(&runner(), &owner, &chat.id).unwrap();
    let _live = Runner(child);
    chats
        .enqueue(
            &chat.id,
            &Card {
                id: "op2",
                text: "hi",
                ..Default::default()
            },
            false,
            true,
        )
        .unwrap();
    chats.claim(&chat.id, "op2").unwrap().unwrap();
    assert_eq!(
        s.admit(&a, &owner, &turn(&bot, 2)).unwrap_err().code,
        "stale_revision"
    );
    assert_eq!(chats.messages(&chat.id).unwrap()[0].state, "refused");
    assert_eq!(host.bot_status(&owner).unwrap().unfinished, 0);
    chats.reset(&chat.id, "pi", None, false).unwrap();
}

#[cfg(test)]
#[path = "../../../tests/support/socket_scratch.rs"]
mod socket_scratch;
