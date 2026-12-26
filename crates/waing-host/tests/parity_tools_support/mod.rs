//! Liveness of helper processes without their PIDs. A helper holds the write
//! end of a pipe, so end of file proves that every holder has gone.
use std::{
    fs::{self, File, OpenOptions},
    io::{ErrorKind, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

#[cfg(target_os = "macos")]
const NONBLOCK: i32 = 4;
#[cfg(not(target_os = "macos"))]
const NONBLOCK: i32 = 0o4000;

pub struct Held {
    reader: File,
    dir: PathBuf,
    started: usize,
}
impl Held {
    pub fn new(dir: &Path, name: &str) -> Self {
        let path = dir.join(name);
        assert!(
            Command::new("mkfifo")
                .arg(&path)
                .status()
                .unwrap()
                .success()
        );
        Self {
            reader: OpenOptions::new()
                .read(true)
                .custom_flags(NONBLOCK)
                .open(path)
                .unwrap(),
            dir: dir.into(),
            started: 0,
        }
    }
    /// Some(true) while a holder lives, Some(false) at end of file.
    fn look(&mut self) -> bool {
        let mut buf = [0; 64];
        loop {
            match self.reader.read(&mut buf) {
                Ok(0) => return false,
                Ok(n) => self.started += n,
                Err(e) if e.kind() == ErrorKind::WouldBlock => return true,
                Err(e) => panic!("{e}"),
            }
        }
    }
    /// Each holder writes one byte when it starts.
    pub fn started(&mut self, count: usize) {
        let end = Instant::now() + Duration::from_secs(5);
        while self.started < count {
            assert!(Instant::now() < end, "{} of {count} started", self.started);
            self.look();
            std::thread::sleep(Duration::from_millis(2));
        }
    }
    pub fn held(&mut self) -> bool {
        self.look() && self.started > 0
    }
    /// Whether every one of exactly this many holders has gone.
    pub fn released(&mut self, count: usize) -> bool {
        let end = Instant::now() + Duration::from_secs(2);
        while self.look() {
            if Instant::now() >= end {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(self.started, count, "fixture did not start");
        true
    }
}
impl Drop for Held {
    /// Survivors watch for this file and end themselves.
    fn drop(&mut self) {
        let _ = fs::write(self.dir.join("stop"), "");
        let end = Instant::now() + Duration::from_secs(1);
        while self.look() && Instant::now() < end {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// Perl that holds the pipe until told to stop, for at most 30 seconds.
pub const HOLD: &str =
    r#"syswrite A,"x"; for(1..600){select undef,undef,undef,.05; last if -e "stop"}"#;

/// A shell word running `setup`, then holding the named pipe.
pub fn hold(name: &str, setup: &str) -> String {
    format!("/usr/bin/perl -MPOSIX -e '{setup} open A,\">{name}\"; {HOLD}'")
}
