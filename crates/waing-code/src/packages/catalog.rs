use super::{
    PackageError, Record, Result, Scope,
    binding::{BindingState, regular},
    require,
};

use sha2::{Digest, Sha256};
use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};
fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}
pub(super) fn manifest(payload: &Path) -> Result<String> {
    require(fs::symlink_metadata(payload)?.is_dir())?;
    let mut stack = vec![payload.to_owned()];
    let mut records = vec![];
    while let Some(dir) = stack.pop() {
        for item in fs::read_dir(dir)? {
            let p = item?.path();
            let name = p
                .strip_prefix(payload)
                .ok()
                .and_then(Path::to_str)
                .ok_or(PackageError::Unavailable)?
                .to_owned();
            let m = fs::symlink_metadata(&p)?;
            let (kind, hash) = if m.is_file() {
                ("file", digest(&fs::read(&p)?))
            } else if m.is_dir() {
                stack.push(p);
                ("dir", String::new())
            } else if m.is_symlink() {
                (
                    "link",
                    digest(fs::read_link(p)?.as_os_str().as_encoded_bytes()),
                )
            } else {
                return Err(PackageError::Unavailable);
            };
            records.push((name, kind, m.permissions().mode() & 0o7777, hash));
        }
    }
    records.sort_unstable();
    Ok(digest(&serde_json::to_vec(&records)?))
}

pub(super) struct View {
    pub records: Vec<Record>,
    pub document: serde_json::Value,
    /// The settings file no longer holds `document`.
    pub edited: bool,
}

pub(super) fn roster(
    db: &rusqlite::Connection,
    profile: &str,
    global: &super::binding::Binding,
) -> Result<super::binding::Anchor> {
    use rusqlite::OptionalExtension;
    let latest: Option<String> = db
        .query_row(
            "SELECT request FROM decisions WHERE op GLOB 'roster:*' ORDER BY seq DESC LIMIT 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match latest {
        None => Ok(super::binding::Anchor::single(profile, global)),
        Some(bytes) => Ok(serde_json::from_str(&bytes)?),
    }
}
pub(super) fn read(state: &BindingState) -> Result<View> {
    let view = load(state)?;
    require(!view.edited)?;
    Ok(view)
}
/// The verified catalog, even if settings were edited by hand since.
pub(super) fn load(state: &BindingState) -> Result<View> {
    let Some((profile, b)) = &state.active else {
        return Ok(View {
            records: vec![],
            document: serde_json::json!({}),
            edited: false,
        });
    };
    let path = b.settings.with_file_name(".package-catalog.sqlite3");
    require(
        matches!(fs::symlink_metadata(path.with_file_name(".package-transition")),Err(e) if e.kind()==std::io::ErrorKind::NotFound),
    )?;
    regular(&path)?;
    let mut snapshot = super::snapshot::Snapshot::enrolled(state)?;
    let tx = snapshot.db.transaction()?;
    super::proof::verify(&tx, state)?;
    if b.scope == "global" {
        require(state.anchor.as_ref() == Some(&roster(&tx, profile, b)?))?;
    }
    let (catalog, owner, epoch, high): (String, String, i64, i64) = tx.query_row(
        "SELECT catalog_uuid,profile_uuid,epoch,high_water
         FROM meta WHERE (SELECT count(*) FROM meta)=1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )?;
    require(
        catalog == b.catalog && owner == *profile && u64::try_from(epoch).ok() == Some(b.epoch),
    )?;
    let (revision, doc, hash): (i64, Vec<u8>, String) = tx.query_row(
        "SELECT revision,document,digest FROM bindings
         WHERE id=?1 AND scope=?3 AND root=?2
         AND (SELECT count(*) FROM bindings WHERE id=?1)=1",
        rusqlite::params![
            b.id,
            b.root.to_str().ok_or(PackageError::Unavailable)?,
            b.scope
        ],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    regular(&b.settings)?;
    require(revision >= 0 && revision <= high && digest(&doc) == hash)?;
    let edited = fs::read(&b.settings)? != doc;
    let mut query = tx.prepare(
        "SELECT raw,version,serving,generation,digest,revision,ordinal
         FROM installs WHERE binding=? ORDER BY ordinal",
    )?;
    let mut rows = query.query([&b.id])?;
    let mut result = vec![];
    let mut previous = None;
    while let Some(row) = rows.next()? {
        let serving = PathBuf::from(row.get::<_, String>(2)?);
        let generation: String = row.get(3)?;
        let ordinal: i64 = row.get(6)?;
        require(
            ordinal >= 0
                && previous.is_none_or(|n| n < ordinal)
                && (0..=revision).contains(&row.get::<_, i64>(5)?),
        )?;
        previous = Some(ordinal);
        require(
            serving.parent() == Some(b.root.as_path())
                && generation.strip_prefix(".generation-").is_some_and(|s| {
                    s.len() == 32
                        && s.bytes()
                            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
                }),
        )?;
        let relative = Path::new(&generation).join("payload");
        require(
            fs::read_link(&serving)? == relative
                && fs::symlink_metadata(b.root.join(&generation))?.is_dir(),
        )?;
        require(manifest(&b.root.join(&relative))? == row.get::<_, String>(4)?)?;
        result.push(Record {
            _lease: Some(super::generations::pin(&b.root.join(&generation))?),
            payload: b.root.join(relative),
            source: row.get(0)?,
            scope: if b.scope == "global" {
                Scope::Global
            } else {
                Scope::Project
            },
            path: serving,
            version: row.get(1)?,
        });
    }
    Ok(View {
        records: result,
        document: serde_json::from_slice(&doc)?,
        edited,
    })
}
