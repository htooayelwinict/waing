#![cfg(any(target_os = "macos", target_os = "linux"))]
use serde_json::Value;
use std::{path::Path, process::{Command, Output}};

fn cli(root: &Path, action: &str) -> Output {
    Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear().env("HOME", root).env("PATH", "/usr/bin:/bin")
        .current_dir(root).args(["bots", "service", action]).output().unwrap()
}

#[test]
fn inspection_is_read_only_even_without_a_user_manager() {
    let root = tempfile::tempdir().unwrap();
    let status = cli(root.path(), "status");
    assert!(status.status.success(), "{status:?}");
    let data: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(data["host"], "offline");
    assert_eq!(data["grants"], 0);
    assert!(data["manager"].is_string());
    assert_eq!(data["ageSeconds"], Value::Null);
    assert!(data["next"].is_string());
    assert!(cli(root.path(), "logs").status.success());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn unknown_actions_are_usage_errors_and_never_launch_coding() {
    let root = tempfile::tempdir().unwrap();
    let out = cli(root.path(), "unknown");
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[cfg(target_os = "macos")]
#[test]
fn a_disposable_profile_has_an_independent_launch_agent_identity() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().canonicalize().unwrap();
    let out = cli(&root, "status");
    assert!(out.status.success(), "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert!(data["unit"].as_str().unwrap().starts_with("com.waing.bots."));
    let other = tempfile::tempdir().unwrap();
    let out = cli(&other.path().canonicalize().unwrap(), "status");
    let other: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_ne!(data["unit"], other["unit"]);
}

#[cfg(feature = "bots-only")]
#[test]
fn a_schedule_grant_requires_explicit_provider_approval() {
    let root = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_waing-bots"))
        .env_clear().env("HOME", root.path()).env("PATH", "/usr/bin:/bin")
        .current_dir(root.path()).args(["bots","schedule-approve"])
        .output().unwrap();
    assert!(!out.status.success());
    assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
}

#[test]
fn a_crashed_service_is_offline_and_inspection_cannot_restart_it() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let root = home.join(".waing/agent");
    let helper = Path::new(env!("CARGO_BIN_EXE_waing")).with_file_name("waing-bots-host");
    let mut process = Command::new(helper).env_clear().current_dir(&home)
        .arg("serve-managed").arg(&root).spawn().unwrap();
    let socket = root.join("bots/host.sock");
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !socket.exists() {
        assert!(process.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    process.kill().unwrap();
    process.wait().unwrap();
    let status = cli(&home, "status");
    assert!(status.status.success(), "{status:?}");
    let data: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(data["host"], "offline");
    assert_eq!(data["grants"], 0);
    assert!(socket.exists());
    let private = std::fs::read_dir(root.join("bots")).unwrap().flatten()
        .find(|entry| entry.file_name().to_string_lossy().starts_with(".host-")).unwrap();
    std::fs::remove_file(private.path()).unwrap();
    std::fs::write(private.path(), "unrelated").unwrap();
    assert!(!cli(&home, "status").status.success());
    assert_eq!(std::fs::read_to_string(private.path()).unwrap(), "unrelated");
}

#[test]
fn a_direct_host_cannot_claim_successful_service_enrollment() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let root = home.join(".waing/agent");
    let helper = Path::new(env!("CARGO_BIN_EXE_waing")).with_file_name("waing-bots-host");
    let mut process = Command::new(helper).env_clear().current_dir(&home)
        .arg("serve-managed").arg(&root).spawn().unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
    while !root.join("bots/host.sock").exists() {
        assert!(process.try_wait().unwrap().is_none() && std::time::Instant::now() < deadline);
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let result = cli(&home, "start");
    let stop = cli(&home, "stop");
    if !stop.status.success() { process.kill().unwrap(); }
    process.wait().unwrap();
    assert!(!result.status.success(), "{result:?}");
    assert!(!home.join("Library/LaunchAgents").exists());
    assert!(!home.join(".config/systemd/user").exists());
}

#[test]
fn foreground_shutdown_is_not_kept_alive_by_service_start() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let foreground = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear().env("HOME", &home).env("PATH", "/usr/bin:/bin")
        .current_dir(&home).args(["bots","--action","list","--json"]).output().unwrap();
    assert!(foreground.status.success());
    let state = home.join(".waing/agent/bots");
    let unit_dir = if cfg!(target_os = "macos") { home.join("Library/LaunchAgents") }
        else { home.join(".config/systemd/user") };
    std::fs::create_dir_all(&unit_dir).unwrap();
    let root = home.join(".waing/agent");
    use sha2::{Digest, Sha256};
    let digest = format!("{:x}", Sha256::digest(root.as_os_str().as_encoded_bytes()));
    let ext = if cfg!(target_os = "macos") { "plist" } else { "service" };
    let unit = unit_dir.join(format!("com.waing.bots.{}.{ext}", &digest[..16]));
    std::fs::write(&unit, "unowned").unwrap();
    let out = cli(&home, "start");
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(unit).unwrap(), "unowned");
    assert!(std::fs::File::open(state).unwrap().try_lock().is_ok(), "the foreground host was refreshed");
}

#[test]
fn status_does_not_extend_listener() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let foreground = Command::new(env!("CARGO_BIN_EXE_waing"))
        .env_clear().env("HOME", &home).env("PATH", "/usr/bin:/bin")
        .current_dir(&home).args(["bots","--action","list","--json"]).output().unwrap();
    assert!(foreground.status.success());
    let state = home.join(".waing/agent/bots");

    for _ in 0..5 {
        std::thread::sleep(std::time::Duration::from_secs(1));
        let status = cli(&home, "status");
        assert!(status.status.success() || String::from_utf8_lossy(&status.stderr).contains("foreground_active")
            || String::from_utf8_lossy(&status.stdout).contains("foreground_active"), "{status:?}");
    }
    assert!(std::fs::File::open(state).unwrap().try_lock().is_ok(),"status kept lease");
}

#[test]
fn frequent_passive_frames_cannot_keep_a_foreground_owner_alive() {
    passive_frames(false);
}

#[test]
fn last_client_leaves_during_passive_traffic_after_expiry() {
    passive_frames(true);
}

fn passive_frames(late_exit: bool) {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    for prefix in [b"SVC1", b"GOW1"] {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let home = dir.path().canonicalize().unwrap();
        let foreground = Command::new(env!("CARGO_BIN_EXE_waing"))
            .env_clear().env("HOME", &home).env("PATH", "/usr/bin:/bin")
            .current_dir(&home).args(["bots", "--action", "list", "--json"]).output().unwrap();
        assert!(foreground.status.success());
        let state = home.join(".waing/agent/bots");
        let lock = std::fs::File::open(&state).unwrap();
        let mut clients = Vec::new();
        if late_exit {
            // Hold the same shared lease as the interactive client past
            // expiry, then leave while passive requests are still arriving.
            for name in ["apps.lock", "personal-apps.lock"] {
                if let Ok(client) = std::fs::File::open(state.join(name)) {
                    client.try_lock_shared().unwrap();
                    clients.push(client);
                }
            }
            assert!(!clients.is_empty());
            std::thread::sleep(Duration::from_millis(2400));
            assert!(lock.try_lock().is_err());
        }
        let start = Instant::now();
        let mut probes = 0;
        while start.elapsed() < Duration::from_secs(4) {
            let Ok(mut stream) = UnixStream::connect(state.join("host.sock")) else { break };
            stream.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            if stream.write_all(prefix).is_err() { break; }
            let mut response = Vec::new();
            if stream.read_to_end(&mut response).is_err() { break; }
            assert!(response.ends_with(br#"{"error":"foreground_active"}"#));
            probes += 1;
            if probes == 5 {
                clients.clear();
            }
            std::thread::sleep(Duration::from_millis(if late_exit { 5 } else { 50 }));
        }
        assert!(clients.is_empty() && probes > 1);
        assert!(lock.try_lock().is_ok(), "passive {prefix:?} traffic kept the lease");
    }
}
