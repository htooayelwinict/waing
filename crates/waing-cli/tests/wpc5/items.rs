use super::*;
use rusqlite::Connection;

fn setup() -> (Install, App, Connection) {
    let install = Install::new();
    install.cli("bots.create", json!({"name":"Atlas"}));
    let mut app = install.app();
    app.atlas();
    app.step("\x1b", "waing>");
    let db = Connection::open(install.home.join(".waing/agent/bots/bots.sqlite3")).unwrap();
    db.busy_timeout(WAIT).unwrap();
    (install, app, db)
}

fn choose(app: &mut App, index: usize, want: &str) {
    app.step(&format!("{}\r", "\x1b[B".repeat(index)), want)
}

fn items(app: &mut App) {
    app.atlas();
    choose(app, 2, "Items · Atlas");
    assert!(app.text().contains("New item"), "{}", app.text());
}

#[test]
fn new_item_keeps_the_owner_chat_and_survives_reopening_without_a_turn() {
    let (install, mut app, db) = setup();
    items(&mut app);
    choose(&mut app, 0, "Item title");
    app.step("Check the release\r", "Created item");
    app.exit();
    install.stop_host();
    let mut app = install.app();
    items(&mut app);
    app.wait("Check the release");
    assert_eq!(db.query_row("SELECT count(*) FROM work_items i JOIN bot_chats c ON i.room=c.id WHERE c.home=1 AND viewer='owner' AND i.title='Check the release' AND i.status=0",[],|r| r.get::<_,i64>(0)).unwrap(),1);
    app.step("\x1b", "waing>");
    app.exit();
    install.no_request();
}

#[test]
fn closed_items_page_in_activity_order_and_back_does_no_work() {
    let (install, mut app, mut db) = setup();
    let tx = db.transaction().unwrap();
    tx.execute(
        "INSERT INTO rooms(id,bot) SELECT id,bot FROM bot_chats WHERE home=1",
        [],
    )
    .unwrap();
    for i in 0..11 {
        let title = format!("closed-{i:02}");
        tx.execute("INSERT INTO work_items(id,room,title,status,rev) SELECT ?1,id,?1,4,1 FROM bot_chats WHERE home=1",[&title]).unwrap();
        tx.execute("INSERT INTO item_events VALUES(?,1,'complete',0)", [&title])
            .unwrap();
    }
    tx.commit().unwrap();
    items(&mut app);
    choose(&mut app, 1, "Closed items");
    app.wait("closed-10");
    app.wait("Older items");
    assert!(!app.text().contains("closed-00"));
    choose(&mut app, 0, "closed-00");
    assert!(!app.text().contains("Older items"));
    choose(&mut app, 0, "closed-10");
    app.step("\x1b", "waing>");
    app.exit();
    install.no_request();
}

fn item_page(ask: bool) -> (Install, App, Connection) {
    let (install, mut app, mut db) = setup();
    let tx = db.transaction().unwrap();
    tx.execute(
        "INSERT INTO rooms(id,bot) SELECT id,bot FROM bot_chats WHERE home=1",
        [],
    )
    .unwrap();
    tx.execute("INSERT INTO work_items(id,room,title,status,rev,body) SELECT 'release',id,'Release review',?1,1,?2 FROM bot_chats WHERE home=1",rusqlite::params![if ask {3}else{0}, if ask {"Which channel?"}else{"Ready for review"}]).unwrap();
    if ask {
        tx.execute_batch("CREATE TABLE IF NOT EXISTS item_state(item TEXT PRIMARY KEY,question INTEGER,note TEXT,forced TEXT);
           INSERT INTO item_state(item,question) VALUES('release',1);
           INSERT INTO prompts(id,room,session,generation,policy,args,expires)
           SELECT 'permission',id,id,1,1,'different action',9000000000000 FROM bot_chats WHERE home=1").unwrap();
    }
    tx.commit().unwrap();
    items(&mut app);
    app.wait("Release review");
    choose(
        &mut app,
        3,
        if ask {
            "Which channel?"
        } else {
            "Ready for review"
        },
    );
    (install, app, db)
}

fn number(db: &Connection, sql: &str) -> i64 {
    db.query_row(sql, [], |r| r.get(0)).unwrap()
}

#[test]
fn an_owner_answer_settles_only_the_displayed_ask_and_never_approves_a_permission() {
    let (install, mut app, db) = item_page(true);
    choose(&mut app, 0, "Answer question");
    app.step("Use stable\r", "Answer saved");
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM item_events WHERE body='Use stable' AND wake=1"
        ),
        1
    );
    assert_eq!(
        number(&db, "SELECT status FROM work_items WHERE id='release'"),
        1
    );
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM prompts WHERE actor IS NULL AND used=0"
        ),
        1
    );
    app.exit();
    install.no_request();
}

#[test]
fn a_replaced_ask_cannot_receive_an_answer_from_the_old_page() {
    let (install, mut app, db) = item_page(true);
    choose(&mut app, 0, "Answer question");
    db.execute_batch(
        "UPDATE item_state SET question=2; UPDATE work_items SET rev=2, body='Updated question'",
    )
    .unwrap();
    app.step("Use stable\r", "Reopen");
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM item_events WHERE body='Use stable'"
        ),
        0
    );
    app.exit();
    install.no_request();
}

#[test]
fn a_comment_is_one_recorded_owner_event() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 0, "Add comment");
    app.step("I reviewed it\r", "Comment saved");
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM item_events WHERE body='I reviewed it'"
        ),
        1
    );
    app.exit();
    install.no_request();
}

#[test]
fn snooze_hides_the_item_until_the_owner_brings_it_back() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 1, "One hour");
    choose(&mut app, 0, "Item snoozed");
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM work_items WHERE snooze > unixepoch()*1000"
        ),
        1
    );
    items(&mut app);
    assert!(!app.text().contains("Release review"));
    choose(&mut app, 2, "Release review");
    choose(&mut app, 0, "Bring back");
    choose(&mut app, 0, "Snooze cleared");
    assert_eq!(
        number(&db, "SELECT count(*) FROM work_items WHERE snooze IS NULL"),
        1
    );
    app.exit();
    install.no_request();
}

#[test]
fn reassign_to_owner_saves_without_waking_a_bot() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 2, "Give to me");
    choose(&mut app, 0, "Item reassigned");
    assert_eq!(
        number(&db, "SELECT human FROM work_items WHERE id='release'"),
        1
    );
    assert_eq!(
        number(&db, "SELECT count(*) FROM item_events WHERE wake=1"),
        0
    );
    app.exit();
    install.no_request();
}

#[test]
fn mark_read_uses_the_displayed_revision() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 5, "Marked read");
    assert_eq!(
        number(
            &db,
            "SELECT rev FROM seen WHERE actor='' AND item='release'"
        ),
        1
    );
    app.exit();
    install.no_request();
}

#[test]
fn done_records_a_note_that_survives_the_closed_view() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 3, "Completion note");
    app.step("Verified output\r", "Item done");
    assert_eq!(
        number(&db, "SELECT status FROM work_items WHERE id='release'"),
        4
    );
    items(&mut app);
    choose(&mut app, 1, "Verified output");
    app.step("\x1b", "waing>");
    app.exit();
    install.no_request();
}

#[test]
fn cancel_records_why_the_owner_canceled() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 4, "Cancellation reason");
    app.step("Duplicate\r", "Item canceled");
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM work_items WHERE status=5 AND body='Duplicate'"
        ),
        1
    );
    app.exit();
    install.no_request();
}

#[test]
fn changed_links_refuse_a_stale_close() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 3, "Completion note");
    db.execute(
        "INSERT INTO item_links(item,kind,ref) VALUES('release','dispatch','new')",
        [],
    )
    .unwrap();
    app.step("Old review\r", "Reopen");
    assert_eq!(
        number(&db, "SELECT status FROM work_items WHERE id='release'"),
        0
    );
    app.exit();
    install.no_request();
}

#[test]
fn an_omitted_question_cannot_be_answered_or_bypassed_by_comment() {
    let (install, mut app, db) = item_page(true);
    app.step("\x1b", "waing>");
    db.execute("UPDATE work_items SET body='access_token=fixture'", [])
        .unwrap();
    items(&mut app);
    choose(&mut app, 3, "[redacted]");
    assert!(!app.text().contains("Answer question") && !app.text().contains("Add comment"));
    assert!(!app.text().contains("access_token"));
    app.step("\x1b", "waing>");
    app.exit();
    install.no_request();
}

#[test]
fn same_chat_is_unchanged_and_moving_to_a_side_chat_wakes_only_it() {
    let (install, mut app, db) = item_page(false);
    choose(&mut app, 2, "Give to me");
    choose(&mut app, 1, "Already assigned");
    assert_eq!(number(&db, "SELECT count(*) FROM item_events"), 0);
    app.atlas();
    choose(&mut app, 1, "Created side chat");
    app.atlas();
    choose(&mut app, 3, "Items · Atlas");
    choose(&mut app, 3, "Ready for review");
    choose(&mut app, 2, "Side chat 1");
    choose(&mut app, 2, "Item reassigned");
    assert_eq!(
        number(
            &db,
            "SELECT count(*) FROM work_items i JOIN bot_chats c ON i.room=c.id JOIN item_events e ON e.item=i.id WHERE c.home=0 AND c.viewer='owner' AND e.wake=1"
        ),
        1
    );
    app.exit();
    install.no_request();
}
