use std::{fs, os::unix::fs::PermissionsExt, path::Path};
pub const PROFILE: &str = "11111111-1111-4111-8111-111111111111";
pub fn enrolled(home: &Path, names: &[&str], missing: bool) -> Vec<serde_json::Value> {
    use serde_json::json;
    use sha2::{Digest, Sha256};
    use std::os::unix::fs::{MetadataExt, symlink};
    let hash = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    let agent = home.canonicalize().unwrap().join("native");
    let root = agent.join("packages");
    fs::create_dir_all(&root).unwrap();
    let catalog = "22222222-2222-4222-8222-222222222222";
    let parent = agent.metadata().unwrap();
    let store = root.metadata().unwrap();
    let anchor = agent.join(".package-activation");
    let settings = agent.join("settings.json");
    let binding = json!({"id":"g","scope":"global","root":root,"settings":settings,
 "parent_dev":parent.dev(),"parent_ino":parent.ino(),"root_dev":store.dev(),"root_ino":store.ino(),"catalog":catalog,"epoch":1});
    fs::write(
        &anchor,
        json!({"format":2,"proof":".package-revision","membership":1,"profile":PROFILE,"epoch":1,"state":"active","bindings":[binding]})
            .to_string(),
    )
    .unwrap();
    fs::write(
        root.join(".package-owner"),
        json!({"anchor":anchor,"profile":PROFILE,"epoch":1,"id":"g"}).to_string(),
    )
    .unwrap();
    let doc =
        json!({"packages":names.iter().map(|n|format!("./{n}")).collect::<Vec<_>>()}).to_string();
    fs::write(settings, &doc).unwrap();
    let db = rusqlite::Connection::open(agent.join(".package-catalog.sqlite3")).unwrap();
    db.execute_batch("PRAGMA user_version=2;
 CREATE TABLE decisions(seq INTEGER PRIMARY KEY, txid TEXT NOT NULL UNIQUE, op TEXT NOT NULL UNIQUE, request TEXT NOT NULL, outcome TEXT NOT NULL);
 INSERT INTO decisions VALUES(1,'33333333-3333-4333-8333-333333333333','genesis','initial','ok');
 CREATE TABLE meta(catalog_uuid,profile_uuid,epoch,high_water);
 CREATE TABLE bindings(id,scope,root,revision,document,digest);
 CREATE TABLE installs(binding,raw,kind,location,revision,name,version,serving,generation,digest,ordinal, UNIQUE(binding,raw), UNIQUE(binding,serving));").unwrap();
    db.execute("INSERT INTO meta VALUES(?,?,1,1)", [catalog, PROFILE])
        .unwrap();
    db.execute(
        "INSERT INTO bindings VALUES('g','global',?,1,?,?)",
        rusqlite::params![root.to_str().unwrap(), doc.as_bytes(), hash(doc.as_bytes())],
    )
    .unwrap();
    let mut rows = vec![];
    for (i, name) in names.iter().enumerate().rev() {
        let generation = format!(".generation-{i:032x}");
        let target = Path::new(&generation).join("payload");
        let payload = root.join(&target);
        fs::create_dir_all(&payload).unwrap();
        let file = payload.join("demo.txt");
        fs::write(&file, name).unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o444)).unwrap();
        let digest = hash(
            json!([["demo.txt", "file", 292, hash(name.as_bytes())]])
                .to_string()
                .as_bytes(),
        );
        let serving = root.join(name);
        symlink(target, &serving).unwrap();
        let source = format!("./{name}");
        db.execute(
            "INSERT INTO installs VALUES('g',?,'local',?,1,?,'1.0',?,?,?,?)",
            rusqlite::params![
                source,
                source,
                name,
                serving.to_str().unwrap(),
                generation,
                digest,
                i as i64
            ],
        )
        .unwrap();
        rows.insert(
            0,
            json!({"source":source,"scope":"global","path":serving,"version":"1.0"}),
        );
    }
    seal(&agent, &db);
    drop(db);
    if missing {
        fs::rename(&root, home.join("detached")).unwrap();
    }
    rows
}

// Independent fixture encoder, called on the known-good writer connection
// only. Historical WAL cases vary data at a fixed test sequence deliberately.
pub fn seal(agent: &Path, db: &rusqlite::Connection) {
    use rusqlite::types::ValueRef;
    use sha2::{Digest, Sha256};
    let hash = |bytes: &[u8]| format!("{:x}", Sha256::digest(bytes));
    // The store hashes the activation record with its keys sorted, whatever
    // order the file has them in.
    let mut activation: serde_json::Value =
        serde_json::from_slice(&fs::read(agent.join(".package-activation")).unwrap()).unwrap();
    activation.sort_all_objects();
    let context = hash(activation.to_string().as_bytes());
    let mut input = b"waing/package/v2\0".to_vec();
    input.extend(context.as_bytes());
    fn append(buf: &mut Vec<u8>, s: &[u8]) {
        buf.extend((s.len() as u64).to_be_bytes());
        buf.extend(s);
    }
    for (table, order) in [
        ("meta", "catalog_uuid"),
        ("bindings", "id"),
        ("installs", "binding,raw"),
        ("decisions", "seq"),
    ] {
        append(&mut input, table.as_bytes());
        let mut stmt = db
            .prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))
            .unwrap();
        let num = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        let mut encoded = Vec::new();
        while let Some(row) = rows.next().unwrap() {
            let mut data = vec![];
            for col in 0..num {
                match row.get_ref(col).unwrap() {
                    ValueRef::Null => data.push(0),
                    ValueRef::Integer(n) => {
                        data.push(1);
                        data.extend(n.to_be_bytes())
                    }
                    ValueRef::Text(t) => {
                        data.push(2);
                        append(&mut data, t)
                    }
                    ValueRef::Blob(b) => {
                        data.push(3);
                        append(&mut data, b)
                    }
                    _ => panic!("unexpected fixture type"),
                }
            }
            let key = match table {
                "installs" => 2,
                _ => 1,
            };
            let mut k = Vec::new();
            for i in 0..key {
                match row.get_ref(i).unwrap() {
                    ValueRef::Text(t) => append(&mut k, t),
                    ValueRef::Integer(n) => k.extend(n.to_be_bytes()),
                    _ => unreachable!(),
                }
            }
            encoded.push((k, data));
        }
        encoded.sort();
        input.extend((encoded.len() as u64).to_be_bytes());
        for (_, v) in encoded {
            input.extend(v);
        }
    }
    let (seq, id): (i64, String) = db
        .query_row(
            "SELECT seq,txid FROM decisions ORDER BY seq DESC LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    let token = serde_json::json!([context, seq, id, hash(&input)]);
    let body = serde_json::json!([2, "stable", token, null, null]);
    fs::write(
        agent.join(".package-revision"),
        serde_json::json!([body, hash(body.to_string().as_bytes())]).to_string(),
    )
    .unwrap();
}
