//! Persist one built-in theme in the personal settings document. Cooperate
//! with the Python writer's stable sidecar lock and re-read after locking.
use std::{fs,io::{self,Read,Write}};

#[cfg(unix)]
pub(crate) fn select(name:&str) -> io::Result<()> {
    let denied=||io::Error::from(io::ErrorKind::PermissionDenied);
    if !waing_host::terminal::Display::themes().contains(&name) { return Err(denied()); }
    let root=super::agent_dir().ok_or_else(denied)?;
    update(&root,"settings.json",|document| {
        let fields=document.as_object_mut().ok_or_else(denied)?;
        fields.insert("theme".into(),name.into());
        Ok(())
    })
}

#[cfg(unix)]
pub(super) fn update(root:&std::path::Path,file:&str,
    change:impl FnOnce(&mut serde_json::Value)->io::Result<()>) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt,MetadataExt,OpenOptionsExt,PermissionsExt};
    let denied=||io::Error::from(io::ErrorKind::PermissionDenied);
    if !matches!(file,"settings.json"|"trust.json") { return Err(denied()); }
    fs::DirBuilder::new().recursive(true).mode(0o700).create(&root)?;
    let root=fs::canonicalize(root)?;
    let identity=|m:&fs::Metadata|(m.dev(),m.ino(),m.len(),m.mtime(),m.mtime_nsec(),m.ctime(),m.ctime_nsec());
    let folder=fs::File::open(&root)?;
    let original=folder.metadata()?;
    // SAFETY: geteuid takes no arguments and has no preconditions.
    let uid=unsafe { libc::geteuid() };
    if !original.is_dir() || original.uid()!=uid || original.mode()&0o022!=0 { return Err(denied()); }
    let flags=libc::O_NOFOLLOW|libc::O_NONBLOCK;
    let lock_path=root.join(format!("{file}.lock"));
    let lock=fs::OpenOptions::new().write(true).create(true).mode(0o600)
        .custom_flags(flags).open(&lock_path)?;
    let locked=lock.metadata()?;
    if !locked.is_file() || locked.nlink()!=1 || locked.uid()!=uid { return Err(denied()); }
    lock.try_lock().map_err(|_|io::Error::from(io::ErrorKind::WouldBlock))?;
    let path=root.join(file);
    let (mut document,before)=match fs::OpenOptions::new().read(true).custom_flags(flags).open(&path) {
        Ok(file)=>{
            let meta=file.metadata()?;
            if !meta.is_file() || meta.nlink()!=1 || meta.uid()!=uid || meta.mode()&0o200==0 {
                return Err(denied());
            }
            let mut bytes=Vec::new();
            file.take(8*1024*1024+1).read_to_end(&mut bytes)?;
            if bytes.len()>8*1024*1024 { return Err(denied()); }
            let document=serde_json::from_slice::<serde_json::Value>(&bytes)
                .map_err(|_|io::Error::from(io::ErrorKind::InvalidData))?;
            (document,Some(meta))
        }
        Err(e) if e.kind()==io::ErrorKind::NotFound=>(serde_json::json!({}),None),
        Err(e)=>return Err(e),
    };
    change(&mut document)?;
    let mut tmp=tempfile::NamedTempFile::new_in(&root)?;
    serde_json::to_writer_pretty(&mut tmp,&document).map_err(io::Error::other)?;
    tmp.write_all(b"\n")?;
    if let Some(meta)=&before {
        tmp.as_file().set_permissions(fs::Permissions::from_mode(meta.mode()&0o777))?;
    }
    tmp.as_file().sync_all()?;
    let current=fs::symlink_metadata(&root)?;
    let guard=fs::symlink_metadata(&lock_path)?;
    if (current.dev(),current.ino())!=(original.dev(),original.ino()) ||
        (guard.dev(),guard.ino(),guard.nlink())!=(locked.dev(),locked.ino(),1) { return Err(denied()); }
    if let Some(meta)=before {
        if identity(&fs::symlink_metadata(&path)?)!=identity(&meta) { return Err(denied()); }
        tmp.persist(path).map_err(|e|e.error)?;
    } else {
        tmp.persist_noclobber(path).map_err(|e|e.error)?;
    }
    folder.sync_all()
}

#[cfg(not(unix))]
pub(crate) fn select(_: &str) -> io::Result<()> { Err(io::ErrorKind::Unsupported.into()) }
