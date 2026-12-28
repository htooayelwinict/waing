//! Revising a task, reserving a task for a worker, and admitting a wake of
//! the parent: the rest of the reference's `store.py` (`:108-236`).
use rusqlite::{Connection, params};

use super::{
    pyjson::{self, Json},
    store::{
        Caller, Result, Row, Store, TaskSpec, authorize, closed, column, conflict, denied, encode,
        existing_request, new_id, owned, query, require_text, save_request, sequence, text, value,
    },
};

/// What `reserve` gives: the attempt, its worker, and the delivery of its
/// input (`types.py:108`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub attempt_id: String,
    pub worker_id: String,
    pub delivery_id: String,
}

fn any(db: &Connection, sql: &str, values: &[&dyn rusqlite::ToSql]) -> Result<bool> {
    Ok(!query(db, sql, values)?.is_empty())
}

/// The stored JSON of a column.
fn stored(row: &Row, name: &str) -> Result<Json> {
    pyjson::loads(text(row, name)).ok_or_else(|| value("record_unavailable"))
}

/// The task ids a stored spec depends on.
fn dependencies(task: &Row) -> Result<Vec<String>> {
    let spec = stored(task, "spec")?;
    let Some(Json::List(items)) = spec.get("dependencies") else {
        return Err(value("record_unavailable"));
    };
    items
        .iter()
        .map(|item| {
            item.as_str()
                .map(str::to_owned)
                .ok_or_else(|| value("record_unavailable"))
        })
        .collect()
}

/// A stored whole number. Anything else in its place is a damaged record
/// and is refused. Stricter than the reference, which does arithmetic on
/// whatever is stored (a stored 1.5 is revised to 2.5) and fails only on
/// text.
fn number(row: &Row, name: &str) -> Result<i64> {
    match column(row, name) {
        whole @ Json::Int(_) => whole.as_i64(),
        _ => None,
    }
    .ok_or_else(|| value("record_unavailable"))
}

/// The role of a stored task. Stricter than the reference in one case: a
/// role that is neither `reader` nor `worker` is refused, where the
/// reference treats it as not a worker.
fn role(task: &Row) -> Result<String> {
    match stored(task, "spec")?.get("role").and_then(Json::as_str) {
        Some(role @ ("reader" | "worker")) => Ok(role.to_owned()),
        _ => Err(value("record_unavailable")),
    }
}

/// A bound of the run. A bound past the 64-bit range, which the reference
/// would accept, is refused here.
fn limit(run: &Row, name: &str) -> Result<i64> {
    stored(run, "envelope")?
        .get(name)
        .and_then(Json::as_i64)
        .ok_or_else(|| value("record_unavailable"))
}

impl Store {
    /// Replace a task's spec. The task starts again as pending under the
    /// next revision; a repeated request id gives the same revision back
    /// (`store.py:108`).
    pub fn revise_task(
        &self,
        caller: &Caller,
        task_id: &str,
        spec: &TaskSpec,
        request_id: Option<&str>,
    ) -> Result<i64> {
        self.revise_at(caller, task_id, spec, request_id, None)
    }
    pub(super) fn revise_at(
        &self,
        caller: &Caller,
        task_id: &str,
        spec: &TaskSpec,
        request_id: Option<&str>,
        expected: Option<i64>,
    ) -> Result<i64> {
        let data = spec.data()?;
        let mut payload = Json::map([("task_id", Json::text(task_id)), ("spec", data.clone())]);
        if let (Some(revision), Json::Map(map)) = (expected, &mut payload) {
            pyjson::set(map, "revision", Json::int(revision));
        }
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            if let Some(request) = request_id
                && let Some(prior) =
                    existing_request(db, &caller.run_id, request, "revise_task", &payload)?
            {
                return prior.as_i64().ok_or_else(|| value("record_unavailable"));
            }
            if closed(&run) {
                return Err(conflict("run_closed"));
            }
            let task = owned(db, "task", task_id, &caller.run_id)?;
            if any(
                db,
                "SELECT 1 FROM ownership WHERE resource_kind='task' AND resource_id=?",
                &[&task_id],
            )? {
                return Err(conflict("task_active"));
            }
            for dependency in &spec.dependencies {
                owned(db, "task", dependency, &caller.run_id)?;
                let (mut pending, mut visited) = (vec![dependency.clone()], Vec::<String>::new());
                while let Some(current) = pending.pop() {
                    if current == task_id {
                        return Err(conflict("dependency_cycle"));
                    }
                    if visited.contains(&current) {
                        continue;
                    }
                    pending.extend(dependencies(&owned(db, "task", &current, &caller.run_id)?)?);
                    visited.push(current);
                }
            }
            let reports = query(
                db,
                "SELECT r.id FROM reports r JOIN attempts a ON a.id=r.attempt_id WHERE a.task_id=?",
                &[&task_id],
            )?;
            for report in &reports {
                let report = text(report, "id");
                if any(
                    db,
                    "SELECT 1 FROM workspace_leases WHERE report_id=? AND (kind='review' OR kind LIKE 'acceptance:%')",
                    &[&report],
                )? {
                    return Err(conflict("workspace_review_active"));
                }
                db.execute(
                    "DELETE FROM workspace_leases WHERE report_id=? AND kind='candidate_review'",
                    [report],
                )?;
            }
            let before = number(&task, "revision")?;
            if expected.is_some_and(|r|r!=before){return Err(conflict("stale_task_revision"))}
            let revision = before
                .checked_add(1)
                .ok_or_else(|| value("record_unavailable"))?;
            // Native revisions explicitly refresh dependencies at the next
            // reservation. A legacy correction keeps its original inputs.
            if expected.is_none() {
            // A correction keeps the inputs the worker actually received;
            // reserving still checks each accepted dependency revision.
            db.execute(
                "INSERT INTO task_dependency_inputs SELECT task_id,?,dependency_id,dependency_revision,report_id,output_digest \
                 FROM task_dependency_inputs WHERE task_id=? AND revision=?",
                params![revision, task_id, before],
            )?;
            } else if any(db,"SELECT 1 FROM workspace_leases WHERE run_id=? AND kind='integration'", &[&caller.run_id])? {
                return Err(conflict("integration_active"))
            }
            db.execute(
                "UPDATE tasks SET spec=?,revision=?,state='pending',active_attempt_id=NULL,\
                 accepted_report_id=NULL,output_digest=NULL WHERE id=?",
                params![encode(&data)?, revision, task_id],
            )?;
            if let Some(request) = request_id {
                save_request(
                    db,
                    &caller.run_id,
                    request,
                    "revise_task",
                    &payload,
                    &Json::int(revision),
                )?;
            }
            Ok(revision)
        })
    }

    /// Give a task to a worker: a new attempt that owns the task, the worker
    /// and, for a changing task, the workspace. A repeated request id gives
    /// the same reservation back (`store.py:149`).
    pub fn reserve(
        &self,
        caller: &Caller,
        task_id: &str,
        worker_id: &str,
        request_id: &str,
    ) -> Result<Reservation> {
        self.reserve_target(caller, task_id, worker_id, request_id, None, None, false)
    }

    pub(super) fn reserve_target(
        &self,
        caller: &Caller,
        task_id: &str,
        worker_id: &str,
        request_id: &str,
        workspace: Option<&str>,
        launch: Option<&serde_json::Value>,
        reuse: bool,
    ) -> Result<Reservation> {
        require_text(request_id, 4096)?;
        let binding = if let Some(path) = workspace {
            ("workspace", Json::text(path))
        } else {
            ("worker", Json::text(worker_id))
        };
        let mut payload = Json::map([("task", Json::text(task_id)), binding]);
        if let (Some(launch), Json::Map(map)) = (launch, &mut payload) {
            pyjson::set(
                map,
                "launch_digest",
                Json::text(&super::store::digest(&launch.to_string())),
            );
        }
        if reuse && let Json::Map(map) = &mut payload {
            pyjson::set(map, "worker", Json::text(worker_id));
        }
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            if let Some(prior) = existing_request(db, &caller.run_id, request_id, "reserve", &payload)? {
                let field = |name: &str| {
                    prior
                        .get(name)
                        .and_then(Json::as_str)
                        .map(str::to_owned)
                        .ok_or_else(|| value("record_unavailable"))
                };
                return Ok(Reservation {
                    attempt_id: field("attempt_id")?,
                    worker_id: field("worker_id")?,
                    delivery_id: field("delivery_id")?,
                });
            }
            if !matches!(text(&run, "state"), "running" | "waiting_workers") {
                return Err(denied("run_not_running"));
            }
            let task = owned(db, "task", task_id, &caller.run_id)?;
            if let Some(expected) = launch.and_then(|v|v["revision"].as_i64())
                && expected != number(&task,"revision")? {
                return Err(conflict("stale_task_revision"));
            }
            if let Some(root)=workspace {
                if reuse {
                    let prior=owned(db,"worker",worker_id,&caller.run_id)?;
                    if text(&prior,"workspace")!=root||text(&prior,"disposition")!="retained"
                        ||number(&prior,"shutdown_confirmed")?!=1||!any(db,"SELECT 1 FROM attempts WHERE worker_id=? AND task_id=? AND task_revision<?",&[&worker_id,&task_id,&number(&task,"revision")?])?
                        ||any(db,"SELECT 1 FROM attempts WHERE worker_id=? AND task_revision>=?",&[&worker_id,&number(&task,"revision")?])? {
                        return Err(conflict("worker_not_reusable"))
                    }
                    db.execute("UPDATE workers SET disposition=NULL,shutdown_confirmed=0 WHERE id=?",[worker_id])?;
                }else{
                db.execute("INSERT INTO workers(id,run_id,workspace,created_sequence) VALUES (?,?,?,?)", params![worker_id,caller.run_id,root,sequence(db)?])?;
                }
                for dep in dependencies(&task)? {
                    let prior=owned(db,"task",&dep,&caller.run_id)?;
                    if text(&prior,"state")!="succeeded"{return Err(conflict("dependencies_pending"))}
                    db.execute("INSERT OR IGNORE INTO task_dependency_inputs VALUES (?,?,?,?,?,?)",params![task_id,number(&task,"revision")?,dep,number(&prior,"revision")?,text(&prior,"accepted_report_id"),text(&prior,"output_digest")])?;
                }
            }
            if let (Some(root), Some(launch)) = (workspace, launch) {
                let identity = super::workers::pin_workspace(root, launch)?;
                db.execute("UPDATE workers SET identity=? WHERE id=?", params![identity.to_string(),worker_id])?;
            }
            let worker = owned(db, "worker", worker_id, &caller.run_id)?;
            #[cfg(unix)]
            super::gates::guard(db, &run, &task)?;
            check_reservation(db, &run, &task, &worker)?;
            let changing = role(&task)? == "worker";
            let made = Reservation {
                attempt_id: new_id("attempt")?,
                worker_id: worker_id.to_owned(),
                delivery_id: new_id("delivery")?,
            };
            db.execute(
                "INSERT INTO attempts(id,run_id,task_id,worker_id,task_revision,created_sequence) VALUES (?,?,?,?,?,?)",
                params![
                    made.attempt_id,
                    caller.run_id,
                    task_id,
                    worker_id,
                    number(&task, "revision")?,
                    sequence(db)?
                ],
            )?;
            for (kind, id) in [("task", task_id), ("worker", worker_id)] {
                db.execute(
                    "INSERT INTO ownership VALUES (?,?,?,?)",
                    params![kind, id, caller.run_id, made.attempt_id],
                )?;
            }
            if changing {
                db.execute(
                    "INSERT INTO ownership VALUES (?,?,?,?)",
                    params!["workspace", text(&worker, "workspace"), caller.run_id, made.attempt_id],
                )?;
            }
            db.execute(
                "UPDATE tasks SET state='active',active_attempt_id=?,attempt_count=attempt_count+1 WHERE id=?",
                params![made.attempt_id, task_id],
            )?;
            db.execute(
                "UPDATE runs SET attempt_count=attempt_count+1 WHERE id=?",
                [&caller.run_id],
            )?;
            db.execute(
                "INSERT INTO deliveries(id,run_id,recipient_id,kind,created_sequence) VALUES (?,?,?,?,?)",
                params![made.delivery_id, caller.run_id, made.attempt_id, "input", sequence(db)?],
            )?;
            let receipt = Json::map([
                ("attempt_id", Json::text(&made.attempt_id)),
                ("worker_id", Json::text(&made.worker_id)),
                ("delivery_id", Json::text(&made.delivery_id)),
            ]);
            save_request(db, &caller.run_id, request_id, "reserve", &payload, &receipt)?;
            Ok(made)
        })
    }

    /// Count one wake of the parent for a batch of reports. The same batch
    /// is admitted once (`store.py:222`).
    pub fn admit_parent_wake(&self, caller: &Caller, batch_id: &str) -> Result<String> {
        require_text(batch_id, 4096)?;
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            admit_wake(db, caller, &run, batch_id)
        })
    }
}

pub(super) fn admit_wake(
    db: &Connection,
    caller: &Caller,
    run: &Row,
    batch_id: &str,
) -> Result<String> {
    let prior = query(
        db,
        "SELECT id FROM wakes WHERE run_id=? AND batch_id=?",
        &[&caller.run_id, &batch_id],
    )?;
    if let Some(prior) = prior.first() {
        return Ok(text(prior, "id").to_owned());
    }
    if !matches!(
        text(&run, "state"),
        "running" | "waiting_workers" | "waiting_user"
    ) {
        return Err(denied("run_not_running"));
    }
    if number(run, "wake_count")? >= limit(run, "max_parent_wakes")? {
        return Err(conflict("wake_limit"));
    }
    let id = new_id("wake")?;
    db.execute(
        "INSERT INTO wakes(id,run_id,batch_id) VALUES (?,?,?)",
        params![id, caller.run_id, batch_id],
    )?;
    db.execute(
        "UPDATE runs SET wake_count=wake_count+1 WHERE id=?",
        [&caller.run_id],
    )?;
    Ok(id)
}

/// The reference's `_check_reservation`, in its order (`store.py:182`).
fn check_reservation(db: &Connection, run: &Row, task: &Row, worker: &Row) -> Result<()> {
    let (run_id, task_id, worker_id) = (text(run, "id"), text(task, "id"), text(worker, "id"));
    let workspace = text(worker, "workspace");
    if any(
        db,
        "SELECT 1 FROM workspace_leases WHERE workspace=?",
        &[&workspace],
    )? {
        return Err(conflict("workspace_review_active"));
    }
    // A worker's session keeps the folder and the input of its first task.
    if any(
        db,
        "SELECT 1 FROM attempts WHERE worker_id=? AND task_id!=?",
        &[&worker_id, &task_id],
    )? {
        return Err(conflict("worker_task_affinity"));
    }
    for (kind, id) in [("task", task_id), ("worker", worker_id)] {
        if any(
            db,
            "SELECT 1 FROM ownership WHERE resource_kind=? AND resource_id=?",
            &[&kind, &id],
        )? {
            return Err(conflict(&format!("{kind}_active")));
        }
    }
    if matches!(
        text(worker, "disposition"),
        "release_authorized" | "released" | "taken_over"
    ) {
        return Err(conflict("worker_unavailable"));
    }
    if !matches!(text(worker, "state"), "idle" | "unstarted") {
        return Err(conflict("worker_not_idle"));
    }
    if !matches!(
        text(task, "state"),
        "pending" | "ready" | "blocked" | "failed"
    ) {
        return Err(conflict("task_not_ready"));
    }
    for dependency in dependencies(task)? {
        let accepted = owned(db, "task", &dependency, run_id)?;
        if text(&accepted, "state") != "succeeded" {
            return Err(conflict("dependencies_pending"));
        }
        let binding = query(
            db,
            "SELECT * FROM task_dependency_inputs WHERE task_id=? AND revision=? AND dependency_id=?",
            &[&task_id, &number(task, "revision")?, &dependency],
        )?;
        let same = binding.first().is_some_and(|bound| {
            column(bound, "dependency_revision") == column(&accepted, "revision")
                && column(bound, "report_id") == column(&accepted, "accepted_report_id")
                && column(bound, "output_digest") == column(&accepted, "output_digest")
        });
        if !same {
            return Err(conflict("dependency_changed"));
        }
    }
    if role(task)? == "worker"
        && any(
            db,
            "SELECT 1 FROM ownership WHERE resource_kind='workspace' AND resource_id=?",
            &[&workspace],
        )?
    {
        return Err(conflict("workspace_active"));
    }
    let active: i64 = db.query_row(
        "SELECT count(*) FROM ownership WHERE resource_kind='worker' AND run_id=?",
        [run_id],
        |row| row.get(0),
    )?;
    if active >= limit(run, "max_workers")? {
        return Err(conflict("worker_limit"));
    }
    if number(run, "attempt_count")? >= limit(run, "max_attempts")? {
        return Err(conflict("attempt_limit"));
    }
    if number(task, "attempt_count")? >= limit(run, "max_attempts_per_task")? {
        return Err(conflict("task_attempt_limit"));
    }
    Ok(())
}
