//! Native attempt capabilities live only in the foreground process.
use super::{
    native::{Run, Supervisor, public, view},
    outputs,
    pyjson::Json,
    scheduling::Reservation,
    store::*,
};
use rusqlite::params;
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};

pub struct Worker<'a> {
    host: &'a Supervisor,
    caller: Caller,
    workspace: String,
    base: String,
    identity: Value,
    read_grant: std::sync::atomic::AtomicBool,
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Native executors receive a bound session, never the coordinator capability.
pub trait Backend {
    fn execute(&self, worker: &Worker<'_>, task: &TaskSpec) -> Result<String>;
}

fn file_identity(path: &Path) -> Result<Value> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > 32768 || meta.nlink() != 1 {
        return Err(value("unsafe_input"));
    }
    Ok(json!([
        meta.dev(),
        meta.ino(),
        meta.len(),
        meta.mtime(),
        meta.mtime_nsec(),
        meta.ctime(),
        meta.ctime_nsec()
    ]))
}

fn directory_identity(root: &Path) -> Result<Value> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::symlink_metadata(root)?;
    if !meta.is_dir() {
        return Err(value("invalid_workspace"));
    }
    Ok(json!([meta.dev(), meta.ino()]))
}

pub(super) fn pin_workspace(root: &str, launch: &Value) -> Result<Value> {
    let root = Path::new(root);
    let mut identity = json!({"directory":directory_identity(root)?,"model":launch["model"],"output":launch["output"]});
    if launch["bot"].is_string() {
        identity["item_scope"] = json!(true);
    }
    if let Some(name) = launch["input"].as_str() {
        let path = outputs::selected_path(root, name)?;
        identity["input"] = json!(name);
        identity["file"] = file_identity(&path)?;
        if launch["confirm_read"] != "true" {
            let bytes =
                outputs::selected_bytes(root, name)?.ok_or_else(|| value("file_missing"))?;
            identity["input_digest"] = json!(super::reports::sha(&bytes));
        }
    }
    Ok(identity)
}

fn verify_workspace(root: &Path, identity: &Value) -> Result<()> {
    if identity["directory"] != directory_identity(root)? {
        return Err(conflict("workspace_changed"));
    }
    if let Some(name) = identity["input"].as_str() {
        let path = outputs::selected_path(root, name)?;
        let current = file_identity(&path)?;
        if identity["input_digest"].is_null() && identity["file"] != current {
            return Err(conflict("input_changed"));
        }
    }
    Ok(())
}

fn confirm_stop(db: &rusqlite::Connection, run: &str, worker: &str) -> Result<()> {
    let receipt = Json::map([
        ("worker_id", Json::text(worker)),
        ("disposition", Json::text("stopped")),
    ]);
    db.execute("UPDATE requests SET receipt_json=? WHERE run_id=? AND operation='worker.disposition'
        AND json_extract(receipt_json,'$.worker_id')=? AND json_extract(receipt_json,'$.state')='stopping'",
        params![encode(&receipt)?,run,worker])?;
    Ok(())
}

impl Supervisor {
    /// Fence new executors and wake pending mail and approval requests.
    /// Each executor still owns settlement of its exit.
    pub fn begin_drain(&self) {
        use std::sync::atomic::Ordering;
        self.draining.store(true, Ordering::Release);
        if let Ok(active) = self.executing.lock() {
            for flag in active.values() {
                flag.store(true, Ordering::Release);
            }
        }
        self.notify();
    }

    fn require_running_owner(&self) -> Result<()> {
        if self.draining.load(std::sync::atomic::Ordering::Acquire) {
            return Err(conflict("owner_draining"));
        }
        Ok(())
    }

    pub(super) fn notify(&self) {
        let (generation, signal) = &*self.changed;
        if let Ok(mut g) = generation.lock() {
            *g = g.wrapping_add(1);
            signal.notify_all()
        }
    }
    fn batch(&self, caller: &Caller, request: &str, timeout: Duration) -> Result<Value> {
        require_text(request, 4096)?;
        if timeout > Duration::from_secs(60) {
            return Err(value("invalid_timeout"));
        }
        let actor = caller.attempt_id.as_ref().unwrap_or(&caller.run_id);
        let payload = Json::map([("recipient", Json::text(actor))]);
        let deadline = Instant::now() + timeout;
        let (mutex, signal) = &*self.changed;
        let mut guard = mutex.lock().map_err(|_| conflict("mailbox_unavailable"))?;
        loop {
            self.require_running_owner()?;
            let found=self.store.transaction(|db|{
                let run=authorize_any(db,caller)?;
                if let Some(batch)=existing_request(db,&caller.run_id,request,"message.check",&payload)?{
                    return Ok(Some(view(&batch)?))
                }
                let rows=query(db,"SELECT m.*,d.id delivery_id FROM deliveries d JOIN messages m ON m.id=d.message_id WHERE d.recipient_id=? AND m.run_id=? AND d.acknowledged_at IS NULL ORDER BY d.created_sequence LIMIT 128",&[actor,&caller.run_id])?;
                if rows.is_empty()&&Instant::now()<deadline{return Ok(None)}
                if caller.role=="coordinator" && text(&run,"state")=="running" && let Some(first)=rows.first(){
                    // A limit on automatic wakes never prevents the owner from
                    // explicitly checking, handling and acknowledging mail.
                    if let Err(error)=super::scheduling::admit_wake(db,caller,&run,text(first,"delivery_id"))
                        && error.reason()!="wake_limit" {
                        return Err(error)
                    }
                }
                let batch=Json::List(rows.into_iter().map(Json::Map).collect());
                save_request(db,&caller.run_id,request,"message.check",&payload,&batch)?;
                Ok(Some(view(&batch)?))
            })?;
            if let Some(batch) = found {
                return Ok(batch);
            }
            guard = signal
                .wait_timeout(guard, deadline.saturating_duration_since(Instant::now()))
                .map_err(|_| conflict("mailbox_unavailable"))?
                .0;
        }
    }
}

impl<'a> Run<'a> {
    pub fn check(&self, request: &str, timeout: Duration) -> Result<Value> {
        self.owner.batch(&self.caller, request, timeout)
    }
    pub fn dispatch(&self, task: &str, workspace: &Path, request: &str) -> Result<Reservation> {
        self.dispatch_with(task, workspace, request, None, &Value::Null)
    }
    pub fn dispatch_with(
        &self,
        task: &str,
        workspace: &Path,
        request: &str,
        reuse: Option<&str>,
        launch: &Value,
    ) -> Result<Reservation> {
        let path = workspace.canonicalize()?;
        if !path.is_dir() || workspace.is_symlink() {
            return Err(value("invalid_workspace"));
        }
        let path = path.to_str().ok_or_else(|| value("invalid_workspace"))?;
        let id = match reuse {
            Some(id) => id.to_owned(),
            None => new_id("worker")?,
        };
        self.store().reserve_target(
            &self.caller,
            task,
            &id,
            request,
            Some(path),
            Some(launch),
            reuse.is_some(),
        )
    }
    pub fn launch(&self, r: &Reservation) -> Result<Worker<'a>> {
        let mut live = self
            .owner
            .executing
            .lock()
            .map_err(|_| conflict("executor_unavailable"))?;
        self.owner.require_running_owner()?;
        let worker = self.inspect("worker", &r.worker_id)?;
        let workspace = worker["workspace"]
            .as_str()
            .ok_or_else(|| value("invalid_workspace"))?
            .to_string();
        let root = Path::new(&workspace);
        let identity: Value = serde_json::from_str(
            worker["identity"]
                .as_str()
                .ok_or_else(|| value("invalid_workspace"))?,
        )
        .map_err(|_| value("invalid_workspace"))?;
        verify_workspace(root, &identity)?;
        let attempt = self.inspect("attempt", &r.attempt_id)?;
        let task_id = attempt["task_id"]
            .as_str()
            .ok_or_else(|| value("invalid_task"))?;
        let task = self.inspect("task", task_id)?;
        let changing = task["spec"]["role"] == "worker";
        let revision = outputs::git(root, &["rev-parse", "HEAD"])
            .ok()
            .and_then(|s| String::from_utf8(s).ok())
            .map(|s| s.trim().to_owned());
        if changing {
            let git = root.join(".git");
            if revision.is_none()
                || !git.is_file()
                || !outputs::git(root, &["status", "--porcelain"])?.is_empty()
            {
                return Err(denied("isolated_clean_worktree_required"));
            }
        }
        let base = revision.unwrap_or_else(|| "local".into());
        let capability = token()?;
        let caller=self.store().transaction(|db|{
            let run=authorize(db,&self.caller)?;
            if text(&run,"state")!="running"{return Err(denied("run_not_running"))}
            let attempt=owned(db,"attempt",&r.attempt_id,self.id())?;
            if text(&attempt,"worker_id")!=r.worker_id||text(&attempt,"state")!="reserved" {return Err(conflict("attempt_already_claimed"))}
            let spec=owned(db,"task",task_id,self.id())?;
            super::gates::guard(db,&run,&spec)?;
            let matches=db.execute("UPDATE deliveries SET acknowledged_at=unixepoch() WHERE id=? AND recipient_id=? AND kind='input' AND acknowledged_at IS NULL",params![r.delivery_id,r.attempt_id])?;
            if matches!=1{return Err(conflict("delivery_unavailable"))}
            let input=json!({"repository":workspace,"base":base,"files":[]}).to_string();
            db.execute("INSERT OR IGNORE INTO task_inputs VALUES (?,?,?,'ready',?)",params![task_id,int(&spec,"revision"),digest(&input),input])?;
            let pinned:String=db.query_row("SELECT body FROM task_inputs WHERE task_id=? AND revision=?",params![task_id,int(&spec,"revision")],|r|r.get(0))?;
            if pinned!=input{return Err(conflict("input_changed"))}
            db.execute("UPDATE workers SET state='active',host_epoch=host_epoch+1,session_id=?,shutdown_confirmed=0 WHERE id=?",params![r.attempt_id,r.worker_id])?;
            let epoch=int(&get_row(db,"worker",&r.worker_id)?,"host_epoch");
            db.execute("UPDATE attempts SET dispatch_authorized=1,input_accepted=1,input_started=1,state='active',capability_hash=?,host_epoch=? WHERE id=?",params![digest(&capability),epoch,r.attempt_id])?;
            db.execute("INSERT INTO native_sessions(attempt_id,owner_epoch,started,delivery_id,state) VALUES (?,?,unixepoch(),?,'active')",params![r.attempt_id,self.caller.epoch,r.delivery_id])?;
            Ok(Caller{run_id:self.id().into(),session_id:r.worker_id.clone(),epoch,role:"worker",attempt_id:Some(r.attempt_id.clone()),capability})
        })?;
        let cancelled = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        live.insert(r.worker_id.clone(), cancelled.clone());
        Ok(Worker {
            host: self.owner,
            caller,
            workspace,
            base,
            identity,
            read_grant: std::sync::atomic::AtomicBool::new(false),
            cancelled,
        })
    }
    pub(super) fn disposition(&self, worker: &str, action: &str, request: &str) -> Result<Value> {
        let live = self
            .owner
            .executing
            .lock()
            .map_err(|_| conflict("executor_unavailable"))?;
        self.store().transaction(|db|{
            authorize(db,&self.caller)?;
            let payload=Json::map([("id",Json::text(worker)),("action",Json::text(action))]);
            if let Some(saved)=existing_request(db,self.id(),request,"worker.disposition",&payload)?{return view(&saved)}
            let row=owned(db,"worker",worker,self.id())?;
            let state=text(&row,"state");
            let active=query(db,"SELECT attempt_id FROM ownership WHERE resource_kind='worker' AND resource_id=?",&[&worker])?;
            if text(&row,"disposition")=="released"{return Err(conflict("worker_released"))}
            if live.contains_key(worker) && active.is_empty(){return Err(conflict("worker_busy"))}
            if matches!(action,"stopped"|"abandoned") && let Some(flag)=live.get(worker) {
                flag.store(true,std::sync::atomic::Ordering::Release);
            }
            if action=="stopped" && live.contains_key(worker) && !active.is_empty() {
                db.execute("UPDATE workers SET state='stopping' WHERE id=?",[worker])?;
                db.execute("UPDATE attempts SET capability_hash=NULL WHERE worker_id=? AND state IN ('active','waiting_reply','waiting_approval','reported')",[worker])?;
                let receipt=Json::map([("worker_id",Json::text(worker)),("state",Json::text("stopping"))]);
                save_request(db,self.id(),request,"worker.disposition",&payload,&receipt)?;
                return view(&receipt)
            }
            if matches!(action,"stopped"|"abandoned"){
                let target=if action=="stopped"{"stopped"}else{"outcome_unknown"};
                for lease in &active{
                    let id=text(lease,"attempt_id");
                    db.execute("UPDATE reports SET state='invalidated' WHERE attempt_id=? AND state='candidate'",[id])?;
                    super::messages::return_guidance(db,self.id(),id)?;
                    db.execute("UPDATE attempts SET state=?,capability_hash=NULL WHERE id=?",params![target,id])?;
                    db.execute("UPDATE native_sessions SET state=? WHERE attempt_id=?",params![target,id])?;
                    if action=="stopped"{
                        db.execute("UPDATE tasks SET state='blocked',active_attempt_id=NULL WHERE active_attempt_id=?",[id])?;
                        db.execute("DELETE FROM ownership WHERE attempt_id=?",[id])?;
                    }
                }
                if action=="stopped" {
                    confirm_stop(db,self.id(),worker)?;
                }
                db.execute("UPDATE workers SET state=?,shutdown_confirmed=?,disposition=? WHERE id=?",params![target,action=="stopped",action,worker])?;
            } else {
                if live.contains_key(worker)||!active.is_empty()||!matches!(state,"idle"|"stopped"|"unstarted"){return Err(conflict("worker_busy"))}
                db.execute("UPDATE workers SET disposition=?,shutdown_confirmed=1 WHERE id=?",params![action,worker])?;
            }
            let receipt=Json::map([("worker_id",Json::text(worker)),("disposition",Json::text(action))]);
            save_request(db,self.id(),request,"worker.disposition",&payload,&receipt)?;
            view(&receipt)
        })
    }
}

impl Worker<'_> {
    pub fn cancellation(&self) -> &std::sync::atomic::AtomicBool {
        &self.cancelled
    }
    pub fn attempt(&self) -> &str {
        self.caller.attempt_id.as_deref().unwrap()
    }
    pub fn workspace(&self) -> &Path {
        Path::new(&self.workspace)
    }
    pub fn status(&self) -> Result<Value> {
        self.host.require_running_owner()?;
        let db = self.host.store.connection()?;
        let run = authorize_any(&db, &self.caller)?;
        if text(&run, "state") != "running" {
            return Err(denied("run_not_running"));
        }
        let elapsed:i64=db.query_row("SELECT elapsed+max(0,unixepoch()-started) FROM native_sessions WHERE attempt_id=? AND owner_epoch=?",params![self.attempt(),int(&run,"epoch")],|r|r.get(0))?;
        let bounds: Envelope =
            serde_json::from_str(text(&run, "envelope")).map_err(|_| value("invalid_bound"))?;
        let attempt = get_row(&db, "attempt", self.attempt())?;
        if elapsed >= bounds.active_timeout_seconds && text(&attempt, "state") != "waiting_approval"
        {
            return Err(denied("attempt_expired"));
        }
        public(attempt)
    }
    pub fn ask(&self, body: &str, request: &str) -> Result<String> {
        self.status()?;
        let id = self.host.store.ask(&self.caller, request, body)?;
        self.host.notify();
        Ok(id)
    }
    pub fn check(&self, request: &str, timeout: Duration) -> Result<Value> {
        self.status()?;
        self.host.batch(&self.caller, request, timeout)
    }
    pub fn acknowledge(&self, message: &str, reason: &str) -> Result<()> {
        self.status()?;
        let decision = self.host.store.process(&self.caller, message, reason)?;
        self.host.store.ack(&self.caller, &[message], &[&decision])
    }
    pub fn report(self, summary: &str, files: &[String], request: &str) -> Result<String> {
        let result = self.submit(summary, files, request);
        if let Err(err) = &result {
            self.settle_failure(err.reason())?;
        }
        result
    }

    fn submit(&self, summary: &str, files: &[String], request: &str) -> Result<String> {
        let status = self.status()?;
        let store = &self.host.store;
        let task = store.read(
            "task",
            status["task_id"]
                .as_str()
                .ok_or_else(|| value("invalid_task"))?,
        )?;
        if !files.is_empty()
            && super::reports::decoded(&task, "spec")?
                .get("role")
                .and_then(Json::as_str)
                != Some("worker")
        {
            return Err(denied("reader_cannot_write"));
        }
        let body = json!({"summary":summary,"outcome":"succeeded","workspace":self.workspace,"base":self.base,"output_revision":self.base,"changed_files":files,"checks":[],"blockers":[],"artifacts":[],"uncertainty":[]});
        let id = store.submit_report(
            &self.caller,
            request,
            &super::native::data(&body)?,
            status["watermark"]
                .as_i64()
                .ok_or_else(|| value("invalid_watermark"))?,
        )?;
        let manifest = store.snapshot_output(&self.caller, &self.caller.session_id)?;
        let _live = self
            .host
            .executing
            .lock()
            .map_err(|_| conflict("executor_unavailable"))?;
        self.status()?;
        store.finalize_report(&id, true, &manifest)?;
        store.transaction(|db|{
            db.execute("UPDATE native_sessions SET state='reported',elapsed=elapsed+max(0,unixepoch()-started) WHERE attempt_id=?",[self.attempt()])?;
            db.execute("UPDATE attempts SET active_seconds=(SELECT elapsed FROM native_sessions WHERE attempt_id=?),capability_hash=NULL WHERE id=?",params![self.attempt(),self.attempt()])?;
            Ok(())
        })?;
        self.host.notify();
        Ok(id)
    }
}

impl Drop for Worker<'_> {
    fn drop(&mut self) {
        if let Ok(mut live) = self.host.executing.lock() {
            live.remove(&self.caller.session_id);
        }
        self.host.notify();
    }
}

impl Worker<'_> {
    /// Wait only on a grant bound to the current attempt and the exact input.
    pub fn approve(&self, name: &str, args: &Value, id: &str, effects: &[&str]) -> Result<bool> {
        use super::approvals::{ApprovalRequest, ApprovalResponse, WorkerApprovalBroker};
        self.status()?;
        let broker = WorkerApprovalBroker::new(&self.host.store, || self.caller.clone(), |_| true);
        let call = broker.bind_call(name, &super::native::data(args)?, id, effects, None)?;
        let fingerprint = call
            .get("argument_fingerprint")
            .and_then(Json::as_str)
            .ok_or_else(|| value("invalid_fingerprint"))?;
        let request = ApprovalRequest {
            tool_name: name,
            argument_fingerprint: fingerprint,
            effects,
            safe_context: super::native::data(args)?,
        };
        let started = Instant::now();
        let result = broker.request(Some(&call), &request, || {
            started.elapsed() > Duration::from_secs(300) || self.status().is_err()
        })?;
        self.host.store.transaction(|db| {
            authorize_any(db, &self.caller)?;
            db.execute(
                "UPDATE native_sessions SET started=started+? WHERE attempt_id=?",
                params![started.elapsed().as_secs() as i64, self.attempt()],
            )?;
            Ok(())
        })?;
        let granted = result == ApprovalResponse::Once;
        if granted
            && name == "read"
            && effects == ["read"]
            && args == &json!({"path":self.identity["input"]})
        {
            self.read_grant
                .store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(granted)
    }
    pub fn read(&self, path: &str) -> Result<String> {
        self.status()?;
        verify_workspace(self.workspace(), &self.identity)?;
        if let Some(selected) = self.identity["input"].as_str()
            && selected != path
        {
            return Err(denied("unselected_input"));
        }
        if self.identity["item_scope"] == true && self.identity["input"].is_null() {
            return Err(denied("unselected_input"));
        }
        if self.identity["input"].is_string()
            && self.identity["input_digest"].is_null()
            && !self
                .read_grant
                .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return Err(denied("read_approval_required"));
        }
        let bytes = outputs::selected_bytes(self.workspace(), path)?
            .ok_or_else(|| value("file_missing"))?;
        if bytes.len() > 32768 {
            return Err(value("input_too_large"));
        }
        if let Some(hash) = self.identity["input_digest"].as_str()
            && hash != super::reports::sha(&bytes)
        {
            return Err(conflict("input_changed"));
        }
        verify_workspace(self.workspace(), &self.identity)?;
        let text = String::from_utf8(bytes).map_err(|_| value("text_required"))?;
        self.status()?;
        Ok(text)
    }
    /// Stage new files only inside the admitted clean worktree. A pre-existing
    /// file must be reviewed by its owner and is never truncated here.
    pub fn stage(&self, name: &str, contents: &str) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let status = self.status()?;
        let task = self.host.store.read(
            "task",
            status["task_id"]
                .as_str()
                .ok_or_else(|| value("invalid_task"))?,
        )?;
        if super::reports::decoded(&task, "spec")?
            .get("role")
            .and_then(Json::as_str)
            != Some("worker")
        {
            return Err(denied("reader_cannot_write"));
        }
        verify_workspace(self.workspace(), &self.identity)?;
        if self.identity["item_scope"] == true && self.identity["output"].is_null() {
            return Err(denied("unselected_output"));
        }
        if let Some(selected) = self.identity["output"].as_str()
            && selected != name
        {
            return Err(denied("unselected_output"));
        }
        let target = outputs::selected_path(self.workspace(), name)?;
        if target.parent() != Some(self.workspace()) || contents.len() > 65536 {
            return Err(value("invalid_output"));
        }
        if !self.approve(
            "write",
            &json!({"path":name,"sha256":digest(contents)}),
            "write",
            &["write"],
        )? {
            return Err(denied("write_denied"));
        }
        self.status()?;
        verify_workspace(self.workspace(), &self.identity)?;
        let _live = self
            .host
            .executing
            .lock()
            .map_err(|_| conflict("executor_unavailable"))?;
        self.status()?;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&target)?;
        file.write_all(contents.as_bytes())?;
        file.sync_all()?;
        std::fs::File::open(self.workspace())?.sync_all()?;
        Ok(())
    }
    pub fn fail(self, reason: &str) -> Result<()> {
        self.settle_failure(reason)
    }
    fn settle_failure(&self, reason: &str) -> Result<()> {
        require_text(reason, 1024)?;
        self.host.store.transaction(|db|{
            let attempt=get_row(db,"attempt",self.attempt())?;
            let worker=get_row(db,"worker",&self.caller.session_id)?;
            if !matches!(text(&attempt,"state"),"active"|"waiting_reply"|"waiting_approval"|"reported"){return Err(conflict("attempt_settled"))}
            db.execute("UPDATE reports SET state='invalidated' WHERE attempt_id=? AND state='candidate'",[self.attempt()])?;
            super::messages::return_guidance(db,&self.caller.run_id,self.attempt())?;
            let stopped=text(&worker,"state")=="stopping";
            let state=if stopped{"stopped"}else{"failed"};
            if stopped {
                confirm_stop(db,&self.caller.run_id,&self.caller.session_id)?;
            }
            db.execute("UPDATE attempts SET state=?,capability_hash=NULL WHERE id=?",params![state,self.attempt()])?;
            db.execute("UPDATE native_sessions SET state=?,elapsed=elapsed+max(0,unixepoch()-started) WHERE attempt_id=?",params![state,self.attempt()])?;
            db.execute("UPDATE tasks SET state='blocked',active_attempt_id=NULL WHERE active_attempt_id=?",[self.attempt()])?;
            db.execute("UPDATE workers SET state='idle',shutdown_confirmed=1,snapshot=?,disposition=? WHERE id=?",params![json!({"reason":reason}).to_string(),stopped.then_some("stopped"),self.caller.session_id])?;
            db.execute("DELETE FROM ownership WHERE attempt_id=?",[self.attempt()])?;
            db.execute("UPDATE approvals SET state='cancelled' WHERE attempt_id=? AND state='pending'",[self.attempt()])?;
            db.execute("UPDATE questions SET state='cancelled' WHERE attempt_id=? AND state='pending'",[self.attempt()])?;
            Ok(())
        })
    }
}
