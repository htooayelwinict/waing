use super::*;

#[test]
fn held_results_are_explicit_and_credentials_never_enter_the_owner_frame() {
    let request = json!({"action":"google.gmail.send","params":{"ref":"draft-1"},
        "operationId":"a".repeat(32),"account":"a@example.org","approve":true});
    let mut held = json!({"state":"transport_held","action":"google.gmail.send",
        "operationId":"a".repeat(32),"account":"a@example.org","write":true});
    assert!(valid(&request,&held));
    held["account"] = json!("b@example.org");
    assert!(!valid(&request,&held));
    held["account"] = json!("a@example.org");
    held["state"] = json!("sent");
    assert!(!valid(&request,&held));
    for key in ["file","accessToken","botToken","credentials","client_secret","address"] {
        let mut q = request.clone();
        q["params"][key] = json!("private");
        assert!(!safe(&q));
    }
}

#[cfg(feature="google-bots")]
#[test]
fn sign_in_control_results_cannot_carry_authorization_data() {
    let request=json!({"action":"google.signIn.wait","flowId":"a".repeat(43),"afterRevision":0});
    assert!(valid(&request,&json!({"revision":1,"state":"waiting"})));
    assert!(!valid(&request,&json!({"revision":1,"state":"waiting","url":"hidden"})));
    assert!(!valid(&request,&json!({"revision":2,"state":"unknown"})));
    assert!(!valid(&request,&json!({"revision":0,"state":"connected"})));
}

#[cfg(feature="google-bots")]
#[test]
fn queued_card_is_distinct_from_a_delivered_notice() {
    let r=json!({"action":"google.bot.connected","account":"owner@example.org"});
    assert!(valid(&r,&json!({"sent":false,"queued":true})));
    assert!(valid(&r,&json!({"sent":true,"queued":false})));
    assert!(!valid(&r,&json!({"sent":true,"queued":true})));
}

#[cfg(feature = "google-bots")]
#[test]
fn download_reassembles_only_the_requested_transfer() {
    let transfer = "a".repeat(32);
    let initial = json!({"result":{"transfer":transfer,"total":4}});
    let complete = download::assemble(initial.clone(), |id, offset| {
        assert_eq!((id, offset), (transfer.as_str(), 0));
        Ok(json!({"transfer":id,"total":4,"offset":offset,"data":"YQ=="}))
    }).unwrap();
    assert_eq!(complete, json!({"result":{"data":"YQ=="}}));
    let other = download::assemble(initial, |_, _| {
        Ok(json!({"transfer":"b".repeat(32),"total":4,"offset":0,"data":"YQ=="}))
    });
    assert_eq!(other, Err(owner::BAD));
}

#[cfg(feature="google-bots")]
#[test]
fn drive_version_is_optional_and_lossless_in_owner_responses() {
    let request=json!({"action":"google.drive.read","operationId":"a".repeat(32),"account":"owner@example.org"});
    let mut data=json!({"action":request["action"],"operationId":request["operationId"],
        "account":request["account"],"state":"ready","write":false,
        "result":{"account":request["account"],"text":"fixture",
            "file":{"id":"spec_000000000000007","name":"Spec","mimeType":"text/plain"}}});
    assert!(valid(&request,&data));
    data["result"]["file"]["version"]=json!("9007199254740993");
    assert!(valid(&request,&data));
    for bad in [json!(3),json!(""),json!("+3"),json!("18446744073709551616"),json!(null)] {
        data["result"]["file"]["version"]=bad;
        assert!(!valid(&request,&data));
    }
    data["result"]["file"]["version"]=json!("3");
    data["result"]["file"]["credentials"]=json!("forbidden");
    assert!(!valid(&request,&data));
}

#[cfg(feature="google-bots")]
#[test]
fn drive_search_checks_every_returned_version() {
    let request=json!({"action":"google.drive.search","operationId":"a".repeat(32),"account":"owner@example.org"});
    let file=json!({"id":"spec_000000000000007","name":"Spec","mimeType":"text/plain","version":"3"});
    let mut data=json!({"action":request["action"],"operationId":request["operationId"],
        "account":request["account"],"state":"ready","write":false,
        "result":{"account":request["account"],"files":[file,file]}});
    assert!(valid(&request,&data));
    data["result"]["files"][1]["version"]=json!("invalid");
    assert!(!valid(&request,&data));
}
