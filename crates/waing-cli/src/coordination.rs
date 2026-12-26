//! `waing coordination status|peek`: read-only inspection of the private
//! coordination store, answered before any project, model or extension setup.
//!
//! The store is the one the Python reference keeps at
//! `<agent>/coordination/state.sqlite3`, and the output is the reference's,
//! byte for byte (`waing/coding_agent/coordination_runtime/cli.py`,
//! `presentation.py`, `paging.py`, `database.py`, `local_adapter.py:112`).
//! Nothing here writes, starts a process or needs a provider.
use std::path::Path;

use rusqlite::{Connection, OpenFlags, types::ValueRef};
use waing_host::cli::{Exit, Inspection};

use waing_host::coordination::pyjson::{self as json, Json};

/// Every failure the reference reports has this one line and status 1.
///
/// Deliberate difference: the reference catches only `OSError`, `ValueError`
/// and `PermissionError` (`cli.py:33`), so a file that is not a database, a
/// missing table or a stored value of an unexpected type ends it with a Python
/// traceback and nothing on stdout. Here those are reported the same way as a
/// missing record.
const UNAVAILABLE: &str = "{\"error\": \"coordination_record_unavailable\"}\n";

/// Columns the reference decodes from JSON text (`database.py:20`).
const JSON_COLUMNS: [&str; 7] = [
    "envelope",
    "authority",
    "spec",
    "identity",
    "snapshot",
    "body",
    "output_manifest",
];

struct Unavailable;
type Read<T> = Result<T, Unavailable>;

impl From<rusqlite::Error> for Unavailable {
    fn from(_: rusqlite::Error) -> Self {
        Self
    }
}

pub fn inspect(agent: Option<&Path>, inspection: Inspection<'_>, compact: bool) -> Exit {
    let found = agent.ok_or(Unavailable).and_then(|agent| {
        let db = open(&agent.join("coordination"))?;
        match inspection {
            Inspection::Status(run) => status(&db, run),
            Inspection::Peek(worker) => peek(&db, worker),
        }
    });
    match found {
        Ok(value) => Exit {
            code: 0,
            stdout: json::dumps(&value, (!compact).then_some(2)) + "\n",
            stderr: String::new(),
        },
        Err(Unavailable) => Exit {
            code: 1,
            stdout: UNAVAILABLE.into(),
            stderr: String::new(),
        },
    }
}

/// The reference's read-only opening (`database.py:101-110`): no symbolic
/// link on the way, and a regular file of this user with one name.
fn open(root: &Path) -> Read<Connection> {
    let root = std::path::absolute(root).map_err(|_| Unavailable)?;
    if root
        .ancestors()
        .any(|part| part.symlink_metadata().is_ok_and(|m| m.is_symlink()))
    {
        return Err(Unavailable);
    }
    let path = root.join("state.sqlite3");
    let info = path.symlink_metadata().map_err(|_| Unavailable)?;
    if !info.is_file() || !private(&info) {
        return Err(Unavailable);
    }
    let db = Connection::open_with_flags(
        &path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    Ok(db)
}

#[cfg(unix)]
fn private(info: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    // SAFETY: getuid only reads the identity of this process.
    info.uid() == unsafe { libc::getuid() } && info.nlink() == 1
}

#[cfg(not(unix))]
fn private(_: &std::fs::Metadata) -> bool {
    false
}

type Row = Vec<(String, Json)>;

/// The rows of a query, each column decoded as the reference's `snapshot`
/// does (`database.py:45`): JSON columns are parsed, except a message body.
fn rows(db: &Connection, sql: &str, values: &[&dyn rusqlite::ToSql]) -> Read<Vec<Row>> {
    let mut statement = db.prepare(sql)?;
    let names: Vec<String> = statement
        .column_names()
        .into_iter()
        .map(String::from)
        .collect();
    let message = names.iter().any(|n| n == "sender");
    let mut found = statement.query(values)?;
    let mut out = Vec::new();
    while let Some(row) = found.next()? {
        let mut record = Row::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            let value = match row.get_ref(index)? {
                ValueRef::Null => Json::Null,
                ValueRef::Integer(n) => Json::Int(n.to_string()),
                ValueRef::Real(x) => Json::Float(x),
                ValueRef::Text(bytes) => {
                    Json::Text(std::str::from_utf8(bytes).map_err(|_| Unavailable)?.into())
                }
                ValueRef::Blob(_) => return Err(Unavailable),
            };
            let decoded = JSON_COLUMNS.contains(&name.as_str()) && !(name == "body" && message);
            let value = match value {
                Json::Null => Json::Null,
                Json::Text(text) if decoded => json::loads(&text).ok_or(Unavailable)?,
                _ if decoded => return Err(Unavailable),
                other => other,
            };
            json::set(&mut record, name, value);
        }
        out.push(record);
    }
    Ok(out)
}

fn one(db: &Connection, table: &str, id: &str) -> Read<Row> {
    rows(db, &format!("SELECT * FROM {table} WHERE id=?"), &[&id])?
        .pop()
        .ok_or(Unavailable)
}

fn field<'a>(row: &'a Row, name: &str) -> Read<&'a Json> {
    row.iter()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value)
        .ok_or(Unavailable)
}

fn string<'a>(row: &'a Row, name: &str) -> Read<&'a str> {
    match field(row, name)? {
        Json::Text(text) => Ok(text),
        _ => Err(Unavailable),
    }
}

/// What may be shown of a record (`paging.py:26`).
fn public(mut row: Row) -> Row {
    row.retain(|(key, _)| !matches!(key.as_str(), "capability_hash" | "snapshot" | "authority"));
    for (key, value) in &mut row {
        if key == "body"
            && let Json::Text(text) = value
        {
            *text = text.chars().take(2048).collect();
        }
    }
    row
}

/// The reference's `shlex.quote`.
fn quote(text: &str) -> String {
    let safe = |c: char| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c);
    if !text.is_empty() && text.chars().all(safe) {
        return text.into();
    }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

fn resume(owner: &str) -> Json {
    Json::Text(format!("waing --session {}", quote(owner)))
}

fn text(value: &str) -> Json {
    Json::Text(value.into())
}

fn pair(key: &str, value: Json) -> (String, Json) {
    (key.into(), value)
}

/// One owner-filtered page of a run's records (`paging.py:35`), and the
/// cursor of the next page if there is one.
fn page(db: &Connection, kind: &str, owner: &str, run: &str, limit: usize) -> Read<Json> {
    let sql = format!(
        "SELECT r.*, r.created_sequence AS page_sequence FROM {kind}s r \
         JOIN runs owner ON owner.id=r.run_id WHERE owner.owner_session_id=? AND r.run_id=? \
         AND (r.created_sequence>? OR (r.created_sequence=? AND r.id>?)) \
         ORDER BY r.created_sequence,r.id LIMIT ?"
    );
    let more = i64::try_from(limit + 1).map_err(|_| Unavailable)?;
    let found = rows(db, &sql, &[&owner, &run, &0, &0, &"", &more])?;
    let cursor = match found.get(limit - 1) {
        Some(last) if found.len() > limit => {
            // The reference's `encode`: sorted keys, no spaces.
            let scope = Json::List(vec![text(kind), text(owner), text(run)]);
            let token = format!(
                "{{\"id\":{},\"scope\":{},\"sequence\":{}}}",
                json::compact(field(last, "id")?),
                json::compact(&scope),
                json::compact(field(last, "page_sequence")?),
            );
            Json::Text(json::base64(token.as_bytes()))
        }
        _ => Json::Null,
    };
    let items = found
        .into_iter()
        .take(limit)
        .map(|row| {
            let mut item = public(row);
            item.retain(|(key, _)| key != "page_sequence");
            if kind == "report" {
                item.retain(|(key, _)| {
                    matches!(key.as_str(), "id" | "attempt_id" | "state" | "output_digest")
                });
            }
            Json::Map(item)
        })
        .collect();
    Ok(Json::Map(vec![
        pair("items", Json::List(items)),
        pair("next_cursor", cursor),
    ]))
}

/// The run's durable facts (`presentation.py:17`).
fn status(db: &Connection, id: &str) -> Read<Json> {
    const LIMIT: usize = 16;
    let run = one(db, "runs", id)?;
    let owner = string(&run, "owner_session_id")?;
    let goal: String = string(&run, "goal")?.chars().take(1024).collect();
    let mut out = vec![
        pair("version", Json::Int("1".into())),
        pair("run_id", text(id)),
        pair("state", field(&run, "state")?.clone()),
        pair("goal", Json::Text(goal)),
    ];
    for kind in ["task", "worker", "attempt", "approval", "report"] {
        out.push(pair(&format!("{kind}s"), page(db, kind, owner, id, LIMIT)?));
    }
    let mut progress = Row::new();
    for row in rows(
        db,
        "SELECT * FROM view_progress WHERE run_id=? LIMIT 8",
        &[&id],
    )? {
        let body = match field(&row, "body")? {
            Json::Null => return Err(Unavailable),
            body => body.clone(),
        };
        json::set(&mut progress, string(&row, "kind")?, body);
    }
    let more = i64::try_from(LIMIT + 1).map_err(|_| Unavailable)?;
    let mut pending = rows(
        db,
        "SELECT id,message_id FROM decisions WHERE run_id=? AND kind='pending_decision' \
         ORDER BY rowid LIMIT ?",
        &[&id, &more],
    )?;
    let mut questions = rows(
        db,
        "SELECT q.id,q.attempt_id FROM questions q JOIN messages m ON m.id=q.id \
         WHERE m.run_id=? AND q.state='pending' ORDER BY m.created_sequence LIMIT ?",
        &[&id, &more],
    )?;
    let (more_decisions, more_questions) = (pending.len() > LIMIT, questions.len() > LIMIT);
    pending.truncate(LIMIT);
    questions.truncate(LIMIT);
    let list = |rows: Vec<Row>| Json::List(rows.into_iter().map(Json::Map).collect());
    out.extend([
        pair("collection_progress", Json::Map(progress)),
        pair("pending_decisions", list(pending)),
        pair("more_decisions", Json::Bool(more_decisions)),
        pair("questions", list(questions)),
        pair("more_questions", Json::Bool(more_questions)),
        pair(
            "budgets",
            Json::Map(vec![
                pair("attempts_used", field(&run, "attempt_count")?.clone()),
                pair("wakes_used", field(&run, "wake_count")?.clone()),
                pair("limits", field(&run, "envelope")?.clone()),
            ]),
        ),
        pair("resume", resume(owner)),
        pair(
            "next_actions",
            Json::List(
                [
                    "status",
                    "peek",
                    "reply",
                    "pause",
                    "resume",
                    "cancel-task",
                    "release",
                ]
                .map(text)
                .into(),
            ),
        ),
    ]);
    Ok(Json::Map(out))
}

/// One worker, its recent attempts and what its host process is doing
/// (`presentation.py:41`).
fn peek(db: &Connection, id: &str) -> Read<Json> {
    let worker = one(db, "workers", id)?;
    let run = one(db, "runs", string(&worker, "run_id")?)?;
    let owner = string(&run, "owner_session_id")?;
    let attempts = rows(
        db,
        "SELECT * FROM attempts WHERE worker_id=? ORDER BY created_sequence DESC LIMIT 8",
        &[&id],
    )?;
    let inputs = rows(
        db,
        "SELECT i.body FROM task_inputs i JOIN attempts a ON a.task_id=i.task_id \
         AND a.task_revision=i.revision WHERE a.worker_id=? ORDER BY a.created_sequence DESC LIMIT 1",
        &[&id],
    )?;
    let base = match inputs.first() {
        None => Json::Null,
        Some(row) => match field(row, "body")? {
            Json::Map(body) => field(body, "base").cloned().unwrap_or(Json::Null),
            _ => return Err(Unavailable),
        },
    };
    let host = observe(id, &worker)?;
    Ok(Json::Map(vec![
        pair("worker", Json::Map(public(worker))),
        pair(
            "attempts",
            Json::List(attempts.into_iter().map(|a| Json::Map(public(a))).collect()),
        ),
        pair("host", host),
        pair("workspace_base", base),
        pair("resume", resume(owner)),
    ]))
}

/// Whether the worker's recorded process still runs (`local_adapter.py:112`).
/// A process is the recorded one only if it started at the recorded moment.
fn observe(id: &str, worker: &Row) -> Read<Json> {
    let Json::Map(identity) = field(worker, "identity")? else {
        return Err(Unavailable);
    };
    let pid = field(identity, "pid").cloned().unwrap_or(Json::Null);
    let (mut alive, mut proven_exit) = (false, false);
    if let Json::Int(digits) = &pid {
        // The reference's process lookup refuses a negative number.
        if digits.starts_with('-') {
            return Err(Unavailable);
        }
        let recorded = match field(identity, "created_at") {
            Ok(Json::Float(x)) => Some(*x),
            Ok(Json::Int(n)) => n.parse::<f64>().ok(),
            _ => None,
        };
        match digits.parse::<i32>().map_or(host::Seen::Gone, host::look) {
            host::Seen::Gone => proven_exit = true,
            host::Seen::Unknown => (),
            host::Seen::Running { started, zombie } => {
                let same = recorded == Some(started);
                alive = same && !zombie;
                proven_exit = !same || zombie;
            }
        }
    }
    Ok(Json::Map(vec![
        pair("worker_id", text(id)),
        pair("state", field(worker, "state")?.clone()),
        pair("pid", pid),
        pair("host_epoch", field(worker, "host_epoch")?.clone()),
        pair("alive", Json::Bool(alive)),
        pair("proven_exit", Json::Bool(proven_exit)),
    ]))
}

/// A process's start time as psutil 7 reports it, which is what a reference
/// worker records as `created_at` (`coordination_runtime/entry.py:99`).
mod host {
    pub enum Seen {
        /// No such process.
        Gone,
        /// It could not be read; nothing is proven.
        Unknown,
        Running {
            /// Seconds since the epoch.
            started: f64,
            zombie: bool,
        },
    }

    /// `kinfo_proc`'s start time: whole seconds plus microseconds.
    #[cfg(target_os = "macos")]
    pub fn look(pid: i32) -> Seen {
        // SAFETY: a zeroed proc_bsdinfo is valid, and the call writes at most
        // the size given into it.
        let (size, info) = unsafe {
            let mut info: libc::proc_bsdinfo = std::mem::zeroed();
            let size = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&raw mut info).cast(),
                size_of::<libc::proc_bsdinfo>() as libc::c_int,
            );
            (size, info)
        };
        if size as usize != size_of::<libc::proc_bsdinfo>() {
            return match std::io::Error::last_os_error().raw_os_error() {
                Some(libc::ESRCH) => Seen::Gone,
                _ => Seen::Unknown,
            };
        }
        Seen::Running {
            started: info.pbi_start_tvsec as f64 + info.pbi_start_tvusec as f64 / 1_000_000.0,
            zombie: info.pbi_status == libc::SZOMB,
        }
    }

    /// `/proc/<pid>/stat`: start in clock ticks after boot, plus the boot time.
    #[cfg(target_os = "linux")]
    pub fn look(pid: i32) -> Seen {
        let stat = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => stat,
            // A process that ends while it is read is gone, as psutil has it.
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.raw_os_error() == Some(libc::ESRCH) =>
            {
                return Seen::Gone;
            }
            Err(_) => return Seen::Unknown,
        };
        // The command name is in brackets and may hold spaces and brackets.
        let fields: Vec<&str> = match stat.rsplit_once(')') {
            Some((_, rest)) => rest.split_whitespace().collect(),
            None => return Seen::Unknown,
        };
        let boot = std::fs::read_to_string("/proc/stat").ok().and_then(|text| {
            text.lines()
                .find_map(|line| line.strip_prefix("btime"))
                .and_then(|rest| rest.split_whitespace().next()?.parse::<f64>().ok())
        });
        // SAFETY: sysconf only reads a system constant.
        let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        // After the name: the state is field 1 and the start time field 20.
        let started = fields.get(19).and_then(|ticks| ticks.parse::<f64>().ok());
        match (fields.first(), started, boot) {
            (Some(state), Some(started), Some(boot)) if ticks > 0 => Seen::Running {
                started: started / ticks as f64 + boot,
                zombie: *state == "Z",
            },
            _ => Seen::Unknown,
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub fn look(_: i32) -> Seen {
        Seen::Unknown
    }
}
