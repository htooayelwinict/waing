use super::*;
use crate::items::{Live, PrState};

#[test]
fn checked_links_are_atomic_canonical_and_follow_the_real_close_guard() {
    let (_dir,h,bot,_) = setup();
    let item = "a".repeat(32);
    let run = |q| call(&h,&bot,q);
    let mut link = json!({"action":"link","item":item,"revision":0,"requestId":"links",
        "refs":["pr:org/project#12","https://github.com/org/project/pull/12/files",
            "https://example.org/notes"],"check":true});
    assert_eq!(run(link.clone()).unwrap(),json!({"checked":true,"revision":0,"added":0}));
    assert_eq!(h.item(&item).unwrap().0,0);
    link["check"] = json!(false);
    let made = run(link.clone()).unwrap();
    assert_eq!(made,json!({"checked":false,"revision":1,"added":2}));
    assert_eq!(run(link.clone()).unwrap(),made);
    link["refs"] = json!(["org/project#12"]);
    assert_eq!(run(link.clone()).unwrap_err().code,"operation_conflict");
    link.as_object_mut().unwrap().remove("requestId");
    assert_eq!(run(link.clone()).unwrap_err().code,"item_changed");
    link["revision"] = json!(1);
    assert_eq!(run(link).unwrap(),json!({"checked":false,"revision":1,"added":0}));
    h.link_item(&item,Writer::Owner,&[(LinkKind::File,"/private/report"),
        (LinkKind::Url,"https://example.org/?access_token=secret")]).unwrap();
    let page = |offset|run(json!({"action":"links","item":item,"limit":1,"offset":offset})).unwrap();
    assert_eq!(page(0),json!({"revision":2,"links":[{"kind":"pr","ref":"org/project#12"}],"more":true}));
    assert_eq!(page(1),json!({"revision":2,"links":[{"kind":"url","ref":"https://example.org/notes"}],"more":false}));
    h.close_guard(&item,&[Live::Pr("org/project#12",PrState::Open)]).unwrap();
    assert_eq!(run(json!({"action":"status","item":item,"revision":2,"status":"done","note":"OK"}))
        .unwrap_err().code,"item_has_open_work");
}

#[test]
fn a_bad_reference_or_file_never_partially_writes_or_probes_a_path() {
    let (_dir,h,bot,_) = setup();
    let item = "a".repeat(32);
    for bad in ["dispatch:worker","automation:job","file:/tmp/a","../secret","pr:../a#1",
        "org/repo#0","https://user:pass@example.org/a","https://example.org/?token=x",
        "https://example.org/%2E%2E/path","https://example.org/../file","https://example.org\\path",
        "http://example.org/file","https://localhost/file","https://127.0.0.1/test"] {
        assert!(call(&h,&bot,json!({"action":"link","item":item,"revision":0,
            "refs":["org/repo#1",bad]})).is_err(),"{bad}");
    }
    for bad in [
        json!({"name":"../data","bytesHex":"00"}),json!({"name":"CON.pdf","bytesHex":"00"}),
        json!({"name":"a","bytesHex":"00","path":"/tmp/data"}),
        json!({"name":"a","bytesHex":"ff0"}),json!({"name":"a","bytesHex":"FF"}),
        json!({"name":"a","bytesHex":"gg"}),json!({"name":"a","bytesHex":""}),
        json!({"name":"a","bytesHex":"ff".repeat(262144)}),
    ] {
        assert!(call(&h,&bot,json!({"action":"comment","item":item,"revision":0,
            "text":"note","files":[{"name":"one.txt","bytesHex":"00"},bad]})).is_err());
    }
    let files=vec![json!({"name":"x","bytesHex":"00"});11];
    assert!(call(&h,&bot,json!({"action":"comment","item":item,"revision":0,"files":files})).is_err());
    assert_eq!(h.item(&item).unwrap().0,0);
    assert_eq!(call(&h,&bot,json!({"action":"attachments","item":item})).unwrap()["attachments"],json!([]));
}

#[test]
fn files_are_only_returned_by_the_scoped_read_and_replay_keeps_comment_identity() {
    let (dir,h,bot,room) = setup();
    let item = "a".repeat(32);
    let mut comment=json!({"action":"comment","item":item,"revision":0,"requestId":"attach",
        "files":[{"name":"proof.txt","bytesHex":"686900"},{"name":"two.bin","bytesHex":"ff"}]});
    let receipt=call(&h,&bot,comment.clone()).unwrap();
    assert_eq!(receipt,json!({"commentRevision":1}));
    let list=json!({"action":"attachments","item":item,"limit":1});
    let page=call(&h,&bot,list.clone()).unwrap();
    let first=&page["attachments"][0];
    assert_eq!(first["size"],3);
    assert_eq!(first["commentRevision"],1);
    assert_eq!(first["name"],"proof.txt");
    assert_eq!(page["more"],true);
    assert!(first.get("bytesHex").is_none());
    let detail=call(&h,&bot,json!({"action":"show","item":item})).unwrap();
    assert!(!detail.to_string().contains("686900") && !detail.to_string().contains("proof.txt"));
    drop(h);
    let h=crate::open(dir.path()).unwrap();
    assert_eq!(call(&h,&bot,comment.clone()).unwrap(),receipt);
    assert_eq!(call(&h,&bot,list.clone()).unwrap(),page);
    comment["files"][0]["bytesHex"]=json!("686901");
    assert_eq!(call(&h,&bot,comment).unwrap_err().code,"operation_conflict");
    let read=json!({"action":"attachment","item":item,"revision":1,"attachmentId":first["id"]});
    assert_eq!(call(&h,&bot,read.clone()).unwrap()["bytesHex"],"686900");
    h.add_item(&room,"other","Other",0).unwrap();
    let mut wrong=read.clone();
    wrong["item"]=json!("other");
    wrong["revision"]=json!(0);
    assert_eq!(call(&h,&bot,wrong).unwrap_err().code,"item_missing");
    let other=h.roster_change("local",json!({"action":"bots.create","target":"local",
        "operation_id":"second","name":"Birch"})).unwrap()["bot"]["id"].as_str().unwrap().to_owned();
    assert_eq!(call(&h,&other,read.clone()).unwrap_err().code,"item_missing");
    h.change_item(&item,1,Status::Working,"").unwrap();
    assert_eq!(call(&h,&bot,read).unwrap_err().code,"item_changed");
    h.chats(&bot,Audience::Owner).visible(&room,false).unwrap();
    assert_eq!(call(&h,&bot,list).unwrap_err().code,"item_missing");
}

#[test]
fn attachment_only_answers_need_the_current_question_and_closed_items_accept_only_comments() {
    let (_dir,h,bot,_) = setup();
    let item = "a".repeat(32);
    h.change_item(&item,0,Status::NeedsYou,"Continue?").unwrap();
    let run=|q|call(&h,&bot,q);
    let mut reply=json!({"action":"comment","item":item,"revision":1,"text":"",
        "files":[{"name":"proof.txt","bytesHex":"61"}]});
    assert_eq!(run(reply.clone()).unwrap_err().code,"item_changed");
    reply["questionId"]=run(json!({"action":"show","item":item})).unwrap()["item"]["questionId"].clone();
    assert_eq!(run(reply.clone()).unwrap()["commentRevision"],2);
    run(json!({"action":"status","item":item,"revision":3,"status":"done","note":"Done"})).unwrap();
    reply["revision"]=json!(4);
    assert!(run(reply.clone()).is_err());
    reply.as_object_mut().unwrap().remove("questionId");
    assert_eq!(run(reply).unwrap()["commentRevision"],5);
    assert_eq!(h.item(&item).unwrap().1,Status::Done);
    assert_eq!(run(json!({"action":"link","item":item,"revision":5,"refs":["org/project#12"]}))
        .unwrap_err().code,"item_closed");
}
