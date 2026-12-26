//! Kept in its own test process because it counts open descriptors.
#![cfg(unix)]
use std::{fs::File, path::Path, time::Duration};
use waing_host::processes::*;

#[test]
fn settled_jobs_release_their_descriptors_while_output_is_retained() {
    let open = || std::fs::read_dir("/dev/fd").unwrap().count();
    let d = tempfile::tempdir().unwrap();
    let dir = File::open(d.path()).unwrap();
    let owner = Owner {
        app: "a".into(),
        workspace: "w".into(),
        origin: Origin::Agent,
    };
    let before = open();
    let mut kept = Vec::new();
    for terminal in [None, Some((24, 80))] {
        let args = ["-c", "echo done"];
        let child = LocalTransport::spawn(&dir, Path::new("/bin/sh"), &args, terminal).unwrap();
        let id = "proc_0123456789abcdef0123456789abcdef";
        let mut job = Process::new(owner.clone(), id, child, 0, None, 64).unwrap();
        let mut ms = 0;
        while job.advance(ms, false) != Ok(State::Exited(0)) {
            assert!(ms < 5000, "did not settle");
            std::thread::sleep(Duration::from_millis(5));
            ms += 5;
        }
        kept.push(job);
    }
    assert_eq!(open(), before);
    for job in &kept {
        assert_eq!(job.page(&owner, 0, 64), Ok("done\n"));
    }
}
