//! Read both durable journals after shutdown. Only the paired synthetic
//! scenario can opt into evidence output, never an authenticated wire body.
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{fs, os::unix::fs::MetadataExt, path::Path};

pub fn identity(path: &Path) -> [u64; 2] {
    let metadata = path.metadata().unwrap();
    [metadata.dev(), metadata.ino()]
}

fn reader(path: &Path) -> Connection {
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

pub fn ack(path: &Path, session: &str) -> u64 {
    reader(path).query_row(
        "SELECT json_extract(CAST(payload AS TEXT),'$.sessions[0][1].ack') FROM checkpoint
         WHERE json_extract(CAST(payload AS TEXT),'$.sessions[0][0].id')=?",
        [session], |r| r.get(0),
    ).unwrap()
}

pub fn publication(root: &Path, session: &str) -> (u64, Vec<Value>) {
    let db = reader(&root.join("bots/bots.sqlite3"));
    let cursor = db.query_row(
        "SELECT cursor FROM engine_attempts WHERE session=? AND generation=1",
        [session], |r| r.get(0),
    ).unwrap();
    let mut statement = db.prepare(
        "SELECT cursor,op,kind FROM engine_events WHERE session=? AND generation=1 ORDER BY cursor"
    ).unwrap();
    let rows = statement.query_map([session], |r| {
        Ok(json!([r.get::<_, u64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?]))
    }).unwrap();
    (cursor, rows.map(Result::unwrap).collect())
}

pub fn record(mode: &str, runner: &Path, mut proof: Value) {
    let Some(directory) = std::env::var_os("WAING_TEST_PARITY_DIR") else {
        return;
    };
    let digest = Sha256::digest(fs::read(runner).unwrap());
    proof["runner_sha256"] = json!(format!("{digest:x}"));
    proof["mode"] = json!(mode);
    let path = Path::new(&directory).join(format!("{mode}.json"));
    let file = fs::OpenOptions::new().write(true).create_new(true).open(path).unwrap();
    serde_json::to_writer_pretty(&file, &proof).unwrap();
    file.sync_all().unwrap();
}
