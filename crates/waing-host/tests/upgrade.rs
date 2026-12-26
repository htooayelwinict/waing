//! Upgrade of profiles written by the released Python versions, and rollback.
//! Every test works on a copy of a fixture in a temporary home.
#![cfg(unix)]
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    process::Command,
};
#[cfg(feature = "coding")]
use waing_host::artifacts;
use waing_host::contracts::{
    Message,
    sessions::{self, Session},
    upgrade::{self, Choice, Refusal, State, Step},
};

const RELEASES: [&str; 2] = ["3.3.2", "0.37.1"];
const MARK: &str = ".native-upgrade";

fn fixture(release: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/historical")
        .join(release)
}
fn copy_dir(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for entry in fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_dir(&entry.path(), &target);
        } else {
            fs::copy(entry.path(), &target).unwrap();
        }
    }
}
/// A copy of a released profile at `$HOME/.waing/agent` in a new home.
fn profile(release: &str) -> (tempfile::TempDir, PathBuf) {
    let home = tempfile::tempdir().unwrap();
    let agent = home.path().join(".waing/agent");
    copy_dir(&fixture(release).join("agent"), &agent);
    let agent = agent.canonicalize().unwrap();
    (home, agent)
}
type Tree = BTreeMap<PathBuf, Option<Vec<u8>>>;
/// Every file and folder below `root`, with the bytes of each file.
fn tree(root: &Path) -> Tree {
    let mut out = BTreeMap::new();
    fn walk(root: &Path, dir: &Path, out: &mut Tree) {
        for entry in fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let rel = path.strip_prefix(root).unwrap().to_owned();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                out.insert(rel, None);
                walk(root, &path, out);
            } else if meta.is_symlink() {
                // A link is its target's name, never what it points to.
                let target = fs::read_link(&path).unwrap();
                out.insert(
                    rel,
                    Some([b"link:", target.as_os_str().as_encoded_bytes()].concat()),
                );
            } else {
                out.insert(rel, Some(fs::read(&path).unwrap()));
            }
        }
    }
    walk(root, root, &mut out);
    out
}
/// The profile outside active and retained upgrade folders.
fn originals(agent: &Path) -> Tree {
    tree(agent)
        .into_iter()
        .filter(|(p, _)| {
            let retained = p
                .iter()
                .next()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix(".native-upgrade-kept-"))
                .is_some_and(sessions::is_unique);
            !p.starts_with(MARK) && !retained
        })
        .collect()
}
fn session_files(agent: &Path) -> Vec<PathBuf> {
    let mut out: Vec<_> = tree(&agent.join("sessions"))
        .into_keys()
        .filter(|p| {
            let name = p.to_string_lossy();
            name.ends_with(".jsonl") && !name.ends_with(".artifacts.jsonl")
        })
        .map(|p| agent.join("sessions").join(p))
        .collect();
    out.sort();
    out
}
fn user(text: &str) -> Message {
    serde_json::from_value(json!({"role":"user","content":text,"timestamp":1})).unwrap()
}
/// One native turn, written the way the native app writes it.
fn native_turn(path: &Path) -> String {
    let mut s = Session::open(path).unwrap();
    s.append(&user("native turn after the upgrade")).unwrap()
}

#[test]
fn read_only_admission_never_creates_a_marker_and_verifies_existing_backups() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        let before = tree(&agent);
        assert_eq!(upgrade::admit_existing(&agent).map(drop), Err(Refusal::NotUpgraded));
        assert_eq!(tree(&agent), before);

        upgrade::upgrade(&agent).unwrap();
        let before = tree(&agent);
        let held = upgrade::admit_existing(&agent).unwrap();
        assert_eq!(tree(&agent), before);
        assert_eq!(upgrade::rollback(&agent, Choice::Keep), Err(Refusal::Busy));
        drop(held);

        let path = session_files(&agent).remove(0);
        fs::write(agent.join(MARK).join("backup").join(path.strip_prefix(&agent).unwrap()), b"lost").unwrap();
        let damaged = tree(&agent);
        assert!(matches!(upgrade::admit_existing(&agent), Err(Refusal::Damaged(_))));
        assert_eq!(tree(&agent), damaged);
    }
}

/// The released reader's view, recorded by `previous_reader.py` on the fixture.
fn expected(release: &str) -> Value {
    serde_json::from_slice(&fs::read(fixture(release).join("previous_reader.json")).unwrap())
        .unwrap()
}
fn view(inventory: &upgrade::Inventory) -> Value {
    json!({
        "sessions": inventory.sessions.iter().map(|s| json!({
            "path": s.path, "id": s.id, "cwd": s.cwd, "header": s.header,
            "entries": s.entries, "leaf": s.leaf, "roles": s.roles,
        })).collect::<Vec<_>>(),
        "settings": inventory.settings,
        "packages": inventory.packages.iter().map(|p| json!({
            "path": p.path, "scope": p.scope, "source": p.source, "version": p.version,
        })).collect::<Vec<_>>(),
    })
}
fn released_view(reader: &Value) -> Value {
    json!({
        "sessions": reader["sessions"].as_array().unwrap().iter().map(|s| json!({
            "path": s["path"], "id": s["id"], "cwd": s["cwd"], "header": s["header"],
            "entries": s["entries"], "leaf": s["leaf"],
            "roles": s["messages"].as_array().unwrap().iter().map(|m| m["role"].clone()).collect::<Vec<_>>(),
        })).collect::<Vec<_>>(),
        "settings": reader["settings"],
        "packages": reader["packages"],
    })
}

#[test]
fn historical_profiles_are_listed_as_the_released_reader_lists_them() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        let before = tree(&agent);
        let inventory = upgrade::inspect(&agent).unwrap();
        assert_eq!(
            view(&inventory),
            released_view(&expected(release)),
            "{release}"
        );
        assert!(!inventory.sessions.is_empty(), "{release}");
        assert!(inventory.unreadable_sessions.is_empty(), "{release}");
        assert_eq!(
            tree(&agent),
            before,
            "{release}: listing changed the profile"
        );
        assert_eq!(upgrade::state(&agent), Ok(State::Original), "{release}");
    }
}

#[test]
fn upgrade_keeps_every_original_byte_and_a_verified_backup() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        let before = originals(&agent);
        let listed = view(&upgrade::inspect(&agent).unwrap());
        let done = upgrade::upgrade(&agent).unwrap();
        assert!(!done.already, "{release}");
        assert_eq!(originals(&agent), before, "{release}: an original changed");
        assert_eq!(upgrade::state(&agent), Ok(State::Upgraded), "{release}");
        assert_eq!(upgrade::verify(&agent), Ok(()), "{release}");
        // The backup holds the exact bytes of every session and the settings.
        let backup = agent.join(MARK).join("backup");
        for file in session_files(&agent) {
            let rel = file.strip_prefix(&agent).unwrap();
            assert_eq!(
                fs::read(backup.join(rel)).unwrap(),
                fs::read(&file).unwrap()
            );
        }
        assert_eq!(
            fs::read(backup.join("settings.json")).unwrap(),
            fs::read(agent.join("settings.json")).unwrap()
        );
        // Credential files are neither read into nor copied to the backup.
        assert!(!backup.join("models.json").exists() && !backup.join("auth.json").exists());
        assert_eq!(
            view(&upgrade::inspect(&agent).unwrap()),
            listed,
            "{release}"
        );
        // A second start finds the upgrade done and changes nothing.
        let upgraded = tree(&agent);
        let again = upgrade::upgrade(&agent).unwrap();
        assert!(again.already && again.id == done.id, "{release}");
        assert_eq!(tree(&agent), upgraded, "{release}");
    }
}

/// Run one operation in a child process that aborts at the `cut`-th step.
/// Returns false when the operation finished before reaching that step.
fn killed(agent: &Path, operation: &str, cut: usize) -> bool {
    killed_when(agent, operation, &cut.to_string())
}
/// The same, aborting at the first step of this name, such as `RollingBack`.
fn killed_at(agent: &Path, operation: &str, step: Step) -> bool {
    killed_when(agent, operation, &format!("{step:?}"))
}
fn killed_when(agent: &Path, operation: &str, cut: &str) -> bool {
    let status = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "kill_child",
            "--ignored",
            "--test-threads=1",
            "--quiet",
        ])
        .env("UPGRADE_CHILD_AGENT", agent)
        .env("UPGRADE_CHILD_OPERATION", operation)
        .env("UPGRADE_CHILD_CUT", cut)
        .output()
        .unwrap();
    use std::os::unix::process::ExitStatusExt;
    match status.status.signal() {
        Some(6) => true,
        None if status.status.success() => false,
        other => panic!(
            "child failed: {other:?} {}",
            String::from_utf8_lossy(&status.stdout)
        ),
    }
}
#[test]
#[ignore = "child process of the kill tests"]
fn kill_child() {
    let Some(agent) = std::env::var_os("UPGRADE_CHILD_AGENT") else {
        return;
    };
    // A number of steps, or the name of one.
    let cut = std::env::var("UPGRADE_CHILD_CUT").unwrap();
    let mut seen = 0;
    let mut observe = |step: Step| {
        seen += 1;
        if cut == seen.to_string() || cut == format!("{step:?}") {
            std::process::abort();
        }
    };
    let agent = Path::new(&agent);
    match std::env::var("UPGRADE_CHILD_OPERATION").unwrap().as_str() {
        "upgrade" => drop(upgrade::upgrade_observed(agent, &mut observe).unwrap()),
        "keep" => drop(upgrade::rollback_observed(agent, Choice::Keep, &mut observe).unwrap()),
        other => panic!("{other}"),
    }
}

#[test]
fn a_kill_after_each_upgrade_step_leaves_the_original_or_a_complete_upgrade() {
    for release in RELEASES {
        let mut outcomes = std::collections::BTreeSet::new();
        for cut in 1.. {
            let (_home, agent) = profile(release);
            let before = originals(&agent);
            let listed = view(&upgrade::inspect(&agent).unwrap());
            if !killed(&agent, "upgrade", cut) {
                assert!(cut > 4, "{release}: too few durable steps");
                break;
            }
            // Untouched, or a complete upgrade with a verified backup.
            assert_eq!(originals(&agent), before, "{release} cut {cut}");
            let state = upgrade::state(&agent).unwrap();
            match state {
                State::Original | State::Staging => {
                    let snapshot = tree(&agent);
                    assert_eq!(upgrade::admit_existing(&agent).map(drop), Err(Refusal::NotUpgraded));
                    assert_eq!(tree(&agent), snapshot);
                }
                State::Upgraded => assert_eq!(upgrade::verify(&agent), Ok(())),
                other => panic!("{release} cut {cut}: {other:?}"),
            }
            outcomes.insert(format!("{state:?}"));
            // Restart: the next start finishes the upgrade.
            upgrade::upgrade(&agent).unwrap();
            assert_eq!(upgrade::state(&agent), Ok(State::Upgraded));
            assert_eq!(upgrade::verify(&agent), Ok(()));
            assert_eq!(originals(&agent), before, "{release} cut {cut}");
            assert_eq!(view(&upgrade::inspect(&agent).unwrap()), listed);
        }
        assert!(
            outcomes.contains("Staging") && outcomes.contains("Upgraded"),
            "{outcomes:?}"
        );
    }
}

#[test]
fn rollback_keeps_native_turns_by_default_and_says_so() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        upgrade::upgrade(&agent).unwrap();
        let session = session_files(&agent)[0].clone();
        let written = native_turn(&session);
        let after = originals(&agent);
        let plan = upgrade::plan(&agent).unwrap();
        let rel = session
            .strip_prefix(&agent)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let change = upgrade::Change {
            path: rel.clone(),
            records: vec![written.clone()],
        };
        let keep = plan.keep.clone().unwrap();
        assert_eq!(keep.kept, [change.clone()]);
        assert!(keep.dropped.is_empty());
        // What a restore would drop is shown before anything is dropped.
        assert_eq!(plan.restore.unwrap().dropped, [change]);
        assert_eq!(originals(&agent), after, "the plan changed something");
        let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
        assert_eq!(report.kept, keep.kept, "{release}");
        assert!(report.dropped.is_empty());
        assert_eq!(upgrade::state(&agent), Ok(State::Original));
        assert!(
            !agent.join(MARK).exists(),
            "{release}: the upgrade folder was left behind"
        );
        assert_eq!(
            originals(&agent),
            after,
            "{release}: keeping changed a file"
        );
        let listed = upgrade::inspect(&agent).unwrap();
        let s = listed.sessions.iter().find(|s| s.path == rel).unwrap();
        assert_eq!(s.leaf.as_deref(), Some(written.as_str()));
    }
}

/// K11-9, option A. Nothing in this version replaces a person's file: a
/// rollback that would put the copy back is refused, with a text, and has
/// changed nothing. The plan still says what such a restore would drop.
#[test]
fn a_rollback_that_restores_is_refused_and_changes_nothing() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        upgrade::upgrade(&agent).unwrap();
        let session = session_files(&agent)[0].clone();
        let first = native_turn(&session);
        let second = native_turn(&session);
        let mut settings: Value =
            serde_json::from_slice(&fs::read(agent.join("settings.json")).unwrap()).unwrap();
        settings["changedAfterUpgrade"] = json!(true);
        fs::write(agent.join("settings.json"), settings.to_string()).unwrap();
        let rel = relative(&agent, &session);
        let upgraded = tree(&agent);
        let refusal = upgrade::rollback(&agent, Choice::Restore).unwrap_err();
        assert_eq!(refusal, Refusal::RestoreUnavailable, "{release}");
        assert!(refusal.to_string().contains(MARK), "{refusal}");
        assert_eq!(
            tree(&agent),
            upgraded,
            "{release}: a refusal changed something"
        );
        assert_eq!(upgrade::state(&agent), Ok(State::Upgraded));
        assert_eq!(
            upgrade::plan(&agent).unwrap().restore.unwrap().dropped,
            [
                upgrade::Change {
                    path: rel,
                    records: vec![first, second]
                },
                upgrade::Change {
                    path: "settings.json".into(),
                    records: vec![]
                },
            ],
            "{release}"
        );
    }
}

#[test]
fn rollback_refuses_to_keep_a_rewritten_session() {
    let (_home, agent) = profile("3.3.2");
    let before = originals(&agent);
    upgrade::upgrade(&agent).unwrap();
    let session = session_files(&agent)[0].clone();
    // Drop the last record: no longer the original with turns added.
    let bytes = fs::read(&session).unwrap();
    let cut = bytes[..bytes.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    fs::write(&session, &bytes[..cut]).unwrap();
    let upgraded = tree(&agent);
    let rel = session
        .strip_prefix(&agent)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        upgrade::rollback(&agent, Choice::Keep),
        Err(Refusal::CannotKeep(vec![rel]))
    );
    assert_eq!(
        tree(&agent),
        upgraded,
        "a refused rollback changed something"
    );
    // The copy from before the upgrade is still there, whole.
    assert_eq!(upgrade::verify(&agent), Ok(()));
    let rel = relative(&agent, &session);
    let saved = fs::read(agent.join(MARK).join("backup").join(&rel)).unwrap();
    assert_eq!(before[Path::new(&rel)].as_deref(), Some(&saved[..]));
}

#[test]
fn a_kill_after_each_rollback_step_finishes_on_restart() {
    for (choice, name) in [(Choice::Keep, "keep")] {
        let mut steps = 0;
        for cut in 1.. {
            let (_home, agent) = profile("3.3.2");
            let id = upgrade::upgrade(&agent).unwrap().id;
            let saved = tree(&agent.join(MARK).join("backup"));
            let session = session_files(&agent)[0].clone();
            native_turn(&session);
            let after = originals(&agent);
            if !killed(&agent, name, cut) {
                assert!(cut > 3, "{name}: too few durable steps");
                break;
            }
            steps += 1;
            let state = upgrade::state(&agent).unwrap();
            assert!(
                matches!(
                    state,
                    State::Upgraded | State::RollingBack | State::Original
                ),
                "{name} cut {cut}: {state:?}"
            );
            if state != State::Original {
                upgrade::rollback(&agent, choice).unwrap();
            }
            assert_eq!(
                upgrade::state(&agent),
                Ok(State::Original),
                "{name} cut {cut}"
            );
            assert!(!agent.join(MARK).exists(), "{name} cut {cut}");
            let kept = agent.join(format!("{MARK}-kept-{id}"));
            assert!(
                kept.join("state.json").is_file(),
                "missing receipt at cut {cut}"
            );
            assert_eq!(tree(&kept.join("backup")), saved);
            assert_eq!(originals(&agent), after, "{name} cut {cut}");
        }
        assert!(steps > 3, "{name}");
    }
}

#[test]
fn newer_foreign_and_partly_upgraded_profiles_are_refused_unchanged() {
    let refused = |prepare: &dyn Fn(&Path), expect: &dyn Fn(&Refusal) -> bool, label: &str| {
        let (_home, agent) = profile("3.3.2");
        prepare(&agent);
        let before = tree(&agent);
        for result in [
            upgrade::upgrade(&agent).map(drop),
            upgrade::rollback(&agent, Choice::Keep).map(drop),
            upgrade::admit(&agent).map(drop),
        ] {
            let error = result.expect_err(label);
            assert!(expect(&error), "{label}: {error:?}");
            assert!(!error.to_string().is_empty());
        }
        assert_eq!(tree(&agent), before, "{label}: a refusal changed something");
    };
    refused(
        &|agent| {
            let file = &session_files(agent)[0];
            let text = fs::read_to_string(file).unwrap();
            fs::write(file, text.replacen("\"version\":3", "\"version\":4", 1)).unwrap();
        },
        &|e| matches!(e, Refusal::Newer(_)),
        "newer session format",
    );
    refused(
        &|agent| {
            fs::create_dir(agent.join(MARK)).unwrap();
            fs::write(
                agent.join(MARK).join("state.json"),
                json!({"format": 2, "tool": "waing", "state": "upgraded"}).to_string(),
            )
            .unwrap();
        },
        &|e| matches!(e, Refusal::Newer(_)),
        "newer upgrade format",
    );
    refused(
        &|agent| {
            fs::create_dir(agent.join(MARK)).unwrap();
            fs::write(
                agent.join(MARK).join("state.json"),
                json!({"format": 1, "tool": "another-tool", "state": "upgraded"}).to_string(),
            )
            .unwrap();
        },
        &|e| matches!(e, Refusal::PartlyUpgraded(_)),
        "another tool's upgrade",
    );
    refused(
        &|agent| {
            fs::create_dir(agent.join(MARK)).unwrap();
            fs::write(agent.join(MARK).join("converted.db"), b"x").unwrap();
        },
        &|e| matches!(e, Refusal::PartlyUpgraded(_)),
        "unknown files in the upgrade folder",
    );
    refused(
        &|agent| {
            fs::create_dir(agent.join(MARK)).unwrap();
            fs::write(agent.join(MARK).join("state.json"), b"{not json").unwrap();
        },
        &|e| matches!(e, Refusal::PartlyUpgraded(_)),
        "a damaged marker",
    );
    // A profile reached through a symbolic link belongs to whoever owns the target.
    let (home, agent) = profile("3.3.2");
    let link = home.path().join("linked");
    std::os::unix::fs::symlink(&agent, &link).unwrap();
    let before = tree(&agent);
    assert!(matches!(upgrade::upgrade(&link), Err(Refusal::Foreign(_))));
    assert!(matches!(upgrade::admit(&link), Err(Refusal::Foreign(_))));
    assert_eq!(tree(&agent), before);
    // A session file that is a link is not the person's own file either.
    let file = session_files(&agent)[0].clone();
    let moved = home.path().join("elsewhere.jsonl");
    fs::rename(&file, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &file).unwrap();
    let before = tree(&agent);
    assert!(matches!(upgrade::upgrade(&agent), Err(Refusal::Foreign(_))));
    assert_eq!(tree(&agent), before);
}

#[test]
fn a_profile_not_owned_by_the_user_is_refused() {
    let probe = tempfile::NamedTempFile::new().unwrap();
    let me = probe.as_file().metadata().unwrap().uid();
    // The root folder belongs to root. Running as root proves nothing here.
    if me == 0 {
        return;
    }
    assert_eq!(fs::metadata("/").unwrap().uid(), 0);
    for result in [
        upgrade::upgrade(Path::new("/")).map(drop),
        upgrade::rollback(Path::new("/"), Choice::Keep).map(drop),
        upgrade::admit(Path::new("/")).map(drop),
    ] {
        assert!(matches!(result, Err(Refusal::NotOwned(_))), "{result:?}");
    }
}

#[test]
fn rollback_waits_for_native_journals_to_drain() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    let session = session_files(&agent)[0].clone();
    native_turn(&session);
    // A journal a native process left behind, named as the app names them.
    let mut name = session.file_name().unwrap().to_owned();
    name.push(".native-0123456789ab-0123456789abcdef0123456789abcdef");
    let journal = session.with_file_name(name);
    fs::create_dir(&journal).unwrap();
    fs::write(journal.join("sdk.sqlite3"), b"").unwrap();
    let before = tree(&agent);
    for choice in [Choice::Keep] {
        let rel = journal
            .strip_prefix(&agent)
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            upgrade::rollback(&agent, choice),
            Err(Refusal::ActiveWork(vec![rel]))
        );
        assert_eq!(tree(&agent), before);
    }
    fs::remove_file(journal.join("sdk.sqlite3")).unwrap();
    fs::remove_dir(&journal).unwrap();
    upgrade::rollback(&agent, Choice::Keep).unwrap();
}

/// The profile as the person left it, without the lock files that reading
/// under a file's lock makes, as the released app makes them.
fn contents(agent: &Path) -> Tree {
    originals(agent)
        .into_iter()
        .filter(|(p, _)| p.extension().is_none_or(|e| e != "lock"))
        .collect()
}
/// K11-8. An upgrade or rollback holds the profile for its whole run and the
/// locks of one group at a time: the session's, then its artifact log's.
/// Each group is read while both are held, no writer can take either then,
/// and no more than one group is ever held.
#[test]
fn each_group_is_read_under_its_locks_and_the_profile_is_held_throughout() {
    let (_home, agent) = profile("3.3.2");
    let files = session_files(&agent);
    assert!(files.len() > 1);
    let lock_of = |file: &Path, log: bool| {
        let mut name = file.as_os_str().to_owned();
        if log {
            name.push(".artifacts.jsonl");
        }
        name.push(".lock");
        PathBuf::from(name)
    };
    let free = |lock: &Path| match fs::OpenOptions::new().append(true).open(lock) {
        Ok(lock) => lock.try_lock().is_ok(),
        // Not made yet: no one holds it.
        Err(_) => true,
    };
    // The sessions whose two locks are held now.
    let held = || -> Vec<usize> {
        (0..files.len())
            .filter(|&i| !free(&lock_of(&files[i], false)))
            .inspect(|&i| assert!(!free(&lock_of(&files[i], true)), "{i}: log not held"))
            .collect()
    };
    let mut seen = std::collections::BTreeSet::new();
    let check = |label: &str, step: Step, seen: &mut std::collections::BTreeSet<usize>| {
        let now = held();
        assert!(now.len() <= 1, "{label} {step:?}: {now:?} held together");
        if step == Step::Group {
            assert_eq!(now.len(), 1, "{label}: a group was read without its locks");
            seen.insert(now[0]);
        }
        // Once per operation: the app waits a moment for the holder.
        if step == Step::Group && seen.len() == 1 {
            assert!(matches!(upgrade::admit_existing(&agent), Err(Refusal::Busy)));
            assert!(
                matches!(upgrade::admit(&agent), Err(Refusal::Busy)),
                "{label}: the native app was admitted"
            );
        }
    };
    upgrade::upgrade_observed(&agent, &mut |step| check("upgrade", step, &mut seen)).unwrap();
    assert_eq!(seen.len(), files.len(), "every group was locked once");
    native_turn(&files[0]);
    seen.clear();
    upgrade::rollback_observed(&agent, Choice::Keep, &mut |step| {
        check("rollback", step, &mut seen)
    })
    .unwrap();
    assert_eq!(seen.len(), files.len(), "every group was locked once");
    // A writer that holds a session's lock makes the upgrade wait, then
    // refuse. No file of the person changed; the next call starts over.
    let writer = sessions::guard(&files[0]).unwrap();
    let before = contents(&agent);
    assert_eq!(upgrade::upgrade(&agent).map(drop), Err(Refusal::Busy));
    assert_eq!(contents(&agent), before);
    assert!(matches!(
        upgrade::state(&agent),
        Ok(State::Original | State::Staging)
    ));
    drop(writer);
    upgrade::upgrade(&agent).unwrap();
    assert_eq!(upgrade::verify(&agent), Ok(()));
}

#[test]
fn a_running_native_app_blocks_rollback_and_racing_admissions_have_one_owner() {
    let (_home, agent) = profile("0.37.1");
    // Starting the native app upgrades the profile, then holds it.
    let running = upgrade::admit(&agent).unwrap();
    assert_eq!(upgrade::state(&agent), Ok(State::Upgraded));
    let second = upgrade::admit(&agent).unwrap();
    let before = tree(&agent);
    assert_eq!(
        upgrade::rollback(&agent, Choice::Keep).map(drop),
        Err(Refusal::Busy)
    );
    assert_eq!(tree(&agent), before);
    drop((running, second));
    // Rollback and admission race: exactly one of them wins the profile.
    for _ in 0..20 {
        upgrade::admit(&agent).map(drop).ok();
        let start = std::sync::Barrier::new(2);
        let (rolled, admitted) = std::thread::scope(|scope| {
            let other = scope.spawn(|| {
                start.wait();
                upgrade::admit(&agent)
            });
            start.wait();
            let rolled = upgrade::rollback(&agent, Choice::Keep);
            (rolled, other.join().unwrap())
        });
        match (&rolled, &admitted) {
            // The app started first: rollback refused, the profile stays upgraded.
            (Err(Refusal::Busy), Ok(_)) => assert_eq!(upgrade::state(&agent), Ok(State::Upgraded)),
            // Rollback ran first; the app then upgraded again (with a new backup)
            // or was turned away while rollback held the profile.
            (Ok(_), Ok(_)) => assert_eq!(upgrade::state(&agent), Ok(State::Upgraded)),
            (Ok(_), Err(Refusal::Busy)) => assert_eq!(upgrade::state(&agent), Ok(State::Original)),
            other => panic!("{other:?}"),
        }
        drop(admitted);
    }
}

/// An artifact id in the form both readers accept.
fn artifact_id(n: u32) -> String {
    format!("artifact-{n:032x}")
}
/// Append rows to a session's artifact log the way the released 3.3.2 app
/// writes them: every field, keys sorted, compact separators.
fn artifact_log(session: &Path, ids: &[String]) -> PathBuf {
    let mut name = session.as_os_str().to_owned();
    name.push(".artifacts.jsonl");
    let path = PathBuf::from(name);
    let mut bytes = fs::read(&path).unwrap_or_default();
    for id in ids {
        let row = json!({
            "type": "artifact",
            "id": id,
            "digest": "0".repeat(64),
            "kind": "text",
            "byteSize": 1,
            "createdAtMs": 1,
            "producer": {"sessionEntryId": null, "toolCallId": null},
            "retained": false,
        });
        bytes.extend(row.to_string().bytes());
        bytes.push(b'\n');
    }
    fs::write(&path, bytes).unwrap();
    path
}
fn relative(agent: &Path, path: &Path) -> String {
    path.strip_prefix(agent)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned()
}

#[test]
fn artifact_logs_are_copied_and_kept_like_sessions() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let log = artifact_log(&session, &[artifact_id(1)]);
    let saved = fs::read(&log).unwrap();
    upgrade::upgrade(&agent).unwrap();
    let rel = relative(&agent, &log);
    assert_eq!(
        fs::read(agent.join(MARK).join("backup").join(&rel)).unwrap(),
        saved
    );
    artifact_log(&session, &[artifact_id(2)]);
    let after = contents(&agent);
    let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
    let change = upgrade::Change {
        path: rel,
        records: vec![artifact_id(2)],
    };
    assert_eq!(report.kept, [change]);
    assert_eq!(contents(&agent), after);
}

/// The native artifact store rewrites the whole log, in its own key order,
/// when it adds a row. Both readers read rows, not bytes, so keeping it is
/// safe while every earlier row is still there, unchanged and in order.
#[cfg(feature = "coding")]
#[test]
fn keep_accepts_a_log_the_native_artifact_store_rewrote() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    // The released app's reader drops a repeated identical row.
    let log = artifact_log(&session, &[artifact_id(1), artifact_id(1)]);
    upgrade::upgrade(&agent).unwrap();
    let saved = fs::read(&log).unwrap();
    let catalog = agent.join("sessions");
    let store = artifacts::Store::new(&agent, &catalog, artifacts::Limits::default()).unwrap();
    let added = store
        .promote(
            &relative(&catalog, &session),
            b"native output",
            "text",
            artifacts::Producer::default(),
            false,
            2,
        )
        .unwrap();
    assert!(
        !fs::read(&log).unwrap().starts_with(&saved),
        "the native store no longer rewrites the log; this test lost its point"
    );
    let after = originals(&agent);
    let change = upgrade::Change {
        path: relative(&agent, &log),
        records: vec![added],
    };
    let plan = upgrade::plan(&agent).unwrap();
    assert_eq!(
        plan.keep.as_ref().map(|r| &r.kept),
        Ok(&vec![change.clone()])
    );
    let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
    assert_eq!(report.kept, [change]);
    assert_eq!(originals(&agent), after);
}

/// K11-9 (e). Keeping is judged as the released reader reads a log. A row it
/// refuses makes it refuse the whole log (`artifact_manifest.py:238-293`), so
/// such a log cannot be handed back; a last line cut off in the middle is
/// repaired by it and the rows before stay (`:125-159`), so they are kept.
#[test]
fn keep_judges_a_log_as_the_released_reader_reads_it() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let log = artifact_log(&session, &[artifact_id(1)]);
    upgrade::upgrade(&agent).unwrap();
    let rel = relative(&agent, &log);
    let saved = fs::read(&log).unwrap();
    let with = |more: &[u8]| fs::write(&log, [&saved[..], more].concat()).unwrap();

    with(b"{\"type\":\"artifact\",\"id\":\"x\",\"producer\":{}}\n");
    assert_eq!(upgrade::plan(&agent).unwrap().keep, Err(vec![rel.clone()]));

    fs::write(&log, &saved).unwrap();
    artifact_log(&session, &[artifact_id(2)]);
    let two = fs::read(&log).unwrap();
    fs::write(&log, [&two[..], b"{\"ty"].concat()).unwrap();
    let keep = upgrade::plan(&agent).unwrap().keep.unwrap();
    assert_eq!(
        keep.kept,
        [upgrade::Change {
            path: rel.clone(),
            records: vec![artifact_id(2)],
        }]
    );

    // Readable, but the released app would join its next row to this one.
    fs::write(&log, &two[..two.len() - 1]).unwrap();
    assert_eq!(upgrade::plan(&agent).unwrap().keep, Err(vec![rel.clone()]));
    // The same for an open last line of a vertical tab or a form feed: both
    // readers skip it as blank, and the next row written after it is no row.
    for tail in [&b"\x0b"[..], b"\x0c", b" \x0c"] {
        fs::write(&log, [&two[..], tail].concat()).unwrap();
        assert_eq!(upgrade::plan(&agent).unwrap().keep, Err(vec![rel.clone()]));
    }
    // Blank lines that end, and an open one of spaces, stay harmless.
    for tail in [&b"\x0c\n"[..], b" ", b"\t"] {
        fs::write(&log, [&two[..], tail].concat()).unwrap();
        assert!(upgrade::plan(&agent).unwrap().keep.is_ok());
    }
}

#[test]
fn keep_refuses_a_log_whose_earlier_rows_changed() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let log = artifact_log(&session, &[artifact_id(1), artifact_id(2)]);
    upgrade::upgrade(&agent).unwrap();
    let rel = relative(&agent, &log);
    // Each way an earlier row can stop being what the previous reader read.
    let rows = |ids: &[u32], retained: bool| -> String {
        ids.iter()
            .map(|n| {
                let mut row: Value = serde_json::from_str(
                    fs::read_to_string(agent.join(MARK).join("backup").join(&rel))
                        .unwrap()
                        .lines()
                        .next()
                        .unwrap(),
                )
                .unwrap();
                row["id"] = json!(artifact_id(*n));
                row["retained"] = json!(retained);
                format!("{row}\n")
            })
            .collect()
    };
    for (name, bytes) in [
        ("a row changed", rows(&[1, 2], true)),
        ("a row removed", rows(&[1], false)),
        ("rows reordered", rows(&[2, 1, 3], false)),
        (
            "a row that is not an artifact",
            rows(&[1, 2], false) + "{\"id\":\"x\"}\n",
        ),
    ] {
        fs::write(&log, bytes).unwrap();
        assert_eq!(
            upgrade::plan(&agent).unwrap().keep,
            Err(vec![rel.clone()]),
            "{name}"
        );
    }
}

#[test]
fn a_project_folder_named_like_a_journal_is_still_backed_up() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let folder = agent.join("sessions/--private-tmp-app.native-ios--");
    fs::create_dir(&folder).unwrap();
    let moved = folder.join(session.file_name().unwrap());
    fs::copy(&session, &moved).unwrap();
    upgrade::upgrade(&agent).unwrap();
    let rel = relative(&agent, &moved);
    assert_eq!(
        fs::read(agent.join(MARK).join("backup").join(&rel)).unwrap(),
        fs::read(&moved).unwrap()
    );
    let written = native_turn(&moved);
    let report = upgrade::plan(&agent).unwrap().restore.unwrap();
    assert_eq!(
        report.dropped,
        [upgrade::Change {
            path: rel,
            records: vec![written]
        }]
    );
}

#[test]
fn a_new_session_the_previous_reader_cannot_open_is_not_kept() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    let folder = session_files(&agent)[0].parent().unwrap().to_owned();
    let new = folder.join("2026-12-19T00-00-00-000000Z_0123456789abcdef0123456789abcdef.jsonl");
    fs::write(
        &new,
        b"{\"type\":\"session\",\"version\":3,\"id\":\"x\",\"cwd\":\"/w\"}\nnot json\n",
    )
    .unwrap();
    let before = tree(&agent);
    for choice in [Choice::Keep] {
        assert_eq!(
            upgrade::rollback(&agent, choice),
            Err(Refusal::CannotKeep(vec![relative(&agent, &new)]))
        );
        assert_eq!(tree(&agent), before);
    }
    fs::remove_file(&new).unwrap();
    upgrade::rollback(&agent, Choice::Keep).unwrap();
}

#[test]
fn a_second_app_starting_during_the_upgrade_waits_for_it() {
    let (_home, agent) = profile("3.3.2");
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
        let first = scope.spawn(|| {
            upgrade::upgrade_observed(&agent, &mut |step| {
                if step == Step::Locked {
                    start.wait();
                    std::thread::sleep(std::time::Duration::from_millis(300));
                }
            })
        });
        start.wait();
        let second = upgrade::admit(&agent);
        assert!(second.is_ok(), "{second:?}");
        first.join().unwrap().unwrap();
    });
}

#[test]
fn a_linked_session_lock_is_refused_and_never_followed() {
    let (home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let mut lock = session.as_os_str().to_owned();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    fs::remove_file(&lock).unwrap();
    let outside = home.path().join("outside");
    std::os::unix::fs::symlink(&outside, &lock).unwrap();
    let before = tree(&agent);
    assert!(matches!(upgrade::upgrade(&agent), Err(Refusal::Foreign(_))));
    assert!(!outside.exists(), "the link was followed");
    assert_eq!(tree(&agent), before);
}

#[test]
fn a_later_linked_artifact_lock_is_refused_before_staging_or_creating_locks() {
    let (home, agent) = profile("3.3.2");
    let files = session_files(&agent);
    assert!(files.len() > 1);
    let first = files[0].with_extension("jsonl.lock");
    fs::remove_file(first).unwrap();
    let last = files
        .last()
        .unwrap()
        .with_extension("jsonl.artifacts.jsonl.lock");
    if last.try_exists().unwrap() {
        fs::remove_file(&last).unwrap();
    }
    let outside = home.path().join("outside");
    std::os::unix::fs::symlink(&outside, last).unwrap();
    let before = tree(&agent);
    let mut staged = false;
    let result = upgrade::upgrade_observed(&agent, &mut |step| staged |= step == Step::Staged);
    assert!(matches!(result, Err(Refusal::Foreign(_))));
    assert!(!outside.exists());
    assert!(!staged);
    assert_eq!(tree(&agent), before);
}

#[test]
fn keep_refuses_a_later_linked_log_lock_before_recreating_an_earlier_lock() {
    for new_group in [false, true] {
        let (home, agent) = profile("3.3.2");
        upgrade::upgrade(&agent).unwrap();
        let files = session_files(&agent);
        fs::remove_file(files[0].with_extension("jsonl.lock")).unwrap();
        let last = if new_group {
            sessions_in(&agent, &agent.join("sessions/zz-new"), "new", 1).remove(0)
        } else {
            files.last().unwrap().clone()
        };
        let lock = last.with_extension("jsonl.artifacts.jsonl.lock");
        if !new_group {
            fs::remove_file(&lock).unwrap();
        }
        let outside = home.path().join("outside");
        std::os::unix::fs::symlink(&outside, &lock).unwrap();
        let before = tree(&agent);
        let result = upgrade::rollback(&agent, Choice::Keep);
        assert!(matches!(result, Err(Refusal::Foreign(_))), "{result:?}");
        assert!(!outside.exists());
        assert!(
            tree(&agent) == before,
            "changed profile, new group = {new_group}"
        );
    }
}

#[test]
fn keep_visits_a_saved_session_and_its_new_log_in_one_group() {
    let (_home, agent) = profile("3.3.2");
    let files = session_files(&agent);
    assert!(files.len() > 1);
    upgrade::upgrade(&agent).unwrap();
    let log = artifact_log(&files[0], &[artifact_id(77)]);
    let mut visits = 0;
    let report = upgrade::rollback_observed(&agent, Choice::Keep, &mut |step| {
        if step == Step::Group {
            visits += 1;
        }
    })
    .unwrap();
    assert_eq!(report.new, [relative(&agent, &log)]);
    assert_eq!(visits, files.len());
}

/// Too few open files for a profile of some hundred sessions (WP9-19).
const FEW: u64 = 64;
/// The usual limit on Linux, enough for some hundred sessions.
const ENOUGH: u64 = 1024;
/// Run `operation` on the profile in a child process that may have only
/// `limit` files open. Returns its exit code and what it said.
fn with_descriptors(limit: u64, agent: &Path, operation: &str) -> (Option<i32>, String) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "descriptor_child",
            "--ignored",
            "--test-threads=1",
            "--nocapture",
        ])
        .env("UPGRADE_FD_AGENT", agent)
        .env("UPGRADE_FD_OPERATION", operation)
        .env("UPGRADE_FD_LIMIT", limit.to_string())
        .output()
        .unwrap();
    let said = [out.stdout, out.stderr].concat();
    (
        out.status.code(),
        String::from_utf8_lossy(&said).into_owned(),
    )
}
#[test]
#[ignore = "child process of the descriptor tests"]
fn descriptor_child() {
    let Some(agent) = std::env::var_os("UPGRADE_FD_AGENT") else {
        return;
    };
    let agent = Path::new(&agent);
    unsafe extern "C" {
        fn getrlimit(resource: i32, limit: *mut [u64; 2]) -> i32;
        fn setrlimit(resource: i32, limit: *const [u64; 2]) -> i32;
    }
    const OPEN_FILES: i32 = if cfg!(target_os = "linux") { 7 } else { 8 };
    let wanted: u64 = std::env::var("UPGRADE_FD_LIMIT").unwrap().parse().unwrap();
    // The soft limit only: the hard one stays as the system gave it.
    let mut limits = [0u64; 2];
    // SAFETY: each call reads or writes only the two numbers it is given.
    assert_eq!(unsafe { getrlimit(OPEN_FILES, &mut limits) }, 0);
    assert!(wanted <= limits[1], "the system allows only {}", limits[1]);
    limits[0] = wanted;
    assert_eq!(unsafe { setrlimit(OPEN_FILES, &limits) }, 0);
    let done = |result: Result<(), Refusal>| match result {
        Ok(()) => std::process::exit(0),
        Err(refusal) => {
            eprintln!("refused: {refusal:?}");
            std::process::exit(3)
        }
    };
    match std::env::var("UPGRADE_FD_OPERATION").unwrap().as_str() {
        "upgrade" => done(upgrade::upgrade(agent).map(drop)),
        "keep" => done(upgrade::rollback(agent, Choice::Keep).map(drop)),
        // Another program creates session files without pause meanwhile.
        "busy" => {
            let folder = session_files(agent)[0].parent().unwrap().to_owned();
            let stop = std::sync::atomic::AtomicBool::new(false);
            let made = std::sync::atomic::AtomicU64::new(0);
            let header = b"{\"type\":\"session\",\"version\":3,\"id\":\"x\",\"cwd\":\"/w\"}\n";
            std::thread::scope(|scope| {
                let writer = scope.spawn(|| {
                    let mut n = 0u64;
                    while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                        n += 1;
                        if let Err(e) = fs::write(folder.join(format!("busy-{n}.jsonl")), header) {
                            return Err(format!("the writer failed at file {n}: {e}"));
                        }
                        made.store(n, std::sync::atomic::Ordering::Relaxed);
                        // Some hundred new files a second.
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    Ok(())
                });
                // The writer is under way before the upgrade starts.
                let waited = std::time::Instant::now();
                while made.load(std::sync::atomic::Ordering::Relaxed) < 5 {
                    if writer.is_finished() || waited.elapsed().as_secs() >= 10 {
                        stop.store(true, std::sync::atomic::Ordering::Relaxed);
                        eprintln!("the writer never got under way: {:?}", writer.join());
                        std::process::exit(4);
                    }
                    std::thread::yield_now();
                }
                let started = std::time::Instant::now();
                let result = upgrade::upgrade(agent).map(drop);
                let took = started.elapsed();
                stop.store(true, std::sync::atomic::Ordering::Relaxed);
                if let Err(said) = writer.join().unwrap() {
                    eprintln!("{said}");
                    std::process::exit(4);
                }
                if took >= std::time::Duration::from_secs(10) {
                    eprintln!("took {took:?}: {result:?}");
                    std::process::exit(5);
                }
                match result {
                    // The profile is listed once: files made after that are
                    // new, not part of the upgrade.
                    Ok(()) => std::process::exit(7),
                    // A lock or the listing took too long.
                    Err(Refusal::Busy) => std::process::exit(0),
                    other => done(other),
                }
            });
        }
        other => panic!("{other}"),
    }
}
/// Add `count` sessions to the profile, each a copy of its first one under
/// its own name and id, with the lock file the released app leaves beside
/// every session it wrote.
fn many_sessions(agent: &Path, count: usize) {
    let folder = session_files(agent)[0].parent().unwrap().to_owned();
    for path in sessions_in(agent, &folder, "many", count) {
        fs::write(path.with_extension("jsonl.lock"), b"").unwrap();
    }
}
/// Write `count` sessions named `<name>-<n>.jsonl` into `folder`, without
/// lock files. Returns their paths.
fn sessions_in(agent: &Path, folder: &Path, name: &str, count: usize) -> Vec<PathBuf> {
    let text = fs::read_to_string(&session_files(agent)[0]).unwrap();
    let (header, rest) = text.split_once('\n').unwrap();
    let mut header: Value = serde_json::from_str(header).unwrap();
    fs::create_dir_all(folder).unwrap();
    (0..count)
        .map(|n| {
            header["id"] = json!(format!("{name}-{n:04}"));
            let path = folder.join(format!("{name}-{n:04}.jsonl"));
            fs::write(&path, format!("{header}\n{rest}")).unwrap();
            path
        })
        .collect()
}
/// Every file that was there `before` still has its bytes.
fn unchanged(agent: &Path, before: &Tree, label: &str) {
    let after = tree(agent);
    for (path, bytes) in before {
        assert_eq!(after.get(path), Some(bytes), "{label}: {path:?}");
    }
}
/// Hold the lock of `session` as a released app writing to it does.
fn held_lock(session: &Path) -> fs::File {
    let mut lock = session.as_os_str().to_owned();
    lock.push(".lock");
    let lock = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(lock)
        .unwrap();
    lock.lock().unwrap();
    lock
}
/// K11-8 (WP9-19). A profile holds as many chats as a person has had. The
/// run locks one group at a time, so some hundred sessions are upgraded and
/// rolled back where the system allows a program only 64 open files. Before,
/// each session's lock stayed open for the whole run and such a profile was
/// refused.
#[test]
fn a_profile_of_some_hundred_sessions_goes_both_ways_under_a_small_limit() {
    let (_home, agent) = profile("3.3.2");
    many_sessions(&agent, 300);
    // One session has no lock file yet, as when the released app never wrote to it.
    sessions_in(&agent, &agent.join("sessions/new"), "bare", 1);
    let before = contents(&agent);
    let ok = |operation: &str| {
        let (code, said) = with_descriptors(FEW, &agent, operation);
        assert_eq!(code, Some(0), "{operation}: {said}");
    };
    ok("upgrade");
    assert_eq!(contents(&agent), before);
    assert_eq!(upgrade::state(&agent).unwrap(), State::Upgraded);
    assert_eq!(upgrade::verify(&agent), Ok(()));
    native_turn(&session_files(&agent)[0]);
    let written = contents(&agent);
    ok("keep");
    assert_eq!(contents(&agent), written);
    assert_eq!(upgrade::state(&agent).unwrap(), State::Original);
}
/// A lock that stays held: the run is `Busy`. No file of the person is
/// different afterwards, and the next call starts over.
#[test]
fn a_held_lock_is_busy_with_no_file_of_the_person_changed() {
    let (_home, agent) = profile("3.3.2");
    let held = held_lock(&session_files(&agent)[0]);
    let before = contents(&agent);
    let (code, said) = with_descriptors(FEW, &agent, "upgrade");
    assert_eq!(code, Some(3), "{said}");
    assert!(said.contains("refused: Busy"), "{said}");
    assert_eq!(contents(&agent), before);
    assert!(matches!(
        upgrade::state(&agent),
        Ok(State::Original | State::Staging)
    ));
    drop(held);
    upgrade::upgrade(&agent).unwrap();
    assert_eq!(upgrade::verify(&agent), Ok(()));
    assert_eq!(contents(&agent), before);
}
/// WP9-19, review. Walking the session folders takes one open folder at a
/// time, however deep they are: thirty-four sessions thirty folders down are
/// upgraded and rolled back under the small limit.
#[test]
fn a_deep_folder_of_sessions_fits_beside_its_locks() {
    let (_home, agent) = profile("3.3.2");
    let mut deep = agent.join("sessions");
    for level in 0..30 {
        deep.push(format!("level-{level}"));
    }
    for path in sessions_in(&agent, &deep, "deep", 34) {
        fs::write(path.with_extension("jsonl.lock"), b"").unwrap();
    }
    let before = contents(&agent);
    for operation in ["upgrade", "keep"] {
        let (code, said) = with_descriptors(FEW, &agent, operation);
        assert_eq!(code, Some(0), "{operation}: {said}");
        assert_eq!(contents(&agent), before, "{operation}");
    }
    assert_eq!(upgrade::state(&agent).unwrap(), State::Original);
}
/// WP9-19. Another program that creates sessions without pause must not use
/// up the files this one may open, nor keep it going round. The profile is
/// listed once, so under a small limit and under the usual one the run ends
/// in time: in a complete upgrade of what was listed, or in `Busy` with no
/// file of the person changed.
#[test]
fn sessions_created_without_pause_end_in_time_and_never_exhaust_open_files() {
    let mut ended = BTreeMap::new();
    for limit in [FEW, ENOUGH, FEW, ENOUGH] {
        let (_home, agent) = profile("3.3.2");
        let before = tree(&agent);
        let (code, said) = with_descriptors(limit, &agent, "busy");
        let how = match code {
            Some(0) => {
                assert!(matches!(
                    upgrade::state(&agent),
                    Ok(State::Original | State::Staging)
                ));
                unchanged(&agent, &before, "refused");
                "busy"
            }
            Some(7) => {
                assert_eq!(upgrade::state(&agent).unwrap(), State::Upgraded);
                assert_eq!(upgrade::verify(&agent), Ok(()), "limit {limit}");
                unchanged(&agent, &before, "upgraded");
                "upgraded"
            }
            _ => panic!("limit {limit}: {code:?} {said}"),
        };
        *ended.entry(how).or_insert(0) += 1;
    }
    eprintln!("writer without pause, four runs: {ended:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn a_session_path_that_is_not_text_is_refused() {
    use std::os::unix::ffi::OsStrExt;
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let folder = agent
        .join("sessions")
        .join(std::ffi::OsStr::from_bytes(b"--caf\xe9--"));
    fs::create_dir(&folder).unwrap();
    fs::copy(&session, folder.join("s.jsonl")).unwrap();
    let before = tree(&agent);
    assert!(matches!(upgrade::upgrade(&agent), Err(Refusal::Foreign(_))));
    assert_eq!(tree(&agent), before);
}

/// A record the released app appends, under the same lock it takes.
fn previous_version_turn(path: &Path) -> String {
    let mut s = Session::open(path).unwrap();
    s.append(&user("written by the previous version meanwhile"))
        .unwrap()
}

#[test]
fn a_resumed_rollback_lists_turns_the_previous_version_wrote_meanwhile() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    let [first, second] = <[PathBuf; 2]>::try_from(session_files(&agent)).unwrap();
    let native = [native_turn(&first), native_turn(&second)];
    // Killed when the rollback and its report were recorded.
    assert!(killed_at(&agent, "keep", Step::RollingBack));
    assert_eq!(upgrade::state(&agent), Ok(State::RollingBack));
    assert_eq!(upgrade::admit_existing(&agent).map(drop), Err(Refusal::RollbackUnfinished));
    // The person opens the previous version, which ignores the marker.
    let meanwhile = [
        previous_version_turn(&first),
        previous_version_turn(&second),
    ];
    let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
    assert_eq!(upgrade::state(&agent), Ok(State::Original));
    let change = |path: &Path, records: Vec<String>| upgrade::Change {
        path: relative(&agent, path),
        records,
    };
    assert!(report.dropped.is_empty());
    assert_eq!(
        report.kept,
        [
            change(&first, vec![native[0].clone(), meanwhile[0].clone()]),
            change(&second, vec![native[1].clone(), meanwhile[1].clone()]),
        ]
    );
}

#[test]
fn the_plan_shows_what_a_restore_drops_when_keeping_is_impossible() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    let [first, second] = <[PathBuf; 2]>::try_from(session_files(&agent)).unwrap();
    let bytes = fs::read(&first).unwrap();
    let cut = bytes[..bytes.len() - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .unwrap()
        + 1;
    fs::write(&first, &bytes[..cut]).unwrap();
    let written = native_turn(&second);
    let before = tree(&agent);
    let plan = upgrade::plan(&agent).unwrap();
    assert_eq!(plan.keep, Err(vec![relative(&agent, &first)]));
    assert_eq!(
        plan.restore.unwrap().dropped,
        [
            upgrade::Change {
                path: relative(&agent, &first),
                records: vec![]
            },
            upgrade::Change {
                path: relative(&agent, &second),
                records: vec![written]
            },
        ]
    );
    assert_eq!(tree(&agent), before);
}

#[test]
fn a_marker_that_names_files_outside_the_profile_is_refused() {
    let (home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    let state = agent.join(MARK).join("state.json");
    let mut mark: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    let files = mark["files"].as_object_mut().unwrap();
    let (_, saved) = files
        .iter()
        .next()
        .map(|(k, v)| (k.clone(), v.clone()))
        .unwrap();
    files.insert("../../outside".into(), saved);
    fs::write(&state, mark.to_string()).unwrap();
    let before = tree(home.path());
    for result in [
        upgrade::upgrade(&agent).map(drop),
        upgrade::rollback(&agent, Choice::Keep).map(drop),
        upgrade::admit(&agent).map(drop),
    ] {
        assert!(
            matches!(result, Err(Refusal::PartlyUpgraded(_))),
            "{result:?}"
        );
    }
    assert_eq!(tree(home.path()), before);
}

#[test]
fn a_marker_whose_report_names_a_file_it_never_saved_is_refused() {
    let (home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    native_turn(&session_files(&agent)[0]);
    assert!(killed_at(&agent, "keep", Step::RollingBack));
    let state = agent.join(MARK).join("state.json");
    let mut mark: Value = serde_json::from_slice(&fs::read(&state).unwrap()).unwrap();
    mark["report"]["dropped"]
        .as_array_mut()
        .unwrap()
        .push(json!({"path": "sessions/never-saved.jsonl", "records": []}));
    fs::write(&state, mark.to_string()).unwrap();
    let before = tree(home.path());
    for choice in [Choice::Keep] {
        let result = upgrade::rollback(&agent, choice);
        assert!(
            matches!(result, Err(Refusal::PartlyUpgraded(_))),
            "{choice:?}: {result:?}"
        );
    }
    assert_eq!(tree(home.path()), before);
}

#[test]
fn a_resumed_keep_does_not_list_a_file_still_deleted_as_dropped() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    fs::remove_file(agent.join("settings.json")).unwrap();
    let session = session_files(&agent)[0].clone();
    let written = native_turn(&session);
    // The interrupted rollback listed settings.json as removed.
    assert!(killed_at(&agent, "keep", Step::RollingBack));
    assert!(!agent.join("settings.json").exists());
    let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
    assert!(!agent.join("settings.json").exists());
    assert_eq!(report.dropped, []);
    assert_eq!(report.removed, ["settings.json"]);
    assert_eq!(
        report.kept,
        [upgrade::Change {
            path: relative(&agent, &session),
            records: vec![written]
        }]
    );
}

/// Files created after the upgrade are judged by the same readers as the
/// files the upgrade saved.
#[test]
fn a_new_half_written_settings_file_blocks_both_ways_back() {
    let (_home, agent) = profile("3.3.2");
    fs::remove_file(agent.join("settings.json")).unwrap();
    upgrade::upgrade(&agent).unwrap();
    fs::write(agent.join("settings.json"), b"{\"packa").unwrap();
    let plan = upgrade::plan(&agent).unwrap();
    assert_eq!(plan.keep, Err(vec!["settings.json".to_owned()]));
    assert_eq!(plan.restore, Err(vec!["settings.json".to_owned()]));
}

#[test]
fn a_new_session_the_native_reader_rejects_blocks_both_ways_back() {
    // Its entry names a parent that is not there.
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    let source = session_files(&agent)[0].clone();
    let header = fs::read_to_string(&source)
        .unwrap()
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let broken = source.with_file_name("2026-12-19T00-00-00-000000Z_broken.jsonl");
    let entry = json!({"type": "message", "id": "e1", "parentId": "missing",
        "timestamp": "2026-12-19T00:00:00Z",
        "message": {"role": "user", "content": "x", "timestamp": 1}});
    fs::write(&broken, format!("{header}\n{entry}\n")).unwrap();
    let rel = relative(&agent, &broken);
    let plan = upgrade::plan(&agent).unwrap();
    assert_eq!(plan.keep, Err(vec![rel.clone()]));
    assert_eq!(plan.restore, Err(vec![rel]));
}

#[test]
fn the_plan_of_an_unfinished_rollback_says_so() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    native_turn(&session_files(&agent)[0]);
    assert!(killed_at(&agent, "keep", Step::RollingBack));
    assert_eq!(upgrade::plan(&agent), Err(Refusal::RollbackUnfinished));
}

#[test]
fn a_half_written_settings_file_is_not_taken_as_the_backup() {
    let (_home, agent) = profile("3.3.2");
    fs::write(agent.join("settings.json"), b"{\"packa").unwrap();
    let before = tree(&agent);
    assert_eq!(
        upgrade::upgrade(&agent).map(drop),
        Err(Refusal::Damaged("settings.json".into()))
    );
    assert_eq!(tree(&agent), before);
    // An empty file is what some released versions leave; it is copied as it is.
    fs::write(agent.join("settings.json"), b"").unwrap();
    upgrade::upgrade(&agent).unwrap();
}

#[test]
fn rollback_reports_files_deleted_and_created_since_the_upgrade() {
    let (_home, agent) = profile("3.3.2");
    fs::remove_file(agent.join("settings.json")).unwrap();
    upgrade::upgrade(&agent).unwrap();
    let [first, _] = <[PathBuf; 2]>::try_from(session_files(&agent)).unwrap();
    fs::remove_file(&first).unwrap();
    fs::write(agent.join("settings.json"), b"{}").unwrap();
    let plan = upgrade::plan(&agent).unwrap();
    let keep = plan.keep.unwrap();
    assert_eq!(keep.removed, [relative(&agent, &first)]);
    assert_eq!(keep.new, ["settings.json".to_owned()]);
    let restore = plan.restore.unwrap();
    assert_eq!(restore.new, ["settings.json".to_owned()]);
    assert!(restore.removed.is_empty());
    let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
    assert_eq!(report, keep);
    assert!(!first.exists());
}

#[test]
fn the_copy_records_the_mode_each_file_had() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, agent) = profile("3.3.2");
    let settings = agent.join("settings.json");
    fs::set_permissions(&settings, fs::Permissions::from_mode(0o640)).unwrap();
    upgrade::upgrade(&agent).unwrap();
    let mark: Value =
        serde_json::from_slice(&fs::read(agent.join(MARK).join("state.json")).unwrap()).unwrap();
    assert_eq!(mark["files"]["settings.json"]["mode"], 0o640);
}

#[test]
fn keep_receipt_and_verified_copy_survive_the_next_upgrade() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        let id = upgrade::upgrade(&agent).unwrap().id;
        let saved = tree(&agent.join(MARK).join("backup"));
        let session = session_files(&agent)[0].clone();
        native_turn(&session);
        let report = upgrade::rollback(&agent, Choice::Keep).unwrap();
        let kept = agent.join(format!("{MARK}-kept-{id}"));
        assert_eq!(
            agent.join(report.backup.as_ref().unwrap()),
            kept.join("backup")
        );
        assert!(
            kept.join("backup").is_dir(),
            "Keep deleted the verified copy"
        );
        let receipt: Value =
            serde_json::from_slice(&fs::read(kept.join("state.json")).unwrap()).unwrap();
        assert_eq!(receipt["id"], id);
        assert_eq!(receipt["report"], json!(report));
        assert_eq!(tree(&kept.join("backup")), saved);
        let first = tree(&kept);
        assert_ne!(upgrade::upgrade(&agent).unwrap().id, id);
        upgrade::rollback(&agent, Choice::Keep).unwrap();
        assert_eq!(tree(&kept), first);
    }
}

#[test]
fn keep_receipt_never_replaces_an_existing_directory() {
    let (_home, agent) = profile("3.3.2");
    let id = upgrade::upgrade(&agent).unwrap().id;
    fs::create_dir(agent.join(format!("{MARK}-kept-{id}"))).unwrap();
    let before = tree(&agent);
    assert!(upgrade::rollback(&agent, Choice::Keep).is_err());
    assert!(tree(&agent) == before);
}

#[test]
fn keep_receipt_refuses_a_disappeared_backup_after_interruption() {
    let (_home, agent) = profile("3.3.2");
    upgrade::upgrade(&agent).unwrap();
    assert!(killed_at(&agent, "keep", Step::RollingBack));
    fs::rename(agent.join(MARK).join("backup"), agent.join("moved")).unwrap();
    let before = tree(&agent);
    assert!(upgrade::rollback(&agent, Choice::Keep).is_err());
    assert!(tree(&agent) == before);
}

#[test]
fn keep_receipt_refuses_an_unchanged_invalid_log() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let log = artifact_log(&session, &[]);
    fs::write(
        &log,
        b"{\"type\":\"artifact\",\"id\":\"x\",\"producer\":{}}\n",
    )
    .unwrap();
    upgrade::upgrade(&agent).unwrap();
    let before = tree(&agent);
    assert_eq!(
        upgrade::plan(&agent).unwrap().keep,
        Err(vec![relative(&agent, &log)])
    );
    assert!(matches!(
        upgrade::rollback(&agent, Choice::Keep),
        Err(Refusal::CannotKeep(_))
    ));
    assert!(tree(&agent) == before);
}

#[test]
fn keep_receipt_refuses_a_missing_saved_log_for_a_surviving_chat() {
    let (_home, agent) = profile("3.3.2");
    let session = session_files(&agent)[0].clone();
    let log = artifact_log(&session, &[artifact_id(1)]);
    upgrade::upgrade(&agent).unwrap();
    fs::remove_file(&log).unwrap();
    let before = tree(&agent);
    assert_eq!(
        upgrade::plan(&agent).unwrap().keep,
        Err(vec![relative(&agent, &log)])
    );
    assert!(matches!(
        upgrade::rollback(&agent, Choice::Keep),
        Err(Refusal::CannotKeep(_))
    ));
    assert!(tree(&agent) == before);
}

#[test]
fn keep_receipt_collision_after_preflight_preserves_both_directories() {
    let (_home, agent) = profile("3.3.2");
    let id = upgrade::upgrade(&agent).unwrap().id;
    let destination = agent.join(format!("{MARK}-kept-{id}"));
    let result = upgrade::rollback_observed(&agent, Choice::Keep, &mut |step| {
        if step == Step::RollingBack {
            fs::create_dir(&destination).unwrap();
        }
    });
    assert!(result.is_err());
    assert!(tree(&destination).is_empty());
    assert_eq!(upgrade::state(&agent), Ok(State::RollingBack));
    upgrade::verify(&agent).unwrap();
    fs::remove_dir(&destination).unwrap();
    upgrade::rollback(&agent, Choice::Keep).unwrap();
    assert!(destination.join("backup").is_dir());
}

fn check_non_object_settings(bytes: &[u8]) {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        fs::write(agent.join("settings.json"), bytes).unwrap();
        let before = tree(&agent);
        // Released SettingsManager normalizes non-objects to empty settings.
        // Native inspection must surface the same damage that blocks backup.
        let inspected = upgrade::inspect(&agent).map(drop);
        assert_eq!(tree(&agent), before);
        let refused = Err(Refusal::Damaged("settings.json".into()));
        assert_eq!(upgrade::upgrade(&agent).map(drop), refused);
        assert_eq!(tree(&agent), before);
        assert_eq!(inspected, refused, "{release}");
    }
}

#[test]
fn inspect_refuses_array_settings() {
    check_non_object_settings(b"[]");
}

#[test]
fn inspect_refuses_null_settings() {
    check_non_object_settings(b"null");
}

#[test]
fn inspect_keeps_the_other_sessions_when_one_header_is_unreadable() {
    for release in RELEASES {
        let (_home, agent) = profile(release);
        let mut wanted = released_view(&expected(release));
        let first = wanted["sessions"].as_array_mut().unwrap().remove(0);
        let path = first["path"].as_str().unwrap();
        fs::write(agent.join(path), b"invalid header\n").unwrap();
        let before = tree(&agent);
        let listed = upgrade::inspect(&agent);
        assert_eq!(tree(&agent), before);
        let listed = listed.unwrap();
        assert_eq!(listed.unreadable_sessions, [path], "{release}");
        assert_eq!(view(&listed), wanted, "{release}");
    }
}

#[test]
fn inspect_still_refuses_a_newer_session_format() {
    let (_home, agent) = profile("3.3.2");
    let file = &session_files(&agent)[0];
    let text = fs::read_to_string(file).unwrap();
    fs::write(file, text.replacen("\"version\":3", "\"version\":4", 1)).unwrap();
    let before = tree(&agent);
    assert_eq!(
        upgrade::inspect(&agent),
        Err(Refusal::Newer(relative(&agent, file)))
    );
    assert_eq!(tree(&agent), before);
}

#[test]
fn rollback_refuses_legacy_string_results_without_rewriting_the_profile() {
    for release in RELEASES {
        for role in ["assistant", "toolResult"] {
            let (_home, agent) = profile(release);
            upgrade::upgrade(&agent).unwrap();
            let file = session_files(&agent)[0].clone();
            let rel = relative(&agent, &file);
            let mut journal = Session::open(&file).unwrap();
            let parent = journal.leaf.clone();
            let message = json!({"role":role,"content":"saved text"});
            let original = fs::read(&file).unwrap();
            // Model a pre-fix Rust record. The native reader can open it,
            // but the released reader tries to deserialize each character.
            let record = json!({"id":"old-text","parentId":parent,"type":"message",
                "nativeOperation":"legacy","message":message});
            let mut bytes = original.clone();
            bytes.extend_from_slice(format!("\n{record}\n").as_bytes());
            fs::write(&file, bytes).unwrap();
            assert_eq!(
                Session::read(&file).unwrap().leaf.as_deref(),
                Some("old-text")
            );
            let before = tree(&agent);
            assert_eq!(upgrade::plan(&agent).unwrap().keep, Err(vec![rel.clone()]));
            assert_eq!(
                upgrade::rollback(&agent, Choice::Keep),
                Err(Refusal::CannotKeep(vec![rel]))
            );
            assert_eq!(tree(&agent), before);
            // Rebuild the fixture with the current writer for the positive control.
            fs::write(&file, original).unwrap();
            journal
                .append(&serde_json::from_value(message).unwrap())
                .unwrap();
            let saved = fs::read(&file).unwrap();
            upgrade::rollback(&agent, Choice::Keep).unwrap();
            assert_eq!(fs::read(&file).unwrap(), saved);
        }
    }
}
