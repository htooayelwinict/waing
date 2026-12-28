//! The installer fixture uses a dedicated disposable home. The harness never
//! starts a platform service. That requires a separate owner-authorized run.
#![cfg(any(target_os = "linux", target_os = "macos"))]
use std::{io::Write, path::Path, process::{Command, Stdio}};
use serde_json::Value;

fn login(home: &Path, args: &[&str], input: &str) -> String {
    let mut child = Command::new("/bin/sh")
        .env_clear().env("HOME", home).env("PATH", "/usr/bin:/bin")
        .current_dir(home).args(["-lc", "PATH=\"$HOME/waing/bin:/usr/bin:/bin\"; export PATH; exec waing \"$@\"","waing"])
        .args(args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped())
        .spawn().unwrap();
    child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
#[ignore = "requires an owner-authorized staged native package"]
fn installed_commands_share_the_profile_across_fresh_shells() {
    let bin = std::env::var_os("WAING_INSTALLED_BIN").expect("Set WAING_INSTALLED_BIN to a staged package");
    let dir = tempfile::Builder::new().prefix("waing-").tempdir_in("/tmp").unwrap();
    let home = dir.path().canonicalize().unwrap();
    let prefix = home.join("waing");
    let installer = concat!(env!("CARGO_MANIFEST_DIR"), "/../../distribution/native/install-rust.sh");
    let install = Command::new("/bin/sh").env_clear().env("HOME",&home).env("PATH","/usr/bin:/bin")
        .arg(installer).arg("install").arg(bin).arg(&prefix).output().unwrap();
    assert!(install.status.success(), "{install:?}");
    assert_eq!(login(&home,&["--offline","--tools","echo","hello"],""), "hello\n");
    let create = login(&home,&["bots","--action","bots.create","--json"],r#"{"name":"Atlas"}"#);
    let bot: Value = serde_json::from_str(&create).unwrap();
    assert_eq!(bot["bot"]["name"], "Atlas");
    for _ in 0..2 {
        assert!(login(&home, &["bots","chat","Atlas"], "/exit\n").contains("Home · Atlas"));
    }
    let list: Value = serde_json::from_str(&login(&home,&["bots","--action","list","--json"],"")).unwrap();
    assert_eq!(list["bots"][0]["id"], bot["bot"]["id"]);
    assert_eq!(list["bots"].as_array().unwrap().len(), 1);
    std::thread::sleep(std::time::Duration::from_secs(3));
    let remove = Command::new("/bin/sh").env_clear().env("HOME",&home).env("PATH","/usr/bin:/bin")
        .arg(installer).arg("remove").arg(&prefix).arg(&prefix).output().unwrap();
    assert!(remove.status.success(), "{remove:?}");
    assert!(home.join(".waing/agent/bots/bots.sqlite3").is_file());
}
