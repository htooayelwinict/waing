//! Seed a live worker without depending on the host's launch protocol.
#![allow(dead_code)]
use rusqlite::{Connection, params};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use waing_host::coordination::{
    pyjson::Json,
    store::{Caller, Envelope, Row, Store, TaskSpec},
};
pub const ATT: &str = "attempt_fixture";
pub struct Fixture {
    pub store: Store,
    pub parent: Caller,
    pub worker: Caller,
    pub task: String,
    pub workspace: PathBuf,
    pub db: Connection,
    _temp: tempfile::TempDir,
}
impl Fixture {
    pub fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let workspace = root.join("work");
        std::fs::create_dir(&workspace).unwrap();
        let store = Store::open(&root.join("coordination")).unwrap();
        let run = store
            .create_run("parent", "Review", &Envelope::default(), None)
            .unwrap();
        let parent = store.bind_coordinator(&run, "parent").unwrap();
        let task = store
            .add_task(
                &parent,
                &TaskSpec {
                    title: "Read".into(),
                    instructions: "Inspect".into(),
                    role: "reader".into(),
                    acceptance: vec!["Done".into()],
                    dependencies: vec![],
                },
                None,
            )
            .unwrap();
        let id = store.add_worker(&parent, &workspace, None, None).unwrap();
        let db = Connection::open(store.root().join("state.sqlite3")).unwrap();
        db.execute("INSERT INTO attempts(id,run_id,task_id,worker_id,task_revision,state,capability_hash,host_epoch,created_sequence) VALUES(?,?,?,?,1,'active',?,1,0)",params![ATT,run,task,id,format!("{:x}",Sha256::digest(b"fixture"))]).unwrap();
        db.execute("UPDATE tasks SET active_attempt_id=?,state='active'", [ATT])
            .unwrap();
        let worker = Caller {
            run_id: run,
            session_id: id,
            epoch: 1,
            role: "worker",
            attempt_id: Some(ATT.into()),
            capability: "fixture".into(),
        };
        Self {
            store,
            parent,
            worker,
            task,
            workspace,
            db,
            _temp: temp,
        }
    }
    pub fn sql(&self, sql: &str) -> String {
        self.db.query_row(sql, [], |r| r.get(0)).unwrap()
    }
    pub fn rows(&self, sql: &str) -> serde_json::Value {
        serde_json::from_str(&self.sql(sql)).unwrap()
    }
}
pub fn field<'a>(row: &'a Row, key: &str) -> &'a Json {
    &row.iter().find(|p| p.0 == key).unwrap().1
}
pub fn string<'a>(row: &'a Row, key: &str) -> &'a str {
    field(row, key).as_str().unwrap()
}
pub fn item<'a>(obj: &'a Json, key: &str) -> &'a str {
    obj.get(key).unwrap().as_str().unwrap()
}
