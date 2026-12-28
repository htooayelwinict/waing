use super::*;

const ID: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

#[test]
fn only_the_bound_recipient_actions_reach_a_callback() {
    let tools = TurnTools::new(format!("mail-{ID}"));
    let call = json!({"id":"a","name":"bot_mail_reply","arguments":{"body":"Yes"}});
    assert_eq!(tools.request(&call).unwrap(),json!({"action":"reply","id":ID,"body":"Yes"}));
    for field in ["sender","id","to","action","session"] {
        let mut changed = call.clone();
        changed["arguments"][field] = json!("other");
        assert!(tools.authorize(&changed).is_err());
    }
    assert!(tools.authorize(&json!({"id":"a","name":"shell","arguments":{}})).is_err());
    assert!(matches!(tools.execute(&call,&AtomicBool::new(true)),ToolResult::Error(_)));
    assert_eq!(tools.poll(),json!({"callback":null}));
}

#[test]
fn stale_answer_or_a_wrong_call_never_releases_another_worker() {
    let tools = TurnTools::new(format!("mail-{ID}"));
    let call = json!({"id":"read","name":"bot_mail_inbox","arguments":{}});
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| tools.execute(&call,&AtomicBool::new(false)));
        let deadline = Instant::now() + Duration::from_secs(3);
        while tools.poll()["callback"].is_null() {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        let pending = tools.poll();
        let mut answer = json!({"method":"mail_answer","operation_id":format!("mail-{ID}"),
            "call_id":"read","sequence":pending["callback"]["sequence"],"result":{"data":{"messages":[]}}});
        for (field,value) in [("call_id",json!("other")),("sequence",json!(0)),
            ("operation_id",json!("other")),("result",json!({"data":{},"error":"failed"}))] {
            let mut changed = answer.clone();
            changed[field] = value;
            assert!(!tools.answer(&changed));
            assert_eq!(tools.poll(),pending);
        }
        assert!(tools.answer(&answer));
        assert!(matches!(worker.join().unwrap(),ToolResult::Success { .. }));
        answer["result"] = json!({"data":{"messages":["late"]}});
        assert!(!tools.answer(&answer));
    });
}

#[test]
fn board_callbacks_cannot_borrow_mail_or_change_assignments() {
    let board = TurnTools::board("b".repeat(32), ID.into());
    let mail = TurnTools::new(format!("mail-{ID}"));
    let call = json!({"id":"model-1","name":"bot_item_comment",
        "arguments":{"itemId":ID,"expectedVersion":0,"text":"Found the answer"}});
    assert_eq!(board.request(&call).unwrap()["action"], "item.comment");
    assert!(mail.authorize(&call).is_err());
    assert!(board.authorize(&json!({"id":"x","name":"bot_mail_inbox","arguments":{}})).is_err());
    for key in ["actor","bot","op","action","session","call_id","sender"] {
        let mut invalid = call.clone();
        invalid["arguments"][key] = json!("other");
        assert!(board.authorize(&invalid).is_err());
    }
    let mut foreign = call;
    foreign["arguments"]["itemId"] = json!("c".repeat(32));
    assert!(board.authorize(&foreign).is_err());
    assert!(board.authorize(&json!({"id":"read","name":"bot_item_show",
        "arguments":{"itemId":"c".repeat(32)}})).is_ok());
    assert_eq!(board.methods(), ("board_poll","board_answer"));
    assert_eq!(mail.methods(), ("mail_poll","mail_answer"));
}
