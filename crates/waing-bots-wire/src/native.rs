//! Locate a helper beside the running executable. Native packages carry
//! a digest for each sibling. Cargo builds use the existing IPC handshake.
use sha2::{Digest, Sha256};
use std::{fs, io, os::unix::fs::{MetadataExt, PermissionsExt}, path::PathBuf};

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid Waing helper")
}

pub fn sibling(name: &str) -> io::Result<PathBuf> {
    let path = std::env::current_exe()?.with_file_name(name);
    let metadata = fs::symlink_metadata(&path)?;
    if !metadata.is_file() || metadata.permissions().mode() & 0o111 == 0 {
        return Err(invalid());
    }
    let manifest = path.with_file_name(".waing-native");
    let info = match fs::symlink_metadata(&manifest) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(path),
        other => other?,
    };
    if !info.is_file() || info.len() > 1024 || info.uid() != metadata.uid()
        || info.mode() & 0o022 != 0 || metadata.mode() & 0o022 != 0
        || metadata.nlink() != 1 || info.nlink() != 1
    {
        return Err(invalid());
    }
    let entries = fs::read_to_string(manifest)?;
    let mut matches = entries.lines().filter_map(|line| line.split_once(' '))
        .filter(|(role, _)| *role == name);
    let (_, expected) = matches.next().ok_or_else(invalid)?;
    if matches.next().is_some() || expected.len() != 64 {
        return Err(invalid());
    }
    let mut hash = Sha256::new();
    io::copy(&mut fs::File::open(&path)?, &mut hash)?;
    if format!("{:x}", hash.finalize()) != expected {
        return Err(invalid());
    }
    Ok(path)
}
