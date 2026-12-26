#![cfg(unix)]
#[path = "coordination_reference/runtime_fixture.rs"]
mod runtime_fixture;
use runtime_fixture::*;
use waing_host::coordination::store::Error::{Conflict, Denied, Value};
#[test]
fn deliveries_and_decisions_match_python() {
    let f = Fixture::new();
    let (s, p, w) = (&f.store, &f.parent, &f.worker);
    let q = s.ask(w, "ask", "ready?").unwrap();
    assert_eq!(s.ask(w, "ask", "ready?").unwrap(), q);
    assert_eq!(
        s.ask(w, "ask", "changed"),
        Err(Conflict("request_payload_changed".into()))
    );
    assert_eq!(
        s.ask(w, "new", "ready?"),
        Err(Conflict("attempt_not_ready_for_question".into()))
    );
    assert_eq!(f.sql("SELECT state FROM tasks"), "waiting_reply");
    assert_eq!(item(&s.pending_questions(p).unwrap()[0], "id"), q);
    s.defer(p, &q, "later").unwrap();
    let r = s.reply(p, &q, "yes", "reply").unwrap();
    assert_eq!(f.sql("SELECT body FROM decisions WHERE kind='reply'"), r);
    assert_eq!(
        f.sql("SELECT actor FROM decisions WHERE kind='reply'"),
        p.run_id
    );
    assert_eq!(s.reply(p, &q, "yes", "reply").unwrap(), r);
    assert_eq!(
        s.reply(p, &q, "no", "new"),
        Err(Conflict("question_answered".into()))
    );
    assert!(s.pending_questions(w).unwrap().is_empty());
    assert_eq!(f.sql("SELECT state FROM tasks"), "active");
    s.ack(p, &[&q], &[]).unwrap();
    let g = s.send(p, ATT, "é", "send").unwrap();
    assert_eq!(s.send(p, ATT, "é", "send").unwrap(), g);
    assert_eq!(f.sql("SELECT CAST(watermark AS TEXT) FROM attempts"), "6");
    let d = s.process(w, &g, "read").unwrap();
    s.ack(w, &[&g], &[&d]).unwrap();
    let rows=f.rows("SELECT json_group_array(json_array(kind,body,created_sequence,attempt_id,has_reply,sender_parent,recipient_parent,acked,decision,current_decision)) FROM
 (SELECT m.kind,m.body,m.created_sequence,m.attempt_id,m.reply_to IS NOT NULL has_reply,m.sender=m.run_id sender_parent,m.recipient=m.run_id recipient_parent,d.acknowledged_at IS NOT NULL acked,dec.kind decision,d.processed_decision_id=dec.id current_decision
 FROM messages m JOIN deliveries d ON d.message_id=m.id LEFT JOIN decisions dec ON dec.message_id=m.id ORDER BY m.created_sequence,dec.rowid)");
    assert_eq!(
        rows,
        serde_json::from_str::<serde_json::Value>(include_str!(
            "coordination_reference/messages_reference.json"
        ))
        .unwrap()
    );
}
#[test]
fn inbox_cursor_is_scoped_and_ack_is_atomic() {
    let f = Fixture::new();
    let (s, p, w) = (&f.store, &f.parent, &f.worker);
    let a = s.send(p, ATT, "one", "1").unwrap();
    let b = s.send(p, ATT, "two", "2").unwrap();
    let page = s.read_messages(w, 1, None, None).unwrap();
    assert_eq!(item(&page.items[0], "id"), a);
    let cursor = page.next_cursor.as_deref();
    assert!(cursor.is_some());
    assert_eq!(
        s.read_messages(p, 1, cursor, None).err(),
        Some(Value("invalid_page_cursor".into()))
    );
    assert_eq!(
        s.read_messages(w, 1, cursor, Some("guidance")).err(),
        Some(Value("invalid_page_cursor".into()))
    );
    assert_eq!(
        item(&s.read_messages(w, 1, cursor, None).unwrap().items[0], "id"),
        b
    );
    assert!(
        s.read_messages(w, 1, None, Some("reply"))
            .unwrap()
            .items
            .is_empty()
    );
    assert_eq!(
        s.process(p, &a, "read"),
        Err(Denied("wrong_recipient".into()))
    );
    assert_eq!(s.ack(p, &[&a], &[]), Err(Denied("wrong_recipient".into())));
    let d = s.process(w, &a, "read").unwrap();
    assert_eq!(
        s.ack(w, &[&a], &["wrong"]),
        Err(Conflict("decision_mismatch".into()))
    );
    assert_eq!(
        s.ack(w, &[&a, &b], &[]),
        Err(Conflict("decision_required".into()))
    );
    assert_eq!(s.read_messages(w, 128, None, None).unwrap().items.len(), 2);
    s.ack(w, &[&a, &a], &[&d]).unwrap();
    s.ack(w, &[&a], &["wrong"]).unwrap();
    assert_eq!(s.read_messages(w, 128, None, None).unwrap().items.len(), 1);
}
#[test]
fn routing_replay_and_validation_order() {
    let f = Fixture::new();
    let (s, p, w) = (&f.store, &f.parent, &f.worker);
    let mut bad = w.clone();
    bad.attempt_id = None;
    assert_eq!(
        s.read_messages(&bad, 0, None, None).err(),
        Some(Value("invalid_page_limit".into()))
    );
    assert_eq!(
        s.read_messages(&bad, 1, None, None).err(),
        Some(Denied("worker_attempt_required".into()))
    );
    assert_eq!(
        s.ack(&bad, &[], &[""; 129]),
        Err(Value("invalid_ack_batch".into()))
    );
    assert_eq!(
        s.send(&bad, ATT, " ", "bad"),
        Err(Value("invalid_text".into()))
    );
    assert_eq!(s.ask(p, "id", "ok"), Err(Denied("worker_required".into())));
    assert_eq!(
        s.send(w, ATT, "ok", "id"),
        Err(Denied("invalid_recipient".into()))
    );
    s.send(w, &p.run_id, "ok", "id").unwrap();
    let q = s.ask(w, "q", "ok?").unwrap();
    f.db.execute("UPDATE attempts SET state='outcome_unknown'", [])
        .unwrap();
    assert_eq!(
        s.reply(p, &q, "yes", "a"),
        Err(Conflict("question_attempt_changed".into()))
    );
    assert_eq!(
        s.send(p, ATT, "ok", "b"),
        Err(Conflict("attempt_settled_use_review".into()))
    );
    f.db.execute("UPDATE attempts SET state='failed'", [])
        .unwrap();
    let review = s.send(p, ATT, "ok", "b").unwrap();
    assert_eq!(
        item(
            &s.read_messages(p, 32, None, Some("review")).unwrap().items[0],
            "id"
        ),
        review
    );
    assert_eq!(
        s.pending_questions(w).err(),
        Some(Denied("caller_not_authorized".into()))
    );
}
