//! Immutable output snapshots, review leases and journaled integration.
//! Mirrors outputs.py and the file selection checks in workspaces.py.
#![cfg(unix)]
use super::{
    pyjson::{self, Json},
    reports::{decoded, replace, sha},
    store::{
        Caller, Result, Row, Store, absolute, authorize, authorize_any, conflict, denied, encode,
        int, new_id, owned, query, text, value,
    },
};
use rusqlite::{Connection, params};
use rustix::fs::{Mode, OFlags};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{Read, Seek},
    os::unix::fs::MetadataExt,
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

fn field<'a>(v: &'a Json, key: &str) -> Result<&'a Json> {
    v.get(key).ok_or_else(|| value("invalid_output_manifest"))
}
fn string<'a>(v: &'a Json, key: &str) -> Result<&'a str> {
    field(v, key)?
        .as_str()
        .ok_or_else(|| value("invalid_output_manifest"))
}
fn list<'a>(v: &'a Json, key: &str) -> Result<&'a [Json]> {
    match field(v, key)? {
        Json::List(items) => Ok(items),
        _ => Err(value("invalid_output_manifest")),
    }
}
fn path_str(path: &Path) -> Result<&str> {
    path.to_str().ok_or_else(|| value("invalid_workspace"))
}

// A missing or replaced guard is not evidence of checkout exit.
fn review_writer(root: &Path, lease: &str, create: bool) -> Result<(File, String)> {
    use std::os::unix::fs::OpenOptionsExt;
    let unresolved = || conflict("review_unresolved");
    if !lease.strip_prefix("review_").is_some_and(|id| {
        id.len() == 24 && id.bytes().all(|b| b.is_ascii_hexdigit())
    }) {
        return Err(unresolved());
    }
    let path = root.join(format!("{lease}.writer"));
    if create {
        File::options().write(true).create_new(true).mode(0o600).open(&path)?;
    }
    let file = File::options().read(true)
        .custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits() as i32)
        .open(path).map_err(|_| unresolved())?;
    let meta = file.metadata()?;
    if !meta.is_file() || meta.nlink() != 1 || meta.mode() & 0o077 != 0
        || meta.uid() != root.metadata()?.uid() {
        return Err(unresolved());
    }
    file.try_lock().map_err(|_| unresolved())?;
    Ok((file, format!("{}:{}", meta.dev(), meta.ino())))
}

// Spool stdout to an anonymous file so a full pipe cannot block the child
// while the parent waits for exit or enforces the reference's 30 s deadline.
fn run_git(root: &Path, args: &[&str]) -> Result<Option<Vec<u8>>> {
    run_git_with_writer(root, args, None)
}

fn run_git_with_writer(root: &Path, args: &[&str], writer: Option<&File>) -> Result<Option<Vec<u8>>> {
    // Git can outlive its supervisor. Keep the same locked open file
    // description on stderr across exec, without storing Git diagnostics.
    let stderr = match writer {
        Some(file) => Stdio::from(file.try_clone()?),
        None => Stdio::null(),
    };
    let mut output = tempfile::tempfile()?;
    let mut child = Command::new("git")
        .args(["-c", "core.hooksPath=/dev/null", "-C"])
        .arg(root)
        .args(args)
        .stdin(Stdio::null())
        .stderr(stderr)
        .stdout(output.try_clone()?)
        .spawn()
        .map_err(|_| value("workspace_git_failed"))?;
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                return Ok(None);
            }
            break;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return Err(value("workspace_git_failed"));
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    output.rewind()?;
    let mut bytes = Vec::new();
    output.read_to_end(&mut bytes)?;
    Ok(Some(bytes))
}
pub(super) fn git(root: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run_git(root, args)?.ok_or_else(|| value("workspace_git_failed"))
}

pub(super) fn selected_path(root: &Path, name: &str) -> Result<PathBuf> {
    let path = Path::new(name);
    if name.is_empty()
        || name.contains('\\')
        || path.is_absolute()
        || path.components().any(|c| {
            c == Component::ParentDir
                || matches!(
                    c.as_os_str().to_str(),
                    Some(".git" | ".waing" | ".agents" | ".ssh" | ".aws")
                )
        })
        || path.file_name().and_then(|n| n.to_str()).is_none_or(|n| {
            n.starts_with(".env")
                || matches!(n, "credentials" | "auth.json" | "id_rsa" | "id_ed25519")
        })
        || path.extension().is_some_and(|e| {
            ["pem", "key", "p12"]
                .iter()
                .any(|ext| e.eq_ignore_ascii_case(ext))
        })
    {
        return Err(value("unsafe_input"));
    }
    let target = root.join(path);
    if target
        .ancestors()
        .take_while(|p| *p != root)
        .any(|p| p.is_symlink())
    {
        return Err(value("unsafe_input"));
    }
    Ok(target)
}

#[derive(PartialEq)]
struct State {
    hash: Json,
    mode: Json,
}
impl State {
    fn absent() -> Self {
        Self {
            hash: Json::Null,
            mode: Json::Null,
        }
    }
    fn present(data: &[u8], executable: bool) -> Self {
        Self {
            hash: Json::Text(sha(data)),
            mode: Json::int(if executable { 0o755 } else { 0o644 }),
        }
    }
}

pub(super) fn selected_bytes(root: &Path, name: &str) -> Result<Option<Vec<u8>>> {
    let path = selected_path(root, name)?;
    let file = match rustix::fs::open(
        &path,
        OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
        Mode::empty(),
    ) {
        Ok(fd) => File::from(fd),
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(_) => return Err(value("unsafe_input")),
    };
    let meta = file.metadata()?;
    const LIMIT: u64 = 8 * 1024 * 1024;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(value("unsafe_input"));
    }
    let mut data = Vec::new();
    file.take(LIMIT + 1).read_to_end(&mut data)?;
    if data.len() as u64 > LIMIT {
        return Err(value("unsafe_input"));
    }
    Ok(Some(data))
}

fn file_state(root: &Path, name: &str) -> Result<(Option<Vec<u8>>, State)> {
    let Some(data) = selected_bytes(root, name)? else {
        return Ok((None, State::absent()));
    };
    let executable = root.join(name).metadata()?.mode() & 0o111 != 0;
    let state = State::present(&data, executable);
    Ok((Some(data), state))
}

fn base_state(root: &Path, base: &str, name: &str) -> Result<State> {
    let listing = git(root, &["ls-tree", "-z", base, "--", name])?;
    if listing.is_empty() {
        return Ok(State::absent());
    }
    let header = listing.split(|b| *b == b'\t').next().unwrap_or_default();
    let fields = std::str::from_utf8(header)
        .map_err(|_| value("unsafe_input"))?
        .split_ascii_whitespace()
        .collect::<Vec<_>>();
    let [mode @ ("100644" | "100755"), "blob", blob] = fields.as_slice() else {
        return Err(value("unsafe_input"));
    };
    let data = git(root, &["cat-file", "blob", blob])?;
    Ok(State::present(&data, *mode == "100755"))
}

fn inputs(db: &Connection, attempt: &Row) -> Result<Option<Row>> {
    Ok(query(
        db,
        "SELECT body FROM task_inputs WHERE task_id=? AND revision<=? AND \
                state='ready' ORDER BY revision DESC LIMIT 1",
        &[&text(attempt, "task_id"), &int(attempt, "task_revision")],
    )?
    .pop())
}

fn baseline(root: &Path, task: &Row, body: &Json, inputs: Option<Row>) -> Result<Option<Json>> {
    if run_git(root, &["rev-parse", "--show-toplevel"])?.is_none() {
        if string(&decoded(task, "spec")?, "role")? != "reader"
            || !list(body, "changed_files")?.is_empty()
        {
            return Err(conflict("git_required"));
        }
        return Ok(None);
    }
    let manifest = decoded(
        &inputs.ok_or_else(|| conflict("input_snapshot_required"))?,
        "body",
    )?;
    if field(body, "base")? != field(&manifest, "base")?
        || String::from_utf8_lossy(&git(root, &["rev-parse", "HEAD"])?).trim()
            != string(body, "output_revision")?
    {
        return Err(conflict("output_changed"));
    }
    Ok(Some(manifest))
}

impl Store {
    pub fn snapshot_output(&self, caller: &Caller, worker_id: &str) -> Result<Json> {
        let (worker, body, inputs, task) = {
            let db = self.connection()?;
            authorize_any(&db, caller)?;
            let worker = owned(&db, "worker", worker_id, &caller.run_id)?;
            if caller.role == "worker" {
                let id = caller
                    .attempt_id
                    .as_deref()
                    .ok_or_else(|| denied("wrong_worker"))?;
                if text(&owned(&db, "attempt", id, &caller.run_id)?, "worker_id") != worker_id {
                    return Err(denied("wrong_worker"));
                }
            }
            let attempt = query(
                &db,
                "SELECT * FROM attempts WHERE worker_id=? ORDER BY created_sequence \
                DESC LIMIT 1",
                &[&worker_id],
            )?
            .pop()
            .filter(|a| matches!(text(a, "state"), "reported" | "succeeded" | "failed"))
            .ok_or_else(|| conflict("worker_not_quiescent"))?;
            let report = query(
                &db,
                "SELECT * FROM reports WHERE attempt_id=?",
                &[&text(&attempt, "id")],
            )?
            .pop()
            .ok_or_else(|| conflict("report_required"))?;
            let body = decoded(&report, "body")?;
            let inputs = inputs(&db, &attempt)?;
            let task = owned(&db, "task", text(&attempt, "task_id"), &caller.run_id)?;
            (worker, body, inputs, task)
        };
        let root = Path::new(text(&worker, "workspace"));
        if string(&decoded(&task, "spec")?, "role")? == "reader"
            && list(&body, "changed_files")?.is_empty()
            && !text(&worker, "identity").is_empty()
            && decoded(&worker, "identity")?.get("directory").is_some()
        {
            return Ok(Json::map([
                ("base", field(&body, "base")?.clone()),
                ("files", Json::List(vec![])),
            ]));
        }
        let Some(manifest) = baseline(root, &task, &body, inputs)? else {
            return Ok(Json::map([
                ("base", field(&body, "base")?.clone()),
                ("files", Json::List(vec![])),
            ]));
        };
        let base = string(&manifest, "base")?;
        let mut names = BTreeSet::new();
        for bytes in [
            git(
                root,
                &["diff", "--no-renames", "--name-only", "-z", base, "--"],
            )?,
            git(root, &["ls-files", "--others", "--exclude-standard", "-z"])?,
        ] {
            for raw in bytes.split(|b| *b == 0).filter(|s| !s.is_empty()) {
                names.insert(
                    std::str::from_utf8(raw)
                        .map_err(|_| value("unsafe_input"))?
                        .to_owned(),
                );
            }
        }
        let mut selected = BTreeMap::new();
        for item in list(&manifest, "files")? {
            let name = string(item, "path")?;
            selected.insert(name, item);
            names.insert(name.to_owned());
        }
        if names.len() > 1024 {
            return Err(conflict("output_too_large"));
        }
        let artifacts = self.artifacts()?;
        let mut files = Vec::new();
        for name in names {
            let (content, state) = file_state(root, &name)?;
            let mut prior = base_state(root, base, &name)?;
            if let Some(item) = selected.get(name.as_str()) {
                prior.hash = field(item, "sha256")?.clone();
                if let Some(mode) = item.get("mode") {
                    prior.mode = mode.clone()
                }
            }
            if state == prior {
                continue;
            }
            let artifact = match &content {
                Some(data) => field(&artifacts.publish(data)?, "id")?.clone(),
                None => Json::Null,
            };
            files.push(Json::map([
                ("path", Json::text(&name)),
                ("sha256", state.hash.clone()),
                ("mode", state.mode.clone()),
                ("base_sha256", prior.hash),
                ("base_mode", prior.mode),
                (
                    "byte_length",
                    Json::int(content.as_ref().map_or(0, Vec::len) as i64),
                ),
                ("artifact_id", artifact),
            ]));
            if file_state(root, &name)?.1 != state {
                return Err(conflict("output_changed"));
            }
        }
        let reported: BTreeSet<_> = list(&body, "changed_files")?
            .iter()
            .filter_map(Json::as_str)
            .collect();
        let actual = files
            .iter()
            .map(|item| string(item, "path"))
            .collect::<Result<BTreeSet<_>>>()?;
        if actual != reported {
            return Err(conflict("changed_files_mismatch"));
        }
        Ok(Json::map([
            ("base", Json::text(base)),
            ("files", Json::List(files)),
        ]))
    }

    pub fn acquire_review(&self, caller: &Caller, worker_id: &str, id: &str) -> Result<String> {
        self.transaction(|db| {
            authorize(db, caller)?;
            let worker = owned(db, "worker", worker_id, &caller.run_id)?;
            let report = owned(db, "report", id, &caller.run_id)?;
            let attempt = owned(db, "attempt", text(&report, "attempt_id"), &caller.run_id)?;
            if text(&report, "state") != "finalized"
                || text(&attempt, "worker_id") != worker_id
                || text(&worker, "state") != "idle"
            {
                return Err(conflict("worker_not_quiescent"));
            }
            let lease = new_id("review")?;
            db.execute(
                "INSERT INTO workspace_leases VALUES (?,?,?,?,?,?)",
                params![
                    lease,
                    caller.run_id,
                    worker_id,
                    id,
                    text(&worker, "workspace"),
                    "review"
                ],
            )?;
            Ok(lease)
        })
    }

    pub fn release_review(&self, caller: &Caller, lease: &str) -> Result<()> {
        self.release_review_once(caller, lease, None)
    }

    pub(super) fn release_review_once(
        &self,
        caller: &Caller,
        lease: &str,
        request: Option<&str>,
    ) -> Result<()> {
        let mut writer_guard = None;
        self.transaction(|db| {
            authorize(db, caller)?;
            let row = query(
                db,
                "SELECT * FROM workspace_leases WHERE id=? AND run_id=?",
                &[&lease, &caller.run_id],
            )?
            .pop();
            let row = row.filter(|r| text(r, "kind") == "review")
                .ok_or_else(|| denied("review_not_owned"))?;
            // Only native release holds the supervisor's exclusive process lease
            // and decision lock. The private checkout is never an integration target.
            let pending = query(db,
                "SELECT request_id,receipt_json FROM requests WHERE run_id=? AND operation='report.review'
                 AND json_extract(receipt_json,'$.lease_id')=? AND json_extract(receipt_json,'$.state')='pending'",
                &[&caller.run_id, &lease])?;
            if let Some(original) = pending.first() {
                let private = self.root().join("workspaces").join(lease);
                let path = path_str(&private)?;
                let report = text(&row, "report_id");
                let mut receipt = decoded(original, "receipt_json")?;
                let payload = Json::map([("report", Json::text(report))]);
                let key = text(original, "request_id");
                if request.is_none() || pending.len()!=1 || !lease.starts_with("review_")
                    || text(&row, "workspace") != path || string(&receipt,"path")? != path
                    || string(&receipt,"report_id")? != report
                    || super::store::existing_request(db,&caller.run_id,key,"report.review",&payload)?.is_none()
                {
                    return Err(conflict("review_unresolved"));
                }
                let (guard, identity) = review_writer(self.root(), lease, false)?;
                if receipt.get("writer").and_then(Json::as_str) != Some(identity.as_str()) {
                    return Err(conflict("review_unresolved"));
                }
                writer_guard = Some(guard);
                // Retire only the unfinished scratch reservation. Retain the
                // original receipt and files, even if publication had completed.
                if db.execute("DELETE FROM integrations WHERE run_id=? AND id=? AND target=?
                    AND state IN ('preparing','unsettled') AND body=(
                        SELECT output_manifest FROM reports WHERE run_id=? AND id=?)",
                    params![caller.run_id,lease,path,caller.run_id,report])? != 1 {
                    return Err(conflict("review_unresolved"));
                }
                let Json::Map(ref mut fields) = receipt else {return Err(conflict("review_unresolved"))};
                pyjson::set(fields,"state",Json::text("abandoned"));
                db.execute("UPDATE requests SET receipt_json=? WHERE run_id=? AND request_id=?",
                    params![encode(&receipt)?,caller.run_id,key])?;
            } else if !query(db,
                "SELECT 1 FROM integrations WHERE id=? AND run_id=? AND state!='applied'",
                &[&lease,&caller.run_id])?.is_empty() {
                // Missing evidence must not turn an incomplete reservation
                // into an ordinary release and orphan the remaining work.
                return Err(conflict("review_unresolved"));
            }
            db.execute("DELETE FROM workspace_leases WHERE id=?", [lease])?;
            if let Some(request) = request {
                let receipt = Json::map([("released", Json::text(lease))]);
                super::store::save_request(
                    db,
                    &caller.run_id,
                    request,
                    "report.release",
                    &Json::text(lease),
                    &receipt,
                )?;
            }
            Ok(())
        })?;
        if writer_guard.is_some() {
            let _ = fs::remove_file(self.root().join(format!("{lease}.writer")));
        }
        Ok(())
    }

    pub fn verify_report_output(&self, worker: &Row, manifest: &Json) -> Result<()> {
        let root = Path::new(text(worker, "workspace"));
        for file in list(manifest, "files")? {
            let state = file_state(root, string(file, "path")?)?.1;
            if &state.hash != field(file, "sha256")? || &state.mode != field(file, "mode")? {
                return Err(conflict("output_changed"));
            }
            if field(file, "artifact_id")? != &Json::Null {
                self.artifacts()?
                    .read(string(file, "artifact_id")?, None, 1)?;
            }
        }
        Ok(())
    }

    pub fn accept_report(
        &self,
        caller: &Caller,
        task: &str,
        report: &str,
        digest: &str,
    ) -> Result<()> {
        self.accept_once(caller, task, report, digest, None)
    }

    pub(super) fn accept_once(
        &self,
        caller: &Caller,
        task: &str,
        report: &str,
        digest: &str,
        request: Option<&str>,
    ) -> Result<()> {
        self.accept_with_receipt(caller, task, report, digest, request, |worker, manifest| {
            self.verify_report_output(worker, manifest)?;
            self.snapshot_output(caller, text(worker, "id"))
        })
    }

    pub fn review_snapshot(&self, caller: &Caller, report_id: &str) -> Result<Json> {
        self.review_once(caller, report_id, None)
    }

    pub(super) fn review_once(
        &self,
        caller: &Caller,
        report_id: &str,
        request: Option<&str>,
    ) -> Result<Json> {
        let payload = Json::map([("report", Json::text(report_id))]);
        let (lease, target, manifest, report, writer) = self.transaction(|db| {
            authorize(db, caller)?;
            let report = owned(db, "report", report_id, &caller.run_id)?;
            let attempt = owned(db, "attempt", text(&report, "attempt_id"), &caller.run_id)?;
            if text(&report, "state") != "finalized" {
                return Err(conflict("finalized_report_required"));
            }
            let inputs =
                inputs(db, &attempt)?.ok_or_else(|| conflict("input_snapshot_required"))?;
            let manifest = decoded(&inputs, "body")?;
            if request.is_some() {
                let base = string(&manifest, "base")?;
                if base == "local" {
                    return Err(conflict("git_snapshot_required"));
                }
                let root = Path::new(string(&manifest, "repository")?);
                git(
                    root,
                    &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
                )?;
                self.prepare_output(root, &decoded(&report, "output_manifest")?, false)?;
            }
            let lease = new_id("review")?;
            let target = self.root().join("workspaces").join(&lease);
            reserve(
                db,
                caller,
                &lease,
                report_id,
                &target,
                "review",
                text(&report, "output_manifest"),
            )?;
            let mut writer = None;
            if let Some(request) = request {
                let (guard, identity) = review_writer(self.root(), &lease, true)?;
                writer = Some(guard);
                let pending = Json::map([
                    ("lease_id", Json::text(&lease)),
                    ("path", Json::text(path_str(&target)?)),
                    ("report_id", Json::text(report_id)),
                    ("writer", Json::Text(identity)),
                    ("state", Json::text("pending")),
                ]);
                super::store::save_request(
                    db,
                    &caller.run_id,
                    request,
                    "report.review",
                    &payload,
                    &pending,
                )?;
            }
            Ok((lease, target, manifest, report, writer))
        })?;
        self.workspace_operation(&caller.run_id, &lease, || {
            let base = string(&manifest, "base")?;
            run_git_with_writer(
                Path::new(string(&manifest, "repository")?),
                &["worktree", "add", "--detach", path_str(&target)?, base],
                writer.as_ref(),
            )?.ok_or_else(|| value("workspace_git_failed"))?;
            let mut files = Vec::new();
            for item in list(&manifest, "files")? {
                let prior = base_state(&target, base, string(item, "path")?)?;
                let Json::Map(mut file) = item.clone() else {
                    return Err(value("invalid_output_manifest"));
                };
                pyjson::set(&mut file, "base_sha256", prior.hash);
                pyjson::set(&mut file, "base_mode", prior.mode);
                files.push(Json::Map(file));
            }
            self.apply_output(
                &target,
                &Json::map([("base", Json::text(base)), ("files", Json::List(files))]),
            )?;
            self.apply_output(&target, &decoded(&report, "output_manifest")?)?;
            self.transaction(|db| {
                authorize(db, caller)?;
                db.execute(
                    "UPDATE integrations SET state='applied' WHERE id=?",
                    [&lease],
                )?;
                if let Some(request) = request {
                    let result = Json::map([
                        ("lease_id", Json::text(&lease)),
                        ("path", Json::text(path_str(&target)?)),
                        ("report_id", Json::text(report_id)),
                    ]);
                    db.execute(
                        "UPDATE requests SET receipt_json=? WHERE run_id=? AND request_id=?",
                        params![encode(&result)?, caller.run_id, request],
                    )?;
                }
                Ok(())
            })
        })?;
        if writer.is_some() {
            let _ = fs::remove_file(self.root().join(format!("{lease}.writer")));
        }
        Ok(Json::map([
            ("lease_id", Json::Text(lease)),
            ("path", Json::text(path_str(&target)?)),
            ("report_id", Json::text(report_id)),
        ]))
    }

    pub fn integrate(&self, caller: &Caller, id: &str, target: &Path) -> Result<Json> {
        self.integrate_once(caller, id, target, None)
    }

    pub(super) fn integrate_once(
        &self,
        caller: &Caller,
        id: &str,
        target: &Path,
        request: Option<&str>,
    ) -> Result<Json> {
        let target = absolute(target)?;
        if target.is_symlink() || !target.is_dir() {
            return Err(value("invalid_workspace"));
        }
        let path = path_str(&target)?;
        let payload = Json::map([("report", Json::text(id)), ("target", Json::text(path))]);
        let receipt = |lease: &str, state: &str| {
            Json::map([
                ("integration_id", Json::text(lease)),
                ("state", Json::text(state)),
            ])
        };
        let (lease, manifest) = self.transaction(|db| {
            let run = authorize(db, caller)?;
            if let Some(request) = request {
                if let Some(prior) = super::store::existing_request(
                    db,
                    &caller.run_id,
                    request,
                    "integrate",
                    &payload,
                )? {
                    if string(&prior, "state")? != "applied" {
                        return Err(conflict("integration_unresolved"));
                    }
                    return Ok((string(&prior, "integration_id")?.to_owned(), None));
                }
                if text(&run, "state") != "running" {
                    return Err(denied("run_not_running"));
                }
            }
            let report = owned(db, "report", id, &caller.run_id)?;
            let task = query(
                db,
                "SELECT * FROM tasks WHERE accepted_report_id=? AND \
                state='succeeded' AND run_id=?",
                &[&id, &caller.run_id],
            )?;
            if text(&report, "state") != "finalized" || task.is_empty() {
                return Err(conflict("accepted_output_required"));
            }
            if request.is_some() {
                super::gates::validate_inputs(db, &task[0])?;
            }
            if !query(
                db,
                "SELECT 1 FROM ownership WHERE resource_kind='workspace' AND resource_id=?",
                &[&path],
            )?
            .is_empty()
            {
                return Err(conflict("workspace_active"));
            }
            if !query(
                db,
                "SELECT 1 FROM workspace_leases WHERE workspace=?",
                &[&path],
            )?
            .is_empty()
            {
                return Err(conflict("workspace_review_active"));
            }
            let manifest = decoded(&report, "output_manifest")?;
            if request.is_some() {
                // A rejected preflight has no write intent to settle. Recheck
                // the same bases when applying the reserved output.
                self.prepare_output(&target, &manifest, true)?;
            }
            let lease = new_id("integration")?;
            reserve(
                db,
                caller,
                &lease,
                id,
                &target,
                "integration",
                &encode(&manifest)?,
            )?;
            if let Some(request) = request {
                let pending = Json::map([
                    ("integration_id", Json::text(&lease)),
                    ("state", Json::text("pending")),
                    ("epoch", Json::int(caller.epoch)),
                ]);
                super::store::save_request(
                    db,
                    &caller.run_id,
                    request,
                    "integrate",
                    &payload,
                    &pending,
                )?;
            }
            Ok((lease, Some(manifest)))
        })?;
        let Some(manifest) = manifest else {
            return Ok(receipt(&lease, "applied"));
        };
        self.workspace_operation(&caller.run_id, &lease, || {
            self.apply_output(&target, &manifest)?;
            self.transaction(|db| {
                authorize(db, caller)?;
                db.execute(
                    "UPDATE integrations SET state='applied' WHERE id=?",
                    [&lease],
                )?;
                if let Some(request) = request {
                    db.execute(
                        "UPDATE requests SET receipt_json=? WHERE run_id=? AND request_id=?",
                        params![encode(&receipt(&lease, "applied"))?, caller.run_id, request],
                    )?;
                }
                db.execute("DELETE FROM workspace_leases WHERE id=?", [&lease])?;
                Ok(())
            })
        })?;
        Ok(Json::map([
            ("integration_id", Json::Text(lease)),
            ("state", Json::text("applied")),
        ]))
    }

    /// A missing completion receipt can be recovered after takeover only
    /// when the entire target still matches the durable manifest. This path
    /// never applies files or guesses whether a partial write succeeded.
    pub(super) fn reconcile_integration(
        &self,
        caller: &Caller,
        original: &str,
        request: &str,
    ) -> Result<Json> {
        use super::store::{existing_request, save_request};
        let payload = Json::map([("request", Json::text(original))]);
        self.transaction(|db| {
            let run = authorize(db, caller)?;
            if let Some(saved) = existing_request(db, &caller.run_id, request, "integration.reconcile", &payload)? {
                return Ok(saved);
            }
            if text(&run,"state") != "running" {return Err(denied("run_not_running"))}
            let row = query(db, "SELECT * FROM requests WHERE run_id=? AND operation='integrate' AND request_id=?",
                &[&caller.run_id, &original])?.pop().ok_or_else(||value("receipt_unavailable"))?;
            let prior = decoded(&row,"receipt_json")?;
            let lease = string(&prior,"integration_id")?;
            let integration = query(db, "SELECT * FROM integrations WHERE run_id=? AND id=?",
                &[&caller.run_id,&lease])?.pop().ok_or_else(||conflict("integration_unresolved"))?;
            if string(&prior,"state")?=="applied" && text(&integration,"state")=="applied" {
                return Ok(prior);
            }
            if string(&prior,"state")? != "pending" || !matches!(text(&integration,"state"),"preparing"|"unsettled") ||
                prior.get("epoch").and_then(Json::as_i64).is_none_or(|epoch|epoch>=caller.epoch) {
                return Err(conflict("integration_unresolved"));
            }
            let target = text(&integration,"target");
            let active = query(db, "SELECT * FROM workspace_leases WHERE id=? AND run_id=? AND workspace=? AND kind='integration'",
                &[&lease, &caller.run_id, &target])?.pop().ok_or_else(||conflict("integration_unresolved"))?;
            let report = owned(db,"report",text(&active,"report_id"),&caller.run_id)?;
            let manifest = decoded(&integration,"body")?;
            if text(&report,"state")!="finalized" || text(&report,"output_manifest")!=text(&integration,"body") ||
                list(&manifest,"files")?.is_empty() {
                return Err(conflict("integration_unresolved"));
            }
            let root=Path::new(target);
            if root.canonicalize()? != root || !root.is_dir(){return Err(conflict("workspace_changed"))}
            self.verify_report_output(&active,&manifest)?;
            let result=Json::map([("integration_id",Json::text(lease)),("state",Json::text("applied"))]);
            db.execute("UPDATE integrations SET state='applied' WHERE id=?",[lease])?;
            db.execute("UPDATE requests SET receipt_json=? WHERE run_id=? AND request_id=?",
                params![encode(&result)?,caller.run_id,original])?;
            db.execute("DELETE FROM workspace_leases WHERE id=?",[lease])?;
            save_request(db,&caller.run_id,request,"integration.reconcile",&payload,&result)?;
            Ok(result)
        })
    }

    /// Failure never implies that files were rolled back. Release only this
    /// operation's lease, even if the coordinator has since been fenced.
    fn workspace_operation(
        &self,
        run: &str,
        lease: &str,
        work: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let result = work();
        if result.is_err() {
            self.transaction(|db| {
                db.execute(
                    "UPDATE integrations SET state='unsettled' WHERE id=? AND run_id=?",
                    [lease, run],
                )?;
                // A pending native operation keeps its lease until verified
                // readback. Legacy operations retain their previous contract.
                db.execute(
                    "DELETE FROM workspace_leases WHERE id=? AND run_id=? AND NOT EXISTS(
                       SELECT 1 FROM requests WHERE run_id=?2 AND operation IN ('integrate','report.review')
                       AND coalesce(json_extract(receipt_json,'$.integration_id'),json_extract(receipt_json,'$.lease_id'))=?1)",
                    [lease, run],
                )?;
                Ok(())
            })?;
        }
        result
    }

    /// Validate every base and every immutable artifact before the first
    /// write. Repeat the base check immediately before each replacement.
    fn prepare_output<'a>(
        &self,
        target: &Path,
        manifest: &'a Json,
        verify_base: bool,
    ) -> Result<Vec<(&'a str, &'a Json, Option<std::sync::Arc<[u8]>>)>> {
        let artifacts = self.artifacts()?;
        let mut staged = Vec::new();
        for file in list(manifest, "files")? {
            let name = string(file, "path")?;
            if verify_base {
                check_base(target, name, file)?;
            }
            let data = if field(file, "artifact_id")? == &Json::Null {
                None
            } else {
                let data = artifacts.bytes(string(file, "artifact_id")?)?;
                if field(file, "sha256")? != &Json::Text(sha(&data)) {
                    return Err(conflict("output_changed"));
                }
                Some(data)
            };
            staged.push((name, file, data));
        }
        Ok(staged)
    }

    pub(super) fn apply_output(&self, target: &Path, manifest: &Json) -> Result<()> {
        let staged = self.prepare_output(target, manifest, true)?;
        for (name, file, data) in staged {
            let path = target.join(name);
            check_base(target, name, file)?;
            if let Some(data) = data {
                let mode = field(file, "mode")?
                    .as_i64()
                    .filter(|m| matches!(m, 0o644 | 0o755))
                    .ok_or_else(|| value("unsafe_input"))?;
                replace(&path, &data, mode as u32)?;
            } else if let Err(e) = fs::remove_file(&path)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                return Err(e.into());
            }
            File::open(path.parent().ok_or_else(|| value("unsafe_input"))?)?.sync_all()?;
        }
        Ok(())
    }
}

fn check_base(target: &Path, name: &str, file: &Json) -> Result<()> {
    let state = file_state(target, name)?.1;
    if field(file, "base_sha256")? != &state.hash || field(file, "base_mode")? != &state.mode {
        return Err(conflict("base_changed"));
    }
    Ok(())
}

fn reserve(
    db: &Connection,
    caller: &Caller,
    lease: &str,
    report: &str,
    target: &Path,
    kind: &str,
    body: &str,
) -> Result<()> {
    let path = path_str(target)?;
    db.execute(
        "INSERT INTO workspace_leases VALUES (?,?,NULL,?,?,?)",
        params![lease, caller.run_id, report, path, kind],
    )?;
    db.execute(
        "INSERT INTO integrations VALUES (?,?,?,?,?)",
        params![lease, caller.run_id, path, "preparing", body],
    )?;
    Ok(())
}
