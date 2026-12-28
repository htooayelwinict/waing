//! SQLite's Unix VFS expands even relative filenames into a 512-byte buffer.
//! Keep our short, pinned OS paths intact instead of resolving them back
//! to the profile's absolute pathname. SQLite appends its journal suffix.
use rusqlite::{Connection, OpenFlags, ffi};
use std::ffi::{CStr, c_char, c_int};
use std::sync::OnceLock;

const VFS: &CStr = c"waing-host-local";
fn pinned(name: &[u8]) -> bool {
    if name == b"./bots.sqlite3" {
        return true;
    }
    let Some(split) = name.iter().rposition(|&b| b == b'/') else {
        return false;
    };
    let parent = &name[..split];
    let file = &name[split + 1..];
    if !matches!(file, b"bots.sqlite3" | b"journal.sqlite3" | b"sdk.sqlite3")
        && !file
            .strip_prefix(b"journal-")
            .or_else(|| file.strip_prefix(b"sdk-"))
            .and_then(|n| n.strip_suffix(b".sqlite3"))
            .is_some_and(|n| !n.is_empty() && n.iter().all(u8::is_ascii_digit))
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    let parts = parent.strip_prefix(b"/proc/self/fd/").map(|fd| vec![fd]);
    #[cfg(target_os = "macos")]
    let parts = parent.strip_prefix(b"/.vol/").and_then(|path| {
        let split = path.iter().position(|&b| b == b'/')?;
        Some(vec![&path[..split], &path[split + 1..]])
    });
    parts.is_some_and(|values| {
        values
            .iter()
            .all(|v| !v.is_empty() && v.iter().all(u8::is_ascii_digit))
    })
}

unsafe extern "C" fn local_name(
    _: *mut ffi::sqlite3_vfs,
    input: *const c_char,
    capacity: c_int,
    output: *mut c_char,
) -> c_int {
    // SAFETY: xFullPathname receives a NUL-terminated name and a writable
    // output buffer of capacity bytes. Accept only our pinned database path.
    if input.is_null() || output.is_null() {
        return ffi::SQLITE_CANTOPEN;
    }
    let input = unsafe { CStr::from_ptr(input) };
    let name = input.to_bytes_with_nul();
    if capacity < name.len() as c_int || !pinned(input.to_bytes()) {
        return ffi::SQLITE_CANTOPEN;
    }
    unsafe { std::ptr::copy(name.as_ptr().cast(), output, name.len()) };
    ffi::SQLITE_OK
}

pub(super) fn open(path: &std::path::Path, flags: OpenFlags) -> rusqlite::Result<Connection> {
    static REGISTERED: OnceLock<bool> = OnceLock::new();
    let registered = REGISTERED.get_or_init(|| {
        // SAFETY: the bundled Unix VFS and its method pointers live for the
        // process lifetime. Register a distinct, equally long-lived copy.
        // Never mutate SQLite's own VFS or replace its default.
        unsafe {
            let Some(base) = ffi::sqlite3_vfs_find(c"unix".as_ptr()).as_ref() else {
                return false;
            };
            let local = Box::new(ffi::sqlite3_vfs {
                zName: VFS.as_ptr(),
                pNext: std::ptr::null_mut(),
                xFullPathname: Some(local_name),
                ..*base
            });
            ffi::sqlite3_vfs_register(Box::into_raw(local), 0) == ffi::SQLITE_OK
        }
    });
    if !registered {
        return Err(rusqlite::Error::InvalidPath("bots.sqlite3".into()));
    }
    Connection::open_with_flags_and_vfs(path, flags, VFS)
}

#[test]
fn native_checkpoints_only_under_pinned_parent() {
    #[cfg(target_os = "macos")]
    let root = "/.vol/1/2";
    #[cfg(target_os = "linux")]
    let root = "/proc/self/fd/3";
    for wrong in [
        "sdk-.sqlite3",
        "sdk-1a.sqlite3",
        "sdk.sqlite3.bak",
        "../sdk.sqlite3",
        "sdk-2.sqlite3/other",
    ] {
        assert!(!pinned(format!("{root}/{wrong}").as_bytes()))
    }
    assert!(!pinned(b"/tmp/sdk.sqlite3"));
    for name in ["journal.sqlite3", "sdk.sqlite3", "sdk-2.sqlite3"] {
        assert!(
            pinned(format!("{root}/{name}").as_bytes()),
            "refused {name}"
        );
    }
}
