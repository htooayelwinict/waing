//! Project committed metadata into private per-ID homes.
use crate::{Result, fault};
use nix::unistd::geteuid;
use serde_json::Value;
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::Path;

fn fail<T>(_: T) -> waing_bots_wire::Fault {
    fault("home_error")
}

fn exists(path: &Path, dir: bool) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(meta)
            if meta.uid() == geteuid().as_raw()
                && (if dir {
                    meta.is_dir() && meta.mode() & 0o722 == 0o700
                } else {
                    meta.is_file() && meta.nlink() == 1
                }) =>
        {
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        _ => Err(fault("access_denied")),
    }
}

fn mkdir(path: &Path) -> Result<()> {
    if !exists(path, true)? {
        #[cfg(test)]
        if let Some(f) = BEFORE_MKDIR.take() {
            f();
        }
        match fs::DirBuilder::new().mode(0o700).create(path) {
            Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(fail(e)),
            _ => (),
        }
        if !exists(path, true)? {
            return Err(denied(()));
        }
    }
    Ok(())
}

fn seed(path: &Path, bytes: &[u8]) -> Result<()> {
    if exists(path, false)? {
        return Ok(());
    }
    let dir = path.parent().ok_or_else(|| fault("home_error"))?;
    write_temp(dir, bytes)?
        .persist_noclobber(path)
        .map_err(fail)?;
    Ok(())
}

fn write_temp(dir: &Path, bytes: &[u8]) -> Result<tempfile::NamedTempFile> {
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(fail)?;
    file.write_all(bytes).map_err(fail)?;
    file.as_file().sync_all().map_err(fail)?;
    Ok(file)
}

#[cfg(test)]
thread_local! {
    static FAIL_SYNC: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[test]
fn pending_rename_requires_parent_sync_even_if_already_visible() {
    let state = crate::test_profile();
    let id = "a".repeat(32);
    let bot = serde_json::json!({"id":id,"name":"test"});
    project(state.path(), &id, "create", Some(bot.clone()), None).unwrap();
    FAIL_SYNC.set(Some(state.path().join("homes")));
    let result = project(state.path(), &id, "create", Some(bot), None);
    FAIL_SYNC.set(None);
    assert_eq!(result.unwrap_err().code, "home_error");
}

fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(test)]
    if FAIL_SYNC.with_borrow(|path| {
        path.as_deref().is_some_and(|p| {
            p.metadata().is_ok_and(|m| {
                dir.metadata()
                    .is_ok_and(|d| d.dev() == m.dev() && d.ino() == m.ino())
            })
        })
    }) {
        return Err(fault("home_error"));
    }
    File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(fail)
}

#[cfg(test)]
thread_local! {
    pub(crate) static AFTER_TREE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_DESCENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_DESCENT: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_MKDIR: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_MARKER_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_RENAME: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static BEFORE_PUBLICATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    pub(crate) static AFTER_PREPARATION: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
    static AFTER_OWNERSHIP: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[test]
fn metadata_write_never_overwrites_swapped_directory() {
    let root = crate::test_profile();
    let id = "c".repeat(32);
    let bot = serde_json::json!({"id":id,"name":"original"});
    project(root.path(), &id, "create", Some(bot), None).unwrap();
    let home = root.path().join("homes").join(&id);
    let swap = home.clone();
    AFTER_OWNERSHIP.set(Some(Box::new(move || {
        fs::rename(&swap, swap.with_file_name("moved")).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&swap).unwrap();
        fs::write(swap.join("bot.json"), "preserve").unwrap();
    })));
    let updated = serde_json::json!({"id":id,"name":"rename"});
    let result = project(root.path(), &id, "update", Some(updated), None);
    assert_eq!(
        fs::read_to_string(home.join("bot.json")).unwrap(),
        "preserve"
    );
    assert_eq!(result.unwrap_err().code, "home_conflict");
    assert_eq!(fs::read_dir(home).unwrap().count(), 1);
}

fn read_marker(path: &Path) -> Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
        .map_err(denied)?;
    let meta = file.metadata().map_err(denied)?;
    if !meta.is_file() || meta.uid() != geteuid().as_raw() || meta.nlink() != 1 {
        return Err(denied(()));
    }
    let mut bytes = Vec::new();
    file.take(65537).read_to_end(&mut bytes).map_err(fail)?;
    let live = path.symlink_metadata().map_err(denied)?;
    if bytes.len() > 65536 || (meta.dev(), meta.ino()) != (live.dev(), live.ino()) {
        return Err(fault("home_conflict"));
    }
    Ok(bytes)
}

fn owned(home: &Path, id: &str) -> Result<()> {
    let path = home.join("bot.json");
    if !exists(&path, false)? {
        return Err(fault("home_conflict"));
    }
    #[cfg(test)]
    if let Some(f) = BEFORE_MARKER_READ.take() {
        f();
    }
    let data: Value =
        serde_json::from_slice(&read_marker(&path)?).map_err(|_| fault("home_conflict"))?;
    if data["id"] != id {
        return Err(fault("home_conflict"));
    }
    #[cfg(test)]
    if let Some(swap) = AFTER_OWNERSHIP.take() {
        swap();
    }
    Ok(())
}

pub(crate) fn home_parent(state: &Path, create: bool) -> Result<File> {
    let homes = state.join("homes");
    if create {
        mkdir(&homes)?;
    } else if !exists(&homes, true)? {
        return Err(fault("home_conflict"));
    }
    let root = File::open(state).map_err(denied)?;
    let parent = open_dir(&root, c"homes")?;
    if create {
        check_parent(state, &parent)?;
        initialize_generation(&parent)?;
    }
    verify_parent(state, &parent)?;
    Ok(parent)
}

pub fn verify_parent(state: &Path, parent: &File) -> Result<String> {
    check_parent(state, parent)?;
    directory_key(parent)
}
fn check_parent(state: &Path, parent: &File) -> Result<()> {
    let pinned = parent.metadata().map_err(denied)?;
    let current = state
        .join("homes")
        .symlink_metadata()
        .map_err(|_| fault("home_conflict"))?;
    if !current.is_dir() || (pinned.dev(), pinned.ino()) != (current.dev(), current.ino()) {
        return Err(fault("home_conflict"));
    }
    if pinned.uid() != geteuid().as_raw() || pinned.mode() & 0o722 != 0o700 {
        return Err(denied(()));
    }
    Ok(())
}

pub fn prepare_creation(state: &Path) -> Result<File> {
    home_parent(state, true)
}

fn identity(path: &Path) -> Result<String> {
    let meta = path.symlink_metadata().map_err(fail)?;
    Ok(format!("{}:{}", meta.dev(), meta.ino()))
}

fn denied<T>(_: T) -> waing_bots_wire::Fault {
    fault("access_denied")
}

fn same_mount(root: &File, child: &File) -> Result<()> {
    if !mount_matches(root, child)? {
        return Err(fault("access_denied"));
    }
    Ok(())
}

fn mount_matches(root: &File, child: &File) -> Result<bool> {
    #[cfg(test)]
    if let Some((inode, unknown)) = MOUNT_FAULT.get()
        && child.metadata().map_err(denied)?.ino() == inode
    {
        return if unknown { Err(denied(())) } else { Ok(false) };
    }
    #[cfg(target_os = "linux")]
    let same = mount_id(root)? == mount_id(child)?;
    #[cfg(target_os = "macos")]
    let same = {
        use nix::sys::statfs::fstatfs;
        fstatfs(root).map_err(denied)?.filesystem_id()
            == fstatfs(child).map_err(denied)?.filesystem_id()
    };
    Ok(same)
}

#[cfg(target_os = "linux")]
fn mount_id(file: &File) -> Result<u64> {
    use std::os::fd::AsRawFd;
    // st_dev cannot distinguish a bind mount on the same filesystem.
    fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))
        .map_err(denied)?
        .lines()
        .find_map(|line| line.strip_prefix("mnt_id:"))
        .and_then(|value| value.trim().parse().ok())
        .ok_or_else(|| fault("access_denied"))
}

fn open_dir(parent: &File, name: &std::ffi::CStr) -> Result<File> {
    use nix::fcntl::{OFlag, openat};
    let flags = OFlag::O_DIRECTORY | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW | OFlag::O_RDONLY;
    let dir =
        File::from(openat(parent, name, flags, nix::sys::stat::Mode::empty()).map_err(denied)?);
    same_mount(parent, &dir)?;
    Ok(dir)
}

fn is_marker(depth: usize, keep_marker: Option<u64>, inode: impl Into<u64>) -> bool {
    depth == 0 && keep_marker == Some(inode.into())
}

#[test]
fn marker_identity_handles_both_inode_widths() {
    assert!(is_marker(0, Some(u64::from(u32::MAX)), u32::MAX));
    assert!(is_marker(0, Some(u64::MAX), u64::MAX));
    assert!(!is_marker(0, Some(u64::MAX), u32::MAX));
    assert!(!is_marker(1, Some(5), 5u32));
}

struct Removal<'a> {
    marker: u64,
    verify: &'a dyn Fn() -> Result<()>,
}

// Use descriptor-relative lookups and never follow links between the check and
// descent. Validate the entire tree before commit and before touching recovery
// contents, then repeat the mount checks during deletion.
fn walk(dir: &File, depth: usize, removal: Option<&Removal<'_>>) -> Result<()> {
    use nix::fcntl::AtFlags;
    use nix::sys::stat::fstatat;
    use nix::unistd::{AccessFlags, faccessat};
    use nix::unistd::{UnlinkatFlags, unlinkat};
    let meta = dir.metadata().map_err(denied)?;
    if meta.uid() != geteuid().as_raw() || meta.mode() & 0o700 != 0o700 {
        return Err(denied(()));
    }
    faccessat(
        dir,
        c".",
        AccessFlags::W_OK | AccessFlags::X_OK,
        AtFlags::empty(),
    )
    .map_err(denied)?;
    if depth > 128 {
        return Err(fault("access_denied"));
    }
    let mut entries = nix::dir::Dir::openat(
        dir,
        c".",
        nix::fcntl::OFlag::O_DIRECTORY | nix::fcntl::OFlag::O_CLOEXEC,
        nix::sys::stat::Mode::empty(),
    )
    .map_err(denied)?;
    for entry in entries.iter() {
        let entry = entry.map_err(denied)?;
        let name = entry.file_name();
        if name == c"." || name == c".." {
            continue;
        }
        let stat = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(denied)?;
        if let Some(guard) = removal {
            if is_marker(depth, Some(guard.marker), stat.st_ino) {
                continue;
            }
            if depth == 0 && name == c"bot.json" {
                return Err(fault("home_conflict"));
            }
        }
        let kind = if (stat.st_mode & nix::libc::S_IFMT) == nix::libc::S_IFDIR {
            #[cfg(test)]
            if removal.is_some()
                && name == c"memory"
                && let Some(swap) = BEFORE_DESCENT.take()
            {
                swap();
            }
            let child = open_dir(dir, name)?;
            #[cfg(test)]
            if removal.is_some()
                && name == c"memory"
                && let Some(swap) = AFTER_DESCENT.take()
            {
                swap();
            }
            let opened = nix::sys::stat::fstat(&child).map_err(denied)?;
            if (opened.st_dev, opened.st_ino) != (stat.st_dev, stat.st_ino) {
                return Err(fault("home_conflict"));
            }
            if let Some(parent) = removal {
                // Check every ancestor mapping before a descendant is unlinked.
                let verify = || {
                    (parent.verify)()?;
                    let live = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(denied)?;
                    if (live.st_dev, live.st_ino) != (opened.st_dev, opened.st_ino) {
                        return Err(fault("home_conflict"));
                    }
                    Ok(())
                };
                verify()?;
                walk(
                    &child,
                    depth + 1,
                    Some(&Removal {
                        marker: parent.marker,
                        verify: &verify,
                    }),
                )?;
            } else {
                walk(&child, depth + 1, None)?;
            }
            UnlinkatFlags::RemoveDir
        } else {
            #[cfg(target_os = "linux")]
            {
                use nix::fcntl::{OFlag, openat};
                let file = File::from(
                    openat(
                        dir,
                        name,
                        OFlag::O_PATH | OFlag::O_CLOEXEC | OFlag::O_NOFOLLOW,
                        nix::sys::stat::Mode::empty(),
                    )
                    .map_err(denied)?,
                );
                same_mount(dir, &file)?;
            }
            UnlinkatFlags::NoRemoveDir
        };
        if let Some(guard) = removal {
            (guard.verify)()?;
            let live = fstatat(dir, name, AtFlags::AT_SYMLINK_NOFOLLOW).map_err(denied)?;
            if (live.st_dev, live.st_ino) != (stat.st_dev, stat.st_ino) {
                return Err(fault("home_conflict"));
            }
            unlinkat(dir, name, kind).map_err(fail)?;
        }
    }
    Ok(())
}

fn checked_tree(state: &Path, homes: &File, path: &Path, key: &str) -> Result<File> {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.file_name().ok_or_else(|| denied(()))?.as_bytes())
        .map_err(denied)?;
    let dir = open_dir(homes, &name)?;
    if home_key(homes, &dir)? != key {
        return Err(fault("home_conflict"));
    }
    walk(&dir, 0, None)?;
    #[cfg(test)]
    if let Some(swap) = AFTER_TREE.take() {
        swap();
    }
    verify_entry(state, homes, path, &dir)?;
    Ok(dir)
}

fn verify_entry(state: &Path, parent: &File, path: &Path, dir: &File) -> Result<()> {
    for (name, handle) in [(state.join("homes"), parent), (path.to_path_buf(), dir)] {
        let verified = handle.metadata().map_err(denied)?;
        let live = name
            .symlink_metadata()
            .map_err(|_| fault("home_conflict"))?;
        if !live.is_dir() || (verified.dev(), verified.ino()) != (live.dev(), live.ino()) {
            return Err(fault("home_conflict"));
        }
    }
    Ok(())
}

pub fn preflight(state: &Path, parent: &File, id: &str) -> Result<File> {
    let dir = validate_update(state, parent, id)?;
    walk(&dir, 0, None)?;
    #[cfg(test)]
    if let Some(swap) = AFTER_TREE.take() {
        swap();
    }
    owned(&crate::ipc::short_path(&dir)?, id)?;
    verify_home(state, parent, id, &dir)?;
    Ok(dir)
}

pub fn verify_home(state: &Path, parent: &File, id: &str, dir: &File) -> Result<()> {
    verify_entry(
        state,
        parent,
        &crate::ipc::short_path(parent)?.join(id),
        dir,
    )
}

// Store a random generation on the directory itself, independent of clock
// resolution. A rename preserves it, copying bot.json alone cannot recreate it.
const GENERATION: &std::ffi::CStr = c"user.waing.generation";

fn initialize_generation(dir: &File) -> Result<()> {
    use nix::libc;
    use std::io::Read;
    use std::os::fd::AsRawFd;
    let mut token = [0u8; 16];
    File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut token))
        .map_err(fail)?;
    // SAFETY: the directory descriptor, NUL-terminated name and buffer live
    // through this call. CREATE never replaces a concurrent winner's token.
    let rc = unsafe {
        libc::fsetxattr(
            dir.as_raw_fd(),
            GENERATION.as_ptr(),
            token.as_ptr().cast(),
            token.len(),
            #[cfg(target_os = "macos")]
            0,
            libc::XATTR_CREATE,
        )
    };
    if rc != 0 {
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::AlreadyExists {
            return Err(fail(e));
        }
    }
    dir.sync_all().map_err(fail)
}

fn directory_key(dir: &File) -> Result<String> {
    use std::os::fd::AsRawFd;
    let mut token = [0u8; 16];
    // SAFETY: the call can write at most the supplied buffer length.
    let len = unsafe {
        nix::libc::fgetxattr(
            dir.as_raw_fd(),
            GENERATION.as_ptr(),
            token.as_mut_ptr().cast(),
            token.len(),
            #[cfg(target_os = "macos")]
            0,
            #[cfg(target_os = "macos")]
            0,
        )
    };
    if len != token.len() as isize {
        return Err(fault("home_conflict"));
    }
    let meta = dir.metadata().map_err(fail)?;
    let birth = meta
        .created()
        .map_err(fail)?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(fail)?;
    Ok(format!(
        "{}:{}:{:032x}",
        meta.ino(),
        birth.as_nanos(),
        u128::from_be_bytes(token)
    ))
}

pub fn home_key(parent: &File, dir: &File) -> Result<String> {
    Ok(format!(
        "{}/{}",
        directory_key(parent)?,
        directory_key(dir)?
    ))
}

pub fn validate_update(state: &Path, parent: &File, id: &str) -> Result<File> {
    if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(fault("home_conflict"));
    }
    let homes = crate::ipc::short_path(parent)?;
    if !exists(&homes.join(id), true)? {
        return Err(fault("home_conflict"));
    }
    let name = std::ffi::CString::new(id).map_err(denied)?;
    let dir = open_dir(parent, &name)?;
    let home = crate::ipc::short_path(&dir)?;
    owned(&home, id)?;
    exists(&home.join("memory"), true)?;
    exists(&home.join("SOUL.md"), false)?;
    exists(&home.join("MEMORY.md"), false)?;
    if exists(&homes.join(format!(".delete-{id}")), true)? {
        return Err(fault("home_conflict"));
    }
    verify_home(state, parent, id, &dir)?;
    Ok(dir)
}

#[cfg(test)]
fn project(
    state: &Path,
    id: &str,
    kind: &str,
    bot: Option<Value>,
    home_identity: Option<&str>,
) -> Result<()> {
    if kind == "create" && home_identity.is_none() {
        let homes = state.join("homes");
        for path in [homes.join(id), homes.join(format!(".create-{id}"))] {
            if path.join("bot.json").is_file() {
                let parent = home_parent(state, false)?;
                let dir = File::open(path).map_err(denied)?;
                return project_at(
                    state,
                    id,
                    kind,
                    bot,
                    Some(&home_key(&parent, &dir)?),
                    None,
                    |_| Ok(()),
                );
            }
        }
    }
    if kind == "update" {
        let parent = home_parent(state, false)?;
        let dir = File::open(state.join("homes").join(id)).map_err(denied)?;
        return project_at(
            state,
            id,
            kind,
            bot,
            Some(&home_key(&parent, &dir)?),
            None,
            |_| Ok(()),
        );
    }
    project_at(state, id, kind, bot, home_identity, None, |_| Ok(()))
}

fn rename_exclusive(parent: &File, source: &Path, dest: &Path) -> Result<()> {
    use nix::libc;
    use std::os::fd::AsRawFd;
    let name = |path: &Path| {
        std::ffi::CString::new(
            path.file_name()
                .ok_or_else(|| denied(()))?
                .as_encoded_bytes(),
        )
        .map_err(denied)
    };
    let from = name(source)?;
    let to = name(dest)?;
    let fd = parent.as_raw_fd();
    // SAFETY: Both names are single NUL-terminated components and the
    // directory handle stays open for the duration of the system call.
    #[cfg(target_os = "macos")]
    let result =
        unsafe { libc::renameatx_np(fd, from.as_ptr(), fd, to.as_ptr(), libc::RENAME_EXCL) };
    #[cfg(target_os = "linux")]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            fd,
            from.as_ptr(),
            fd,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::AlreadyExists {
        Err(fault("home_conflict"))
    } else {
        Err(fail(error))
    }
}

pub fn project_at(
    state: &Path,
    id: &str,
    kind: &str,
    bot: Option<Value>,
    home_identity: Option<&str>,
    parent_inode: Option<&str>,
    claim: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    if id.len() != 32 || !id.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(fault("home_conflict"));
    }
    let parent = home_parent(state, kind == "create" && parent_inode.is_none())?;
    let live = verify_parent(state, &parent)?;
    if parent_inode.is_some_and(|expected| expected != live) {
        return Err(fault("home_conflict"));
    }
    let homes = crate::ipc::short_path(&parent)?;
    let home = homes.join(id);
    let present = exists(&home, true)?;
    if matches!(kind, "delete" | "emptied") {
        if bot.is_some() || (kind == "emptied" && present) {
            return Err(fault("home_conflict"));
        }
        let key = home_identity.ok_or_else(|| fault("home_conflict"))?;
        if key.split_once('/').map(|(p, _)| p) != Some(live.as_str()) {
            return Err(fault("home_conflict"));
        }
        let trash = homes.join(format!(".delete-{id}"));
        if present {
            if exists(&trash, true)? {
                return Err(fault("home_conflict"));
            }
            let dir = checked_tree(state, &parent, &home, key)?;
            let pinned = crate::ipc::short_path(&dir)?;
            owned(&pinned, id)?;
            verify_entry(state, &parent, &home, &dir)?;
            #[cfg(test)]
            if let Some(f) = BEFORE_RENAME.take() {
                f();
            }
            rename_exclusive(&parent, &home, &trash)?;
        }
        if exists(&trash, true)? {
            // Recovery may resume immediately after the rename.
            sync_dir(&homes)?;
            let dir = checked_tree(state, &parent, &trash, key)?;
            let pinned = crate::ipc::short_path(&dir)?;
            verify_entry(state, &parent, &trash, &dir)?;
            let marker = pinned.join("bot.json");
            if kind == "emptied" && fs::read_dir(&pinned).map_err(fail)?.next().is_some() {
                return Err(fault("home_conflict"));
            }
            if exists(&marker, false)? {
                let marker_key = identity(&marker)?;
                let marker_inode = marker.symlink_metadata().map_err(fail)?.ino();
                owned(&pinned, id)?;
                let verify = || {
                    verify_entry(state, &parent, &trash, &dir)?;
                    if identity(&marker)? != marker_key {
                        return Err(fault("home_conflict"));
                    }
                    owned(&pinned, id)
                };
                verify()?;
                walk(
                    &dir,
                    0,
                    Some(&Removal {
                        marker: marker_inode,
                        verify: &verify,
                    }),
                )?;
                dir.sync_all().map_err(fail)?;
                verify()?;
                nix::unistd::unlinkat(&dir, c"bot.json", nix::unistd::UnlinkatFlags::NoRemoveDir)
                    .map_err(fail)?;
            }
            // An unmarked directory is removable only when already empty.
            verify_entry(state, &parent, &trash, &dir)?;
            if fs::read_dir(&pinned).map_err(fail)?.next().is_some() {
                return Err(fault("home_conflict"));
            }
            dir.sync_all().map_err(fail)?;
            if kind == "delete" {
                claim(key)?;
            }
            verify_entry(state, &parent, &trash, &dir)?;
            fs::remove_dir(&trash).map_err(|_| fault("home_conflict"))?;
        } else if kind != "emptied" {
            return Err(fault("home_conflict"));
        }
        sync_dir(&homes)?;
        return verify_parent(state, &parent).map(drop);
    }
    let bot = bot.ok_or_else(|| fault("home_conflict"))?;
    let temp = homes.join(format!(".create-{id}"));
    if kind == "create" && present && exists(&temp, true)? {
        return Err(fault("home_conflict"));
    }
    let path = if present {
        &home
    } else if kind == "create" {
        &temp
    } else {
        return Err(fault("home_conflict"));
    };
    if !present {
        verify_parent(state, &parent)?;
        if home_identity.is_some() && !exists(path, true)? {
            return Err(fault("home_conflict"));
        }
        mkdir(path)?;
    }

    let name = std::ffi::CString::new(
        path.file_name()
            .ok_or_else(|| denied(()))?
            .as_encoded_bytes(),
    )
    .map_err(denied)?;
    let directory = open_dir(&parent, &name)?;
    let dir = &crate::ipc::short_path(&directory)?;
    verify_entry(state, &parent, path, &directory)?;
    let unclaimed = kind == "create" && home_identity.is_none();
    if unclaimed {
        if present || fs::read_dir(dir).map_err(fail)?.next().is_some() {
            return Err(fault("home_conflict"));
        }
        initialize_generation(&directory)?;
    }
    let opened = home_key(&parent, &directory)?;
    if home_identity.is_some_and(|expected| expected != opened)
        || (kind == "update" && home_identity.is_none())
    {
        return Err(fault("home_conflict"));
    }
    let metadata = dir.join("bot.json");
    let encoded = bot.to_string();
    let has_marker = exists(&metadata, false)?;
    if unclaimed {
        if has_marker || fs::read_dir(dir).map_err(fail)?.next().is_some() {
            return Err(fault("home_conflict"));
        }
        sync_dir(&homes)?;
        verify_entry(state, &parent, path, &directory)?;
        claim(&opened)?;
    }
    enum Marker {
        Existing(String),
        Seeded(File),
    }
    let initial = if present || has_marker {
        let previous = identity(&metadata)?;
        owned(dir, id)?;
        verify_entry(state, &parent, path, &directory)?;
        Marker::Existing(previous)
    } else {
        // No seed can precede this durable marker. Refuse unmarked user files.
        if fs::read_dir(dir).map_err(fail)?.next().is_some() {
            return Err(fault("home_conflict"));
        }
        let pending = write_temp(&homes, encoded.as_bytes())?;
        verify_entry(state, &parent, path, &directory)?;
        let seeded = pending.persist_noclobber(&metadata).map_err(fail)?;
        sync_dir(dir)?;
        Marker::Seeded(seeded)
    };
    mkdir(&dir.join("memory"))?;
    let name = bot["name"].as_str().ok_or_else(|| fault("home_conflict"))?;
    seed(&dir.join("SOUL.md"), format!("# {name}\n").as_bytes())?;
    seed(
        &dir.join("MEMORY.md"),
        b"# Memory\n\nOne line per fact, newest first. Longer notes go in memory/<topic>.md.\n",
    )?;
    #[cfg(test)]
    if let Some(f) = BEFORE_PUBLICATION.take() {
        f();
    }
    let marker = match initial {
        Marker::Seeded(seeded) => seeded,
        Marker::Existing(previous) => {
            let pending = write_temp(dir, encoded.as_bytes())?;
            verify_entry(state, &parent, path, &directory)?;
            owned(dir, id)?;
            verify_entry(state, &parent, path, &directory)?;
            if identity(&metadata)? != previous {
                return Err(fault("home_conflict"));
            }
            pending.persist(&metadata).map_err(fail)?
        }
    };
    let verify_marker = || {
        let saved = marker.metadata().map_err(fail)?;
        let current = metadata
            .symlink_metadata()
            .map_err(|_| fault("home_conflict"))?;
        if (saved.dev(), saved.ino()) != (current.dev(), current.ino())
            || !exists(&metadata, false)?
            || current.len() != encoded.len() as u64
            || read_marker(&metadata)? != encoded.as_bytes()
        {
            return Err(fault("home_conflict"));
        }
        Ok(())
    };
    sync_dir(dir)?;
    verify_marker()?;
    verify_entry(state, &parent, path, &directory)?;
    if !present {
        if exists(&home, true)? {
            return Err(fault("home_conflict"));
        }
        #[cfg(test)]
        if let Some(f) = BEFORE_RENAME.take() {
            f();
        }
        rename_exclusive(&parent, &temp, &home)?;
    }
    if kind == "create" {
        if exists(&temp, true)? {
            return Err(fault("home_conflict"));
        }
        sync_dir(&homes)?;
    }
    verify_marker()?;
    verify_entry(state, &parent, &home, &directory)
}

#[cfg(test)]
thread_local! {
    // Simulate a same-device mount or an unavailable mount identity.
    static MOUNT_FAULT: std::cell::Cell<Option<(u64,bool)>> = const { std::cell::Cell::new(None) };
}

#[test]
fn deletion_rejects_unknown_and_foreign_mounts_before_commit_and_on_recovery() {
    for unavailable in [false, true] {
        let root = crate::test_profile();
        let id = "b".repeat(32);
        project(
            root.path(),
            &id,
            "create",
            Some(serde_json::json!({"id":id,"name":"Test"})),
            None,
        )
        .unwrap();
        let home = root.path().join("homes").join(&id);
        let nested = home.join("memory").join("external");
        fs::DirBuilder::new().mode(0o700).create(&nested).unwrap();
        fs::write(nested.join("sentinel"), "keep").unwrap();
        let key = home_key(
            &File::open(home.parent().unwrap()).unwrap(),
            &File::open(&home).unwrap(),
        )
        .unwrap();
        MOUNT_FAULT.set(Some((nested.metadata().unwrap().ino(), unavailable)));
        let before = preflight(root.path(), &home_parent(root.path(), false).unwrap(), &id);
        let trash = home.with_file_name(format!(".delete-{id}"));
        fs::rename(&home, &trash).unwrap();
        let recovery = project(root.path(), &id, "delete", None, Some(&key));
        MOUNT_FAULT.set(None);
        assert_eq!(before.unwrap_err().code, "access_denied");
        assert_eq!(recovery.unwrap_err().code, "access_denied");
        assert_eq!(
            fs::read_to_string(trash.join("memory/external/sentinel")).unwrap(),
            "keep"
        );
        assert!(trash.join("bot.json").is_file());
    }
}

#[test]
fn reject_mounted_roots_before_creating_or_updating() {
    use waing_bots_wire::{Actor, Command, read_frame};
    for case in ["create", "update_parent", "update_bot", "recovery"] {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let homes = host.state.join("homes");
        mkdir(&homes).unwrap();
        let id = "d".repeat(32);
        let home = homes.join(&id);
        let bot = serde_json::json!({"id":id,"name":"Before"});
        let update = case.starts_with("update");
        if update {
            host.db
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO bots(id,name,revision) VALUES(?1,'Before',0)",
                    [&id],
                )
                .unwrap();
            project(&host.state, &id, "create", Some(bot.clone()), None).unwrap();
        }
        let mounted = if case == "update_bot" { &home } else { &homes };
        fs::write(mounted.join("sentinel"), "keep").unwrap();
        MOUNT_FAULT.set(Some((mounted.metadata().unwrap().ino(), false)));
        let result = if case == "recovery" {
            project(&host.state, &id, "create", Some(bot), None)
        } else {
            let target = if update { id.as_str() } else { "local" };
            let action = if update { "bots.update" } else { "bots.create" };
            let data=serde_json::json!({"action":action,"target":target,"name":"After","major":1,"operation_id":"test","expected_revision":0}).to_string();
            let frame = [&(data.len() as u32).to_be_bytes()[..], data.as_bytes()].concat();
            let request = read_frame(&mut &frame[..]).unwrap();
            let actor = Actor {
                bot: target.into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            };
            host.apply(Command { actor, request }).map(|_| ())
        };
        MOUNT_FAULT.set(None);
        assert_eq!(result.unwrap_err().code, "access_denied");
        let values=host.db.lock().unwrap().query_row("SELECT revision,(SELECT count(*) FROM operations),(SELECT count(*) FROM home_changes) FROM settings",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).unwrap();
        assert_eq!(values, (0, 0, 0), "{case}");
        assert_eq!(
            fs::read_to_string(mounted.join("sentinel")).unwrap(),
            "keep"
        );
        assert!(
            !homes
                .read_dir()
                .unwrap()
                .flatten()
                .any(|e| e.file_name().to_string_lossy().starts_with(".create-"))
        );
        assert_eq!(home.exists(), update);
    }
}

#[test]
fn swapped_trash_cannot_authorize_deleting_another_tree() {
    let root = crate::test_profile();
    let id = "a".repeat(32);
    let parent = root.path().join("homes");
    let trash = parent.join(format!(".delete-{id}"));
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&trash)
        .unwrap();
    for path in [&parent, &trash] {
        initialize_generation(&File::open(path).unwrap()).unwrap();
    }
    let key = home_key(
        &File::open(trash.parent().unwrap()).unwrap(),
        &File::open(&trash).unwrap(),
    )
    .unwrap();
    fs::write(trash.join("sentinel"), "keep").unwrap();
    let swap = trash.clone();
    let marker = serde_json::json!({"id":id});
    AFTER_TREE.set(Some(Box::new(move || {
        fs::rename(&swap, swap.with_file_name("moved")).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&swap).unwrap();
        fs::write(swap.join("bot.json"), marker.to_string()).unwrap();
    })));
    let result = project(root.path(), &id, "delete", None, Some(&key));
    assert_eq!(
        fs::read_to_string(parent.join("moved/sentinel")).unwrap(),
        "keep"
    );
    assert!(trash.join("bot.json").is_file());
    assert_eq!(result.unwrap_err().code, "home_conflict");
}

#[test]
fn replacement_parent_is_not_evidence_that_deletion_finished() {
    let root = crate::test_profile();
    let id = "e".repeat(32);
    project(
        root.path(),
        &id,
        "create",
        Some(serde_json::json!({"id":id,"name":"before"})),
        None,
    )
    .unwrap();
    let parent = home_parent(root.path(), false).unwrap();
    let key = home_key(&parent, &preflight(root.path(), &parent, &id).unwrap()).unwrap();
    let original = root.path().join("homes");
    let moved = root.path().join("moved");
    fs::rename(&original, &moved).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&original).unwrap();
    let result = project(root.path(), &id, "delete", None, Some(&key));
    assert_eq!(result.unwrap_err().code, "home_conflict");
    assert!(moved.join(&id).join("bot.json").is_file());
    assert_eq!(fs::read_dir(original).unwrap().count(), 0);
}

#[test]
fn deletion_intent_never_records_a_replacement_from_the_tree_walk() {
    for parent_swap in [false, true] {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let id = "e".repeat(32);
        host.db
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO bots(id,name,revision) VALUES(?1,'Original',0)",
                [&id],
            )
            .unwrap();
        let bot = serde_json::json!({"id":id,"name":"Original"});
        project(&host.state, &id, "create", Some(bot.clone()), None).unwrap();
        let homes = root.path().join("bots/homes");
        let original = homes.join(&id);
        let swap = original.clone();
        AFTER_TREE.set(Some(Box::new(move || {
            let target = if parent_swap {
                swap.parent().unwrap()
            } else {
                &swap
            };
            fs::rename(target, target.with_file_name("moved")).unwrap();
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&swap)
                .unwrap();
            fs::write(swap.join("bot.json"), bot.to_string()).unwrap();
            fs::write(swap.join("sentinel"), "preserve").unwrap();
        })));
        let data=serde_json::json!({"action":"bots.delete","operation_id":"d","target":id,"expected_revision":0,"major":1,"delete_folder":true}).to_string();
        let frame = [&(data.len() as u32).to_be_bytes()[..], data.as_bytes()].concat();
        let request = waing_bots_wire::read_frame(&mut &frame[..]).unwrap();
        let actor = waing_bots_wire::Actor {
            bot: id,
            grant_revision: 0,
            host: "local".into(),
            origin: "terminal".into(),
            person: "owner".into(),
            policy_revision: 0,
            role: "owner".into(),
            tenant: "local".into(),
        };
        let result = host.apply(waing_bots_wire::Command { actor, request });
        assert_eq!(
            fs::read_to_string(original.join("sentinel")).unwrap(),
            "preserve"
        );
        assert_eq!(result.unwrap_err().code, "home_conflict");
        let row=host.db.lock().unwrap().query_row("SELECT revision,(SELECT count(*) FROM operations),(SELECT count(*) FROM bots) FROM settings",[],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,i64>(1)?,r.get::<_,i64>(2)?))).unwrap();
        assert_eq!(row, (0, 0, 1));
    }
}

#[test]
fn swapped_homes_parent_never_clears_the_pending_write() {
    for kind in ["create", "update"] {
        let root = crate::test_profile();
        let id = "f".repeat(32);
        project(
            root.path(),
            &id,
            "create",
            Some(serde_json::json!({"id":id,"name":"first"})),
            None,
        )
        .unwrap();
        let parent = root.path().join("homes");
        let moved = root.path().join("renamed");
        if kind == "create" {
            fs::rename(parent.join(&id), parent.join(format!(".create-{id}"))).unwrap();
        }
        let swap = parent.clone();
        let moved_to = moved.clone();
        AFTER_OWNERSHIP.set(Some(Box::new(move || {
            fs::rename(&swap, &moved_to).unwrap();
            fs::DirBuilder::new().mode(0o700).create(&swap).unwrap();
            fs::write(swap.join("sentinel"), "preserve").unwrap();
        })));
        let result = project(
            root.path(),
            &id,
            kind,
            Some(serde_json::json!({"id":id,"name":"replacement"})),
            None,
        );
        assert_eq!(result.unwrap_err().code, "home_conflict");
        assert_eq!(
            fs::read_to_string(parent.join("sentinel")).unwrap(),
            "preserve"
        );
        let original = if kind == "create" {
            moved.join(format!(".create-{id}"))
        } else {
            moved.join(&id)
        };
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(
                &fs::read(original.join("bot.json")).unwrap()
            )
            .unwrap()["name"],
            "first"
        );
    }
}

#[test]
fn creation_race_rechecks_the_winner_before_proceeding() {
    for valid in [true, false] {
        let root = crate::test_profile();
        let path = root.path().join("homes");
        BEFORE_MKDIR.set(Some(Box::new(move || {
            if valid {
                fs::DirBuilder::new().mode(0o700).create(&path).unwrap();
            } else {
                fs::write(&path, "preserve").unwrap();
            }
        })));
        let result = prepare_creation(root.path());
        if valid {
            result.unwrap();
        } else {
            assert_eq!(result.unwrap_err().code, "access_denied");
            assert_eq!(
                fs::read_to_string(root.path().join("homes")).unwrap(),
                "preserve"
            );
        }
    }
}

#[test]
fn parent_replacement_around_commit_preserves_exact_intent() {
    use std::sync::{Arc, Barrier};
    for during_projection in [false, true] {
        let root = crate::test_profile();
        let host = crate::open(root.path()).unwrap();
        let homes = root.path().join("bots/homes");
        let moved = root.path().join("moved");
        let swap = Arc::new(Barrier::new(2));
        let other = Arc::clone(&swap);
        let pause: Box<dyn FnOnce()> = Box::new(move || {
            other.wait();
            other.wait();
        });
        if during_projection {
            BEFORE_PUBLICATION.set(Some(pause));
        } else {
            AFTER_PREPARATION.set(Some(pause));
        }
        let data=br#"{"action":"bots.create","target":"local","expected_revision":0,"major":1,"operation_id":"pin","name":"Example"}"#;
        let bytes = [&(data.len() as u32).to_be_bytes()[..], data].concat();
        let command = || waing_bots_wire::Command {
            actor: waing_bots_wire::Actor {
                bot: "local".into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            },
            request: waing_bots_wire::read_frame(&mut &bytes[..]).unwrap(),
        };
        let outcome = std::thread::scope(|s| {
            s.spawn(|| {
                swap.wait();
                fs::rename(&homes, &moved).unwrap();
                fs::DirBuilder::new().mode(0o700).create(&homes).unwrap();
                fs::write(homes.join("sentinel"), "untouched").unwrap();
                swap.wait();
            });
            host.apply(command())
        });
        let failure = outcome.unwrap_err();
        assert_eq!(failure.code, "home_conflict");
        assert_eq!(failure.committed, during_projection);
        assert_eq!(
            fs::read_to_string(homes.join("sentinel")).unwrap(),
            "untouched"
        );
        assert_eq!(fs::read_dir(&homes).unwrap().count(), 1);
        let check = || {
            host.db
                .lock()
                .unwrap()
                .query_row(
                    "SELECT revision, (SELECT count(*) FROM operations),
                 (SELECT count(*) FROM home_changes
                  WHERE operation_id='pin' AND change='create' AND parent_inode=?1
                  AND id=(SELECT id FROM bots WHERE name='Example'))
                 FROM settings",
                    [
                        directory_key(&File::open(&moved).or_else(|_| File::open(&homes)).unwrap())
                            .unwrap(),
                    ],
                    |r| {
                        Ok((
                            r.get::<_, i64>(0)?,
                            r.get::<_, i64>(1)?,
                            r.get::<_, i64>(2)?,
                        ))
                    },
                )
                .unwrap()
        };
        if during_projection {
            assert_eq!(check(), (1, 1, 1));
            assert_eq!(host.apply(command()).unwrap_err().code, "home_conflict");
            assert_eq!(check(), (1, 1, 1));
        } else {
            assert_eq!(check(), (0, 0, 0));
        }
        fs::rename(&homes, root.path().join("other")).unwrap();
        fs::rename(&moved, &homes).unwrap();
        host.apply(command()).unwrap();
        assert_eq!(check(), (1, 1, 0));
    }
}

#[test]
fn simultaneous_first_create_verifies_existing_directory() {
    let root = crate::test_profile();
    let ready = std::sync::Arc::new(std::sync::Barrier::new(2));
    std::thread::scope(|s| {
        for _ in 0..2 {
            let barrier = ready.clone();
            let path = root.path();
            s.spawn(move || {
                BEFORE_MKDIR.set(Some(Box::new(move || {
                    barrier.wait();
                })));
                prepare_creation(path).unwrap();
            });
        }
    });
}

#[test]
fn staged_deletion_rechecks_ownership_before_unlinking_any_entry() {
    for exchange in ["marker", "parent", "contents"] {
        let root = crate::test_profile();
        let state = root.path();
        let id = "e".repeat(32);
        project(
            state,
            &id,
            "create",
            Some(serde_json::json!({"id":id,"name":"Bot"})),
            None,
        )
        .unwrap();
        let parent = home_parent(state, false).unwrap();
        let key = home_key(&parent, &preflight(state, &parent, &id).unwrap()).unwrap();
        let homes = state.join("homes");
        let staged = homes.join(format!(".delete-{id}"));
        fs::rename(homes.join(&id), &staged).unwrap();
        let marker = staged.join("bot.json");
        let swap = homes.clone();
        let moved = state.join("away");
        let sentinel = staged.join("sentinel");
        fs::write(&sentinel, "keep").unwrap();
        AFTER_OWNERSHIP.set(Some(Box::new(move || {
            if exchange == "parent" {
                fs::rename(&swap, moved).unwrap();
                fs::DirBuilder::new().mode(0o700).create(&swap).unwrap();
            } else {
                if exchange == "marker" {
                    fs::rename(&marker, marker.with_file_name("former")).unwrap();
                }
                fs::write(marker, r#"{"id":"other"}"#).unwrap();
            }
        })));
        let result = project(state, &id, "delete", None, Some(&key));
        let location = if exchange == "parent" {
            state.join("away").join(staged.file_name().unwrap())
        } else {
            staged
        };
        assert!(location.join("sentinel").is_file(), "{exchange}");
        assert_eq!(result.unwrap_err().code, "home_conflict");
        if exchange != "parent" {
            assert_eq!(
                fs::read_to_string(location.join("bot.json")).unwrap(),
                r#"{"id":"other"}"#
            );
        }
    }
}

#[test]
fn deletion_refuses_nested_directory_replacement() {
    for before_open in [true, false] {
        let root = crate::test_profile();
        let state = root.path();
        let id = "d".repeat(32);
        project(
            state,
            &id,
            "create",
            Some(serde_json::json!({"id":id,"name":"Bot"})),
            None,
        )
        .unwrap();
        let parent = home_parent(state, false).unwrap();
        let homes = state.join("homes");
        let original = homes.join(&id);
        let staged = homes.join(format!(".delete-{id}"));
        fs::write(original.join("memory/original"), "keep").unwrap();
        let key = home_key(&parent, &preflight(state, &parent, &id).unwrap()).unwrap();
        fs::rename(original, &staged).unwrap();
        let memory = staged.join("memory");
        let moved = state.join("moved");
        let swap: Box<dyn FnOnce()> = Box::new(move || {
            fs::rename(&memory, &moved).unwrap();
            fs::DirBuilder::new().mode(0o700).create(&memory).unwrap();
            fs::write(memory.join("replacement"), "keep").unwrap();
        });
        if before_open {
            BEFORE_DESCENT.set(Some(swap));
        } else {
            AFTER_DESCENT.set(Some(swap));
        }
        let result = project(state, &id, "delete", None, Some(&key));
        assert!(staged.join("memory/replacement").is_file());
        assert!(state.join("moved/original").is_file());
        assert_eq!(result.unwrap_err().code, "home_conflict");
    }
}

#[test]
fn metadata_rewrite_in_place_does_not_authorize_publication() {
    let root = crate::test_profile();
    let state = root.path();
    let id = "a".repeat(32);
    let bot = serde_json::json!({"id":id,"name":"first"});
    project(state, &id, "create", Some(bot), None).unwrap();
    let marker = state.join("homes").join(&id).join("bot.json");
    let before = marker.metadata().unwrap().ino();
    let edit = marker.clone();
    BEFORE_PUBLICATION.set(Some(Box::new(move || {
        fs::write(edit, r#"{"id":"other"}"#).unwrap();
    })));
    let updated = serde_json::json!({"id":id,"name":"renamed"});
    let outcome = project(state, &id, "update", Some(updated), None);
    assert_eq!(fs::read_to_string(&marker).unwrap(), r#"{"id":"other"}"#);
    assert_eq!(marker.metadata().unwrap().ino(), before);
    assert_eq!(outcome.unwrap_err().code, "home_conflict");
}

#[test]
fn no_home_rename_overwrites_a_racing_destination() {
    for deletion in [false, true] {
        let root = crate::test_profile();
        let state = root.path();
        let id = "f".repeat(32);
        let bot = serde_json::json!({"id":id,"name":"Bot"});
        let homes = state.join("homes");
        let home = homes.join(&id);
        let trash = homes.join(format!(".delete-{id}"));
        let dest = if deletion {
            trash.clone()
        } else {
            home.clone()
        };
        let race = dest.clone();
        let (send, recv) = std::sync::mpsc::channel();
        let hook: Box<dyn FnOnce()> = Box::new(move || {
            fs::DirBuilder::new().mode(0o700).create(&race).unwrap();
            send.send(fs::metadata(race).unwrap().ino()).unwrap();
        });
        let outcome = if deletion {
            project(state, &id, "create", Some(bot), None).unwrap();
            let parent = home_parent(state, false).unwrap();
            let key = home_key(&parent, &preflight(state, &parent, &id).unwrap()).unwrap();
            BEFORE_RENAME.set(Some(hook));
            project(state, &id, "delete", None, Some(&key))
        } else {
            BEFORE_RENAME.set(Some(hook));
            project(state, &id, "create", Some(bot), None)
        };
        assert_eq!(dest.metadata().unwrap().ino(), recv.try_recv().unwrap());
        assert_eq!(outcome.unwrap_err().code, "home_conflict");
        assert!(
            if deletion {
                home
            } else {
                homes.join(format!(".create-{id}"))
            }
            .join("bot.json")
            .is_file()
        );
    }
}

#[test]
fn fresh_home_marker_must_survive_seeding() {
    for cut in ["removed", "rewritten", "copied"] {
        let root = crate::test_profile();
        let state = root.path();
        let id = "f".repeat(32);
        let homes = state.join("homes");
        let marker = homes.join(format!(".create-{id}/bot.json"));
        BEFORE_PUBLICATION.set(Some(Box::new(move || match cut {
            "removed" => fs::remove_file(&marker).unwrap(),
            "rewritten" => fs::write(&marker, r#"{"id":"other"}"#).unwrap(),
            _ => {
                let saved = marker.with_file_name("old");
                fs::rename(&marker, &saved).unwrap();
                fs::copy(saved, marker).unwrap();
            }
        })));
        let bot = serde_json::json!({"id":id,"name":"Bot"});
        let result = project(state, &id, "create", Some(bot), None);
        assert!(!homes.join(&id).exists());
        assert_eq!(result.unwrap_err().code, "home_conflict");
    }
}

#[test]
fn creation_recovery_requires_original_staging_directory() {
    let root = crate::test_profile();
    let host = crate::open(root.path()).unwrap();
    let data=br#"{"action":"bots.create","target":"local","expected_revision":0,"major":1,"operation_id":"hold","name":"Bot"}"#;
    let frame = [&(data.len() as u32).to_be_bytes()[..], data].concat();
    let call = || {
        host.apply(waing_bots_wire::Command {
            actor: waing_bots_wire::Actor {
                bot: "local".into(),
                grant_revision: 0,
                host: "local".into(),
                origin: "terminal".into(),
                person: "owner".into(),
                policy_revision: 0,
                role: "owner".into(),
                tenant: "local".into(),
            },
            request: waing_bots_wire::read_frame(&mut &frame[..]).unwrap(),
        })
    };
    let homes = root.path().join("bots/homes");
    let path = homes.clone();
    let saved = root.path().join("saved");
    let moved = saved.clone();
    BEFORE_PUBLICATION.set(Some(Box::new(move || {
        let staging = fs::read_dir(path).unwrap().next().unwrap().unwrap().path();
        fs::rename(&staging, &moved).unwrap();
        fs::DirBuilder::new().mode(0o700).create(&staging).unwrap();
        fs::copy(moved.join("bot.json"), staging.join("bot.json")).unwrap();
    })));
    assert_eq!(call().unwrap_err().code, "home_conflict");
    assert_eq!(call().unwrap_err().code, "home_conflict");
    let stage = fs::read_dir(&homes)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    assert_eq!(fs::read_dir(&stage).unwrap().count(), 1);
    fs::rename(&stage, root.path().join("copy")).unwrap();
    fs::rename(saved, &stage).unwrap();
    call().unwrap();
    assert!(!stage.exists());
}

#[test]
fn marker_size_limit_survives_replacement() {
    let root = crate::test_profile();
    let path = root.path().join("bot.json");
    fs::write(&path, r#"{"id":"bot"}"#).unwrap();
    BEFORE_MARKER_READ.set(Some(Box::new(move || {
        let swap = path.with_file_name("large");
        fs::write(&swap, format!("{}{}", " ".repeat(65537), r#"{"id":"bot"}"#)).unwrap();
        fs::rename(swap, path).unwrap();
    })));
    assert!(owned(root.path(), "bot").is_err());
}

#[test]
fn missing_before_delete_staging_is_not_success() {
    let root = crate::test_profile();
    let state = root.path();
    let id = "f".repeat(32);
    project(
        state,
        &id,
        "create",
        Some(serde_json::json!({"id":id,"name":"Bot"})),
        None,
    )
    .unwrap();
    let parent = home_parent(state, false).unwrap();
    let key = home_key(&parent, &preflight(state, &parent, &id).unwrap()).unwrap();
    fs::rename(state.join("homes").join(&id), state.join("away")).unwrap();
    assert_eq!(
        project(state, &id, "delete", None, Some(&key))
            .unwrap_err()
            .code,
        "home_conflict"
    );
    assert!(state.join("away/bot.json").is_file());
}

#[test]
fn recovery_syncs_trash_name_before_removing_contents() {
    let root = crate::test_profile();
    let state = root.path();
    let id = "4".repeat(32);
    project(
        state,
        &id,
        "create",
        Some(serde_json::json!({"id":id,"name":"Bot"})),
        None,
    )
    .unwrap();
    let parent = home_parent(state, false).unwrap();
    let home = state.join("homes").join(&id);
    let key = home_key(&parent, &File::open(&home).unwrap()).unwrap();
    let trash = home.with_file_name(format!(".delete-{id}"));
    fs::rename(&home, &trash).unwrap();
    FAIL_SYNC.set(Some(state.join("homes")));
    let result = project(state, &id, "delete", None, Some(&key));
    FAIL_SYNC.set(None);
    assert_eq!(result.unwrap_err().code, "home_error");
    assert!(trash.join("bot.json").is_file() && trash.join("SOUL.md").is_file());
    project(state, &id, "delete", None, Some(&key)).unwrap();
    assert!(!trash.exists());
}

#[test]
fn recycled_home_inode_does_not_authorize_a_recreated_directory() {
    let root = crate::test_profile();
    let state = root.path();
    let id = "9".repeat(32);
    project(
        state,
        &id,
        "create",
        Some(serde_json::json!({"id":id,"name":"Bot"})),
        None,
    )
    .unwrap();
    let parent = home_parent(state, false).unwrap();
    let home = state.join("homes").join(&id);
    let old = File::open(&home).unwrap();
    let saved = home_key(&parent, &old).unwrap();
    fs::rename(&home, state.join("old")).unwrap();
    project(
        state,
        &id,
        "create",
        Some(serde_json::json!({"id":id,"name":"New"})),
        None,
    )
    .unwrap();
    fs::copy(state.join("old/bot.json"), home.join("bot.json")).unwrap();
    fs::write(home.join("sentinel"), "preserve").unwrap();
    let new_dir = File::open(&home).unwrap();
    // Model reuse of BOTH the inode and birth timestamp. Preserve every
    // independent discriminator from the originally authorized directory.
    let live = home_key(&parent, &new_dir).unwrap();
    let (prefix, _) = live.rsplit_once(':').unwrap();
    let (_, generation) = saved.rsplit_once(':').unwrap();
    let recycled = format!("{prefix}:{generation}");
    let outcome = project(state, &id, "delete", None, Some(&recycled));
    assert!(home.join("sentinel").is_file());
    assert_eq!(outcome.unwrap_err().code, "home_conflict");
}
