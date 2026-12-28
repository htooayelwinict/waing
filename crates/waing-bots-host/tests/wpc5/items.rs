use super::*;

fn new_item(s: &Server, base: &Value) -> Value {
    let mut q = base.clone();
    q["panel"] = json!("home");
    let session = s.call(&q)["data"]["id"].clone();
    assert!(session.is_string());
    q["panel"] = json!("newItem");
    q["session"] = session;
    q["text"] = json!("Check the release");
    q["op"] = json!("1".repeat(32));
    q
}

fn stop(mut s: Server) -> tempfile::TempDir {
    s.1.kill().unwrap();
    s.1.wait().unwrap();
    std::mem::replace(&mut s.0, tempfile::tempdir().unwrap())
}

#[test]
fn creation_binds_the_live_home_and_one_operation_across_restart() {
    let (s, base) = Server::fixture();
    let mut q = new_item(&s, &base);
    let made = s.call(&q);
    assert_eq!(made["data"]["id"], q["op"], "{made}");
    let s = Server::start(stop(s));
    assert_eq!(s.call(&q), made);
    q["text"] = json!("Other title");
    assert_eq!(s.call(&q)["error"], "operation_conflict");
    let root = stop(s);
    let h = waing_bots_host::open(root.path()).unwrap();
    let room = q["session"].as_str().unwrap();
    assert_eq!(
        h.inbox(room, &Audience::Owner).unwrap(),
        [q["op"].as_str().unwrap()]
    );
    assert_eq!(
        h.item(q["op"].as_str().unwrap()).unwrap().1,
        waing_bots_host::items::Status::Planned
    );
}

#[test]
fn stale_cross_bot_and_disabled_creation_are_refused_without_an_item() {
    let (s, base) = Server::fixture();
    let mut q = new_item(&s, &base);
    let other=s.call(&json!({"major":1,"action":"bots.create","name":"Other","operation_id":"two","target":"local","expected_revision":1}));
    let mut wrong = q.clone();
    wrong["bot"] = other["view"]["bot"]["id"].clone();
    assert_eq!(s.call(&wrong)["error"], "chat_replaced");
    wrong = q.clone();
    wrong["actor"] = json!("bot");
    assert_eq!(s.call(&wrong)["error"], "invalid_request");
    let mut reset = base.clone();
    reset["panel"] = json!("reset");
    reset["session"] = q["session"].clone();
    let home = s.call(&reset)["data"]["id"].clone();
    assert!(home.is_string());
    assert_eq!(s.call(&q)["error"], "chat_replaced");
    q["session"] = home;
    for text in [
        "  ",
        "line\nbreak",
        "access_token=fixture",
        &"x".repeat(201),
    ] {
        q["text"] = json!(text);
        assert_eq!(s.call(&q)["error"], "invalid_request");
    }
    q["text"] = json!("valid");
    let off=s.call(&json!({"major":1,"action":"settings.update","enabled":false,"operation_id":"off","target":"local","expected_revision":2}));
    assert_eq!(off["view"]["enabled"], false);
    assert_eq!(s.call(&q)["error"], "bots_disabled");
    let root = stop(s);
    let h = waing_bots_host::open(root.path()).unwrap();
    assert!(h.item(q["op"].as_str().unwrap()).is_err());
}

#[test]
fn closed_cursor_tracks_activity_across_inserts_and_filters_other_bots() {
    use waing_bots_host::items::Status;
    let (s, mut base) = Server::fixture();
    let root = stop(s);
    let h = waing_bots_host::open(root.path()).unwrap();
    let bot = base["bot"].as_str().unwrap();
    h.create_room("ours", bot).unwrap();
    h.create_room("theirs", "other").unwrap();
    for i in 0..13 {
        let name = format!("task-{i:02}");
        h.add_item("ours", &name, &name, 1).unwrap();
        h.change_item(
            &name,
            0,
            if i % 2 == 0 {
                Status::Done
            } else {
                Status::Canceled
            },
            "resolved",
        )
        .unwrap();
    }
    h.add_item("theirs", "x", "private", 1).unwrap();
    h.change_item("x", 0, Status::Done, "private").unwrap();
    h.add_item("ours", "open", "not closed", 1).unwrap();
    drop(h);
    let s = Server::start(root);
    base["panel"] = json!("closedItems");
    base["before"] = json!("");
    let first = s.call(&base);
    assert_eq!(first["data"]["count"], 13, "{first}");
    let rows = first["data"]["items"].as_array().unwrap();
    assert_eq!(rows.len(), 10);
    assert_eq!(rows[0]["title"], "task-12");
    assert_eq!(rows[1]["status"], "canceled");
    assert!(!first.to_string().contains("private"));
    base["before"] = first["data"]["next"].clone();
    let root = stop(s);
    let h = waing_bots_host::open(root.path()).unwrap();
    h.change_item("open", 0, Status::Done, "resolved").unwrap();
    drop(h);
    let s = Server::start(root);
    let last = s.call(&base);
    assert_eq!(last["data"]["count"], 14);
    assert_eq!(last["data"]["items"].as_array().unwrap().len(), 3);
    assert_eq!(last["data"]["items"][0]["title"], "task-02");
    assert!(last["data"]["next"].is_null());
    base["before"] = json!("not-a-cursor");
    assert_eq!(s.call(&base)["error"], "invalid_request");
}

#[test]
fn item_snapshot_is_bound_to_the_bot_and_consumed_by_one_update() {
    let (s, base) = Server::fixture();
    let q = new_item(&s, &base);
    let made = s.call(&q);
    assert_eq!(made["data"]["id"], q["op"], "{made}");
    let mut page = base.clone();
    page["panel"] = json!("itemView");
    page["item"] = q["op"].clone();
    let details = s.call(&page);
    assert_eq!(details["data"]["title"], "Check the release");
    let other=s.call(&json!({"major":1,"action":"bots.create","name":"Other","operation_id":"two","target":"local","expected_revision":1}));
    let mut wrong = page.clone();
    wrong["bot"] = other["view"]["bot"]["id"].clone();
    assert_eq!(s.call(&wrong)["error"], "item_missing");
    let mut edit = page.clone();
    edit["panel"] = json!("itemEdit");
    edit["stamp"] = details["data"]["stamp"].clone();
    edit["change"] = json!("comment");
    edit["value"] = json!("owner comment");
    assert_eq!(s.call(&edit)["data"]["saved"], true);
    let s = Server::start(stop(s));
    assert_eq!(s.call(&edit)["error"], "item_changed");
    let root = stop(s);
    let h = waing_bots_host::open(root.path()).unwrap();
    assert_eq!(
        h.wakes(q["session"].as_str().unwrap(), &Audience::Owner)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn teammate_items_are_absent_from_owner_activity_detail_and_closed_pages() {
    let (s, mut q) = Server::fixture();
    let root = stop(s);
    let h = waing_bots_host::open(root.path()).unwrap();
    let bot = q["bot"].as_str().unwrap();
    let chat = h
        .chats(bot, Audience::Teammate("friend".into()))
        .home("claude")
        .unwrap();
    h.create_room(&chat.id, bot).unwrap();
    h.add_item(&chat.id, "hidden", "not-for-the-owner", 1)
        .unwrap();
    h.add_item(&chat.id, "private-closed", "not-for-the-owner", 1)
        .unwrap();
    h.change_item(
        "private-closed",
        0,
        waing_bots_host::items::Status::Done,
        "private",
    )
    .unwrap();
    drop(h);
    let s = Server::start(root);
    q["panel"] = json!("activity");
    let page = s.call(&q);
    assert_eq!(page["data"]["items"], json!([]), "{page}");
    assert_eq!(page["data"]["rooms"], json!([]));
    q["panel"] = json!("itemView");
    q["item"] = json!("hidden");
    assert_eq!(s.call(&q)["error"], "item_missing");
    q.as_object_mut().unwrap().remove("item");
    q["panel"] = json!("closedItems");
    q["before"] = json!("");
    assert_eq!(s.call(&q)["data"]["items"], json!([]));
}

#[test]
fn empty_older_snoozes_still_report_the_current_total() {
    let (s, mut base) = Server::fixture();
    let q = new_item(&s, &base);
    assert_eq!(s.call(&q)["data"]["id"], q["op"]);
    base["panel"] = json!("itemView");
    base["item"] = q["op"].clone();
    let mut edit = base.clone();
    edit["stamp"] = s.call(&base)["data"]["stamp"].clone();
    edit["panel"] = json!("itemEdit");
    edit["change"] = json!("snooze");
    edit["value"] = json!("hour");
    assert_eq!(s.call(&edit)["data"]["saved"], true);
    base.as_object_mut().unwrap().remove("item");
    base["panel"] = json!("snoozedItems");
    base["before"] = json!("-100");
    let page = s.call(&base);
    assert_eq!(page["data"]["items"], json!([]));
    assert_eq!(page["data"]["count"], 1);
}
