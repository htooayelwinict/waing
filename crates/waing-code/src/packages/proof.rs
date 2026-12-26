// The activation bytes bind the catalog to the physical owner. The digest
// covers the logical transaction, independent of SQLite's page layout.
use super::{
    PackageError, Result,
    binding::{BindingState, regular, uuid},
    require,
};
use rusqlite::{Connection, types::ValueRef};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{fs, path::PathBuf};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub(super) struct Token(pub String, pub i64, pub String, pub String);
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, Debug)]
pub(super) struct Proof(
    pub u32,
    pub String,
    pub Token,
    pub Option<Token>,
    pub Option<String>,
);
fn context_hash(bytes: &[u8]) -> Result<String> {
    let mut value: serde_json::Value = serde_json::from_slice(bytes)?;
    value.sort_all_objects();
    Ok(hash(&serde_json::to_vec(&value)?))
}

#[test]
fn canonical_key_vector() {
    assert_eq!(
        context_hash(br#"{ "b":2, "a":1 }"#).unwrap(),
        "43258cff783fe7036d8a43033f830adfc60ec037382473548ac742b888292777"
    );
}
fn hash(input: &[u8]) -> String {
    format!("{:x}", Sha256::digest(input))
}
pub(super) fn root(state: &BindingState) -> Result<PathBuf> {
    let (_, b) = state.active.as_ref().ok_or(PackageError::Unavailable)?;
    Ok(b.settings
        .parent()
        .ok_or(PackageError::Unavailable)?
        .to_owned())
}
impl Proof {
    pub fn stable(token: Token) -> Self {
        Self(2, "stable".into(), token, None, None)
    }
    pub fn is_stable(&self) -> bool {
        self.1 == "stable"
    }
    pub fn read(state: &BindingState) -> Result<Self> {
        let path = root(state)?.join(".package-revision");
        regular(&path)?;
        let (body, check): (Self, String) = serde_json::from_slice(&fs::read(path)?)?;
        require(body.0 == 2 && hash(&serde_json::to_vec(&body)?) == check)?;
        Ok(body)
    }
}

// Exact table definitions are part of this version. Every new persistent
// table needs an explicit row encoding and a schema version decision.
pub(super) const TABLES: [(&str, &str, usize); 4] = [
    (
        "meta",
        "CREATE TABLE meta(catalog_uuid,profile_uuid,epoch,high_water)",
        1,
    ),
    (
        "bindings",
        "CREATE TABLE bindings(id,scope,root,revision,document,digest)",
        1,
    ),
    (
        "installs",
        "CREATE TABLE installs(binding,raw,kind,location,revision,name,version,serving,generation,digest,ordinal, UNIQUE(binding,raw), UNIQUE(binding,serving))",
        2,
    ),
    (
        "decisions",
        "CREATE TABLE decisions(seq INTEGER PRIMARY KEY, txid TEXT NOT NULL UNIQUE, op TEXT NOT NULL UNIQUE, request TEXT NOT NULL, outcome TEXT NOT NULL)",
        1,
    ),
];
fn field(out: &mut Vec<u8>, bytes: &[u8]) {
    out.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bytes);
}
fn encode(value: ValueRef<'_>, out: &mut Vec<u8>) -> Result<()> {
    match value {
        ValueRef::Null => out.push(0),
        ValueRef::Integer(n) => {
            out.push(1);
            out.extend_from_slice(&n.to_be_bytes());
        }
        ValueRef::Text(t) => {
            require(std::str::from_utf8(t).is_ok())?;
            out.push(2);
            field(out, t);
        }
        ValueRef::Blob(b) => {
            out.push(3);
            field(out, b);
        }
        ValueRef::Real(_) => return Err(PackageError::Unavailable),
    }
    Ok(())
}
pub(super) fn token(db: &Connection, state: &BindingState) -> Result<Token> {
    let (profile, binding) = state.active.as_ref().ok_or(PackageError::Unavailable)?;
    for_binding(db, profile, binding)
}

pub(super) fn for_binding(
    db: &Connection,
    profile: &str,
    binding: &super::binding::Binding,
) -> Result<Token> {
    require(db.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))? == 2)?;
    require(
        db.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE sql IS NOT NULL",
            [],
            |r| r.get::<_, i64>(0),
        )? == TABLES.len() as i64,
    )?;
    let context = context_hash(&serde_json::to_vec(&super::binding::Anchor::single(
        profile, binding,
    ))?)?;
    let mut digest = Sha256::new();
    digest.update(b"waing/package/v2\0");
    digest.update(context.as_bytes());
    for (table, ddl, key_columns) in TABLES {
        require(
            db.query_row(
                "SELECT sql FROM sqlite_schema WHERE name=? AND type='table'",
                [table],
                |r| r.get::<_, String>(0),
            )? == ddl,
        )?;
        let mut stmt = db.prepare(&format!("SELECT * FROM {table} NOT INDEXED"))?;
        let columns = stmt.column_count();
        let mut encoded = std::collections::BTreeMap::new();
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let mut key = Vec::new();
            let mut data = Vec::new();
            for i in 0..columns {
                let value = row.get_ref(i)?;
                if i < key_columns {
                    require(
                        matches!(value, ValueRef::Text(_))
                            || (table == "decisions"
                                && matches!(value,ValueRef::Integer(n) if n>0)),
                    )?;
                    encode(value, &mut key)?;
                }
                encode(value, &mut data)?;
            }
            require(encoded.insert(key, data).is_none())?;
        }
        digest.update((table.len() as u64).to_be_bytes());
        digest.update(table.as_bytes());
        digest.update((encoded.len() as u64).to_be_bytes());
        for data in encoded.into_values() {
            digest.update(data);
        }
    }
    let (seq, id): (i64, String) = db.query_row(
        "SELECT seq,txid FROM decisions ORDER BY seq DESC LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    require(seq > 0 && uuid(&id))?;
    Ok(Token(context, seq, id, format!("{:x}", digest.finalize())))
}
impl Proof {
    pub fn classify(&self, db: &Connection, state: &BindingState) -> Result<Token> {
        let actual = token(db, state)?;
        if self == &Self::stable(actual.clone()) {
            return Ok(actual);
        }
        let Self(2, phase, a, Some(b), Some(operation)) = self else {
            return Err(PackageError::Conflict);
        };
        require(
            phase == "intent"
                && a.0 == b.0
                && a.1 > 0
                && a.1.checked_add(1) == Some(b.1)
                && a.2 != b.2
                && uuid(&a.2)
                && uuid(&b.2)
                && !operation.trim().is_empty(),
        )?;
        if &actual == a {
            return Err(PackageError::Unknown);
        }
        if &actual == b {
            let op: String =
                db.query_row("SELECT op FROM decisions WHERE seq=?", [b.1], |r| r.get(0))?;
            require(&op == operation)?;
            return Err(PackageError::Pending);
        }
        Err(PackageError::Conflict)
    }
}
pub(super) fn verify(db: &Connection, state: &BindingState) -> Result<()> {
    Proof::read(state)?.classify(db, state).map(|_| ())
}
