//! Gates are scoped to one task revision. Resolution never grants tool access.
use super::{pyjson::Json, store::*};
use rusqlite::{Connection, params};

pub(super) fn guard(db: &Connection, run: &Row, task: &Row) -> Result<()> {
    if !db.table_exists(None, "task_gates")? {
        return Ok(());
    }
    let blocked:bool=db.query_row("SELECT EXISTS(SELECT 1 FROM task_gates WHERE run_id=? AND task_id=? AND revision=? AND resolution IS NULL)",
        params![text(run,"id"),text(task,"id"),int(task,"revision")],|r|r.get(0))?;
    if blocked {
        return Err(conflict("task_gated"));
    }
    validate_inputs(db, task)
}

/// Follow the pinned graph, including transitive inputs, on every use. A
/// correction upstream must not silently replace bytes reviewed downstream.
pub(super) fn validate_inputs(db: &Connection, task: &Row) -> Result<()> {
    let stale: bool = db.query_row(
        "WITH RECURSIVE inputs(id,rev) AS (
            SELECT ?1,?2 UNION
            SELECT pin.dependency_id,pin.dependency_revision FROM inputs i
            JOIN task_dependency_inputs pin ON pin.task_id=i.id AND pin.revision=i.rev
        )
        SELECT EXISTS(SELECT 1 FROM inputs i
        JOIN task_dependency_inputs pin ON pin.task_id=i.id AND pin.revision=i.rev
        LEFT JOIN tasks dep ON dep.id=pin.dependency_id
        WHERE dep.id IS NULL OR dep.run_id!=?3 OR dep.state!='succeeded'
        OR dep.revision!=pin.dependency_revision OR dep.accepted_report_id IS NOT pin.report_id
        OR dep.output_digest IS NOT pin.output_digest)",
        params![
            text(task, "id"),
            int(task, "revision"),
            text(task, "run_id")
        ],
        |r| r.get(0),
    )?;
    if stale {
        return Err(conflict("dependency_changed"));
    }
    Ok(())
}

impl Store {
    pub(super) fn enable_supervision(&self) -> Result<()> {
        self.transaction(|db| {
            if db.table_exists(None, "supervision_meta")? {
                let version: i64 =
                    db.query_row("SELECT version FROM supervision_meta", [], |r| r.get(0))?;
                if version != 1 {
                    return Err(value("unsupported_supervision_version"));
                }
            }
            let (_, extension) = include_str!("schema.sql").split_once(SUPERVISION).unwrap();
            db.execute_batch(extension)?;
            Ok(())
        })
    }
    pub(super) fn change_gate(
        &self,
        caller: &Caller,
        id: &str,
        revision: i64,
        reason: &str,
        request: &str,
        resolve: bool,
    ) -> Result<String> {
        require_text(reason, 65536)?;
        require_text(request, 4096)?;
        let payload = Json::map([
            ("id", Json::text(id)),
            ("revision", Json::int(revision)),
            ("reason", Json::text(reason)),
        ]);
        let operation = if resolve {
            "gate.resolve"
        } else {
            "gate.create"
        };
        self.transaction(|db|{
            let run=authorize(db,caller)?;
            let run_id=&caller.run_id;
            if let Some(previous)=existing_request(db,run_id,request,operation,&payload)? {
                return previous.as_str().map(str::to_owned).ok_or_else(||value("invalid_receipt"))
            }
            if closed(&run) {return Err(conflict("run_closed"))}
            let task_id=if resolve {
                db.query_row("SELECT task_id FROM task_gates WHERE run_id=? AND id=?",params![run_id,id],|r|r.get::<_,String>(0))
                    .map_err(|_|denied("gate_unavailable"))?
            } else {id.to_owned()};
            let task=owned(db,"task",&task_id,run_id)?;
            if int(&task,"revision")!=revision {return Err(conflict("stale_task_revision"))}
            let gate=if resolve {
                let changed=db.execute("UPDATE task_gates SET resolution=?,resolved_by=?,resolved_sequence=? WHERE run_id=? AND id=? AND revision=? AND resolution IS NULL",
                    params![reason,caller.session_id,sequence(db)?,run_id,id,revision])?;
                if changed!=1 {return Err(conflict("gate_already_resolved"))}
                id.to_owned()
            } else {
                if !matches!(text(&task,"state"),"pending"|"ready"|"blocked"|"failed"){return Err(conflict("task_not_pending"))}
                let gate=new_id("gate")?;
                db.execute("INSERT INTO task_gates(id,run_id,task_id,revision,reason,opened_by,created_sequence) VALUES (?,?,?,?,?,?,?)",
                    params![gate,run_id,id,revision,reason,caller.session_id,sequence(db)?])?;
                gate
            };
            save_request(db,run_id,request,operation,&payload,&Json::text(&gate))?;
            Ok(gate)
        })
    }
}
