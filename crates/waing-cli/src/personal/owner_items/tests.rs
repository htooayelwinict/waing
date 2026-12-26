use super::*;

#[test]
fn only_accept_the_requested_item_and_local_outcome() {
    let request = json!({"action":"show","item":"mine"});
    let mut page = json!({"item":{"id":"mine","chatId":"room","title":"One","revision":1,
        "unread":true,"snoozed":false,"assignee":"chat","status":"waiting",
        "body":"Check back","blockers":0},"events":[{"revision":1,"kind":"status",
        "text":"Check back"}],"more":false});
    assert!(valid(&request, &page));
    page["item"]["id"] = json!("other");
    assert!(!valid(&request, &page));
    page["item"]["id"] = json!("mine");
    page["events"][0]["dispatch"] = json!("private");
    assert!(!valid(&request, &page));
    let comment = json!({"action":"comment","item":"mine","revision":1});
    assert!(valid(&comment, &json!({"commentRevision":2})));
    assert!(!valid(&comment, &json!({"commentRevision":2,"delivered":true})));
    assert!(!valid(&comment, &json!({"approved":true})));
}

#[test]
fn link_checks_and_actual_changes_are_distinct_and_revision_bound() {
    let mut q = json!({"action":"link","item":"mine","revision":4,"requestId":"ref",
        "refs":["pr:org/repo#12","https://example.org/notes"],"check":true});
    assert!(allowed(&q));
    let check = json!({"revision":4,"added":0,"checked":true});
    let saved = json!({"revision":5,"added":2,"checked":false});
    assert!(valid(&q,&check));
    assert!(!valid(&q,&saved));
    q["check"] = json!(false);
    assert!(valid(&q,&saved));
    assert!(!valid(&q,&check));
    assert!(valid(&q,&json!({"revision":4,"added":0,"checked":false})));
    assert!(!valid(&q,&json!({"revision":5,"added":3,"checked":false})));
    assert!(!valid(&q,&json!({"revision":4,"added":1,"checked":false})));
    for refs in [json!([]),json!(["file:/private"]),json!(["dispatch:worker"]),
        json!(["org/repo#1","automation:timer"]),json!(vec!["org/repo#1";21]),
        json!(["https://example.org/path?token=private"]),json!([".../repo#4"])] {
        q["refs"] = refs;
        assert!(!allowed(&q));
    }
}

#[test]
fn link_page_exposes_only_safe_refs_within_the_requested_limit() {
    let q = json!({"action":"links","item":"mine","offset":2,"limit":2});
    let mut page = json!({"revision":5,"more":true,"links":[
        {"kind":"pr","ref":"org/repo#12"},{"kind":"url","ref":"https://example.org/notes"}]});
    assert!(allowed(&q) && valid(&q,&page));
    assert!(!valid(&json!({"action":"links","item":"mine","limit":1}),&page));
    for row in [json!({"kind":"file","ref":"/private"}),json!({"kind":"pr","ref":"org/repo"}),
        json!({"kind":"url","ref":"https://user:pass@example.org"}),
        json!({"kind":"url","ref":"https://127.0.0.1/private"}),
        json!({"kind":"url","ref":"https://example.org/../private"}),
        json!({"kind":"url","ref":"https://example.org/value=secret"}),
        json!({"kind":"url","ref":format!("https://{}.org","a".repeat(64))}),
        json!({"kind":"url","ref":"https://example.org","state":"open"})] {
        page["links"][0] = row;
        assert!(!valid(&q,&page));
    }
}

#[test]
fn attached_comments_keep_the_question_and_request_and_never_open_paths() {
    let mut q = json!({"action":"comment","item":"mine","revision":1,
        "questionId":"q1","requestId":"reply","files":[{"name":"note 1.txt","bytesHex":"6162"}]});
    assert!(allowed(&q));
    assert!(valid(&q,&json!({"commentRevision":2})));
    assert!(!valid(&q,&json!({"commentRevision":1})));
    assert!(!valid(&q,&json!({"commentRevision":3})));
    assert!(!valid(&q,&json!({"commentRevision":2,"sent":true})));
    for bad in [json!([]),json!([{"name":"../note","bytesHex":"61"}]),
        json!([{"name":"COM1.txt","bytesHex":"61"}]),json!([{"name":"no..txt","bytesHex":"00"}]),
        json!([{"name":"note","path":"/private"}]),json!([{"name":"note","bytesHex":"0"}]),
        json!([{"name":"note","bytesHex":"AB"}]),json!([{"name":"note","bytesHex":""}]),
        json!(vec![json!({"name":"note","bytesHex":"61"});11])] {
        q["files"] = bad;
        assert!(!allowed(&q));
    }
    q["files"] = json!([{"name":"one","bytesHex":"00".repeat(262144)}]);
    assert!(allowed(&q));
    q["files"].as_array_mut().unwrap().push(json!({"name":"two","bytesHex":"00"}));
    assert!(!allowed(&q));
}

#[test]
fn attachment_list_is_metadata_only_and_content_matches_the_requested_id_and_size() {
    let id = "c".repeat(32);
    let q = json!({"action":"attachments","item":"mine","limit":1});
    let mut file = json!({"id":id,"commentRevision":3,"name":"report.txt","size":2});
    let mut page = json!({"revision":4,"more":false,"attachments":[file]});
    assert!(allowed(&q) && valid(&q,&page));
    page["attachments"][0]["bytesHex"] = json!("abcd");
    assert!(!valid(&q,&page));
    let q = json!({"action":"attachment","item":"mine","attachmentId":id,"revision":4});
    let mut path = q.clone();
    path["path"] = json!("/private");
    assert!(!allowed(&path));
    assert!(!allowed(&json!({"action":"attachment.upload","item":"mine","path":"/private"})));
    assert!(!allowed(&json!({"action":"attachment","item":"mine","attachmentId":id})));
    assert!(!allowed(&json!({"action":"attachment","item":"mine","revision":4,"attachmentId":"BAD"})));
    file["bytesHex"] = json!("abcd");
    assert!(allowed(&q) && valid(&q,&file));
    for (key,value) in [("id",json!("b".repeat(32))),("name",json!("folder/report")),
        ("size",json!(1)),("commentRevision",json!(5)),("bytesHex",json!("zzzz")),
        ("path",json!("/private"))] {
        let mut wrong = file.clone();
        wrong[key] = value;
        assert!(!valid(&q,&wrong));
    }
}

#[test]
fn versioned_mutations_require_the_owner_panel_contract() {
    let item = "mine";
    assert!(allowed(&json!({"action":"mark","item":item,"revision":2,"unread":true})));
    assert!(allowed(&json!({"action":"mark","item":item,"revision":2})));
    assert!(!allowed(&json!({"action":"mark","item":item,"revision":"2"})));
    assert!(!allowed(&json!({"action":"mark","item":item,"revision":2,"unread":"yes"})));

    assert!(allowed(&json!({"action":"snooze","item":item,"revision":2,"until":"clear"})));
    assert!(allowed(&json!({"action":"snooze","item":item,"revision":2,"until":1_800_000_000_000i64})));
    assert!(!allowed(&json!({"action":"snooze","item":item,"revision":2})));
    assert!(!allowed(&json!({"action":"snooze","item":item,"revision":2,"until":true})));

    assert!(allowed(&json!({"action":"status","item":item,"revision":2,
        "status":"waiting","note":"Check back"})));
    assert!(!allowed(&json!({"action":"status","item":item,"revision":2,"status":"waiting"})));
    assert!(!allowed(&json!({"action":"status","item":item,"revision":2,
        "status":"done","reason":"not allowed"})));
    assert!(allowed(&json!({"action":"status","item":item,"revision":2,
        "status":"canceled","reason":"No longer needed"})));

    assert!(allowed(&json!({"action":"list","chatId":"home","offset":0,"limit":20})));
    assert!(!allowed(&json!({"action":"inbox","chatId":1})));
    assert!(!allowed(&json!({"action":"opened","seenEventId":"e1","extra":true})));
}
