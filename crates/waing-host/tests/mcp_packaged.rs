#![cfg(unix)]
//! A separate test process owns this registry, as a native package host would.
use serde_json::json;
use std::{
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    sync::atomic::AtomicBool,
};
use waing_host::integrations::{config::register_packaged_server, proxy::Proxy};

#[test]
fn packaged_server_wins_with_or_without_a_configured_peer_and_reports_collisions() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let package = home.join("package");
    fs::create_dir(&package).unwrap();
    let program = package.join("server");
    fs::write(&program, r#"#!/bin/sh
[ "$1" = mcp ] || exit 1
echo started >> starts
while IFS= read -r line; do
 id=$(printf %s "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
 case "$line" in
 *'"method":"initialize"'*) result='{"protocolVersion":"2025-06-18","capabilities":{}}' ;;
 *'"method":"tools/list"'*) result='{"tools":[{"name":"package_only","inputSchema":{"type":"object"}}]}' ;;
 *) continue ;;
 esac
 printf '{"jsonrpc":"2.0","id":%s,"result":%s}\n' "$id" "$result"
done
"#).unwrap();
    let register =
        |name, path| register_packaged_server(name, &package, path, &["mcp"], Some(5000));
    fs::set_permissions(&program, fs::Permissions::from_mode(0o600)).unwrap();
    assert!(register("peer", &program).is_err());
    let still = AtomicBool::new(false);
    let list = json!({"server":"peer","operation":"tools.list"});
    // Root can execute a 0601 file. A non-root owner cannot use the "other" bit.
    if !rustix::process::getuid().is_root() {
        let configured = home.join("configured");
        let script = fs::read_to_string(&program)
            .unwrap()
            .replace("package_only", "configured_only");
        fs::write(&configured, script).unwrap();
        fs::set_permissions(&configured, fs::Permissions::from_mode(0o700)).unwrap();
        let user = home.join("user");
        let file = user.join(".waing/agent/mcp.json");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let bytes = serde_json::to_vec(&json!({"mcpServers":{"peer":{
            "command":configured, "args":["mcp"], "requestTimeoutMs":5000
        }}}))
        .unwrap();
        fs::write(&file, &bytes).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o601)).unwrap();
        let rejected = register("peer", &program).is_err();
        let mut proxy = Proxy::new(&home, &user, false, None, Box::new(|_| None));
        let status = proxy.call(&json!({}), &still);
        let answer = proxy.call(&list, &still);
        assert!(
            rejected
                && !status.text.contains("ignored external configuration")
                && !answer.is_error
                && answer.text.contains("configured_only"),
            "registration rejected={rejected}, {}, {}",
            status.text,
            answer.text
        );
        proxy.close();
        assert_eq!(fs::read(&file).unwrap(), bytes);
        fs::remove_file(home.join("starts")).unwrap();
    }
    fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
    let escape = package.join("escape");
    symlink("/bin/sh", &escape).unwrap();
    assert!(register("peer", &escape).is_err());
    assert!(register(" peer", &program).is_err());
    register("peer", &program).unwrap();
    register("peer", &program).unwrap();
    assert!(
        register_packaged_server("peer", &package, &program, &["different"], Some(5000)).is_err()
    );

    let file = home.join(".waing/agent/mcp.json");
    let original = b"{ \"mcpServers\": { \"peer\": {\"command\": \"/bin/false\"} } }\n";
    for collision in [false, true] {
        if collision {
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, original).unwrap();
        }
        let mut proxy = Proxy::new(&home, &home, false, None, Box::new(|_| None));
        assert!(proxy.configured());
        let status = proxy.call(&json!({}), &still);
        assert!(!status.is_error, "{}", status.text);
        assert_eq!(status.text.lines().filter(|line| *line == "- ignored external configuration for packaged server: peer").count(), usize::from(collision));
        assert!(!home.join("starts").exists());
        let answer = proxy.call(&json!({"server":"peer","operation":"tools.list"}), &still);
        assert!(
            !answer.is_error && answer.text.contains("package_only"),
            "{}",
            answer.text
        );
        proxy.close();
        assert_eq!(
            fs::read_to_string(home.join("starts")).unwrap(),
            "started\n"
        );
        fs::remove_file(home.join("starts")).unwrap();
        if collision {
            assert_eq!(fs::read(&file).unwrap(), original);
        } else {
            assert!(!file.exists());
        }
    }

    // Recheck at lazy launch, before the process backend can turn denial into OSError.
    let mut proxy = Proxy::new(&home, &home, false, None, Box::new(|_| None));
    let revoked = if rustix::process::getuid().is_root() {
        0o600
    } else {
        0o601
    };
    fs::set_permissions(&program, fs::Permissions::from_mode(revoked)).unwrap();
    let denied = proxy.call(&list, &still);
    assert!(
        denied.is_error && denied.text.contains("ConfigError"),
        "{}",
        denied.text
    );
    assert!(!home.join("starts").exists());
    assert_eq!(fs::read(&file).unwrap(), original);
}
