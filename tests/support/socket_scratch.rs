//! Test-only root for short Unix socket paths. The isolated Mac runner sets
//! WAING_TEST_TMPDIR and TMPDIR to the same short, private directory.
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

pub fn root() -> PathBuf {
    let Some(value) = std::env::var_os("WAING_TEST_TMPDIR") else {
        return PathBuf::from("/tmp");
    };
    let path = PathBuf::from(value);
    assert!(path.is_absolute(), "socket scratch must be absolute");
    assert_eq!(path, std::env::temp_dir(), "unexpected socket scratch");
    assert_eq!(path.canonicalize().unwrap(), path, "redirected socket scratch");
    let meta = path.metadata().unwrap();
    assert!(meta.is_dir() && meta.mode() & 0o077 == 0, "expected private socket scratch");
    path
}
