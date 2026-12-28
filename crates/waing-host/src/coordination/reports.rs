//! Candidate reports, host settlement and parent acceptance (reports.py).
//! Content-addressed artifacts are shared with output workspaces (artifacts.py).
use super::{
    messages::{decision, enqueue},
    paging::Page,
    pyjson::{self, Json},
    store::{
        Caller, Error, Result, Row, Store, absolute, authorize, authorize_any, column, conflict,
        denied, digest, encode, existing_request, get_row, int, new_id, owned, query, require_text,
        save_request, sequence, text, value,
    },
};
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

const MAX: usize = 8 * 1024 * 1024;
pub struct ArtifactStore {
    root: PathBuf,
    verified: Mutex<Option<Verified>>,
}

struct Verified {
    id: String,
    dev: u64,
    inode: u64,
    stamp: (u64, i64, i64, i64, i64),
    data: Arc<[u8]>,
}

// Decimal zero code points from the reference Python unicodedata 15.1.0.
const DECIMAL_ZEROS: &[u32] = &[
    0x30, 0x660, 0x6f0, 0x7c0, 0x966, 0x9e6, 0xa66, 0xae6, 0xb66, 0xbe6, 0xc66, 0xce6, 0xd66,
    0xde6, 0xe50, 0xed0, 0xf20, 0x1040, 0x1090, 0x17e0, 0x1810, 0x1946, 0x19d0, 0x1a80, 0x1a90,
    0x1b50, 0x1bb0, 0x1c40, 0x1c50, 0xa620, 0xa8d0, 0xa900, 0xa9d0, 0xa9f0, 0xaa50, 0xabf0, 0xff10,
    0x104a0, 0x10d30, 0x11066, 0x110f0, 0x11136, 0x111d0, 0x112f0, 0x11450, 0x114d0, 0x11650,
    0x116c0, 0x11730, 0x118e0, 0x11950, 0x11c50, 0x11d50, 0x11da0, 0x11f50, 0x16a60, 0x16ac0,
    0x16b50, 0x1d7ce, 0x1d7d8, 0x1d7e2, 0x1d7ec, 0x1d7f6, 0x1e140, 0x1e2f0, 0x1e4f0, 0x1e950,
    0x1fbf0,
];

// Python str.isdecimal includes Unicode decimal digits. Generated cursors
// use ASCII. Reject signs, whitespace and offsets too large to index.
fn decimal_offset(raw: &str) -> Option<usize> {
    if raw.is_empty() {
        return None;
    }
    raw.chars().try_fold(0usize, |n, ch| {
        let cp = ch as u32;
        let pos = DECIMAL_ZEROS.partition_point(|zero| *zero <= cp);
        let digit = cp - DECIMAL_ZEROS[pos.checked_sub(1)?];
        if digit >= 10 {
            return None;
        }
        n.checked_mul(10)?.checked_add(digit as usize)
    })
}

pub(super) fn sha(data: &[u8]) -> String {
    format!("{:x}", Sha256::digest(data))
}

#[cfg(unix)]
pub(super) fn replace(path: &Path, data: &[u8], mode: u32) -> Result<()> {
    use std::{fs, io::Write, os::unix::fs::PermissionsExt};
    let parent = path.parent().ok_or_else(|| value("invalid_workspace"))?;
    fs::create_dir_all(parent)?;
    let mut temp = tempfile::NamedTempFile::new_in(parent)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.as_file()
        .set_permissions(fs::Permissions::from_mode(mode))?;
    temp.persist(path).map_err(|e| e.error)?;
    fs::File::open(parent)?.sync_all()?;
    Ok(())
}

impl ArtifactStore {
    #[cfg(unix)]
    pub fn open(root: &Path) -> Result<Self> {
        use std::{
            fs,
            os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt},
        };
        let root = absolute(root)?;
        if root.ancestors().any(|p| p.is_symlink()) {
            return Err(value("private_artifact_path"));
        }
        if let Some(parent) = root.parent() {
            fs::create_dir_all(parent)?;
        }
        if let Err(error) = fs::DirBuilder::new().mode(0o700).create(&root)
            && (error.kind() != std::io::ErrorKind::AlreadyExists || !root.is_dir())
        {
            return Err(error.into());
        }
        if root.metadata()?.uid() != rustix::process::getuid().as_raw() {
            return Err(value("private_artifact_owner"));
        }
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700))?;
        Ok(Self {
            root,
            verified: Mutex::new(None),
        })
    }

    #[cfg(not(unix))]
    pub fn open(_: &Path) -> Result<Self> {
        Err(value("coordination_store_unavailable"))
    }

    pub fn publish(&self, data: &[u8]) -> Result<Json> {
        if data.len() > MAX {
            return Err(value("artifact_too_large"));
        }
        let hash = sha(data);
        let id = format!("artifact_{hash}");
        let path = self.root.join(&id);
        if path.exists() || path.is_symlink() {
            if self.bytes(&id)?.as_ref() != data {
                return Err(value("artifact_corrupt"));
            }
        } else {
            #[cfg(unix)]
            replace(&path, data, 0o600)?;
            #[cfg(not(unix))]
            return Err(value("coordination_store_unavailable"));
        }
        Ok(Json::map([
            ("id", Json::text(&id)),
            ("sha256", Json::text(&hash)),
            ("byte_length", Json::int(data.len() as i64)),
        ]))
    }

    #[cfg(unix)]
    pub(super) fn bytes(&self, id: &str) -> Result<Arc<[u8]>> {
        use rustix::fs::{Mode, OFlags, open};
        use std::{
            fs::{File, Metadata},
            io::Read,
            os::unix::fs::MetadataExt,
        };
        let hash = id
            .strip_prefix("artifact_")
            .filter(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            })
            .ok_or_else(|| value("invalid_artifact_id"))?;
        let fd = open(
            self.root.join(id),
            OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::CLOEXEC,
            Mode::empty(),
        )
        .map_err(std::io::Error::from)?;
        let file = File::from(fd);
        let meta = file.metadata()?;
        if !meta.is_file()
            || meta.uid() != rustix::process::getuid().as_raw()
            || meta.mode() & 0o077 != 0
            || meta.nlink() != 1
        {
            return Err(value("private_artifact_file"));
        }
        let stamp = |m: &Metadata| {
            (
                m.len(),
                m.mtime(),
                m.mtime_nsec(),
                m.ctime(),
                m.ctime_nsec(),
            )
        };
        // Open and validate even a cache hit. Keep a single verified object
        // so a paged read or repeated references hash its contents just once.
        let mut cached = self.verified.lock().unwrap_or_else(|err| err.into_inner());
        if let Some(prior) = cached.as_ref()
            && prior.id == id
            && prior.dev == meta.dev()
            && prior.inode == meta.ino()
            && prior.stamp == stamp(&meta)
        {
            return Ok(Arc::clone(&prior.data));
        }
        let mut bytes = Vec::new();
        (&file).take(MAX as u64 + 1).read_to_end(&mut bytes)?;
        if stamp(&meta) != stamp(&file.metadata()?) || bytes.len() > MAX || sha(&bytes) != hash {
            return Err(value("artifact_corrupt"));
        }
        let data: Arc<[u8]> = bytes.into();
        *cached = Some(Verified {
            id: id.into(),
            dev: meta.dev(),
            inode: meta.ino(),
            stamp: stamp(&meta),
            data: Arc::clone(&data),
        });
        Ok(data)
    }

    #[cfg(not(unix))]
    pub(super) fn bytes(&self, _: &str) -> Result<Arc<[u8]>> {
        Err(value("coordination_store_unavailable"))
    }

    pub fn read(&self, id: &str, cursor: Option<&str>, limit: i64) -> Result<Page> {
        use std::fmt::Write;
        if !(1..=32768).contains(&limit) {
            return Err(value("invalid_artifact_page"));
        }
        let bytes = self.bytes(id)?;
        let offset = match cursor {
            None => 0,
            Some(c) => c
                .split_once(':')
                .filter(|(prefix, _)| *prefix == id)
                .and_then(|(_, raw)| decimal_offset(raw))
                .filter(|n| *n <= bytes.len())
                .ok_or_else(|| value("invalid_artifact_cursor"))?,
        };
        let end = bytes.len().min(offset + limit as usize);
        let mut hex = String::with_capacity((end - offset) * 2);
        for byte in &bytes[offset..end] {
            write!(hex, "{byte:02x}").unwrap()
        }
        Ok(Page {
            items: vec![Json::map([
                ("id", Json::text(id)),
                ("offset", Json::int(offset as i64)),
                ("data_hex", Json::Text(hex)),
            ])],
            next_cursor: (end < bytes.len()).then(|| format!("{id}:{end}")),
        })
    }
}

const FIELDS: [&str; 10] = [
    "artifacts",
    "base",
    "blockers",
    "changed_files",
    "checks",
    "outcome",
    "output_revision",
    "summary",
    "uncertainty",
    "workspace",
];

pub fn report_schema() -> Json {
    let string = serde_json::json!({"type":"string","minLength":1});
    let strings = serde_json::json!({"type":"array","items":string});
    let schema = serde_json::json!({"type":"object","required":FIELDS,"additionalProperties":false,
        "properties":{"summary":string,"workspace":string,"base":string,"output_revision":string,
        "blockers":strings,"changed_files":strings,"uncertainty":strings,
        "outcome":{"type":"string","enum":["succeeded","failed"]},
        "checks":{"type":"array","items":{"type":"object","properties":{"name":string,"result":string},"required":["name","result"],"additionalProperties":false}},
        "artifacts":{"type":"array","items":{"type":"object","properties":{"id":string},"required":["id"]}}}});
    pyjson::loads(&schema.to_string()).expect("static report schema")
}

fn exact(obj: &Json, keys: &[&str]) -> bool {
    matches!(obj,Json::Map(m) if m.len()==keys.len() && keys.iter().all(|key|obj.get(key).is_some()))
}
fn list<'a>(obj: &'a Json, key: &str) -> Result<&'a [Json]> {
    match obj.get(key) {
        Some(Json::List(v)) => Ok(v),
        _ => Err(value("invalid_report_list")),
    }
}
fn string<'a>(obj: &'a Json, key: &str) -> &'a str {
    obj.get(key).and_then(Json::as_str).unwrap_or_default()
}

pub fn validate_report(report: &Json) -> Result<()> {
    if !exact(report, &FIELDS) {
        return Err(value("invalid_report_fields"));
    }
    if !matches!(string(report, "outcome"), "succeeded" | "failed") {
        return Err(value("explicit_outcome_required"));
    }
    for k in ["summary", "workspace", "base", "output_revision"] {
        require_text(string(report, k), 65536)?;
    }
    for k in [
        "blockers",
        "changed_files",
        "checks",
        "artifacts",
        "uncertainty",
    ] {
        list(report, k)?;
    }
    for k in ["blockers", "changed_files", "uncertainty"] {
        for item in list(report, k)? {
            require_text(item.as_str().unwrap_or_default(), 65536)?
        }
    }
    for check in list(report, "checks")? {
        if !exact(check, &["name", "result"]) {
            return Err(value("invalid_report_check"));
        }
        require_text(string(check, "name"), 65536)?;
        require_text(string(check, "result"), 65536)?;
    }
    if encode(report)?.len() > 1024 * 1024 {
        return Err(value("report_too_large"));
    }
    Ok(())
}

pub fn require_report_boundary(quiescent: bool, current: i64, reported: i64) -> Result<()> {
    if !quiescent {
        return Err(conflict("tools_active"));
    }
    if current != reported {
        return Err(conflict("guidance_unprocessed"));
    }
    Ok(())
}

fn inbox_processed(db: &Connection, attempt: &Row, watermark: i64) -> Result<()> {
    if int(attempt, "watermark") != watermark
        || db.query_row(
            "SELECT EXISTS(SELECT 1 FROM deliveries WHERE recipient_id=? AND \
                acknowledged_at IS NULL)",
            [text(attempt, "id")],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(conflict("guidance_unprocessed"));
    }
    Ok(())
}

fn references(a: &ArtifactStore, report: &Json) -> Result<()> {
    for item in list(report, "artifacts")? {
        a.read(string(item, "id"), None, 1)?;
    }
    Ok(())
}

pub(super) fn decoded(row: &Row, key: &str) -> Result<Json> {
    pyjson::loads(text(row, key)).ok_or_else(|| value("record_unavailable"))
}

fn settlement(
    db: &Connection,
    id: &str,
    quiescent: bool,
    hash: &str,
    manifest: &Json,
) -> Result<Option<(Row, Row, Row)>> {
    let report = get_row(db, "report", id)?;
    let attempt = get_row(db, "attempt", text(&report, "attempt_id"))?;
    require_report_boundary(
        quiescent,
        int(&attempt, "watermark"),
        int(&report, "watermark"),
    )?;
    if text(&report, "state") == "finalized" {
        if text(&report, "output_digest") != hash {
            return Err(conflict("output_changed"));
        }
        return Ok(None);
    }
    inbox_processed(db, &attempt, int(&report, "watermark"))?;
    let task = get_row(db, "task", text(&attempt, "task_id"))?;
    if text(&report, "state") != "candidate"
        || text(&attempt, "state") != "reported"
        || column(&task, "revision") != column(&attempt, "task_revision")
    {
        return Err(conflict("report_not_settleable"));
    }
    if manifest.get("base") != decoded(&report, "body")?.get("base") {
        return Err(conflict("output_changed"));
    }
    Ok(Some((report, attempt, task)))
}

fn acceptance(
    db: &Connection,
    caller: &Caller,
    task_id: &str,
    id: &str,
    hash: &str,
) -> Result<(Row, Row, bool)> {
    authorize(db, caller)?;
    let task = owned(db, "task", task_id, &caller.run_id)?;
    let report = owned(db, "report", id, &caller.run_id)?;
    let attempt = owned(db, "attempt", text(&report, "attempt_id"), &caller.run_id)?;
    if text(&attempt, "task_id") != task_id
        || column(&attempt, "task_revision") != column(&task, "revision")
        || text(&attempt, "state") != "succeeded"
        || text(&report, "state") != "finalized"
    {
        return Err(conflict("report_not_acceptable"));
    }
    if text(&report, "output_digest") != hash {
        return Err(conflict("output_changed"));
    }
    #[cfg(unix)]
    if db.table_exists(None, "supervision_meta")? {
        super::gates::validate_inputs(db, &task)?;
    }
    let accepted = text(&task, "state") == "succeeded" && text(&task, "accepted_report_id") == id;
    if !accepted && text(&task, "state") != "awaiting_review" {
        return Err(conflict("task_not_awaiting_review"));
    }
    Ok((
        report,
        owned(db, "worker", text(&attempt, "worker_id"), &caller.run_id)?,
        accepted,
    ))
}

impl Store {
    pub fn artifacts(&self) -> Result<ArtifactStore> {
        ArtifactStore::open(&self.root().join("artifacts"))
    }

    pub fn submit_report(
        &self,
        caller: &Caller,
        request: &str,
        report: &Json,
        watermark: i64,
    ) -> Result<String> {
        validate_report(report)?;
        require_text(request, 4096)?;
        self.transaction(|db| {
            authorize_any(db, caller)?;
            let Some(id) = caller
                .attempt_id
                .as_deref()
                .filter(|_| caller.role == "worker")
            else {
                return Err(denied("worker_required"));
            };
            let payload = Json::map([
                ("attempt", Json::text(id)),
                ("report", report.clone()),
                ("watermark", Json::int(watermark)),
            ]);
            if let Some(prior) = existing_request(db, &caller.run_id, request, "report", &payload)?
            {
                return prior
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| value("record_unavailable"));
            }
            let attempt = owned(db, "attempt", id, &caller.run_id)?;
            if text(&attempt, "state") != "active" {
                return Err(conflict("attempt_not_reporting"));
            }
            let worker = owned(db, "worker", text(&attempt, "worker_id"), &caller.run_id)?;
            if string(report, "workspace") != text(&worker, "workspace") {
                return Err(conflict("workspace_changed"));
            }
            inbox_processed(db, &attempt, watermark)?;
            references(&self.artifacts()?, report)?;
            let identity = new_id("report")?;
            db.execute(
                "INSERT INTO \
                reports(id,run_id,attempt_id,body,watermark,created_sequence) \
                VALUES (?,?,?,?,?,?)",
                params![
                    identity,
                    caller.run_id,
                    id,
                    encode(report)?,
                    watermark,
                    sequence(db)?
                ],
            )?;
            db.execute("UPDATE attempts SET state='reported' WHERE id=?", [id])?;
            save_request(
                db,
                &caller.run_id,
                request,
                "report",
                &payload,
                &Json::text(&identity),
            )?;
            Ok(identity)
        })
    }

    pub fn finalize_report(&self, id: &str, quiescent: bool, manifest: &Json) -> Result<()> {
        let result = self.finalize_candidate(id, quiescent, manifest);
        if quiescent && result == Err(conflict("guidance_unprocessed")) {
            self.transaction(|db| {
                let report = get_row(db, "report", id)?;
                let attempt = get_row(db, "attempt", text(&report, "attempt_id"))?;
                if text(&report, "state") == "candidate"
                    && column(&attempt, "watermark") != column(&report, "watermark")
                {
                    db.execute("UPDATE reports SET state='invalidated' WHERE id=?", [id])?;
                    db.execute(
                        "UPDATE tasks SET state='blocked' WHERE id=?",
                        [text(&attempt, "task_id")],
                    )?;
                }
                Ok(())
            })?;
        }
        result
    }

    fn finalize_candidate(&self, id: &str, quiescent: bool, manifest: &Json) -> Result<()> {
        if !exact(manifest, &["base", "files"]) {
            return Err(value("invalid_output_manifest"));
        }
        let encoded = encode(manifest)?;
        let hash = digest(&encoded);
        let Some((report, _, _)) = settlement(&self.connection()?, id, quiescent, &hash, manifest)?
        else {
            return Ok(());
        };
        let a = self.artifacts()?;
        let published = [
            a.publish(text(&report, "body").as_bytes())?,
            a.publish(encoded.as_bytes())?,
        ];
        self.transaction(|db| {
            let Some((current, attempt, task)) = settlement(db, id, quiescent, &hash, manifest)?
            else {
                return Ok(());
            };
            if column(&current, "body") != column(&report, "body") {
                return Err(conflict("output_changed"));
            }
            let body = decoded(&current, "body")?;
            for artifact in published {
                db.execute(
                    "INSERT OR IGNORE INTO artifacts VALUES (?,?,?,?)",
                    params![
                        string(&artifact, "id"),
                        string(&artifact, "sha256"),
                        artifact.get("byte_length").and_then(Json::as_i64),
                        sequence(db)?
                    ],
                )?;
            }
            db.execute(
                "UPDATE reports SET \
                state='finalized',output_manifest=?,output_digest=? WHERE id=?",
                params![encoded, hash, id],
            )?;
            let outcome = string(&body, "outcome");
            let attempt_id = text(&attempt, "id");
            db.execute(
                "UPDATE attempts SET state=? WHERE id=?",
                [outcome, attempt_id],
            )?;
            db.execute(
                "UPDATE tasks SET state=? WHERE id=?",
                [
                    if outcome == "succeeded" {
                        "awaiting_review"
                    } else {
                        "blocked"
                    },
                    text(&task, "id"),
                ],
            )?;
            db.execute("DELETE FROM ownership WHERE attempt_id=?", [attempt_id])?;
            let worker = get_row(db, "worker", text(&attempt, "worker_id"))?;
            let run = text(&attempt, "run_id");
            db.execute(
                "INSERT INTO workspace_leases VALUES (?,?,?,?,?,?)",
                params![
                    new_id("review")?,
                    run,
                    text(&worker, "id"),
                    id,
                    text(&worker, "workspace"),
                    "candidate_review"
                ],
            )?;
            db.execute(
                "UPDATE workers SET state='idle' WHERE id=?",
                [text(&attempt, "worker_id")],
            )?;
            let sender = Caller {
                run_id: run.into(),
                session_id: text(&attempt, "worker_id").into(),
                epoch: int(&attempt, "host_epoch"),
                role: "worker",
                attempt_id: Some(attempt_id.into()),
                capability: String::new(),
            };
            enqueue(db, &sender, run, "report", id, None, None)?;
            Ok(())
        })
    }

    /// The trusted workspace service checks the files and returns a fresh
    /// snapshot. Do not hold the SQLite writer lock during file or Git I/O.
    pub fn accept_report_with(
        &self,
        caller: &Caller,
        task: &str,
        id: &str,
        hash: &str,
        verify_and_snapshot: impl FnOnce(&Row, &Json) -> Result<Json>,
    ) -> Result<()> {
        self.accept_with_receipt(caller, task, id, hash, None, verify_and_snapshot)
    }

    pub(super) fn accept_with_receipt(
        &self,
        caller: &Caller,
        task: &str,
        id: &str,
        hash: &str,
        request: Option<&str>,
        verify_and_snapshot: impl FnOnce(&Row, &Json) -> Result<Json>,
    ) -> Result<()> {
        let lease = new_id("acceptance")?;
        let (report, worker, accepted) = self.transaction(|db| {
            let rows = acceptance(db, caller, task, id, hash)?;
            if !rows.2 {
                db.execute(
                    "INSERT INTO workspace_leases VALUES (?,?,?,?,?,?)",
                    params![
                        lease,
                        caller.run_id,
                        text(&rows.1, "id"),
                        id,
                        text(&rows.1, "workspace"),
                        format!("acceptance:{}", caller.epoch)
                    ],
                )?;
            }
            Ok(rows)
        })?;
        // Python finally also releases the reservation if the verifier
        // unwinds. Resume the panic after releasing our own lease.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let artifacts = self.artifacts()?;
            for key in ["body", "output_manifest"] {
                artifacts.read(&format!("artifact_{}", digest(text(&report, key))), None, 1)?;
            }
            references(&artifacts, &decoded(&report, "body")?)?;
            if !accepted {
                let snapshot = verify_and_snapshot(&worker, &decoded(&report, "output_manifest")?)
                    .map_err(|e| {
                        if matches!(e, Error::Conflict(_)) {
                            conflict("output_changed")
                        } else {
                            e
                        }
                    })?;
                if encode(&snapshot)? != text(&report, "output_manifest") {
                    return Err(conflict("output_changed"));
                }
            }
            self.transaction(|db| {
                let (current, now, already) = acceptance(db, caller, task, id, hash)?;
                if ["body", "output_manifest"]
                    .iter()
                    .any(|k| column(&current, k) != column(&report, k))
                    || ["workspace", "identity", "host_epoch"]
                        .iter()
                        .any(|k| column(&now, k) != column(&worker, k))
                {
                    return Err(conflict("output_changed"));
                }
                if let Some(request) = request {
                    let payload =
                        Json::List(vec![Json::text(task), Json::text(id), Json::text(hash)]);
                    let receipt = Json::map([
                        ("task_id", Json::text(task)),
                        ("report_id", Json::text(id)),
                        ("digest", Json::text(hash)),
                    ]);
                    save_request(
                        db,
                        &caller.run_id,
                        request,
                        "report.accept",
                        &payload,
                        &receipt,
                    )?;
                }
                if already {
                    return Ok(());
                }
                if query(db, "SELECT 1 FROM workspace_leases WHERE id=?", &[&lease])?.is_empty() {
                    return Err(conflict("acceptance_lease_lost"));
                }
                db.execute(
                    "UPDATE tasks SET \
                state='succeeded',accepted_report_id=?,output_digest=? WHERE id=?",
                    [id, hash, task],
                )?;
                db.execute(
                    "DELETE FROM workspace_leases WHERE report_id=? AND kind='candidate_review'",
                    [id],
                )?;
                for row in query(
                    db,
                    "SELECT id FROM messages WHERE kind='report' AND body=?",
                    &[&id],
                )? {
                    decision(db, caller, text(&row, "id"), "accepted_report", id)?;
                }
                Ok(())
            })
        }));
        if !accepted {
            self.transaction(|db| {
                db.execute(
                    "DELETE FROM workspace_leases WHERE id=? AND run_id=?",
                    params![lease, caller.run_id],
                )?;
                Ok(())
            })?;
        }
        match result {
            Ok(status) => status,
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }
}

#[cfg(all(test, unix))]
#[path = "../../tests/coordination_reference/artifact_cache.rs"]
mod artifact_cache;
