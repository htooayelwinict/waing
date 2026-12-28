use super::{exchange, owner, request, valid};
use waing_bots_wire::PANEL_CHUNK;
use serde_json::{Value, json};

#[test]
fn only_package_imports_are_independent_of_an_existing_bot() {
    let bot = "a".repeat(32);
    let (target, body) = request(json!({"action":"teamShares.list","botId":bot})).unwrap();
    assert_eq!(target, bot);
    assert_eq!(body, json!({"action":"teamShares.list"}));
    let preview = json!({"action":"import.preview","importId":"copy","archiveHex":"00","agent":"codex"});
    assert_eq!(request(preview.clone()).unwrap().0, "");
    let mut forged = preview;
    forged["botId"] = json!(bot);
    assert!(request(forged).is_err());
    assert!(request(json!({"action":"teamShares.list"})).is_err());
    assert!(request(json!({"action":"proposal.create","botId":bot})).is_err());
    assert!(request(json!({"action":"import.confirm","agent":"codex","archiveHex":"00",
        "importId":"copy","reviewDigest":"a".repeat(64)})).is_err());
}

#[test]
fn renewal_of_a_declined_account_is_explicit_on_resend_only() {
    let mut q = json!({"action":"teamShares.resend","botId":"a".repeat(32),
        "shareId":"b".repeat(32)});
    assert!(request(q.clone()).is_ok());
    q["renewDeclined"] = json!("true");
    assert!(request(q.clone()).is_err());
    q["renewDeclined"] = json!(true);
    assert_eq!(request(q.clone()).unwrap().1["renewDeclined"], true);
    q["action"] = json!("teamShares.remove");
    assert!(request(q).is_err());
}

#[test]
fn do_not_print_a_private_or_misrouted_host_response() {
    let add = json!({"action":"teamShares.add"});
    let mut data = json!({"added":[],"emailed":false});
    assert!(valid(&add, &data));
    data["emailed"] = json!(true);
    assert!(!valid(&add, &data));
    data["emailed"] = json!(false);
    data["added"] = json!([{"kind":"account","shareId":"a".repeat(32),
        "email":"me@example.org","accepted":false,"declined":false,"account":"private"}]);
    assert!(!valid(&add, &data));
    let confirm = json!({"action":"import.confirm"});
    let mut made = json!({"botId":"b".repeat(32),"existing":false});
    assert!(valid(&confirm, &made));
    made["path"] = json!("/private");
    assert!(!valid(&confirm, &made));
}

#[test]
fn oversized_archives_preserve_review_and_confirmation_fields_until_the_last_part() {
    let digest = "c".repeat(64);
    let package = json!({"name":"Atlas","purpose":"Notes","agentHint":"codex",
        "archiveSha256":digest,"files":1,"skills":0,"memory":0,"tools":0,
        "schedulesOff":0,"connectors":0,"droppedKeys":0});
    for (action,total) in [
        ("import.preview",PANEL_CHUNK+2),
        ("import.confirm",PANEL_CHUNK*2),
        ("proposal.review",PANEL_CHUNK*2+4),
        ("proposal.confirm",PANEL_CHUNK+6),
    ] {
        let archive = "aB".repeat(total/2);
        let mut q = if action.starts_with("import.") {
            json!({"action":action,"agent":"codex","importId":"copy"})
        } else {
            json!({"action":action,"offerId":"offer","botId":"a".repeat(32)})
        };
        let result = match action {
            "import.preview" => json!({"agent":"codex","package":package,"toolIds":[],"reviewDigest":digest}),
            "proposal.review" => json!({"name":"Atlas","purpose":"Notes","agent":"codex",
                "mascot":null,"templateId":"template","expires":42,"package":package,
                "toolIds":[],"reviewDigest":digest,"state":"open","reserved":false}),
            _ => {
                q["confirm"] = json!(true);
                q["reviewDigest"] = json!(digest);
                json!({"botId":"b".repeat(32),"existing":false})
            }
        };
        q["archiveHex"] = json!(archive);
        let (_, q) = request(q).unwrap();
        let mut fields = q.as_object().unwrap().clone();
        fields.remove("archiveHex");
        let mut offset = 0;
        let mut transfer = Value::Null;
        let data = exchange(q, |part| {
            assert_eq!(part.as_object().unwrap().len(), fields.len()+4);
            for (key,value) in &fields { assert_eq!(&part[key],value); }
            assert_eq!(part["total"],total);
            assert_eq!(part["offset"],offset);
            if offset == 0 {
                assert!(owner::id(&part["transfer"]));
                transfer = part["transfer"].clone();
            }
            assert_eq!(part["transfer"],transfer);
            let end = (offset+PANEL_CHUNK).min(total);
            assert!(part["archiveHex"] == &archive[offset..end]);
            offset = end;
            Ok(if end == total { result.clone() } else { json!({"next":end,"transfer":transfer}) })
        }).unwrap();
        assert_eq!(offset,total);
        assert_eq!(data,result);
    }
}

#[test]
fn an_unexpected_ack_stops_before_the_final_part_and_an_ack_cannot_confirm() {
    let q = json!({"action":"import.confirm","agent":"codex","importId":"copy",
        "archiveHex":"ff".repeat(PANEL_CHUNK/2+1),"confirm":true,"reviewDigest":"d".repeat(64)});
    for fault in ["offset","token","extra","premature","stale","final"] {
        let mut count = 0;
        let reply = exchange(q.clone(), |part| {
            count += 1;
            let mut ack = json!({"next":PANEL_CHUNK,"transfer":part["transfer"]});
            match fault {
                "offset" => ack["next"] = json!(PANEL_CHUNK-2),
                "token" => ack["transfer"] = json!("foreign"),
                "extra" => ack["path"] = json!("/private"),
                "premature" => ack = json!({"botId":"a".repeat(32),"existing":true}),
                "stale" => return Err("stale_revision"),
                _ => {}
            }
            Ok(ack)
        });
        assert_eq!(reply,Err(if fault == "stale" {"stale_revision"} else {owner::BAD}));
        assert_eq!(count,if fault == "final" {2} else {1});
    }
}

#[test]
fn single_frame_archives_and_plain_proposals_have_no_transfer_metadata() {
    for q in [
        json!({"action":"proposal.confirm","offerId":"offer","botId":"a".repeat(32),
            "confirm":true,"reviewDigest":"c".repeat(64)}),
        json!({"action":"import.confirm","agent":"codex","importId":"copy",
            "archiveHex":"00".repeat(PANEL_CHUNK/2),"confirm":true,"reviewDigest":"d".repeat(64)}),
    ] {
        let (_,body) = request(q).unwrap();
        let mut count = 0;
        exchange(body.clone(),|part| {
            count += 1;
            assert!(part == &body);
            Ok(json!({"botId":"b".repeat(32),"existing":true}))
        }).unwrap();
        assert_eq!(count,1);
    }
    let q = json!({"action":"import.preview","agent":"codex","importId":"copy","archiveHex":"aa"});
    for field in ["transfer","offset","total"] {
        let mut forged = q.clone();
        forged[field] = json!(0);
        assert!(request(forged).is_err());
    }
    for malformed in ["","f","zz","界界"] {
        let mut invalid = q.clone();
        invalid["archiveHex"] = json!(malformed);
        assert!(request(invalid).is_err());
    }
}

#[test]
fn paired_proposal_actions_require_a_bound_destination_without_an_archive() {
    let bot="a".repeat(32);
    let digest="d".repeat(64);
    for action in ["proposal.pairedReview","proposal.pairedLookup"] {
        let q=json!({"action":action,"botId":bot,"offerId":"offer_1","destination":"peer-1"});
        assert!(request(q.clone()).is_ok());
        for field in ["botId","offerId","destination"] {
            let mut missing=q.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(request(missing).is_err());
        }
        let mut archived=q;
        archived["archiveHex"]=json!("00");
        assert!(request(archived).is_err());
    }
    for action in ["proposal.pairedConfirm","proposal.pairedAbandon"] {
        let q=json!({"action":action,"botId":bot,"offerId":"offer_1","destination":"peer-1",
            "reviewDigest":digest,"confirm":true});
        assert!(request(q.clone()).is_ok());
        for field in ["reviewDigest","confirm"] {
            let mut missing=q.clone();
            missing.as_object_mut().unwrap().remove(field);
            assert!(request(missing).is_err());
        }
    }
    let too_long="x".repeat(129);
    for destination in ["","not/a-destination",too_long.as_str()] {
        assert!(request(json!({"action":"proposal.pairedLookup","botId":bot,
            "offerId":"offer_1","destination":destination})).is_err());
    }
}

#[test]
fn paired_proposal_replies_are_destination_bound_and_exact() {
    let bot="a".repeat(32);
    let digest="d".repeat(64);
    let review=json!({"action":"proposal.pairedReview","botId":bot,"offerId":"offer_1",
        "destination":"peer-1"});
    let reply=json!({"name":"Atlas","purpose":"Notes","agent":"codex","expires":42,
        "destination":"peer-1","state":"pending","reserved":false,"reviewDigest":digest});
    assert!(valid(&review,&reply));
    let mut leaked=reply.clone();
    leaked["package"]=json!({});
    assert!(!valid(&review,&leaked));
    let mut rerouted=reply;
    rerouted["destination"]=json!("peer-2");
    assert!(!valid(&review,&rerouted));
    for (action,state,bot_id) in [
        ("proposal.pairedLookup","pending",Value::Null),
        ("proposal.pairedAbandon","abandoned",Value::Null),
        ("proposal.pairedConfirm","created",json!("b".repeat(32))),
        ("proposal.pairedLookup","deleted",json!("b".repeat(32))),
    ] {
        let q=json!({"action":action,"botId":bot,"offerId":"offer_1","destination":"peer-1",
            "reviewDigest":digest,"confirm":true});
        let data=json!({"destination":"peer-1","state":state,"botId":bot_id});
        assert!(valid(&q,&data));
    }
}
