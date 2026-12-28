use super::*;
use crate::turns::Audience::{Other, Owner, Teammate};
use std::fs;

#[derive(Clone, Default)]
struct Offline {
    package: Option<String>,
    link: Option<Link>,
    archive: Vec<u8>,
    writes: usize,
    lose_reply: bool,
    stale_readback: bool,
}

impl Transport for Offline {
    fn find_package(&self, _: &str) -> Result<Option<String>> {
        Ok(self.package.clone())
    }

    fn owned(&self, name: &str) -> Result<Option<Link>> {
        Ok(self.link.clone().filter(|link| link.name == name))
    }

    fn resolve(&self, id: &str) -> Result<Option<Link>> {
        let mut live = self.link.clone().filter(|link| link.share_id == id);
        if self.stale_readback && let Some(link) = &mut live {
            link.version.version_id = "moved".into();
        }
        Ok(live)
    }

    fn download(&self, _: &Link) -> Result<Vec<u8>> {
        Ok(self.archive.clone())
    }

    fn publish(&mut self, request: Publication<'_>) -> Result<Link> {
        assert_eq!(request.previous, self.link.as_ref());
        let link = Link {
            share_id: "link1".into(),
            name: request.name.into(),
            url: "https://share.invalid/link1".into(),
            version: request.version.clone(),
        };
        self.archive = request.archive.to_vec();
        self.package = Some(link.version.package_id.clone());
        self.link = Some(link.clone());
        self.writes += 1;
        if std::mem::take(&mut self.lose_reply) {
            return Err(fault("unavailable"));
        }
        Ok(link)
    }

    fn revoke(&mut self, link: &Link) -> Result<bool> {
        assert_eq!(Some(link), self.link.as_ref());
        self.link = None;
        Ok(true)
    }
}

fn bot(h: &Host, name: &str) -> String {
    let view = h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":name,"name":name})).unwrap();
    let id = view["bot"]["id"].as_str().unwrap();
    let home = h.state.join("homes").join(id);
    fs::create_dir_all(home.join("memory")).unwrap();
    fs::write(home.join("SOUL.md"), "Original").unwrap();
    fs::write(home.join("memory/keep.md"), "Picked").unwrap();
    fs::write(home.join("memory/private.md"), "Private").unwrap();
    id.to_owned()
}

fn picks() -> Selection<'static> {
    Selection { memory: &["keep"], skills: &[], purpose: "Notes", agent: "codex" }
}

fn fixture() -> (tempfile::TempDir, Host, String) {
    let root = crate::test_profile();
    let h = crate::open(root.path()).unwrap();
    h.sharing(&Owner, true, true).unwrap();
    let id = bot(&h, "Notes");
    (root, h, id)
}

#[test]
fn reviewed_picks_are_frozen_replaced_bound_and_expiring() {
    let (_root, h, id) = fixture();
    let mut s = Links::new(&h, Offline::default());
    let first = s.prepare(&Owner, &id, &picks(), "").unwrap();
    let newer = s.prepare(&Owner, &id, &picks(), "").unwrap();
    assert_eq!(s.view(&Owner, &id, &first.id, "soul").unwrap_err().code, "candidate_expired");
    assert!(s.view(&Owner, &bot(&h, "Other"), &newer.id, "soul").is_err());
    fs::write(h.state.join("homes").join(&id).join("memory/keep.md"), "Changed").unwrap();
    let picked = s.view(&Owner, &id, &newer.id, "memory:keep").unwrap();
    assert_eq!(picked[0].text.as_deref(), Some("Picked"));
    assert!(s.view(&Owner, &id, &newer.id, "memory:private").is_err());
    assert!(s.view(&Owner, &id, &newer.id, "memory:../SOUL").is_err());
    assert!(s.publish(&Owner, &id, &newer.id, "password=synthetic", None).is_err());
    s.candidates.front_mut().unwrap().expires_at = 0;
    assert_eq!(s.publish(&Owner, &id, &newer.id, "", None).unwrap_err().code, "candidate_expired");
    assert_eq!(s.cloud.writes, 0);
}

#[test]
fn lost_reply_reads_back_the_one_link_and_stale_reviews_cannot_create() {
    let (_root, h, id) = fixture();
    let mut s = Links::new(&h, Offline { lose_reply: true, ..Offline::default() });
    let c = s.prepare(&Owner, &id, &picks(), "").unwrap();
    fs::write(h.state.join("homes").join(&id).join("memory/keep.md"), "After review").unwrap();
    let publish = |s: &mut Links<'_, Offline>| s.publish(&Owner, &id, &c.id, " Connect first ", None);
    assert_eq!(publish(&mut s).unwrap_err().code, "unavailable");
    let link = publish(&mut s).unwrap();
    assert_eq!(s.cloud.writes, 1);
    assert!(publish(&mut s).is_err());
    assert_eq!(s.status(&Owner, &id).unwrap().as_ref(), Some(&link));
    let review = s.review(&Owner, &link.share_id, None).unwrap().unwrap();
    let exact = read_package(&s.cloud.archive, &link.version.expected()).unwrap();
    assert!(exact.files.iter().any(|(p, bytes)| p == "memory/keep.md" && bytes.as_slice() == b"Picked"));
    assert_eq!(review.preview.setup_note.as_deref(), Some("Connect first"));
    assert_eq!(review.preview.memory, ["keep"]);
    assert!(!review.preview.files.iter().any(|p| p.contains("private")));
    let next = s.prepare(&Owner, &id, &picks(), "New").unwrap();
    let moved = s.publish(&Owner, &id, &next.id, "New", Some(&link)).unwrap();
    assert_eq!(moved.share_id, link.share_id);
    assert_ne!(moved.version, link.version);
    assert!(s.review(&Owner, &link.share_id, Some(&link.version.version_id)).unwrap().is_none());
    let choice = Choice { agent: "codex", tool_ids: &[] };
    assert_eq!(s.import_review(&Owner, &review.id, "copy", &choice).unwrap_err().code, "link_moved");
    let receiving_root = crate::test_profile();
    let recipient = crate::open(receiving_root.path()).unwrap();
    recipient.sharing(&Owner, true, true).unwrap();
    let mut receiver = Links::new(&recipient, s.cloud.clone());
    let expired = receiver.review(&Owner, &link.share_id, None).unwrap().unwrap();
    receiver.reviews.front_mut().unwrap().expires_at = 0;
    assert_eq!(receiver.import_review(&Owner, &expired.id, "copy", &choice).unwrap_err().code,
               "review_expired");
    let current = receiver.review(&Owner, &link.share_id, None).unwrap().unwrap();
    let made = receiver.import_review(&Owner, &current.id, "copy", &choice).unwrap();
    assert_ne!(made.bot, id);
    assert!(receiver.import_review(&Owner, &current.id, "copy", &choice).unwrap().existing);
    let pending = s.prepare(&Owner, &id, &picks(), "").unwrap();
    assert!(s.stop(&Owner, &id, &link).is_err());
    assert!(s.stop(&Owner, &id, &moved).unwrap());
    assert!(s.publish(&Owner, &id, &pending.id, "", Some(&moved)).is_err());
    assert!(!s.stop(&Owner, &id, &moved).unwrap());
    assert!(s.status(&Owner, &id).unwrap().is_none());
    receiver.cloud = s.cloud.clone();
    assert_eq!(receiver.import_review(&Owner, &current.id, "again", &choice).unwrap_err().code,
               "link_stopped");
    assert_eq!(recipient.roster(&Owner).unwrap().len(), 1);
    assert_eq!(h.roster(&Owner).unwrap().len(), 1);
}

#[test]
fn no_authority_from_a_candidate_or_a_cloud_response() {
    let (_root, h, id) = fixture();
    let mut s = Links::new(&h, Offline::default());
    let c = s.prepare(&Owner, &id, &picks(), "").unwrap();
    for actor in [Other, Teammate("invited".into())] {
        assert!(s.view(&actor, &id, &c.id, "soul").is_err());
        assert!(s.publish(&actor, &id, &c.id, "", None).is_err());
        assert!(s.review(&actor, "link1", None).is_err());
    }
    h.set_team_blocked(true).unwrap();
    assert!(s.publish(&Owner, &id, &c.id, "", None).is_err());
    h.set_team_blocked(false).unwrap();
    h.sharing(&Owner, true, false).unwrap();
    assert!(s.publish(&Owner, &id, &c.id, "", None).is_err());
    h.sharing(&Owner, true, true).unwrap();
    s.cloud.package = Some("created-elsewhere".into());
    assert!(s.publish(&Owner, &id, &c.id, "", None).is_err());
    assert_eq!(s.cloud.writes, 0);
    let c = s.prepare(&Owner, &id, &picks(), "").unwrap();
    s.cloud.stale_readback = true;
    assert!(s.publish(&Owner, &id, &c.id, "", None).is_err());
    s.cloud.stale_readback = false;
    s.cloud.archive[0] ^= 1;
    assert!(s.review(&Owner, "link1", None).is_err());
    h.sharing(&Owner, false, false).unwrap();
    assert!(s.status(&Owner, &id).is_err());
}
