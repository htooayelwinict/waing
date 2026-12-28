//! Ordered deliveries. Reading a message never acknowledges it (messages.py).
use super::{
    paging::{Page, cursor_value, next_cursor},
    pyjson::Json,
    store::{
        Caller, Result, Store, authorize, authorize_any, column, conflict, denied,
        existing_request, int, new_id, owned, query, require_text, save_request, sequence, text,
        value,
    },
};
use rusqlite::{Connection, params};
use std::time::{SystemTime, UNIX_EPOCH};

fn recipient(caller: &Caller) -> Result<&str> {
    if caller.role == "worker" {
        caller
            .attempt_id
            .as_deref()
            .ok_or_else(|| denied("worker_attempt_required"))
    } else {
        Ok(&caller.run_id)
    }
}

pub(super) fn enqueue(
    db: &Connection,
    caller: &Caller,
    target: &str,
    kind: &str,
    body: &str,
    reply_to: Option<&str>,
    attempt: Option<&str>,
) -> Result<String> {
    let pending: i64 = db.query_row(
        "SELECT count(*) FROM deliveries WHERE recipient_id=? AND message_id IS NOT NULL
         AND acknowledged_at IS NULL AND kind!='returned_guidance'",
        [target],
        |r| r.get(0),
    )?;
    if pending >= 256 {
        return Err(conflict("mailbox_full"));
    }
    insert_delivery(db, caller, target, kind, body, reply_to, attempt, kind)
}

/// Move a previously admitted delivery into the owner's review queue. This
/// path is bounded by the worker's original mailbox. A source delivery leaves
/// the pending set in the same transaction that creates its single successor.
pub(super) fn return_guidance(db: &Connection, run: &str, attempt: &str) -> Result<()> {
    let rows=query(db,"SELECT m.id,m.body FROM deliveries d JOIN messages m ON d.message_id=m.id
        WHERE d.run_id=? AND d.recipient_id=? AND d.acknowledged_at IS NULL ORDER BY d.created_sequence",&[&run,&attempt])?;
    let sender = Caller {
        run_id: run.into(),
        session_id: String::new(),
        epoch: 0,
        role: "worker",
        attempt_id: Some(attempt.into()),
        capability: String::new(),
    };
    for msg in rows {
        let id = text(&msg, "id");
        insert_delivery(
            db,
            &sender,
            run,
            "review",
            text(&msg, "body"),
            Some(id),
            Some(attempt),
            "returned_guidance",
        )?;
        decision(
            db,
            &sender,
            id,
            "returned_for_review",
            "Worker stopped before handling this delivery",
        )?;
        db.execute("UPDATE deliveries SET acknowledged_at=unixepoch() WHERE recipient_id=? AND message_id=?",
            params![attempt,id])?;
    }
    Ok(())
}

fn insert_delivery(
    db: &Connection,
    caller: &Caller,
    target: &str,
    kind: &str,
    body: &str,
    reply_to: Option<&str>,
    attempt: Option<&str>,
    delivery_kind: &str,
) -> Result<String> {
    let id = new_id("message")?;
    let order = sequence(db)?;
    db.execute(
        "INSERT INTO messages VALUES (?,?,?,?,?,?,?,?,?)",
        params![
            id,
            caller.run_id,
            attempt.or(caller.attempt_id.as_deref()),
            recipient(caller)?,
            target,
            kind,
            body,
            reply_to,
            order
        ],
    )?;
    db.execute("INSERT INTO deliveries(id,run_id,message_id,recipient_id,kind,created_sequence) VALUES (?,?,?,?,?,?)",
        params![new_id("delivery")?,caller.run_id,id,target,delivery_kind,order])?;
    if target.starts_with("attempt_") {
        db.execute(
            "UPDATE attempts SET watermark=? WHERE id=?",
            params![order, target],
        )?;
    }
    Ok(id)
}

pub(super) fn decision(
    db: &Connection,
    caller: &Caller,
    message: &str,
    kind: &str,
    body: &str,
) -> Result<String> {
    let actor = recipient(caller)?;
    db.execute("UPDATE decisions SET kind='resolved' WHERE message_id=? AND actor=? AND kind='pending_decision'",[message,actor])?;
    let id = new_id("decision")?;
    db.execute(
        "INSERT INTO decisions VALUES (?,?,?,?,?,?)",
        params![id, caller.run_id, message, actor, kind, body],
    )?;
    db.execute(
        "UPDATE deliveries SET processed_decision_id=? WHERE message_id=? AND recipient_id=?",
        params![id, message, actor],
    )?;
    Ok(id)
}

// Replay is checked after authority, but before the state that the first
// execution changed. The receipt and all deliveries commit together.
fn deliver(
    db: &Connection,
    caller: &Caller,
    request: &str,
    op: &str,
    payload: Json,
    work: impl FnOnce() -> Result<String>,
) -> Result<String> {
    if let Some(prior) = existing_request(db, &caller.run_id, request, op, &payload)? {
        return prior
            .as_str()
            .map(str::to_owned)
            .ok_or_else(|| value("record_unavailable"));
    }
    let id = work()?;
    save_request(db, &caller.run_id, request, op, &payload, &Json::text(&id))?;
    Ok(id)
}

impl Store {
    pub fn ask(&self, caller: &Caller, request: &str, body: &str) -> Result<String> {
        require_text(body, 65536)?;
        require_text(request, 4096)?;
        self.transaction(|db| {
            authorize_any(db, caller)?;
            let Some(attempt_id) = caller
                .attempt_id
                .as_deref()
                .filter(|_| caller.role == "worker")
            else {
                return Err(denied("worker_required"));
            };
            let payload = Json::map([
                ("attempt", Json::text(attempt_id)),
                ("text", Json::text(body)),
            ]);
            deliver(db, caller, request, "ask", payload, || {
                let attempt = owned(db, "attempt", attempt_id, &caller.run_id)?;
                if text(&attempt, "state") != "active" {
                    return Err(conflict("attempt_not_ready_for_question"));
                }
                let id = enqueue(db, caller, &caller.run_id, "question", body, None, None)?;
                db.execute(
                    "INSERT INTO questions(id,attempt_id) VALUES (?,?)",
                    params![id, attempt_id],
                )?;
                db.execute(
                    "UPDATE attempts SET state='waiting_reply' WHERE id=?",
                    [attempt_id],
                )?;
                db.execute(
                    "UPDATE tasks SET state='waiting_reply' WHERE id=?",
                    [text(&attempt, "task_id")],
                )?;
                Ok(id)
            })
        })
    }

    pub fn reply(
        &self,
        caller: &Caller,
        question: &str,
        body: &str,
        request: &str,
    ) -> Result<String> {
        require_text(body, 65536)?;
        require_text(request, 4096)?;
        let payload = Json::map([
            ("question", Json::text(question)),
            ("text", Json::text(body)),
        ]);
        self.transaction(|db| {
            authorize(db, caller)?;
            deliver(db, caller, request, "reply", payload, || {
                owned(db, "message", question, &caller.run_id)?;
                let q = query(db, "SELECT * FROM questions WHERE id=?", &[&question])?
                    .pop()
                    .filter(|q| text(q, "state") == "pending")
                    .ok_or_else(|| conflict("question_answered"))?;
                let attempt = owned(db, "attempt", text(&q, "attempt_id"), &caller.run_id)?;
                if text(&attempt, "state") != "waiting_reply" {
                    return Err(conflict("question_attempt_changed"));
                }
                let target = text(&attempt, "id");
                let id = enqueue(
                    db,
                    caller,
                    target,
                    "reply",
                    body,
                    Some(question),
                    Some(target),
                )?;
                db.execute(
                    "UPDATE questions SET state='answered',reply_id=? WHERE id=?",
                    params![id, question],
                )?;
                db.execute("UPDATE attempts SET state='active' WHERE id=?", [target])?;
                db.execute(
                    "UPDATE tasks SET state='active' WHERE id=?",
                    [text(&attempt, "task_id")],
                )?;
                decision(db, caller, question, "reply", &id)?;
                Ok(id)
            })
        })
    }

    pub fn send(&self, caller: &Caller, target: &str, body: &str, request: &str) -> Result<String> {
        require_text(body, 65536)?;
        require_text(request, 4096)?;
        let payload = Json::map([
            ("recipient", Json::text(target)),
            ("text", Json::text(body)),
        ]);
        self.transaction(|db| {
            authorize_any(db, caller)?;
            if caller.role == "worker" && target != caller.run_id {
                return Err(denied("invalid_recipient"));
            }
            deliver(db, caller, request, "send", payload, || {
                let coordinator = caller.role == "coordinator";
                if coordinator {
                    let attempt = owned(db, "attempt", target, &caller.run_id)?;
                    match text(&attempt, "state") {
                        "succeeded" | "failed" => {
                            return enqueue(
                                db,
                                caller,
                                &caller.run_id,
                                "review",
                                body,
                                None,
                                Some(target),
                            );
                        }
                        "active" | "starting" | "waiting_reply" | "waiting_approval"
                        | "reported" => {}
                        _ => return Err(conflict("attempt_settled_use_review")),
                    }
                }
                enqueue(
                    db,
                    caller,
                    target,
                    "guidance",
                    body,
                    None,
                    coordinator.then_some(target),
                )
            })
        })
    }

    pub fn read_messages(
        &self,
        caller: &Caller,
        limit: i64,
        cursor: Option<&str>,
        kind: Option<&str>,
    ) -> Result<Page> {
        if !(1..=128).contains(&limit) {
            return Err(value("invalid_page_limit"));
        }
        let actor = recipient(caller)?;
        let mut scope = vec![
            Json::text("inbox"),
            Json::text(&caller.run_id),
            Json::text(actor),
        ];
        if let Some(k) = kind {
            scope.push(Json::text(k))
        }
        let scope = Json::List(scope);
        let (order, _) = cursor_value(cursor, &scope)?;
        let db = self.connection()?;
        authorize_any(&db, caller)?;
        let mut rows=query(&db,"SELECT m.* FROM deliveries d JOIN messages m ON m.id=d.message_id
          WHERE d.recipient_id=? AND d.acknowledged_at IS NULL AND d.created_sequence>? AND (? IS NULL OR m.kind=?)
          ORDER BY d.created_sequence LIMIT ?",&[&actor,&order,&kind,&kind,&(limit+1)])?;
        let next_cursor = (rows.len() > limit as usize).then(|| {
            let last = &rows[limit as usize - 1];
            next_cursor(&scope, int(last, "created_sequence"), text(last, "id"))
        });
        rows.truncate(limit as usize);
        Ok(Page {
            items: rows.into_iter().map(Json::Map).collect(),
            next_cursor,
        })
    }

    pub fn process(&self, caller: &Caller, message: &str, reason: &str) -> Result<String> {
        self.decide(caller, message, reason, "handled")
    }
    pub fn defer(&self, caller: &Caller, message: &str, reason: &str) -> Result<String> {
        self.decide(caller, message, reason, "pending_decision")
    }
    fn decide(&self, caller: &Caller, message: &str, reason: &str, kind: &str) -> Result<String> {
        require_text(reason, 65536)?;
        self.transaction(|db| {
            authorize_any(db, caller)?;
            let row = owned(db, "message", message, &caller.run_id)?;
            if text(&row, "recipient") != recipient(caller)? {
                return Err(denied("wrong_recipient"));
            }
            decision(db, caller, message, kind, reason)
        })
    }

    pub fn ack(&self, caller: &Caller, messages: &[&str], decisions: &[&str]) -> Result<()> {
        if messages.len() > 128 || decisions.len() > 128 {
            return Err(value("invalid_ack_batch"));
        }
        self.transaction(|db| {
            authorize_any(db, caller)?;
            for message in messages {
                let row = query(
                    db,
                    "SELECT * FROM deliveries WHERE message_id=? AND recipient_id=?",
                    &[message, &recipient(caller)?],
                )?
                .pop()
                .ok_or_else(|| denied("wrong_recipient"))?;
                if column(&row, "acknowledged_at") != &Json::Null {
                    continue;
                }
                let id = column(&row, "processed_decision_id")
                    .as_str()
                    .ok_or_else(|| conflict("decision_required"))?;
                if !decisions.is_empty() && !decisions.contains(&id) {
                    return Err(conflict("decision_mismatch"));
                }
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs_f64();
                db.execute(
                    "UPDATE deliveries SET acknowledged_at=? WHERE id=?",
                    params![now, text(&row, "id")],
                )?;
            }
            Ok(())
        })
    }

    pub fn pending_questions(&self, caller: &Caller) -> Result<Vec<Json>> {
        let db = self.connection()?;
        authorize_any(&db, caller)?;
        let rows = query(
            &db,
            "SELECT m.* FROM questions q JOIN messages m ON m.id=q.id
          WHERE m.run_id=? AND q.state='pending' ORDER BY m.created_sequence",
            &[&caller.run_id],
        )?;
        Ok(rows.into_iter().map(Json::Map).collect())
    }
}
