#![cfg(any(target_os = "linux", target_os = "macos"))]
use std::{path::Path, process::{Child, Command, Output, Stdio}, time::{Duration, Instant}};
use serde_json::Value;

const BIN: &str = env!("CARGO_BIN_EXE_waing-bots-host");

fn private_profile() -> tempfile::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::Builder::new().prefix("waing-").tempdir_in("/tmp").unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    dir
}

struct Service(Child);
impl Drop for Service {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn invoke(root: &Path, action: &str, instance: Option<&str>) -> Output {
    Command::new(BIN).env_clear().arg(action).arg(root).args(instance)
        .current_dir(root).stdin(Stdio::null()).output().unwrap()
}

#[test]
fn managed_owner_is_exclusive_and_stop_is_bound_to_the_live_instance() {
    let dir = private_profile();
    let root = dir.path().canonicalize().unwrap();
    assert!(!invoke(&root, "service-status", None).status.success());
    assert!(!root.join("bots").exists());
    let mut service = Service(Command::new(BIN).env_clear().arg("serve-managed").arg(&root)
        .current_dir(&root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(8);
    let status = loop {
        let out = invoke(&root, "service-status", None);
        if out.status.success() { break serde_json::from_slice::<Value>(&out.stdout).unwrap(); }
        assert!(service.0.try_wait().unwrap().is_none(), "{out:?}");
        assert!(Instant::now() < deadline, "{out:?}");
        std::thread::sleep(Duration::from_millis(25));
    };
    assert_eq!(status["ready"], true);
    assert_eq!(status["grants"], 0);
    assert_eq!(invoke(&root, "serve-managed", None).status.code(), Some(1));
    assert!(!invoke(&root, "service-stop", Some(&"0".repeat(32))).status.success());
    let id = status["instance"].as_str().unwrap();
    assert!(invoke(&root, "service-stop", Some(id)).status.success());
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        if let Some(exit) = service.0.try_wait().unwrap() {
            assert!(exit.success());
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(!invoke(&root, "service-status", None).status.success());
    assert!(root.join("bots/bots.sqlite3").is_file());
    assert!(!root.join("bots/host.sock").exists());
}

#[test]
fn a_crashed_owner_is_replaced_only_after_recovery_and_old_commands_are_fenced() {
    let dir = private_profile();
    let root = dir.path().canonicalize().unwrap();
    let start = || {
        let mut child = Service(Command::new(BIN).env_clear().arg("serve-managed").arg(&root)
            .current_dir(&root).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let out = invoke(&root, "service-status", None);
            if out.status.success() {
                let data = serde_json::from_slice::<Value>(&out.stdout).unwrap();
                assert_eq!(data["grants"], 0);
                break (child, data["instance"].as_str().unwrap().to_owned());
            }
            assert!(child.0.try_wait().unwrap().is_none(), "{out:?}");
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(25));
        }
    };
    let (mut first, old) = start();
    first.0.kill().unwrap();
    first.0.wait().unwrap();
    assert!(!invoke(&root, "service-status", None).status.success());
    let (mut second, current) = start();
    assert_ne!(old, current);
    assert!(!invoke(&root, "service-stop", Some(&old)).status.success());
    assert!(invoke(&root, "service-stop", Some(&current)).status.success());
    let deadline = Instant::now() + Duration::from_secs(8);
    while second.0.try_wait().unwrap().is_none() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(root.join("bots/bots.sqlite3").is_file());
}
