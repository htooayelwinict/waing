//! One foreground writer per private profile. Selection does not confer a grant.
use super::{
    pyjson::{self, Json},
    store::*,
};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    time::Duration,
};

pub struct Supervisor {
    pub(super) store: Store,
    owner: String,
    sessions: Mutex<HashMap<String, Caller>>,
    decisions: Mutex<()>,
    _lease: File,
    pub(super) draining: std::sync::atomic::AtomicBool,
    pub(super) executing: Mutex<HashMap<String, Arc<std::sync::atomic::AtomicBool>>>,
    pub(super) changed: Arc<(Mutex<u64>, Condvar)>,
}
pub struct Run<'a> {
    pub(super) owner: &'a Supervisor,
    pub(super) caller: Caller,
}

pub(super) fn view(j: &Json) -> Result<Value> {
    serde_json::from_str(&pyjson::compact(j)).map_err(|_| value("invalid_record"))
}
pub(super) fn data(v: &Value) -> Result<Json> {
    pyjson::loads(&v.to_string()).ok_or_else(|| value("invalid_input"))
}
pub(super) fn public(row: Row) -> Result<Value> {
    let mut v = view(&Json::Map(row))?;
    let object = v.as_object_mut().ok_or_else(|| value("invalid_record"))?;
    object.remove("capability_hash");
    for key in [
        "spec",
        "envelope",
        "authority",
        "output_manifest",
        "receipt_json",
    ] {
        if let Some(s) = v[key].as_str() {
            v[key] = serde_json::from_str(s).map_err(|_| value("invalid_record"))?
        }
    }
    Ok(v)
}

fn record_table(kind: &str) -> Result<&'static str> {
    let table = match kind {
        "task" => "tasks",
        "worker" => "workers",
        "attempt" => "attempts",
        "report" => "reports",
        "gate" => "task_gates",
        "note" => "supervision_notes",
        "decision" => "decisions",
        "approval" => "approvals",
        _ => return Err(value("unknown_record")),
    };
    Ok(table)
}

fn inspect_row(db: &rusqlite::Connection, run: &str, kind: &str, id: &str) -> Result<Value> {
    match kind {
        "task" | "attempt" | "worker" | "report" | "message" | "approval" => {
            public(owned(db, kind, id, run)?)
        }
        "gate" | "note" => {
            let sql = if kind == "gate" {
                "SELECT * FROM task_gates WHERE run_id=? AND id=?"
            } else {
                "SELECT * FROM supervision_notes WHERE run_id=? AND created_sequence=?"
            };
            public(
                query(db, sql, &[&run, &id])?
                    .pop()
                    .ok_or_else(|| value("record_unavailable"))?,
            )
        }
        _ => Err(value("unknown_record")),
    }
}

// Revoke every outstanding capability in the same transaction as the epoch
// change. A resumed run must reconcile these attempts before granting work.
fn fence(db: &rusqlite::Connection, id: &str) -> Result<()> {
    db.execute("UPDATE native_sessions SET state='outcome_unknown',elapsed=elapsed+max(0,unixepoch()-started) WHERE state='active' AND attempt_id IN (SELECT id FROM attempts WHERE run_id=?)",[id])?;
    db.execute(
        "UPDATE approvals SET state='cancelled' WHERE run_id=? AND state IN ('pending','approved')",
        [id],
    )?;
    db.execute("UPDATE grants SET consumed=1 WHERE run_id=?", [id])?;
    db.execute("UPDATE questions SET state='cancelled' WHERE state='pending' AND attempt_id IN (SELECT id FROM attempts WHERE run_id=?)",[id])?;
    for row in query(
        db,
        "SELECT id FROM attempts WHERE run_id=? AND state IN ('active','waiting_reply','waiting_approval','reported')",
        &[&id],
    )? {
        super::messages::return_guidance(db, id, text(&row, "id"))?;
    }
    db.execute(
        "UPDATE reports SET state='invalidated' WHERE run_id=? AND state='candidate'",
        [id],
    )?;
    db.execute("UPDATE attempts SET state='outcome_unknown',capability_hash=NULL WHERE run_id=? AND state IN ('reserved','active','starting','waiting_reply','waiting_approval','reported')",[id])?;
    db.execute("UPDATE workers SET state='outcome_unknown',shutdown_confirmed=0 WHERE run_id=? AND id IN (SELECT worker_id FROM attempts WHERE run_id=? AND state='outcome_unknown')",[id,id])?;
    db.execute("UPDATE runs SET state='paused' WHERE id=? AND state IN ('running','waiting_workers','waiting_user')",[id])?;
    Ok(())
}

impl Supervisor {
    /// Inspect only records owned by this profile. Never mint a capability.
    pub fn observe(&self, id: &str, command: &Command) -> Result<Value> {
        let db = self.store.connection()?;
        let run = get_row(&db, "run", id)?;
        if text(&run, "owner_session_id") != self.owner {
            return Err(denied("wrong_owner"));
        }
        match command{
            Command::Show=>public(run),
            Command::Inspect{kind,id:record}=>inspect_row(&db,id,kind,record),
            Command::List{kind}=>{
                let table=record_table(kind)?;
                let items=query(&db,&format!("SELECT * FROM {table} WHERE run_id=? ORDER BY rowid LIMIT 128"),&[&id])?.into_iter().map(public).collect::<Result<Vec<_>>>()?;
                Ok(json!({"items":items}))
            }
            Command::Inbox=>view(&Json::List(query(&db,"SELECT m.* FROM deliveries d JOIN messages m ON m.id=d.message_id WHERE d.recipient_id=? AND m.run_id=? AND d.acknowledged_at IS NULL ORDER BY d.created_sequence LIMIT 128",&[&id,&id])?.into_iter().map(Json::Map).collect())),
            Command::Receipt{request}=>{
                let row=query(&db,"SELECT receipt_json FROM requests WHERE run_id=? AND request_id=?",&[&id,request])?.pop().ok_or_else(||value("receipt_unavailable"))?;
                Ok(public(row)?["receipt_json"].clone())
            }
            _=>Err(denied("inspection_only"))
        }
    }

    pub fn open(root: &Path, owner: &str) -> Result<Self> {
        require_text(owner, 4096)?;
        let store = Store::open(root)?;
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .mode(0o600)
            .open(root.join("foreground.lock"))?;
        lease.try_lock().map_err(|_| conflict("coordinator_busy"))?;
        store.enable_supervision()?;
        Ok(Self {
            store,
            owner: owner.into(),
            sessions: Mutex::default(),
            decisions: Mutex::default(),
            _lease: lease,
            draining: Default::default(),
            executing: Mutex::default(),
            changed: Arc::default(),
        })
    }
    pub fn request_id() -> Result<String> {
        new_id("request")
    }
    pub fn create(&self, goal: &str, limits: Envelope, request: &str) -> Result<String> {
        require_text(request, 4096)?;
        self.store
            .create_run(&self.owner, goal, &limits, Some(request))
    }
    pub fn runs(&self) -> Result<Vec<Value>> {
        query(
            &self.store.connection()?,
            "SELECT * FROM runs WHERE owner_session_id=? ORDER BY created_sequence DESC LIMIT 128",
            &[&self.owner],
        )?
        .into_iter()
        .map(public)
        .collect()
    }
    pub fn current(&self) -> Result<String> {
        self.store
            .connection()?
            .query_row(
                "SELECT run_id FROM run_selection WHERE principal=?",
                [&self.owner],
                |r| r.get(0),
            )
            .map_err(|_| value("run_required"))
    }
    pub fn choose(&self, id: &str) -> Result<()> {
        self.store.transaction(|db| {
            let row = get_row(db, "run", id)?;
            if text(&row, "owner_session_id") != self.owner {
                return Err(denied("wrong_owner"));
            }
            db.execute(
                "INSERT OR REPLACE INTO run_selection VALUES(?,?)",
                params![self.owner, id],
            )?;
            Ok(())
        })
    }
    /// An exclusive process lease fences prior in-process executors. Interrupted
    /// attempts still need reconciliation and must never be dispatched again.
    pub fn acquire(&self, id: &str) -> Result<Run<'_>> {
        let mut sessions = self
            .sessions
            .lock()
            .map_err(|_| conflict("coordinator_unavailable"))?;
        if let Some(caller) = sessions.get(id) {
            return Ok(Run {
                owner: self,
                caller: caller.clone(),
            });
        }
        let row = self.store.read("run", id)?;
        if text(&row, "owner_session_id") != self.owner {
            return Err(denied("wrong_owner"));
        }
        let caller = if text(&row, "capability_hash").is_empty() {
            self.store.bind_coordinator(id, &self.owner)?
        } else {
            self.store
                .takeover_with(id, &self.owner, |db| fence(db, id))?
        };
        sessions.insert(id.into(), caller.clone());
        Ok(Run {
            owner: self,
            caller,
        })
    }
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum Command {
    Show,
    Receipt {
        request: String,
    },
    Start,
    Pause,
    Resume,
    Finish {
        verification: String,
    },
    Task {
        spec: TaskSpec,
    },
    Revise {
        task: String,
        revision: i64,
        spec: TaskSpec,
    },
    Note {
        task: String,
        revision: i64,
        body: String,
    },
    Gate {
        task: String,
        revision: i64,
        reason: String,
    },
    Resolve {
        gate: String,
        revision: i64,
        reason: String,
    },
    List {
        kind: String,
    },
    Inspect {
        kind: String,
        id: String,
    },
    Dispatch {
        task: String,
        workspace: PathBuf,
    },
    Send {
        attempt: String,
        body: String,
    },
    Reply {
        question: String,
        body: String,
    },
    Inbox,
    Check {
        wait_ms: u64,
    },
    Ack {
        message: String,
        reason: String,
        defer: bool,
    },
    Decide {
        approval: String,
        allow: bool,
    },
    Stop {
        worker: String,
    },
    Abandon {
        worker: String,
    },
    Retain {
        worker: String,
    },
    Release {
        worker: String,
    },
    Accept {
        task: String,
        report: String,
        digest: String,
    },
    ReconcileIntegration {
        request: String,
    },
    Integrate {
        report: String,
        target: PathBuf,
    },
    Review {
        report: String,
    },
    ReleaseReview {
        lease: String,
    },
}

impl Run<'_> {
    pub fn id(&self) -> &str {
        &self.caller.run_id
    }
    pub(super) fn store(&self) -> &Store {
        &self.owner.store
    }
    pub fn start(&self, request: &str) -> Result<()> {
        self.start_mode(request,"foreground")
    }
    pub fn start_managed(&self,request:&str)->Result<()>{
        self.start_mode(request,"managed")
    }
    fn start_mode(&self,request:&str,mode:&str)->Result<()>{
        require_text(request, 4096)?;
        self.store().approve_run(
            &self.caller,
            request,
            &Json::map([
                ("backend", Json::text("native")),
                ("mode", Json::text(mode)),
            ]),
        )
    }
    pub fn task(&self, spec: &TaskSpec, request: &str) -> Result<String> {
        require_text(request, 4096)?;
        self.store().add_task(&self.caller, spec, Some(request))
    }
    pub fn gate(&self, task: &str, revision: i64, reason: &str, request: &str) -> Result<String> {
        self.store()
            .change_gate(&self.caller, task, revision, reason, request, false)
    }
    pub fn resolve(
        &self,
        gate: &str,
        revision: i64,
        reason: &str,
        request: &str,
    ) -> Result<String> {
        self.store()
            .change_gate(&self.caller, gate, revision, reason, request, true)
    }
    pub fn inspect(&self, kind: &str, id: &str) -> Result<Value> {
        let db = self.store().connection()?;
        authorize(&db, &self.caller)?;
        inspect_row(&db, self.id(), kind, id)
    }
    pub fn list(&self, kind: &str) -> Result<Vec<Value>> {
        let table = record_table(kind)?;
        let db = self.store().connection()?;
        authorize(&db, &self.caller)?;
        query(
            &db,
            &format!("SELECT * FROM {table} WHERE run_id=? ORDER BY rowid LIMIT 128"),
            &[&self.id()],
        )?
        .into_iter()
        .map(public)
        .collect()
    }
    fn transition(&self, cmd: &Command, request: &str) -> Result<Value> {
        let payload = data(&json!(cmd))?;
        let live = self
            .owner
            .executing
            .lock()
            .map_err(|_| conflict("executor_unavailable"))?;
        self.store().transaction(|db|{
            let run=authorize(db,&self.caller)?;
            if let Some(prior)=existing_request(db,self.id(),request,"transition",&payload)?{return view(&prior)}
            let state=text(&run,"state");
            let next=match cmd{
                Command::Pause if state=="running"=>{
                    for row in query(db,"SELECT id FROM workers WHERE run_id=?",&[&self.id()])? {
                        if let Some(flag)=live.get(text(&row,"id")){flag.store(true,std::sync::atomic::Ordering::Release)}
                    }
                    fence(db,self.id())?;
                    "paused"
                },
                Command::Resume if state=="paused"=>"running",
                Command::Finish{verification} if state=="running"=>{
                    require_text(verification,65536)?;
                    for sql in [
                        "SELECT 1 FROM workspace_leases WHERE run_id=? AND kind='review'",
                        "SELECT 1 FROM tasks WHERE run_id=? AND state!='succeeded'",
                        "SELECT 1 FROM workers WHERE run_id=? AND (shutdown_confirmed=0 OR disposition IS NULL)",
                        "SELECT 1 FROM ownership WHERE run_id=?",
                        "SELECT 1 FROM approvals WHERE run_id=? AND state='pending'",
                        "SELECT 1 FROM decisions WHERE run_id=? AND kind='pending_decision'",
                        "SELECT 1 FROM integrations WHERE run_id=? AND state!='applied'",
                        "SELECT 1 FROM deliveries WHERE run_id=? AND message_id IS NOT NULL AND acknowledged_at IS NULL"
                    ] {
                        if !query(db,sql,&[&self.id()])?.is_empty(){return Err(conflict("unsettled_work"))}
                    }
                    for task in query(db,"SELECT * FROM tasks WHERE run_id=?",&[&self.id()])?{
                        super::gates::validate_inputs(db,&task)?;
                    }
                    db.execute("INSERT INTO run_verification VALUES (?,?)",params![self.id(),verification])?;
                    "completed"
                }
                _=>return Err(conflict("invalid_run_transition"))
            };
            db.execute("UPDATE runs SET state=?,lease_until=unixepoch()+60 WHERE id=?",params![next,self.id()])?;
            let receipt=Json::map([("state",Json::text(next))]);
            save_request(db,self.id(),request,"transition",&payload,&receipt)?;
            view(&receipt)
        })
    }
    fn record_action(
        &self,
        request: &str,
        operation: &str,
        payload: &Json,
        action: impl FnOnce() -> Result<Value>,
    ) -> Result<Value> {
        let _lock = self
            .owner
            .decisions
            .lock()
            .map_err(|_| conflict("coordinator_unavailable"))?;
        let prior = self.store().transaction(|db| {
            authorize(db, &self.caller)?;
            existing_request(db, self.id(), request, operation, payload)
        })?;
        if let Some(receipt) = prior {
            if receipt.get("state").and_then(Json::as_str) == Some("pending") {
                return Err(conflict("review_unresolved"));
            }
            if receipt.get("state").and_then(Json::as_str) == Some("abandoned") {
                return Err(conflict("review_abandoned"));
            }
            return view(&receipt);
        }
        action()
    }
    pub fn execute(&self, cmd: Command, request: &str) -> Result<Value> {
        require_text(request, 4096)?;
        let store = self.store();
        let caller = &self.caller;
        let result=match cmd {
            Command::Show=>public(authorize(&store.connection()?,caller)?)?,
            Command::Receipt{request}=>{
                let db=store.connection()?;
                authorize(&db,caller)?;
                let row=query(&db,"SELECT operation,receipt_json FROM requests WHERE run_id=? AND request_id=?",&[&self.id(),&request])?.pop().ok_or_else(||value("receipt_unavailable"))?;
                public(row)?["receipt_json"].clone()
            }
            Command::Start=>{self.start(request)?;json!({"state":"running"})}
            Command::Pause|Command::Resume|Command::Finish{..}=>self.transition(&cmd,request)?,
            Command::Task{spec}=>json!({"task_id":self.task(&spec,request)?}),
            Command::Revise{task,revision,spec}=>{
                json!({"revision":store.revise_at(caller,&task,&spec,Some(request),Some(revision))?})
            }
            Command::Note{task,revision,body}=>store.transaction(|db|{
                require_text(&body,65536)?;
                let run=authorize(db,caller)?;
                let payload=Json::map([("task",Json::text(&task)),("revision",Json::int(revision)),("body",Json::text(&body))]);
                if let Some(prior)=existing_request(db,self.id(),request,"note",&payload)?{return view(&prior)}
                if closed(&run)||int(&owned(db,"task",&task,self.id())?,"revision")!=revision{return Err(conflict("stale_task_revision"))}
                let order=sequence(db)?;
                db.execute("INSERT INTO supervision_notes VALUES (?,?,?,?,?)",params![self.id(),task,revision,body,order])?;
                let receipt=Json::map([("sequence",Json::int(order))]);
                save_request(db,self.id(),request,"note",&payload,&receipt)?;
                view(&receipt)
            })?,
            Command::Gate{task,revision,reason}=>json!({"gate_id":self.gate(&task,revision,&reason,request)?}),
            Command::Resolve{gate,revision,reason}=>json!({"gate_id":self.resolve(&gate,revision,&reason,request)?}),
            Command::List{kind}=>json!({"items":self.list(&kind)?}),
            Command::Inspect{kind,id}=>self.inspect(&kind,&id)?,
            Command::Dispatch{task,workspace}=>{
                let r=self.dispatch(&task,&workspace,request)?;
                json!({"worker_id":r.worker_id,"attempt_id":r.attempt_id,"delivery_id":r.delivery_id})
            }
            Command::Send{attempt,body}=>json!({"message_id":store.send(caller,&attempt,&body,request)?}),
            Command::Reply{question,body}=>json!({"message_id":store.reply(caller,&question,&body,request)?}),
            Command::Inbox=>view(&Json::List(store.read_messages(caller,128,None,None)?.items))?,
            Command::Check{wait_ms}=>self.check(request,Duration::from_millis(wait_ms))?,
            Command::Ack{message,reason,defer}=>store.transaction(|db|{
                authorize(db,caller)?;
                require_text(&reason,65536)?;
                let payload=data(&json!([message,reason,defer]))?;
                if let Some(previous)=existing_request(db,self.id(),request,"message.ack",&payload)?{return view(&previous)}
                if text(&owned(db,"message",&message,self.id())?,"recipient")!=self.id(){return Err(denied("wrong_recipient"))}
                let kind=if defer{"pending_decision"}else{"handled"};
                let decision=super::messages::decision(db,caller,&message,kind,&reason)?;
                let n=db.execute("UPDATE deliveries SET acknowledged_at=coalesce(acknowledged_at,unixepoch()) WHERE message_id=? AND recipient_id=? AND processed_decision_id=?",params![message,self.id(),decision])?;
                if n!=1{return Err(conflict("decision_mismatch"))}
                let receipt=Json::map([("decision_id",Json::text(&decision))]);
                save_request(db,self.id(),request,"message.ack",&payload,&receipt)?;
                view(&receipt)
            })?,
            Command::Decide{approval,allow}=>store.transaction(|db|{
                let run=authorize(db,caller)?;
                let payload=data(&json!([approval,allow]))?;
                if let Some(saved)=existing_request(db,self.id(),request,"approval.decision",&payload)?{
                    return view(&saved)
                }
                if text(&run,"state")!="running"{return Err(denied("run_not_running"))}
                let row=owned(db,"approval",&approval,self.id())?;
                let attempt=owned(db,"attempt",text(&row,"attempt_id"),self.id())?;
                if text(&attempt,"state")!="waiting_approval"||text(&attempt,"capability_hash").is_empty(){
                    return Err(denied("stale_approval"))
                }
                super::approvals::decide(db,&approval,if allow{"once"}else{"deny"},request)?;
                let receipt=data(&json!({"approval_id":approval,"approved":allow}))?;
                save_request(db,self.id(),request,"approval.decision",&payload,&receipt)?;
                view(&receipt)
            })?,
            Command::Stop{worker}=>self.disposition(&worker,"stopped",request)?,
            Command::Abandon{worker}=>self.disposition(&worker,"abandoned",request)?,
            Command::Retain{worker}=>self.disposition(&worker,"retained",request)?,
            Command::Release{worker}=>self.disposition(&worker,"released",request)?,
            Command::Accept{task,report,digest}=>self.record_action(request,"report.accept",&data(&json!([task,report,digest]))?,||{
                store.accept_once(caller,&task,&report,&digest,Some(request))?;
                Ok(json!({"task_id":task,"report_id":report,"digest":digest}))
            })?,
            Command::ReconcileIntegration{request:original}=>view(&store.reconcile_integration(caller,&original,request)?)?,
            Command::Integrate{report,target}=>view(&store.integrate_once(caller,&report,&target,Some(request))?)?,
            Command::ReleaseReview{lease}=>self.record_action(request,"report.release",&Json::text(&lease),||{
                store.release_review_once(caller,&lease,Some(request))?;
                Ok(json!({"released":lease}))
            })?,
            Command::Review{report}=>self.record_action(request,"report.review",&Json::map([("report",Json::text(&report))]),||view(&store.review_once(caller,&report,Some(request))?))?,
        };
        self.owner.notify();
        Ok(result)
    }
}

impl Run<'_> {
    pub fn accepted_output(&self, report: &str) -> Result<(String, String, String)> {
        self.store().transaction(|db| {
            authorize(db, &self.caller)?;
            let row = owned(db, "report", report, self.id())?;
            let attempt = owned(db, "attempt", text(&row, "attempt_id"), self.id())?;
            let task = owned(db, "task", text(&attempt, "task_id"), self.id())?;
            super::gates::validate_inputs(db, &task)?;
            if text(&task, "state") != "succeeded"
                || text(&task, "accepted_report_id") != report
                || text(&row, "state") != "finalized"
                || int(&task, "revision") != int(&attempt, "task_revision")
                || text(&task, "output_digest") != text(&row, "output_digest")
            {
                return Err(conflict("accepted_output_required"));
            }
            Ok((
                text(&task, "id").into(),
                text(&attempt, "id").into(),
                text(&row, "output_digest").into(),
            ))
        })
    }
}
