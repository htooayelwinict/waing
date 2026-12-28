// Shared setup for the row 02 tests: a private profile and roster edits through the
// public command boundary, as the terminal client sends them.
#![allow(dead_code)]
use waing_bots_host::{Host, open, turns::Audience::Owner};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

pub fn profile() -> (tempfile::TempDir, Host) {
    let d = tempfile::tempdir().unwrap();
    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let h = open(d.path()).unwrap();
    (d, h)
}

fn send(h: &Host, json: String, target: &str) -> Result<(), waing_bots_wire::Fault> {
    let frame = [&(json.len() as u32).to_be_bytes()[..], json.as_bytes()].concat();
    let request = waing_bots_wire::read_frame(&mut &frame[..]).unwrap();
    let actor = waing_bots_wire::Actor {
        bot: target.into(),
        grant_revision: 0,
        host: "local".into(),
        origin: "terminal".into(),
        person: "owner".into(),
        policy_revision: 0,
        role: "owner".into(),
        tenant: "local".into(),
    };
    h.apply(waing_bots_wire::Command { actor, request }).map(drop)
}

/// The terminal client reads the revision first; a test tries each until it is current.
fn with_revision(h: &Host, target: &str, body: impl Fn(u64) -> String) {
    for revision in 0..512 {
        match send(h, body(revision), target) {
            Err(e) if e.code == "stale_revision" => continue,
            other => return other.unwrap(),
        }
    }
    panic!("no current revision");
}

pub fn create(h: &Host, name: &str) -> String {
    with_revision(h, "local", |r| {
        format!(
            r#"{{"action":"bots.create","target":"local","expected_revision":{r},"major":1,"operation_id":"create-{name}","name":"{name}"}}"#
        )
    });
    roster(h)
        .into_iter()
        .find(|(_, n)| n == name)
        .map(|(id, _)| id)
        .unwrap()
}

pub fn delete(h: &Host, id: &str) {
    with_revision(h, id, |r| {
        format!(
            r#"{{"action":"bots.delete","target":"{id}","expected_revision":{r},"major":1,"operation_id":"delete-{id}","delete_folder":true}}"#
        )
    });
}

pub fn roster(h: &Host) -> Vec<(String, String)> {
    h.roster(&Owner).unwrap()
}

pub fn homes(root: &Path) -> Vec<String> {
    match fs::read_dir(root.join("bots/homes")) {
        Ok(entries) => entries
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect(),
        Err(_) => vec![],
    }
}
