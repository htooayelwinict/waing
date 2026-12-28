use crate::{
    Host, Result, imports::{self, MANIFEST_PATH, PackageMeta}, ipc, proposals::Proposal,
    share_devices::Grant, turns::Audience::Owner,
};
use serde_json::{Value, json};

fn call(host: &Host, bot: &str, request: Value) -> Result<Value> {
    let q = json!({"panel":"sharing","roster":host.roster_id,"bot":bot,"request":request});
    ipc::panel(host, &q, None, &ipc::telegram::State::default()).map(|v| v["data"].clone())
}

fn create(h: &Host, name: &str) -> String {
    h.roster_change("local", json!({"action":"bots.create","target":"local",
        "operation_id":format!("make-{name}"),"name":name})).unwrap()["bot"]["id"]
        .as_str().unwrap().to_owned()
}

#[test]
fn local_invites_observe_the_team_switch_and_removal_retires_only_that_grant() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = create(&h, "Atlas");
    let b = create(&h, "Iris");
    let add = json!({"action":"teamShares.add","emails":[" Me@example.org ","me@example.org"]});
    assert_eq!(call(&h, &a, add.clone()).unwrap_err().code, "sharing_off");
    h.sharing(&Owner, true, true).unwrap();
    let added = call(&h, &a, add.clone()).unwrap();
    assert_eq!(added["emailed"], false);
    assert_eq!(added["added"].as_array().unwrap().len(), 1);
    let id = added["added"][0]["shareId"].as_str().unwrap();
    assert_eq!(added["added"][0]["email"], "me@example.org");
    assert_eq!(call(&h, &a, add).unwrap()["added"], json!([]));
    let resend = json!({"action":"teamShares.resend","shareId":id});
    let renewed = call(&h, &a, resend.clone()).unwrap();
    assert_eq!(renewed["shareId"], id);
    assert_eq!(renewed["emailed"], false);
    h.share_resolve(&a, id, "me@example.org", "alice", Some("private name")).unwrap();
    for bot in [&a, &b] {
        h.grant_bot_share(&Owner, bot, "alice").unwrap();
        assert!(matches!(h.admit_share_computer(bot, "alice", "private key").unwrap(), Grant::Key(_)));
    }
    let list = json!({"action":"teamShares.list"});
    let view = call(&h, &a, list.clone()).unwrap();
    assert_eq!(view["shares"][0]["kind"], "account");
    assert!(!view.to_string().contains("private"));
    assert!(!view.to_string().contains("alice"));
    assert!(call(&h, &a, resend).is_err());
    let remove = json!({"action":"teamShares.remove","shareId":id});
    call(&h, &b, remove.clone()).unwrap();
    assert!(h.shared_with(&a, "alice").unwrap());
    h.sharing(&Owner, true, false).unwrap();
    assert_eq!(call(&h, &a, list).unwrap()["shares"], json!([]));
    assert_eq!(call(&h, &a, remove.clone()).unwrap_err().code, "sharing_off");
    h.sharing(&Owner, true, true).unwrap();
    h.connection().unwrap().execute_batch(
        "CREATE TEMP TRIGGER hold_revoke BEFORE DELETE ON share_grants
         BEGIN SELECT RAISE(ABORT,'blocked'); END;",
    ).unwrap();
    assert!(call(&h, &a, remove.clone()).is_err());
    assert!(h.shared_with(&a, "alice").unwrap());
    assert_eq!(h.share_devices(&Owner).unwrap().len(), 2);
    h.connection().unwrap().execute_batch("DROP TRIGGER hold_revoke").unwrap();
    call(&h, &a, remove.clone()).unwrap();
    call(&h, &a, remove).unwrap();
    assert!(!h.shared_with(&a, "alice").unwrap());
    assert_eq!(h.admit_share_computer(&a, "alice", "private key").unwrap(), Grant::Refused);
    assert_eq!(h.share_devices(&Owner).unwrap().len(), 1);
    assert_eq!(h.share_devices(&Owner).unwrap()[0].bot, b);
}

#[test]
fn asking_a_declined_account_again_does_not_restore_its_previous_devices() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = create(&h, "Atlas");
    h.sharing(&Owner, true, true).unwrap();
    let invite = h.share_add(&Owner, &bot, &["me@example.org"], 1).unwrap();
    let old = &invite[0].share_id;
    h.share_resolve(&bot, old, "me@example.org", "alice", None).unwrap();
    h.grant_bot_share(&Owner, &bot, "alice").unwrap();
    assert!(matches!(h.admit_share_computer(&bot, "alice", "public").unwrap(), Grant::Key(_)));
    h.share_answer(&bot, old, "alice", false, 2).unwrap();
    for stale in [
        json!({"action":"teamShares.resend","shareId":old}),
        json!({"action":"teamShares.resend","shareId":old,"renewDeclined":false}),
        json!({"action":"teamShares.resend","shareId":old,"renewDeclined":"true"}),
    ] {
        assert!(call(&h, &bot, stale).is_err());
        assert!(!h.shared_with(&bot, "alice").unwrap());
    }
    let resend = json!({"action":"teamShares.resend","shareId":old,"renewDeclined":true});
    let renewed = call(&h, &bot, resend.clone()).unwrap();
    assert_ne!(renewed["shareId"].as_str(), Some(old.as_str()));
    assert_eq!(renewed["emailed"], false);
    assert!(h.share_devices(&Owner).unwrap().is_empty());
    assert_eq!(h.admit_share_computer(&bot, "alice", "public").unwrap(), Grant::Refused);
    assert_eq!(call(&h, &bot, resend).unwrap_err().code, "share_missing");
}

#[test]
fn legacy_remove_revokes_parent_and_phone_and_fresh_resolution_ends_orphans_only() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = create(&h, "Atlas");
    h.sharing(&Owner, true, true).unwrap();
    let first = h.share_add(&Owner, &bot, &["a@example.org"], 1).unwrap();
    let id = &first[0].share_id;
    h.share_resolve(&bot, id, "a@example.org", "alice", None).unwrap();
    let grant = h.grant_bot_share(&Owner, &bot, "alice").unwrap();
    let Grant::Key(parent) = h.admit_share_computer(&bot, "alice", "computer").unwrap()
        else { panic!() };
    assert!(matches!(h.provision_share_phone(&parent, &grant, "phone").unwrap(), Grant::Key(_)));
    assert_eq!(h.share_remove(&Owner, &bot, id).unwrap().as_deref(), Some("alice"));
    assert_eq!(h.share_remove(&Owner, &bot, id).unwrap(), None);
    assert!(h.share_devices(&Owner).unwrap().is_empty());
    assert_eq!(h.admit_share_computer(&bot, "alice", "computer").unwrap(), Grant::Refused);

    // Simulate a profile predating atomic removal, with a surviving orphan grant.
    h.grant_bot_share(&Owner, &bot, "alice").unwrap();
    assert!(matches!(h.admit_share_computer(&bot, "alice", "old").unwrap(), Grant::Key(_)));
    let later = h.share_add(&Owner, &bot, &["a@example.org","alias@example.org"], 2).unwrap();
    h.share_resolve(&bot, &later[0].share_id, &later[0].email, "alice", None).unwrap();
    assert_eq!(h.admit_share_computer(&bot, "alice", "old").unwrap(), Grant::Refused);
    assert!(h.share_devices(&Owner).unwrap().is_empty());
    h.grant_bot_share(&Owner, &bot, "alice").unwrap();
    let active = h.admit_share_computer(&bot, "alice", "new").unwrap();
    assert!(matches!(&active, Grant::Key(_)));
    for row in &later {
        h.share_resolve(&bot, &row.share_id, &row.email, "alice", None).unwrap();
        assert_eq!(h.admit_share_computer(&bot, "alice", "new").unwrap(), active);
    }
    assert_eq!(h.shares(&Owner, &bot).unwrap().len(), 1);
}

#[test]
fn only_an_effective_decline_ends_devices_and_legacy_renewal_forgets_old_grants() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = create(&h, "Atlas");
    h.sharing(&Owner, true, true).unwrap();
    let rows = h.share_add(&Owner, &bot, &["a@example.org","b@example.org"], 1).unwrap();
    for (row, account) in rows.iter().zip(["alice", "bob"]) {
        h.share_resolve(&bot, &row.share_id, &row.email, account, None).unwrap();
        h.grant_bot_share(&Owner, &bot, account).unwrap();
        assert!(matches!(h.admit_share_computer(&bot, account, "public").unwrap(), Grant::Key(_)));
    }
    let id = &rows[0].share_id;
    h.share_answer(&bot, id, "bob", false, 2).unwrap();
    h.share_answer(&bot, &rows[1].share_id, "bob", true, 3).unwrap();
    h.share_answer(&bot, &rows[1].share_id, "bob", false, 4).unwrap();
    assert_eq!(h.share_devices(&Owner).unwrap().len(), 2);
    h.share_answer(&bot, id, "alice", false, 5).unwrap();
    assert_eq!(h.admit_share_computer(&bot, "alice", "public").unwrap(), Grant::Refused);
    assert_eq!(h.share_devices(&Owner).unwrap().len(), 1);
    // Older declined rows could retain a device grant.
    h.grant_bot_share(&Owner, &bot, "alice").unwrap();
    let next = h.share_renew(&Owner, &bot, id, 6).unwrap();
    assert_ne!(&next, id);
    assert_eq!(h.admit_share_computer(&bot, "alice", "public").unwrap(), Grant::Refused);
    h.grant_bot_share(&Owner, &bot, "alice").unwrap();
    h.share_answer(&bot, id, "alice", false, 7).unwrap();
    assert!(matches!(h.admit_share_computer(&bot, "alice", "new").unwrap(), Grant::Key(_)));
    assert_eq!(h.share_devices(&Owner).unwrap().len(), 2);
}

#[test]
fn the_share_write_rechecks_pause_and_skip_while_removal_stays_available() {
    for pause in [true, false] {
        let dir = crate::test_profile();
        let h = crate::open(dir.path()).unwrap();
        let bot = create(&h, "Atlas");
        h.sharing(&Owner, true, true).unwrap();
        let invites = h.share_add(&Owner, &bot, &["a@example.org","b@example.org"], 1).unwrap();
        let id = &invites[0].share_id;
        assert!(call(&h, &bot, json!({"action":"teamShares.resend","shareId":id,
            "renewDeclined":true})).is_err());
        h.share_resolve(&bot, id, "a@example.org", "alice", None).unwrap();
        h.grant_bot_share(&Owner, &bot, "alice").unwrap();
        let before = h.bot_status(&ipc::owner(&bot)).unwrap();
        assert!(before.enabled && !before.paused);
        let expected = if pause {
            h.roster_change(&bot, json!({"action":"bots.update","target":bot,
                "operation_id":"pause","paused":true})).unwrap();
            "bot_paused"
        } else {
            h.roster_change("local", json!({"action":"settings.update","target":"local",
                "operation_id":"skip","enabled":false})).unwrap();
            "bots_disabled"
        };
        assert_eq!(h.share_add(&Owner, &bot, &["c@example.org"], 2).unwrap_err().code, expected);
        assert_eq!(h.share_renew(&Owner, &bot, &invites[1].share_id, 3).unwrap_err().code, expected);
        assert_eq!(h.shares(&Owner, &bot).unwrap().len(), 2);
        assert_eq!(h.share_remove(&Owner, &bot, id).unwrap().as_deref(), Some("alice"));
        assert_eq!(h.admit_share_computer(&bot, "alice", "public").unwrap(), Grant::Refused);
    }
}

#[test]
fn denied_claims_and_malformed_invite_batches_never_change_the_list() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = create(&h, "Atlas");
    h.sharing(&Owner, true, true).unwrap();
    for q in [
        json!({"action":"teamShares.add","emails":[]}),
        json!({"action":"teamShares.add","emails":["me@example.org","bad"]}),
        json!({"action":"teamShares.add","emails":["me@example.org"],"account":"forged"}),
        json!({"action":"teamShares.add","emails":["me@example.org"],"signedIn":true}),
        json!({"action":"teamShares.add","emails":["token=hidden@example.org"]}),
        json!({"action":"teamShares.resolve","account":"forged"}),
        json!({"action":"teamShares.add","emails":vec!["me@example.org";51]}),
        json!({"action":"proposal.review","offerId":"x","proposer":"other"}),
        json!({"action":"import.preview","importId":"copy","agent":"codex","path":"../home"}),
    ] {
        assert!(call(&h, &a, q).is_err());
    }
    assert!(h.shares(&Owner, &a).unwrap().is_empty());
    for q in [
        json!({"action":"import.preview","importId":"copy","agent":"codex","path":"../home"}),
        json!({"action":"import.preview","importId":"copy","agent":"codex","archiveHex":"zz"}),
        json!({"action":"import.preview","importId":"copy","agent":"codex","archiveHex":"abc"}),
        json!({"action":"import.preview","importId":"copy","agent":"codex","archiveHex":"00"}),
        json!({"action":"import.preview","importId":"copy","agent":"unknown","archiveHex":package("body")}),
    ] {
        assert!(call(&h, "", q).is_err());
    }
    assert_eq!(h.roster(&Owner).unwrap().len(), 1);
}

fn propose(h: &Host, bot: &str, id: &str, template: Option<&str>, purpose: &str) {
    let now = imports::now_ms();
    h.propose(bot, id, &Proposal {
        name:"Reader", purpose, agent:Some("codex"), mascot:Some("H1"),
        template, expires:now + 60_000,
    }, now).unwrap();
}

#[test]
fn review_binds_a_single_proposer_and_offer_and_cancellation_wins() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let a = create(&h, "Atlas");
    let b = create(&h, "Iris");
    for bot in [&a, &b] { propose(&h, bot, "x", None, "Summarize releases"); }
    propose(&h, &a, "y", None, "Summarize releases");
    let review = call(&h, &a, json!({"action":"proposal.review","offerId":"x"})).unwrap();
    assert_eq!(review["state"], "open");
    assert_eq!(review["agent"], "codex");
    assert_eq!(review["mascot"], "H1");
    let mut q = json!({"action":"proposal.confirm","offerId":"x","reviewDigest":review["reviewDigest"]});
    assert!(call(&h, &a, q.clone()).is_err());
    q["confirm"] = json!(true);
    assert!(call(&h, &b, q.clone()).is_err());
    q["offerId"] = json!("y");
    assert!(call(&h, &a, q.clone()).is_err());
    q["offerId"] = json!("x");
    call(&h, &a, json!({"action":"proposal.cancel","offerId":"x"})).unwrap();
    assert_eq!(call(&h, &a, q).unwrap_err().code, "offer_cancelled");
    assert_eq!(h.roster(&Owner).unwrap().len(), 2);
    propose(&h, &a, "sensitive", None, "token=hidden");
    assert!(call(&h, &a, json!({"action":"proposal.review","offerId":"sensitive"})).is_err());
    call(&h, &a, json!({"action":"proposal.cancel","offerId":"sensitive"})).unwrap();
}

fn package(soul: &str) -> String {
    let manifest = json!({"schemaVersion":1,"name":"Reader","purpose":"Reads releases",
        "agentHint":"claude","skills":[],"tools":[{"id":"docs","name":"Docs",
            "url":"https://example.org/tool","headerNames":["Authorization"]}],
        "connectors":[],"schedules":[{"id":"s1","name":"Daily","prompt":"private prompt",
            "rrule":"FREQ=DAILY;BYHOUR=9","results":"chat"}],
        "eventSuggestions":[],"memory":[],"setupNote":"private note"}).to_string();
    let archive = imports::write_package(&PackageMeta {
        package_id:"template", version_id:"v1", name:"bot-reader", display_name:"Reader",
        description:"", created_at:"2026-11-08T00:00:00.000Z",
    }, &[(MANIFEST_PATH, manifest.as_bytes()), ("SOUL.md", soul.as_bytes())]).unwrap();
    imports::hex(&archive)
}

#[test]
fn a_template_confirmation_requires_the_exact_archive_and_replays_after_restart() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = create(&h, "Atlas");
    propose(&h, &bot, "card", Some("template"), "Summarize releases");
    let bytes = package("private soul");
    let review = call(&h, &bot, json!({"action":"proposal.review","offerId":"card",
        "archiveHex":bytes})).unwrap();
    assert_eq!(review["package"]["agentHint"], "claude");
    assert!(!review.to_string().contains("private"));
    let mut q = json!({"action":"proposal.confirm","offerId":"card","confirm":true,
        "archiveHex":package("different body"),"reviewDigest":review["reviewDigest"]});
    assert!(call(&h, &bot, q.clone()).is_err());
    assert_eq!(h.roster(&Owner).unwrap().len(), 1);
    q["archiveHex"] = json!(bytes);
    let made = call(&h, &bot, q.clone()).unwrap();
    assert_eq!(made["existing"], false);
    drop(h);
    let h = crate::open(dir.path()).unwrap();
    let replay = call(&h, &bot, q).unwrap();
    assert_eq!(replay["botId"], made["botId"]);
    assert_eq!(replay["existing"], true);
    assert_eq!(h.roster(&Owner).unwrap().len(), 2);
}

#[test]
fn a_first_import_binds_the_agent_archive_and_operation_and_never_accepts_tools() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let mut preview = json!({"action":"import.preview","importId":"copy","archiveHex":package("private soul")});
    assert!(call(&h, "", preview.clone()).is_err());
    preview["agent"] = json!("codex");
    let review = call(&h, "", preview.clone()).unwrap();
    assert_eq!(review["agent"], "codex");
    assert_eq!(review["package"]["tools"], 1);
    assert_eq!(review["toolIds"], json!([]));
    for hidden in ["private", "example.org","Authorization","SOUL.md"] {
        assert!(!review.to_string().contains(hidden));
    }
    let mut q = preview.clone();
    q["action"] = json!("import.confirm");
    q["confirm"] = json!(true);
    q["reviewDigest"] = review["reviewDigest"].clone();
    for (field, value) in [
        ("agent",json!("claude")), ("archiveHex",json!(package("different body"))),
        ("importId",json!("copy-two")), ("toolIds",json!(["docs"])),
        ("path",json!("/tmp/other")), ("confirm",json!(false)), ("reviewDigest",json!("")),
    ] {
        let mut changed = q.clone();
        changed[field] = value;
        assert!(call(&h, "", changed).is_err());
    }
    assert!(call(&h, "forged", q.clone()).is_err());
    assert!(h.roster(&Owner).unwrap().is_empty());
    let made = call(&h, "", q.clone()).unwrap();
    assert_eq!(made["existing"], false);
    assert_eq!(call(&h, "", q.clone()).unwrap()["existing"], true);
    let bot = made["botId"].as_str().unwrap();
    assert!(h.imported_schedules(&Owner, bot).unwrap()[0].paused);
    preview["agent"] = json!("claude");
    q["reviewDigest"] = call(&h, "", preview).unwrap()["reviewDigest"].clone();
    q["agent"] = json!("claude");
    assert_eq!(call(&h, "", q).unwrap_err().code, "import_conflict");
    assert_eq!(h.roster(&Owner).unwrap().len(), 1);
}

#[test]
fn a_completed_template_without_an_archive_receipt_cannot_be_bound_retroactively() {
    let dir = crate::test_profile();
    let h = crate::open(dir.path()).unwrap();
    let bot = create(&h, "Atlas");
    propose(&h, &bot, "prior", Some("template"), "Summarize releases");
    let card = h.offer(&Owner, &bot, "prior").unwrap();
    let original = super::archive(&json!(package("first content"))).unwrap();
    let made = h.confirm_offer(&Owner, &bot, "prior", &card.digest, Some(&original),
        imports::now_ms()).unwrap();
    let changed = package("other content");
    let review = call(&h, &bot, json!({"action":"proposal.review","offerId":"prior",
        "archiveHex":changed})).unwrap();
    let q = json!({"action":"proposal.confirm","offerId":"prior","confirm":true,
        "archiveHex":changed,"reviewDigest":review["reviewDigest"]});
    for _ in 0..2 {
        assert_eq!(call(&h, &bot, q.clone()).unwrap_err().code, "proposal_changed");
    }
    assert_eq!(h.offer(&Owner, &bot, "prior").unwrap().bot, Some(made.bot));
    assert_eq!(h.roster(&Owner).unwrap().len(), 2);
}

#[test]
fn large_archive_frames_bind_the_entire_review_and_publish_only_on_completion(){
    use waing_bots_wire::PANEL_CHUNK;
    let dir=crate::test_profile();
    let h=crate::open(dir.path()).unwrap();
    let archive=package(&"a".repeat(PANEL_CHUNK));
    assert!(archive.len()>waing_bots_wire::MAX_BODY);
    let frame=|offset:usize|json!({"action":"import.preview","agent":"codex","importId":"copy",
        "transfer":"a".repeat(32),"offset":offset,"total":archive.len(),
        "archiveHex":archive[offset..archive.len().min(offset+PANEL_CHUNK)]});
    assert!(call(&h,"",frame(PANEL_CHUNK)).is_err());
    assert_eq!(call(&h,"",frame(0)).unwrap()["next"],PANEL_CHUNK);
    assert!(call(&h,"",frame(0)).is_err());
    for (field,value) in [("transfer",json!("b".repeat(32))),("agent",json!("claude")),
        ("action",json!("import.confirm")),("total",json!(waing_bots_wire::ARCHIVE_HEX_LIMIT+2)),
        ("archiveHex",json!("ff")),("importId",json!("other"))]{
        let mut q=frame(PANEL_CHUNK);
        q[field]=value;
        assert!(call(&h,"",q).is_err());
    }
    let busy=h.clone();
    super::transfer::sweep(&busy,std::time::Instant::now()+std::time::Duration::from_secs(121));
    assert!(call(&h,"",frame(PANEL_CHUNK)).is_err());
    let mut review=Value::Null;
    for offset in (0..archive.len()).step_by(PANEL_CHUNK){
        review=call(&h,"",frame(offset)).unwrap();
    }
    assert!(review["reviewDigest"].is_string());
    assert!(h.roster(&Owner).unwrap().is_empty());
    let mut result=Value::Null;
    for offset in (0..archive.len()).step_by(PANEL_CHUNK){
        let mut q=frame(offset);
        q["action"]=json!("import.confirm");
        q["transfer"]=json!("b".repeat(32));
        q["confirm"]=json!(true);
        q["reviewDigest"]=review["reviewDigest"].clone();
        assert!(h.roster(&Owner).unwrap().is_empty());
        result=call(&h,"",q).unwrap();
    }
    assert_eq!(result["existing"],false);
    assert_eq!(h.roster(&Owner).unwrap().len(),1);
}

#[test]
fn paired_confirmation_is_limited_to_the_reviewed_connection() {
    let source=crate::test_profile();
    let destination=crate::test_profile();
    let host=crate::open(source.path()).unwrap();
    let remote=std::sync::Arc::new(crate::open(destination.path()).unwrap());
    let bot=create(&host,"Atlas");
    let now=imports::now_ms();
    host.propose(&bot,"plain",&Proposal{name:"Reader",purpose:"Read notes",agent:Some("codex"),
        mascot:None,template:None,expires:now+60_000},now).unwrap();
    let target=remote.installation_id().unwrap();
    let read=||call(&host,&bot,json!({"action":"proposal.pairedReview","offerId":"plain","destination":target}));
    let confirm=|review:&Value|call(&host,&bot,json!({"action":"proposal.pairedConfirm",
        "offerId":"plain","destination":target,"confirm":true,"reviewDigest":review["reviewDigest"]}));
    assert!(read().is_err());
    let owner=host.bind_team_session("owner","owner",true,None).unwrap();
    owner.attach_offer_peer(remote.clone()).unwrap();
    let old=read().unwrap();
    owner.attach_offer_peer(remote.clone()).unwrap();
    assert!(confirm(&old).is_err());
    assert!(remote.roster(&Owner).unwrap().is_empty());
    let review=read().unwrap();
    let result=confirm(&review).unwrap();
    assert_eq!(result["state"],"created");
    let lookup=call(&host,&bot,json!({"action":"proposal.pairedLookup","offerId":"plain",
        "destination":target})).unwrap();
    assert_eq!(lookup,result);
    assert_eq!(remote.roster(&Owner).unwrap().len(),1);
    owner.sign_out().unwrap();
    assert!(read().is_err());
}

#[test]
fn retained_team_callbacks_release_account_routes_on_change_and_sign_out() {
    use std::sync::Arc;
    use crate::pairing::roster::{PairedServers,Server};
    struct Routes;
    impl crate::sharing::invitations::InvitationMail for Routes {
        fn send(&self,_:&str,_:&str,_:&str)->Result<bool>{panic!("no invitation")}
    }
    impl PairedServers for Routes {
        fn list(&self)->Result<Vec<Server>>{panic!("no inventory")}
        fn local_roster(&self,_:&Server,_:std::time::Duration)->Result<Value>{panic!("no pairing")}
    }
    let dir=crate::test_profile();
    let host=crate::open(dir.path()).unwrap();
    let routes=Arc::new(Routes);
    let first=host.bind_team_session("owner","owner",true,Some(routes.clone())).unwrap();
    first.attach_paired_servers(Some(routes.clone())).unwrap();
    let previous=Arc::downgrade(&routes);
    drop(routes);
    assert!(previous.upgrade().is_some());
    let replacement=Arc::new(Routes);
    let second=host.bind_team_session("owner","owner",true,Some(replacement.clone())).unwrap();
    assert!(previous.upgrade().is_none());
    assert!(first.sign_out().is_err());
    assert!(first.attach_paired_servers(Some(replacement.clone())).is_err());
    second.attach_paired_servers(Some(replacement.clone())).unwrap();
    let current=Arc::downgrade(&replacement);
    drop(replacement);
    second.sign_out().unwrap();
    assert!(current.upgrade().is_none());
    assert!(second.capability_changed(true).is_err());
}
