//! Durable user decisions bound to worker calls (approvals.py).
use super::{
    paging::{Page, cursor_value, next_cursor},
    pyjson::{self, Json},
    reports::decoded,
    store::{
        Caller, Result, Store, authorize, authorize_any, conflict, digest, encode,
        existing_request, get_row, int, new_id, query, require_text, save_request, sequence, text,
        value,
    },
};
use rusqlite::{Connection, params};
use std::collections::BTreeSet;

fn string<'a>(v: &'a Json, key: &str) -> &'a str {
    v.get(key).and_then(Json::as_str).unwrap_or_default()
}
fn effects(obj: &Json) -> Option<BTreeSet<&str>> {
    match obj.get("effects") {
        None => Some(BTreeSet::new()),
        Some(Json::List(v)) => v.iter().map(Json::as_str).collect(),
        _ => None,
    }
}

// Python freeze turns arrays in the bound call into tuples. Lists read
// back from JSON cannot equal those tuples, even nested inside a target.
// Mapping equality ignores insertion order. Compare integral floats by
// their exact decimal value so a rounded large integer cannot gain access.
fn scope_equal(a: &Json, b: &Json, frozen: bool) -> bool {
    match (a, b) {
        (Json::Map(x), Json::Map(y)) => {
            x.len() == y.len()
                && x.iter()
                    .all(|(k, v)| b.get(k).is_some_and(|other| scope_equal(v, other, frozen)))
        }
        (Json::List(x), Json::List(y)) => {
            !frozen
                && x.len() == y.len()
                && x.iter()
                    .zip(y)
                    .all(|(left, right)| scope_equal(left, right, false))
        }
        (Json::Int(i), Json::Float(f)) | (Json::Float(f), Json::Int(i)) => {
            if *f == 0.0 {
                i == "0"
            } else {
                f.fract() == 0.0 && *i == format!("{f:.0}")
            }
        }
        (Json::Bool(x), Json::Bool(y)) => x == y,
        (Json::Bool(v), n) | (n, Json::Bool(v)) => {
            scope_equal(&Json::int(i64::from(*v)), n, frozen)
        }
        _ => a == b,
    }
}

pub fn grant_covers(grant: &Json, call: &Json) -> bool {
    covers(grant, call, false)
}

fn covers(grant: &Json, call: &Json, frozen: bool) -> bool {
    let scope = string(grant, "scope");
    let same = |key: &str| match (grant.get(key), call.get(key)) {
        (Some(a), Some(b)) => scope_equal(a, b, frozen),
        _ => false,
    };
    if !["generation", "tool", "server", "operation", "target"]
        .into_iter()
        .all(same)
    {
        return false;
    }
    if scope == "task" {
        return same("task_id")
            && same("worker_id")
            && matches!((effects(call),effects(grant)),(Some(c),Some(g)) if c.is_subset(&g));
    }
    scope == "once"
        && same("attempt_id")
        && ["call_id", "argument_fingerprint"]
            .into_iter()
            .all(|key| !string(grant, key).is_empty() && same(key))
}

impl Store {
    pub fn pending_approvals(
        &self,
        caller: &Caller,
        limit: i64,
        cursor: Option<&str>,
    ) -> Result<Page> {
        if !(1..=128).contains(&limit) {
            return Err(value("invalid_page_limit"));
        }
        let scope = Json::List(vec![
            Json::text("approvals"),
            Json::text(&caller.run_id),
            Json::text(&caller.session_id),
        ]);
        let (order, _) = cursor_value(cursor, &scope)?;
        let db = self.connection()?;
        authorize(&db, caller)?;
        let mut rows = query(
            &db,
            "SELECT * FROM approvals WHERE run_id=? AND state='pending' AND \
                created_sequence>? ORDER BY created_sequence LIMIT ?",
            &[&caller.run_id, &order, &(limit + 1)],
        )?;
        let next_cursor = (rows.len() > limit as usize).then(|| {
            let last = &rows[limit as usize - 1];
            next_cursor(&scope, int(last, "created_sequence"), text(last, "id"))
        });
        rows.truncate(limit as usize);
        let mut items = Vec::new();
        for mut row in rows {
            let body = decoded(&row, "body")?;
            pyjson::set(&mut row, "body", body);
            items.push(Json::Map(row));
        }
        Ok(Page { items, next_cursor })
    }

    /// Called only by the user input path.
    pub fn decide_from_user(&self, id: &str, scope: &str, input: &str) -> Result<()> {
        require_text(input, 65536)?;
        if !matches!(scope, "once" | "task" | "deny") {
            return Err(value("invalid_approval_scope"));
        }
        let decision = encode(&Json::map([
            ("scope", Json::text(scope)),
            ("user_input_id", Json::text(input)),
        ]))?;
        self.transaction(|db| {
            let row = get_row(db, "approval", id)?;
            if text(&row, "decision") == decision {
                return Ok(());
            }
            if text(&row, "state") != "pending" {
                return Err(conflict("approval_already_decided"));
            }
            db.execute(
                "UPDATE approvals SET state=?,decision=? WHERE id=?",
                params![
                    if scope == "deny" {
                        "denied"
                    } else {
                        "approved"
                    },
                    decision,
                    id
                ],
            )?;
            Ok(())
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalResponse {
    Once,
    Deny,
}

pub struct ApprovalRequest<'a> {
    pub tool_name: &'a str,
    pub argument_fingerprint: &'a str,
    pub effects: &'a [&'a str],
    pub safe_context: Json,
}

/// Explicit binding keeps concurrent calls separate, like Python's ContextVar.
pub struct BoundCall(Json);
impl std::ops::Deref for BoundCall {
    type Target = Json;
    fn deref(&self) -> &Json {
        &self.0
    }
}

pub struct WorkerApprovalBroker<'a, C, G> {
    store: &'a Store,
    caller: C,
    grant_check: G,
}

fn canonical(v: &Json) -> Json {
    match v {
        Json::Float(x) if !x.is_finite() => Json::map([("$type", Json::text("float"))]),
        Json::List(l) => Json::List(l.iter().map(canonical).collect()),
        Json::Map(m) => Json::Map(m.iter().map(|(k, v)| (k.clone(), canonical(v))).collect()),
        _ => v.clone(),
    }
}

impl<'a, C: Fn() -> Caller, G: Fn(&Json) -> bool> WorkerApprovalBroker<'a, C, G> {
    pub fn new(store: &'a Store, caller: C, grant_check: G) -> Self {
        Self {
            store,
            caller,
            grant_check,
        }
    }

    /// A tool-specific resolver can provide its own scope.
    pub fn bind_call(
        &self,
        name: &str,
        args: &Json,
        id: &str,
        effects: &[&str],
        scope: Option<&Json>,
    ) -> Result<BoundCall> {
        let caller = (self.caller)();
        let Some(attempt_id) = caller
            .attempt_id
            .as_deref()
            .filter(|_| caller.role == "worker")
        else {
            return Err(conflict("worker_caller_required"));
        };
        let db = self.store.connection()?;
        authorize_any(&db, &caller)?;
        let attempt = get_row(&db, "attempt", attempt_id)?;
        let mut fields = match scope {
            Some(Json::Map(m)) => m.clone(),
            Some(_) => return Err(value("invalid_approval_scope")),
            None => vec![
                ("server".into(), Json::Null),
                ("operation".into(), Json::text(name)),
                ("target".into(), Json::Null),
                ("generation".into(), Json::Text(caller.epoch.to_string())),
            ],
        };
        let mut effects = effects.to_vec();
        effects.sort_unstable();
        for (key, val) in [
            ("task_id", Json::text(text(&attempt, "task_id"))),
            ("worker_id", Json::text(text(&attempt, "worker_id"))),
            ("attempt_id", Json::text(attempt_id)),
            ("tool", Json::text(name)),
            ("call_id", Json::text(id)),
            (
                "argument_fingerprint",
                Json::Text(digest(&encode(&canonical(args))?)),
            ),
            (
                "effects",
                Json::List(effects.into_iter().map(Json::text).collect()),
            ),
        ] {
            pyjson::set(&mut fields, key, val);
        }
        Ok(BoundCall(Json::Map(fields)))
    }

    pub fn admitted(&self, call: Option<&BoundCall>) -> Result<bool> {
        let Some(call) = call else { return Ok(false) };
        authorize_any(&self.store.connection()?, &(self.caller)())?;
        Ok((self.grant_check)(call))
    }

    /// On the synchronous worker thread, cancellation is polled before each
    /// read. Pending polls do not acquire SQLite's writer lock.
    pub fn request(
        &self,
        bound: Option<&BoundCall>,
        request: &ApprovalRequest<'_>,
        mut aborted: impl FnMut() -> bool,
    ) -> Result<ApprovalResponse> {
        use ApprovalResponse::*;
        let Some(call) = bound else { return Ok(Deny) };
        if string(call, "tool") != request.tool_name
            || string(call, "argument_fingerprint") != request.argument_fingerprint
            || effects(call) != Some(request.effects.iter().copied().collect())
            || !self.admitted(bound)?
        {
            return Ok(Deny);
        }
        let caller = (self.caller)();
        let Some(attempt) = caller.attempt_id.as_deref() else {
            return Ok(Deny);
        };
        if string(call, "attempt_id") != attempt {
            return Ok(Deny);
        }
        let id = self.store.transaction(|db| {
            authorize_any(db, &caller)?;
            for row in query(
                db,
                "SELECT body FROM grants WHERE run_id=? AND consumed=0",
                &[&caller.run_id],
            )? {
                if covers(&decoded(&row, "body")?, call, true) {
                    return Ok(None);
                }
            }
            let key = format!("approval:{attempt}:{}", string(call, "call_id"));
            if let Some(prior) = existing_request(db, &caller.run_id, &key, "approval", call)? {
                return prior
                    .as_str()
                    .map(|s| Some(s.to_owned()))
                    .ok_or_else(|| value("record_unavailable"));
            }
            let id = new_id("approval")?;
            let Json::Map(mut body) = call.0.clone() else {
                unreachable!()
            };
            pyjson::set(&mut body, "safe_context", request.safe_context.clone());
            db.execute(
                "INSERT INTO \
                approvals(id,run_id,attempt_id,state,body,created_sequence) VALUES \
                (?,?,?,?,?,?)",
                params![
                    id,
                    caller.run_id,
                    attempt,
                    "pending",
                    encode(&Json::Map(body))?,
                    sequence(db)?
                ],
            )?;
            save_request(db, &caller.run_id, &key, "approval", call, &Json::text(&id))?;
            db.execute(
                "UPDATE attempts SET state='waiting_approval' WHERE id=?",
                [attempt],
            )?;
            db.execute(
                "UPDATE tasks SET state='waiting_approval' WHERE active_attempt_id=?",
                [attempt],
            )?;
            Ok(Some(id))
        })?;
        let Some(id) = id else { return Ok(Once) };
        loop {
            if aborted() {
                self.cancel(&id)?;
                return Ok(Deny);
            }
            if let Some(response) = self.consume(&id, call)? {
                return Ok(response);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
    }

    fn consume(&self, id: &str, call: &Json) -> Result<Option<ApprovalResponse>> {
        let caller = (self.caller)();
        {
            let db = self.store.connection()?;
            authorize_any(&db, &caller)?;
            if text(&get_row(&db, "approval", id)?, "state") == "pending" {
                return Ok(None);
            }
        }
        self.store.transaction(|db| {
            authorize_any(db, &caller)?;
            let row = get_row(db, "approval", id)?;
            let state = text(&row, "state");
            if state == "pending" {
                return Ok(None);
            }
            let mut allowed = state == "approved" && (self.grant_check)(call);
            if allowed {
                let decision = decoded(&row, "decision")?;
                let scope = string(&decision, "scope");
                let Json::Map(mut original) = decoded(&row, "body")? else {
                    return Err(value("record_unavailable"));
                };
                pyjson::set(&mut original, "scope", Json::text(scope));
                let grant = Json::Map(original);
                allowed = covers(&grant, call, true);
                if allowed && scope == "task" {
                    db.execute(
                        "INSERT INTO grants(id,run_id,body) VALUES (?,?,?)",
                        params![new_id("grant")?, caller.run_id, encode(&grant)?],
                    )?;
                }
            }
            if matches!(state, "approved" | "denied") {
                db.execute("UPDATE approvals SET state='consumed' WHERE id=?", [id])?;
            }
            restore(db, caller.attempt_id.as_deref())?;
            Ok(Some(if allowed {
                ApprovalResponse::Once
            } else {
                ApprovalResponse::Deny
            }))
        })
    }

    fn cancel(&self, id: &str) -> Result<()> {
        self.store.transaction(|db| {
            let row = get_row(db, "approval", id)?;
            db.execute(
                "UPDATE approvals SET state='cancelled' WHERE id=? AND state IN \
                ('pending','approved')",
                [id],
            )?;
            restore(db, Some(text(&row, "attempt_id")))
        })
    }
}

fn restore(db: &Connection, attempt: Option<&str>) -> Result<()> {
    if query(
        db,
        "SELECT 1 FROM approvals WHERE attempt_id=? AND state IN \
                ('pending','approved')",
        &[&attempt],
    )?
    .is_empty()
    {
        db.execute(
            "UPDATE attempts SET state='active' WHERE id=? AND state='waiting_approval'",
            [attempt],
        )?;
        db.execute(
            "UPDATE tasks SET state='active' WHERE active_attempt_id=? AND \
                state='waiting_approval'",
            [attempt],
        )?;
    }
    Ok(())
}
