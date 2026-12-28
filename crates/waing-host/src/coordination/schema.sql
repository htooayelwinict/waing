
CREATE TABLE IF NOT EXISTS view_progress (run_id TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL, PRIMARY KEY(run_id,kind));
CREATE TABLE IF NOT EXISTS task_inputs (
 task_id TEXT NOT NULL REFERENCES tasks(id), revision INTEGER NOT NULL,
 payload_digest TEXT NOT NULL, state TEXT NOT NULL, body TEXT NOT NULL,
 PRIMARY KEY(task_id,revision)
);
CREATE TABLE IF NOT EXISTS workspace_leases (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, worker_id TEXT, report_id TEXT,
 workspace TEXT NOT NULL, kind TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS workspace_review_leases ON workspace_leases(workspace);
CREATE TABLE IF NOT EXISTS integrations (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, target TEXT NOT NULL, state TEXT NOT NULL, body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS task_dependency_inputs (
 task_id TEXT NOT NULL, revision INTEGER NOT NULL, dependency_id TEXT NOT NULL,
 dependency_revision INTEGER NOT NULL, report_id TEXT NOT NULL, output_digest TEXT NOT NULL,
 PRIMARY KEY(task_id,revision,dependency_id)
);
CREATE TABLE IF NOT EXISTS active_checkpoints (
 attempt_id TEXT NOT NULL, checkpoint_id TEXT NOT NULL, elapsed REAL NOT NULL,
 PRIMARY KEY(attempt_id,checkpoint_id)
);
CREATE TABLE IF NOT EXISTS runs (
 id TEXT PRIMARY KEY, owner_session_id TEXT NOT NULL, goal TEXT NOT NULL,
 preparation_id TEXT,
 state TEXT NOT NULL DEFAULT 'planning', epoch INTEGER NOT NULL DEFAULT 1,
 capability_hash TEXT, envelope TEXT NOT NULL, authority TEXT NOT NULL DEFAULT '{}',
 source_message_id TEXT, attempt_count INTEGER NOT NULL DEFAULT 0,
 wake_count INTEGER NOT NULL DEFAULT 0, created_sequence INTEGER NOT NULL,
 lease_until REAL NOT NULL DEFAULT 0
);
CREATE UNIQUE INDEX IF NOT EXISTS unique_preparation ON runs(owner_session_id,preparation_id) WHERE preparation_id IS NOT NULL;
CREATE TABLE IF NOT EXISTS tasks (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id), spec TEXT NOT NULL,
 revision INTEGER NOT NULL DEFAULT 1, state TEXT NOT NULL DEFAULT 'pending',
 active_attempt_id TEXT, attempt_count INTEGER NOT NULL DEFAULT 0,
 accepted_report_id TEXT, output_digest TEXT, created_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS workers (
 id TEXT PRIMARY KEY, run_id TEXT REFERENCES runs(id), workspace TEXT NOT NULL,
 state TEXT NOT NULL DEFAULT 'unstarted', host_epoch INTEGER NOT NULL DEFAULT 0,
 identity TEXT NOT NULL DEFAULT '{}', session_id TEXT, snapshot TEXT NOT NULL DEFAULT '{}',
 disposition TEXT, shutdown_confirmed INTEGER NOT NULL DEFAULT 0, created_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS run_verification (run_id TEXT PRIMARY KEY, body TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS attempts (
 dispatch_authorized INTEGER NOT NULL DEFAULT 0,
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id),
 task_id TEXT NOT NULL REFERENCES tasks(id), worker_id TEXT NOT NULL REFERENCES workers(id),
 task_revision INTEGER NOT NULL, state TEXT NOT NULL DEFAULT 'reserved',
 capability_hash TEXT, host_epoch INTEGER NOT NULL DEFAULT 0,
 input_accepted INTEGER NOT NULL DEFAULT 0, input_started INTEGER NOT NULL DEFAULT 0,
 watermark INTEGER NOT NULL DEFAULT 0, active_seconds REAL NOT NULL DEFAULT 0,
 created_sequence INTEGER NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS one_active_task ON attempts(task_id)
 WHERE state IN ('reserved','starting','active','waiting_reply','waiting_approval','reported','outcome_unknown');
CREATE UNIQUE INDEX IF NOT EXISTS one_active_worker ON attempts(worker_id)
 WHERE state IN ('reserved','starting','active','waiting_reply','waiting_approval','reported','outcome_unknown');
CREATE TABLE IF NOT EXISTS requests (
 run_id TEXT NOT NULL, request_id TEXT NOT NULL, operation TEXT NOT NULL,
 payload_digest TEXT NOT NULL, receipt_json TEXT NOT NULL,
 PRIMARY KEY(run_id,request_id)
);
CREATE TABLE IF NOT EXISTS ownership (
 resource_kind TEXT NOT NULL, resource_id TEXT NOT NULL,
 run_id TEXT NOT NULL REFERENCES runs(id), attempt_id TEXT NOT NULL REFERENCES attempts(id),
 PRIMARY KEY(resource_kind,resource_id)
);
CREATE TABLE IF NOT EXISTS messages (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id), attempt_id TEXT,
 sender TEXT NOT NULL, recipient TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL,
 reply_to TEXT, created_sequence INTEGER NOT NULL UNIQUE
);
CREATE TABLE IF NOT EXISTS deliveries (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id), message_id TEXT,
 recipient_id TEXT NOT NULL, kind TEXT NOT NULL, processed_decision_id TEXT,
 acknowledged_at REAL, created_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS questions (
 id TEXT PRIMARY KEY REFERENCES messages(id), attempt_id TEXT NOT NULL REFERENCES attempts(id),
 state TEXT NOT NULL DEFAULT 'pending', reply_id TEXT
);
CREATE TABLE IF NOT EXISTS decisions (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, message_id TEXT NOT NULL,
 actor TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS artifacts (
 id TEXT PRIMARY KEY, sha256 TEXT NOT NULL, byte_length INTEGER NOT NULL,
 created_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS reports (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, attempt_id TEXT NOT NULL UNIQUE,
 state TEXT NOT NULL DEFAULT 'candidate', body TEXT NOT NULL, watermark INTEGER NOT NULL,
 output_manifest TEXT, output_digest TEXT, created_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS approvals (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, attempt_id TEXT NOT NULL,
 state TEXT NOT NULL, body TEXT NOT NULL, decision TEXT,
 created_sequence INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS grants (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, body TEXT NOT NULL, consumed INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS wakes (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL, batch_id TEXT NOT NULL,
 state TEXT NOT NULL DEFAULT 'pending', UNIQUE(run_id,batch_id)
);
CREATE TABLE IF NOT EXISTS wake_events (
 run_id TEXT NOT NULL, message_id TEXT NOT NULL, wake_id TEXT NOT NULL REFERENCES wakes(id),
 PRIMARY KEY(run_id,message_id)
);
CREATE TABLE IF NOT EXISTS wake_batches (
 wake_id TEXT PRIMARY KEY REFERENCES wakes(id), body TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS handoffs (
 id TEXT PRIMARY KEY, owner_session_id TEXT NOT NULL, request_id TEXT NOT NULL,
 state TEXT NOT NULL, body TEXT NOT NULL, created_sequence INTEGER NOT NULL DEFAULT 0, UNIQUE(owner_session_id,request_id)
);
CREATE TABLE IF NOT EXISTS sequences (id INTEGER PRIMARY KEY AUTOINCREMENT);
CREATE INDEX IF NOT EXISTS owned_runs ON runs(owner_session_id,created_sequence);
CREATE INDEX IF NOT EXISTS owned_workers ON workers(run_id,created_sequence);
CREATE INDEX IF NOT EXISTS recipient_deliveries ON deliveries(recipient_id,created_sequence);

-- foreground supervision
CREATE TABLE IF NOT EXISTS supervision_meta (
 version INTEGER PRIMARY KEY CHECK(version=1)
);
INSERT OR IGNORE INTO supervision_meta VALUES(1);
CREATE TABLE IF NOT EXISTS task_gates (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id),
 task_id TEXT NOT NULL REFERENCES tasks(id), revision INTEGER NOT NULL,
 reason TEXT NOT NULL, opened_by TEXT NOT NULL, created_sequence INTEGER NOT NULL,
 resolution TEXT, resolved_by TEXT, resolved_sequence INTEGER
);
CREATE INDEX IF NOT EXISTS task_blockers ON task_gates(task_id,revision,resolution);
CREATE TABLE IF NOT EXISTS native_sessions (
 attempt_id TEXT PRIMARY KEY REFERENCES attempts(id), owner_epoch INTEGER NOT NULL,
 started INTEGER NOT NULL, elapsed INTEGER NOT NULL DEFAULT 0, delivery_id TEXT NOT NULL UNIQUE,
 state TEXT NOT NULL, last_event INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS run_selection (
 principal TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES runs(id)
);
CREATE TABLE IF NOT EXISTS supervision_notes (
 run_id TEXT NOT NULL, task_id TEXT NOT NULL, revision INTEGER NOT NULL,
 body TEXT NOT NULL, created_sequence INTEGER PRIMARY KEY
);
